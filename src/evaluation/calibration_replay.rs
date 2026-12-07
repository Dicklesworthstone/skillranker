//! Bind an independently judged evaluation row to its frozen ranking evidence.
//!
//! The final top-K output is not a calibration candidate set. This conversion
//! retains every option actually offered to the detailed rerank, including
//! locally ineligible options and their probability mass. Missing answers stay
//! unknown; an admitted operational failure stays in the loss denominator.

use super::{EvaluationCaseRecord, EvaluationError, EvaluationSplit, JudgedLabel};
use crate::identity::SkillId;
use crate::jev::wide;
use crate::learning::{CalibrationCandidateInput, CalibrationCaseInput, CalibrationSplit};
use crate::output::SCHEMA_VERSION;
use crate::replay::{REPLAY_CASE_SCHEMA_VERSION, ReplayCase};
use std::collections::{BTreeMap, BTreeSet};

fn invalid(message: &str) -> EvaluationError {
    EvaluationError::InvalidField(message.into())
}

/// Extract one calibration case without accessing the filesystem, provider,
/// current configuration, or mutable local history.
///
/// The near-miss annotation must be explicitly supplied by the evaluation
/// frame. A model's fit, confidence, or error cannot create that label.
pub fn calibration_case_from_replay(
    record: &EvaluationCaseRecord,
    label: &JudgedLabel,
    near_miss: bool,
    replay: &ReplayCase,
) -> Result<CalibrationCaseInput, EvaluationError> {
    if record.schema_version != SCHEMA_VERSION || label.schema_version != SCHEMA_VERSION {
        return Err(invalid(
            "calibration requires current evaluation and label schemas",
        ));
    }
    if record.key.is_null()
        || record.key.policy_id.trim().is_empty()
        || record.key.case_id != label.case_id
        || record.key.case_id != replay.case_id
    {
        return Err(invalid(
            "calibration frame, label, and replay identities differ",
        ));
    }
    let split = match record.split {
        EvaluationSplit::Train => CalibrationSplit::Training,
        EvaluationSplit::Validation => CalibrationSplit::Validation,
        EvaluationSplit::Holdout => CalibrationSplit::Holdout,
        EvaluationSplit::Adversarial => {
            return Err(invalid(
                "adversarial cases do not belong to calibration splits",
            ));
        }
    };
    if label.explicit_directive.is_some()
        || label.adjudicator.trim().is_empty()
        || label.no_skill_needed && !label.acceptable_skills.is_empty()
    {
        return Err(invalid(
            "calibration requires an independent, consistent advisory label",
        ));
    }
    replay
        .validate()
        .map_err(|_| invalid("calibration replay evidence failed validation"))?;
    if replay.schema_version != REPLAY_CASE_SCHEMA_VERSION
        || !matches!(
            replay.manifest.evidence_origin.as_str(),
            "recorded" | "live"
        )
    {
        return Err(invalid(
            "calibration requires recorded schema-2 replay evidence",
        ));
    }
    let frozen = replay
        .frozen_inputs
        .as_ref()
        .ok_or_else(|| invalid("calibration replay lacks frozen ranking inputs"))?;
    if !frozen.roster_complete
        || !frozen.computation_compatible()
        || frozen.privacy_transformed
        || frozen.stages.iter().any(|stage| stage.privacy_transformed)
    {
        return Err(invalid(
            "calibration replay is incomplete or computation-incompatible",
        ));
    }
    let timestamp_unix_ms = replay.local_evidence.as_of_unix_ms;
    if timestamp_unix_ms == 0 || timestamp_unix_ms > replay.created_at_unix_ms {
        return Err(invalid(
            "calibration replay lacks a valid captured observation time",
        ));
    }
    let members: BTreeMap<_, _> = frozen
        .visible_roster
        .iter()
        .map(|member| (member.skill_id.as_str(), member))
        .collect();
    let roster: BTreeSet<_> = record.roster_skills.iter().map(String::as_str).collect();
    if roster.len() != record.roster_skills.len() || roster != members.keys().copied().collect() {
        return Err(invalid(
            "calibration frame roster differs from the frozen roster",
        ));
    }
    if label
        .acceptable_skills
        .iter()
        .any(|id| SkillId::new(id).is_err() || !members.contains_key(id.as_str()))
    {
        return Err(invalid(
            "calibration label names a skill outside the frozen roster",
        ));
    }

    // Replay validation checks the output contract, but deliberately does not
    // assert that an arbitrary historical decision agrees with its evidence.
    let history = &replay.historical_decision;
    let decision = history["decision"]
        .as_str()
        .ok_or_else(|| invalid("calibration replay lacks a ranking outcome"))?;
    if !matches!(decision, "ranked" | "abstain" | "unavailable")
        || record.decision != decision
        || record.operational_failure != (decision == "unavailable")
        || record.relevance_abstention != (decision == "abstain")
    {
        return Err(invalid(
            "calibration frame decision differs from its replay outcome",
        ));
    }
    // A bare pre-input error is not proof that this case was attempted. A
    // validated event-bearing unavailable document has admitted context,
    // roster, a typed error, and complete usage accounting. Zero HTTP attempts
    // is valid for an admitted network refusal or other local failure.
    if history["event_id"].as_str().is_none()
        || history["usage"].as_object().is_none()
        || history["roster"]["partial"].as_bool() != Some(false)
        || history["harness"].as_str() != Some(replay.manifest.adapter.as_str())
    {
        return Err(invalid(
            "calibration requires a complete admitted ranking outcome",
        ));
    }
    // Historical roster.total counts physical records; frozen membership
    // contains every binding, including aliases of the same physical skill.
    // The frame is bound to those exact identities above, not to that count.
    let historical_skills = history["skills"]
        .as_array()
        .ok_or_else(|| invalid("calibration outcome lacks its suggested skill set"))?;
    if historical_skills
        .iter()
        .map(|skill| skill["skill_id"].as_str())
        .ne(record.suggested_skills.iter().map(|id| Some(id.as_str())))
    {
        return Err(invalid(
            "calibration frame suggestions differ from its replay outcome",
        ));
    }

    let wide_response = replay.recorded_responses.wide.as_ref();
    let rerank_response = replay.recorded_responses.rerank.as_ref();
    let gate = wide_response.and_then(|response| response.gate_score);
    let none_probability = rerank_response.and_then(|response| {
        response
            .distribution
            .iter()
            .find(|item| item.option_id == wide::NONE_OPTION)
            .map(|item| item.probability)
    });
    let phase = frozen.phase();
    let operationally_unavailable = decision == "unavailable";
    let local_advisory_abstention = frozen.local_advisory_abstention(replay);
    // Cleanup can withhold completed advice and null its display estimates.
    // Its validated frozen answers still establish observed stage evidence.
    // Present estimates must agree; successful outcomes cannot omit them.
    let omitted_on_failure = |field: &str| operationally_unavailable && history[field].is_null();
    if (!omitted_on_failure("needs_skill") && history["needs_skill"].as_f64() != gate)
        || (!omitted_on_failure("none_probability")
            && history["none_probability"].as_f64() != none_probability)
        || (!omitted_on_failure("phase") && history["phase"].as_str() != phase.as_deref())
        || record.gate_score.is_some_and(|value| Some(value) != gate)
    {
        return Err(invalid(
            "calibration outcome metrics differ from frozen stage estimates",
        ));
    }
    if !operationally_unavailable
        && !local_advisory_abstention
        && (gate.is_none() || phase.is_none())
    {
        return Err(invalid(
            "calibration cannot invent an unobserved wide answer",
        ));
    }

    let rerank_stage = frozen.stages.iter().find(|stage| stage.stage == "rerank");
    // New captures preserve configured M, even when the admitted roster is
    // smaller. Legacy cases can supply only the historical M=8 policy, and
    // only if the actual offered set proves compatibility below.
    let shortlist_m = replay
        .local_evidence
        .scoring_profile
        .shortlist_m
        .unwrap_or(wide::DEFAULT_SHORTLIST);
    let mut shortlist = Vec::new();
    if let Some(stage) = rerank_stage {
        let wide_response = wide_response
            .ok_or_else(|| invalid("calibration rerank lacks a validated wide answer"))?;
        // Prove the exact top min(M, N) set, rather than merely checking that
        // its length is at most M. Changing M requires another provider answer
        // even if the surviving winner happens to be unchanged.
        shortlist = wide_response
            .distribution
            .iter()
            .filter(|item| item.option_id != wide::NONE_OPTION)
            .collect();
        shortlist.sort_by(|left, right| {
            right
                .probability
                .total_cmp(&left.probability)
                .then_with(|| left.option_id.cmp(&right.option_id))
        });
        shortlist.truncate(shortlist_m);
        let expected: BTreeSet<_> = shortlist
            .iter()
            .map(|item| item.option_id.as_str())
            .collect();
        let offered: BTreeSet<_> = stage
            .options
            .iter()
            .map(|option| option.skill_id.as_str())
            .collect();
        if expected != offered {
            return Err(invalid(
                "calibration rerank does not match its captured shortlist policy (legacy cases require M=8)",
            ));
        }
    }

    let fits: BTreeMap<_, _> = rerank_response
        .into_iter()
        .flat_map(|response| &response.fits)
        .map(|fit| (fit.skill_id.as_str(), fit.fit))
        .collect();
    if record
        .fits
        .iter()
        .any(|(id, value)| fits.get(id.as_str()) != Some(value))
    {
        return Err(invalid(
            "calibration frame fits differ from frozen rerank estimates",
        ));
    }
    let mut candidates = Vec::new();
    if let Some(response) = rerank_response {
        if gate.is_none() || none_probability.is_none() || rerank_stage.is_none() {
            return Err(invalid("calibration rerank estimates are incomplete"));
        }
        let probabilities: BTreeMap<_, _> = response
            .distribution
            .iter()
            .map(|item| (item.option_id.as_str(), item.probability))
            .collect();
        let numeric: BTreeMap<_, _> = frozen
            .numeric_inputs
            .iter()
            .map(|input| (input.skill_id.as_str(), input))
            .collect();
        for item in &shortlist {
            let id = item.option_id.as_str();
            let member = members
                .get(id)
                .ok_or_else(|| invalid("calibration shortlist lacks frozen membership"))?;
            candidates.push(CalibrationCandidateInput {
                skill_id: id.into(),
                content_hash: member.content_hash.clone(),
                rerank_probability: *probabilities
                    .get(id)
                    .ok_or_else(|| invalid("calibration shortlist lacks a rerank probability"))?,
                fit: *fits
                    .get(id)
                    .ok_or_else(|| invalid("calibration shortlist lacks an observed fit"))?,
                eligible: member.pre_fit_eligible,
                phase_match: numeric
                    .get(id)
                    .ok_or_else(|| invalid("calibration shortlist lacks frozen phase evidence"))?
                    .phase_match,
            });
        }
    } else if !operationally_unavailable
        && !local_advisory_abstention
        && (decision != "abstain"
            || history["reason"].as_str() != Some("low-need")
            || gate
                .is_none_or(|value| value >= replay.local_evidence.scoring_profile.gate_threshold))
    {
        return Err(invalid(
            "calibration success lacks its required detailed rerank",
        ));
    }
    // A failed supplemental measurement can leave an unanswered frozen rerank
    // request after a valid low-need production decision. Preserve that decision;
    // lower gates remain unestimable because no stage-two answer is invented.

    for skill in historical_skills {
        let candidate = candidates
            .iter()
            .find(|candidate| Some(candidate.skill_id.as_str()) == skill["skill_id"].as_str())
            .ok_or_else(|| invalid("calibration suggestion was not a rerank option"))?;
        let wide_probability = wide_response.and_then(|response| {
            response
                .distribution
                .iter()
                .find(|item| item.option_id == candidate.skill_id)
        });
        if !candidate.eligible
            || skill["content_hash"].as_str() != Some(candidate.content_hash.as_str())
            || skill["fits"].as_f64() != Some(candidate.fit)
            || skill["rerank_probability"].as_f64() != Some(candidate.rerank_probability)
            || skill["wide_probability"].as_f64() != wide_probability.map(|item| item.probability)
        {
            return Err(invalid(
                "calibration suggestion differs from its frozen candidate evidence",
            ));
        }
    }

    Ok(CalibrationCaseInput {
        case_id: record.key.case_id.clone(),
        family_id: record.key.family_id.clone(),
        split,
        timestamp_unix_ms,
        acceptable_skills: label.acceptable_skills.iter().cloned().collect(),
        near_miss,
        needs_skill_gate: gate,
        none_probability,
        stage2_present: rerank_response.is_some(),
        shortlist_m: Some(shortlist_m as u32),
        operationally_unavailable,
        local_advisory_abstention,
        phase,
        candidates,
    })
}
