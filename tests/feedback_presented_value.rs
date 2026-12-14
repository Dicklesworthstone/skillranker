#![cfg(unix)]
//! Corrective feedback measures the advice that was actually shown, and a later
//! explicit revision updates that same usefulness and provider-cost cohort.

mod support;

use skillranker::limits::DurationMillis;
use skillranker::runtime::{EntryClock, ProcessInvocation};
use skillranker::storage::ledger::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn candidate(skill_id: &str, rank: u32) -> NewRankingCandidate {
    NewRankingCandidate {
        event_id: "corrected-turn".into(),
        stage: CandidateStage::Rerank,
        skill_id: skill_id.into(),
        skill_version: format!("hash-{skill_id}"),
        raw_probability: Some(0.8),
        normalized_probability: Some(0.8),
        fit_score: Some(0.9),
        rank_score: Some(0.9),
        rank_position: Some(rank),
        excluded: false,
        exclusion_reason: None,
    }
}

fn report(store: &LedgerStore) -> StatsValueReport {
    store.query_value_stats(0, now_ms() as i64, true).unwrap()
}

fn assert_matched_cost(stats: &StatsValueReport, useful_turns: u64) {
    assert_eq!(stats.provider.total_attempts, 1);
    assert_eq!(stats.provider.judged_cohort_attempts, 1);
    assert_eq!(stats.provider.judged_cohort_known_tokens, 80);
    assert_eq!(stats.provider.judged_cohort_unknown_usage_attempts, 0);
    assert_eq!(stats.provider.judged_turns_without_recorded_attempts, 0);
    assert_eq!(stats.provider.judged_turns_served_from_cache, 0);
    assert_eq!(stats.provider.cache_served_events, 0);
    assert_eq!(stats.provider.cache_lookup_events, 1);
    assert_eq!(
        stats.provider.tokens_per_useful_suggestion,
        (useful_turns == 1).then_some(80.0)
    );
}

