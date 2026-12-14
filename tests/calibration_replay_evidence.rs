//! Calibration consumes complete frozen stage evidence, never just the returned
//! top-K list or a provider's unbound confidence estimate.

#[path = "support/calibration_fixture.rs"]
mod calibration_fixture;

use calibration_fixture::{fixture, reseal, unavailable};
use serde_json::{Value, json};
use skillranker::evaluation::calibration_replay::calibration_case_from_replay;
use skillranker::jev::wide;
use skillranker::learning::CalibrationSplit;
use skillranker::output::{ErrorKind, OutputDocument};
use std::collections::BTreeSet;

#[test]
fn calibration_keeps_every_offered_option_and_frozen_local_evidence() {
    let (record, label, mut replay) = fixture(10, &(0..8).collect::<Vec<_>>());
    replay.frozen_inputs.as_mut().unwrap().visible_roster[7].pre_fit_eligible = false;
    reseal(&mut replay);
    let case = calibration_case_from_replay(&record, &label, true, &replay).unwrap();
    assert_eq!(
        case.candidates.len(),
        8,
        "one returned suggestion is not the full choice set"
    );
    assert_eq!(
        case.timestamp_unix_ms, 1000,
        "capture time, not later export time"
    );
    assert_eq!(case.split, CalibrationSplit::Training);
    assert!(case.near_miss);
    assert_eq!(case.needs_skill_gate, Some(0.75));
    assert_eq!(case.phase.as_deref(), Some("debugging"));
    assert!(!case.candidates[7].eligible);
    assert_eq!(case.candidates[7].phase_match, 0.7);
    assert_eq!(case.candidates[7].content_hash, format!("{:064x}", 8));
    let response = replay.recorded_responses.rerank.as_ref().unwrap();
    for candidate in &case.candidates {
        assert_eq!(
            candidate.rerank_probability,
            response
                .distribution
                .iter()
                .find(|item| item.option_id == candidate.skill_id)
                .unwrap()
                .probability
        );
    }
    let sum: f64 = case
        .candidates
        .iter()
        .map(|candidate| candidate.rerank_probability)
        .sum::<f64>()
        + case.none_probability.unwrap();
    assert!((sum - 1.0).abs() < 1e-12, "ineligible mass is retained");
}

#[test]
fn calibration_proves_the_baseline_shortlist_instead_of_assuming_m8() {
    for offered in [vec![0, 1, 2, 3, 4], vec![0, 1, 2, 3, 4, 5, 6, 9]] {
        let (record, label, replay) = fixture(10, &offered);
        assert!(calibration_case_from_replay(&record, &label, false, &replay).is_err());
    }
    let (record, label, replay) = fixture(3, &[0, 1, 2]);
    assert_eq!(
        calibration_case_from_replay(&record, &label, false, &replay)
            .unwrap()
            .candidates
            .len(),
        3
    );
}

#[test]
fn calibration_preserves_configured_shortlists_and_proves_their_offered_sets() {
    for (shortlist_m, wide_count) in [(1, 3), (5, 10), (16, 20), (32, 40), (32, 3)] {
        let offered: Vec<_> = (0..shortlist_m.min(wide_count)).collect();
        let (record, label, mut replay) = fixture(wide_count, &offered);
        replay.local_evidence.scoring_profile.shortlist_m = Some(shortlist_m);
        reseal(&mut replay);
        let case = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
        assert_eq!(case.shortlist_m, Some(shortlist_m as u32));
        assert_eq!(case.candidates.len(), offered.len());
        assert_eq!(case.candidates[0].skill_id, "s_00");
    }

    for offered in [vec![0, 1, 2], vec![0, 1, 2, 3, 9]] {
        let (record, label, mut replay) = fixture(10, &offered);
        replay.local_evidence.scoring_profile.shortlist_m = Some(5);
        reseal(&mut replay);
        assert!(calibration_case_from_replay(&record, &label, false, &replay).is_err());
    }
}

