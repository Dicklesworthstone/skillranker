#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Calibration must not promote evidence the live selector would reject, or
//! compare different provider candidate sets using one recorded response.

mod support;

use serde_json::{Value, json};
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, CalibrationArtifact, CalibrationCaseInput, CalibrationSplit,
    LearningError, ManagedRankingPolicy, PhasePriorCell, PooledPriorCell, PriorJudgmentRecord,
    PriorSnapshot, SerializedPriorSnapshot, current_prior_delta, evaluate_case_loss,
    run_calibration_from_bytes, validate_calibration_artifact,
};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::process::Command;

fn artifact() -> Value {
    let mut cases = Vec::new();
    for (split, timestamp) in [("training", 100), ("validation", 200), ("holdout", 300)] {
        for (name, gate, acceptable, near_miss) in [
            ("positive", 0.8, vec!["target"], false),
            ("negative", 0.32, vec![], false),
            ("near-miss", 0.33, vec![], true),
        ] {
            cases.push(json!({
                "case_id": format!("{split}-{name}"),
                "family_id": format!("family-{split}-{name}"),
                "split": split,
                "timestamp_unix_ms": timestamp,
                "acceptable_skills": acceptable,
                "near_miss": near_miss,
                "needs_skill_gate": gate,
                "none_probability": 0.1,
                "stage2_present": true,
                "operationally_unavailable": false,
                "candidates": [
                    {"skill_id":"target", "content_hash":"revision-a", "eligible":true,
                     "rerank_probability":0.6, "fit":0.6, "phase_match":0.0},
                    {"skill_id":"decoy", "content_hash":"revision-b", "eligible":true,
                     "rerank_probability":0.3, "fit":0.5, "phase_match":0.0}
                ]
            }));
        }
    }
    let candidate = ManagedRankingPolicy {
        gate_threshold: 0.35,
        ..ManagedRankingPolicy::BASELINE
    };
    json!({
        "schema_version": 1,
        "policy_version": CURRENT_PRIOR_POLICY_VERSION,
        "inference_identity":support::calibration_inference_identity(),
        "min_split_cases": 3,
        "training_judgments": [],
        "candidate_policies": [candidate],
        "cases": cases
    })
}

fn run(value: &Value) -> Result<skillranker::learning::CalibrationReport, LearningError> {
    run_calibration_from_bytes(&serde_json::to_vec(value).unwrap())
}

fn first_case() -> CalibrationCaseInput {
    serde_json::from_value(artifact()["cases"][0].clone()).unwrap()
}

#[test]
fn complete_evidence_promotes_and_provider_rounding_remains_supported() {
    let report = run(&artifact()).unwrap();
    assert!(report.promotable);
    assert_eq!(report.selected_policy.gate_threshold, 0.35);
    assert_eq!(report.baseline_holdout.total_loss, 4);
    assert_eq!(report.selected_holdout.total_loss, 0);

    let mut rounded = artifact();
    for case in rounded["cases"].as_array_mut().unwrap() {
        // The real provider returns totals such as 0.99; these are accepted
        // and normalized, not rejected under a tighter rounding tolerance.
        case["candidates"][0]["rerank_probability"] = json!(0.59);
    }
    assert!(run(&rounded).unwrap().promotable);
}

#[test]
fn calibration_requires_a_temporal_holdout_after_all_validation_cases() {
    let original = artifact();
    for last_validation in [299_u64, 300, 301] {
        let mut value = original.clone();
        let cases = value["cases"].as_array_mut().unwrap();
        // Reordering the JSONL input cannot repair or invalidate the split.
        cases.reverse();
        let validation = cases
            .iter_mut()
            .find(|case| case["case_id"] == "validation-negative")
            .unwrap();
        validation["timestamp_unix_ms"] = json!(last_validation);
        let input: CalibrationArtifact = serde_json::from_value(value.clone()).unwrap();
        if last_validation < 300 {
            validate_calibration_artifact(&input).unwrap();
            assert!(run(&value).unwrap().promotable);
        } else {
            assert!(matches!(
                validate_calibration_artifact(&input),
                Err(LearningError::SplitContamination(_))
            ));
            assert!(matches!(
                run(&value),
                Err(LearningError::SplitContamination(_))
            ));
        }
    }
}