#[test]
fn paired_corrections_and_revisions_follow_the_actually_presented_advice() {
    // The full historical roster permits an alternative outside the shortlist.
    // A hook only shows rank 1; the CLI also shows its retained rank 2 result.
    for (channel, alternative_rank, initially_useful) in [
        ("advisory-hook", Some(2), 0),
        ("cli", None, 0),
        ("cli", Some(2), 1),
    ] {
        let location =
            LedgerLocation::Directory(support::private_store_dir("feedback-presented-value"));
        let clock = EntryClock::capture_with(
            DurationMillis::new("test", 30_000, 30_000).unwrap(),
            DurationMillis::new("cleanup", 500, 30_000).unwrap(),
        )
        .unwrap();
        let inv = ProcessInvocation::from_clock_with_blocking_pool(clock, 1, 4).unwrap();
        let cx = inv.request_cx().unwrap();
        init_ledger(&inv, &cx, location.clone()).unwrap();
        let mut store = match open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location).unwrap()
        {
            LedgerOpen::Ready(store) => store,
            other => panic!("expected ready ledger: {other:?}"),
        };
        let created_at = now_ms().saturating_sub(1_000);
        let members: Vec<SnapshotMember> = ["original", "alternative"]
            .into_iter()
            .map(|skill_id| SnapshotMember {
                skill_id: skill_id.into(),
                invocation_name: Some(skill_id.into()),
                content_hash: Some(format!("hash-{skill_id}")),
                source: "workspace".into(),
                eligible: true,
                exclusion_reason: None,
                aliases: Vec::new(),
            })
            .collect();
        let snapshot = NewRosterSnapshot {
            snapshot_id: "correction-roster".into(),
            workspace_root: "/fixture/workspace".into(),
            adapter: "claude_code".into(),
            total_candidates: 2,
            eligible_candidates: 2,
            membership_coverage: MembershipCoverage::Complete,
            members_json: serde_json::to_string(&members).unwrap(),
            created_at_unix_ms: created_at,
        };
        let event = NewRankingEvent {
            event_id: "corrected-turn".into(),
            verified_delivery_key: Some("corrected-delivery".into()),
            workspace_root: "/fixture/workspace".into(),
            session_id: "corrected-session".into(),
            agent_branch: "main".into(),
            mode_channel: channel.into(),
            policy_version: "v1".into(),
            schema_version: 1,
            decision: DecisionKind::Ranked,
            reason: "eligible".into(),
            exposure_state: ExposureState::Emitted,
            elapsed_ms: 100,
            created_at_unix_ms: created_at,
            input_tokens: Some(60),
            output_tokens: Some(20),
            snapshot_id: Some(snapshot.snapshot_id.clone()),
        };
        let mut candidates = vec![candidate("original", 1)];
        if let Some(rank) = alternative_rank {
            candidates.push(candidate("alternative", rank));
        }
        let attempt = NewProviderAttempt {
            attempt_id: "corrected-attempt".into(),
            owner_event_id: event.event_id.clone(),
            stage: CandidateStage::Rerank,
            request_fingerprint: "fixture-request".into(),
            admitted_at_unix_ms: created_at + 10,
            sent_at_unix_ms: Some(created_at + 20),
            completed_at_unix_ms: Some(created_at + 100),
            status: AttemptStatus::Completed,
            input_tokens: Some(60),
            output_tokens: Some(20),
            http_status: Some(200),
            error_kind: None,
        };
        let evidence = RankingEvidence {
            cache_status: Some(CacheLookupStatus::Miss),
            ..RankingEvidence::default()
        };
        let stamp = store.stamp();
        store
            .record_ranking_event_with_evidence(
                inv.clock(),
                &cx,
                &event,
                &candidates,
                Some(&snapshot),
                &[attempt],
                Some(&evidence),
                stamp,
            )
            .unwrap();

        let correction = PairedCorrectionRequest {
            event_id: event.event_id.clone(),
            original_skill_id: "original".into(),
            alternative_skill_id: "alternative".into(),
            reason_code: Some("wrong-task".into()),
            provenance: Some("fixture-reviewer".into()),
            expected_version: None,
        };
        let stamp = store.stamp();
        let (outcome, corrected_stamp) = store
            .record_paired_correction(inv.clock(), &cx, &correction, stamp)
            .unwrap();
        assert!(matches!(outcome, FeedbackOutcome::PairedCorrection { .. }));
        assert_eq!(corrected_stamp.data_generation, stamp.data_generation + 1);

        let corrected = report(&store);
        assert_eq!(corrected.turns.emitted_suggestions, 1);
        assert_eq!(corrected.judgments.total_judgments, 2);
        assert_eq!(corrected.judgments.useful, 1);
        assert_eq!(corrected.judgments.harmful, 1);
        assert_eq!(corrected.judgments.judged_emitted_events, 1);
        assert_eq!(corrected.judgments.known_judged_emitted_events, 1);
        assert_eq!(corrected.judgments.useful_emitted_events, initially_useful);
        assert_eq!(corrected.judgments.unknown_judged_emitted_events, 0);
        assert_eq!(corrected.judgments.unjudged_emitted_events, 0);
        assert_eq!(
            corrected.judgments.judged_presented_skills,
            1 + initially_useful
        );
        assert_eq!(corrected.judgments.unknown_presented_skill_judgments, 0);
        assert_eq!(corrected.judgments.label_coverage_rate, Some(1.0));
        let alternative = corrected
            .by_skill
            .as_ref()
            .unwrap()
            .iter()
            .find(|skill| skill.skill_id == "alternative")
            .expect("raw alternative feedback remains available");
        assert_eq!(alternative.judged_useful, 1);
        assert_matched_cost(&corrected, initially_useful);

        // Revising the shown original to unknown cannot borrow the hidden
        // alternative's useful label. A shown CLI alternative remains useful.
        let mut revision = SingleFeedbackRequest {
            event_id: event.event_id.clone(),
            skill_id: "original".into(),
            verdict: JudgmentLabel::Neutral,
            reason_code: None,
            provenance: Some("fixture-reviewer-revision".into()),
            expected_version: Some(1),
        };
        let stamp = store.stamp();
        let (_, revised_stamp) = store
            .record_single_feedback(inv.clock(), &cx, &revision, stamp)
            .unwrap();
        assert_eq!(revised_stamp.data_generation, stamp.data_generation + 1);
        let unresolved = report(&store);
        assert_eq!(unresolved.judgments.total_judgments, 2);
        assert_eq!(unresolved.judgments.harmful, 0);
        assert_eq!(unresolved.judgments.neutral, 1);
        assert_eq!(unresolved.judgments.judged_emitted_events, 1);
        assert_eq!(
            unresolved.judgments.known_judged_emitted_events,
            initially_useful
        );
        assert_eq!(unresolved.judgments.useful_emitted_events, initially_useful);
        assert_eq!(
            unresolved.judgments.unknown_judged_emitted_events,
            1 - initially_useful
        );
        assert_eq!(unresolved.judgments.unknown_presented_skill_judgments, 1);
        assert_matched_cost(&unresolved, initially_useful);

        // An explicit subsequent positive revision of the shown skill may
        // count as useful; the matched cost stays attached to the same turn.
        revision.verdict = JudgmentLabel::Useful;
        revision.expected_version = Some(2);
        let stamp = store.stamp();
        store
            .record_single_feedback(inv.clock(), &cx, &revision, stamp)
            .unwrap();
        let positive = report(&store);
        assert_eq!(positive.judgments.total_judgments, 2);
        assert_eq!(positive.judgments.useful, 2);
        assert_eq!(positive.judgments.harmful, 0);
        assert_eq!(positive.judgments.neutral, 0);
        assert_eq!(positive.judgments.known_judged_emitted_events, 1);
        assert_eq!(positive.judgments.useful_emitted_events, 1);
        assert_eq!(positive.judgments.unknown_judged_emitted_events, 0);
        assert_eq!(positive.judgments.unknown_presented_skill_judgments, 0);
        assert_matched_cost(&positive, 1);
        assert_eq!(
            store
                .get_judgment(inv.clock(), &cx, &event.event_id, "original")
                .unwrap()
                .unwrap()
                .label_version,
            3
        );
        drop(store);
        assert!(inv.shutdown());
    }
}
