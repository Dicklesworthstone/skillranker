//! Score a proposed local policy on the declared primary cases of a saved live
//! evaluation. Archive membership must never select the comparison denominator.
use super::batch::{FrameSelection, parse_live_cases_streaming, prepare_live_frame};
use super::{
    EvaluationCaseRecord, EvaluationError, EvaluationSplit, FrozenSampleManifest, JudgedLabel,
    classify_relevance,
};
use crate::output::{OutputDocument, RunStatus};
use crate::replay::{ReplayCase, ReplayPolicy, execute_replay};
use crate::runtime::EntryClock;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;

fn invalid(message: &str) -> EvaluationError {
    EvaluationError::InvalidField(message.to_owned())
}

#[derive(Default, Serialize)]
struct Totals {
    judged_advisory: usize,
    paired: usize,
    improved: usize,
    worsened: usize,
    unchanged: usize,
    historical_failures: usize,
    explicit_excluded: usize,
    unjudged: usize,
    historical_loss_paired: u64,
    comparison_loss_paired: u64,
    delta_lower_sum: i64,
    delta_upper_sum: i64,
}

#[derive(Serialize)]
struct Pair {
    status: &'static str,
    historical_loss: Option<u32>,
    comparison_loss: Option<u32>,
}

impl Pair {
    fn unknown(status: &'static str) -> Self {
        Self {
            status,
            historical_loss: None,
            comparison_loss: None,
        }
    }
}

impl Totals {
    fn include(&mut self, pair: &Pair) {
        match pair.status {
            "explicit-excluded" => {
                self.explicit_excluded += 1;
                return;
            }
            "unjudged" => {
                self.unjudged += 1;
                return;
            }
            "recorded-operational-failure" => self.historical_failures += 1,
            _ => {}
        }
        self.judged_advisory += 1;
        // Loss is bounded by [0,2] under evaluation_policy.v1. Use each
        // observed side when bounding pairs whose other side is unknown.
        self.delta_lower_sum += i64::from(pair.comparison_loss.unwrap_or(0))
            - i64::from(pair.historical_loss.unwrap_or(2));
        self.delta_upper_sum += i64::from(pair.comparison_loss.unwrap_or(2))
            - i64::from(pair.historical_loss.unwrap_or(0));
        if let (Some(base), Some(candidate)) = (pair.historical_loss, pair.comparison_loss) {
            self.paired += 1;
            self.historical_loss_paired += u64::from(base);
            self.comparison_loss_paired += u64::from(candidate);
            match candidate.cmp(&base) {
                std::cmp::Ordering::Less => self.improved += 1,
                std::cmp::Ordering::Greater => self.worsened += 1,
                std::cmp::Ordering::Equal => self.unchanged += 1,
            }
        }
    }

    fn summary(&self) -> Value {
        let n = self.judged_advisory as f64;
        let mut summary = json!(self);
        summary["unknown_pairs"] = json!(self.judged_advisory - self.paired);
        summary["mean_loss_delta"] = json!(
            (n > 0.0 && self.paired == self.judged_advisory)
                .then(|| self.delta_lower_sum as f64 / n)
        );
        summary["mean_loss_delta_bounds"] = json!((n > 0.0).then(|| [
            self.delta_lower_sum as f64 / n,
            self.delta_upper_sum as f64 / n
        ]));
        summary
    }
}

