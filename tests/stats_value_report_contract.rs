//! Contract and verification tests for `sr stats` value report,
//! operational metrics, observation attribution, provider attempt accounting,
//! and honest cohort disclosure.
//!
//! Required by sr-roadmap-l1i.6.13:
//! - Evaluated turns, emitted suggestions, valid abstentions, muted/suppressed output, operational failures.
//! - Latency summary: mean, median, p95, min, max.
//! - Distinct denominators across channels (cli, shadow, advisory, tui).
//! - Observations: observed loads, attempted loads, censored observations, attributed loads, unattributed loads.
//! - Suggestion adoption rate and observation coverage with honest caveats (adoption is not task success).
//! - Judged cohort: useful, harmful, neutral, distinct judged events, label coverage rate, useful ratio.
//! - Provider metrics: total attempts, completed/failed/unknown attempts, known tokens, unknown usage attempts.
//! - Cache-served events and cache hit rate.
//! - Cost per useful suggestion across judged cohort tokens/attempts; reports "not estimable" when useful == 0.
//! - Per-skill breakdown (--by-skill): top-1 recommendations, shortlist appearances, loads, judgments.
//! - Time window filtering (--since 7d, 24h, 30m, ISO timestamp).
//! - CLI output: JSON and human-readable table outputs.

use asupersync::Cx;
use skillranker::runtime::ProcessInvocation;
use skillranker::storage::ledger::*;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_private_dir(prefix: &str) -> PathBuf {
    let dir = PathBuf::from("/tmp").join(format!(
        "sr-stats-{}-{}-{}",
        prefix,
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)
        .expect("temp dir create");
    dir
}

fn test_invocation() -> (ProcessInvocation, Cx) {
    let invocation = ProcessInvocation::enter().expect("process invocation");
    let cx = invocation.request_cx().expect("request_cx");
    (invocation, cx)
}

fn snapshot_fixture(id: &str, created_at_unix_ms: u64) -> NewRosterSnapshot {
    NewRosterSnapshot {
        snapshot_id: id.into(),
        workspace_root: "/data/workspace".into(),
        adapter: "claude_code".into(),
        total_candidates: 3,
        eligible_candidates: 3,
        membership_coverage: MembershipCoverage::Complete,
        members_json: serde_json::json!([
            {
                "skill_id": "review", "invocation_name": "review",
                "content_hash": "hash-1", "source": "workspace",
                "eligible": true, "exclusion_reason": null
            },
            {
                "skill_id": "test_runner", "invocation_name": "test_runner",
                "content_hash": "hash-2", "source": "workspace",
                "eligible": true, "exclusion_reason": null
            },
            {
                "skill_id": "deploy", "invocation_name": "deploy",
                "content_hash": "hash-3", "source": "workspace",
                "eligible": true, "exclusion_reason": null
            }
        ])
        .to_string(),
        created_at_unix_ms,
    }
}

fn event_fixture(
    event_id: &str,
    channel: &str,
    decision: DecisionKind,
    exposure: ExposureState,
    elapsed_ms: u64,
    created_at_unix_ms: u64,
) -> NewRankingEvent {
    NewRankingEvent {
        event_id: event_id.into(),
        verified_delivery_key: Some(format!("deliv-{}", event_id)),
        workspace_root: "/data/workspace".into(),
        session_id: "sess-stats".into(),
        agent_branch: "main".into(),
        mode_channel: channel.into(),
        policy_version: "v1".into(),
        schema_version: 1,
        decision,
        reason: "eval".into(),
        exposure_state: exposure,
        elapsed_ms,
        created_at_unix_ms,
        input_tokens: Some(100),
        output_tokens: Some(50),
        snapshot_id: Some("snap-1".into()),
    }
}

fn candidate_fixture(
    event_id: &str,
    skill_id: &str,
    stage: CandidateStage,
    rank_pos: Option<u32>,
) -> NewRankingCandidate {
    NewRankingCandidate {
        event_id: event_id.into(),
        stage,
        skill_id: skill_id.into(),
        skill_version: "1.0.0".into(),
        raw_probability: Some(0.85),
        normalized_probability: Some(0.85),
        fit_score: Some(0.9),
        rank_score: Some(0.88),
        rank_position: rank_pos,
        excluded: false,
        exclusion_reason: None,
    }
}

fn attempt_fixture(
    attempt_id: &str,
    event_id: &str,
    in_tokens: Option<u64>,
    out_tokens: Option<u64>,
    status: AttemptStatus,
    created_at_unix_ms: u64,
) -> NewProviderAttempt {
    NewProviderAttempt {
        attempt_id: attempt_id.into(),
        owner_event_id: event_id.into(),
        stage: CandidateStage::Rerank,
        request_fingerprint: "req-fp".into(),
        admitted_at_unix_ms: created_at_unix_ms,
        sent_at_unix_ms: Some(created_at_unix_ms + 10),
        completed_at_unix_ms: Some(created_at_unix_ms + 100),
        status,
        input_tokens: in_tokens,
        output_tokens: out_tokens,
        http_status: Some(200),
        error_kind: None,
    }
}

fn cache_evidence(status: CacheLookupStatus) -> RankingEvidence {
    RankingEvidence {
        cache_status: Some(status),
        ..RankingEvidence::default()
    }
}

fn observation_fixture(
    obs_id: &str,
    skill_id: &str,
    evidence: EvidenceState,
    attr_event: Option<&str>,
    observed_at_unix_ms: u64,
) -> NewObservation {
    NewObservation {
        observation_id: obs_id.into(),
        source_event_key: format!("src-{}", obs_id),
        workspace_root: "/data/workspace".into(),
        session_id: "sess-stats".into(),
        agent_branch: "main".into(),
        attributed_event_id: attr_event.map(String::from),
        skill_id: skill_id.into(),
        evidence_state: evidence,
        observed_at_unix_ms,
    }
}

fn judgment_fixture(
    judgment_id: &str,
    event_id: &str,
    skill_id: &str,
    label: JudgmentLabel,
    created_at_unix_ms: u64,
) -> NewJudgment {
    NewJudgment {
        judgment_id: judgment_id.into(),
        attributed_event_id: event_id.into(),
        skill_id: skill_id.into(),
        label,
        label_version: 1,
        provenance: "contract_test".into(),
        created_at_unix_ms,
    }
}

#[test]
fn empty_ledger_stats_reports_clean_zeros_and_not_estimable() {
    let dir = temp_private_dir("empty");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());

    let _init = init_ledger(&inv, &cx, location.clone()).expect("init ledger");
    let report = ledger_stats(&inv, &cx, location, 0, false).expect("ledger_stats");

    assert_eq!(report.turns.total_evaluated, 0);
    assert_eq!(report.turns.emitted_suggestions, 0);
    assert_eq!(report.turns.valid_abstentions, 0);
    assert_eq!(report.turns.muted_or_suppressed, 0);
    assert_eq!(report.turns.operational_failures, 0);
    assert_eq!(report.turns.explicit_requirements, 0);
    assert!(report.turns.by_channel.is_empty());

    assert_eq!(report.latency.mean_ms, 0);
    assert_eq!(report.latency.measured_turns, 0);
    assert_eq!(report.latency.median_ms, 0);
    assert_eq!(report.latency.p95_ms, 0);
    assert_eq!(report.latency.p99_ms, 0);
    assert!(report.latency_by_channel.is_empty());
    assert_eq!(report.latency.min_ms, 0);
    assert_eq!(report.latency.max_ms, 0);

    assert_eq!(report.observations.total_observations, 0);
    assert_eq!(report.observations.observed_loads, 0);
    assert_eq!(report.observations.attempted_loads, 0);
    assert_eq!(report.observations.censored_observations, 0);
    assert_eq!(report.observations.attributed_loads, 0);
    assert_eq!(report.observations.unattributed_loads, 0);
    assert!(report.observations.observation_coverage.is_none());
    assert!(report.observations.suggestion_adoption_rate.is_none());
    assert!(!report.observations.caveat.is_empty());

    assert_eq!(report.judgments.total_judgments, 0);
    assert_eq!(report.judgments.useful, 0);
    assert_eq!(report.judgments.harmful, 0);
    assert_eq!(report.judgments.neutral, 0);
    assert_eq!(report.judgments.distinct_judged_events, 0);
    assert!(report.judgments.label_coverage_rate.is_none());
    assert!(report.judgments.useful_ratio_in_judged.is_none());

    assert_eq!(report.provider.total_attempts, 0);
    assert_eq!(report.provider.completed_attempts, 0);
    assert_eq!(report.provider.failed_attempts, 0);
    assert_eq!(report.provider.known_total_tokens, 0);
    assert_eq!(report.provider.unknown_usage_attempts, 0);
    assert_eq!(report.provider.cache_served_events, 0);
    assert_eq!(report.provider.cache_lookup_events, 0);
    assert_eq!(report.provider.cache_not_checked_events, 0);
    assert_eq!(report.provider.cache_unknown_events, 0);
    assert!(report.provider.cache_hit_rate.is_none());
    assert_eq!(
        report.provider.cost_per_useful_suggestion,
        "not estimable (0 confirmed useful emitted turns in judged cohort)"
    );
    assert!(report.provider.tokens_per_useful_suggestion.is_none());
    assert!(report.by_skill.is_none());
}