#[test]
fn missing_legacy_shortlist_is_not_inferred_from_a_small_offered_set() {
    let (record, label, mut replay) = fixture(10, &[0, 1, 2]);
    assert!(replay.local_evidence.scoring_profile.shortlist_m.is_none());
    assert!(calibration_case_from_replay(&record, &label, false, &replay).is_err());
    replay.local_evidence.scoring_profile.shortlist_m = Some(3);
    reseal(&mut replay);
    assert_eq!(
        calibration_case_from_replay(&record, &label, false, &replay)
            .unwrap()
            .shortlist_m,
        Some(3),
    );
}

#[test]
fn calibration_does_not_drop_positive_retrieval_misses() {
    let (mut record, mut label, replay) = fixture(10, &(0..8).collect::<Vec<_>>());
    record.gate_score = None;
    label.acceptable_skills = BTreeSet::from(["s_09".into()]);
    let case = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
    assert_eq!(case.acceptable_skills, ["s_09"]);
    assert!(
        case.candidates
            .iter()
            .all(|candidate| candidate.skill_id != "s_09")
    );
    assert_eq!(case.needs_skill_gate, Some(0.75));
}

#[test]
fn calibration_refuses_unbound_frame_label_and_output_changes() {
    for mutation in 0..13 {
        let (mut record, mut label, mut replay) = fixture(3, &[0, 1, 2]);
        match mutation {
            0 => record.key.case_id = "different".into(),
            1 => label.case_id = "different".into(),
            2 => record.roster_skills.truncate(2),
            3 => record.suggested_skills[0] = "s_01".into(),
            4 => record.gate_score = Some(0.1),
            5 => {
                record.fits.insert("s_00".into(), 0.1);
            }
            6 => label.explicit_directive = Some("s_00".into()),
            7 => label.no_skill_needed = true,
            8 => {
                label.acceptable_skills.insert("s_foreign".into());
            }
            9 => record.operational_failure = true,
            10 => label.revision = 0,
            11 => label.adjudicator.clear(),
            _ => {
                replay.historical_decision["skills"][0]["content_hash"] = json!("9".repeat(64));
                reseal(&mut replay);
            }
        }
        assert!(
            calibration_case_from_replay(&record, &label, false, &replay).is_err(),
            "unbound mutation {mutation}"
        );
    }
}

#[test]
fn calibration_requires_current_complete_untransformed_recorded_evidence() {
    for mutation in 0..7 {
        let (record, label, mut replay) = fixture(3, &[0, 1, 2]);
        match mutation {
            0 => {
                replay.schema_version = 1;
                replay.frozen_inputs = None;
            }
            1 => replay.manifest.evidence_origin = "synthetic".into(),
            2 => replay.frozen_inputs.as_mut().unwrap().roster_complete = false,
            3 => replay.frozen_inputs.as_mut().unwrap().privacy_transformed = true,
            4 => replay.frozen_inputs.as_mut().unwrap().stages[0].privacy_transformed = true,
            5 => {
                replay
                    .frozen_inputs
                    .as_mut()
                    .unwrap()
                    .numeric_profile
                    .backend = "different-backend".into()
            }
            _ => replay.local_evidence.as_of_unix_ms = 1600,
        }
        reseal(&mut replay);
        assert!(
            calibration_case_from_replay(&record, &label, false, &replay).is_err(),
            "incomplete mutation {mutation}"
        );
    }
}

