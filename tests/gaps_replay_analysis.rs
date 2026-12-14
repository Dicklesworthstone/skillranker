#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Replay imports preserve measured stages, original chronology, declared
//! provenance, and bounded private text without reranking or invented labels.

#[path = "support/calibration_fixture.rs"]
mod calibration_fixture;

use serde_json::json;
use skillranker::experiments::analyze_coverage_gaps;
use skillranker::experiments::gaps::replay::{
    GapReplayCollector, MAX_REPLAY_CASES, MAX_REPLAY_INPUT_BYTES,
};
use skillranker::experiments::gaps::{MAX_EXCERPT_SCALARS, MAX_RETENTION_MS};
use skillranker::output::{ErrorKind, OutputDocument};
use skillranker::replay::{RecordedResponses, ReplayCase};

const NOW: u64 = MAX_RETENTION_MS + 100_000;

fn captured(id: &str) -> ReplayCase {
    let (_, _, mut case) = calibration_fixture::fixture(3, &[0, 1, 2]);
    case.case_id = format!("case-{id}");
    case.historical_decision["event_id"] = json!(format!("event-{id}"));
    case.historical_decision["quality"]["history_windowed"] = json!(false);
    case.local_evidence.as_of_unix_ms = NOW - 2_000;
    case.created_at_unix_ms = NOW - 1_000;
    calibration_fixture::reseal(&mut case);
    case
}

fn legacy(id: &str) -> ReplayCase {
    let mut case = captured(id);
    case.frozen_inputs = None;
    case.validate().unwrap();
    case
}

#[test]
fn uses_recorded_need_and_all_rerank_fits_without_top_k_or_phase_invention() {
    let frozen = captured("a");
    let mut legacy = legacy("b");
    legacy.historical_decision["needs_skill"] = json!(0.1);
    legacy.historical_decision["skills"][0]["fits"] = json!(0.2);
    let fits = &mut legacy.recorded_responses.rerank.as_mut().unwrap().fits;
    fits[0].fit = 0.2;
    fits[1].fit = 0.97;
    fits[2].fit = 0.4;
    legacy.validate().unwrap();
    let mut collector = GapReplayCollector::new(NOW);
    collector.push(&frozen).unwrap();
    collector.push(&legacy).unwrap();
    let imported = collector.finish();
    let first = &imported.observations[0];
    assert_eq!(first.needs_skill, Some(0.75));
    assert_eq!(first.max_fit, Some(0.9));
    assert_eq!(first.phase.as_deref(), Some("debugging"));
    assert_eq!(first.context_complete, Some(true));
    let second = &imported.observations[1];
    assert_eq!(second.needs_skill, Some(0.75));
    assert_eq!(second.max_fit, Some(0.97));
    assert_eq!(
        second.phase, None,
        "historical display phase is not a frozen stage"
    );
    assert!(!first.negative_feedback && !second.negative_feedback);
    assert_eq!(
        imported.coverage.cases[0].identity_source,
        "historical_event_id"
    );
    assert_eq!(imported.coverage.imported_cases, 2);
}

#[test]
fn absent_stage_responses_and_quality_confounds_remain_unknown_or_incomplete() {
    let mut case = legacy("missing");
    case.recorded_responses = RecordedResponses::default();
    case.manifest.stages_recorded.clear();
    case.historical_decision["negative_feedback"] = json!(true);
    case.historical_decision["quality"]["history_windowed"] = json!(true);
    case.validate().unwrap();
    let mut collector = GapReplayCollector::new(NOW);
    collector.push(&case).unwrap();
    let imported = collector.finish();
    let observation = &imported.observations[0];
    assert_eq!(observation.needs_skill, None);
    assert_eq!(observation.max_fit, None);
    assert_eq!(observation.phase, None);
    assert_eq!(observation.context_complete, Some(false));
    assert!(!observation.negative_feedback);
}

#[test]
fn retrieval_failure_without_a_ledger_event_uses_an_explicit_case_identity() {
    let mut case = legacy("retrieval");
    case.recorded_responses = RecordedResponses::default();
    case.manifest.stages_recorded.clear();
    case.historical_decision = OutputDocument::failure(ErrorKind::RetrievalEmpty, false)
        .as_value()
        .clone();
    case.validate().unwrap();
    let mut collector = GapReplayCollector::new(NOW);
    collector.push(&case).unwrap();
    let imported = collector.finish();
    let observation = &imported.observations[0];
    assert_eq!(observation.event_id, "case-retrieval");
    assert_eq!(observation.decision, "unavailable");
    assert_eq!(observation.reason, "retrieval-empty");
    assert_eq!(observation.context_complete, None);
    assert_eq!(observation.needs_skill, None);
    assert_eq!(observation.max_fit, None);
    assert_eq!(imported.coverage.case_id_fallbacks, 1);
    assert_eq!(imported.coverage.cases[0].identity_source, "case_id");
    let gaps = analyze_coverage_gaps(&imported.observations);
    assert_eq!(gaps.suspected_gap_events, 1);
    assert_eq!(gaps.unknown_context_events, 1);
}

#[test]
fn recent_export_cannot_extend_an_old_observations_expiry() {
    let mut case = legacy("old");
    case.local_evidence.as_of_unix_ms = NOW - MAX_RETENTION_MS;
    case.created_at_unix_ms = NOW - 1;
    let mut collector = GapReplayCollector::new(NOW);
    collector.push(&case).unwrap();
    let imported = collector.finish();
    assert_eq!(imported.coverage.expired_cases, 1);
    assert!(imported.coverage.cases[0].text_expired);
    assert_eq!(
        imported.evidence.examples[0].captured_at_unix_ms,
        NOW - MAX_RETENTION_MS
    );
    assert_eq!(imported.evidence.examples[0].expires_at_unix_ms, NOW);
}