fn artifact_with_shortlist(shortlist_m: u32) -> Value {
    let mut value = artifact();
    let baseline = ManagedRankingPolicy {
        top_k: 5.min(shortlist_m),
        shortlist_m,
        ..ManagedRankingPolicy::BASELINE
    };
    let candidate = ManagedRankingPolicy {
        gate_threshold: 0.35,
        ..baseline.clone()
    };
    value["schema_version"] = json!(4);
    value["baseline_policy"] = json!(baseline);
    value["candidate_policies"] = json!([candidate]);
    for case in value["cases"].as_array_mut().unwrap() {
        case["shortlist_m"] = json!(shortlist_m);
        let mut candidates = vec![json!({
            "skill_id":"target", "content_hash":"revision-a", "eligible":true,
            "rerank_probability":if shortlist_m == 1 { 0.9 } else { 0.6 },
            "fit":0.6, "phase_match":0.0,
        })];
        for index in 1..shortlist_m {
            candidates.push(json!({
                "skill_id":format!("decoy-{index}"),
                "content_hash":format!("revision-{index}"), "eligible":true,
                "rerank_probability":0.3 / f64::from(shortlist_m - 1),
                "fit":0.5, "phase_match":0.0,
            }));
        }
        case["candidates"] = json!(candidates);
    }
    value
}

#[test]
fn captured_nondefault_shortlists_support_threshold_calibration() {
    for shortlist_m in [1, 5, 8, 16, 32] {
        let value = artifact_with_shortlist(shortlist_m);
        let report = run(&value).unwrap();
        assert!(report.promotable, "M={shortlist_m}");
        assert_eq!(report.selected_policy.shortlist_m, shortlist_m);
        assert_eq!(report.baseline_policy.shortlist_m, shortlist_m);
        assert_eq!(report.baseline_holdout.total_loss, 4);
        assert_eq!(report.selected_holdout.total_loss, 0);
        let case: CalibrationCaseInput = serde_json::from_value(value["cases"][0].clone()).unwrap();
        assert_eq!(
            evaluate_case_loss(
                &case,
                &report.selected_policy,
                &PriorSnapshot::default(),
                CURRENT_PRIOR_POLICY_VERSION,
            ),
            Some(0),
        );
    }
}

#[test]
fn calibration_shortlist_evidence_is_explicit_and_bound_to_one_policy() {
    let original = artifact_with_shortlist(16);
    for mutation in 0..7 {
        let mut value = original.clone();
        match mutation {
            0 => {
                value["cases"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("shortlist_m");
            }
            1 => value["cases"][0]["shortlist_m"] = json!(8),
            2 => value["candidate_policies"][0]["shortlist_m"] = json!(32),
            3 => value["baseline_policy"]["shortlist_m"] = json!(32),
            4 => value["cases"][0]["shortlist_m"] = json!(0),
            5 => value["cases"][0]["shortlist_m"] = json!(33),
            _ => value["schema_version"] = json!(3),
        }
        assert!(
            run(&value).is_err(),
            "unbound shortlist mutation {mutation}"
        );
    }
    // Legacy input cannot acquire a new candidate-set meaning from a field
    // that its schema never declared, even when that field happens to say 8.
    let mut legacy = artifact();
    legacy["cases"][0]["shortlist_m"] = json!(8);
    assert!(run(&legacy).is_err());
    let mut no_baseline = original;
    no_baseline
        .as_object_mut()
        .unwrap()
        .remove("baseline_policy");
    assert!(run(&no_baseline).is_err());
}

#[test]
fn configured_shortlist_size_survives_small_roster_clamping() {
    let mut value = artifact_with_shortlist(1);
    value["baseline_policy"]["shortlist_m"] = json!(32);
    value["candidate_policies"][0]["shortlist_m"] = json!(32);
    for case in value["cases"].as_array_mut().unwrap() {
        case["shortlist_m"] = json!(32);
    }
    let report = run(&value).unwrap();
    assert!(report.promotable);
    assert_eq!(report.selected_policy.shortlist_m, 32);
    let case: CalibrationCaseInput = serde_json::from_value(value["cases"][0].clone()).unwrap();
    let incompatible = ManagedRankingPolicy {
        shortlist_m: 1,
        ..report.selected_policy
    };
    assert_eq!(
        evaluate_case_loss(
            &case,
            &incompatible,
            &PriorSnapshot::default(),
            CURRENT_PRIOR_POLICY_VERSION,
        ),
        None,
        "one offered option does not prove the configured M was one",
    );
}

#[test]
fn invalid_estimates_are_rejected_in_every_split_before_promotion() {
    for index in [0, 3, 6] {
        for field in ["needs_skill_gate", "none_probability"] {
            for invalid in [-0.01, 1.01] {
                let mut value = artifact();
                value["cases"][index][field] = json!(invalid);
                assert!(matches!(run(&value), Err(LearningError::MalformedInput(_))));
            }
        }
        for field in ["rerank_probability", "fit", "phase_match"] {
            for invalid in [-0.01, 1.01] {
                let mut value = artifact();
                value["cases"][index]["candidates"][0][field] = json!(invalid);
                assert!(matches!(run(&value), Err(LearningError::MalformedInput(_))));
            }
        }
    }
    // Direct library callers cannot bypass JSON's finite-number restriction.
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut case = first_case();
        case.candidates[0].fit = invalid;
        assert_eq!(
            evaluate_case_loss(
                &case,
                &ManagedRankingPolicy::BASELINE,
                &PriorSnapshot::default(),
                CURRENT_PRIOR_POLICY_VERSION
            ),
            None
        );
    }
}