#[test]
fn calibration_low_gate_preserves_unknown_rerank_without_inventing_zero() {
    let (mut record, label, mut replay) = fixture(3, &[0, 1, 2]);
    let frozen = replay.frozen_inputs.as_mut().unwrap();
    frozen.stages.truncate(1);
    let wide_stage = &mut frozen.stages[0];
    let mut response: Value =
        serde_json::from_str(wide_stage.response_json.as_ref().unwrap()).unwrap();
    for (key, value) in [
        (wide::GATE_SPECIALIZED_METHOD, 0.1),
        (wide::GATE_MATERIAL_HELP, 0.1),
        (wide::GATE_CONTEXT_SUFFICES, 0.9),
    ] {
        response["answers"][key]["noul"] = json!(value);
    }
    wide_stage.response_json = Some(serde_json::to_string(&response).unwrap());
    let gate = wide::needs_skill(0.1, 0.1, 0.9);
    replay.recorded_responses.wide.as_mut().unwrap().gate_score = Some(gate);
    replay.recorded_responses.rerank = None;
    replay.local_evidence.scoring_profile.shortlist_m = Some(16);
    replay.manifest.stages_recorded = vec!["wide".into()];
    let history = &mut replay.historical_decision;
    history["decision"] = json!("abstain");
    history["reason"] = json!("low-need");
    history["skills"] = json!([]);
    history["needs_skill"] = json!(gate);
    history["choice_confidence"] = Value::Null;
    history["none_probability"] = Value::Null;
    history["omitted_rank_mass"] = Value::Null;
    history["roster"]["shortlist"] = json!(0);
    history["roster"]["provenance"]["rerank_set_id"] = Value::Null;
    record.decision = "abstain".into();
    record.relevance_abstention = true;
    record.suggested_skills.clear();
    record.gate_score = Some(gate);
    reseal(&mut replay);
    let case = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
    assert_eq!(case.needs_skill_gate, Some(gate));
    assert_eq!(case.none_probability, None);
    assert!(!case.stage2_present);
    assert_eq!(case.shortlist_m, Some(16));
    assert!(case.candidates.is_empty());
}

#[test]
fn measured_low_gate_replays_support_lower_thresholds_without_changing_the_baseline() {
    use skillranker::learning::{
        CURRENT_PRIOR_POLICY_VERSION, ManagedRankingPolicy, PriorSnapshot, evaluate_case_loss,
    };
    use skillranker::output::RunStatus;
    use skillranker::replay::{ReplayPolicy, execute_replay};

    for measurement_completed in [true, false] {
        let (mut record, label, mut replay) = fixture(3, &[0, 1, 2]);
        let wide_stage = &mut replay.frozen_inputs.as_mut().unwrap().stages[0];
        let mut response: Value =
            serde_json::from_str(wide_stage.response_json.as_ref().unwrap()).unwrap();
        for (key, value) in [
            (wide::GATE_SPECIALIZED_METHOD, 0.2),
            (wide::GATE_MATERIAL_HELP, 0.2),
            (wide::GATE_CONTEXT_SUFFICES, 0.8),
        ] {
            response["answers"][key]["noul"] = json!(value);
        }
        wide_stage.response_json = Some(serde_json::to_string(&response).unwrap());
        let gate = wide::needs_skill(0.2, 0.2, 0.8);
        replay.recorded_responses.wide.as_mut().unwrap().gate_score = Some(gate);
        replay.local_evidence.scoring_profile.shortlist_m = Some(8);
        let history = &mut replay.historical_decision;
        history["decision"] = json!("abstain");
        history["reason"] = json!("low-need");
        history["skills"] = json!([]);
        history["needs_skill"] = json!(gate);
        history["omitted_rank_mass"] = Value::Null;
        record.decision = "abstain".into();
        record.relevance_abstention = true;
        record.suggested_skills.clear();
        record.fits.clear();
        record.gate_score = Some(gate);
        if !measurement_completed {
            // The request was sent but did not answer. Its frozen input is
            // retained; neither replay nor calibration may fabricate a fit.
            replay.frozen_inputs.as_mut().unwrap().stages[1].response_json = None;
            replay.recorded_responses.rerank = None;
            replay.manifest.stages_recorded = vec!["wide".into()];
            history["choice_confidence"] = Value::Null;
            history["none_probability"] = Value::Null;
            history["usage"]["unknown_usage_attempts"] = json!(1);
        }
        reseal(&mut replay);
        let case = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
        assert!(!case.operationally_unavailable);
        assert_eq!(case.stage2_present, measurement_completed);
        assert_eq!(
            case.candidates.len(),
            if measurement_completed { 3 } else { 0 }
        );
        let priors = PriorSnapshot::from_judgments(&[], 0).unwrap();
        let score =
            |policy| evaluate_case_loss(&case, policy, &priors, CURRENT_PRIOR_POLICY_VERSION);
        assert_eq!(score(&ManagedRankingPolicy::BASELINE), Some(1));
        let lower_gate = ManagedRankingPolicy {
            gate_threshold: 0.1,
            ..ManagedRankingPolicy::BASELINE
        };
        assert_eq!(score(&lower_gate), measurement_completed.then_some(0));

        let baseline = execute_replay(&replay, None).unwrap();
        assert_eq!(baseline.run_status, RunStatus::Complete);
        assert_eq!(baseline.recomputed_decision.as_deref(), Some("abstain"));
        let answered = if measurement_completed { 2 } else { 1 };
        assert_eq!(
            baseline.document.as_value()["completeness"]["stages_required"],
            answered
        );
        assert_eq!(
            baseline.document.as_value()["completeness"]["stages_completed"],
            answered
        );
        let lower = execute_replay(
            &replay,
            Some(&ReplayPolicy {
                gate_threshold: Some(0.1),
                ..ReplayPolicy::default()
            }),
        )
        .unwrap();
        assert_eq!(
            lower.run_status,
            if measurement_completed {
                RunStatus::Complete
            } else {
                RunStatus::Partial
            }
        );
        assert_eq!(
            lower.recomputed_decision.as_deref(),
            measurement_completed.then_some("ranked")
        );
        assert_eq!(
            lower.document.as_value()["completeness"]["stages_required"],
            2
        );
        assert_eq!(
            lower.document.as_value()["completeness"]["stages_completed"],
            answered
        );
    }
}