#[test]
fn mixed_cohorts_and_channels_preserve_distinct_denominators() {
    let dir = temp_private_dir("channels");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());
    let _init = init_ledger(&inv, &cx, location.clone()).expect("init ledger");

    let open =
        open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location.clone()).expect("open ledger");
    let mut store = match open {
        LedgerOpen::Ready(s) => s,
        _ => panic!("expected ready store"),
    };

    let stamp = store.stamp();
    let base_time = 1_000_000u64;
    store
        .record_roster_snapshot(
            inv.clock(),
            &cx,
            &snapshot_fixture("snap-1", base_time),
            stamp,
        )
        .expect("snap");

    // 1. CLI emitted suggestion
    let ev1 = event_fixture(
        "ev-cli-1",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base_time + 100,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev1, &[], None, &[], stamp)
        .expect("ev1");

    // 2. CLI valid abstention
    let ev2 = event_fixture(
        "ev-cli-2",
        "cli",
        DecisionKind::Abstain,
        ExposureState::Generated,
        20,
        base_time + 200,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev2, &[], None, &[], stamp)
        .expect("ev2");

    // 3. Shadow evaluated turn (muted)
    let ev3 = event_fixture(
        "ev-sh-1",
        "shadow",
        DecisionKind::Ranked,
        ExposureState::Generated,
        40,
        base_time + 300,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev3, &[], None, &[], stamp)
        .expect("ev3");

    // 4. Advisory hook operational failure (unavailable)
    let ev4 = event_fixture(
        "ev-adv-1",
        "advisory",
        DecisionKind::Unavailable,
        ExposureState::Generated,
        10,
        base_time + 400,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev4, &[], None, &[], stamp)
        .expect("ev4");

    // 5. CLI explicit requirement
    let ev5 = event_fixture(
        "ev-cli-3",
        "cli",
        DecisionKind::Explicit,
        ExposureState::Emitted,
        5,
        base_time + 500,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev5, &[], None, &[], stamp)
        .expect("ev5");

    drop(store);

    let report = ledger_stats(&inv, &cx, location, base_time as i64, false).expect("ledger_stats");

    assert_eq!(report.turns.total_evaluated, 5);
    assert_eq!(report.turns.emitted_suggestions, 2); // ev1 and ev5
    assert_eq!(report.turns.valid_abstentions, 1); // ev2
    assert_eq!(report.turns.muted_or_suppressed, 1); // ev3 (shadow)
    assert_eq!(report.turns.operational_failures, 1); // ev4 (unavailable)
    assert_eq!(report.turns.explicit_requirements, 1); // ev5

    // Distinct channel denominators
    assert_eq!(report.turns.by_channel.len(), 3); // cli, shadow, advisory
    let cli = report
        .turns
        .by_channel
        .iter()
        .find(|c| c.channel == "cli")
        .expect("cli channel");
    assert_eq!(cli.evaluated_turns, 3);
    assert_eq!(cli.emitted, 2);
    assert_eq!(cli.abstain, 1);
    assert_eq!(cli.muted, 0);

    let shadow = report
        .turns
        .by_channel
        .iter()
        .find(|c| c.channel == "shadow")
        .expect("shadow channel");
    assert_eq!(shadow.evaluated_turns, 1);
    assert_eq!(shadow.emitted, 0);
    assert_eq!(shadow.muted, 1);

    let advisory = report
        .turns
        .by_channel
        .iter()
        .find(|c| c.channel == "advisory")
        .expect("advisory channel");
    assert_eq!(advisory.evaluated_turns, 1);
    assert_eq!(advisory.unavailable, 1);
}

#[test]
fn latency_summary_computes_accurate_percentiles() {
    let dir = temp_private_dir("latency");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());
    let _init = init_ledger(&inv, &cx, location.clone()).expect("init ledger");

    let open =
        open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location.clone()).expect("open ledger");
    let mut store = match open {
        LedgerOpen::Ready(s) => s,
        _ => panic!("expected ready store"),
    };

    let stamp = store.stamp();
    let base_time = 1_000_000u64;
    store
        .record_roster_snapshot(
            inv.clock(),
            &cx,
            &snapshot_fixture("snap-1", base_time),
            stamp,
        )
        .expect("snap");

    // Insert 5 events with latencies: 10, 20, 30, 40, 100
    let latencies = [10, 20, 30, 40, 100];
    for (i, &lat) in latencies.iter().enumerate() {
        let ev = event_fixture(
            &format!("ev-lat-{}", i),
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            lat,
            base_time + (i as u64 * 100),
        );
        store
            .record_ranking_event_with_attempts(inv.clock(), &cx, &ev, &[], None, &[], stamp)
            .expect("ev");
    }

    drop(store);

    let report = ledger_stats(&inv, &cx, location, base_time as i64, false).expect("ledger_stats");
    assert_eq!(report.latency.min_ms, 10);
    assert_eq!(report.latency.max_ms, 100);
    assert_eq!(report.latency.median_ms, 30);
    assert_eq!(report.latency.mean_ms, 40); // (10+20+30+40+100) / 5 = 40
    assert_eq!(report.latency.p95_ms, 100);
    assert_eq!(report.latency.p99_ms, 100);
    assert_eq!(report.latency.measured_turns, 5);
}

#[test]
fn channel_latency_keeps_failures_and_excludes_unfinished_in_the_same_window() {
    let dir = temp_private_dir("channel-latency");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());
    init_ledger(&inv, &cx, location.clone()).expect("init ledger");
    let LedgerOpen::Ready(mut store) =
        open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location.clone()).expect("open ledger")
    else {
        panic!("expected ready store");
    };
    let stamp = store.stamp();
    let base = 1_000_000;
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");
    let mut events = Vec::new();
    // Enough samples to distinguish p95, p99 and max; reverse insertion order.
    for latency in (1..=100).rev() {
        events.push(event_fixture(
            &format!("cli-{latency}"),
            "cli",
            DecisionKind::Ranked,
            ExposureState::Generated,
            latency,
            base + latency,
        ));
    }
    for (id, channel, decision, elapsed, time, unfinished) in [
        (
            "shadow-fast",
            "shadow",
            DecisionKind::Abstain,
            10,
            base + 1,
            false,
        ),
        (
            "shadow-ranked",
            "shadow",
            DecisionKind::Ranked,
            30,
            base + 2,
            false,
        ),
        (
            "shadow-failure",
            "shadow",
            DecisionKind::Unavailable,
            900,
            base + 3,
            false,
        ),
        (
            "shadow-running",
            "shadow",
            DecisionKind::Unavailable,
            0,
            base + 4,
            true,
        ),
        (
            "tui-running",
            "tui",
            DecisionKind::Unavailable,
            123,
            base + 5,
            true,
        ),
        (
            "too-old",
            "shadow",
            DecisionKind::Ranked,
            90_000,
            base - 1,
            false,
        ),
        (
            "too-new",
            "shadow",
            DecisionKind::Ranked,
            99_000,
            base + 201,
            false,
        ),
    ] {
        let mut event = event_fixture(
            id,
            channel,
            decision,
            ExposureState::Generated,
            elapsed,
            time,
        );
        if unfinished {
            event.reason = IN_FLIGHT_REASON.into();
        }
        events.push(event);
    }
    for event in events {
        store
            .record_ranking_event_with_attempts(inv.clock(), &cx, &event, &[], None, &[], stamp)
            .expect("event");
    }
    let report = store
        .query_value_stats(base as i64, base as i64 + 200, false)
        .expect("stats");
    assert_eq!(report.turns.total_evaluated, 105);
    assert_eq!(report.latency.measured_turns, 103);
    assert_eq!(report.latency.excluded_unfinished, 2);
    assert_eq!(
        report.latency.max_ms, 900,
        "finished failures remain measured"
    );
    assert_eq!(report.latency_by_channel.len(), 3);
    let cli = &report.latency_by_channel[0];
    assert_eq!(cli.channel, "cli");
    assert_eq!(cli.latency.measured_turns, 100);
    assert_eq!(cli.latency.mean_ms, 50);
    assert_eq!(
        cli.latency.median_ms, 51,
        "preserve the upper-middle median"
    );
    assert_eq!(cli.latency.p95_ms, 95);
    assert_eq!(cli.latency.p99_ms, 99);
    assert_eq!(cli.latency.max_ms, 100);
    let shadow = &report.latency_by_channel[1];
    assert_eq!(shadow.channel, "shadow");
    assert_eq!(shadow.latency.measured_turns, 3);
    assert_eq!(shadow.latency.excluded_unfinished, 1);
    assert_eq!(shadow.latency.mean_ms, 313);
    assert_eq!(shadow.latency.median_ms, 30);
    assert_eq!(shadow.latency.p99_ms, 900);
    let tui = &report.latency_by_channel[2];
    assert_eq!(tui.channel, "tui");
    assert_eq!(tui.latency.measured_turns, 0);
    assert_eq!(tui.latency.excluded_unfinished, 1);
    assert_eq!(
        tui.latency.p99_ms, 0,
        "placeholder durations are never samples"
    );
    assert_eq!(
        report
            .latency_by_channel
            .iter()
            .map(|c| c.latency.measured_turns)
            .sum::<u64>(),
        103
    );
    assert_eq!(
        report
            .latency_by_channel
            .iter()
            .map(|c| c.latency.excluded_unfinished)
            .sum::<u64>(),
        2
    );
    drop(store);

    for format in ["--json", "--table"] {
        let output = Command::new(env!("CARGO_BIN_EXE_sr"))
            .args(["stats", "--dir"])
            .arg(&dir)
            .arg(format)
            .output()
            .expect("stats CLI");
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if format == "--json" {
            let report: StatsValueReport = serde_json::from_slice(&output.stdout).expect("report");
            assert_eq!(report.latency.measured_turns, 105);
            assert_eq!(report.latency.excluded_unfinished, 2);
            assert_eq!(report.latency_by_channel[0].latency.p99_ms, 99);
            assert_eq!(report.latency_by_channel[1].latency.p99_ms, 99_000);
        } else {
            let table = String::from_utf8(output.stdout).expect("table");
            assert!(table.contains("[cli] measured: 100, unfinished: 0"));
            assert!(table.contains("[shadow] measured: 5, unfinished: 1"));
            assert!(table.contains("[tui] measured: 0, unfinished: 1"));
            assert!(table.contains("P99: 99 ms"));
            assert!(table.contains("cold-start/TLS strata and memory are not recorded"));
        }
    }
}