#[test]
fn distribution_validation_keeps_excluded_options_in_the_sum() {
    for (none, first, second) in [(0.0, 0.0, 0.0), (0.1, 0.2, 0.2), (0.5, 0.6, 0.3)] {
        let mut value = artifact();
        value["cases"][0]["none_probability"] = json!(none);
        value["cases"][0]["candidates"][0]["rerank_probability"] = json!(first);
        value["cases"][0]["candidates"][1]["rerank_probability"] = json!(second);
        assert!(matches!(run(&value), Err(LearningError::MalformedInput(_))));
    }
    let mut value = artifact();
    value["cases"][0]["candidates"][1]["eligible"] = json!(false);
    // The remaining eligible probabilities sum to only 0.7. The full captured
    // distribution still sums to one and remains valid.
    assert!(run(&value).unwrap().promotable);
}

#[test]
fn accepted_distribution_is_normalized_before_production_epsilon_clipping() {
    let mut case = first_case();
    case.none_probability = Some(0.0);
    case.candidates[0].skill_id = "aaa".into();
    case.candidates[0].rerank_probability = 0.000_000_9;
    case.candidates[0].fit = 0.5;
    case.candidates[1].skill_id = "bbb".into();
    case.candidates[1].rerank_probability = 0.000_001;
    case.candidates[1].fit = 0.5;
    let mut excluded = case.candidates[0].clone();
    excluded.skill_id = "excluded".into();
    excluded.rerank_probability = 0.989_998_1;
    excluded.eligible = false;
    case.candidates.push(excluded);
    case.acceptable_skills = vec!["bbb".into()];
    // The raw probabilities tie after clipping at 1e-6, incorrectly favoring
    // aaa. Live normalization of the accepted 0.99 sum leaves bbb above the
    // clipping floor and correctly resolves the preference.
    assert_eq!(
        evaluate_case_loss(
            &case,
            &ManagedRankingPolicy::BASELINE,
            &PriorSnapshot::default(),
            CURRENT_PRIOR_POLICY_VERSION
        ),
        Some(0)
    );
}

#[test]
fn eligibility_and_stage_completeness_must_be_explicit() {
    for field in ["eligible", "phase_match"] {
        let mut value = artifact();
        value["cases"][0]["candidates"][0]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(matches!(run(&value), Err(LearningError::MalformedInput(_))));
    }
    let mut value = artifact();
    value["cases"][0]
        .as_object_mut()
        .unwrap()
        .remove("stage2_present");
    assert!(matches!(run(&value), Err(LearningError::MalformedInput(_))));

    let mut value = artifact();
    value["cases"][0]["stage2_present"] = json!(false);
    assert!(matches!(run(&value), Err(LearningError::MalformedInput(_))));

    let mut case = first_case();
    case.needs_skill_gate = Some(0.2);
    case.stage2_present = false;
    case.candidates.clear();
    assert_eq!(
        evaluate_case_loss(
            &case,
            &ManagedRankingPolicy::BASELINE,
            &PriorSnapshot::default(),
            CURRENT_PRIOR_POLICY_VERSION
        ),
        Some(1)
    );
    let lower_gate = ManagedRankingPolicy {
        gate_threshold: 0.1,
        ..ManagedRankingPolicy::BASELINE
    };
    assert_eq!(
        evaluate_case_loss(
            &case,
            &lower_gate,
            &PriorSnapshot::default(),
            CURRENT_PRIOR_POLICY_VERSION
        ),
        None
    );
}