#[test]
fn calibration_preserves_admitted_local_and_partial_provider_failures() {
    for retain_wide in [false, true] {
        let (mut record, label, mut replay) = fixture(3, &[0, 1, 2]);
        replay.local_evidence.scoring_profile.shortlist_m = Some(16);
        unavailable(&mut record, &mut replay, retain_wide);
        let case = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
        assert!(case.operationally_unavailable);
        assert_eq!(case.needs_skill_gate, retain_wide.then_some(0.75));
        assert_eq!(case.none_probability, None);
        assert!(!case.stage2_present);
        assert_eq!(case.shortlist_m, Some(16));
        assert!(case.candidates.is_empty());
    }
}

#[test]
fn calibration_cannot_turn_missing_capture_or_preflight_failure_into_an_attempt() {
    let (mut record, label, mut replay) = fixture(3, &[0, 1, 2]);
    unavailable(&mut record, &mut replay, false);
    replay.historical_decision = OutputDocument::failure_with_details(
        ErrorKind::NetworkDenied,
        "No admitted case.",
        "Review settings.",
        false,
    )
    .as_value()
    .clone();
    reseal(&mut replay);
    assert!(calibration_case_from_replay(&record, &label, false, &replay).is_err());

    let (record, label, mut replay) = fixture(3, &[0, 1, 2]);
    replay.frozen_inputs.as_mut().unwrap().stages[1].response_json = None;
    replay.recorded_responses.rerank = None;
    replay.manifest.stages_recorded = vec!["wide".into()];
    reseal(&mut replay);
    assert!(calibration_case_from_replay(&record, &label, false, &replay).is_err());
}

#[test]
fn calibration_cached_answers_do_not_require_new_http_attempts() {
    let (record, label, mut replay) = fixture(3, &[0, 1, 2]);
    replay.historical_decision["usage"] = json!({
        "requests":0,"http_attempts":0,"input_tokens":0,
        "output_tokens":0,"unknown_usage_attempts":0,
    });
    replay.historical_decision["cache"] =
        json!({"hit":true,"wide_hit":true,"rerank_hit":true,"age_ms":500,"stale":false});
    reseal(&mut replay);
    assert!(
        calibration_case_from_replay(&record, &label, false, &replay)
            .unwrap()
            .stage2_present
    );
}

#[test]
fn calibration_accepts_complete_binding_evidence_for_an_aliased_physical_skill() {
    let (mut record, label, mut replay) = fixture(1, &[0]);
    let frozen = replay.frozen_inputs.as_mut().unwrap();
    let mut alias = frozen.visible_roster[0].clone();
    alias.skill_id = "s_alias".into();
    alias.pre_fit_eligible = false;
    frozen.visible_roster.push(alias);
    record.roster_skills.push("s_alias".into());
    reseal(&mut replay);

    // The output counts one physical skill; the complete membership contains
    // its primary binding and alias. Only the primary was offered to Jev.
    assert_eq!(replay.historical_decision["roster"]["total"], 1);
    let case = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
    assert_eq!(case.candidates.len(), 1);
    assert_eq!(case.candidates[0].skill_id, "s_00");

    record.roster_skills.truncate(1);
    assert!(calibration_case_from_replay(&record, &label, false, &replay).is_err());
}

