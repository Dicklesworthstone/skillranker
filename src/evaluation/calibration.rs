//! Prepare calibration from an independently labeled frame and frozen replays.
//! This boundary performs no inference, policy tuning, or configuration changes.

use super::calibration_replay::calibration_case_from_replay;
use super::{
    EvaluationCaseRecord, EvaluationError, EvaluationSplit, JudgedLabel, parse_bounded_json,
    resolve_label_revisions,
};
use crate::learning::{
    CALIBRATION_INPUT_SCHEMA_VERSION, CURRENT_PRIOR_POLICY_VERSION, CalibrationArtifact,
    CalibrationInferenceIdentity, CalibrationSplit, ManagedRankingPolicy, PriorJudgmentRecord,
    PriorSnapshot, PriorTrainingCaseBinding, validate_calibration_artifact,
};
use crate::limits::{EVALUATION_CASE_RECORDS, EVALUATION_DATASET_BYTES, EVALUATION_DATASET_DEPTH};
use crate::replay::ReplayCase;
use crate::runtime::EntryClock;
use crate::storage::export::DEFAULT_MAX_CASE_BYTES;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read, Write};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalibrationExportReceipt {
    pub schema: String,
    pub artifact_schema_version: u32,
    pub artifact_digest: String,
    pub frame_id: String,
    pub baseline_policy_id: String,
    pub cases: usize,
    #[serde(default = "crate::learning::default_min_split_cases")]
    pub min_split_cases: usize,
    pub training_judgments: usize,
    pub training_sources: usize,
    /// Only gate and fit thresholds may vary; no new prior labels are fitted.
    #[serde(default)]
    pub thresholds_only: bool,
    pub operational_failures: usize,
    pub policy_applied: bool,
    pub holdout_evaluated: bool,
}

pub struct PreparedCalibrationExport {
    pub artifact: CalibrationArtifact,
    frame_id: String,
    baseline_policy_id: String,
    mode: CalibrationExportMode,
}

/// Which independent evidence the prepared calibration may fit. Both modes
/// retain the same complete cohort, frozen baseline, and temporal holdout.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CalibrationExportMode {
    /// Fit candidate priors from training labels with valid observation and
    /// judgment chronology, then tune the declared default policy grid.
    #[default]
    FitTrainingPriors,
    /// Reuse only the frozen baseline priors, if any. Pre-adjudicated labels
    /// score the captured cases but cannot become newly fitted prior evidence.
    ThresholdsOnly,
}

fn invalid(message: &str) -> EvaluationError {
    EvaluationError::InvalidField(message.into())
}

fn check_clock(clock: &EntryClock) -> Result<(), EvaluationError> {
    clock
        .admit_new_work()
        .map(|_| ())
        .map_err(|_| EvaluationError::DeadlineExceeded)
}

fn bounded_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

/// Bound allocation before reading, with a clock check around every record.
pub(super) fn read_record<R: BufRead>(
    reader: &mut R,
    line: &mut String,
    total: &mut usize,
    clock: &EntryClock,
) -> Result<usize, EvaluationError> {
    check_clock(clock)?;
    line.clear();
    let remaining = EVALUATION_DATASET_BYTES.max().saturating_sub(*total);
    let allowance = remaining.min(DEFAULT_MAX_CASE_BYTES);
    let read = reader
        .take(allowance.saturating_add(1) as u64)
        .read_line(line)?;
    if read > allowance {
        return Err(EvaluationError::OversizedDataset {
            len: read,
            max: allowance,
        });
    }
    *total = total.saturating_add(read);
    check_clock(clock)?;
    Ok(read)
}

struct CalibrationFrameRow {
    record: EvaluationCaseRecord,
    near_miss: bool,
    /// Live frames declare identities and labels before inference. Their
    /// observations come only from the separately validated frozen replay.
    live_frame_digest: Option<String>,
}