#[test]
fn duplicate_and_reserved_skill_definitions_cannot_change_the_comparison() {
    let mut duplicate = artifact();
    duplicate["cases"][0]["candidates"][1]["skill_id"] = json!("target");
    assert!(matches!(
        run(&duplicate),
        Err(LearningError::MalformedInput(_))
    ));
    for field in ["skill_id", "content_hash"] {
        let mut value = artifact();
        value["cases"][0]["candidates"][0][field] = json!("");
        assert!(matches!(run(&value), Err(LearningError::MalformedInput(_))));
    }
    let mut reserved = artifact();
    reserved["cases"][0]["candidates"][0]["skill_id"] = json!("__none__");
    assert!(matches!(
        run(&reserved),
        Err(LearningError::MalformedInput(_))
    ));
    let mut duplicate_label = artifact();
    duplicate_label["cases"][0]["acceptable_skills"] = json!(["target", "target"]);
    assert!(matches!(
        run(&duplicate_label),
        Err(LearningError::MalformedInput(_))
    ));

    let mut missed = first_case();
    missed.acceptable_skills = vec!["outside-the-shortlist".into()];
    // A full-roster judgment can legitimately name an unretrieved target.
    assert_eq!(
        evaluate_case_loss(
            &missed,
            &ManagedRankingPolicy::BASELINE,
            &PriorSnapshot::default(),
            CURRENT_PRIOR_POLICY_VERSION
        ),
        Some(2)
    );
}

#[test]
fn changed_shortlist_requires_new_responses_and_cannot_be_promoted() {
    for shortlist in [5, 9, 32] {
        let mut value = artifact();
        value["candidate_policies"][0]["shortlist_m"] = json!(shortlist);
        assert!(matches!(
            run(&value),
            Err(LearningError::InsufficientCohort(_))
        ));
        let policy = ManagedRankingPolicy {
            shortlist_m: shortlist,
            ..ManagedRankingPolicy::BASELINE
        };
        assert_eq!(
            evaluate_case_loss(
                &first_case(),
                &policy,
                &PriorSnapshot::default(),
                CURRENT_PRIOR_POLICY_VERSION
            ),
            None
        );
    }
    let mut empty = artifact();
    empty["cases"][0]["candidates"] = json!([]);
    empty["cases"][0]["none_probability"] = json!(1.0);
    assert!(matches!(run(&empty), Err(LearningError::MalformedInput(_))));
}

#[test]
fn priors_cannot_rescue_ineligible_low_fit_or_sentinel_losing_candidates() {
    let mut case = first_case();
    case.none_probability = Some(0.2);
    case.candidates[0].rerank_probability = 0.7;
    case.candidates[0].fit = 0.31;
    case.candidates[1].rerank_probability = 0.1;
    case.candidates[1].fit = 0.999;
    case.candidates[1].phase_match = 1.0;
    let priors = PriorSnapshot::from_serialized(SerializedPriorSnapshot {
        schema_version: 1,
        as_of_unix_ms: 1,
        by_phase: vec![],
        pooled: vec![PooledPriorCell {
            skill_id: "decoy".into(),
            content_hash: "revision-b".into(),
            policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
            useful: 100,
            judged: 100,
        }],
    })
    .unwrap();
    let policy = ManagedRankingPolicy {
        w_prior: 0.5,
        w_phase: 1.0,
        ..ManagedRankingPolicy::BASELINE
    };
    assert_eq!(
        evaluate_case_loss(&case, &policy, &priors, CURRENT_PRIOR_POLICY_VERSION),
        Some(0)
    );
    case.candidates[0].fit = 0.1;
    assert_eq!(
        evaluate_case_loss(&case, &policy, &priors, CURRENT_PRIOR_POLICY_VERSION),
        Some(1)
    );
    case.candidates[0].fit = 0.8;
    case.candidates[0].eligible = false;
    assert_eq!(
        evaluate_case_loss(&case, &policy, &priors, CURRENT_PRIOR_POLICY_VERSION),
        Some(1)
    );
    case.candidates[0].eligible = true;
    case.candidates[0].rerank_probability = 0.2;
    case.candidates[1].rerank_probability = 0.2;
    case.none_probability = Some(0.6);
    assert_eq!(
        evaluate_case_loss(&case, &policy, &priors, CURRENT_PRIOR_POLICY_VERSION),
        Some(1)
    );
}