#[test]
fn provider_metrics_tracks_tokens_and_cache_served_events() {
    let dir = temp_private_dir("provider");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());
    let _init = init_ledger(&inv, &cx, location.clone()).expect("init ledger");

    let open =
        open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location.clone()).expect("open ledger");
    let mut store = match open {
        LedgerOpen::Ready(s) => s,
        _ => panic!("expected ready store"),
    };

    let stamp = store.stamp();
    let base_time = 1_000_000u64;
    store
        .record_roster_snapshot(
            inv.clock(),
            &cx,
            &snapshot_fixture("snap-1", base_time),
            stamp,
        )
        .expect("snap");

    // Event 1: has 2 attempts (one completed with tokens, one failed)
    let ev1 = event_fixture(
        "ev-p1",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base_time + 100,
    );
    let att1 = attempt_fixture(
        "att-1",
        "ev-p1",
        Some(120),
        Some(80),
        AttemptStatus::Completed,
        base_time + 100,
    );
    let att2 = attempt_fixture(
        "att-2",
        "ev-p1",
        None,
        None,
        AttemptStatus::Failed,
        base_time + 110,
    );
    store
        .record_ranking_event_with_evidence(
            inv.clock(),
            &cx,
            &ev1,
            &[],
            None,
            &[att1, att2],
            Some(&cache_evidence(CacheLookupStatus::Miss)),
            stamp,
        )
        .expect("ev1");

    // Event 2: has 1 attempt with unknown usage (status completed, but tokens None)
    let ev2 = event_fixture(
        "ev-p2",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        30,
        base_time + 200,
    );
    let att3 = attempt_fixture(
        "att-3",
        "ev-p2",
        None,
        None,
        AttemptStatus::Unknown,
        base_time + 200,
    );
    store
        .record_ranking_event_with_evidence(
            inv.clock(),
            &cx,
            &ev2,
            &[],
            None,
            &[att3],
            Some(&cache_evidence(CacheLookupStatus::Miss)),
            stamp,
        )
        .expect("ev2");

    // Event 3: observed cache consumption, with no new attempts.
    let ev3 = event_fixture(
        "ev-p3",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        2,
        base_time + 300,
    );
    store
        .record_ranking_event_with_evidence(
            inv.clock(),
            &cx,
            &ev3,
            &[],
            None,
            &[],
            Some(&cache_evidence(CacheLookupStatus::Hit)),
            stamp,
        )
        .expect("ev3");

    drop(store);

    let report = ledger_stats(&inv, &cx, location, base_time as i64, false).expect("ledger_stats");

    assert_eq!(report.provider.total_attempts, 3);
    assert_eq!(report.provider.completed_attempts, 1);
    assert_eq!(report.provider.failed_attempts, 1);
    assert_eq!(report.provider.unknown_attempts, 1);
    assert_eq!(report.provider.known_input_tokens, 120);
    assert_eq!(report.provider.known_output_tokens, 80);
    assert_eq!(report.provider.known_total_tokens, 200);
    assert_eq!(report.provider.unknown_usage_attempts, 2); // att2 and att3 have NULL tokens
    assert_eq!(report.provider.cache_served_events, 1); // ev3
    assert_eq!(report.provider.cache_lookup_events, 3);
    assert_eq!(report.provider.cache_unknown_events, 0);
    // Cache hit rate = 1 confirmed hit / 3 actual lookups = 0.333...
    let hit_rate = report.provider.cache_hit_rate.expect("cache_hit_rate");
    assert!((hit_rate - 1.0 / 3.0).abs() < 0.001);
}

#[test]
fn observations_and_adoption_rate_tracked_with_caveats() {
    let dir = temp_private_dir("obs");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());
    let _init = init_ledger(&inv, &cx, location.clone()).expect("init ledger");

    let open =
        open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location.clone()).expect("open ledger");
    let mut store = match open {
        LedgerOpen::Ready(s) => s,
        _ => panic!("expected ready store"),
    };

    let stamp = store.stamp();
    let base_time = 1_000_000u64;
    store
        .record_roster_snapshot(
            inv.clock(),
            &cx,
            &snapshot_fixture("snap-1", base_time),
            stamp,
        )
        .expect("snap");

    // 2 emitted events
    let ev1 = event_fixture(
        "ev-o1",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base_time + 100,
    );
    let cand1 = candidate_fixture("ev-o1", "review", CandidateStage::Rerank, Some(1));
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev1, &[cand1], None, &[], stamp)
        .expect("ev1");

    let ev2 = event_fixture(
        "ev-o2",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base_time + 200,
    );
    let cand2 = candidate_fixture("ev-o2", "test_runner", CandidateStage::Rerank, Some(1));
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev2, &[cand2], None, &[], stamp)
        .expect("ev2");

    // Observations:
    // 1 attributed load to ev1
    let o1 = observation_fixture(
        "obs-1",
        "review",
        EvidenceState::Loaded,
        Some("ev-o1"),
        base_time + 150,
    );
    // 1 unattributed load
    let o2 = observation_fixture(
        "obs-2",
        "deploy",
        EvidenceState::Loaded,
        None,
        base_time + 160,
    );
    // 1 attempted load
    let o3 = observation_fixture(
        "obs-3",
        "review",
        EvidenceState::Attempted,
        None,
        base_time + 170,
    );
    // 1 censored observation
    let o4 = observation_fixture(
        "obs-4",
        "review",
        EvidenceState::Censored,
        None,
        base_time + 180,
    );

    for observation in [o1, o2, o3, o4] {
        store
            .record_observation(inv.clock(), &cx, &observation, stamp)
            .expect("record observations");
    }

    drop(store);

    let report = ledger_stats(&inv, &cx, location, base_time as i64, false).expect("ledger_stats");

    assert_eq!(report.observations.total_observations, 4);
    assert_eq!(report.observations.observed_loads, 2);
    assert_eq!(report.observations.attempted_loads, 1);
    assert_eq!(report.observations.censored_observations, 1);
    assert_eq!(report.observations.attributed_loads, 1);
    assert_eq!(report.observations.unattributed_loads, 1);

    // Adoption rate = 1 attributed load / 2 emitted suggestions = 0.5
    assert_eq!(report.observations.suggestion_adoption_rate, Some(0.5));
    // Observation coverage = 1 loaded with known attribution / 2 total loaded = 0.5
    assert_eq!(report.observations.observation_coverage, Some(0.5));
    assert!(
        report
            .observations
            .caveat
            .contains("adoption is not task success")
    );
}

#[test]
fn suggestion_adoption_counts_distinct_emissions_not_repeated_loads() {
    let (inv, cx) = test_invocation();
    let (_, mut store) = ready_store("adoption-distinct", &inv, &cx);
    let stamp = store.stamp();
    let base = 1_000_000;
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");
    for (id, decision, exposure, stage) in [
        (
            "adopted",
            DecisionKind::Explicit,
            ExposureState::Acknowledged,
            CandidateStage::Wide,
        ),
        (
            "unadopted",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            CandidateStage::Rerank,
        ),
    ] {
        let event = event_fixture(id, "cli", decision, exposure, 50, base + 100);
        let candidates = [
            candidate_fixture(id, "review", stage, Some(1)),
            candidate_fixture(id, "test_runner", stage, Some(2)),
        ];
        store
            .record_ranking_event_with_attempts(
                inv.clock(),
                &cx,
                &event,
                &candidates,
                None,
                &[],
                stamp,
            )
            .expect("event");
    }
    for (id, skill) in [
        ("first", "review"),
        ("repeat", "review"),
        ("other-skill", "test_runner"),
    ] {
        store
            .record_observation(
                inv.clock(),
                &cx,
                &observation_fixture(
                    id,
                    skill,
                    EvidenceState::Loaded,
                    Some("adopted"),
                    base + 200,
                ),
                stamp,
            )
            .expect("load");
    }
    let report = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("stats");
    assert_eq!(report.turns.emitted_suggestions, 2);
    assert_eq!(report.observations.attributed_loads, 3);
    assert_eq!(report.observations.observation_coverage, Some(1.0));
    assert_eq!(report.observations.suggestion_adoption_rate, Some(0.5));
}