fn read_frame<R: BufRead>(
    mut reader: R,
    clock: &EntryClock,
) -> Result<Vec<CalibrationFrameRow>, EvaluationError> {
    let mut result = Vec::new();
    let mut total = 0;
    let mut line = String::new();
    let mut cases = BTreeSet::new();
    let mut families = BTreeSet::new();
    let mut namespace = None;
    while read_record(&mut reader, &mut line, &mut total, clock)? != 0 {
        if line.trim().is_empty() {
            continue;
        }
        if result.len() >= EVALUATION_CASE_RECORDS.max() {
            return Err(EvaluationError::RecordLimitReached {
                count: result.len() + 1,
                max: EVALUATION_CASE_RECORDS.max(),
            });
        }
        let value = parse_bounded_json(line.as_bytes(), EVALUATION_DATASET_DEPTH.max())?;
        // Coverage is a prespecified annotation, never inferred from a model's
        // fit, confidence, error, or closeness to a threshold.
        let near_miss = value
            .get("near_miss")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| {
                invalid("calibration frame records require an explicit near_miss boolean")
            })?;
        let mut live_frame_digest = None;
        let record: EvaluationCaseRecord = if value.get("context").is_some() {
            // The strict live schema refuses rows mixing declared requests
            // with caller-asserted observations of model outcomes.
            let live: super::batch::LiveEvaluationCase = serde_json::from_value(value)
                .map_err(|_| invalid("malformed or ambiguous live calibration frame record"))?;
            live_frame_digest = Some(super::replay_archive::live_frame_digest(&live)?);
            EvaluationCaseRecord {
                schema_version: live.schema_version,
                key: live.key,
                split: live.split,
                prompt_summary: None,
                roster_skills: Vec::new(),
                decision: "pending".into(),
                suggested_skills: Vec::new(),
                fits: BTreeMap::new(),
                gate_score: None,
                relevance_abstention: false,
                operational_failure: false,
            }
        } else {
            serde_json::from_value(value)
                .map_err(|_| invalid("malformed calibration frame record"))?
        };
        if record.schema_version != crate::output::SCHEMA_VERSION {
            return Err(EvaluationError::UnsupportedVersion(record.schema_version));
        }
        if [
            &record.key.frame_id,
            &record.key.family_id,
            &record.key.case_id,
            &record.key.policy_id,
        ]
        .into_iter()
        .any(|id| !bounded_id(id))
            || record.key.replicate != 0
        {
            return Err(invalid(
                "calibration requires bounded complete identities and primary replicate zero",
            ));
        }
        if record.split == EvaluationSplit::Adversarial {
            return Err(invalid(
                "diagnostic adversarial cases cannot enter calibration splits",
            ));
        }
        if !cases.insert(record.key.case_id.clone())
            || !families.insert(record.key.family_id.clone())
        {
            return Err(EvaluationError::CardinalityViolation(
                "calibration requires one primary case per independent family and distinct case IDs"
                    .into(),
            ));
        }
        let identity = (record.key.frame_id.clone(), record.key.policy_id.clone());
        if namespace
            .as_ref()
            .is_some_and(|expected| expected != &identity)
        {
            return Err(invalid(
                "calibration evidence must share one frozen frame and baseline policy",
            ));
        }
        namespace = Some(identity);
        result.push(CalibrationFrameRow {
            record,
            near_miss,
            live_frame_digest,
        });
    }
    if result.is_empty() {
        return Err(invalid("calibration requires a nonempty declared cohort"));
    }
    Ok(result)
}

fn read_labels<R: BufRead>(
    mut reader: R,
    clock: &EntryClock,
) -> Result<BTreeMap<String, JudgedLabel>, EvaluationError> {
    let mut labels = Vec::new();
    let mut total = 0;
    let mut line = String::new();
    while read_record(&mut reader, &mut line, &mut total, clock)? != 0 {
        if line.trim().is_empty() {
            continue;
        }
        if labels.len() >= EVALUATION_CASE_RECORDS.max() {
            return Err(EvaluationError::RecordLimitReached {
                count: labels.len() + 1,
                max: EVALUATION_CASE_RECORDS.max(),
            });
        }
        let value = parse_bounded_json(line.as_bytes(), EVALUATION_DATASET_DEPTH.max())?;
        let label: JudgedLabel = serde_json::from_value(value)
            .map_err(|_| invalid("malformed independent calibration label"))?;
        if label.schema_version != crate::output::SCHEMA_VERSION {
            return Err(EvaluationError::UnsupportedVersion(label.schema_version));
        }
        if !bounded_id(&label.case_id) || !bounded_id(&label.adjudicator) || label.revision == 0 {
            return Err(invalid(
                "calibration labels require bounded identities and a positive revision",
            ));
        }
        labels.push(label);
    }
    let resolved = resolve_label_revisions(&labels)?;
    check_clock(clock)?;
    Ok(resolved)
}

