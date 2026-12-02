//! Valid in-memory captured evidence for calibration/export integration tests.
#![allow(dead_code)]

use serde_json::{Value, json};
use skillranker::evaluation::{CaseKey, EvaluationCaseRecord, EvaluationSplit, JudgedLabel};
use skillranker::jev::codec::{Answer, Question, Request, RequestFormat, Response};
use skillranker::jev::{rerank, wide};
use skillranker::output::{ErrorKind, OutputDocument};
use skillranker::replay::frozen::{
    FrozenMember, FrozenOption, FrozenReplayInputs, FrozenScoreInput, FrozenStage,
};
use skillranker::replay::{
    CandidateFitItem, CapturedCandidate, CapturedLocalEvidence, CapturedRequest,
    CapturedScoringProfile, ChoiceDistributionItem, RecordedRerankChoice, RecordedResponses,
    RecordedWideChoice, ReplayCase, ReplayManifest,
};
use std::collections::{BTreeMap, BTreeSet};

fn stage(name: &str, options: Vec<FrozenOption>) -> (FrozenStage, Response) {
    let choice_id = if name == "wide" {
        wide::WHICH
    } else {
        rerank::RERANK
    };
    let mut questions = vec![(
        choice_id.into(),
        Question::choice(
            json!("Assess usefulness for the next step."),
            options
                .iter()
                .map(|option| (option.option_id.clone(), "Skill description".into()))
                .chain(std::iter::once((wide::NONE_OPTION.into(), "None".into()))),
        )
        .unwrap(),
    )];
    let total = (options.len() * (options.len() + 1)) as f64 / 2.0 + 0.5;
    let mut probabilities = serde_json::Map::new();
    probabilities.insert(wide::NONE_OPTION.into(), json!(0.5 / total));
    for (index, option) in options.iter().enumerate() {
        probabilities.insert(
            option.option_id.clone(),
            json!((options.len() - index) as f64 / total),
        );
    }
    let mut answers = serde_json::Map::new();
    answers.insert(
        choice_id.into(),
        json!({
            "type":"choice", "choice":options[0].option_id,
            "probabilities":probabilities, "confidence":0.81,
        }),
    );
    if name == "wide" {
        for (key, value) in [
            (wide::GATE_SPECIALIZED_METHOD, 0.75),
            (wide::GATE_MATERIAL_HELP, 0.75),
            (wide::GATE_CONTEXT_SUFFICES, 0.25),
        ] {
            questions.push((
                key.into(),
                Question::Noul {
                    instructions: json!("Assess need."),
                    criteria: None,
                },
            ));
            answers.insert(key.into(), json!({"type":"noul", "noul":value}));
        }
        let phases = [
            "conversing",
            "debugging",
            "implementing",
            "other",
            "planning",
            "releasing",
            "reviewing",
            "testing",
        ];
        questions.push((
            wide::PHASE.into(),
            Question::choice(
                json!("Which phase?"),
                phases.into_iter().map(|phase| (phase.into(), phase.into())),
            )
            .unwrap(),
        ));
        let phase_probabilities: BTreeMap<_, _> = phases
            .into_iter()
            .map(|phase| (phase, if phase == "debugging" { 1.0 } else { 0.0 }))
            .collect();
        answers.insert(
            wide::PHASE.into(),
            json!({
                "type":"choice", "choice":"debugging",
                "probabilities":phase_probabilities, "confidence":0.9,
            }),
        );
    } else {
        for (index, option) in options.iter().enumerate() {
            let key = format!("{}{}", rerank::FIT_PREFIX, option.option_id);
            questions.push((
                key.clone(),
                Question::Noul {
                    instructions: json!("Does it fit?"),
                    criteria: None,
                },
            ));
            answers.insert(
                key,
                json!({"type":"noul", "noul":(0.9 - index as f64 * 0.05).max(0.05)}),
            );
        }
    }
    let request = Request::new(
        "jev-latest".into(),
        json!({"latest_user_request":"Diagnose the parser."}),
        questions,
    )
    .unwrap();
    let response = request
        .decode_response(
            &serde_json::to_vec(&json!({
                "model":"jev-latest", "answers":answers,
                "usage":{"input_tokens":100,"output_tokens":10},
            }))
            .unwrap(),
        )
        .unwrap();
    let mut stage = FrozenStage {
        stage: name.into(),
        questions_version: if name == "wide" {
            wide::WIDE_POLICY_VERSION
        } else {
            rerank::RERANK_POLICY_VERSION
        }
        .into(),
        request_json: String::from_utf8(request.to_json().unwrap()).unwrap(),
        wire_request_json: String::from_utf8(
            request.to_wire_json(RequestFormat::TypeSafe).unwrap(),
        )
        .unwrap(),
        request_format: "typesafe".into(),
        wire_version: "jev-provider-wire-v1".into(),
        options,
        response_json: None,
        privacy_transformed: false,
    };
    stage.record_response(&response).unwrap();
    (stage, response)
}