#[test]
fn suggestion_adoption_matches_the_emission_time_window() {
    let (inv, cx) = test_invocation();
    let (_, mut store) = ready_store("adoption-window", &inv, &cx);
    let stamp = store.stamp();
    let base = 1_000_000;
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");
    for (id, time) in [
        ("old", base + 100),
        ("current", base + 600),
        ("no-load", base + 700),
    ] {
        let event = event_fixture(
            id,
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            50,
            time,
        );
        store
            .record_ranking_event_with_attempts(
                inv.clock(),
                &cx,
                &event,
                &[candidate_fixture(
                    id,
                    "review",
                    CandidateStage::Rerank,
                    Some(1),
                )],
                None,
                &[],
                stamp,
            )
            .expect("event");
    }
    for (id, event) in [("old-load", "old"), ("current-load", "current")] {
        store
            .record_observation(
                inv.clock(),
                &cx,
                &observation_fixture(id, "review", EvidenceState::Loaded, Some(event), base + 800),
                stamp,
            )
            .expect("load");
    }
    let report = store
        .query_value_stats((base + 500) as i64, (base + 1_000) as i64, false)
        .expect("stats");
    assert_eq!(report.turns.emitted_suggestions, 2);
    assert_eq!(report.observations.attributed_loads, 2);
    assert_eq!(report.observations.suggestion_adoption_rate, Some(0.5));
}

#[test]
fn adoption_excludes_historical_attribution_to_unpublished_hook_runner_ups() {
    let (inv, cx) = test_invocation();
    let (_, mut store) = ready_store("adoption-hook-publication", &inv, &cx);
    let stamp = store.stamp();
    let base = 1_000_000;
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .unwrap();
    for (id, channel, decision, stage) in [
        (
            "advisory",
            "advisory-hook",
            DecisionKind::Ranked,
            CandidateStage::Rerank,
        ),
        (
            "legacy",
            "hook",
            DecisionKind::Ranked,
            CandidateStage::Rerank,
        ),
        ("cli", "cli", DecisionKind::Ranked, CandidateStage::Rerank),
        (
            "explicit",
            "advisory-hook",
            DecisionKind::Explicit,
            CandidateStage::Wide,
        ),
    ] {
        let event = event_fixture(id, channel, decision, ExposureState::Emitted, 20, base);
        let candidates = [
            candidate_fixture(id, "review", stage, Some(1)),
            candidate_fixture(id, "deploy", stage, Some(2)),
        ];
        store
            .record_ranking_event_with_attempts(
                inv.clock(),
                &cx,
                &event,
                &candidates,
                None,
                &[],
                stamp,
            )
            .unwrap();
        let load = observation_fixture(id, "deploy", EvidenceState::Loaded, Some(id), base + 1);
        store
            .record_observation(inv.clock(), &cx, &load, stamp)
            .unwrap();
    }
    let report = store
        .query_value_stats(base as i64, (base + 2) as i64, false)
        .unwrap();
    assert_eq!(report.observations.observed_loads, 4);
    assert_eq!(report.turns.emitted_suggestions, 4);
    assert_eq!(report.observations.suggestion_adoption_rate, Some(0.5));
}

#[test]
fn suggestion_adoption_requires_a_qualifying_load_for_an_emitted_candidate() {
    let (inv, cx) = test_invocation();
    let (_, mut store) = ready_store("adoption-qualified", &inv, &cx);
    let stamp = store.stamp();
    let base = 1_000_000;
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");
    let event = event_fixture(
        "target",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base + 100,
    );
    let mut excluded = candidate_fixture("target", "deploy", CandidateStage::Rerank, Some(2));
    excluded.excluded = true;
    excluded.exclusion_reason = Some("excluded".into());
    let candidates = [
        candidate_fixture("target", "review", CandidateStage::Rerank, Some(1)),
        excluded,
        candidate_fixture("target", "test_runner", CandidateStage::Wide, Some(3)),
    ];
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &event, &candidates, None, &[], stamp)
        .expect("event");
    for (id, skill, evidence, time) in [
        ("attempt", "review", EvidenceState::Attempted, base + 200),
        ("censored", "review", EvidenceState::Censored, base + 200),
        ("future", "review", EvidenceState::Loaded, base + 2_000),
        (
            "before-emission",
            "review",
            EvidenceState::Loaded,
            base + 50,
        ),
        ("excluded", "deploy", EvidenceState::Loaded, base + 200),
        (
            "wrong-stage",
            "test_runner",
            EvidenceState::Loaded,
            base + 200,
        ),
        ("not-returned", "unknown", EvidenceState::Loaded, base + 200),
    ] {
        store
            .record_observation(
                inv.clock(),
                &cx,
                &observation_fixture(id, skill, evidence, Some("target"), time),
                stamp,
            )
            .expect("nonqualifying observation");
    }
    for (id, scope) in [
        ("foreign-workspace", 0),
        ("foreign-session", 1),
        ("foreign-branch", 2),
    ] {
        let mut load = observation_fixture(
            id,
            "review",
            EvidenceState::Loaded,
            Some("target"),
            base + 200,
        );
        match scope {
            0 => load.workspace_root = "/other/workspace".into(),
            1 => load.session_id = "other-session".into(),
            _ => load.agent_branch = "other-branch".into(),
        }
        store
            .record_observation(inv.clock(), &cx, &load, stamp)
            .expect("foreign observation");
    }
    let report = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("stats");
    assert_eq!(report.turns.emitted_suggestions, 1);
    assert_eq!(report.observations.attributed_loads, 7);
    assert_eq!(report.observations.suggestion_adoption_rate, Some(0.0));
    store
        .record_observation(
            inv.clock(),
            &cx,
            &observation_fixture(
                "valid",
                "review",
                EvidenceState::Loaded,
                Some("target"),
                base + 200,
            ),
            stamp,
        )
        .expect("qualifying load");
    let report = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("stats after load");
    assert_eq!(report.observations.suggestion_adoption_rate, Some(1.0));
}

#[test]
fn label_coverage_counts_distinct_judged_emissions_in_the_emission_cohort() {
    let (inv, cx) = test_invocation();
    let (_, mut store) = ready_store("label-coverage-cohort", &inv, &cx);
    let stamp = store.stamp();
    let base = 1_000_000;
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");
    for (id, decision, exposure) in [
        ("judged", DecisionKind::Ranked, ExposureState::Emitted),
        (
            "unjudged",
            DecisionKind::Explicit,
            ExposureState::Acknowledged,
        ),
        ("shadow", DecisionKind::Ranked, ExposureState::Generated),
        ("abstained", DecisionKind::Abstain, ExposureState::Generated),
    ] {
        store
            .record_ranking_event_with_attempts(
                inv.clock(),
                &cx,
                &event_fixture(id, "cli", decision, exposure, 50, base + 100),
                &[candidate_fixture(
                    id,
                    "review",
                    if decision == DecisionKind::Explicit { CandidateStage::Wide } else { CandidateStage::Rerank },
                    Some(1),
                )],
                None,
                &[],
                stamp,
            )
            .expect("event");
    }
    for (id, event, skill, label) in [
        ("first", "judged", "review", JudgmentLabel::Useful),
        ("second", "judged", "test_runner", JudgmentLabel::Harmful),
        ("shadow-label", "shadow", "review", JudgmentLabel::Neutral),
        (
            "abstained-label",
            "abstained",
            "review",
            JudgmentLabel::Useful,
        ),
    ] {
        store
            .record_judgment(
                inv.clock(),
                &cx,
                &judgment_fixture(id, event, skill, label, base + 200),
                stamp,
            )
            .expect("judgment");
    }
    let report = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("stats");
    assert_eq!(report.turns.emitted_suggestions, 2);
    assert_eq!(report.judgments.total_judgments, 4);
    assert_eq!(report.judgments.distinct_judged_events, 3);
    assert_eq!(report.judgments.useful, 2);
    assert_eq!(report.judgments.harmful, 1);
    assert_eq!(report.judgments.neutral, 1);
    assert_eq!(report.judgments.useful_ratio_in_judged, Some(0.5));
    assert_eq!(report.judgments.label_coverage_rate, Some(0.5));
}

#[test]
fn label_coverage_distinguishes_no_emissions_from_unjudged_emissions() {
    let (inv, cx) = test_invocation();
    let (_, mut store) = ready_store("label-coverage-denominator", &inv, &cx);
    let stamp = store.stamp();
    let base = 1_000_000;
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");
    store
        .record_ranking_event_with_attempts(
            inv.clock(),
            &cx,
            &event_fixture(
                "shadow",
                "shadow",
                DecisionKind::Ranked,
                ExposureState::Generated,
                50,
                base + 100,
            ),
            &[],
            None,
            &[],
            stamp,
        )
        .expect("shadow event");
    store
        .record_judgment(
            inv.clock(),
            &cx,
            &judgment_fixture(
                "shadow-label",
                "shadow",
                "review",
                JudgmentLabel::Useful,
                base + 200,
            ),
            stamp,
        )
        .expect("judgment");
    let before = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("stats without emissions");
    assert_eq!(before.judgments.total_judgments, 1);
    assert_eq!(before.judgments.label_coverage_rate, None);

    store
        .record_ranking_event_with_attempts(
            inv.clock(),
            &cx,
            &event_fixture(
                "unjudged",
                "cli",
                DecisionKind::Explicit,
                ExposureState::Acknowledged,
                50,
                base + 300,
            ),
            &[candidate_fixture("unjudged", "review", CandidateStage::Wide, Some(1))],
            None,
            &[],
            stamp,
        )
        .expect("emitted event");
    let after = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("stats with unjudged emission");
    assert_eq!(after.turns.emitted_suggestions, 1);
    assert_eq!(after.judgments.total_judgments, 1);
    assert_eq!(after.judgments.distinct_judged_events, 1);
    assert_eq!(after.judgments.label_coverage_rate, Some(0.0));
    store
        .record_judgment(
            inv.clock(),
            &cx,
            &judgment_fixture(
                "emitted-label",
                "unjudged",
                "review",
                JudgmentLabel::Useful,
                base + 400,
            ),
            stamp,
        )
        .expect("explicit emission judgment");
    let judged = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("stats with judged explicit emission");
    assert_eq!(judged.judgments.total_judgments, 2);
    assert_eq!(judged.judgments.label_coverage_rate, Some(1.0));
}