#[test]
fn excludes_synthetic_cases_and_does_not_recover_missing_text_from_other_fields() {
    let mut synthetic = legacy("synthetic");
    synthetic.manifest.evidence_origin = "synthetic".into();
    synthetic.captured_request.context_text = Some("SYNTHETIC-PRIVATE-CANARY".into());
    let mut missing = legacy("missing");
    missing.captured_request.context_text = None;
    missing.manifest.prompt_summary = Some("SUMMARY-CANNOT-RECONSTRUCT-REQUEST".into());
    missing.captured_request.candidate_options[0].description =
        Some("SKILL-CANNOT-RECONSTRUCT-REQUEST".into());
    let mut collector = GapReplayCollector::new(NOW);
    collector.push(&synthetic).unwrap();
    collector.push(&missing).unwrap();
    let imported = collector.finish();
    assert_eq!(imported.coverage.supplied_cases, 2);
    assert_eq!(imported.coverage.imported_cases, 1);
    assert_eq!(imported.coverage.synthetic_cases_excluded, 1);
    assert_eq!(imported.coverage.missing_text_cases, 1);
    assert_eq!(imported.observations.len(), 1);
    assert!(imported.evidence.examples.is_empty());
    assert!(!format!("{imported:?}").contains("PRIVATE-CANARY"));
    assert!(
        imported
            .coverage
            .notice
            .contains("not transcript authenticity")
    );
}

#[test]
fn replay_text_is_redacted_before_adapting_to_the_smaller_gap_excerpt_limit() {
    let mut case = legacy("private");
    let secret = "ghp_123456789012345678901234567890123456";
    case.captured_request.context_text = Some(format!(
        "PostgreSQL migration {secret} credential=prefix\0CONTROL-SUFFIX {} api_key=TAIL-SECRET-VALUE",
        "🦀 database schema ".repeat(700),
    ));
    case.validate().unwrap();
    let mut collector = GapReplayCollector::new(NOW);
    collector.push(&case).unwrap();
    let imported = collector.finish();
    let excerpt = &imported.evidence.examples[0].excerpt;
    assert!(excerpt.chars().count() <= MAX_EXCERPT_SCALARS);
    for secret in [secret, "CONTROL-SUFFIX", "TAIL-SECRET-VALUE"] {
        assert!(!excerpt.contains(secret));
    }
    assert!(imported.coverage.redactions >= 3);
    assert_eq!(imported.coverage.truncated_excerpts, 1);
    assert!(imported.coverage.cases[0].text_truncated);
}

#[test]
fn invalid_identities_chronology_and_frozen_digests_do_not_partially_append() {
    let first = captured("first");
    let mut collector = GapReplayCollector::new(NOW);
    collector.push(&first).unwrap();
    let mut duplicate_case = legacy("other");
    duplicate_case.case_id = first.case_id.clone();
    assert!(collector.push(&duplicate_case).is_err());
    let mut duplicate_event = legacy("other");
    duplicate_event.historical_decision["event_id"] = first.historical_decision["event_id"].clone();
    assert!(collector.push(&duplicate_event).is_err());
    let mut invalid_id = legacy("id");
    invalid_id.case_id = "x".repeat(257);
    assert!(collector.push(&invalid_id).is_err());
    for (observed, created) in [(0, NOW - 1), (NOW, NOW - 1), (NOW, NOW + 1)] {
        let mut bad = legacy("time");
        bad.local_evidence.as_of_unix_ms = observed;
        bad.created_at_unix_ms = created;
        assert!(collector.push(&bad).is_err());
    }
    let mut tampered = captured("digest");
    tampered.captured_request.context_text = Some("a changed captured request".into());
    assert!(collector.push(&tampered).is_err());
    let input = collector.finish();
    assert_eq!(input.coverage.supplied_cases, 1);
    assert_eq!(input.observations.len(), 1);
    assert_eq!(input.evidence.examples.len(), 1);
}

#[test]
fn caps_streamed_cases_and_compact_input_bytes_even_for_direct_library_callers() {
    let template = legacy("template");
    let mut collector = GapReplayCollector::new(NOW);
    for index in 0..MAX_REPLAY_CASES {
        let mut case = template.clone();
        case.case_id = format!("case-{index}");
        case.historical_decision["event_id"] = json!(format!("event-{index}"));
        collector.push(&case).unwrap();
    }
    let mut overflow = template.clone();
    overflow.case_id = "overflow".into();
    overflow.historical_decision["event_id"] = json!("overflow");
    assert!(collector.push(&overflow).is_err());
    assert_eq!(collector.finish().observations.len(), MAX_REPLAY_CASES);

    let mut collector = GapReplayCollector::new(NOW);
    let mut large = template;
    large.captured_request.context_text =
        Some("x".repeat(MAX_REPLAY_INPUT_BYTES / MAX_REPLAY_CASES));
    for index in 0..MAX_REPLAY_CASES - 1 {
        large.case_id = format!("large-{index}");
        large.historical_decision["event_id"] = json!(format!("large-{index}"));
        collector.push(&large).unwrap();
    }
    large.case_id = "large-overflow".into();
    large.historical_decision["event_id"] = json!("large-overflow");
    assert!(
        collector.push(&large).is_err(),
        "aggregate bytes include more than context text"
    );
    assert_eq!(
        collector.finish().coverage.supplied_cases,
        MAX_REPLAY_CASES - 1
    );
}