#[test]
fn cleanup_timeout_keeps_completed_frozen_stages_without_publishing_success_estimates() {
    let (mut record, label, mut replay) = fixture(3, &[0, 1, 2]);
    let history = &mut replay.historical_decision;
    history["decision"] = json!("unavailable");
    history["reason"] = json!("timeout");
    history["skills"] = json!([]);
    for field in [
        "needs_skill",
        "choice_confidence",
        "none_probability",
        "phase",
        "omitted_rank_mass",
    ] {
        history[field] = Value::Null;
    }
    history["error"] = OutputDocument::failure_with_details(
        ErrorKind::Timeout,
        "Cleanup completed after the deadline.",
        "Retry within the deadline.",
        false,
    )
    .as_value()["error"]
        .clone();
    history["usage"] = json!({
        "requests":2,"http_attempts":3,"input_tokens":200,
        "output_tokens":20,"unknown_usage_attempts":1,
    });
    let usage = history["usage"].clone();
    record.decision = "unavailable".into();
    record.operational_failure = true;
    record.suggested_skills.clear();
    reseal(&mut replay);

    let case = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
    assert!(case.operationally_unavailable);
    assert!(case.stage2_present);
    assert_eq!(case.candidates.len(), 3);
    assert_eq!(case.needs_skill_gate, Some(0.75));
    assert!(case.none_probability.is_some());
    assert_eq!(case.phase.as_deref(), Some("debugging"));
    assert_eq!(replay.frozen_inputs.as_ref().unwrap().stages.len(), 2);
    assert_eq!(replay.historical_decision["usage"], usage);

    // Withheld display values are distinct from inconsistent recorded values.
    for (field, changed) in [
        ("needs_skill", json!(0.1)),
        ("none_probability", json!(0.99)),
        ("phase", json!("planning")),
    ] {
        let mut inconsistent = replay.clone();
        inconsistent.historical_decision[field] = changed;
        reseal(&mut inconsistent);
        let error =
            calibration_case_from_replay(&record, &label, false, &inconsistent).unwrap_err();
        assert!(
            error.to_string().contains("metrics differ"),
            "{field}: {error}"
        );
    }
}

#[test]
fn optional_live_frame_binding_preserves_legacy_replays_and_is_part_of_the_seal() {
    use skillranker::replay::ReplayCase;
    use skillranker::replay::frozen::FrozenReplayInputs;

    let (_, _, legacy) = fixture(3, &[0, 1, 2]);
    let legacy_wire = serde_json::to_value(&legacy).unwrap();
    assert!(
        legacy_wire["frozen_inputs"]
            .get("evaluation_frame_digest")
            .is_none()
    );
    ReplayCase::from_json_bytes(&serde_json::to_vec(&legacy_wire).unwrap()).unwrap();

    let mut bound = legacy.clone();
    bound
        .frozen_inputs
        .as_mut()
        .unwrap()
        .evaluation_frame_digest = Some("0".repeat(64));
    assert!(
        bound.validate().is_err(),
        "adding a binding requires a new seal"
    );
    reseal(&mut bound);
    assert_ne!(
        bound.frozen_inputs.as_ref().unwrap().artifact_digest,
        legacy.frozen_inputs.as_ref().unwrap().artifact_digest,
    );
    ReplayCase::from_json_bytes(&serde_json::to_vec(&bound).unwrap()).unwrap();
    bound
        .frozen_inputs
        .as_mut()
        .unwrap()
        .evaluation_frame_digest = Some("1".repeat(64));
    assert!(
        bound.validate().is_err(),
        "a changed binding invalidates its seal"
    );

    bound
        .frozen_inputs
        .as_mut()
        .unwrap()
        .evaluation_frame_digest = Some("not-a-digest".into());
    FrozenReplayInputs::seal(&mut bound).unwrap();
    assert!(
        bound.validate().is_err(),
        "a seal cannot bless malformed digest data"
    );
}