#[test]
fn judgments_and_cost_per_useful_suggestion_calculated() {
    let dir = temp_private_dir("judgments");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());
    let _init = init_ledger(&inv, &cx, location.clone()).expect("init ledger");

    let open =
        open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location.clone()).expect("open ledger");
    let mut store = match open {
        LedgerOpen::Ready(s) => s,
        _ => panic!("expected ready store"),
    };

    let stamp = store.stamp();
    let base_time = 1_000_000u64;
    store
        .record_roster_snapshot(
            inv.clock(),
            &cx,
            &snapshot_fixture("snap-1", base_time),
            stamp,
        )
        .expect("snap");

    // Event 1: 1 attempt with 500 input, 500 output tokens (= 1000 tokens)
    let ev1 = event_fixture(
        "ev-j1",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base_time + 100,
    );
    let att1 = attempt_fixture(
        "att-j1",
        "ev-j1",
        Some(500),
        Some(500),
        AttemptStatus::Completed,
        base_time + 100,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev1, &[candidate_fixture("ev-j1", "review", CandidateStage::Rerank, Some(1))], None, &[att1], stamp)
        .expect("ev1");

    // Event 2: 1 attempt with 200 input, 200 output tokens (= 400 tokens)
    let ev2 = event_fixture(
        "ev-j2",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base_time + 200,
    );
    let att2 = attempt_fixture(
        "att-j2",
        "ev-j2",
        Some(200),
        Some(200),
        AttemptStatus::Completed,
        base_time + 200,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev2, &[candidate_fixture("ev-j2", "test_runner", CandidateStage::Rerank, Some(1))], None, &[att2], stamp)
        .expect("ev2");

    // Event 3 (unlabeled): 1 attempt with 3000 tokens
    let ev3 = event_fixture(
        "ev-j3",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base_time + 300,
    );
    let att3 = attempt_fixture(
        "att-j3",
        "ev-j3",
        Some(1500),
        Some(1500),
        AttemptStatus::Completed,
        base_time + 300,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev3, &[candidate_fixture("ev-j3", "review", CandidateStage::Rerank, Some(1))], None, &[att3], stamp)
        .expect("ev3");

    // Judgments:
    // ev1 labeled useful
    let j1 = judgment_fixture(
        "jdg-1",
        "ev-j1",
        "review",
        JudgmentLabel::Useful,
        base_time + 400,
    );
    // ev2 labeled harmful
    let j2 = judgment_fixture(
        "jdg-2",
        "ev-j2",
        "test_runner",
        JudgmentLabel::Harmful,
        base_time + 410,
    );

    store
        .record_judgment(inv.clock(), &cx, &j1, stamp)
        .expect("j1");
    store
        .record_judgment(inv.clock(), &cx, &j2, stamp)
        .expect("j2");

    drop(store);

    let report = ledger_stats(&inv, &cx, location, base_time as i64, false).expect("ledger_stats");

    assert_eq!(report.judgments.total_judgments, 2);
    assert_eq!(report.judgments.useful, 1);
    assert_eq!(report.judgments.harmful, 1);
    assert_eq!(report.judgments.neutral, 0);
    assert_eq!(report.judgments.distinct_judged_events, 2);
    // Label coverage = 2 distinct judged / 3 emitted = 0.666...
    let cov = report
        .judgments
        .label_coverage_rate
        .expect("label coverage");
    assert!((cov - 2.0 / 3.0).abs() < 0.001);
    // Useful ratio in judged = 1 useful / 2 judgments = 0.5
    assert_eq!(report.judgments.useful_ratio_in_judged, Some(0.5));

    // Judged cohort tokens: ev1 (1000) + ev2 (400) = 1400 tokens (att3 from ev3 must NOT leak into judged cohort!)
    // Judged cohort attempts: 2 attempts
    // Useful: 1
    // Cost per useful suggestion = 2 attempts / 1400 tokens per useful suggestion
    assert!(
        report
            .provider
            .cost_per_useful_suggestion
            .contains("2 attempts / 1400 known tokens per confirmed useful emitted turn")
    );
    assert_eq!(report.provider.tokens_per_useful_suggestion, Some(1400.0));
    assert_eq!(report.provider.judged_cohort_attempts, 2);
    assert_eq!(report.provider.judged_cohort_known_tokens, 1400);
    assert_eq!(report.judgments.useful_emitted_events, 1);
}

#[test]
fn by_skill_breakdown_orders_by_recommendations_and_shortlist() {
    let dir = temp_private_dir("by-skill");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());
    let _init = init_ledger(&inv, &cx, location.clone()).expect("init ledger");

    let open =
        open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location.clone()).expect("open ledger");
    let mut store = match open {
        LedgerOpen::Ready(s) => s,
        _ => panic!("expected ready store"),
    };

    let stamp = store.stamp();
    let base_time = 1_000_000u64;
    store
        .record_roster_snapshot(
            inv.clock(),
            &cx,
            &snapshot_fixture("snap-1", base_time),
            stamp,
        )
        .expect("snap");

    // Event 1: skill "review" is Top 1, "test_runner" is Top 2
    let ev1 = event_fixture(
        "ev-bs1",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base_time + 100,
    );
    let c1 = candidate_fixture("ev-bs1", "review", CandidateStage::Rerank, Some(1));
    let c2 = candidate_fixture("ev-bs1", "test_runner", CandidateStage::Rerank, Some(2));
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev1, &[c1, c2], None, &[], stamp)
        .expect("ev1");

    // Event 2: skill "review" is Top 1 again
    let ev2 = event_fixture(
        "ev-bs2",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        base_time + 200,
    );
    let c3 = candidate_fixture("ev-bs2", "review", CandidateStage::Rerank, Some(1));
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev2, &[c3], None, &[], stamp)
        .expect("ev2");

    // Observation: "review" loaded
    let o1 = observation_fixture(
        "obs-bs1",
        "review",
        EvidenceState::Loaded,
        Some("ev-bs1"),
        base_time + 300,
    );
    store
        .record_observation(inv.clock(), &cx, &o1, stamp)
        .expect("obs");

    // Judgment: "review" useful
    let j1 = judgment_fixture(
        "jdg-bs1",
        "ev-bs1",
        "review",
        JudgmentLabel::Useful,
        base_time + 400,
    );
    store
        .record_judgment(inv.clock(), &cx, &j1, stamp)
        .expect("j1");

    drop(store);

    let report = ledger_stats(&inv, &cx, location, base_time as i64, true).expect("ledger_stats");

    let skills = report.by_skill.expect("by_skill data");
    assert!(!skills.is_empty());

    // "review" should be first because it has 2 Top-1 recommendations
    let first = &skills[0];
    assert_eq!(first.skill_id, "review");
    assert_eq!(first.top1_recommendations, 2);
    assert_eq!(first.shortlist_appearances, 2);
    assert_eq!(first.observed_loads, 1);
    assert_eq!(first.attributed_loads, 1);
    assert_eq!(first.judged_useful, 1);

    // "test_runner" should be second with 0 Top-1, 1 Shortlist
    let second = &skills[1];
    assert_eq!(second.skill_id, "test_runner");
    assert_eq!(second.top1_recommendations, 0);
    assert_eq!(second.shortlist_appearances, 1);
}

#[test]
fn time_window_filtering_respects_since_duration() {
    let dir = temp_private_dir("since");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());
    let _init = init_ledger(&inv, &cx, location.clone()).expect("init ledger");

    let open =
        open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location.clone()).expect("open ledger");
    let mut store = match open {
        LedgerOpen::Ready(s) => s,
        _ => panic!("expected ready store"),
    };

    let stamp = store.stamp();
    let base_time = 1_000_000u64;
    store
        .record_roster_snapshot(
            inv.clock(),
            &cx,
            &snapshot_fixture("snap-1", base_time),
            stamp,
        )
        .expect("snap");

    // Old event: created at 1_000_100
    let ev_old = event_fixture(
        "ev-old",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        1_000_100,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev_old, &[], None, &[], stamp)
        .expect("old");

    // Newer event: created at 2_000_000
    let ev_new = event_fixture(
        "ev-new",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        50,
        2_000_000,
    );
    store
        .record_ranking_event_with_attempts(inv.clock(), &cx, &ev_new, &[], None, &[], stamp)
        .expect("new");

    drop(store);

    // Query with since = 1_500_000: only ev-new should be counted
    let report = ledger_stats(&inv, &cx, location, 1_500_000, false).expect("ledger_stats");
    assert_eq!(report.turns.total_evaluated, 1);
    assert_eq!(report.turns.emitted_suggestions, 1);
}

