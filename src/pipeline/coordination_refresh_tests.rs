//! Deterministic interleaving at the pipeline's completed-lease boundary.
//! The real qualified SQLite store supplies every lease observation. Provider
//! zero-attempt deadlines, cache reuse and no-cache controls for the shared
//! follower path are exercised by tests/real_rank_coordination.rs.

use super::refresh_completed_lease;
use crate::cache::{CoordinationKey, LeaderContext, LeaseAcquisition, PublishOutcome};
use crate::limits::DurationMillis;
use crate::runtime::{EntryClock, ProcessInvocation};
use crate::storage::{CacheAccess, CacheLocation, CacheOpen, CacheStore, open_cache};
use asupersync::Cx;

#[path = "../../tests/support/mod.rs"]
mod support;

const KEY: CoordinationKey = CoordinationKey::from_bytes([47; 32]);

fn fixture() -> (ProcessInvocation, Cx, CacheStore) {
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
        CacheLocation::Directory(support::private_store_dir("pipeline-completed-lease")),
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
    let disposition = refresh_completed_lease(Some(observed), false, || {
        let (store, refreshed) = store.acquire_lease(&invocation, &cx, KEY, true).unwrap();
        updated = Some(store);
        Some(refreshed)
    });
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
    let disposition = refresh_completed_lease(Some(observed), false, || {
        let (store, refreshed) = store.acquire_lease(&invocation, &cx, KEY, true).unwrap();
        updated = Some(store);
        Some(refreshed)
    });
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
    let disposition = refresh_completed_lease(Some(observed), true, || {
        panic!("an exact cached pair needs no new owner");
    });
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
    assert!(refresh_completed_lease(None, false, || panic!("no completed observation")).is_none());
    assert!(
        refresh_completed_lease(Some(LeaseAcquisition::AlreadyCompleted), false, || None).is_none()
    );
}
