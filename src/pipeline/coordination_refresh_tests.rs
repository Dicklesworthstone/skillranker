//! Deterministic interleaving at the pipeline's completed-lease boundary.
//! The real qualified SQLite store supplies every lease observation. Provider
//! zero-attempt deadlines, cache reuse and no-cache controls for the shared
//! follower path are exercised by tests/real_rank_coordination.rs.

use super::resolve_cache_lease;
use crate::cache::{
    CachedResponseEntry, CoordinationKey, LeaderContext, LeaseAcquisition, PublishOutcome,
    RequestFingerprint, RequestStage,
};
use crate::limits::DurationMillis;
use crate::runtime::{EntryClock, ProcessInvocation};
use crate::storage::{CacheAccess, CacheLocation, CacheOpen, CacheStore, open_cache};
use asupersync::Cx;

#[path = "../../tests/support/mod.rs"]
mod support;

const KEY: CoordinationKey = CoordinationKey::from_bytes([47; 32]);

fn fixture() -> (ProcessInvocation, Cx, CacheStore) {
    fixture_in(support::private_store_dir("pipeline-completed-lease"))
}

fn fixture_in(directory: std::path::PathBuf) -> (ProcessInvocation, Cx, CacheStore) {
    let clock = EntryClock::capture_with(
        DurationMillis::new("test", 10_000, 30_000).unwrap(),
        DurationMillis::new("cleanup", 500, 30_000).unwrap(),
    )
    .unwrap();
    let invocation = ProcessInvocation::from_clock(clock).unwrap();
    let cx = invocation.request_cx().unwrap();
    let CacheOpen::Ready(store) = open_cache(
        &invocation,
        &cx,
        CacheAccess::Initialize,
        CacheLocation::Directory(directory),
    )
    .unwrap() else {
        panic!("qualified private cache unavailable");
    };
    (invocation, cx, *store)
}

fn leading(acquisition: LeaseAcquisition) -> LeaderContext {
    match acquisition {
        LeaseAcquisition::Leading(leader) => leader,
        other => panic!("expected a real owner, got {other:?}"),
    }
}

fn observed_completion(
    store: CacheStore,
    invocation: &ProcessInvocation,
    cx: &Cx,
) -> (CacheStore, LeaseAcquisition, LeaderContext) {
    let (store, first) = store.acquire_lease(invocation, cx, KEY, false).unwrap();
    let first = leading(first);
    let (store, completion) = store.complete_lease(invocation, cx, first.clone()).unwrap();
    assert_eq!(completion, PublishOutcome::Published);
    let (store, observed) = store.acquire_lease(invocation, cx, KEY, false).unwrap();
    assert!(matches!(observed, LeaseAcquisition::AlreadyCompleted));
    (store, observed, first)
}

#[test]
fn a_rival_refresh_after_the_completed_observation_enters_the_shared_follower_path() {
    let (invocation, cx, store) = fixture();
    let (store, observed, first) = observed_completion(store, &invocation, &cx);

    // A second process wins refresh after this caller observed completion
    // and before it can force reacquisition. No sleeps or scheduler lottery.
    let (store, rival) = store.acquire_lease(&invocation, &cx, KEY, true).unwrap();
    let rival = leading(rival);
    assert!(rival.fencing_generation > first.fencing_generation);
    assert_ne!(rival.owner_token, first.owner_token);

    let mut updated = None;
    let (disposition, pair) = resolve_cache_lease(
        Some(observed),
        || None::<()>,
        || {
            let (store, refreshed) = store.acquire_lease(&invocation, &cx, KEY, true).unwrap();
            updated = Some(store);
            Some(refreshed)
        },
    );
    assert!(pair.is_none());
    let Some(LeaseAcquisition::Following(follower)) = disposition else {
        panic!("a rival refresh must reach the same follower branch as an initial acquire");
    };
    assert_eq!(follower.key, KEY);
    assert_eq!(follower.leader_generation, rival.fencing_generation);
    assert_eq!(
        follower.lease_expires_at_unix_ms,
        rival.lease_expires_at_unix_ms
    );

    // Resolving an old observation cannot take over or complete the rival.
    let (_, current) = updated.unwrap().lease(&invocation, &cx, KEY).unwrap();
    let current = current.unwrap();
    assert_eq!(current.owner_token, rival.owner_token);
    assert_eq!(current.fencing_generation, rival.fencing_generation);
    assert!(!current.is_completed);
    assert!(invocation.shutdown());
}

#[test]
fn an_uncontended_completed_cache_miss_obtains_real_new_leadership() {
    let (invocation, cx, store) = fixture();
    let (store, observed, first) = observed_completion(store, &invocation, &cx);
    let mut updated = None;
    let (disposition, pair) = resolve_cache_lease(
        Some(observed),
        || None::<()>,
        || {
            let (store, refreshed) = store.acquire_lease(&invocation, &cx, KEY, true).unwrap();
            updated = Some(store);
            Some(refreshed)
        },
    );
    assert!(pair.is_none());
    let Some(LeaseAcquisition::Leading(current)) = disposition else {
        panic!("an uncontended refresh must remain eligible to send");
    };
    assert!(current.fencing_generation > first.fencing_generation);
    assert_ne!(current.owner_token, first.owner_token);
    let (_, stored) = updated.unwrap().lease(&invocation, &cx, KEY).unwrap();
    let stored = stored.unwrap();
    assert_eq!(stored.owner_token, current.owner_token);
    assert_eq!(stored.fencing_generation, current.fencing_generation);
    assert!(!stored.is_completed);
    assert!(invocation.shutdown());
}