#[test]
fn cli_stats_json_and_table_output_and_missing_store_handled() {
    let dir = temp_private_dir("cli-stats");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());

    let sr_bin = env!("CARGO_BIN_EXE_sr");

    // 1. Missing store should fail cleanly with storage-failure exit code
    let output = Command::new(sr_bin)
        .arg("stats")
        .arg("--dir")
        .arg(dir.to_str().unwrap())
        .output()
        .expect("exec sr stats");
    assert_ne!(output.status.code(), Some(0));

    // 2. Init ledger
    let _init = init_ledger(&inv, &cx, location.clone()).expect("init");

    // 3. Stats table output
    let output_table = Command::new(sr_bin)
        .arg("stats")
        .arg("--dir")
        .arg(dir.to_str().unwrap())
        .arg("--table")
        .output()
        .expect("exec sr stats --table");
    assert_eq!(output_table.status.code(), Some(0));
    let table_str = String::from_utf8_lossy(&output_table.stdout);
    assert!(table_str.contains("SkillRanker Value & Operational Report"));
    assert!(table_str.contains("Total turns evaluated:"));

    // 4. Stats JSON output
    let output_json = Command::new(sr_bin)
        .arg("stats")
        .arg("--dir")
        .arg(dir.to_str().unwrap())
        .arg("--json")
        .output()
        .expect("exec sr stats --json");
    assert_eq!(output_json.status.code(), Some(0));
    let json_val: serde_json::Value =
        serde_json::from_slice(&output_json.stdout).expect("parse json");
    assert!(json_val.get("turns").is_some());
    assert!(json_val.get("provider").is_some());
    assert!(json_val.get("observations").is_some());
    assert!(json_val.get("judgments").is_some());

    // 5. Stats with --by-skill and --since
    let output_by_skill = Command::new(sr_bin)
        .arg("stats")
        .arg("--dir")
        .arg(dir.to_str().unwrap())
        .arg("--by-skill")
        .arg("--since")
        .arg("7d")
        .arg("--json")
        .output()
        .expect("exec sr stats --by-skill");
    assert_eq!(output_by_skill.status.code(), Some(0));
    let json_skill: serde_json::Value =
        serde_json::from_slice(&output_by_skill.stdout).expect("parse json skill");
    assert!(json_skill.get("by_skill").is_some());
}