fn loss(record: &mut EvaluationCaseRecord, decision: &Value, label: &JudgedLabel) -> Option<u32> {
    record.decision = decision["decision"].as_str()?.to_owned();
    record.relevance_abstention = record.decision == "abstain";
    record.operational_failure = record.decision == "unavailable";
    record.suggested_skills = decision["skills"]
        .as_array()?
        .iter()
        .map(|s| s["skill_id"].as_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    classify_relevance(record, label)
        .relevance_class
        .policy_loss()
}

fn score_capture(
    mut record: EvaluationCaseRecord,
    label: &JudgedLabel,
    replay: &ReplayCase,
    policy: &ReplayPolicy,
) -> Result<Pair, EvaluationError> {
    if replay.historical_decision["decision"] == "explicit" {
        return Ok(Pair::unknown("historical-explicit-with-advisory-label"));
    }
    let base = loss(&mut record, &replay.historical_decision, label)
        .ok_or_else(|| invalid("captured advisory decision cannot be scored"))?;
    if record.operational_failure {
        // This is a local scoring experiment conditional on recorded sends.
        // It cannot predict whether a different live attempt would succeed.
        return Ok(Pair {
            status: "recorded-operational-failure",
            historical_loss: Some(base),
            comparison_loss: Some(base),
        });
    }
    let result = execute_replay(replay, Some(policy));
    let (candidate, status) = match result {
        Ok(outcome) if outcome.run_status == RunStatus::Complete => {
            let candidate = loss(
                &mut record,
                &outcome.document.as_value()["recomputed"],
                label,
            )
            .ok_or_else(|| invalid("recomputed advisory decision cannot be scored"))?;
            (Some(candidate), "paired")
        }
        Ok(_) => (None, "insufficient-replay-evidence"),
        Err(crate::replay::ReplayError::IncompatiblePolicy(_)) => {
            (None, "incompatible-replay-policy")
        }
        Err(_) => return Err(invalid("failed to replay a validated captured case")),
    };
    Ok(Pair {
        status,
        historical_loss: Some(base),
        comparison_loss: candidate,
    })
}

/// Compare the observed decisions with a policy override using the exact
/// original live frame and its separately exported, sealed replay archive.
pub fn compare_judged_replays(
    cases: impl BufRead,
    labels: impl BufRead,
    archive: impl BufRead,
    policy: &ReplayPolicy,
    clock: &EntryClock,
) -> Result<OutputDocument, EvaluationError> {
    compare_judged_replays_with_sample(cases, labels, archive, policy, None, clock)
}

/// Compare a previously sampled cohort on its original frame. A manifest
/// selects primary rows before any archive outcome is inspected.
pub fn compare_judged_replays_with_sample(
    cases: impl BufRead,
    labels: impl BufRead,
    mut archive: impl BufRead,
    policy: &ReplayPolicy,
    sample: Option<FrozenSampleManifest>,
    clock: &EntryClock,
) -> Result<OutputDocument, EvaluationError> {
    policy
        .validate()
        .map_err(|_| invalid("invalid comparison policy"))?;
    let live = parse_live_cases_streaming(cases)?;
    let sample_receipt = sample.as_ref().map(|manifest| {
        json!({
            "manifest_id": manifest.manifest_id,
            "manifest_digest": manifest.compute_manifest_digest(),
            "frame_digest": manifest.frame_digest,
            "source": "supplied-unverified",
        })
    });
    let selection = sample.map_or(FrameSelection::All, |manifest| {
        FrameSelection::Reuse(Box::new(manifest))
    });
    let frame = prepare_live_frame(&live, labels, selection, 0)?;
    let frame_ids: BTreeSet<_> = live.iter().map(|c| c.key.case_id.as_str()).collect();
    if frame.judgments.iter().any(|(id, label)| {
        !frame_ids.contains(id.as_str())
            || label.revision == 0
            || label.adjudicator.trim().is_empty()
            || label.no_skill_needed && !label.acceptable_skills.is_empty()
    }) {
        return Err(invalid(
            "comparison label is foreign or inconsistent with the declared cohort",
        ));
    }
    let mut declared = BTreeMap::new();
    for case in live.iter().filter(|case| case.key.replicate == 0) {
        if [
            &case.key.case_id,
            &case.key.policy_id,
            &case.key.frame_id,
            &case.key.family_id,
        ]
        .iter()
        .any(|id| id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control))
        {
            return Err(invalid("invalid primary comparison identity"));
        }
        let digest = super::replay_archive::live_frame_digest(case)?;
        if declared.insert(case.key.case_id.as_str(), digest).is_some() {
            return Err(invalid(
                "comparison requires distinct primary case identifiers",
            ));
        }
    }
    if declared.is_empty() {
        return Err(invalid("comparison needs a declared primary cohort"));
    }
    let primary: BTreeMap<_, _> = frame
        .selected
        .iter()
        .filter(|c| c.key.replicate == 0)
        .map(|c| (c.key.case_id.as_str(), c))
        .collect();
    let mut results = BTreeMap::new();
    let mut recorded_events = BTreeSet::new();
    let mut total_bytes = 0;
    let mut line = String::new();
    while super::calibration::read_record(&mut archive, &mut line, &mut total_bytes, clock)? != 0 {
        let raw = line.trim_matches([' ', '\t', '\n', '\r']);
        if raw.is_empty() {
            continue;
        }
        let replay = ReplayCase::from_json_bytes(raw.as_bytes())
            .map_err(|_| invalid("invalid frozen comparison replay"))?;
        let id = replay.case_id.as_str();
        let expected = declared
            .get(id)
            .ok_or_else(|| invalid("comparison archive contains a foreign case"))?;
        if !primary.contains_key(id) {
            return Err(invalid("comparison archive contains an unselected primary case"));
        }
        if results.contains_key(id) {
            return Err(invalid("comparison archive repeats a case"));
        }
        if replay.schema_version != crate::replay::REPLAY_CASE_SCHEMA_VERSION
            || !matches!(
                replay.manifest.evidence_origin.as_str(),
                "live" | "recorded"
            )
            || replay
                .frozen_inputs
                .as_ref()
                .and_then(|f| f.evaluation_frame_digest.as_ref())
                != Some(expected)
        {
            return Err(invalid(
                "comparison replay is not bound to this original live frame row",
            ));
        }
        let event = replay.historical_decision["event_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
            .ok_or_else(|| invalid("comparison capture needs a bounded ranking event identity"))?;
        if !recorded_events.insert(event.to_owned()) {
            return Err(invalid(
                "one recorded ranking event cannot represent two comparison cases",
            ));
        }
        let pair = match frame.judgments.get(id) {
            None => Pair::unknown("unjudged"),
            Some(label) if label.explicit_directive.is_some() => Pair::unknown("explicit-excluded"),
            Some(label) => score_capture((*primary[id]).clone(), label, &replay, policy)?,
        };
        results.insert(replay.case_id, pair);
    }
    let mut overall = Totals::default();
    let mut splits: BTreeMap<EvaluationSplit, Totals> = BTreeMap::new();
    const CASE_DETAIL_LIMIT: usize = 256;
    let mut cases = Vec::with_capacity(primary.len().min(CASE_DETAIL_LIMIT));
    for row in frame.selected.iter().filter(|c| c.key.replicate == 0) {
        let id = &row.key.case_id;
        let pair = results.remove(id).unwrap_or_else(|| {
            Pair::unknown(match frame.judgments.get(id) {
                None => "unjudged",
                Some(l) if l.explicit_directive.is_some() => "explicit-excluded",
                _ => "missing-capture",
            })
        });
        overall.include(&pair);
        splits.entry(row.split).or_default().include(&pair);
        if cases.len() < CASE_DETAIL_LIMIT {
            cases.push(json!({"case_id":id,"split":row.split,"result":pair}));
        }
    }
    let completed = overall.paired + overall.explicit_excluded;
    let complete = completed == primary.len() && overall.judged_advisory > 0;
    OutputDocument::from_value(json!({
        "schema_version":crate::output::SCHEMA_VERSION, "kind":"report", "report_type":"judged-replay-comparison",
        "actionable":false,"run_status":if complete {"complete"}else{"partial"},"gate_status":"not-established",
        "evidence_origin":"recorded","comparison_policy":policy,"loss_policy":"evaluation_policy.v1",
        "completeness":{"cases_requested":primary.len(),"cases_completed":completed,"stages_required":0,"stages_completed":0,"evidence_compatible":complete},
        "accounting":super::batch::BatchAccounting::default(),"nonprimary_cases_excluded":live.len()-declared.len(),
        "comparison_scope":{
            "kind":if sample_receipt.is_some() {"frozen-sample"}else{"all-primary"},
            "frame_primary_cases":declared.len(),"selected_primary_cases":primary.len(),
            "unselected_primary_cases":declared.len()-primary.len(),
            "selected_nonprimary_cases_excluded":frame.selected.len()-primary.len(),
            "sample":sample_receipt
        },
        "case_details_omitted":primary.len() - cases.len(),
        "interpretation":"Negative mean loss delta favors the comparison policy. Bounds cover unknown outcomes on the declared judged advisory cohort. Recorded operational failures keep loss 2 on both arms.",
        "loss_comparison":overall.summary(),"by_split":splits.into_iter().map(|(s,t)|(s,t.summary())).collect::<BTreeMap<_,_>>(),"cases":cases
    })).map_err(|_| invalid("comparison exceeds the versioned output contract"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_side_preserves_observed_loss_and_the_declared_denominator() {
        let mut totals = Totals::default();
        assert!(totals.summary()["mean_loss_delta_bounds"].is_null());
        totals.include(&Pair {
            status: "paired",
            historical_loss: Some(2),
            comparison_loss: Some(0),
        });
        totals.include(&Pair {
            status: "insufficient-replay-evidence",
            historical_loss: Some(1),
            comparison_loss: None,
        });
        totals.include(&Pair::unknown("explicit-excluded"));
        totals.include(&Pair::unknown("unjudged"));
        let report = totals.summary();
        assert_eq!(report["paired"], 1);
        assert_eq!(report["judged_advisory"], 2);
        assert!(report["mean_loss_delta"].is_null());
        assert_eq!(report["mean_loss_delta_bounds"], json!([-1.5, -0.5]));
    }
}