#[test]
fn an_exact_cached_pair_does_not_reacquire_its_completed_lease() {
    let (invocation, cx, store) = fixture();
    let (store, observed, first) = observed_completion(store, &invocation, &cx);
    let (disposition, pair) = resolve_cache_lease(
        Some(observed),
        || Some(()),
        || panic!("an exact cached pair needs no new owner"),
    );
    assert_eq!(pair, Some(()));
    assert!(matches!(
        disposition,
        Some(LeaseAcquisition::AlreadyCompleted)
    ));
    let (_, stored) = store.lease(&invocation, &cx, KEY).unwrap();
    let stored = stored.unwrap();
    assert_eq!(stored.owner_token, first.owner_token);
    assert_eq!(stored.fencing_generation, first.fencing_generation);
    assert!(stored.is_completed);
    assert!(invocation.shutdown());
}

#[test]
fn optional_coordination_failure_does_not_invent_an_active_leader() {
    let (disposition, pair) = resolve_cache_lease(None, || None::<()>, || panic!("no lease"));
    assert!(disposition.is_none() && pair.is_none());
    let (disposition, pair) = resolve_cache_lease(
        Some(LeaseAcquisition::AlreadyCompleted),
        || None::<()>,
        || None,
    );
    assert!(disposition.is_none() && pair.is_none());
}

#[test]
fn a_first_generation_owner_keeps_the_initial_cache_miss() {
    let (invocation, cx, store) = fixture();
    let (_, first) = store.acquire_lease(&invocation, &cx, KEY, false).unwrap();
    let (disposition, pair) = resolve_cache_lease::<()>(
        Some(first),
        || panic!("a first owner has no predecessor to recheck"),
        || panic!("a first owner already holds its lease"),
    );
    assert!(matches!(disposition, Some(LeaseAcquisition::Leading(_))));
    assert!(pair.is_none());
    assert!(invocation.shutdown());
}

#[test]
fn a_rival_pair_committed_between_miss_and_new_leadership_is_reused() {
    let directory = support::private_store_dir("pipeline-rival-completed-pair");
    let (invocation, cx, store) = fixture_in(directory.clone());
    let (store, observed, _) = observed_completion(store, &invocation, &cx);
    let slot = [51; 32];
    let wide = RequestFingerprint::from_bytes([52; 32]);
    let rerank = RequestFingerprint::from_bytes([53; 32]);
    let mut lookups = 0;
    let mut new_owner_store = None;

    let (disposition, pair) = resolve_cache_lease(
        Some(observed),
        || {
            lookups += 1;
            let CacheOpen::Ready(reader) = open_cache(
                &invocation,
                &cx,
                CacheAccess::ExistingOnly,
                CacheLocation::Directory(directory.clone()),
            )
            .unwrap() else {
                panic!("cache must exist");
            };
            let (reader, first) = reader
                .response(&invocation, &cx, slot, RequestStage::Wide, wide)
                .unwrap();
            let first = first?;
            let (_, second) = reader
                .response(&invocation, &cx, slot, RequestStage::Rerank, rerank)
                .unwrap();
            Some((first.response_bytes, second?.response_bytes))
        },
        || {
            // The first lookup missed. A rival reacquires and publishes both
            // stages with its lease, all before our own refresh acquires.
            let (store, rival) = store.acquire_lease(&invocation, &cx, KEY, true).unwrap();
            let now = super::wall_clock_ms();
            let entry = |stage, request_fingerprint, body: &[u8]| CachedResponseEntry {
                stage,
                request_fingerprint,
                response_bytes: body.to_vec(),
                received_at_unix_ms: now,
                ttl_seconds: 600,
                model: "jev-test".into(),
                model_revision: None,
                original_usage: crate::jev::codec::Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                },
                attempt_id: None,
            };
            let store = store
                .publish_evaluation(
                    &invocation,
                    &cx,
                    slot,
                    entry(RequestStage::Wide, wide, b"rival wide"),
                    Some(entry(RequestStage::Rerank, rerank, b"rival rerank")),
                    Some((directory.join(crate::storage::CACHE_FILE), leading(rival))),
                )
                .unwrap();
            let (store, acquired) = store.acquire_lease(&invocation, &cx, KEY, true).unwrap();
            new_owner_store = Some(store);
            Some(acquired)
        },
    );
    assert_eq!(
        lookups, 2,
        "refresh must check once on each side of acquisition"
    );
    assert_eq!(
        pair,
        Some((b"rival wide".to_vec(), b"rival rerank".to_vec()))
    );
    let owner = leading(disposition.unwrap());
    assert_eq!(owner.fencing_generation.as_u64(), 3);
    let (_, completion) = new_owner_store
        .unwrap()
        .complete_lease(&invocation, &cx, owner)
        .unwrap();
    assert_eq!(completion, PublishOutcome::Published);
    assert!(invocation.shutdown());
}