#[test]
fn calibration_uses_production_pooled_priors_when_phase_cells_disagree() {
    let mut case = first_case();
    case.phase = Some("debugging".into());
    case.candidates[0].rerank_probability = 0.44;
    case.candidates[1].rerank_probability = 0.46;
    case.candidates[0].fit = 0.5;
    case.candidates[1].fit = 0.5;
    let policy = ManagedRankingPolicy {
        w_prior: 0.5,
        ..ManagedRankingPolicy::BASELINE
    };
    for (pooled_useful, phase_useful, expected_loss) in [(80, 1, 0), (20, 19, 2)] {
        let priors = PriorSnapshot::from_serialized(SerializedPriorSnapshot {
            schema_version: 1,
            as_of_unix_ms: 1,
            pooled: vec![PooledPriorCell {
                skill_id: "target".into(),
                content_hash: "revision-a".into(),
                policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
                useful: pooled_useful,
                judged: 100,
            }],
            by_phase: vec![PhasePriorCell {
                skill_id: "target".into(),
                content_hash: "revision-a".into(),
                policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
                phase: "debugging".into(),
                useful: phase_useful,
                judged: 20,
            }],
        })
        .unwrap();
        let pooled_delta = current_prior_delta(&priors, "target", "revision-a");
        let phase_delta = priors.prior_delta(
            "target",
            "revision-a",
            CURRENT_PRIOR_POLICY_VERSION,
            Some("debugging"),
        );
        if pooled_useful == 80 {
            assert!(pooled_delta > 0.0 && phase_delta < 0.0);
        } else {
            assert_eq!(pooled_delta, 0.0);
            assert!(phase_delta > 0.0);
        }
        // Positive pooled evidence changes the live winner; phase-only gains
        // cannot make calibration claim a recommendation live would not make.
        assert_eq!(
            evaluate_case_loss(&case, &policy, &priors, CURRENT_PRIOR_POLICY_VERSION),
            Some(expected_loss)
        );
    }
}

#[test]
fn historical_artifacts_can_tune_thresholds_but_cannot_promote_incompatible_priors() {
    const HISTORICAL_VERSION: &str = "jev.rerank.v1";
    let mut value = artifact();
    value["policy_version"] = json!(HISTORICAL_VERSION);
    value["candidate_policies"][0]["w_prior"] = json!(0.5);
    let error = run(&value).unwrap_err();
    assert!(matches!(&error, LearningError::InsufficientCohort(_)));
    assert!(error.to_string().contains("w_prior=0"));
    assert!(error.to_string().contains(CURRENT_PRIOR_POLICY_VERSION));
    let prior_policy = ManagedRankingPolicy {
        w_prior: 0.5,
        ..ManagedRankingPolicy::BASELINE
    };
    assert_eq!(
        evaluate_case_loss(
            &first_case(),
            &prior_policy,
            &PriorSnapshot::default(),
            HISTORICAL_VERSION
        ),
        None
    );

    // The generated grid omits unsupported prior weights while retaining
    // usable historical evidence for gate/fit tuning.
    value["candidate_policies"] = json!([]);
    let threshold_report = run(&value).unwrap();
    assert!(threshold_report.promotable);
    assert_eq!(threshold_report.selected_policy.w_prior, 0.0);
    assert_eq!(threshold_report.non_estimable_candidates, 0);

    // This cohort can improve only with its historical prior namespace.
    // Current production cannot consume that namespace, so it must retain
    // the baseline instead of promoting the apparent prior-only gain.
    for case in value["cases"].as_array_mut().unwrap() {
        case["needs_skill_gate"] = if case["acceptable_skills"].as_array().unwrap().is_empty() {
            json!(0.05)
        } else {
            json!(0.8)
        };
        case["candidates"][0]["rerank_probability"] = json!(0.44);
        case["candidates"][1]["rerank_probability"] = json!(0.46);
        case["candidates"][0]["fit"] = json!(0.5);
        case["candidates"][1]["fit"] = json!(0.5);
    }
    let labels: Vec<_> = (0..25)
        .map(|index| {
            let mut label = judgment();
            label.event_id = format!("historical-{index}");
            label.policy_version = HISTORICAL_VERSION.into();
            label
        })
        .collect();
    value["training_judgments"] = serde_json::to_value(labels).unwrap();
    let report = run(&value).unwrap();
    assert!(!report.promotable);
    assert_eq!(report.selected_policy, ManagedRankingPolicy::BASELINE);
    assert_eq!(report.selected_holdout.total_loss, 2);
    assert_eq!(report.non_estimable_candidates, 0);
}