fn projected_distribution(
    stage: &FrozenStage,
    response: &Response,
) -> (String, f64, Vec<ChoiceDistributionItem>) {
    let key = if stage.stage == "wide" {
        wide::WHICH
    } else {
        rerank::RERANK
    };
    let Answer::Choice(choice) = &response.answers[key] else {
        panic!("choice fixture")
    };
    let resolve = |id: &str| {
        if id == wide::NONE_OPTION {
            id.to_owned()
        } else {
            stage
                .options
                .iter()
                .find(|option| option.option_id == id)
                .unwrap()
                .skill_id
                .clone()
        }
    };
    (
        resolve(choice.choice()),
        choice.normalized_probability(choice.choice()).unwrap(),
        choice
            .normalized_probabilities()
            .into_iter()
            .map(|(id, probability)| ChoiceDistributionItem {
                option_id: resolve(&id),
                probability,
            })
            .collect(),
    )
}

pub fn fixture(
    wide_count: usize,
    offered: &[usize],
) -> (EvaluationCaseRecord, JudgedLabel, ReplayCase) {
    let candidates: Vec<_> = (0..wide_count)
        .map(|index| CapturedCandidate {
            skill_id: format!("s_{index:02}"),
            invocation_name: format!("skill-{index:02}"),
            content_hash: format!("{:064x}", index + 1),
            source: "workspace".into(),
            usage_kind: "workflow".into(),
            visibility: Some("unverified".into()),
            description: Some("A diagnostic method.".into()),
            excerpt: None,
        })
        .collect();
    let options: Vec<_> = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| FrozenOption {
            option_id: format!("o{index:03}"),
            skill_id: candidate.skill_id.clone(),
            content_hash: candidate.content_hash.clone(),
        })
        .collect();
    let (wide_stage, wide_answer) = stage("wide", options.clone());
    let (rerank_stage, rerank_answer) = stage(
        "rerank",
        offered
            .iter()
            .map(|&index| options[index].clone())
            .collect(),
    );
    let (wide_choice, wide_probability, wide_distribution) =
        projected_distribution(&wide_stage, &wide_answer);
    let (rerank_choice, rerank_probability, rerank_distribution) =
        projected_distribution(&rerank_stage, &rerank_answer);
    let fits: Vec<_> = rerank_stage
        .options
        .iter()
        .map(|option| {
            let Answer::Noul(fit) =
                rerank_answer.answers[&format!("{}{}", rerank::FIT_PREFIX, option.option_id)]
            else {
                panic!("fit fixture")
            };
            CandidateFitItem {
                skill_id: option.skill_id.clone(),
                fit,
            }
        })
        .collect();
    let selected = &candidates[offered[0]];
    let mut history: Value =
        serde_json::from_str(include_str!("../fixtures/output-ranked.v1.json")).unwrap();
    history["roster"]["total"] = json!(wide_count);
    history["roster"]["eligible"] = json!(wide_count);
    history["roster"]["wide_candidates"] = json!(wide_count);
    history["roster"]["shortlist"] = json!(offered.len());
    history["needs_skill"] = json!(0.75);
    history["none_probability"] = json!(
        rerank_distribution
            .iter()
            .find(|item| item.option_id == wide::NONE_OPTION)
            .unwrap()
            .probability
    );
    history["skills"].as_array_mut().unwrap().truncate(1);
    history["skills"][0]["skill_id"] = json!(selected.skill_id);
    history["skills"][0]["name"] = json!(selected.invocation_name);
    history["skills"][0]["invocation_name"] = json!(selected.invocation_name);
    history["skills"][0]["content_hash"] = json!(selected.content_hash);
    history["skills"][0]["fits"] = json!(fits[0].fit);
    history["skills"][0]["rank_score"] = json!(1.0);
    history["skills"][0]["wide_probability"] = json!(
        wide_distribution
            .iter()
            .find(|item| item.option_id == selected.skill_id)
            .unwrap()
            .probability
    );
    history["skills"][0]["rerank_probability"] = json!(
        rerank_distribution
            .iter()
            .find(|item| item.option_id == selected.skill_id)
            .unwrap()
            .probability
    );
    let mut frozen = FrozenReplayInputs::new("typesafe");
    frozen.roster_complete = true;
    frozen.visible_roster = candidates
        .iter()
        .map(|candidate| FrozenMember {
            skill_id: candidate.skill_id.clone(),
            content_hash: candidate.content_hash.clone(),
            visibility: "unverified".into(),
            pre_fit_eligible: true,
        })
        .collect();
    frozen.numeric_inputs = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| FrozenScoreInput {
            skill_id: candidate.skill_id.clone(),
            prior_delta: 0.0,
            phase_match: index as f64 / wide_count as f64,
        })
        .collect();
    frozen.stages = vec![wide_stage, rerank_stage];
    let mut replay = ReplayCase {
        schema_version: 2,
        frozen_inputs: Some(frozen),
        case_id: "case-calibration".into(),
        created_at_unix_ms: 1500,
        manifest: ReplayManifest {
            evidence_origin: "recorded".into(),
            adapter: "claude_code".into(),
            model: Some("jev-latest".into()),
            stages_recorded: vec!["wide".into(), "rerank".into()],
            prompt_summary: None,
        },
        captured_request: CapturedRequest {
            context_text: Some("Diagnose the parser.".into()),
            current_constraints: Vec::new(),
            candidate_options: candidates,
        },
        recorded_responses: RecordedResponses {
            wide: Some(RecordedWideChoice {
                choice: wide_choice,
                choices_probability: wide_probability,
                gate_score: Some(0.75),
                distribution: wide_distribution,
            }),
            rerank: Some(RecordedRerankChoice {
                choice: rerank_choice,
                choices_probability: rerank_probability,
                stated_confidence: Some(0.81),
                fits,
                distribution: rerank_distribution,
            }),
        },
        local_evidence: CapturedLocalEvidence {
            as_of_unix_ms: 1000,
            active_snoozes: Vec::new(),
            loaded_references: Vec::new(),
            scoring_profile: CapturedScoringProfile {
                gate_threshold: 0.3,
                fit_threshold: 0.3,
                w_fit: 1.0,
                w_prior: 0.0,
                w_phase: 0.0,
                top_k: 1,
                shortlist_m: None,
            },
        },
        historical_decision: history,
    };
    reseal(&mut replay);
    let record = EvaluationCaseRecord {
        schema_version: 1,
        key: CaseKey::new("frame-1", "family-1", &replay.case_id, 0, "policy-1"),
        split: EvaluationSplit::Train,
        prompt_summary: None,
        roster_skills: replay
            .captured_request
            .candidate_options
            .iter()
            .map(|candidate| candidate.skill_id.clone())
            .collect(),
        decision: "ranked".into(),
        suggested_skills: vec![
            replay.historical_decision["skills"][0]["skill_id"]
                .as_str()
                .unwrap()
                .into(),
        ],
        fits: BTreeMap::new(),
        gate_score: Some(0.75),
        relevance_abstention: false,
        operational_failure: false,
    };
    let label = JudgedLabel {
        schema_version: 1,
        case_id: replay.case_id.clone(),
        revision: 1,
        acceptable_skills: BTreeSet::from([record.suggested_skills[0].clone()]),
        explicit_directive: None,
        no_skill_needed: false,
        constraints: Vec::new(),
        adjudicator: "independent-reviewer".into(),
        created_at_unix_ms: 1200,
        notes: None,
    };
    (record, label, replay)
}

