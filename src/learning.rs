//! Evidence-gated learning, centered shrunk usefulness priors, threshold
//! calibration with managed-field rollback, and composite-risk sequential
//! supermartingale monitoring (Phase P8: sr-roadmap-l1i.9.1..9.9).
//!
//! Pure mathematical and policy contracts live in this module alongside bounded
//! owner-only state persistence for policy revisions and monitor epochs.
//! Applying or rolling back a policy updates only managed `[ranking]` fields in
//! trusted user configuration while preserving `[network]`, `[hook]`,
//! credentials, endpoints, skill roots, and exclusions.

use crate::evaluation::{logsumexp, parse_bounded_json};
use crate::limits::{
    CONFIG_FILE_BYTES, CONFIG_FILE_DEPTH, EVALUATION_CASE_RECORDS, EVALUATION_DATASET_BYTES,
    EVALUATION_DATASET_DEPTH,
};
use crate::output::ErrorKind;
use crate::scoring::{MAX_TOP_K, Weights, log_odds};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

mod apply_context;
pub(crate) use apply_context::CalibrationApplyContext;

fn strict_json(text: &str) -> Result<Value, LearningError> {
    parse_bounded_json(text.as_bytes(), EVALUATION_DATASET_DEPTH.max())
        .map_err(|e| LearningError::MalformedInput(e.to_string()))
}

pub const CALIBRATION_SCHEMA: &str = "sr.calibration.v1";
pub const CALIBRATION_INPUT_SCHEMA_VERSION: u32 = 4;
pub const MONITOR_SCHEMA: &str = "sr.monitor.v1";
pub const BOUND_MONITOR_SCHEMA: &str = "sr.monitor.v2";
pub const MONITOR_BATCH_SCHEMA_VERSION: u32 = 2;
pub const MONITOR_ENDPOINT: &str = "new-harm-or-unresolved-v1";
pub const MONITOR_UNIT_DEFINITION: &str = "prospective-controlled-task-family-pair-v1";
pub const POLICY_REVISION_SCHEMA_VERSION: u32 = 1;

/// Evidence namespace consumed by the current production ranking policy.
pub const CURRENT_PRIOR_POLICY_VERSION: &str = "v1";

/// Bound work independently of the serialized artifact's byte limit.
pub const MAX_CALIBRATION_POLICIES: usize = 128;

/// At most one judgment per source case and captured candidate revision.
pub const MAX_CALIBRATION_TRAINING_JUDGMENTS: usize = EVALUATION_CASE_RECORDS.max() * MAX_TOP_K;

/// Minimum judged evaluations required before a phase-specific prior cell can be
/// used instead of backing off to the pooled skill-revision estimate.
pub const MIN_PHASE_CELL_JUDGED: u64 = 20;

/// Default conditional risk ceiling under the composite harm-or-unresolved null.
pub const DEFAULT_MONITOR_TAU: f64 = 0.02;

/// Fixed three-point alternative grid for the composite-risk supermartingale.
pub const MONITOR_ALTERNATIVES: [f64; 3] = [0.05, 0.10, 0.20];

/// Corrections and epoch transitions share one bounded retained audit history.
pub const MAX_MONITOR_OPERATIONS: usize = EVALUATION_CASE_RECORDS.max() * 4;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LearningError {
    OversizedInput {
        len: usize,
        max: usize,
    },
    MalformedInput(String),
    SplitContamination(String),
    InsufficientCohort(String),
    NotPromotable(String),
    PolicyConflict(String),
    IncompatibleRevision(String),
    MonitorInvalid(String),
    AlphaBudgetExhausted {
        requested: String,
        remaining: String,
    },
    Storage(String),
}

impl LearningError {
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::OversizedInput { .. } => ErrorKind::OversizedInput,
            Self::MalformedInput(_) => ErrorKind::MalformedInput,
            Self::SplitContamination(_)
            | Self::InsufficientCohort(_)
            | Self::NotPromotable(_)
            | Self::PolicyConflict(_)
            | Self::IncompatibleRevision(_)
            | Self::MonitorInvalid(_)
            | Self::AlphaBudgetExhausted { .. } => ErrorKind::InvalidConfiguration,
            Self::Storage(_) => ErrorKind::StorageFailure,
        }
    }
}

impl fmt::Display for LearningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OversizedInput { len, max } => {
                write!(f, "calibration input exceeds size limit ({len} > {max})")
            }
            Self::MalformedInput(msg) => write!(f, "malformed calibration input: {msg}"),
            Self::SplitContamination(msg) => write!(f, "split contamination: {msg}"),
            Self::InsufficientCohort(msg) => write!(f, "insufficient calibration cohort: {msg}"),
            Self::NotPromotable(msg) => write!(f, "candidate policy is not promotable: {msg}"),
            Self::PolicyConflict(msg) => write!(f, "managed policy conflict: {msg}"),
            Self::IncompatibleRevision(msg) => write!(f, "incompatible policy revision: {msg}"),
            Self::MonitorInvalid(msg) => write!(f, "sequential monitor error: {msg}"),
            Self::AlphaBudgetExhausted {
                requested,
                remaining,
            } => write!(
                f,
                "nonrefundable monitor alpha budget exhausted (requested {requested}, remaining {remaining})"
            ),
            Self::Storage(msg) => write!(f, "calibration storage failure: {msg}"),
        }
    }
}

impl std::error::Error for LearningError {}

// =============================================================================
// 1. Optional Centered, Shrunk Beta(1, 4) Usefulness Priors (sr-roadmap-l1i.9.1)
// =============================================================================