#[test]
fn cli_stats_uses_unix_time_for_recent_events_and_relative_cutoffs() {
    let dir = temp_private_dir("wall-clock");
    let (inv, cx) = test_invocation();
    let location = LedgerLocation::Directory(dir.clone());
    init_ledger(&inv, &cx, location.clone()).unwrap();
    let LedgerOpen::Ready(mut store) =
        open_ledger(&inv, &cx, LedgerAccess::ExistingOnly, location).unwrap()
    else {
        panic!("expected initialized ledger");
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let stamp = store.stamp();
    store
        .record_roster_snapshot(
            inv.clock(),
            &cx,
            &snapshot_fixture("snap-1", now - 120_000),
            stamp,
        )
        .unwrap();
    for (id, time) in [("old", now - 90_000), ("recent", now - 1_000)] {
        let event = event_fixture(
            id,
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            10,
            time,
        );
        store
            .record_ranking_event_with_attempts(inv.clock(), &cx, &event, &[], None, &[], stamp)
            .unwrap();
    }
    drop(store);
    let output = Command::new(env!("CARGO_BIN_EXE_sr"))
        .args(["stats", "--json", "--since", "1m", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: StatsValueReport = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report.as_of_unix_ms >= now as i64);
    assert!(report.since_unix_ms >= now as i64 - 60_000);
    assert_eq!(report.turns.total_evaluated, 1);
    assert_eq!(report.turns.emitted_suggestions, 1);
}

/// The cohorts sr-roadmap-l1i.6.13's acceptance names but this file did not yet exercise:
/// a follower that reused an owner's response, rows past the retention cutoff, and the TUI
/// and advisory channels.
fn ready_store(prefix: &str, inv: &ProcessInvocation, cx: &Cx) -> (LedgerLocation, LedgerStore) {
    let dir = temp_private_dir(prefix);
    let location = LedgerLocation::Directory(dir);
    let _init = init_ledger(inv, cx, location.clone()).expect("init ledger");
    let open =
        open_ledger(inv, cx, LedgerAccess::ExistingOnly, location.clone()).expect("open ledger");
    match open {
        LedgerOpen::Ready(store) => (location, *store),
        other => panic!("expected a ready store, got {other:?}"),
    }
}

#[test]
fn a_follower_that_reused_a_response_is_a_delivery_with_no_cost_of_its_own() {
    // A follower is a turn that was served from a response another turn paid for. It admits no
    // provider attempt, so it owns no attempt row — which is correct, because the money was
    // spent by the owner and charging it twice would inflate the total the report exists to
    // keep honest.
    //
    // What that leaves is a question about usefulness rather than about spend: if the follower
    // is the turn somebody judged useful, the judged cohort's own attempts are none, and the
    // ratio computed from them describes a suggestion that appears to have cost nothing. This
    // case establishes what the report actually says in that situation.
    let (inv, cx) = test_invocation();
    let (location, mut store) = ready_store("follower", &inv, &cx);
    let base = 1_700_000_000_000u64;

    let stamp = store.stamp();
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");

    // The owner paid for its answer.
    let owner = event_fixture(
        "ev-owner",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        480,
        base + 100,
    );
    let paid = attempt_fixture(
        "att-owner",
        "ev-owner",
        Some(80),
        Some(20),
        AttemptStatus::Completed,
        base + 100,
    );
    let stamp = store.stamp();
    store
        .record_ranking_event_with_attempts(
            inv.clock(),
            &cx,
            &owner,
            &[],
            None,
            std::slice::from_ref(&paid),
            stamp,
        )
        .expect("owner");

    // The follower reused it: a real delivery, and no attempt of its own.
    let follower = event_fixture(
        "ev-follower",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        11,
        base + 200,
    );
    let stamp = store.stamp();
    store
        .record_ranking_event_with_evidence(
            inv.clock(),
            &cx,
            &follower,
            &[candidate_fixture("ev-follower", "review", CandidateStage::Rerank, Some(1))],
            None,
            &[],
            Some(&cache_evidence(CacheLookupStatus::Hit)),
            stamp,
        )
        .expect("follower");

    // And the follower is the one judged useful.
    let stamp = store.stamp();
    store
        .record_judgment(
            inv.clock(),
            &cx,
            &judgment_fixture(
                "j-1",
                "ev-follower",
                "review",
                JudgmentLabel::Useful,
                base + 300,
            ),
            stamp,
        )
        .expect("judgment");

    let report = ledger_stats(&inv, &cx, location, base as i64 - 1, false).expect("ledger_stats");

    // Both turns are evaluated and both delivered. Only one of them paid.
    assert_eq!(report.turns.total_evaluated, 2, "{:#?}", report.turns);
    assert_eq!(report.turns.emitted_suggestions, 2, "{:#?}", report.turns);
    assert_eq!(report.provider.total_attempts, 1, "{:#?}", report.provider);
    assert_eq!(
        report.provider.known_total_tokens, 100,
        "{:#?}",
        report.provider
    );
    assert_eq!(
        report.provider.cache_served_events, 1,
        "the reused turn was not recognised as served without paying: {:#?}",
        report.provider
    );

    // The follower is not credited with the owner's attempt: that would report the same 100
    // tokens twice across the two turns.
    assert_eq!(report.judgments.useful, 1, "{:#?}", report.judgments);
    assert_eq!(
        report.provider.judged_turns_served_from_cache, 1,
        "the judged cohort's reliance on a response it did not pay for went unreported: {:#?}",
        report.provider
    );

    // And the ratio is declined rather than reported as zero. Zero would say a useful
    // suggestion cost nothing; what is true is that this cohort's spend belongs to a turn
    // outside it, and attributing the owner's tokens here would report them twice once the
    // owner is judged too.
    assert!(
        report.provider.tokens_per_useful_suggestion.is_none(),
        "a cohort that paid nothing itself was given a token ratio: {:?}",
        report.provider.tokens_per_useful_suggestion
    );
    let text = &report.provider.cost_per_useful_suggestion;
    assert!(
        text.starts_with("not estimable"),
        "cost per useful suggestion claimed a figure for a cohort with no attempts: {text}"
    );
    assert!(
        text.contains("confirmed reuse of a cached response"),
        "the reason a figure was declined is not stated: {text}"
    );
}

#[test]
fn rows_past_the_retention_cutoff_are_counted_and_disclosed_as_expiring() {
    // A window wider than retention includes turns retention already considers expired. They
    // are still recorded, so the window's counts include them — and `retained` says how much of
    // what was just counted will survive the next maintenance pass. The two numbers describe
    // different questions and must not be reconciled by quietly dropping rows from either.
    let (inv, cx) = test_invocation();
    let (location, mut store) = ready_store("expired", &inv, &cx);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let day = 24 * 60 * 60 * 1000u64;

    let stamp = store.stamp();
    store
        .record_roster_snapshot(
            inv.clock(),
            &cx,
            &snapshot_fixture("snap-1", now - 60 * day),
            stamp,
        )
        .expect("snapshot");

    // One turn inside retention, one well past it, each with a paid attempt.
    for (id, age_days) in [("ev-recent", 2u64), ("ev-ancient", 60u64)] {
        let event = event_fixture(
            id,
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            400,
            now - age_days * day,
        );
        let attempt = attempt_fixture(
            &format!("att-{id}"),
            id,
            Some(70),
            Some(30),
            AttemptStatus::Completed,
            now - age_days * day,
        );
        let stamp = store.stamp();
        store
            .record_ranking_event_with_attempts(
                inv.clock(),
                &cx,
                &event,
                &[],
                None,
                std::slice::from_ref(&attempt),
                stamp,
            )
            .unwrap_or_else(|error| panic!("recording {id} failed: {error:?}"));
    }

    // A window of ninety days reaches past the thirty-day retention cutoff on purpose.
    let report =
        ledger_stats(&inv, &cx, location, (now - 90 * day) as i64, false).expect("ledger_stats");

    // Nothing is silently omitted: both turns and both paid attempts are counted.
    assert_eq!(report.turns.total_evaluated, 2, "{:#?}", report.turns);
    assert_eq!(report.provider.total_attempts, 2, "{:#?}", report.provider);
    assert_eq!(
        report.provider.known_total_tokens, 200,
        "a paid attempt on an expiring turn was dropped from the totals: {:#?}",
        report.provider
    );

    // And the report says which of them retention no longer protects.
    assert_eq!(report.retained.total_events, 2, "{:#?}", report.retained);
    assert_eq!(
        report.retained.active_events, 1,
        "the turn inside retention was not identified: {:#?}",
        report.retained
    );
    assert_eq!(
        report.retained.expired_events, 1,
        "a turn past the cutoff was not disclosed as expiring: {:#?}",
        report.retained
    );
    assert!(
        report.retained.cutoff_unix_ms < report.retained.as_of_unix_ms,
        "{:#?}",
        report.retained
    );
}

#[test]
fn the_tui_and_advisory_channels_keep_their_own_denominators() {
    // README promises shadow, advisory-hook, CLI and TUI records have separate denominators.
    // Two of the four were already covered; a TUI turn averaged into a CLI one would make a
    // per-channel report worth less than no report, because the reader cannot see it happen.
    let (inv, cx) = test_invocation();
    let (location, mut store) = ready_store("channels4", &inv, &cx);
    let base = 1_700_000_000_000u64;

    let stamp = store.stamp();
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");

    // Three delivered channels and one shadow record, plus a TUI abstention.
    // A legacy emitted marker on a shadow record must not turn shadow evaluation into advice.
    let rows = [
        (
            "ev-cli",
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
        ),
        (
            "ev-shadow",
            "shadow",
            DecisionKind::Ranked,
            ExposureState::Emitted,
        ),
        (
            "ev-advisory",
            "advisory",
            DecisionKind::Ranked,
            ExposureState::Emitted,
        ),
        (
            "ev-tui",
            "tui",
            DecisionKind::Ranked,
            ExposureState::Emitted,
        ),
        (
            "ev-tui-abstain",
            "tui",
            DecisionKind::Abstain,
            ExposureState::Generated,
        ),
    ];
    for (offset, (id, channel, decision, exposure)) in rows.iter().enumerate() {
        let event = event_fixture(
            id,
            channel,
            *decision,
            *exposure,
            300,
            base + 100 + offset as u64,
        );
        let stamp = store.stamp();
        store
            .record_ranking_event_with_attempts(inv.clock(), &cx, &event, &[], None, &[], stamp)
            .unwrap_or_else(|error| panic!("recording {id} failed: {error:?}"));
    }

    let report = ledger_stats(&inv, &cx, location, base as i64 - 1, false).expect("ledger_stats");

    assert_eq!(report.turns.total_evaluated, 5, "{:#?}", report.turns);
    let by_channel: std::collections::BTreeMap<&str, &ChannelStats> = report
        .turns
        .by_channel
        .iter()
        .map(|channel| (channel.channel.as_str(), channel))
        .collect();
    assert_eq!(
        by_channel.keys().copied().collect::<Vec<_>>(),
        vec!["advisory", "cli", "shadow", "tui"],
        "a channel was merged into another: {:#?}",
        report.turns.by_channel
    );
    for name in ["cli", "advisory"] {
        let channel = by_channel[name];
        assert_eq!(channel.evaluated_turns, 1, "{name}: {channel:#?}");
        assert_eq!(channel.emitted, 1, "{name}: {channel:#?}");
        assert_eq!(channel.abstain, 0, "{name}: {channel:#?}");
    }
    let shadow = by_channel["shadow"];
    assert_eq!(shadow.evaluated_turns, 1);
    assert_eq!(shadow.emitted, 0);
    assert_eq!(shadow.muted, 1);
    assert_eq!(report.turns.emitted_suggestions, 3);
    // The TUI carries two turns of its own, and its abstention stays in its own denominator.
    let tui = by_channel["tui"];
    assert_eq!(tui.evaluated_turns, 2, "{tui:#?}");
    assert_eq!(tui.emitted, 1, "{tui:#?}");
    assert_eq!(tui.abstain, 1, "{tui:#?}");
    // Totals agree with the sum of the parts, so a total cannot contradict a channel.
    let summed: u64 = report
        .turns
        .by_channel
        .iter()
        .map(|channel| channel.evaluated_turns)
        .sum();
    assert_eq!(summed, report.turns.total_evaluated, "{:#?}", report.turns);
}

#[test]
fn a_judged_attempt_with_unknown_usage_is_not_silently_costed_at_zero() {
    // 6.13's acceptance asks that no paid attempt be silently omitted. An attempt whose usage the
    // provider never reported is still a paid attempt: it contributes nothing to the token sum
    // because nothing is known, not because nothing was spent. The ratio built from that sum is
    // therefore a lower bound, and this case establishes whether the report says so.
    let (inv, cx) = test_invocation();
    let (location, mut store) = ready_store("unknownusage", &inv, &cx);
    let base = 1_700_000_000_000u64;

    let stamp = store.stamp();
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");

    let event = event_fixture(
        "ev-1",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        400,
        base + 100,
    );
    // One attempt reported its usage; the other completed without reporting any.
    let known = attempt_fixture(
        "att-known",
        "ev-1",
        Some(90),
        Some(10),
        AttemptStatus::Completed,
        base + 100,
    );
    let silent = attempt_fixture(
        "att-silent",
        "ev-1",
        None,
        None,
        AttemptStatus::Completed,
        base + 110,
    );
    let stamp = store.stamp();
    store
        .record_ranking_event_with_attempts(
            inv.clock(),
            &cx,
            &event,
            &[candidate_fixture("ev-1", "review", CandidateStage::Rerank, Some(1))],
            None,
            &[known, silent],
            stamp,
        )
        .expect("event");
    let stamp = store.stamp();
    store
        .record_judgment(
            inv.clock(),
            &cx,
            &judgment_fixture("j-1", "ev-1", "review", JudgmentLabel::Useful, base + 300),
            stamp,
        )
        .expect("judgment");

    let report = ledger_stats(&inv, &cx, location, base as i64 - 1, false).expect("ledger_stats");

    // Both attempts are counted and one of them reported nothing.
    assert_eq!(report.provider.total_attempts, 2, "{:#?}", report.provider);
    assert_eq!(
        report.provider.known_total_tokens, 100,
        "{:#?}",
        report.provider
    );
    assert_eq!(
        report.provider.unknown_usage_attempts, 1,
        "an attempt that reported no usage was not counted as such: {:#?}",
        report.provider
    );

    // The known subtotal is 100 tokens for one useful emitted turn. One owned attempt
    // has unknown usage, so the numeric ratio stays absent and the prose qualifies the subtotal.
    assert_eq!(report.provider.judged_cohort_known_tokens, 100);
    assert_eq!(report.provider.judged_cohort_unknown_usage_attempts, 1);
    assert!(report.provider.tokens_per_useful_suggestion.is_none());
    let text = &report.provider.cost_per_useful_suggestion;
    assert!(
        text.contains("unknown") || text.contains("lower bound"),
        "the cost figure omits an attempt whose usage is unknown without saying so: {text}"
    );
}

#[test]
fn presented_cohorts_exclude_hidden_hook_shadow_and_untimely_labels() {
    let (inv, cx) = test_invocation();
    let (_, mut store) = ready_store("presented-cohorts", &inv, &cx);
    let base = 1_000_000u64;
    let stamp = store.stamp();
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");

    for (id, channel, decision, exposure, paid) in [
        (
            "good",
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            true,
        ),
        (
            "corrected",
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            true,
        ),
        (
            "hidden-only",
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            true,
        ),
        (
            "hook",
            "advisory-hook",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            true,
        ),
        (
            "conflict",
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            true,
        ),
        (
            "shadow",
            "shadow",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            true,
        ),
        (
            "explicit",
            "cli",
            DecisionKind::Explicit,
            ExposureState::Acknowledged,
            false,
        ),
        (
            "future",
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            true,
        ),
        (
            "predated",
            "cli",
            DecisionKind::Ranked,
            ExposureState::Emitted,
            false,
        ),
    ] {
        let event = event_fixture(id, channel, decision, exposure, 300, base + 100);
        let stage = if decision == DecisionKind::Explicit {
            CandidateStage::Wide
        } else {
            CandidateStage::Rerank
        };
        let mut candidates = vec![candidate_fixture(id, "review", stage, Some(1))];
        if matches!(id, "good" | "hook" | "corrected" | "hidden-only") {
            candidates.push(candidate_fixture(
                id,
                "test_runner",
                CandidateStage::Rerank,
                if matches!(id, "good" | "hook") {
                    Some(2)
                } else {
                    None
                },
            ));
        }
        let attempts = if paid {
            vec![attempt_fixture(
                &format!("att-{id}"),
                id,
                Some(80),
                Some(20),
                AttemptStatus::Completed,
                base + 100,
            )]
        } else {
            Vec::new()
        };
        let stamp = store.stamp();
        store
            .record_ranking_event_with_attempts(
                inv.clock(),
                &cx,
                &event,
                &candidates,
                None,
                &attempts,
                stamp,
            )
            .expect("event");
    }
    for (id, event, skill, label, at) in [
        (
            "good-1",
            "good",
            "review",
            JudgmentLabel::Useful,
            base + 300,
        ),
        (
            "good-2",
            "good",
            "review",
            JudgmentLabel::Useful,
            base + 301,
        ),
        (
            "good-unknown",
            "good",
            "test_runner",
            JudgmentLabel::Neutral,
            base + 300,
        ),
        (
            "bad-original",
            "corrected",
            "review",
            JudgmentLabel::Harmful,
            base + 300,
        ),
        (
            "good-alternative",
            "corrected",
            "test_runner",
            JudgmentLabel::Useful,
            base + 300,
        ),
        (
            "hidden-label",
            "hidden-only",
            "test_runner",
            JudgmentLabel::Useful,
            base + 300,
        ),
        (
            "hook-second",
            "hook",
            "test_runner",
            JudgmentLabel::Useful,
            base + 300,
        ),
        (
            "conflict-1",
            "conflict",
            "review",
            JudgmentLabel::Useful,
            base + 300,
        ),
        (
            "conflict-2",
            "conflict",
            "review",
            JudgmentLabel::Neutral,
            base + 301,
        ),
        (
            "shadow-label",
            "shadow",
            "review",
            JudgmentLabel::Useful,
            base + 300,
        ),
        (
            "local-label",
            "explicit",
            "review",
            JudgmentLabel::Useful,
            base + 300,
        ),
        (
            "future-label",
            "future",
            "review",
            JudgmentLabel::Useful,
            base + 2_000,
        ),
        (
            "predated-label",
            "predated",
            "review",
            JudgmentLabel::Useful,
            base + 50,
        ),
    ] {
        let stamp = store.stamp();
        store
            .record_judgment(
                inv.clock(),
                &cx,
                &judgment_fixture(id, event, skill, label, at),
                stamp,
            )
            .expect("judgment");
    }

    let report = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("frozen report");
    assert_eq!(report.turns.emitted_suggestions, 8);
    assert_eq!(report.turns.muted_or_suppressed, 1);
    assert_eq!(report.judgments.total_judgments, 11);
    assert_eq!(report.judgments.useful, 8);
    assert_eq!(report.judgments.judged_emitted_events, 4);
    assert_eq!(report.judgments.known_judged_emitted_events, 3);
    assert_eq!(report.judgments.useful_emitted_events, 2);
    assert_eq!(report.judgments.unknown_judged_emitted_events, 1);
    assert_eq!(report.judgments.unjudged_emitted_events, 4);
    assert_eq!(report.judgments.judged_presented_skills, 5);
    assert_eq!(report.judgments.unknown_presented_skill_judgments, 2);
    assert_eq!(report.judgments.label_coverage_rate, Some(0.5));
    assert_eq!(report.provider.judged_cohort_attempts, 3);
    assert_eq!(report.provider.judged_cohort_known_tokens, 300);
    assert_eq!(report.provider.judged_turns_without_recorded_attempts, 1);
    assert_eq!(report.provider.judged_cohort_unknown_attempt_events, 0);
    assert_eq!(report.provider.tokens_per_useful_suggestion, Some(150.0));
    let shadow = report
        .turns
        .by_channel
        .iter()
        .find(|row| row.channel == "shadow")
        .unwrap();
    assert_eq!(shadow.emitted, 0);
    assert_eq!(shadow.muted, 1);

    let later = store
        .query_value_stats(base as i64, (base + 3_000) as i64, false)
        .expect("later report");
    assert_eq!(later.judgments.judged_emitted_events, 5);
    assert_eq!(later.judgments.useful_emitted_events, 3);
    assert_eq!(later.provider.judged_cohort_attempts, 4);
    assert_eq!(later.provider.judged_cohort_known_tokens, 400);
}

#[test]
fn matched_attempts_obey_admission_and_completion_cutoffs() {
    let (inv, cx) = test_invocation();
    let (_, mut store) = ready_store("attempt-cutoffs", &inv, &cx);
    let base = 1_000_000u64;
    let event = event_fixture(
        "ev-cutoff",
        "cli",
        DecisionKind::Ranked,
        ExposureState::Emitted,
        300,
        base + 100,
    );
    // The first admission predates final event insertion, which is legitimate when
    // optional in-flight recording failed. Later completion and retry rows are retained
    // now but must not leak backward into a report frozen before they happened.
    let first = attempt_fixture(
        "first",
        "ev-cutoff",
        Some(80),
        Some(20),
        AttemptStatus::Completed,
        base + 10,
    );
    let mut pending = attempt_fixture(
        "pending",
        "ev-cutoff",
        Some(800),
        Some(200),
        AttemptStatus::Completed,
        base + 300,
    );
    pending.completed_at_unix_ms = Some(base + 1_100);
    let future = attempt_fixture(
        "future",
        "ev-cutoff",
        Some(80),
        Some(20),
        AttemptStatus::Completed,
        base + 1_200,
    );
    let stamp = store.stamp();
    store
        .record_ranking_event_with_attempts(
            inv.clock(),
            &cx,
            &event,
            &[candidate_fixture(
                "ev-cutoff",
                "review",
                CandidateStage::Rerank,
                Some(1),
            )],
            Some(&snapshot_fixture("snap-1", base)),
            &[first, pending, future],
            stamp,
        )
        .expect("event");
    let stamp = store.stamp();
    store
        .record_judgment(
            inv.clock(),
            &cx,
            &judgment_fixture(
                "useful",
                "ev-cutoff",
                "review",
                JudgmentLabel::Useful,
                base + 200,
            ),
            stamp,
        )
        .expect("judgment");

    let report = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("frozen report");
    assert_eq!(report.provider.total_attempts, 2);
    assert_eq!(report.provider.completed_attempts, 1);
    assert_eq!(report.provider.unknown_attempts, 1);
    assert_eq!(report.provider.known_total_tokens, 100);
    assert_eq!(report.provider.unknown_usage_attempts, 1);
    assert_eq!(report.provider.judged_cohort_attempts, 2);
    assert_eq!(report.provider.judged_cohort_known_tokens, 100);
    assert_eq!(report.provider.judged_cohort_unknown_usage_attempts, 1);
    assert!(report.provider.tokens_per_useful_suggestion.is_none());

    let later = store
        .query_value_stats(base as i64, (base + 2_000) as i64, false)
        .expect("later report");
    assert_eq!(later.provider.total_attempts, 3);
    assert_eq!(later.provider.completed_attempts, 3);
    assert_eq!(later.provider.judged_cohort_attempts, 3);
    assert_eq!(later.provider.judged_cohort_known_tokens, 1_200);
    assert_eq!(later.provider.tokens_per_useful_suggestion, Some(1_200.0));
}

#[test]
fn missing_attempt_history_withholds_an_exact_ratio_without_misclassifying_local_or_cached_turns() {
    let (inv, cx) = test_invocation();
    let (_, mut store) = ready_store("unknown-attempt-history", &inv, &cx);
    let base = 1_000_000u64;
    let stamp = store.stamp();
    store
        .record_roster_snapshot(inv.clock(), &cx, &snapshot_fixture("snap-1", base), stamp)
        .expect("snapshot");
    for (id, decision, cache_status) in [
        ("paid", DecisionKind::Ranked, Some(CacheLookupStatus::Miss)),
        ("legacy", DecisionKind::Ranked, None),
        ("cached", DecisionKind::Ranked, Some(CacheLookupStatus::Hit)),
        (
            "explicit",
            DecisionKind::Explicit,
            Some(CacheLookupStatus::NotChecked),
        ),
    ] {
        let event = event_fixture(id, "cli", decision, ExposureState::Emitted, 300, base + 100);
        let stage = if decision == DecisionKind::Explicit {
            CandidateStage::Wide
        } else {
            CandidateStage::Rerank
        };
        let attempts = if id == "paid" {
            vec![attempt_fixture(
                "att-paid",
                id,
                Some(80),
                Some(20),
                AttemptStatus::Completed,
                base + 100,
            )]
        } else {
            Vec::new()
        };
        let stamp = store.stamp();
        store
            .record_ranking_event_with_evidence(
                inv.clock(),
                &cx,
                &event,
                &[candidate_fixture(id, "review", stage, Some(1))],
                None,
                &attempts,
                Some(&RankingEvidence {
                    cache_status,
                    ..RankingEvidence::default()
                }),
                stamp,
            )
            .expect("event");
        let stamp = store.stamp();
        store
            .record_judgment(
                inv.clock(),
                &cx,
                &judgment_fixture(
                    &format!("label-{id}"),
                    id,
                    "review",
                    JudgmentLabel::Useful,
                    base + 300,
                ),
                stamp,
            )
            .expect("judgment");
    }

    let report = store
        .query_value_stats(base as i64, (base + 1_000) as i64, false)
        .expect("report");
    assert_eq!(report.judgments.useful_emitted_events, 4);
    assert_eq!(report.provider.judged_cohort_attempts, 1);
    assert_eq!(report.provider.judged_cohort_known_tokens, 100);
    assert_eq!(report.provider.judged_turns_without_recorded_attempts, 3);
    assert_eq!(report.provider.judged_turns_served_from_cache, 1);
    assert_eq!(report.provider.judged_cohort_unknown_attempt_events, 1);
    assert!(report.provider.tokens_per_useful_suggestion.is_none());
    assert!(
        report
            .provider
            .cost_per_useful_suggestion
            .starts_with("not estimable")
    );
}