fn judgment() -> PriorJudgmentRecord {
    PriorJudgmentRecord {
        event_id: "event-a".into(),
        skill_id: "target".into(),
        content_hash: "revision-a".into(),
        policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
        phase: Some("debugging".into()),
        useful: true,
        label_source: "independent_judgment".into(),
        judged_at_unix_ms: 10,
    }
}

#[test]
fn duplicate_prior_labels_and_cells_are_rejected_and_future_labels_are_excluded() {
    let label = judgment();
    let mut revision = label.clone();
    revision.useful = false;
    for records in [[label.clone(), revision.clone()], [revision, label.clone()]] {
        assert!(matches!(
            PriorSnapshot::from_judgments(&records, 100),
            Err(LearningError::MalformedInput(_))
        ));
    }
    let past = PriorSnapshot::from_judgments(std::slice::from_ref(&label), 10).unwrap();
    assert!(past.prior_delta("target", "revision-a", CURRENT_PRIOR_POLICY_VERSION, None) > 0.0);
    assert!(
        PriorSnapshot::from_judgments(&[label], 9)
            .unwrap()
            .is_empty()
    );

    let serialized = past.to_serialized();
    let mut duplicate = serialized.clone();
    duplicate.pooled.push(duplicate.pooled[0].clone());
    assert!(matches!(
        PriorSnapshot::from_serialized(duplicate),
        Err(LearningError::MalformedInput(_))
    ));
    let mut duplicate = serialized.clone();
    duplicate.by_phase.push(duplicate.by_phase[0].clone());
    assert!(matches!(
        PriorSnapshot::from_serialized(duplicate),
        Err(LearningError::MalformedInput(_))
    ));

    let mut inflated = serialized.clone();
    inflated.by_phase[0].judged = 2;
    assert!(matches!(
        PriorSnapshot::from_serialized(inflated),
        Err(LearningError::MalformedInput(_))
    ));
    let mut orphan = serialized;
    orphan.by_phase[0].skill_id = "different".into();
    assert!(matches!(
        PriorSnapshot::from_serialized(orphan),
        Err(LearningError::MalformedInput(_))
    ));
}

#[test]
fn operational_failures_keep_their_loss_in_the_full_declared_cohort() {
    let mut value = artifact();
    value["cases"][7]["operationally_unavailable"] = json!(true);
    let report = run(&value).unwrap();
    assert_eq!(report.baseline_holdout.total_cases, 3);
    assert_eq!(report.selected_holdout.total_cases, 3);
    assert_eq!(report.selected_holdout.operational_failures, 1);
    assert_eq!(report.selected_holdout.total_loss, 2);
    let mut case = first_case();
    case.split = CalibrationSplit::Holdout;
    case.operationally_unavailable = true;
    assert_eq!(
        evaluate_case_loss(
            &case,
            &ManagedRankingPolicy::BASELINE,
            &PriorSnapshot::default(),
            CURRENT_PRIOR_POLICY_VERSION
        ),
        Some(2)
    );
}

#[test]
fn cli_rejects_invalid_promotion_without_writing_configuration_or_state() {
    let root = support::private_store_dir("calibration-invalid-evidence");
    for dir in ["config/sr", "home", "state", "workspace"] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join(dir))
            .unwrap();
    }
    let config_path = root.join("config/sr/config.toml");
    let config = "[network]\nenabled = false\n";
    std::fs::write(&config_path, config).unwrap();
    std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let eval_path = root.join("workspace/evaluation.json");
    let mut value = artifact();
    value["cases"][0]["candidates"][0]["fit"] = json!(1.2);
    std::fs::write(&eval_path, serde_json::to_vec(&value).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sr"))
        .env_clear()
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("state"))
        .current_dir(root.join("workspace"))
        .args(["calibrate", "--evaluation"])
        .arg(&eval_path)
        .args(["--apply", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["decision"], "unavailable");
    assert_eq!(report["error"]["kind"], "malformed-input");
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), config);
    assert_eq!(std::fs::read_dir(root.join("state")).unwrap().count(), 0);
}