pub fn reseal(replay: &mut ReplayCase) {
    FrozenReplayInputs::seal(replay).unwrap();
    replay.validate().expect("valid frozen replay fixture");
}

pub fn unavailable(record: &mut EvaluationCaseRecord, replay: &mut ReplayCase, retain_wide: bool) {
    replay.recorded_responses.rerank = None;
    let frozen = replay.frozen_inputs.as_mut().unwrap();
    if retain_wide {
        frozen.stages[1].response_json = None;
        replay.manifest.stages_recorded = vec!["wide".into()];
    } else {
        frozen.stages.clear();
        replay.recorded_responses.wide = None;
        replay.manifest.stages_recorded.clear();
    }
    let history = &mut replay.historical_decision;
    history["decision"] = json!("unavailable");
    history["reason"] = json!("network-denied");
    history["error"] = OutputDocument::failure_with_details(
        ErrorKind::NetworkDenied,
        "Network access was refused.",
        "Review the local setting.",
        false,
    )
    .as_value()["error"]
        .clone();
    history["skills"] = json!([]);
    history["choice_confidence"] = Value::Null;
    history["none_probability"] = Value::Null;
    history["omitted_rank_mass"] = Value::Null;
    if !retain_wide {
        history["needs_skill"] = Value::Null;
        history["phase"] = Value::Null;
        history["roster"]["wide_candidates"] = json!(0);
        history["roster"]["shortlist"] = json!(0);
        history["roster"]["provenance"]["wide_set_id"] = Value::Null;
        history["roster"]["provenance"]["rerank_set_id"] = Value::Null;
        history["usage"] = json!({
            "requests":0,"http_attempts":0,"input_tokens":0,
            "output_tokens":0,"unknown_usage_attempts":0,
        });
    } else {
        history["usage"] = json!({
            "requests":1,"http_attempts":2,"input_tokens":100,
            "output_tokens":10,"unknown_usage_attempts":1,
        });
    }
    record.decision = "unavailable".into();
    record.operational_failure = true;
    record.suggested_skills.clear();
    record.fits.clear();
    record.gate_score = replay
        .recorded_responses
        .wide
        .as_ref()
        .and_then(|response| response.gate_score);
    reseal(replay);
}