/// Add observations from the validated replay to a prespecified live frame.
/// No observations are inferred from request text or unbound frame fields.
fn observed_live_frame(
    declared: &EvaluationCaseRecord,
    replay: &ReplayCase,
) -> Result<EvaluationCaseRecord, EvaluationError> {
    let frozen = replay
        .frozen_inputs
        .as_ref()
        .ok_or_else(|| invalid("live calibration replay lacks frozen ranking inputs"))?;
    let history = &replay.historical_decision;
    let decision = history["decision"]
        .as_str()
        .ok_or_else(|| invalid("live calibration replay lacks an observed decision"))?;
    let suggested_skills = history["skills"]
        .as_array()
        .ok_or_else(|| invalid("live calibration replay lacks observed suggestions"))?
        .iter()
        .map(|skill| {
            skill["skill_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid("live calibration replay has an invalid suggestion"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut record = declared.clone();
    record.roster_skills = frozen
        .visible_roster
        .iter()
        .map(|member| member.skill_id.clone())
        .collect();
    record.decision = decision.into();
    record.suggested_skills = suggested_skills;
    record.fits = replay
        .recorded_responses
        .rerank
        .iter()
        .flat_map(|response| &response.fits)
        .map(|fit| (fit.skill_id.clone(), fit.fit))
        .collect();
    record.gate_score = replay
        .recorded_responses
        .wide
        .as_ref()
        .and_then(|wide| wide.gate_score);
    record.relevance_abstention = decision == "abstain";
    record.operational_failure = decision == "unavailable";
    Ok(record)
}

/// The numeric artifact cannot distinguish the inference system that produced
/// each probability. Check its identity while the frozen requests and answers
/// are still present. A missing stage supplies no model observation.
#[derive(Default)]
struct InferenceBaseline {
    request: Option<(String, String)>,
    returned_models: BTreeMap<String, String>,
}

impl InferenceBaseline {
    fn observe(&mut self, replay: &ReplayCase) -> Result<(), EvaluationError> {
        let frozen = replay
            .frozen_inputs
            .as_ref()
            .ok_or_else(|| invalid("calibration requires frozen inference inputs"))?;
        if frozen.stages.is_empty() {
            return Ok(());
        }
        let model = replay
            .manifest
            .model
            .as_ref()
            .ok_or_else(|| invalid("calibration stage is missing its requested model"))?;
        let request = (frozen.provider.clone(), model.clone());
        if self.request.get_or_insert(request.clone()) != &request {
            return Err(invalid(
                "calibration replay evidence mixes providers or requested models",
            ));
        }
        #[derive(Deserialize)]
        struct ResponseModel {
            model: String,
        }
        for stage in &frozen.stages {
            if let Some(answer) = &stage.response_json {
                let response: ResponseModel = serde_json::from_str(answer)
                    .map_err(|_| invalid("calibration response lacks its model identity"))?;
                if self
                    .returned_models
                    .insert(stage.stage.clone(), response.model.clone())
                    .is_some_and(|observed| observed != response.model)
                {
                    return Err(invalid(
                        "calibration replay evidence mixes returned models for the same stage",
                    ));
                }
            }
        }
        Ok(())
    }

    fn into_identity(self) -> Option<CalibrationInferenceIdentity> {
        self.request
            .map(|(provider, requested_model)| CalibrationInferenceIdentity {
                provider,
                requested_model,
                returned_models: self.returned_models,
            })
    }
}

/// Prepare the complete declared cohort without selecting a policy or scoring
/// holdout outcomes. Replay bodies are consumed one at a time, retaining only
/// bounded numerical cases rather than the whole collection of provider bodies.
pub fn prepare_calibration_export<C: BufRead, L: BufRead, R: BufRead>(
    cases: C,
    labels: L,
    replays: R,
    clock: &EntryClock,
) -> Result<PreparedCalibrationExport, EvaluationError> {
    prepare_calibration_export_with_minimum(
        cases,
        labels,
        replays,
        crate::learning::default_min_split_cases(),
        clock,
    )
}

/// Bind a prespecified minimum number of independent families to each split.
pub fn prepare_calibration_export_with_minimum<C: BufRead, L: BufRead, R: BufRead>(
    cases: C,
    labels: L,
    replays: R,
    min_split_cases: usize,
    clock: &EntryClock,
) -> Result<PreparedCalibrationExport, EvaluationError> {
    prepare_calibration_export_with_options(
        cases,
        labels,
        replays,
        min_split_cases,
        CalibrationExportMode::FitTrainingPriors,
        clock,
    )
}

/// Prepare a calibration with an explicit training scope and prespecified
/// minimum. Threshold-only preparation keeps judgment timestamps intact and
/// emits no new prior labels; default prior-fitting chronology is unchanged.
pub fn prepare_calibration_export_with_options<C: BufRead, L: BufRead, R: BufRead>(
    cases: C,
    labels: L,
    mut replays: R,
    min_split_cases: usize,
    mode: CalibrationExportMode,
    clock: &EntryClock,
) -> Result<PreparedCalibrationExport, EvaluationError> {
    if !(1..=EVALUATION_CASE_RECORDS.max()).contains(&min_split_cases) {
        return Err(invalid(
            "minimum split size is outside the calibration case limits",
        ));
    }
    let frame = read_frame(cases, clock)?;
    let records: BTreeMap<_, _> = frame
        .iter()
        .map(|row| (row.record.key.case_id.as_str(), row))
        .collect();
    let labels = read_labels(labels, clock)?;
    if labels.len() != records.len() || labels.keys().any(|id| !records.contains_key(id.as_str())) {
        return Err(EvaluationError::CardinalityViolation(
            "calibration needs a resolved independent label for every case, without foreign labels"
                .into(),
        ));
    }

    let mut extracted = BTreeMap::new();
    let mut recorded_events = BTreeSet::new();
    let mut inference = InferenceBaseline::default();
    let mut baseline_policy = None;
    let mut baseline_prior_snapshot = None;
    let mut total = 0;
    let mut line = String::new();
    while read_record(&mut replays, &mut line, &mut total, clock)? != 0 {
        if line.trim().is_empty() {
            continue;
        }
        if extracted.len() >= frame.len() {
            return Err(EvaluationError::CardinalityViolation(
                "replay evidence exceeds the declared calibration cohort".into(),
            ));
        }
        let replay = ReplayCase::from_json_bytes(line.trim().as_bytes())
            .map_err(|_| invalid("invalid frozen calibration replay evidence"))?;
        let row = records.get(replay.case_id.as_str()).ok_or_else(|| {
            EvaluationError::CardinalityViolation(
                "replay evidence contains a foreign calibration case".into(),
            )
        })?;
        if extracted.contains_key(&replay.case_id) {
            return Err(EvaluationError::CardinalityViolation(
                "replay evidence repeats a calibration case".into(),
            ));
        }
        let label = labels
            .get(&replay.case_id)
            .ok_or_else(|| invalid("calibration label disappeared from the validated cohort"))?;
        let observed;
        let record = if let Some(expected) = &row.live_frame_digest {
            if replay
                .frozen_inputs
                .as_ref()
                .and_then(|frozen| frozen.evaluation_frame_digest.as_ref())
                != Some(expected)
            {
                return Err(invalid(
                    "live calibration frame differs from its sealed original evaluation row or lacks its binding",
                ));
            }
            observed = observed_live_frame(&row.record, &replay)?;
            &observed
        } else {
            &row.record
        };
        let case = calibration_case_from_replay(record, label, row.near_miss, &replay)?;
        inference.observe(&replay)?;
        let profile = &replay.local_evidence.scoring_profile;
        let policy = ManagedRankingPolicy {
            gate_threshold: profile.gate_threshold,
            fit_threshold: profile.fit_threshold,
            w_fit: profile.w_fit,
            w_prior: profile.w_prior,
            w_phase: profile.w_phase,
            top_k: u32::try_from(profile.top_k)
                .map_err(|_| invalid("captured top_k exceeds the calibration policy bounds"))?,
            // The replay converter verifies the actual offered top min(M, N)
            // set and upgrades legacy compatible evidence to explicit M=8.
            shortlist_m: case
                .shortlist_m
                .ok_or_else(|| invalid("captured calibration shortlist is absent"))?,
        };
        policy
            .validate()
            .map_err(|_| invalid("invalid captured calibration baseline"))?;
        if policy.w_prior > 0.0 {
            let raw = replay
                .frozen_inputs
                .as_ref()
                .and_then(|frozen| frozen.prior_snapshot.as_ref());
            if let Some(raw) = raw {
                // Replay validation has already checked the version, timestamp,
                // and every scored delta. Compare semantic identities, independent
                // of cell order or a supported content-hash prefix spelling.
                let captured = PriorSnapshot::from_serialized(raw.clone())
                    .map_err(|_| invalid("invalid frozen baseline prior snapshot"))?
                    .to_serialized();
                if baseline_prior_snapshot
                    .as_ref()
                    .is_some_and(|baseline| baseline != &captured)
                {
                    return Err(invalid(
                        "calibration replay evidence mixes different frozen baseline prior snapshots",
                    ));
                }
                baseline_prior_snapshot = Some(captured);
            } else if !case.local_advisory_abstention {
                return Err(invalid(
                    "recorded replay deltas cannot reconstruct a baseline prior snapshot; capture new cases with the active learned priors or supply a schema-3 calibration artifact with the complete frozen baseline",
                ));
            }
            // Only a validated local admission abstention proves that no
            // candidate was scored, so an absent snapshot was unused. A learned
            // cohort still needs real baseline prior evidence below.
        }
        if baseline_policy
            .as_ref()
            .is_some_and(|baseline| baseline != &policy)
        {
            return Err(invalid(
                "calibration replay evidence mixes different frozen baseline policies",
            ));
        }
        baseline_policy = Some(policy);
        let event_id = replay.historical_decision["event_id"]
            .as_str()
            .filter(|id| bounded_id(id))
            .ok_or_else(|| invalid("calibration requires a bounded historical event identity"))?;
        if !recorded_events.insert(event_id.to_owned()) {
            return Err(EvaluationError::CardinalityViolation(
                "one recorded ranking event cannot become multiple calibration cases".into(),
            ));
        }
        extracted.insert(replay.case_id.clone(), (case, event_id.to_owned()));
    }
    if extracted.len() != frame.len() {
        return Err(EvaluationError::CardinalityViolation(
            "every declared calibration case requires its own replay evidence".into(),
        ));
    }

    if baseline_policy
        .as_ref()
        .is_some_and(|policy| policy.w_prior > 0.0)
        && baseline_prior_snapshot.is_none()
    {
        return Err(invalid(
            "a learned calibration baseline requires at least one validated frozen prior snapshot",
        ));
    }

    let mut artifact = CalibrationArtifact {
        schema_version: CALIBRATION_INPUT_SCHEMA_VERSION,
        policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
        inference_identity: inference.into_identity(),
        baseline_policy,
        baseline_prior_snapshot,
        min_split_cases,
        unfinished_cases: 0,
        training_judgments: Vec::new(),
        training_case_bindings: Vec::new(),
        candidate_policies: Vec::new(),
        cases: Vec::with_capacity(frame.len()),
    };
    // Preserve declared order so reordering the evidence stream cannot change
    // the artifact's identity or the fitted prior snapshot.
    for row in &frame {
        check_clock(clock)?;
        let (case, event_id) = extracted
            .remove(&row.record.key.case_id)
            .ok_or_else(|| invalid("calibration evidence disappeared from the validated cohort"))?;
        let label = labels
            .get(&row.record.key.case_id)
            .ok_or_else(|| invalid("calibration label disappeared from the validated cohort"))?;
        if mode == CalibrationExportMode::FitTrainingPriors
            && case.split == CalibrationSplit::Training
        {
            let start = artifact.training_judgments.len();
            for candidate in case
                .candidates
                .iter()
                .filter(|candidate| candidate.eligible)
            {
                artifact.training_judgments.push(PriorJudgmentRecord {
                    event_id: event_id.clone(),
                    skill_id: candidate.skill_id.clone(),
                    content_hash: candidate.content_hash.clone(),
                    policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
                    phase: case.phase.clone(),
                    useful: label.acceptable_skills.contains(&candidate.skill_id),
                    label_source: "independent_judgment".into(),
                    judged_at_unix_ms: label.created_at_unix_ms,
                });
            }
            if artifact.training_judgments.len() > start {
                artifact
                    .training_case_bindings
                    .push(PriorTrainingCaseBinding {
                        event_id,
                        case_id: case.case_id.clone(),
                        family_id: case.family_id.clone(),
                    });
            }
        }
        artifact.cases.push(case);
    }
    if mode == CalibrationExportMode::ThresholdsOnly {
        // A nonempty explicit grid prevents the consumer from introducing
        // prior-weight candidates through its default broader search. Every
        // other setting, including learned priors and phase weight, stays at
        // the captured baseline; no additional provider response is assumed.
        artifact.candidate_policies = artifact
            .baseline_policy
            .as_ref()
            .ok_or_else(|| invalid("calibration lacks its frozen baseline policy"))?
            .threshold_grid();
    }
    validate_calibration_artifact(&artifact)
        .map_err(|error| invalid(&format!("calibration evidence is not ready: {error}")))?;
    check_clock(clock)?;
    Ok(PreparedCalibrationExport {
        artifact,
        frame_id: frame[0].record.key.frame_id.clone(),
        baseline_policy_id: frame[0].record.key.policy_id.clone(),
        mode,
    })
}

impl PreparedCalibrationExport {
    /// Serialize under the dataset cap before any destination is created.
    pub fn encoded_artifact(&self) -> Result<Vec<u8>, EvaluationError> {
        struct BoundedWriter {
            bytes: Vec<u8>,
            oversized: bool,
        }
        impl Write for BoundedWriter {
            fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
                let next = self.bytes.len().saturating_add(input.len());
                if next > EVALUATION_DATASET_BYTES.max() {
                    self.oversized = true;
                    return Err(std::io::Error::other(
                        "calibration artifact exceeds its byte cap",
                    ));
                }
                self.bytes.try_reserve(input.len()).map_err(|_| {
                    std::io::Error::other("calibration artifact allocation unavailable")
                })?;
                self.bytes.extend_from_slice(input);
                Ok(input.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = BoundedWriter {
            bytes: Vec::new(),
            oversized: false,
        };
        if serde_json::to_writer(&mut writer, &self.artifact).is_err()
            || writer.write_all(b"\n").is_err()
        {
            if writer.oversized {
                return Err(EvaluationError::OversizedDataset {
                    len: EVALUATION_DATASET_BYTES.max().saturating_add(1),
                    max: EVALUATION_DATASET_BYTES.max(),
                });
            }
            return Err(invalid("cannot encode calibration artifact"));
        }
        Ok(writer.bytes)
    }

    pub fn receipt(&self, bytes: &[u8]) -> CalibrationExportReceipt {
        CalibrationExportReceipt {
            schema: "sr.calibration_export.v1".into(),
            artifact_schema_version: self.artifact.schema_version,
            artifact_digest: blake3::hash(bytes).to_hex().to_string(),
            frame_id: self.frame_id.clone(),
            baseline_policy_id: self.baseline_policy_id.clone(),
            cases: self.artifact.cases.len(),
            min_split_cases: self.artifact.min_split_cases,
            training_judgments: self.artifact.training_judgments.len(),
            training_sources: self.artifact.training_case_bindings.len(),
            thresholds_only: self.mode == CalibrationExportMode::ThresholdsOnly,
            operational_failures: self
                .artifact
                .cases
                .iter()
                .filter(|case| case.operationally_unavailable)
                .count(),
            policy_applied: false,
            holdout_evaluated: false,
        }
    }

    /// Preparation exposes no quality measurements before policy selection.
    pub fn preparation_report(
        &self,
        bytes: &[u8],
    ) -> Result<crate::output::OutputDocument, EvaluationError> {
        let cases = self.artifact.cases.len();
        crate::output::OutputDocument::from_value(serde_json::json!({
            "schema_version": crate::output::SCHEMA_VERSION,
            "kind": "report",
            "mode": "calibration-preparation",
            "actionable": false,
            "run_status": "complete",
            "gate_status": "not-established",
            "evidence_origin": "recorded",
            "completeness": {
                "cases_requested": cases,
                "cases_completed": cases,
                "stages_required": 0,
                "stages_completed": 0,
                "evidence_compatible": true
            },
            "calibration_export": self.receipt(bytes)
        }))
        .map_err(|_| invalid("invalid calibration preparation receipt"))
    }
}