/// Centered, shrunk Beta(1, 4) prior adjustment from independently judged
/// usefulness labels:
///
/// ```text
/// q_i = (useful_i + 1) / (judged_i + 5)
/// shrink_i = judged_i / (judged_i + 20)
/// prior_delta_i = shrink_i * clamp(log_odds(q_i) - log_odds(0.2), -1, 1)
/// ```
///
/// Unseen skills (`judged == 0`) receive exact `0.0` contribution.
pub fn beta_shrunk_prior_delta(useful: u64, judged: u64) -> Result<f64, LearningError> {
    if useful > judged {
        return Err(LearningError::MalformedInput(
            "useful count cannot exceed judged count".into(),
        ));
    }
    if judged == 0 {
        return Ok(0.0);
    }
    let q = (useful as f64 + 1.0) / (judged as f64 + 5.0);
    let shrink = (judged as f64) / (judged as f64 + 20.0);
    let baseline = log_odds(0.2);
    let centered = (log_odds(q) - baseline).clamp(-1.0, 1.0);
    Ok(shrink * centered)
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct PriorJudgmentRecord {
    pub event_id: String,
    pub skill_id: String,
    pub content_hash: String,
    pub policy_version: String,
    #[serde(default)]
    pub phase: Option<String>,
    /// True only when an independent usefulness judgment marked the skill useful.
    pub useful: bool,
    /// Must be `"independent_judgment"`; implicit adoption/load records are rejected.
    pub label_source: String,
    pub judged_at_unix_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct PriorCellCounts {
    pub useful: u64,
    pub judged: u64,
}

impl PriorCellCounts {
    fn record(&mut self, useful: bool) {
        self.judged = self.judged.saturating_add(1);
        if useful {
            self.useful = self.useful.saturating_add(1);
        }
    }

    pub fn delta(self) -> f64 {
        beta_shrunk_prior_delta(self.useful, self.judged).unwrap_or(0.0)
    }

    pub fn has_usable_phase_coverage(self) -> bool {
        self.judged >= MIN_PHASE_CELL_JUDGED && self.useful > 0 && self.useful < self.judged
    }
}

#[derive(Clone, Debug, Default)]
pub struct PriorSnapshot {
    as_of_unix_ms: u64,
    pooled: BTreeMap<(String, String, String), PriorCellCounts>,
    by_phase: BTreeMap<(String, String, String, String), PriorCellCounts>,
}

/// Use one key for the two supported spellings of a real BLAKE3 revision.
/// Opaque legacy hashes remain exact-match keys; never strip their prefixes.
fn canonical_prior_content_hash(value: &str) -> &str {
    match value.strip_prefix("blake3:") {
        Some(digest) if crate::identity::ContentHash::parse(digest).is_ok() => digest,
        _ => value,
    }
}

impl PriorSnapshot {
    /// Build an `as_of`-bounded prior snapshot strictly from independent
    /// usefulness judgments recorded at or before `as_of_unix_ms`.
    pub fn from_judgments(
        records: &[PriorJudgmentRecord],
        as_of_unix_ms: u64,
    ) -> Result<Self, LearningError> {
        let mut snapshot = Self {
            as_of_unix_ms,
            pooled: BTreeMap::new(),
            by_phase: BTreeMap::new(),
        };
        let mut seen_events = BTreeSet::new();
        for record in records {
            if record.label_source != "independent_judgment" {
                return Err(LearningError::MalformedInput(format!(
                    "priors require independent_judgment provenance, got {}",
                    record.label_source
                )));
            }
            if record.event_id.trim().is_empty()
                || record.skill_id.trim().is_empty()
                || record.content_hash.trim().is_empty()
                || record.policy_version.trim().is_empty()
            {
                return Err(LearningError::MalformedInput(
                    "prior judgment requires non-empty event_id, skill_id, content_hash, and policy_version"
                        .into(),
                ));
            }
            let content_hash = canonical_prior_content_hash(&record.content_hash);
            let dedup_key = (
                record.event_id.clone(),
                record.skill_id.clone(),
                content_hash.to_owned(),
            );
            if !seen_events.insert(dedup_key) {
                return Err(LearningError::MalformedInput(
                    "duplicate prior judgment identity; resolve revisions and assessor conflicts before calibration"
                        .into(),
                ));
            }
            // Enforce strict as_of cutoff so future labels never leak into earlier snapshots.
            if record.judged_at_unix_ms > as_of_unix_ms {
                continue;
            }
            snapshot
                .pooled
                .entry((
                    record.skill_id.clone(),
                    content_hash.to_owned(),
                    record.policy_version.clone(),
                ))
                .or_default()
                .record(record.useful);
            if let Some(phase) = &record.phase
                && !phase.trim().is_empty()
            {
                snapshot
                    .by_phase
                    .entry((
                        record.skill_id.clone(),
                        content_hash.to_owned(),
                        record.policy_version.clone(),
                        phase.clone(),
                    ))
                    .or_default()
                    .record(record.useful);
            }
        }
        Ok(snapshot)
    }

    pub const fn as_of_unix_ms(&self) -> u64 {
        self.as_of_unix_ms
    }

    pub fn is_empty(&self) -> bool {
        self.pooled.is_empty() && self.by_phase.is_empty()
    }

    pub fn to_serialized(&self) -> SerializedPriorSnapshot {
        let pooled = self
            .pooled
            .iter()
            .map(
                |((skill_id, content_hash, policy_version), counts)| PooledPriorCell {
                    skill_id: skill_id.clone(),
                    content_hash: content_hash.clone(),
                    policy_version: policy_version.clone(),
                    useful: counts.useful,
                    judged: counts.judged,
                },
            )
            .collect();
        let by_phase = self
            .by_phase
            .iter()
            .map(
                |((skill_id, content_hash, policy_version, phase), counts)| PhasePriorCell {
                    skill_id: skill_id.clone(),
                    content_hash: content_hash.clone(),
                    policy_version: policy_version.clone(),
                    phase: phase.clone(),
                    useful: counts.useful,
                    judged: counts.judged,
                },
            )
            .collect();
        SerializedPriorSnapshot {
            schema_version: 1,
            as_of_unix_ms: self.as_of_unix_ms,
            pooled,
            by_phase,
        }
    }

    pub fn from_serialized(raw: SerializedPriorSnapshot) -> Result<Self, LearningError> {
        if raw.schema_version != 1 {
            return Err(LearningError::MalformedInput(format!(
                "unsupported prior snapshot schema_version {}",
                raw.schema_version
            )));
        }
        let mut pooled = BTreeMap::new();
        for mut cell in raw.pooled {
            cell.content_hash = canonical_prior_content_hash(&cell.content_hash).to_owned();
            if cell.skill_id.trim().is_empty()
                || cell.content_hash.trim().is_empty()
                || cell.policy_version.trim().is_empty()
                || cell.useful > cell.judged
            {
                return Err(LearningError::MalformedInput(
                    "prior cell requires an identity and useful count no greater than judged count"
                        .into(),
                ));
            }
            if pooled
                .insert(
                    (cell.skill_id, cell.content_hash, cell.policy_version),
                    PriorCellCounts {
                        useful: cell.useful,
                        judged: cell.judged,
                    },
                )
                .is_some()
            {
                return Err(LearningError::MalformedInput(
                    "duplicate pooled prior cell identity".into(),
                ));
            }
        }
        let mut by_phase = BTreeMap::new();
        let mut phase_totals: BTreeMap<_, PriorCellCounts> = BTreeMap::new();
        for mut cell in raw.by_phase {
            cell.content_hash = canonical_prior_content_hash(&cell.content_hash).to_owned();
            if cell.skill_id.trim().is_empty()
                || cell.content_hash.trim().is_empty()
                || cell.policy_version.trim().is_empty()
                || cell.phase.trim().is_empty()
                || cell.useful > cell.judged
            {
                return Err(LearningError::MalformedInput(
                    "phase prior cell requires an identity and useful count no greater than judged count"
                        .into(),
                ));
            }
            let key = (
                cell.skill_id.clone(),
                cell.content_hash.clone(),
                cell.policy_version.clone(),
            );
            let total = phase_totals.entry(key).or_default();
            total.judged = total.judged.checked_add(cell.judged).ok_or_else(|| {
                LearningError::MalformedInput("phase prior counts overflow".into())
            })?;
            total.useful = total.useful.checked_add(cell.useful).ok_or_else(|| {
                LearningError::MalformedInput("phase prior counts overflow".into())
            })?;
            if by_phase
                .insert(
                    (
                        cell.skill_id,
                        cell.content_hash,
                        cell.policy_version,
                        cell.phase,
                    ),
                    PriorCellCounts {
                        useful: cell.useful,
                        judged: cell.judged,
                    },
                )
                .is_some()
            {
                return Err(LearningError::MalformedInput(
                    "duplicate phase prior cell identity".into(),
                ));
            }
        }
        for (key, total) in phase_totals {
            let Some(pool) = pooled.get(&key) else {
                return Err(LearningError::MalformedInput(
                    "phase prior cell has no matching pooled evidence".into(),
                ));
            };
            if total.useful > pool.useful
                || total.judged > pool.judged
                || total.judged - total.useful > pool.judged - pool.useful
            {
                return Err(LearningError::MalformedInput(
                    "phase prior counts exceed pooled evidence".into(),
                ));
            }
        }
        Ok(Self {
            as_of_unix_ms: raw.as_of_unix_ms,
            pooled,
            by_phase,
        })
    }

    /// Resolve the centered shrunk prior delta for a candidate skill revision.
    /// Changed `content_hash` or `policy_version` never inherits old evidence.
    /// Sparse phase cells back off to the pooled revision estimate, or `0.0`.
    pub fn prior_delta(
        &self,
        skill_id: &str,
        content_hash: &str,
        policy_version: &str,
        phase: Option<&str>,
    ) -> f64 {
        let content_hash = canonical_prior_content_hash(content_hash);
        if let Some(phase_name) = phase
            && let Some(cell) = self.by_phase.get(&(
                skill_id.to_owned(),
                content_hash.to_owned(),
                policy_version.to_owned(),
                phase_name.to_owned(),
            ))
            && cell.has_usable_phase_coverage()
        {
            return cell.delta();
        }
        self.pooled
            .get(&(
                skill_id.to_owned(),
                content_hash.to_owned(),
                policy_version.to_owned(),
            ))
            .copied()
            .map(PriorCellCounts::delta)
            .unwrap_or(0.0)
    }
}

/// Resolve exactly the prior used by live ranking. Production currently uses
/// pooled evidence for a skill revision; phase-specific cells remain available
/// for analysis but must not create calibration gains that live ranking cannot
/// reproduce.
pub fn current_prior_delta(snapshot: &PriorSnapshot, skill_id: &str, content_hash: &str) -> f64 {
    snapshot.prior_delta(skill_id, content_hash, CURRENT_PRIOR_POLICY_VERSION, None)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PooledPriorCell {
    pub skill_id: String,
    pub content_hash: String,
    pub policy_version: String,
    pub useful: u64,
    pub judged: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PhasePriorCell {
    pub skill_id: String,
    pub content_hash: String,
    pub policy_version: String,
    pub phase: String,
    pub useful: u64,
    pub judged: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SerializedPriorSnapshot {
    pub schema_version: u32,
    pub as_of_unix_ms: u64,
    #[serde(default)]
    pub pooled: Vec<PooledPriorCell>,
    #[serde(default)]
    pub by_phase: Vec<PhasePriorCell>,
}

// =============================================================================
// 2. Managed Policy, Split Calibration & Rollback (sr-roadmap-l1i.9.2..9.4)
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ManagedRankingPolicy {
    pub gate_threshold: f64,
    pub fit_threshold: f64,
    pub w_fit: f64,
    pub w_prior: f64,
    pub w_phase: f64,
    pub top_k: u32,
    pub shortlist_m: u32,
}

impl Default for ManagedRankingPolicy {
    fn default() -> Self {
        Self::BASELINE
    }
}

impl ManagedRankingPolicy {
    pub const BASELINE: Self = Self {
        gate_threshold: 0.30,
        fit_threshold: 0.30,
        w_fit: 1.0,
        w_prior: 0.0,
        w_phase: 0.0,
        top_k: 5,
        shortlist_m: 8,
    };

    pub fn validate(&self) -> Result<(), LearningError> {
        if !(0.0..=1.0).contains(&self.gate_threshold) || !self.gate_threshold.is_finite() {
            return Err(LearningError::MalformedInput(
                "gate_threshold must be in [0.0, 1.0]".into(),
            ));
        }
        if !(0.0..=1.0).contains(&self.fit_threshold) || !self.fit_threshold.is_finite() {
            return Err(LearningError::MalformedInput(
                "fit_threshold must be in [0.0, 1.0]".into(),
            ));
        }
        Weights::new(self.w_fit, self.w_prior, self.w_phase)
            .map_err(|_| LearningError::MalformedInput("weights out of bounds".into()))?;
        if self.top_k == 0
            || self.shortlist_m == 0
            || self.top_k > self.shortlist_m
            || self.shortlist_m as usize > MAX_TOP_K
        {
            return Err(LearningError::MalformedInput(
                "top_k and shortlist_m must satisfy 1 <= top_k <= shortlist_m <= 32".into(),
            ));
        }
        Ok(())
    }

    pub fn digest(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"sr.managed-ranking-policy.v2\0");
        for value in [
            self.gate_threshold,
            self.fit_threshold,
            self.w_fit,
            self.w_prior,
            self.w_phase,
        ] {
            // Signed zero has identical policy behavior and compares equal.
            let bits = if value == 0.0 { 0 } else { value.to_bits() };
            hasher.update(&bits.to_le_bytes());
        }
        hasher.update(&self.top_k.to_le_bytes());
        hasher.update(&self.shortlist_m.to_le_bytes());
        hasher.finalize().to_hex().to_string()
    }

    /// The prespecified gate/fit grid, retaining every non-threshold setting.
    /// Calibration also keeps the frozen baseline as a candidate even when
    /// its thresholds lie outside this grid.
    pub(crate) fn threshold_grid(&self) -> Vec<Self> {
        let mut candidates = Vec::with_capacity(16);
        for gate_threshold in [0.25, 0.30, 0.35, 0.45] {
            for fit_threshold in [0.25, 0.30, 0.40, 0.50] {
                candidates.push(Self {
                    gate_threshold,
                    fit_threshold,
                    ..self.clone()
                });
            }
        }
        candidates
    }

    /// Verify existing revision receipts without using their rounded digest
    /// to decide whether today's scalar policy still matches the receipt.
    fn legacy_digest(&self) -> String {
        let canonical = format!(
            "v1|gate={:.6}|fit={:.6}|w_fit={:.6}|w_prior={:.6}|w_phase={:.6}|k={}|m={}",
            self.gate_threshold,
            self.fit_threshold,
            self.w_fit,
            self.w_prior,
            self.w_phase,
            self.top_k,
            self.shortlist_m
        );
        blake3::hash(canonical.as_bytes()).to_hex().to_string()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "gate_threshold": self.gate_threshold,
            "fit_threshold": self.fit_threshold,
            "w_fit": self.w_fit,
            "w_prior": self.w_prior,
            "w_phase": self.w_phase,
            "top_k": self.top_k,
            "shortlist_m": self.shortlist_m,
            "digest": self.digest(),
        })
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub enum CalibrationSplit {
    Training,
    Validation,
    Holdout,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationCandidateInput {
    pub skill_id: String,
    pub content_hash: String,
    pub rerank_probability: f64,
    pub fit: f64,
    /// Captured local eligibility before fit/none filtering, never inferred
    /// from a missing field or a provider probability.
    pub eligible: bool,
    pub phase_match: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationCaseInput {
    pub case_id: String,
    /// One prespecified primary case represents each independent task family.
    /// Related variants cannot supply additional cohort units or loss weight.
    pub family_id: String,
    pub split: CalibrationSplit,
    pub timestamp_unix_ms: u64,
    pub acceptable_skills: Vec<String>,
    #[serde(default)]
    pub near_miss: bool,
    /// Absent when the captured run ended before the wide response.
    #[serde(default)]
    pub needs_skill_gate: Option<f64>,
    /// Absent when rerank did not run or failed before a usable response.
    #[serde(default)]
    pub none_probability: Option<f64>,
    pub stage2_present: bool,
    /// Configured shortlist size that produced these responses. Schema 4
    /// requires this evidence even when the wide gate skipped rerank. Earlier
    /// schemas describe only the original M=8 policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortlist_m: Option<u32>,
    #[serde(default)]
    pub operationally_unavailable: bool,
    /// A complete frozen roster proved that local policy admitted no skill.
    /// This is a measured local outcome, not a missing provider response.
    #[serde(default)]
    pub local_advisory_abstention: bool,
    #[serde(default)]
    pub phase: Option<String>,
    pub candidates: Vec<CalibrationCandidateInput>,
}

/// Supplied source identity for a judgment event. Schema v2 checks this join
/// against the declared training split and captured candidate revisions; the
/// join does not authenticate the assessor's claimed independence.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PriorTrainingCaseBinding {
    pub event_id: String,
    pub case_id: String,
    pub family_id: String,
}

/// Observed inference identities retained from the frozen calibration cohort.
/// Returned identifiers may still be mutable aliases; equality does not prove
/// an immutable model revision or authenticate the supplied experiment.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CalibrationInferenceIdentity {
    pub provider: String,
    pub requested_model: String,
    /// Only observed responses contribute an entry. Missing stages remain
    /// absent rather than inheriting the requested alias or another stage.
    pub returned_models: BTreeMap<String, String>,
}

impl CalibrationInferenceIdentity {
    pub fn validate(&self) -> Result<(), LearningError> {
        let valid_model = |model: &str| {
            !model.trim().is_empty()
                && model.len() <= crate::identity::MAX_ID_BYTES
                && !model.chars().any(char::is_control)
        };
        if !matches!(self.provider.as_str(), "typesafe" | "cloudflare")
            || !valid_model(&self.requested_model)
            || self.returned_models.len() > 2
            || self.returned_models.iter().any(|(stage, model)| {
                !matches!(stage.as_str(), "wide" | "rerank") || !valid_model(model)
            })
        {
            return Err(LearningError::MalformedInput(
                "inference identity requires a supported provider, bounded requested model, and observed wide/rerank model identifiers".into(),
            ));
        }
        Ok(())
    }

    /// Policy promotion needs model observations from both stages.
    /// A partial capture remains useful evidence without completing this claim.
    pub fn is_complete(&self) -> bool {
        self.returned_models.contains_key("wide") && self.returned_models.contains_key("rerank")
    }

    /// Exact, length-framed identity with deterministic stage order. Aliases
    /// are preserved verbatim; no requested identifier is treated as a reply.
    pub fn digest(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"sr.calibration.inference-identity.v1\0");
        for field in [self.provider.as_str(), self.requested_model.as_str()]
            .into_iter()
            .chain(
                self.returned_models
                    .iter()
                    .flat_map(|(stage, model)| [stage.as_str(), model.as_str()]),
            )
        {
            hasher.update(&(field.len() as u64).to_le_bytes());
            hasher.update(field.as_bytes());
        }
        hasher.finalize().to_hex().to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationArtifact {
    pub schema_version: u32,
    pub policy_version: String,
    /// Older numeric artifacts remain replayable without model provenance,
    /// but cannot establish which active inference route can use the policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_identity: Option<CalibrationInferenceIdentity>,
    /// Schema v3 freezes the policy being replaced instead of implicitly
    /// comparing every subsequent calibration with the original defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_policy: Option<ManagedRankingPolicy>,
    /// The baseline's already-fitted evidence is independent of the new
    /// training judgments used to evaluate candidate policies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_prior_snapshot: Option<SerializedPriorSnapshot>,
    #[serde(default = "default_min_split_cases")]
    pub min_split_cases: usize,
    #[serde(default)]
    pub unfinished_cases: usize,
    #[serde(default)]
    pub training_judgments: Vec<PriorJudgmentRecord>,
    #[serde(default)]
    pub training_case_bindings: Vec<PriorTrainingCaseBinding>,
    #[serde(default)]
    pub candidate_policies: Vec<ManagedRankingPolicy>,
    pub cases: Vec<CalibrationCaseInput>,
}

pub(crate) const fn default_min_split_cases() -> usize {
    3
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SplitLossSummary {
    pub total_cases: usize,
    pub positive_cases: usize,
    pub negative_cases: usize,
    pub near_miss_cases: usize,
    pub operational_failures: usize,
    pub total_loss: u64,
    pub mean_loss: f64,
    pub normalized_bounded_loss: f64,
    pub estimable: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PriorTrainingEvidenceStatus {
    /// Compatibility default when reading a report emitted before schema v2.
    #[default]
    NotRecorded,
    NoJudgments,
    LegacyUnboundIgnored,
    SuppliedTrainingBindings,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct PriorTrainingEvidence {
    pub status: PriorTrainingEvidenceStatus,
    pub judgments_supplied: usize,
    pub judgments_used: usize,
    pub bound_cases: usize,
    pub bound_families: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CalibrationReport {
    pub schema: String,
    pub mode: String,
    pub applied: bool,
    pub promotable: bool,
    pub revision_id: String,
    pub evaluation_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_identity: Option<CalibrationInferenceIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_digest: Option<String>,
    pub prior_as_of_unix_ms: u64,
    #[serde(default)]
    pub prior_training_evidence: PriorTrainingEvidence,
    pub baseline_policy: ManagedRankingPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_prior_snapshot: Option<SerializedPriorSnapshot>,
    pub selected_policy: ManagedRankingPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_prior_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_prior_digest: Option<String>,
    pub baseline_validation: SplitLossSummary,
    pub selected_validation: SplitLossSummary,
    pub baseline_holdout: SplitLossSummary,
    pub selected_holdout: SplitLossSummary,
    pub non_estimable_candidates: usize,
    pub promotion_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_snapshot: Option<SerializedPriorSnapshot>,
}

impl CalibrationCaseInput {
    /// A missing configured size has the legacy M=8 meaning. It does not infer
    /// M from the observed set, which may have been clamped to a small roster.
    fn captured_shortlist_m(&self) -> u32 {
        self.shortlist_m
            .unwrap_or(ManagedRankingPolicy::BASELINE.shortlist_m)
    }

    /// Every case records the complete rerank set from its frozen shortlist
    /// policy, clamped to admitted candidates. It cannot establish the answers
    /// to a different Choice candidate set.
    fn validate_evidence(&self) -> Result<Option<f64>, LearningError> {
        let shortlist_m = self.captured_shortlist_m();
        if shortlist_m == 0 || shortlist_m as usize > MAX_TOP_K {
            return Err(LearningError::MalformedInput(
                "captured shortlist_m must be in 1..=32".into(),
            ));
        }
        let probability = |value: f64| value.is_finite() && (0.0..=1.0).contains(&value);
        if self
            .needs_skill_gate
            .is_some_and(|value| !probability(value))
            || self
                .none_probability
                .is_some_and(|value| !probability(value))
        {
            return Err(LearningError::MalformedInput(
                "calibration gate and none probability must be finite values in [0, 1]".into(),
            ));
        }
        let mut acceptable = BTreeSet::new();
        for id in &self.acceptable_skills {
            if crate::identity::SkillId::new(id).is_err() || !acceptable.insert(id) {
                return Err(LearningError::MalformedInput(
                    "acceptable skills require distinct valid skill identities".into(),
                ));
            }
        }
        if self.local_advisory_abstention
            && (self.operationally_unavailable
                || self.needs_skill_gate.is_some()
                || self.none_probability.is_some()
                || self.phase.is_some()
                || self.stage2_present
                || !self.candidates.is_empty())
        {
            return Err(LearningError::MalformedInput(
                "a local advisory abstention cannot contain provider evidence or an operational failure"
                    .into(),
            ));
        }
        if !self.stage2_present {
            if !self.candidates.is_empty() {
                return Err(LearningError::MalformedInput(
                    "missing rerank stage cannot contain candidate estimates".into(),
                ));
            }
            return Ok(None);
        }
        if self.needs_skill_gate.is_none() || self.none_probability.is_none() {
            return Err(LearningError::MalformedInput(
                "a recorded rerank requires measured gate and none probabilities".into(),
            ));
        }
        if self.candidates.is_empty() || self.candidates.len() > shortlist_m as usize {
            return Err(LearningError::MalformedInput(
                "recorded rerank must contain 1 to captured shortlist_m candidates".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        let mut probabilities: Vec<f64> = self.none_probability.into_iter().collect();
        for candidate in &self.candidates {
            if crate::identity::SkillId::new(&candidate.skill_id).is_err()
                || candidate.content_hash.trim().is_empty()
                || !seen.insert(&candidate.skill_id)
            {
                return Err(LearningError::MalformedInput(
                    "rerank candidates require distinct valid skill identities and content revisions"
                        .into(),
                ));
            }
            if !probability(candidate.rerank_probability)
                || !probability(candidate.fit)
                || !probability(candidate.phase_match)
            {
                return Err(LearningError::MalformedInput(
                    "rerank probabilities, fits, and phase mass must be finite values in [0, 1]"
                        .into(),
                ));
            }
            probabilities.push(candidate.rerank_probability);
        }
        // Include ineligible candidates: filtering changes the eligible set,
        // never the provider's captured distribution or its normalizer.
        probabilities.sort_by(f64::total_cmp);
        let sum: f64 = probabilities.iter().sum();
        if sum <= 0.0 || (sum - 1.0).abs() > crate::jev::SUM_TOLERANCE {
            return Err(LearningError::MalformedInput(
                "rerank probabilities including none must sum to 1 within provider tolerance"
                    .into(),
            ));
        }
        Ok(Some(sum))
    }
}

/// Score one case under `policy` and `priors`.
///
/// Tuning loss contract:
/// - `0`: correct top-1 recommendation on a positive case, or abstention on a no-match case
/// - `1`: abstaining on a positive case
/// - `2`: wrong suggestion on a positive or negative case, or operational `unavailable`
///
/// Returns `None` for invalid evidence/policy, incompatible shortlist or prior
/// evidence, or a policy requiring an absent provider measurement. No estimates
/// are imputed.
pub fn evaluate_case_loss(
    case: &CalibrationCaseInput,
    policy: &ManagedRankingPolicy,
    priors: &PriorSnapshot,
    policy_version: &str,
) -> Option<u64> {
    policy.validate().ok()?;
    validate_prior_compatibility(policy, policy_version).ok()?;
    if policy.shortlist_m != case.captured_shortlist_m() {
        return None;
    }
    let probability_sum = case.validate_evidence().ok()?;
    if case.operationally_unavailable {
        return Some(2);
    }
    if case.local_advisory_abstention {
        // Gate, fit, and scoring weights cannot admit a skill that the frozen
        // local policy excluded. Independently positive labels remain misses.
        return Some(if case.acceptable_skills.is_empty() {
            0
        } else {
            1
        });
    }
    let passes_wide_gate = case.needs_skill_gate? >= policy.gate_threshold;
    if !passes_wide_gate {
        return Some(if case.acceptable_skills.is_empty() {
            0
        } else {
            1
        });
    }
    // Stage 2 was skipped when recorded; cannot impute missing fits.
    let probability_sum = probability_sum?;
    let none_probability = case.none_probability?;
    // Filter by local eligibility, sentinel (strictly beating __none__), and fit threshold.
    // Priors and weights only reorder surviving candidates; they never rescue a candidate.
    let mut surviving = Vec::new();
    for cand in &case.candidates {
        if !cand.eligible {
            continue;
        }
        if cand.rerank_probability <= none_probability {
            continue;
        }
        if cand.fit < policy.fit_threshold {
            continue;
        }
        surviving.push((cand, crate::identity::SkillId::new(&cand.skill_id).ok()?));
    }
    if surviving.is_empty() {
        return Some(if case.acceptable_skills.is_empty() {
            0
        } else {
            1
        });
    }
    let inputs: Vec<_> = surviving
        .iter()
        .map(|(candidate, id)| crate::scoring::Input {
            id,
            rerank: candidate.rerank_probability / probability_sum,
            fit: candidate.fit,
            prior_delta: if policy.w_prior > 0.0 {
                current_prior_delta(priors, &candidate.skill_id, &candidate.content_hash)
            } else {
                0.0
            },
            phase_match: candidate.phase_match,
        })
        .collect();
    let weights = Weights::new(policy.w_fit, policy.w_prior, policy.w_phase).ok()?;
    let ranking = crate::scoring::rank(&inputs, weights, policy.top_k as usize).ok()?;
    let top_skill = &surviving[ranking.returned.first()?.index].0.skill_id;
    if case.acceptable_skills.iter().any(|s| s == top_skill) {
        Some(0)
    } else {
        Some(2)
    }
}

fn validate_prior_compatibility(
    policy: &ManagedRankingPolicy,
    policy_version: &str,
) -> Result<(), LearningError> {
    if policy.w_prior > 0.0 && policy_version != CURRENT_PRIOR_POLICY_VERSION {
        return Err(LearningError::InsufficientCohort(format!(
            "nonzero w_prior requires evidence from current prior policy {CURRENT_PRIOR_POLICY_VERSION:?}, but this artifact declares {policy_version:?}; use w_prior=0 or supply evidence recorded under the current prior policy"
        )));
    }
    Ok(())
}

pub fn evaluate_split(
    cases: &[&CalibrationCaseInput],
    policy: &ManagedRankingPolicy,
    priors: &PriorSnapshot,
    policy_version: &str,
) -> SplitLossSummary {
    let total_cases = cases.len();
    let positive_cases = cases
        .iter()
        .filter(|c| !c.acceptable_skills.is_empty())
        .count();
    let negative_cases = total_cases.saturating_sub(positive_cases);
    let near_miss_cases = cases.iter().filter(|c| c.near_miss).count();
    let operational_failures = cases.iter().filter(|c| c.operationally_unavailable).count();

    let mut total_loss = 0_u64;
    for case in cases {
        let Some(loss) = evaluate_case_loss(case, policy, priors, policy_version) else {
            return SplitLossSummary {
                total_cases,
                positive_cases,
                negative_cases,
                near_miss_cases,
                operational_failures,
                total_loss: 0,
                mean_loss: f64::NAN,
                normalized_bounded_loss: f64::NAN,
                estimable: false,
            };
        };
        total_loss = total_loss.saturating_add(loss);
    }
    let mean_loss = if total_cases > 0 {
        total_loss as f64 / total_cases as f64
    } else {
        0.0
    };
    SplitLossSummary {
        total_cases,
        positive_cases,
        negative_cases,
        near_miss_cases,
        operational_failures,
        total_loss,
        mean_loss,
        normalized_bounded_loss: mean_loss / 2.0,
        estimable: true,
    }
}

fn calibration_training_priors(
    artifact: &CalibrationArtifact,
    training_case_cutoff: u64,
    first_evaluation_timestamp: u64,
) -> Result<(PriorSnapshot, PriorTrainingEvidence), LearningError> {
    let mut evidence = PriorTrainingEvidence {
        status: PriorTrainingEvidenceStatus::NoJudgments,
        judgments_supplied: artifact.training_judgments.len(),
        ..PriorTrainingEvidence::default()
    };
    if artifact.schema_version == 1 {
        if !artifact.training_case_bindings.is_empty() {
            return Err(LearningError::MalformedInput(
                "training_case_bindings requires calibration schema_version 2".into(),
            ));
        }
        // Old artifacts cannot establish training membership. Keep their
        // threshold evidence usable, but never fit or persist detached labels.
        // Structural/provenance errors must still fail instead of disappearing.
        PriorSnapshot::from_judgments(&artifact.training_judgments, training_case_cutoff)?;
        if !artifact.training_judgments.is_empty() {
            evidence.status = PriorTrainingEvidenceStatus::LegacyUnboundIgnored;
        }
        return Ok((
            PriorSnapshot::from_judgments(&[], training_case_cutoff)?,
            evidence,
        ));
    }

    let cases: BTreeMap<_, _> = artifact
        .cases
        .iter()
        .map(|case| (case.case_id.as_str(), case))
        .collect();
    let mut bindings = BTreeMap::new();
    for binding in &artifact.training_case_bindings {
        if binding.event_id.trim().is_empty()
            || binding.case_id.trim().is_empty()
            || binding.family_id.trim().is_empty()
        {
            return Err(LearningError::MalformedInput(
                "training case binding requires non-empty event_id, case_id, and family_id".into(),
            ));
        }
        let source = cases
            .get(binding.case_id.as_str())
            .copied()
            .ok_or_else(|| {
                LearningError::SplitContamination(format!(
                    "prior event {} references unknown source case {}",
                    binding.event_id, binding.case_id
                ))
            })?;
        if source.split != CalibrationSplit::Training {
            return Err(LearningError::SplitContamination(format!(
                "prior event {} references {:?} source case {}; only training cases may fit priors",
                binding.event_id, source.split, source.case_id
            )));
        }
        if binding.family_id != source.family_id {
            return Err(LearningError::SplitContamination(format!(
                "prior event {} source family does not match case {}",
                binding.event_id, source.case_id
            )));
        }
        if bindings.insert(binding.event_id.as_str(), source).is_some() {
            return Err(LearningError::MalformedInput(format!(
                "duplicate training case binding for event {}",
                binding.event_id
            )));
        }
    }

    let mut used_events = BTreeSet::new();
    let mut source_revisions = BTreeSet::new();
    let mut bound_cases = BTreeSet::new();
    let mut bound_families = BTreeSet::new();
    let mut prior_as_of_unix_ms = training_case_cutoff;
    for judgment in &artifact.training_judgments {
        let source = bindings
            .get(judgment.event_id.as_str())
            .copied()
            .ok_or_else(|| {
                LearningError::MalformedInput(format!(
                    "prior event {} has no training case binding",
                    judgment.event_id
                ))
            })?;
        if judgment.policy_version != artifact.policy_version {
            return Err(LearningError::MalformedInput(format!(
                "prior event {} policy_version does not match the calibration artifact",
                judgment.event_id
            )));
        }
        let revision = canonical_prior_content_hash(&judgment.content_hash);
        if !source.candidates.iter().any(|candidate| {
            candidate.skill_id == judgment.skill_id
                && canonical_prior_content_hash(&candidate.content_hash) == revision
        }) {
            return Err(LearningError::MalformedInput(format!(
                "prior event {} skill revision is not captured in source case {}",
                judgment.event_id, source.case_id
            )));
        }
        if judgment.useful != source.acceptable_skills.contains(&judgment.skill_id) {
            return Err(LearningError::MalformedInput(format!(
                "prior event {} usefulness disagrees with source case {} acceptable_skills",
                judgment.event_id, source.case_id
            )));
        }
        if let Some(phase) = &judgment.phase
            && (phase.trim().is_empty() || source.phase.as_ref() != Some(phase))
        {
            return Err(LearningError::MalformedInput(format!(
                "prior event {} phase does not match source case {}",
                judgment.event_id, source.case_id
            )));
        }
        if judgment.judged_at_unix_ms < source.timestamp_unix_ms {
            return Err(LearningError::SplitContamination(format!(
                "prior event {} judgment predates source case {}",
                judgment.event_id, source.case_id
            )));
        }
        if judgment.judged_at_unix_ms >= first_evaluation_timestamp {
            return Err(LearningError::SplitContamination(format!(
                "prior event {} judgment must strictly predate validation/holdout ({first_evaluation_timestamp})",
                judgment.event_id
            )));
        }
        if !source_revisions.insert((
            source.case_id.as_str(),
            judgment.skill_id.as_str(),
            revision,
        )) {
            return Err(LearningError::MalformedInput(format!(
                "duplicate prior judgment for source case {} skill revision {}; resolve label revisions and assessor conflicts before calibration",
                source.case_id, judgment.skill_id
            )));
        }
        used_events.insert(judgment.event_id.as_str());
        bound_cases.insert(source.case_id.as_str());
        bound_families.insert(source.family_id.as_str());
        prior_as_of_unix_ms = prior_as_of_unix_ms.max(judgment.judged_at_unix_ms);
    }
    if let Some(event_id) = bindings.keys().find(|event| !used_events.contains(*event)) {
        return Err(LearningError::MalformedInput(format!(
            "unused training case binding for event {event_id}"
        )));
    }
    let priors = PriorSnapshot::from_judgments(&artifact.training_judgments, prior_as_of_unix_ms)?;
    if !artifact.training_judgments.is_empty() {
        evidence.status = PriorTrainingEvidenceStatus::SuppliedTrainingBindings;
    }
    evidence.judgments_used = artifact.training_judgments.len();
    evidence.bound_cases = bound_cases.len();
    evidence.bound_families = bound_families.len();
    Ok((priors, evidence))
}

pub fn run_calibration_from_bytes(bytes: &[u8]) -> Result<CalibrationReport, LearningError> {
    if bytes.len() > EVALUATION_DATASET_BYTES.max() {
        return Err(LearningError::OversizedInput {
            len: bytes.len(),
            max: EVALUATION_DATASET_BYTES.max(),
        });
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| LearningError::MalformedInput("calibration input is not UTF-8".into()))?;
    let value = strict_json(text)
        .map_err(|_| LearningError::MalformedInput("invalid or duplicate-key JSON".into()))?;
    let artifact: CalibrationArtifact = serde_json::from_value(value)
        .map_err(|e| LearningError::MalformedInput(format!("schema decode failed: {e}")))?;
    let validated = validate_calibration_inputs(&artifact)?;
    calibrate_validated(&artifact, bytes, validated)
}

/// Validate artifact structure, cohort separation, and training provenance
/// without tuning candidates or evaluating validation/holdout outcomes.
pub fn validate_calibration_artifact(artifact: &CalibrationArtifact) -> Result<(), LearningError> {
    validate_calibration_inputs(artifact).map(|_| ())
}

struct ValidatedCalibration<'a> {
    validation_cases: Vec<&'a CalibrationCaseInput>,
    holdout_cases: Vec<&'a CalibrationCaseInput>,
    baseline: ManagedRankingPolicy,
    baseline_priors: PriorSnapshot,
    priors: PriorSnapshot,
    prior_training_evidence: PriorTrainingEvidence,
    can_use_candidate_priors: bool,
}

fn validate_calibration_inputs(
    artifact: &CalibrationArtifact,
) -> Result<ValidatedCalibration<'_>, LearningError> {
    if !matches!(
        artifact.schema_version,
        1 | 2 | 3 | CALIBRATION_INPUT_SCHEMA_VERSION
    ) {
        return Err(LearningError::MalformedInput(format!(
            "unsupported calibration schema_version {}",
            artifact.schema_version
        )));
    }
    if artifact.unfinished_cases > 0 {
        return Err(LearningError::InsufficientCohort(format!(
            "evaluation batch has {} unfinished cases; partial batches cannot calibrate a policy",
            artifact.unfinished_cases
        )));
    }
    if artifact.policy_version.trim().is_empty() {
        return Err(LearningError::MalformedInput(
            "calibration requires a non-empty policy_version".into(),
        ));
    }
    if let Some(identity) = &artifact.inference_identity {
        identity.validate()?;
    }
    if artifact.cases.len() > EVALUATION_CASE_RECORDS.max()
        || artifact.min_split_cases == 0
        || artifact.min_split_cases > EVALUATION_CASE_RECORDS.max()
        || artifact.candidate_policies.len() > MAX_CALIBRATION_POLICIES
        || artifact.training_judgments.len() > MAX_CALIBRATION_TRAINING_JUDGMENTS
        || artifact.training_case_bindings.len() > MAX_CALIBRATION_TRAINING_JUDGMENTS
    {
        return Err(LearningError::MalformedInput(
            "calibration case, cohort minimum, policy, or training evidence count is outside its resource bounds"
                .into(),
        ));
    }
    let baseline = if artifact.schema_version >= 3 {
        artifact.baseline_policy.clone().ok_or_else(|| {
            LearningError::MalformedInput(
                "calibration schema_version 3 or later requires an explicit baseline_policy".into(),
            )
        })?
    } else {
        if artifact.baseline_policy.is_some() || artifact.baseline_prior_snapshot.is_some() {
            return Err(LearningError::MalformedInput(
                "explicit baseline evidence requires calibration schema_version 3 or later".into(),
            ));
        }
        ManagedRankingPolicy::BASELINE
    };
    baseline.validate()?;
    if artifact.schema_version < CALIBRATION_INPUT_SCHEMA_VERSION
        && baseline.shortlist_m != ManagedRankingPolicy::BASELINE.shortlist_m
    {
        return Err(LearningError::InsufficientCohort(
            "legacy calibration evidence requires shortlist_m=8; other sizes require schema 4 with captured shortlist evidence".into(),
        ));
    }
    validate_prior_compatibility(&baseline, &artifact.policy_version)?;
    let supports_current_priors = artifact.policy_version == CURRENT_PRIOR_POLICY_VERSION;
    for policy in &artifact.candidate_policies {
        policy.validate()?;
        validate_prior_compatibility(policy, &artifact.policy_version)?;
        if policy.shortlist_m != baseline.shortlist_m {
            return Err(LearningError::InsufficientCohort(
                "changing shortlist_m requires new provider responses; candidate policies must use the frozen baseline shortlist size"
                    .into(),
            ));
        }
    }

    let mut seen_cases = BTreeSet::new();
    let mut family_splits: BTreeMap<&str, CalibrationSplit> = BTreeMap::new();
    for case in &artifact.cases {
        if artifact.schema_version == CALIBRATION_INPUT_SCHEMA_VERSION {
            if case.shortlist_m != Some(baseline.shortlist_m) {
                return Err(LearningError::InsufficientCohort(
                    "schema 4 requires every case to record the frozen baseline shortlist_m".into(),
                ));
            }
        } else if case.shortlist_m.is_some() {
            return Err(LearningError::MalformedInput(
                "captured shortlist evidence requires calibration schema_version 4".into(),
            ));
        }
        case.validate_evidence()?;
        if case.case_id.trim().is_empty() || case.family_id.trim().is_empty() {
            return Err(LearningError::MalformedInput(
                "case_id and family_id must be non-empty".into(),
            ));
        }
        if !seen_cases.insert(case.case_id.as_str()) {
            return Err(LearningError::MalformedInput(format!(
                "duplicate case_id {}",
                case.case_id
            )));
        }
        if let Some(&prev_split) = family_splits.get(case.family_id.as_str()) {
            if prev_split != case.split {
                return Err(LearningError::SplitContamination(format!(
                    "family {} appears in both {:?} and {:?}",
                    case.family_id, prev_split, case.split
                )));
            }
            // Split separation alone does not establish independent cases.
            // Reject correlated replicas before counting the cohort, fitting
            // priors, or scoring either validation or holdout. This matches
            // the evaluation export's one-primary-case-per-family contract.
            return Err(LearningError::MalformedInput(
                "calibration requires one prespecified primary case per independent family; repeated family cases cannot increase cohort size or loss weight".into(),
            ));
        }
        family_splits.insert(case.family_id.as_str(), case.split);
    }

    let training_cases: Vec<&CalibrationCaseInput> = artifact
        .cases
        .iter()
        .filter(|c| c.split == CalibrationSplit::Training)
        .collect();
    let validation_cases: Vec<&CalibrationCaseInput> = artifact
        .cases
        .iter()
        .filter(|c| c.split == CalibrationSplit::Validation)
        .collect();
    let holdout_cases: Vec<&CalibrationCaseInput> = artifact
        .cases
        .iter()
        .filter(|c| c.split == CalibrationSplit::Holdout)
        .collect();

    for (name, split_cases) in [
        ("training", &training_cases),
        ("validation", &validation_cases),
        ("holdout", &holdout_cases),
    ] {
        if split_cases.len() < artifact.min_split_cases {
            return Err(LearningError::InsufficientCohort(format!(
                "{name} split has {} cases, minimum required is {}",
                split_cases.len(),
                artifact.min_split_cases
            )));
        }
        let pos = split_cases
            .iter()
            .filter(|c| !c.acceptable_skills.is_empty())
            .count();
        let neg = split_cases.len().saturating_sub(pos);
        let near = split_cases.iter().filter(|c| c.near_miss).count();
        if pos == 0 || neg == 0 || near == 0 {
            return Err(LearningError::InsufficientCohort(format!(
                "{name} split must include positive ({pos}), no-match ({neg}), and near-miss ({near}) cases"
            )));
        }
    }

    // Training observations and their later independent judgments must all
    // predate validation/holdout; the snapshot freezes both before scoring.
    let training_case_cutoff = training_cases
        .iter()
        .map(|c| c.timestamp_unix_ms)
        .max()
        .unwrap_or(0);
    let min_eval_ts = validation_cases
        .iter()
        .chain(holdout_cases.iter())
        .map(|c| c.timestamp_unix_ms)
        .min()
        .unwrap_or(0);
    if training_case_cutoff >= min_eval_ts {
        return Err(LearningError::SplitContamination(format!(
            "training timestamp cutoff ({training_case_cutoff}) must strictly predate validation/holdout ({min_eval_ts})"
        )));
    }

    // The final holdout measures a policy chosen on validation. Family
    // separation alone cannot make an earlier observation a temporal holdout.
    let validation_end = validation_cases
        .iter()
        .map(|case| case.timestamp_unix_ms)
        .max()
        .unwrap_or(0);
    let holdout_start = holdout_cases
        .iter()
        .map(|case| case.timestamp_unix_ms)
        .min()
        .unwrap_or(0);
    if validation_end >= holdout_start {
        return Err(LearningError::SplitContamination(format!(
            "validation timestamp cutoff ({validation_end}) must strictly predate the final holdout ({holdout_start})"
        )));
    }

    let baseline_priors = if baseline.w_prior > 0.0 {
        let raw = artifact.baseline_prior_snapshot.as_ref().ok_or_else(|| {
            LearningError::InsufficientCohort(
                "a baseline with nonzero w_prior requires its frozen baseline_prior_snapshot"
                    .into(),
            )
        })?;
        if raw.pooled.len() > MAX_CALIBRATION_TRAINING_JUDGMENTS
            || raw.by_phase.len() > MAX_CALIBRATION_TRAINING_JUDGMENTS
        {
            return Err(LearningError::MalformedInput(
                "baseline prior snapshot exceeds its cell limit".into(),
            ));
        }
        let snapshot = PriorSnapshot::from_serialized(raw.clone())?;
        if snapshot.as_of_unix_ms() >= min_eval_ts {
            return Err(LearningError::SplitContamination(
                "baseline prior snapshot must strictly predate validation/holdout".into(),
            ));
        }
        if raw
            .pooled
            .iter()
            .any(|cell| cell.policy_version != artifact.policy_version)
            || raw
                .by_phase
                .iter()
                .any(|cell| cell.policy_version != artifact.policy_version)
        {
            return Err(LearningError::MalformedInput(
                "baseline prior evidence must match the calibration policy_version".into(),
            ));
        }
        snapshot
    } else {
        if artifact.baseline_prior_snapshot.is_some() {
            return Err(LearningError::MalformedInput(
                "baseline_prior_snapshot requires a baseline with nonzero w_prior".into(),
            ));
        }
        PriorSnapshot::from_judgments(&[], 0)?
    };

    let (priors, prior_training_evidence) =
        calibration_training_priors(artifact, training_case_cutoff, min_eval_ts)?;
    let can_fit_priors = supports_current_priors && !priors.is_empty();
    // Threshold-only recalibration can retain the already-active frozen
    // learned evidence. Enabling priors from an unlearned baseline still
    // requires new independent training judgments.
    let can_use_candidate_priors = can_fit_priors || baseline.w_prior > 0.0;
    if !can_use_candidate_priors
        && artifact
            .candidate_policies
            .iter()
            .any(|policy| policy.w_prior > 0.0)
    {
        return Err(LearningError::InsufficientCohort(
            "nonzero w_prior requires calibration schema_version 2 with training_case_bindings and independent training judgments; use w_prior=0 for threshold-only calibration"
                .into(),
        ));
    }

    let priors = if can_fit_priors || baseline.w_prior == 0.0 {
        priors
    } else {
        baseline_priors.clone()
    };

    Ok(ValidatedCalibration {
        validation_cases,
        holdout_cases,
        baseline,
        baseline_priors,
        priors,
        prior_training_evidence,
        can_use_candidate_priors,
    })
}

fn calibrate_validated(
    artifact: &CalibrationArtifact,
    bytes: &[u8],
    validated: ValidatedCalibration<'_>,
) -> Result<CalibrationReport, LearningError> {
    let ValidatedCalibration {
        validation_cases,
        holdout_cases,
        baseline,
        baseline_priors,
        priors,
        prior_training_evidence,
        can_use_candidate_priors,
    } = validated;
    let baseline_validation = evaluate_split(
        &validation_cases,
        &baseline,
        &baseline_priors,
        &artifact.policy_version,
    );
    if !baseline_validation.estimable {
        return Err(LearningError::InsufficientCohort(
            "baseline policy is not estimable on validation split".into(),
        ));
    }

    // The frozen baseline is evaluated once with its own historical priors.
    // Evaluating those same scalar settings with newly fitted training priors
    // is a distinct candidate and can justify a prior-only policy update. With
    // no new judgments, candidates retain the frozen baseline's prior evidence.
    let mut candidates = Vec::new();
    if baseline.w_prior == 0.0 || can_use_candidate_priors {
        candidates.push(baseline.clone());
    }
    for cand in &artifact.candidate_policies {
        cand.validate()?;
        if !candidates.contains(cand) {
            candidates.push(cand.clone());
        }
    }
    if artifact.candidate_policies.is_empty() {
        for thresholds in baseline.threshold_grid() {
            for w_prior in [0.0, 0.25, 0.50] {
                if w_prior > 0.0 && !can_use_candidate_priors {
                    continue;
                }
                let p = ManagedRankingPolicy {
                    w_prior,
                    ..thresholds.clone()
                };
                if !candidates.contains(&p) {
                    candidates.push(p);
                }
            }
        }
    }

    let mut selected_policy = baseline.clone();
    let mut selected_validation = baseline_validation.clone();
    let mut selected_candidate_priors = false;
    let mut non_estimable_candidates = 0_usize;

    for cand in &candidates {
        let summary = evaluate_split(&validation_cases, cand, &priors, &artifact.policy_version);
        if !summary.estimable {
            non_estimable_candidates += 1;
            continue;
        }
        let better_loss = summary.mean_loss + 1e-12 < selected_validation.mean_loss;
        let tied_loss = (summary.mean_loss - selected_validation.mean_loss).abs() <= 1e-12;
        let fewer_failures =
            summary.operational_failures < selected_validation.operational_failures;
        if better_loss || (tied_loss && fewer_failures) {
            selected_policy = cand.clone();
            selected_validation = summary;
            selected_candidate_priors = true;
        }
    }

    let baseline_holdout = evaluate_split(
        &holdout_cases,
        &baseline,
        &baseline_priors,
        &artifact.policy_version,
    );
    let selected_holdout = evaluate_split(
        &holdout_cases,
        &selected_policy,
        if selected_candidate_priors {
            &priors
        } else {
            &baseline_priors
        },
        &artifact.policy_version,
    );
    if !baseline_holdout.estimable || !selected_holdout.estimable {
        return Err(LearningError::InsufficientCohort(
            "selected or baseline policy is not estimable on holdout split".into(),
        ));
    }

    let baseline_prior_snapshot = (baseline.w_prior > 0.0).then(|| baseline_priors.to_serialized());
    let prior_snapshot = if selected_candidate_priors || baseline.w_prior == 0.0 {
        (!priors.is_empty()).then(|| priors.to_serialized())
    } else {
        baseline_prior_snapshot.clone()
    };
    let prior_as_of_unix_ms = prior_snapshot
        .as_ref()
        .map_or(priors.as_of_unix_ms(), |snapshot| snapshot.as_of_unix_ms);
    let baseline_prior_digest = policy_prior_digest(&baseline, baseline_prior_snapshot.as_ref())?;
    let selected_prior_digest = policy_prior_digest(&selected_policy, prior_snapshot.as_ref())?;
    let changed_from_baseline =
        selected_policy != baseline || selected_prior_digest != baseline_prior_digest;
    let holdout_better = selected_holdout.mean_loss + 1e-12 < baseline_holdout.mean_loss
        || ((selected_holdout.mean_loss - baseline_holdout.mean_loss).abs() <= 1e-12
            && selected_holdout.operational_failures < baseline_holdout.operational_failures);
    let inference_established = artifact
        .inference_identity
        .as_ref()
        .is_some_and(CalibrationInferenceIdentity::is_complete);
    let promotable = changed_from_baseline && holdout_better && inference_established;
    let promotion_reason = if !changed_from_baseline {
        "baseline_retained_on_validation".to_owned()
    } else if !holdout_better {
        "held_out_benefit_not_demonstrated".to_owned()
    } else if !inference_established {
        "inference_identity_not_established".to_owned()
    } else {
        "held_out_loss_improved_over_baseline".to_owned()
    };

    let evaluation_digest = blake3::hash(bytes).to_hex().to_string();
    let revision_seed = format!("{}:{}", evaluation_digest, selected_policy.digest());
    let revision_id = format!(
        "pol-{}",
        &blake3::hash(revision_seed.as_bytes()).to_hex()[..16]
    );
    Ok(CalibrationReport {
        schema: CALIBRATION_SCHEMA.to_owned(),
        mode: "preview".to_owned(),
        applied: false,
        promotable,
        revision_id,
        evaluation_digest,
        inference_identity: artifact.inference_identity.clone(),
        inference_digest: artifact
            .inference_identity
            .as_ref()
            .map(CalibrationInferenceIdentity::digest),
        prior_as_of_unix_ms,
        prior_training_evidence,
        baseline_policy: baseline,
        baseline_prior_snapshot,
        selected_policy,
        baseline_prior_digest,
        selected_prior_digest,
        baseline_validation,
        selected_validation,
        baseline_holdout,
        selected_holdout,
        non_estimable_candidates,
        promotion_reason,
        prior_snapshot,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PolicyRevisionRecord {
    pub schema_version: u32,
    pub revision_id: String,
    pub evaluation_digest: String,
    /// The inference evidence under which this policy was promoted. Historical
    /// unbound receipts remain rollbackable but cannot authorize reapplication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_identity: Option<CalibrationInferenceIdentity>,
    pub previous_policy: ManagedRankingPolicy,
    pub applied_policy: ManagedRankingPolicy,
    pub expected_managed_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_prior_snapshot: Option<SerializedPriorSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_prior_snapshot: Option<SerializedPriorSnapshot>,
}

fn validate_revision_id(revision_id: &str) -> Result<(), LearningError> {
    if revision_id.trim().is_empty()
        || revision_id.len() > 128
        || revision_id.contains('/')
        || revision_id.contains('\\')
        || revision_id.contains("..")
    {
        return Err(LearningError::MalformedInput(
            "invalid policy revision identifier".into(),
        ));
    }
    Ok(())
}

fn canonical_prior_snapshot(
    raw: Option<&SerializedPriorSnapshot>,
) -> Result<Option<SerializedPriorSnapshot>, LearningError> {
    raw.map(|raw| PriorSnapshot::from_serialized(raw.clone()))
        .transpose()
        .map(|snapshot| {
            snapshot
                .filter(|snapshot| !snapshot.is_empty())
                .map(|snapshot| snapshot.to_serialized())
        })
}

/// Identity of the learned evidence that can affect a managed policy. The
/// validated map order and content-hash spelling are canonicalized first.
fn policy_prior_digest(
    policy: &ManagedRankingPolicy,
    raw: Option<&SerializedPriorSnapshot>,
) -> Result<Option<String>, LearningError> {
    if policy.w_prior == 0.0 {
        return Ok(None);
    }
    let Some(snapshot) = canonical_prior_snapshot(raw)? else {
        return Ok(None);
    };
    let bytes = serde_json::to_vec(&snapshot).map_err(|error| {
        LearningError::MalformedInput(format!("invalid prior snapshot: {error}"))
    })?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"sr.monitor.policy-prior.v1\0");
    hasher.update(&bytes);
    Ok(Some(hasher.finalize().to_hex().to_string()))
}

fn applied_revision_prior(
    record: &PolicyRevisionRecord,
) -> Result<Option<SerializedPriorSnapshot>, LearningError> {
    if record.applied_policy.w_prior == 0.0 {
        return Ok(None);
    }
    // Older apply code left the previous snapshot active when the report had
    // no snapshot. New exact-digest receipts record an intentional empty prior.
    let legacy = record.expected_managed_digest != record.applied_policy.digest()
        && record.expected_managed_digest == record.applied_policy.legacy_digest();
    let raw = if legacy && record.applied_prior_snapshot.is_none() {
        record.previous_prior_snapshot.as_ref()
    } else {
        record.applied_prior_snapshot.as_ref()
    };
    canonical_prior_snapshot(raw)
}

fn read_policy_revision(
    revision_id: &str,
    state_dir: &Path,
) -> Result<Option<PolicyRevisionRecord>, LearningError> {
    validate_revision_id(revision_id)?;
    let path = state_dir
        .join("policy-revisions")
        .join(format!("{revision_id}.json"));
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(LearningError::Storage(error.to_string())),
        Ok(_) => {}
    }
    let text = read_bounded_regular_file_string(&path, CONFIG_FILE_BYTES.max(), "policy revision")?;
    let value = strict_json(&text)
        .map_err(|_| LearningError::IncompatibleRevision("malformed revision JSON".into()))?;
    let record: PolicyRevisionRecord = serde_json::from_value(value).map_err(|error| {
        LearningError::IncompatibleRevision(format!("incompatible revision schema: {error}"))
    })?;
    if record.schema_version != POLICY_REVISION_SCHEMA_VERSION || record.revision_id != revision_id
    {
        return Err(LearningError::IncompatibleRevision(
            "policy revision schema or embedded identifier does not match".into(),
        ));
    }
    record.previous_policy.validate()?;
    record.applied_policy.validate()?;
    if let Some(identity) = &record.inference_identity {
        identity.validate()?;
        if !identity.is_complete() {
            return Err(LearningError::IncompatibleRevision(
                "recorded revision has incomplete inference evidence".into(),
            ));
        }
    }
    if record.applied_policy.digest() != record.expected_managed_digest
        && record.applied_policy.legacy_digest() != record.expected_managed_digest
    {
        return Err(LearningError::IncompatibleRevision(
            "recorded revision digest mismatch".into(),
        ));
    }
    // Both snapshots must be usable before any configuration replacement.
    canonical_prior_snapshot(record.previous_prior_snapshot.as_ref())?;
    canonical_prior_snapshot(record.applied_prior_snapshot.as_ref())?;
    Ok(Some(record))
}

/// Serialize cooperating apply/rollback operations for this configuration.
/// External editors do not participate; the final content check detects edits
/// seen before replacement, but rename is not filesystem compare-and-swap.
struct PolicyMutationLock {
    _flock: nix::fcntl::Flock<fs::File>,
}

impl PolicyMutationLock {
    fn acquire(config_path: &Path) -> Result<Self, LearningError> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let parent = config_path.parent().ok_or_else(|| {
            LearningError::Storage("configuration has no parent directory".into())
        })?;
        ensure_private_dir(parent)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC | nix::libc::O_NONBLOCK)
            .open(config_path.with_extension("toml.sr-policy-lock"))
            .map_err(|error| LearningError::Storage(format!("open policy lock: {error}")))?;
        let metadata = file
            .metadata()
            .map_err(|error| LearningError::Storage(error.to_string()))?;
        if !metadata.is_file()
            || metadata.uid() != nix::unistd::geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(LearningError::Storage(
                "policy lock must be an owner-only regular file".into(),
            ));
        }
        let flock = nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock)
            .map_err(|_| {
                LearningError::PolicyConflict(
                    "another policy apply or rollback is in progress".into(),
                )
            })?;
        Ok(Self { _flock: flock })
    }
}

fn publish_revision_file(path: &Path, bytes: &[u8]) -> Result<(), LearningError> {
    crate::storage::export_private_atomic(
        path,
        bytes,
        crate::storage::ExportConfig {
            max_bytes: CONFIG_FILE_BYTES.max(),
        },
    )
    .map_err(|error| match error {
        crate::storage::ExportError::TargetAlreadyExists(_) => LearningError::PolicyConflict(
            "policy revision or backup already exists; refusing to replace rollback history".into(),
        ),
        crate::storage::ExportError::Oversized { len, max } => {
            LearningError::OversizedInput { len, max }
        }
        error => LearningError::Storage(error.to_string()),
    })
}

fn publish_revision_backup(path: &Path, bytes: &[u8]) -> Result<(), LearningError> {
    match publish_revision_file(path, bytes) {
        Err(error @ LearningError::PolicyConflict(_)) => {
            // A previous attempt may have published only the backup. Reuse
            // identical bytes; never replace a different or non-regular file.
            let existing =
                read_bounded_regular_file_string(path, CONFIG_FILE_BYTES.max(), "policy backup")?;
            if existing.as_bytes() == bytes {
                Ok(())
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

fn replace_active_prior(
    state_dir: &Path,
    snapshot: Option<&SerializedPriorSnapshot>,
) -> Result<(), LearningError> {
    if let Some(raw) = snapshot {
        save_active_prior_snapshot(state_dir, &PriorSnapshot::from_serialized(raw.clone())?)
    } else if state_dir.join("prior_snapshot.json").exists() {
        save_active_prior_snapshot(state_dir, &PriorSnapshot::default())
    } else {
        Ok(())
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), LearningError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        if !path.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|e| LearningError::Storage(format!("create {}: {e}", path.display())))?;
        }
        let meta = fs::symlink_metadata(path)
            .map_err(|e| LearningError::Storage(format!("stat {}: {e}", path.display())))?;
        if meta.file_type().is_symlink()
            || !meta.is_dir()
            || meta.uid() != nix::unistd::geteuid().as_raw()
            || (meta.mode() & 0o077) != 0
        {
            return Err(LearningError::Storage(format!(
                "directory {} is not owner-only 0700",
                path.display()
            )));
        }
    }
    #[cfg(not(unix))]
    fs::create_dir_all(path).map_err(|e| LearningError::Storage(e.to_string()))?;
    Ok(())
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), LearningError> {
    let parent = path
        .parent()
        .ok_or_else(|| LearningError::Storage("missing parent directory".into()))?;
    ensure_private_dir(parent)?;
    let tmp = parent.join(format!(
        ".{}.sr-tmp-{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("policy"),
        std::process::id()
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| LearningError::Storage(format!("open temp {}: {e}", tmp.display())))?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| LearningError::Storage(format!("write temp {}: {e}", tmp.display())))?;
    }
    #[cfg(not(unix))]
    fs::write(&tmp, bytes).map_err(|e| LearningError::Storage(e.to_string()))?;
    fs::rename(&tmp, path)
        .map_err(|e| LearningError::Storage(format!("rename to {}: {e}", path.display())))?;
    Ok(())
}

pub fn save_active_prior_snapshot(
    state_dir: &Path,
    snapshot: &PriorSnapshot,
) -> Result<(), LearningError> {
    ensure_private_dir(state_dir)?;
    let path = state_dir.join("prior_snapshot.json");
    let bytes = serde_json::to_vec_pretty(&snapshot.to_serialized())
        .map_err(|e| LearningError::Storage(e.to_string()))?;
    write_private_atomic(&path, &bytes)
}

pub fn load_active_prior_snapshot(
    state_dir: &Path,
) -> Result<Option<PriorSnapshot>, LearningError> {
    let path = state_dir.join("prior_snapshot.json");
    if !path.exists() {
        return Ok(None);
    }
    let text = read_bounded_regular_file_string(&path, CONFIG_FILE_BYTES.max(), "prior snapshot")?;
    let val = strict_json(&text).map_err(|_| {
        LearningError::MalformedInput("corrupt or duplicate-key prior snapshot".into())
    })?;
    let raw: SerializedPriorSnapshot = serde_json::from_value(val).map_err(|e| {
        LearningError::MalformedInput(format!("invalid prior snapshot schema: {e}"))
    })?;
    let snap = PriorSnapshot::from_serialized(raw)?;
    if snap.is_empty() {
        Ok(None)
    } else {
        Ok(Some(snap))
    }
}

fn read_bounded_regular_file_string(
    path: &Path,
    max_bytes: usize,
    what: &str,
) -> Result<String, LearningError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| LearningError::Storage(format!("stat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(LearningError::Storage(format!(
            "trusted {what} path must be a regular file"
        )));
    }
    let file = fs::File::open(path)
        .map_err(|e| LearningError::Storage(format!("open {}: {e}", path.display())))?;
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| LearningError::Storage(format!("read {}: {e}", path.display())))?;
    if bytes.len() > max_bytes {
        return Err(LearningError::OversizedInput {
            len: bytes.len(),
            max: max_bytes,
        });
    }
    String::from_utf8(bytes)
        .map_err(|_| LearningError::MalformedInput(format!("{what} is not valid UTF-8")))
}

fn check_toml_depth(
    value: &toml::Value,
    depth: usize,
    max_depth: usize,
) -> Result<(), LearningError> {
    if depth > max_depth {
        return Err(LearningError::MalformedInput(format!(
            "config.toml exceeds maximum nesting depth {max_depth}"
        )));
    }
    match value {
        toml::Value::Table(table) => {
            for child in table.values() {
                check_toml_depth(child, depth + 1, max_depth)?;
            }
        }
        toml::Value::Array(items) => {
            for child in items {
                check_toml_depth(child, depth + 1, max_depth)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn toml_as_f64(value: &toml::Value) -> Option<f64> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|v| v as f64))
}

/// Extract the currently configured managed `[ranking]` policy from a TOML
/// table (falling back to `ManagedRankingPolicy::BASELINE` for omitted keys).
pub fn read_managed_policy_from_toml(
    config_path: &Path,
) -> Result<(toml::Table, ManagedRankingPolicy), LearningError> {
    parse_managed_policy_from_toml(&read_configuration_text(config_path)?)
}

fn read_configuration_text(config_path: &Path) -> Result<String, LearningError> {
    match fs::symlink_metadata(config_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(LearningError::Storage(error.to_string())),
        Ok(_) => {
            read_bounded_regular_file_string(config_path, CONFIG_FILE_BYTES.max(), "configuration")
        }
    }
}

fn parse_managed_policy_from_toml(
    text: &str,
) -> Result<(toml::Table, ManagedRankingPolicy), LearningError> {
    let root: toml::Table = toml::from_str(text)
        .map_err(|e| LearningError::MalformedInput(format!("invalid config.toml: {e}")))?;
    for child in root.values() {
        check_toml_depth(child, 1, CONFIG_FILE_DEPTH.max())?;
    }

    let mut policy = ManagedRankingPolicy::BASELINE;
    if let Some(ranking) = root.get("ranking") {
        let ranking = ranking.as_table().ok_or_else(|| {
            LearningError::MalformedInput("[ranking] in config.toml is not a table".into())
        })?;
        if let Some(v) = ranking
            .get("gate")
            .or_else(|| ranking.get("gate_threshold"))
            .and_then(toml_as_f64)
        {
            policy.gate_threshold = v;
        }
        if let Some(v) = ranking
            .get("fits")
            .or_else(|| ranking.get("fit_threshold"))
            .and_then(toml_as_f64)
        {
            policy.fit_threshold = v;
        }
        if let Some(v) = ranking.get("w_fit").and_then(toml_as_f64) {
            policy.w_fit = v;
        }
        if let Some(v) = ranking.get("w_prior").and_then(toml_as_f64) {
            policy.w_prior = v;
        }
        if let Some(v) = ranking.get("w_phase").and_then(toml_as_f64) {
            policy.w_phase = v;
        }
        if let Some(v) = ranking
            .get("top")
            .or_else(|| ranking.get("top_k"))
            .and_then(toml::Value::as_integer)
        {
            policy.top_k = u32::try_from(v)
                .map_err(|_| LearningError::MalformedInput("invalid top in config.toml".into()))?;
        }
        if let Some(v) = ranking
            .get("shortlist")
            .or_else(|| ranking.get("shortlist_m"))
            .and_then(toml::Value::as_integer)
        {
            policy.shortlist_m = u32::try_from(v).map_err(|_| {
                LearningError::MalformedInput("invalid shortlist in config.toml".into())
            })?;
        }
    }
    policy.validate()?;
    Ok((root, policy))
}

fn write_managed_policy_to_toml(
    config_path: &Path,
    mut root: toml::Table,
    policy: &ManagedRankingPolicy,
    expected_base_digest: Option<&crate::identity::ContentHash>,
) -> Result<(), LearningError> {
    policy.validate()?;
    let current_bytes = read_configuration_text(config_path)?.into_bytes();
    let current_digest = crate::identity::ContentHash::from_bytes(&current_bytes);
    if let Some(expected) = expected_base_digest
        && &current_digest != expected
    {
        return Err(LearningError::PolicyConflict(
            "config.toml changed on disk before managed policy replacement".into(),
        ));
    }
    let mutation_changes = vec![
        (
            "ranking.gate".to_owned(),
            crate::config::RawValue::Float(policy.gate_threshold),
        ),
        (
            "ranking.fits".to_owned(),
            crate::config::RawValue::Float(policy.fit_threshold),
        ),
        (
            "ranking.w_fit".to_owned(),
            crate::config::RawValue::Float(policy.w_fit),
        ),
        (
            "ranking.w_prior".to_owned(),
            crate::config::RawValue::Float(policy.w_prior),
        ),
        (
            "ranking.w_phase".to_owned(),
            crate::config::RawValue::Float(policy.w_phase),
        ),
    ];
    crate::config::ManagedPolicyMutation::new(current_digest, mutation_changes).map_err(|e| {
        LearningError::MalformedInput(format!("managed policy mutation rejected: {e}"))
    })?;

    let ranking_entry = root
        .entry("ranking")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let Some(ranking) = ranking_entry.as_table_mut() else {
        return Err(LearningError::MalformedInput(
            "[ranking] in config.toml is not a table".into(),
        ));
    };
    // Strip legacy non-registry names so the resulting file strictly satisfies KEY_SPECS.
    ranking.remove("gate_threshold");
    ranking.remove("fit_threshold");
    ranking.remove("top_k");
    ranking.remove("shortlist_m");

    ranking.insert("gate".into(), toml::Value::Float(policy.gate_threshold));
    ranking.insert("fits".into(), toml::Value::Float(policy.fit_threshold));
    ranking.insert("w_fit".into(), toml::Value::Float(policy.w_fit));
    ranking.insert("w_prior".into(), toml::Value::Float(policy.w_prior));
    ranking.insert("w_phase".into(), toml::Value::Float(policy.w_phase));
    ranking.insert("top".into(), toml::Value::Integer(i64::from(policy.top_k)));
    ranking.insert(
        "shortlist".into(),
        toml::Value::Integer(i64::from(policy.shortlist_m)),
    );
    let rendered = toml::to_string(&root)
        .map_err(|e| LearningError::Storage(format!("serialize config.toml: {e}")))?;
    write_private_atomic(config_path, rendered.as_bytes())
}

/// Resolve only the routing fields represented in calibration evidence. The
/// normal configuration resolver supplies provider-specific defaults, enforces
/// types and model constraints, and applies the frozen environment precedence.
/// Credentials, network consent, and unrelated configuration are not read here.
fn require_active_inference(
    root: &toml::Table,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    identity: &CalibrationInferenceIdentity,
) -> Result<(), LearningError> {
    use crate::config::{ConfigSources, RawValue, ResolvedConfig};

    let invalid = || {
        LearningError::PolicyConflict(
            "active provider configuration is invalid; policy promotion requires a valid provider and requested model".into(),
        )
    };
    let mut sources = ConfigSources {
        environment,
        ..ConfigSources::default()
    };
    if let Some(provider) = root.get("provider") {
        let provider = provider.as_table().ok_or_else(invalid)?;
        if provider.is_empty()
            || provider
                .keys()
                .any(|key| !matches!(key.as_str(), "kind" | "model"))
        {
            return Err(invalid());
        }
        for (key, value) in provider {
            let value = value.as_str().ok_or_else(invalid)?;
            sources.trusted_user.push((
                format!("provider.{key}"),
                RawValue::String(value.to_owned()),
            ));
        }
    }
    let active = ResolvedConfig::resolve(sources, 0).map_err(|_| invalid())?;
    if active.effective().provider().as_str() != identity.provider
        || active.effective().active_model() != identity.requested_model
    {
        return Err(LearningError::PolicyConflict(
            "active inference provider or requested model differs from the evaluated inference identity; collect compatible evidence before applying this policy".into(),
        ));
    }
    Ok(())
}

pub fn apply_calibrated_policy(
    report: CalibrationReport,
    config_path: &Path,
    state_dir: &Path,
) -> Result<CalibrationReport, LearningError> {
    apply_calibrated_policy_with_context(
        report,
        config_path,
        state_dir,
        &CalibrationApplyContext::from_process(),
    )
}

/// Apply to trusted user configuration only after proving the selected policy
/// will survive the captured project and environment precedence.
pub(crate) fn apply_calibrated_policy_with_context(
    mut report: CalibrationReport,
    config_path: &Path,
    state_dir: &Path,
    context: &CalibrationApplyContext,
) -> Result<CalibrationReport, LearningError> {
    if !report.promotable {
        return Err(LearningError::NotPromotable(report.promotion_reason));
    }
    validate_revision_id(&report.revision_id)?;
    report.baseline_policy.validate()?;
    report.selected_policy.validate()?;
    let inference_identity = report.inference_identity.as_ref().ok_or_else(|| {
        LearningError::NotPromotable(
            "inference identity is missing; preview remains available, but promotion requires observed provider and model evidence".into(),
        )
    })?;
    inference_identity.validate()?;
    if !inference_identity.is_complete() {
        return Err(LearningError::NotPromotable(
            "inference identity is incomplete; promotion requires observed wide and rerank model identifiers".into(),
        ));
    }
    // Recompute from the actual supplied binding, as with learned-prior
    // digests below. A report's display digest cannot hide changed evidence.
    report.inference_digest = report
        .inference_identity
        .as_ref()
        .map(CalibrationInferenceIdentity::digest);
    if report.baseline_policy.w_prior > 0.0 && report.baseline_prior_snapshot.is_none() {
        return Err(LearningError::InsufficientCohort(
            "applying a learned baseline requires its frozen prior snapshot".into(),
        ));
    }
    report.baseline_prior_digest = policy_prior_digest(
        &report.baseline_policy,
        report.baseline_prior_snapshot.as_ref(),
    )?;
    report.selected_prior_digest =
        policy_prior_digest(&report.selected_policy, report.prior_snapshot.as_ref())?;
    let captured_prior = canonical_prior_snapshot(report.prior_snapshot.as_ref())?;
    let applied_prior_snapshot = if report.selected_policy.w_prior > 0.0 {
        captured_prior
    } else {
        None
    };
    let _lock = PolicyMutationLock::acquire(config_path)?;
    // Check if an active sequential monitor has alarmed or been invalidated.
    let monitor_path = state_dir.join("monitor_state.json");
    // Serialize this check and policy publication with monitor updates. A
    // successful monitor apply cannot be overwritten or missed by promotion.
    let _monitor_lock = PolicyMutationLock::acquire(&monitor_path)?;
    if let Some(state) = read_optional_monitor_state(&monitor_path)? {
        state.require_promotion_compatible(&report)?;
    }

    let base_text = read_configuration_text(config_path)?;
    let base_digest = crate::identity::ContentHash::from_bytes(base_text.as_bytes());
    let (root_table, current_policy) = parse_managed_policy_from_toml(&base_text)?;
    require_active_inference(
        &root_table,
        context.routing_environment(),
        inference_identity,
    )?;
    context.require_project_unchanged()?;
    context.require_selected(&report.selected_policy)?;
    let effective_current_policy = context.effective_policy(&current_policy)?;
    let current_prior_snapshot =
        load_active_prior_snapshot(state_dir)?.map(|snap| snap.to_serialized());
    if let Some(record) = read_policy_revision(&report.revision_id, state_dir)? {
        if record.inference_identity.as_ref() != Some(inference_identity) {
            return Err(LearningError::PolicyConflict(
                "recorded revision has missing or different inference evidence; it remains available for rollback but cannot authorize this policy reapplication".into(),
            ));
        }
        let recorded_applied_prior = applied_revision_prior(&record)?;
        let previous_prior = canonical_prior_snapshot(record.previous_prior_snapshot.as_ref())?;
        if record.evaluation_digest != report.evaluation_digest
            || record.applied_policy != report.selected_policy
            || recorded_applied_prior != applied_prior_snapshot
        {
            return Err(LearningError::PolicyConflict(
                "revision identifier already records different policy or prior evidence".into(),
            ));
        }
        if effective_current_policy != report.baseline_policy
            && effective_current_policy != report.selected_policy
        {
            return Err(LearningError::PolicyConflict(
                "active effective policy differs from this revision's evaluated baseline and selected policy; current overrides cannot authorize its recovery".into(),
            ));
        }
        if current_policy == record.applied_policy
            && current_prior_snapshot == recorded_applied_prior
        {
            context.require_project_unchanged()?;
            report.mode = "applied".to_owned();
            report.applied = true;
            return Ok(report);
        }
        // An interrupted apply/rollback may leave either exact recorded
        // endpoint in each file. Resume only those known states, retaining
        // the original receipt and backup; never adopt a third-party change.
        if (current_policy != record.previous_policy && current_policy != record.applied_policy)
            || (current_prior_snapshot != previous_prior
                && current_prior_snapshot != recorded_applied_prior)
        {
            return Err(LearningError::PolicyConflict(
                "active policy or priors differ from this revision's recorded states".into(),
            ));
        }
    } else {
        // A calibration only establishes improvement over the policy it
        // evaluated. Do not replace a different active policy on that claim.
        // Existing receipts above still permit their exact retry/recovery states.
        context.require_baseline(&current_policy, &report.baseline_policy)?;
        if policy_prior_digest(&effective_current_policy, current_prior_snapshot.as_ref())?
            != report.baseline_prior_digest
        {
            return Err(LearningError::PolicyConflict(
                "active learned priors differ from the evaluated baseline; reevaluate the frozen active policy and priors before applying".into(),
            ));
        }
        let record = PolicyRevisionRecord {
            schema_version: POLICY_REVISION_SCHEMA_VERSION,
            revision_id: report.revision_id.clone(),
            evaluation_digest: report.evaluation_digest.clone(),
            inference_identity: Some(inference_identity.clone()),
            previous_policy: current_policy,
            applied_policy: report.selected_policy.clone(),
            expected_managed_digest: report.selected_policy.digest(),
            previous_prior_snapshot: current_prior_snapshot,
            applied_prior_snapshot: applied_prior_snapshot.clone(),
        };
        let rev_bytes = serde_json::to_vec_pretty(&record)
            .map_err(|e| LearningError::Storage(e.to_string()))?;
        if rev_bytes.len() > CONFIG_FILE_BYTES.max() {
            return Err(LearningError::OversizedInput {
                len: rev_bytes.len(),
                max: CONFIG_FILE_BYTES.max(),
            });
        }
        let revisions_dir = state_dir.join("policy-revisions");
        context.require_project_unchanged()?;
        ensure_private_dir(state_dir)?;
        ensure_private_dir(&revisions_dir)?;
        publish_revision_backup(
            &revisions_dir.join(format!("{}.bak.toml", report.revision_id)),
            base_text.as_bytes(),
        )?;
        publish_revision_file(
            &revisions_dir.join(format!("{}.json", report.revision_id)),
            &rev_bytes,
        )?;
    }

    // Check configuration conflicts before changing active priors. These are
    // separate file replacements, not a cross-file atomic transaction. The
    // immutable receipt permits retry or rollback of their known endpoints.
    context.require_project_unchanged()?;
    write_managed_policy_to_toml(
        config_path,
        root_table,
        &report.selected_policy,
        Some(&base_digest),
    )?;
    replace_active_prior(state_dir, applied_prior_snapshot.as_ref())?;
    report.mode = "applied".to_owned();
    report.applied = true;
    Ok(report)
}

/// Read-only managed-configuration compatibility, separate from statistical
/// promotion and monitor/prior checks. Exact recorded retries may be selected.
pub(crate) fn preview_calibration_configuration(
    report: &CalibrationReport,
    config_path: &Path,
    state_dir: &Path,
    context: &CalibrationApplyContext,
) -> Result<(), LearningError> {
    let (root, user) = read_managed_policy_from_toml(config_path)?;
    context.require_project_unchanged()?;
    context.require_selected(&report.selected_policy)?;
    if let Some(identity) = &report.inference_identity {
        require_active_inference(&root, context.routing_environment(), identity)?;
    }
    if let Some(record) = read_policy_revision(&report.revision_id, state_dir)?
        && record.evaluation_digest == report.evaluation_digest
        && record.applied_policy == report.selected_policy
        && record.inference_identity == report.inference_identity
        && user == record.applied_policy
    {
        return Ok(());
    }
    context.require_baseline(&user, &report.baseline_policy)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PolicyRollbackReport {
    pub schema: String,
    pub mode: String,
    pub applied: bool,
    pub revision_id: String,
    pub current_policy: ManagedRankingPolicy,
    pub restored_policy: ManagedRankingPolicy,
    #[serde(default)]
    pub managed_scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_effective_policy: Option<ManagedRankingPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_effective_policy: Option<ManagedRankingPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_configuration_error: Option<String>,
    pub preserved_unrelated_sections: Vec<String>,
}

pub fn rollback_managed_policy(
    revision_id: &str,
    apply: bool,
    config_path: &Path,
    state_dir: &Path,
) -> Result<PolicyRollbackReport, LearningError> {
    rollback_managed_policy_with_context(
        revision_id,
        apply,
        config_path,
        state_dir,
        &CalibrationApplyContext::from_process(),
    )
}

pub(crate) fn rollback_managed_policy_with_context(
    revision_id: &str,
    apply: bool,
    config_path: &Path,
    state_dir: &Path,
    context: &CalibrationApplyContext,
) -> Result<PolicyRollbackReport, LearningError> {
    validate_revision_id(revision_id)?;
    // Preview remains read-only, including when no lock file exists yet.
    let _lock = apply
        .then(|| PolicyMutationLock::acquire(config_path))
        .transpose()?;
    let record = read_policy_revision(revision_id, state_dir)?.ok_or_else(|| {
        LearningError::IncompatibleRevision(format!("policy revision {revision_id} does not exist"))
    })?;
    let previous_prior = canonical_prior_snapshot(record.previous_prior_snapshot.as_ref())?;
    let applied_prior = applied_revision_prior(&record)?;
    let current_prior = load_active_prior_snapshot(state_dir)?.map(|snap| snap.to_serialized());
    let base_text = read_configuration_text(config_path)?;
    let base_digest = crate::identity::ContentHash::from_bytes(base_text.as_bytes());
    let (root_table, current_policy) = parse_managed_policy_from_toml(&base_text)?;
    let applied_policy_matches = current_policy == record.applied_policy;
    let interrupted_rollback = current_policy == record.previous_policy
        && current_prior == applied_prior
        && current_prior != previous_prior;
    if (!applied_policy_matches && !interrupted_rollback)
        || (current_prior != applied_prior && current_prior != previous_prior)
    {
        return Err(LearningError::PolicyConflict(
            "current policy or priors do not match this revision's exact applied or recoverable states; refusing conflicting rollback"
                .into(),
        ));
    }

    let preserved_unrelated_sections: Vec<String> = root_table
        .keys()
        .filter(|k| k.as_str() != "ranking")
        .cloned()
        .collect();

    // Restore the recorded user values and priors. Current overrides remain
    // under their owners' control and can produce a different effective policy.
    // Invalid overrides do not prevent recovery of the original user values.
    context.require_project_unchanged()?;
    let current_effective_policy = context.effective_policy(&current_policy).ok();
    let (restored_effective_policy, effective_configuration_error) =
        match context.effective_policy(&record.previous_policy) {
            Ok(policy) => (Some(policy), None),
            Err(error) => (None, Some(error.to_string())),
        };

    if apply {
        context.require_project_unchanged()?;
        write_managed_policy_to_toml(
            config_path,
            root_table,
            &record.previous_policy,
            Some(&base_digest),
        )?;
        replace_active_prior(state_dir, previous_prior.as_ref())?;
    }

    Ok(PolicyRollbackReport {
        schema: CALIBRATION_SCHEMA.to_owned(),
        mode: if apply {
            "rollback-applied".to_owned()
        } else {
            "rollback-preview".to_owned()
        },
        applied: apply,
        revision_id: revision_id.to_owned(),
        current_policy,
        restored_policy: record.previous_policy,
        managed_scope: "trusted_user".to_owned(),
        current_effective_policy,
        restored_effective_policy,
        effective_configuration_error,
        preserved_unrelated_sections,
    })
}

// =============================================================================
// 3. Composite-Risk Supermartingale & Nonrefundable Alpha (sr-roadmap-l1i.9.5..9.7)
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CompositeRiskAccumulator {
    pub tau: f64,
    pub alpha_monitor: f64,
    pub log_e: [f64; 3],
    pub judged_harm_units: usize,
    pub unresolved_units: usize,
    pub unflagged_units: usize,
    pub alarm_triggered: bool,
}

impl CompositeRiskAccumulator {
    pub fn new(alpha_monitor: f64) -> Result<Self, LearningError> {
        Self::with_tau(DEFAULT_MONITOR_TAU, alpha_monitor)
    }

    pub fn with_tau(tau: f64, alpha_monitor: f64) -> Result<Self, LearningError> {
        if !(0.0..MONITOR_ALTERNATIVES[0]).contains(&tau) || !tau.is_finite() || tau == 0.0 {
            return Err(LearningError::MonitorInvalid(
                "tau must be finite and strictly between 0 and the smallest alternative (0.05)"
                    .into(),
            ));
        }
        if !(0.0..1.0).contains(&alpha_monitor)
            || !alpha_monitor.is_finite()
            || alpha_monitor == 0.0
            || !alpha_monitor.recip().is_finite()
        {
            return Err(LearningError::MonitorInvalid(
                "alpha_monitor must be finite in (0, 1)".into(),
            ));
        }
        Ok(Self {
            tau,
            alpha_monitor,
            log_e: [0.0; 3],
            judged_harm_units: 0,
            unresolved_units: 0,
            unflagged_units: 0,
            alarm_triggered: false,
        })
    }

    pub fn threshold(&self) -> f64 {
        1.0 / self.alpha_monitor
    }

    pub fn component_e_values(&self) -> [f64; 3] {
        [
            self.log_e[0].exp(),
            self.log_e[1].exp(),
            self.log_e[2].exp(),
        ]
    }

    pub fn mixture_e_value(&self) -> f64 {
        let lse = logsumexp(&self.log_e);
        // The log accumulator retains the evidence even after the displayable
        // e-value saturates. Never persist infinity as JSON null after an alarm.
        (lse - (3.0_f64).ln()).exp().min(f64::MAX)
    }

    /// Observe one prospectively ordered composite unit:
    /// `X_t = 1` when `judged_harm || unresolved`, `X_t = 0` otherwise.
    pub fn observe_unit(&mut self, judged_harm: bool, unresolved: bool) -> f64 {
        let flagged = judged_harm || unresolved;
        if judged_harm {
            self.judged_harm_units += 1;
        } else if unresolved {
            self.unresolved_units += 1;
        } else {
            self.unflagged_units += 1;
        }
        for (idx, &q) in MONITOR_ALTERNATIVES.iter().enumerate() {
            let step = if flagged {
                (q / self.tau).ln()
            } else {
                ((1.0 - q) / (1.0 - self.tau)).ln()
            };
            self.log_e[idx] += step;
        }
        let e_val = self.mixture_e_value();
        if e_val >= self.threshold() {
            self.alarm_triggered = true;
        }
        e_val
    }
}

/// Exhaustively enumerate all `2^horizon` Bernoulli paths under the boundary
/// conditional null `P(X_t = 1) = tau` and compute the exact probability of
/// ever crossing `1 / alpha_monitor` at any step `1 <= t <= horizon`.
///
/// By Ville's inequality for nonnegative supermartingales starting at 1, this
/// crossing probability is guaranteed to be `<= alpha_monitor`.
pub fn verify_supermartingale_ville_bound(
    horizon: usize,
    tau: f64,
    alpha_monitor: f64,
) -> Result<(f64, bool), LearningError> {
    if horizon == 0 || horizon > 20 {
        return Err(LearningError::MonitorInvalid(
            "exhaustive Bernoulli path horizon must be in 1..=20".into(),
        ));
    }
    let mut crossing_probability = 0.0_f64;
    let total_paths = 1_u64 << horizon;
    for mask in 0..total_paths {
        let mut acc = CompositeRiskAccumulator::with_tau(tau, alpha_monitor)?;
        let mut path_prob = 1.0_f64;
        let mut crossed = false;
        for step in 0..horizon {
            let x_t = ((mask >> step) & 1) == 1;
            path_prob *= if x_t { tau } else { 1.0 - tau };
            acc.observe_unit(x_t, false);
            if acc.alarm_triggered {
                crossed = true;
            }
        }
        if crossed {
            crossing_probability += path_prob;
        }
    }
    Ok((crossing_probability, crossing_probability <= alpha_monitor))
}

/// Frozen declarations for one prospective monitoring cohort. These identify
/// the experiment; they do not authenticate labels, randomization, or execution.
/// Copy the two managed policies from the corresponding calibration report.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MonitorCohort {
    pub endpoint: String,
    pub unit_definition: String,
    pub rubric_id: String,
    pub baseline_id: String,
    pub baseline_policy: ManagedRankingPolicy,
    pub policy: ManagedRankingPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_prior_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_prior_digest: Option<String>,
    pub policy_version: String,
    pub model_id: String,
    /// Explicit inference binding, separate from the experiment's opaque
    /// model_id label. Missing historical bindings remain unestablished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_identity: Option<CalibrationInferenceIdentity>,
    pub population_id: String,
    pub schedule_id: String,
    pub adjudication_policy_id: String,
}

impl MonitorCohort {
    pub fn validate(&self) -> Result<(), LearningError> {
        if self.endpoint != MONITOR_ENDPOINT || self.unit_definition != MONITOR_UNIT_DEFINITION {
            return Err(LearningError::MonitorInvalid(
                "monitor cohort requires the new-harm-or-unresolved endpoint and prospective controlled task-family pairs".into(),
            ));
        }
        for (field, value) in [
            ("rubric_id", &self.rubric_id),
            ("baseline_id", &self.baseline_id),
            ("policy_version", &self.policy_version),
            ("model_id", &self.model_id),
            ("population_id", &self.population_id),
            ("schedule_id", &self.schedule_id),
            ("adjudication_policy_id", &self.adjudication_policy_id),
        ] {
            if value.is_empty()
                || value.trim() != value.as_str()
                || value.len() > 256
                || value.chars().any(char::is_control)
            {
                return Err(LearningError::MonitorInvalid(format!(
                    "monitor cohort {field} must be a trimmed, control-free identifier of 1 to 256 bytes"
                )));
            }
        }
        self.baseline_policy.validate()?;
        self.policy.validate()?;
        if let Some(identity) = &self.inference_identity {
            identity.validate()?;
        }
        for (policy, digest) in [
            (&self.baseline_policy, &self.baseline_prior_digest),
            (&self.policy, &self.policy_prior_digest),
        ] {
            if let Some(digest) = digest
                && (policy.w_prior == 0.0
                    || crate::identity::ContentHash::parse(digest.clone()).is_err())
            {
                return Err(LearningError::MonitorInvalid(
                    "a monitor prior digest must be a canonical BLAKE3 digest for a policy with nonzero prior weight".into(),
                ));
            }
        }
        Ok(())
    }

    /// Canonical, length-framed identity; policy digests canonicalize signed zero.
    pub fn digest(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"sr.monitor.cohort.v1\0");
        let baseline = self.baseline_policy.digest();
        let policy = self.policy.digest();
        for field in [
            self.endpoint.as_str(),
            self.unit_definition.as_str(),
            self.rubric_id.as_str(),
            self.baseline_id.as_str(),
            baseline.as_str(),
            policy.as_str(),
            self.baseline_prior_digest.as_deref().unwrap_or(""),
            self.policy_prior_digest.as_deref().unwrap_or(""),
            self.policy_version.as_str(),
            self.model_id.as_str(),
            self.population_id.as_str(),
            self.schedule_id.as_str(),
            self.adjudication_policy_id.as_str(),
        ] {
            hasher.update(&(field.len() as u64).to_le_bytes());
            hasher.update(field.as_bytes());
        }
        if let Some(identity) = &self.inference_identity {
            // Preserve the identity of existing unbound histories exactly.
            // A newly declared binding adds a distinct, length-framed field.
            let digest = identity.digest();
            hasher.update(&(digest.len() as u64).to_le_bytes());
            hasher.update(digest.as_bytes());
        }
        hasher.finalize().to_hex().to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FinalizedMonitorUnit {
    pub unit_id: String,
    pub label_revision: u64,
    pub judged_harm: bool,
    pub unresolved: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HistoricalEpochTrace {
    pub epoch_id: u64,
    pub allocated_alpha: f64,
    pub status: String,
    pub final_e_value: f64,
    pub alarm_triggered: bool,
    pub judged_harm_units: usize,
    pub unresolved_units: usize,
    pub unflagged_units: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort: Option<MonitorCohort>,
}

/// Retain the prospective definitions and every accepted label revision. The
/// materialized state is checked by replaying this history before it is trusted.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
pub enum MonitorOperation {
    Initialize {
        alpha_total: f64,
        first_epoch_alpha: f64,
        prespecified_order: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cohort: Option<MonitorCohort>,
    },
    Finalize {
        unit: FinalizedMonitorUnit,
    },
    Restart {
        new_alpha: f64,
        prespecified_order: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cohort: Option<MonitorCohort>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MonitorLedgerState {
    pub schema: String,
    pub status: String,
    pub current_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort: Option<MonitorCohort>,
    pub alpha_total: f64,
    pub alpha_spent: f64,
    pub current_epoch_alpha: f64,
    pub tau: f64,
    pub log_e: [f64; 3],
    pub e_value: f64,
    pub threshold: f64,
    pub alarm_triggered: bool,
    pub judged_harm_units: usize,
    pub unresolved_units: usize,
    pub unflagged_units: usize,
    pub prespecified_order: Vec<String>,
    pub next_order_index: usize,
    /// Latest labels from all epochs; restarting never discards their identity.
    pub finalized_units: BTreeMap<String, FinalizedMonitorUnit>,
    pub historical_epochs: Vec<HistoricalEpochTrace>,
    /// Includes unfinalized families from prior prospective orders.
    #[serde(default)]
    pub retired_unit_ids: BTreeSet<String>,
    /// Older files without history deserialize but fail validation as unmonitored.
    #[serde(default)]
    pub history: Vec<MonitorOperation>,
    pub interpretation_notice: String,
    pub recommended_action: String,
}

fn validate_monitor_unit_id(id: &str) -> Result<(), LearningError> {
    if id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        return Err(LearningError::MonitorInvalid(
            "monitor unit IDs must be nonempty, control-free, and at most 256 bytes".into(),
        ));
    }
    Ok(())
}

fn validate_monitor_order(order: &[String]) -> Result<(), LearningError> {
    if order.is_empty() || order.len() > EVALUATION_CASE_RECORDS.max() {
        return Err(LearningError::MonitorInvalid(
            "prespecified_order must contain 1 to 10000 unique unit IDs".into(),
        ));
    }
    let mut unique = BTreeSet::new();
    for id in order {
        validate_monitor_unit_id(id)?;
        if !unique.insert(id) {
            return Err(LearningError::MonitorInvalid(
                "prespecified_order contains duplicate unit IDs".into(),
            ));
        }
    }
    Ok(())
}

impl MonitorLedgerState {
    /// Legacy unbound arithmetic remains replayable for descriptive audit. It
    /// cannot establish a monitoring cohort or permit a new policy promotion.
    pub fn initialize(
        alpha_total: f64,
        first_epoch_alpha: f64,
        prespecified_order: Vec<String>,
    ) -> Result<Self, LearningError> {
        Self::initialize_inner(alpha_total, first_epoch_alpha, prespecified_order, None)
    }

    pub fn initialize_for_cohort(
        alpha_total: f64,
        first_epoch_alpha: f64,
        prespecified_order: Vec<String>,
        cohort: MonitorCohort,
    ) -> Result<Self, LearningError> {
        Self::initialize_inner(
            alpha_total,
            first_epoch_alpha,
            prespecified_order,
            Some(cohort),
        )
    }

    fn initialize_inner(
        alpha_total: f64,
        first_epoch_alpha: f64,
        prespecified_order: Vec<String>,
        cohort: Option<MonitorCohort>,
    ) -> Result<Self, LearningError> {
        if let Some(cohort) = &cohort {
            cohort.validate()?;
        }
        if !(0.0..1.0).contains(&alpha_total) || !alpha_total.is_finite() || alpha_total == 0.0 {
            return Err(LearningError::MonitorInvalid(
                "alpha_total must be finite in (0, 1)".into(),
            ));
        }
        if first_epoch_alpha <= 0.0
            || !first_epoch_alpha.is_finite()
            || !first_epoch_alpha.recip().is_finite()
            || first_epoch_alpha > alpha_total
        {
            return Err(LearningError::AlphaBudgetExhausted {
                requested: format!("{first_epoch_alpha:.6}"),
                remaining: format!("{alpha_total:.6}"),
            });
        }
        validate_monitor_order(&prespecified_order)?;
        let history = vec![MonitorOperation::Initialize {
            alpha_total,
            first_epoch_alpha,
            prespecified_order: prespecified_order.clone(),
            cohort: cohort.clone(),
        }];
        Ok(Self {
            schema: if cohort.is_some() { BOUND_MONITOR_SCHEMA } else { MONITOR_SCHEMA }.to_owned(),
            status: "active".to_owned(),
            current_epoch: 1,
            cohort,
            alpha_total,
            alpha_spent: first_epoch_alpha,
            current_epoch_alpha: first_epoch_alpha,
            tau: DEFAULT_MONITOR_TAU,
            log_e: [0.0; 3],
            e_value: 1.0,
            threshold: 1.0 / first_epoch_alpha,
            alarm_triggered: false,
            judged_harm_units: 0,
            unresolved_units: 0,
            unflagged_units: 0,
            prespecified_order,
            next_order_index: 0,
            finalized_units: BTreeMap::new(),
            historical_epochs: Vec::new(),
            retired_unit_ids: BTreeSet::new(),
            history,
            interpretation_notice:
                "E_t is a composite-risk supermartingale e-value, not a posterior probability; absence of alarm is not certification that risk <= tau."
                    .to_owned(),
            recommended_action: "none".to_owned(),
        })
    }

    pub fn remaining_alpha(&self) -> f64 {
        (self.alpha_total - self.alpha_spent).max(0.0)
    }

    pub fn blocks_promotion(&self) -> bool {
        self.inference_status() != "active"
    }

    pub fn inference_status(&self) -> &str {
        if self.cohort.is_none() {
            "unmonitored"
        } else if self.status == "invalidated" {
            "invalidated"
        } else if self.has_retained_alarm() {
            "alarmed"
        } else if !self
            .cohort
            .as_ref()
            .and_then(|cohort| cohort.inference_identity.as_ref())
            .is_some_and(CalibrationInferenceIdentity::is_complete)
        {
            "unmonitored"
        } else if self.status == "active" {
            "active"
        } else {
            "unmonitored"
        }
    }

    fn has_retained_alarm(&self) -> bool {
        self.alarm_triggered
            || self
                .historical_epochs
                .iter()
                .any(|epoch| epoch.alarm_triggered)
    }

    fn require_promotion_compatible(
        &self,
        report: &CalibrationReport,
    ) -> Result<(), LearningError> {
        if self.blocks_promotion() {
            return Err(LearningError::NotPromotable(format!(
                "sequential risk monitor inference status is '{}'; retained alarms or unestablished monitoring block policy promotion",
                self.inference_status()
            )));
        }
        if !self.cohort.as_ref().is_some_and(|cohort| {
            cohort.baseline_policy == report.baseline_policy
                && cohort.policy == report.selected_policy
                && cohort.baseline_prior_digest == report.baseline_prior_digest
                && cohort.policy_prior_digest == report.selected_prior_digest
                && report
                    .inference_identity
                    .as_ref()
                    .is_some_and(CalibrationInferenceIdentity::is_complete)
                && cohort.inference_identity == report.inference_identity
        }) {
            return Err(LearningError::NotPromotable(
                "monitor cohort does not match the evaluated baseline, candidate policies, learned-prior evidence, and observed inference identity; declare a fresh prospective cohort and alpha allocation".into(),
            ));
        }
        Ok(())
    }

    fn history_has_capacity(&self) -> Result<(), LearningError> {
        if self.history.len() >= MAX_MONITOR_OPERATIONS {
            return Err(LearningError::MonitorInvalid(
                "monitor history limit reached; retain the audit history and suspend monitoring"
                    .into(),
            ));
        }
        Ok(())
    }

    fn archive_current_epoch(&mut self, status: &str) {
        if let Some(epoch) = self
            .historical_epochs
            .iter_mut()
            .find(|epoch| epoch.epoch_id == self.current_epoch)
        {
            if status == "invalidated" {
                epoch.status = status.to_owned();
            }
            return;
        }
        self.historical_epochs.push(HistoricalEpochTrace {
            epoch_id: self.current_epoch,
            allocated_alpha: self.current_epoch_alpha,
            status: status.to_owned(),
            final_e_value: self.e_value,
            alarm_triggered: self.alarm_triggered,
            judged_harm_units: self.judged_harm_units,
            unresolved_units: self.unresolved_units,
            unflagged_units: self.unflagged_units,
            cohort: self.cohort.clone(),
        });
    }

    fn epoch_for_unit(&self, unit_id: &str) -> Option<u64> {
        let mut epoch = 0_u64;
        for operation in &self.history {
            let order = match operation {
                MonitorOperation::Initialize {
                    prespecified_order, ..
                }
                | MonitorOperation::Restart {
                    prespecified_order, ..
                } => {
                    epoch += 1;
                    prespecified_order
                }
                MonitorOperation::Finalize { .. } => continue,
            };
            if order.iter().any(|id| id == unit_id) {
                return Some(epoch);
            }
        }
        None
    }

    /// A repeated identical label is idempotent. Corrections require a newer
    /// revision and invalidate inference without replacing the original trace.
    /// A correction to an archived epoch also suspends the current monitor.
    pub fn record_unit(&mut self, unit: FinalizedMonitorUnit) -> Result<(), LearningError> {
        validate_monitor_unit_id(&unit.unit_id)?;
        if let Some(existing) = self.finalized_units.get(&unit.unit_id) {
            if unit == *existing {
                return Ok(());
            }
            if unit.label_revision <= existing.label_revision {
                return Err(LearningError::MonitorInvalid(
                    "a changed finalized label requires a strictly newer label_revision".into(),
                ));
            }
            self.history_has_capacity()?;
            let epoch_id = self.epoch_for_unit(&unit.unit_id).ok_or_else(|| {
                LearningError::MonitorInvalid("finalized unit has no prospective epoch".into())
            })?;
            if let Some(epoch) = self
                .historical_epochs
                .iter_mut()
                .find(|epoch| epoch.epoch_id == epoch_id)
            {
                epoch.status = "invalidated".to_owned();
            }
            self.archive_current_epoch("invalidated");
            self.finalized_units
                .insert(unit.unit_id.clone(), unit.clone());
            self.history.push(MonitorOperation::Finalize { unit });
            self.status = "invalidated".to_owned();
            self.recommended_action =
                "epoch_invalidated_by_post_finalization_correction; allocate_new_epoch_for_prospective_units"
                    .to_owned();
            return Ok(());
        }

        if self.status != "active" && self.status != "alarmed" {
            return Err(LearningError::MonitorInvalid(format!(
                "cannot record prospective unit while monitor status is '{}'",
                self.status
            )));
        }
        let expected_unit = self
            .prespecified_order
            .get(self.next_order_index)
            .ok_or_else(|| {
                LearningError::MonitorInvalid(
                    "all prespecified units in this epoch have already been finalized".into(),
                )
            })?;
        if &unit.unit_id != expected_unit {
            return Err(LearningError::MonitorInvalid(
                "unit finalization does not match the prespecified prospective order".into(),
            ));
        }
        self.history_has_capacity()?;

        let mut acc = CompositeRiskAccumulator {
            tau: self.tau,
            alpha_monitor: self.current_epoch_alpha,
            log_e: self.log_e,
            judged_harm_units: self.judged_harm_units,
            unresolved_units: self.unresolved_units,
            unflagged_units: self.unflagged_units,
            alarm_triggered: self.alarm_triggered,
        };
        self.e_value = acc.observe_unit(unit.judged_harm, unit.unresolved);
        self.log_e = acc.log_e;
        self.judged_harm_units = acc.judged_harm_units;
        self.unresolved_units = acc.unresolved_units;
        self.unflagged_units = acc.unflagged_units;
        if acc.alarm_triggered {
            self.alarm_triggered = true;
            self.status = "alarmed".to_owned();
            self.recommended_action =
                "block_promotion_and_return_to_baseline_or_shadow_via_explicit_apply".to_owned();
        }
        self.finalized_units
            .insert(unit.unit_id.clone(), unit.clone());
        self.history.push(MonitorOperation::Finalize { unit });
        self.next_order_index += 1;
        Ok(())
    }

    /// Allocate new alpha without refunding earlier epochs. Every family in the
    /// new prospective order must be new, including those not yet finalized in
    /// prior orders. Restarting preserves old labels, corrections and alarms.
    pub fn start_new_epoch(
        &mut self,
        new_alpha: f64,
        prespecified_order: Vec<String>,
    ) -> Result<(), LearningError> {
        self.start_new_epoch_inner(new_alpha, prespecified_order, self.cohort.clone())
    }

    /// A cohort/model/rubric change is an explicit restart, never a relabeling
    /// of past observations. The old trace and alpha remain spent.
    pub fn start_new_cohort(
        &mut self,
        new_alpha: f64,
        prespecified_order: Vec<String>,
        cohort: MonitorCohort,
    ) -> Result<(), LearningError> {
        self.start_new_epoch_inner(new_alpha, prespecified_order, Some(cohort))
    }

    fn start_new_epoch_inner(
        &mut self,
        new_alpha: f64,
        prespecified_order: Vec<String>,
        cohort: Option<MonitorCohort>,
    ) -> Result<(), LearningError> {
        if let Some(cohort) = &cohort {
            cohort.validate()?;
        } else if self.cohort.is_some() {
            return Err(LearningError::MonitorInvalid(
                "a bound monitor cannot discard its cohort provenance".into(),
            ));
        }
        if new_alpha <= 0.0 || !new_alpha.is_finite() || !new_alpha.recip().is_finite() {
            return Err(LearningError::MonitorInvalid(
                "new_alpha must be positive with a finite alarm threshold".into(),
            ));
        }
        let next_spent = self.alpha_spent + new_alpha;
        if self.remaining_alpha() <= 0.0
            || next_spent <= self.alpha_spent
            || next_spent > self.alpha_total + 4.0 * f64::EPSILON * self.alpha_total
        {
            return Err(LearningError::AlphaBudgetExhausted {
                requested: format!("{new_alpha:.6}"),
                remaining: format!("{:.6}", self.remaining_alpha()),
            });
        }
        validate_monitor_order(&prespecified_order)?;
        if self.retired_unit_ids.len() + self.prespecified_order.len() + prespecified_order.len()
            > EVALUATION_CASE_RECORDS.max()
        {
            return Err(LearningError::MonitorInvalid(
                "monitor prospective family limit reached; retain history and suspend monitoring"
                    .into(),
            ));
        }
        let current_ids: BTreeSet<_> = self.prespecified_order.iter().collect();
        if prespecified_order
            .iter()
            .any(|id| self.retired_unit_ids.contains(id) || current_ids.contains(id))
        {
            return Err(LearningError::MonitorInvalid(
                "a new epoch requires fresh families absent from every previous prospective order"
                    .into(),
            ));
        }
        self.history_has_capacity()?;
        let next_epoch = self.current_epoch.checked_add(1).ok_or_else(|| {
            LearningError::MonitorInvalid("monitor epoch counter overflow".into())
        })?;
        let status = self.status.clone();
        self.archive_current_epoch(&status);
        self.retired_unit_ids
            .extend(self.prespecified_order.iter().cloned());
        self.history.push(MonitorOperation::Restart {
            new_alpha,
            prespecified_order: prespecified_order.clone(),
            cohort: cohort.clone(),
        });
        if cohort.is_some() {
            self.schema = BOUND_MONITOR_SCHEMA.to_owned();
        }
        self.cohort = cohort;
        self.current_epoch = next_epoch;
        self.alpha_spent = next_spent.min(self.alpha_total);
        self.current_epoch_alpha = new_alpha;
        self.status = "active".to_owned();
        self.log_e = [0.0; 3];
        self.e_value = 1.0;
        self.threshold = 1.0 / new_alpha;
        self.alarm_triggered = false;
        self.judged_harm_units = 0;
        self.unresolved_units = 0;
        self.unflagged_units = 0;
        self.prespecified_order = prespecified_order;
        self.next_order_index = 0;
        self.recommended_action = if self.has_retained_alarm() {
            "historical_alarm_retained; return_to_baseline_or_shadow_via_explicit_apply"
        } else {
            "none"
        }
        .to_owned();
        Ok(())
    }

    /// Validate counters, schema, labels, all epoch allocations and numerical
    /// state against the retained operations. Missing legacy history is unknown
    /// evidence, never permission to start with a clean allowance.
    pub fn validate(&self) -> Result<(), LearningError> {
        if self.history.is_empty() || self.history.len() > MAX_MONITOR_OPERATIONS {
            return Err(LearningError::MonitorInvalid(
                "monitor state has missing or oversized audit history; monitoring is unestablished"
                    .into(),
            ));
        }
        let Some(MonitorOperation::Initialize {
            alpha_total,
            first_epoch_alpha,
            prespecified_order,
            cohort,
        }) = self.history.first()
        else {
            return Err(LearningError::MonitorInvalid(
                "monitor audit history has no initial prospective definition".into(),
            ));
        };
        let mut replay = Self::initialize_inner(
            *alpha_total,
            *first_epoch_alpha,
            prespecified_order.clone(),
            cohort.clone(),
        )?;
        for operation in self.history.iter().skip(1) {
            match operation {
                MonitorOperation::Finalize { unit } => replay.record_unit(unit.clone())?,
                MonitorOperation::Restart {
                    new_alpha,
                    prespecified_order,
                    cohort,
                } => replay.start_new_epoch_inner(
                    *new_alpha,
                    prespecified_order.clone(),
                    cohort.clone(),
                )?,
                MonitorOperation::Initialize { .. } => {
                    return Err(LearningError::MonitorInvalid(
                        "monitor history cannot reset its initial allocation".into(),
                    ));
                }
            }
        }
        if replay != *self {
            return Err(LearningError::MonitorInvalid(
                "monitor state does not match its retained audit history".into(),
            ));
        }
        Ok(())
    }

    fn require_extension_of(&self, previous: &Self) -> Result<(), LearningError> {
        if !self.history.starts_with(&previous.history) {
            return Err(LearningError::MonitorInvalid(
                "monitor batch rewinds or changes applied history; append new units, corrections, or epochs to the original batch"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Read only owner-owned private regular files without following a final symlink
/// or blocking on a FIFO. Missing files and invalid existing files stay distinct.
fn read_monitor_bytes(path: &Path) -> Result<Option<Vec<u8>>, LearningError> {
    read_private_monitor_bytes(path, EVALUATION_DATASET_BYTES.max())
}

fn read_private_monitor_bytes(path: &Path, max: usize) -> Result<Option<Vec<u8>>, LearningError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // A dangling link is existing invalid state, not a missing monitor.
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(LearningError::Storage(format!(
                "stat monitor state: {error}"
            )));
        }
        Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
            return Err(LearningError::Storage(
                "monitor state must be a regular file without symlinks".into(),
            ));
        }
        Ok(_) => {}
    }
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) => {
            return Err(LearningError::Storage(format!(
                "open monitor state: {error}"
            )));
        }
    };
    let metadata = file
        .metadata()
        .map_err(|error| LearningError::Storage(error.to_string()))?;
    if !metadata.is_file()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(LearningError::Storage(
            "monitor state must be an owner-only regular file with one link".into(),
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| LearningError::Storage("monitor state has no parent directory".into()))?;
    let parent_meta =
        fs::symlink_metadata(parent).map_err(|error| LearningError::Storage(error.to_string()))?;
    if !parent_meta.is_dir()
        || parent_meta.file_type().is_symlink()
        || parent_meta.uid() != nix::unistd::geteuid().as_raw()
        || parent_meta.mode() & 0o077 != 0
    {
        return Err(LearningError::Storage(
            "monitor state directory must be owner-only".into(),
        ));
    }
    if metadata.len() > max as u64 {
        return Err(LearningError::MonitorInvalid(
            "monitor state exceeds the retained history byte limit".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| LearningError::Storage(format!("read monitor state: {error}")))?;
    if bytes.len() > max {
        return Err(LearningError::OversizedInput {
            len: bytes.len(),
            max,
        });
    }
    Ok(Some(bytes))
}

fn decode_monitor_state(bytes: &[u8]) -> Result<MonitorLedgerState, LearningError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| LearningError::MonitorInvalid("monitor state is not UTF-8".into()))?;
    let val = strict_json(text).map_err(|_| {
        LearningError::MonitorInvalid("corrupt or duplicate-key monitor state".into())
    })?;
    let state: MonitorLedgerState = serde_json::from_value(val).map_err(|error| {
        LearningError::MonitorInvalid(format!("invalid monitor state schema: {error}"))
    })?;
    state.validate()?;
    Ok(state)
}

const MONITOR_REGISTRATION: &[u8] = b"sr.monitor.registered.v1\n";

fn monitor_is_registered(path: &Path) -> Result<bool, LearningError> {
    match read_private_monitor_bytes(&path.with_extension("monitor-required"), 256)? {
        None => Ok(false),
        Some(bytes) if bytes == MONITOR_REGISTRATION => Ok(true),
        Some(_) => Err(LearningError::MonitorInvalid(
            "monitor registration is corrupt or incompatible; monitoring is unestablished".into(),
        )),
    }
}

fn read_optional_monitor_state(path: &Path) -> Result<Option<MonitorLedgerState>, LearningError> {
    let registered = monitor_is_registered(path)?;
    match read_monitor_bytes(path)? {
        Some(bytes) => decode_monitor_state(&bytes).map(Some),
        None if registered => Err(LearningError::MonitorInvalid(
            "registered monitor history is missing; restore retained state before monitoring or promotion"
                .into(),
        )),
        None => Ok(None),
    }
}

/// Registration distinguishes first use from lost history. It is written only
/// after a durable valid state, before apply can report success; an interrupted
/// registration is completed on retry without replacing that retained state.
fn register_monitor_state(path: &Path) -> Result<(), LearningError> {
    if !monitor_is_registered(path)? {
        crate::storage::export_private_atomic(
            &path.with_extension("monitor-required"),
            MONITOR_REGISTRATION,
            crate::storage::ExportConfig { max_bytes: 256 },
        )
        .map_err(|error| LearningError::Storage(error.to_string()))?;
    }
    let parent = path
        .parent()
        .ok_or_else(|| LearningError::Storage("monitor state has no parent directory".into()))?;
    sync_monitor_directory(parent)
}

fn sync_monitor_directory(path: &Path) -> Result<(), LearningError> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| LearningError::Storage(format!("sync monitor directory: {error}")))
}

/// Cooperating writers and policy promotion share the monitor lock. The final
/// content check detects external edits observed before replacement; rename is
/// not a compare-and-swap operation against noncooperating external editors.
pub fn save_monitor_state(path: &Path, state: &MonitorLedgerState) -> Result<(), LearningError> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    state.validate()?;
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|error| LearningError::Storage(error.to_string()))?;
    if bytes.len() > EVALUATION_DATASET_BYTES.max() {
        return Err(LearningError::OversizedInput {
            len: bytes.len(),
            max: EVALUATION_DATASET_BYTES.max(),
        });
    }
    let _lock = PolicyMutationLock::acquire(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| LearningError::Storage("monitor state has no parent directory".into()))?;
    let registered = monitor_is_registered(path)?;
    let previous_bytes = read_monitor_bytes(path)?;
    if registered && previous_bytes.is_none() {
        return Err(LearningError::MonitorInvalid(
            "registered monitor history is missing; refusing to reset spent alpha".into(),
        ));
    }
    if let Some(previous_bytes) = &previous_bytes {
        let previous = decode_monitor_state(previous_bytes)?;
        state.require_extension_of(&previous)?;
        if state == &previous {
            return register_monitor_state(path);
        }
    } else {
        // First publication is no-clobber, including against an uncoordinated
        // creator that races the missing-file read.
        crate::storage::export_private_atomic(
            path,
            &bytes,
            crate::storage::ExportConfig {
                max_bytes: EVALUATION_DATASET_BYTES.max(),
            },
        )
        .map_err(|error| LearningError::Storage(error.to_string()))?;
        return register_monitor_state(path);
    }

    let tmp = parent.join(format!(
        ".sr-monitor-{}-{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(&tmp)
        .map_err(|error| LearningError::Storage(format!("create monitor temporary: {error}")))?;
    let result = (|| {
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| LearningError::Storage(format!("write monitor state: {error}")))?;
        if read_monitor_bytes(path)? != previous_bytes {
            return Err(LearningError::MonitorInvalid(
                "monitor state changed before publication; retry from the retained history".into(),
            ));
        }
        fs::rename(&tmp, path)
            .map_err(|error| LearningError::Storage(format!("publish monitor state: {error}")))?;
        register_monitor_state(path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn load_monitor_state(path: &Path) -> Result<MonitorLedgerState, LearningError> {
    read_optional_monitor_state(path)?.ok_or_else(|| {
        LearningError::Storage("monitor state is missing; monitoring is unestablished".into())
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorRestartStep {
    pub new_alpha: f64,
    pub prespecified_order: Vec<String>,
    /// Omission inherits the current cohort; a change requires this explicit restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort: Option<MonitorCohort>,
    #[serde(default)]
    pub units: Vec<FinalizedMonitorUnit>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorBatchInput {
    pub schema_version: u32,
    pub alpha_total: f64,
    pub first_epoch_alpha: f64,
    pub prespecified_order: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort: Option<MonitorCohort>,
    #[serde(default)]
    pub units: Vec<FinalizedMonitorUnit>,
    #[serde(default)]
    pub restarts: Vec<MonitorRestartStep>,
    #[serde(default)]
    pub ville_horizon: Option<usize>,
}

pub fn run_monitor_from_bytes(
    bytes: &[u8],
    apply: bool,
    state_dir: &Path,
) -> Result<Value, LearningError> {
    if bytes.len() > EVALUATION_DATASET_BYTES.max() {
        return Err(LearningError::OversizedInput {
            len: bytes.len(),
            max: EVALUATION_DATASET_BYTES.max(),
        });
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| LearningError::MalformedInput("monitor input is not UTF-8".into()))?;
    let val = strict_json(text)?;
    let input: MonitorBatchInput = serde_json::from_value(val).map_err(|error| {
        LearningError::MalformedInput(format!("invalid monitor batch schema: {error}"))
    })?;
    if !matches!(input.schema_version, 1 | MONITOR_BATCH_SCHEMA_VERSION) {
        return Err(LearningError::MalformedInput(format!(
            "unsupported monitor batch schema_version {}",
            input.schema_version
        )));
    }
    if input.schema_version == 1
        && (input.cohort.is_some() || input.restarts.iter().any(|step| step.cohort.is_some()))
    {
        return Err(LearningError::MalformedInput(
            "monitor cohort declarations require schema_version 2".into(),
        ));
    }
    let operation_count =
        input
            .restarts
            .iter()
            .fold(1_usize.checked_add(input.units.len()), |total, restart| {
                total
                    .and_then(|total| total.checked_add(1))
                    .and_then(|total| total.checked_add(restart.units.len()))
            });
    if operation_count.is_none_or(|count| count > MAX_MONITOR_OPERATIONS) {
        return Err(LearningError::MonitorInvalid(
            "monitor batch exceeds the bounded operation history".into(),
        ));
    }
    let monitor_path = state_dir.join("monitor_state.json");
    let previous = read_optional_monitor_state(&monitor_path)?;
    // A legacy prefix remains exactly as analyzed. The only upgrade is to
    // append a bound restart with fresh prospective families and new alpha.
    if input.schema_version == MONITOR_BATCH_SCHEMA_VERSION
        && input.cohort.is_none()
        && !previous.as_ref().is_some_and(|state| {
            matches!(
                state.history.first(),
                Some(MonitorOperation::Initialize { cohort: None, .. })
            )
        })
    {
        return Err(LearningError::MonitorInvalid(
            "schema-2 monitoring requires an initial cohort, except when extending retained legacy history with a fresh bound restart".into(),
        ));
    }
    let mut state = MonitorLedgerState::initialize_inner(
        input.alpha_total,
        input.first_epoch_alpha,
        input.prespecified_order,
        input.cohort,
    )?;
    for unit in input.units {
        state.record_unit(unit)?;
    }
    for restart in input.restarts {
        if let Some(cohort) = restart.cohort {
            state.start_new_cohort(restart.new_alpha, restart.prespecified_order, cohort)?;
        } else {
            state.start_new_epoch(restart.new_alpha, restart.prespecified_order)?;
        }
        for unit in restart.units {
            state.record_unit(unit)?;
        }
    }
    if input.schema_version == MONITOR_BATCH_SCHEMA_VERSION && state.cohort.is_none() {
        return Err(LearningError::MonitorInvalid(
            "legacy history requires a fresh cohort restart before monitoring can resume".into(),
        ));
    }
    // Preview uses exactly the same retained-history contract without creating
    // a directory, lock, or state file. Apply rechecks under its publication lock.
    if let Some(previous) = &previous {
        state.require_extension_of(previous)?;
    }
    let ville_verification = if let Some(horizon) = input.ville_horizon {
        let (prob, holds) =
            verify_supermartingale_ville_bound(horizon, state.tau, state.current_epoch_alpha)?;
        Some(json!({
            "horizon": horizon,
            "tau": state.tau,
            "alpha_monitor": state.current_epoch_alpha,
            "crossing_probability": prob,
            "ville_bound_satisfied": holds,
        }))
    } else {
        None
    };
    if apply {
        save_monitor_state(&monitor_path, &state)?;
    }
    let promotion_blocked = state.blocks_promotion();
    let mut out =
        serde_json::to_value(&state).map_err(|error| LearningError::Storage(error.to_string()))?;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("applied".into(), json!(apply));
        obj.insert("remaining_alpha".into(), json!(state.remaining_alpha()));
        obj.insert("promotion_blocked".into(), json!(promotion_blocked));
        obj.insert("inference_status".into(), json!(state.inference_status()));
        obj.insert(
            "cohort_digest".into(),
            json!(state.cohort.as_ref().map(MonitorCohort::digest)),
        );
        obj.insert("cohort_notice".into(), json!(if state.cohort.is_some() {
            "Cohort declarations bind this trace; they do not authenticate trial execution, labels, randomization, or the conditional-risk assumption. No alarm is not a safety certificate."
        } else {
            "Legacy unbound history is descriptive only and blocks promotion. Retain it and append a fresh declared cohort, prospective order, and alpha allocation to resume monitoring."
        }));
        obj.insert("ville_verification".into(), json!(ville_verification));
    }
    Ok(out)
}