#[test]
fn unavailable_provider_metrics_stay_unknown_and_failures_keep_their_loss() {
    let mut value = artifact();
    for index in [0, 3, 6] {
        value["cases"][index]["needs_skill_gate"] = Value::Null;
        value["cases"][index]["none_probability"] = Value::Null;
        value["cases"][index]["stage2_present"] = json!(false);
        value["cases"][index]["candidates"] = json!([]);
        value["cases"][index]["operationally_unavailable"] = json!(true);
    }
    let parsed: CalibrationArtifact = serde_json::from_value(value.clone()).unwrap();
    validate_calibration_artifact(&parsed).unwrap();
    let serialized = serde_json::to_value(&parsed).unwrap();
    assert!(serialized["cases"][3]["needs_skill_gate"].is_null());
    assert!(serialized["cases"][3]["none_probability"].is_null());
    let report = run(&value).unwrap();
    assert_eq!(report.baseline_validation.total_cases, 3);
    assert_eq!(report.baseline_validation.operational_failures, 1);
    assert_eq!(report.baseline_validation.total_loss, 6);
    assert_eq!(report.selected_validation.total_loss, 2);
    assert_eq!(report.selected_holdout.total_cases, 3);
    assert_eq!(report.selected_holdout.operational_failures, 1);
    assert_eq!(report.selected_holdout.total_loss, 2);

    // A missing successful response is not an observed low gate.
    value["cases"][3]["operationally_unavailable"] = json!(false);
    assert!(matches!(
        run(&value),
        Err(LearningError::InsufficientCohort(reason)) if reason.contains("validation split")
    ));
}

#[test]
fn low_gate_evidence_needs_no_imputed_rerank_sentinel() {
    let mut value = artifact();
    for case in value["cases"].as_array_mut().unwrap() {
        if case["acceptable_skills"].as_array().unwrap().is_empty() {
            case["needs_skill_gate"] = json!(0.2);
            case["none_probability"] = Value::Null;
            case["stage2_present"] = json!(false);
            case["candidates"] = json!([]);
        }
    }
    let lower_gate = ManagedRankingPolicy {
        gate_threshold: 0.1,
        ..ManagedRankingPolicy::BASELINE
    };
    value["candidate_policies"]
        .as_array_mut()
        .unwrap()
        .push(json!(lower_gate));
    let report = run(&value).unwrap();
    assert_eq!(report.baseline_validation.total_loss, 0);
    assert_eq!(report.selected_holdout.total_loss, 0);
    assert_eq!(report.non_estimable_candidates, 1);
    assert_eq!(report.selected_policy, ManagedRankingPolicy::BASELINE);
}

#[test]
fn recorded_rerank_requires_both_gate_and_none_measurements() {
    for field in ["needs_skill_gate", "none_probability"] {
        for omit in [false, true] {
            let mut value = artifact();
            if omit {
                value["cases"][0].as_object_mut().unwrap().remove(field);
            } else {
                value["cases"][0][field] = Value::Null;
            }
            let parsed: CalibrationArtifact = serde_json::from_value(value.clone()).unwrap();
            assert!(matches!(
                validate_calibration_artifact(&parsed),
                Err(LearningError::MalformedInput(_))
            ));
            assert!(matches!(run(&value), Err(LearningError::MalformedInput(_))));
        }
    }
}

#[test]
fn export_validation_checks_structure_without_scoring_the_holdout() {
    let mut value = artifact();
    value["cases"][6]["needs_skill_gate"] = Value::Null;
    value["cases"][6]["none_probability"] = Value::Null;
    value["cases"][6]["stage2_present"] = json!(false);
    value["cases"][6]["candidates"] = json!([]);
    let parsed: CalibrationArtifact = serde_json::from_value(value.clone()).unwrap();
    validate_calibration_artifact(&parsed).unwrap();
    assert!(matches!(
        run(&value),
        Err(LearningError::InsufficientCohort(reason)) if reason.contains("holdout split")
    ));

    value["cases"][3]["family_id"] = value["cases"][0]["family_id"].clone();
    let contaminated: CalibrationArtifact = serde_json::from_value(value).unwrap();
    assert!(matches!(
        validate_calibration_artifact(&contaminated),
        Err(LearningError::SplitContamination(_))
    ));
}
