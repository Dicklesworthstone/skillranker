//! Project explicit replay artifacts into local gap observations and excerpts.
//!
//! This is a bounded in-memory import. It never replays a ranking, reads an
//! embedded path, reconstructs omitted prose, or turns a model outcome into
//! independently judged feedback.

use super::{
    GAP_TEXT_SCHEMA_VERSION, GapTextEvidence, GapTextExample, MAX_EXCERPT_SCALARS,
    MAX_RETENTION_MS, invalid, redact_whole, valid_identity,
};
use crate::context::tool::head_tail_truncate;
use crate::experiments::{ExperimentError, GapObservationInput, validate_gap_observations};
use crate::replay::ReplayCase;
use crate::storage::export::DEFAULT_MAX_CASE_BYTES;
use serde::Serialize;
use std::collections::BTreeSet;
use std::io::{self, Write};

pub const MAX_REPLAY_CASES: usize = 32;
pub const MAX_REPLAY_INPUT_BYTES: usize = 32 * 1024 * 1024;
pub const GAP_REPLAY_IMPORT_SCHEMA: &str = "sr.gap_replay_import.v1";

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct GapReplayCaseProvenance {
    pub case_id: String,
    pub event_id: String,
    /// "historical_event_id" is a validated output identity, not an
    /// authenticated ledger lookup. "case_id" names a supplied artifact.
    pub identity_source: String,
    pub evidence_origin: String,
    pub frozen_inputs_present: bool,
    pub text_present: bool,
    pub text_expired: bool,
    pub text_truncated: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct GapReplayCoverage {
    pub schema: String,
    pub supplied_cases: usize,
    pub imported_cases: usize,
    pub live_cases: usize,
    pub recorded_cases: usize,
    pub synthetic_cases_excluded: usize,
    pub missing_text_cases: usize,
    pub expired_cases: usize,
    pub redactions: usize,
    pub truncated_excerpts: usize,
    pub case_id_fallbacks: usize,
    pub cases: Vec<GapReplayCaseProvenance>,
    pub notice: String,
}

#[derive(Clone, Debug)]
pub struct GapReplayAnalysisInput {
    pub observations: Vec<GapObservationInput>,
    pub evidence: GapTextEvidence,
    pub coverage: GapReplayCoverage,
}

/// Accept one decoded case at a time so callers can discard each private file
/// after projection rather than retaining a vector of complete replay bodies.
pub struct GapReplayCollector {
    now_unix_ms: u64,
    projected_bytes: usize,
    case_ids: BTreeSet<String>,
    event_ids: BTreeSet<String>,
    input: GapReplayAnalysisInput,
}

impl GapReplayCollector {
    pub fn new(now_unix_ms: u64) -> Self {
        Self {
            now_unix_ms,
            projected_bytes: 0,
            case_ids: BTreeSet::new(),
            event_ids: BTreeSet::new(),
            input: GapReplayAnalysisInput {
                observations: Vec::new(),
                evidence: GapTextEvidence {
                    schema_version: GAP_TEXT_SCHEMA_VERSION,
                    examples: Vec::new(),
                },
                coverage: GapReplayCoverage {
                    schema: GAP_REPLAY_IMPORT_SCHEMA.into(),
                    supplied_cases: 0,
                    imported_cases: 0,
                    live_cases: 0,
                    recorded_cases: 0,
                    synthetic_cases_excluded: 0,
                    missing_text_cases: 0,
                    expired_cases: 0,
                    redactions: 0,
                    truncated_excerpts: 0,
                    case_id_fallbacks: 0,
                    cases: Vec::new(),
                    notice: "Replay identities, chronology, and evidence origins are supplied assertions. Validation checks their internal consistency, not transcript authenticity. Synthetic cases are counted and excluded from recorded gap analysis. Need and fit come only from recorded provider answers; missing stages remain unknown, and model outcomes never become independent negative feedback. Text uses the original observation time plus seven days, without extending expiry when an artifact is exported or inspected. Embedded source paths are never opened.".into(),
                },
            },
        }
    }

    /// Validate completely before appending any observation, text, or counters.
    /// Failed imports leave the collector's previous state unchanged.
    pub fn push(&mut self, case: &ReplayCase) -> Result<(), ExperimentError> {
        if self.input.coverage.supplied_cases >= MAX_REPLAY_CASES {
            return Err(invalid("gap analysis accepts at most 32 replay cases"));
        }
        if !valid_identity(&case.case_id) || self.case_ids.contains(&case.case_id) {
            return Err(invalid(
                "gap replay cases require unique bounded case identities",
            ));
        }
        let remaining = MAX_REPLAY_INPUT_BYTES.saturating_sub(self.projected_bytes);
        let bytes = bounded_case_bytes(case, remaining.min(DEFAULT_MAX_CASE_BYTES))?;
        case.validate()
            .map_err(|_| invalid("gap replay artifact failed validation"))?;
        // ReplayCase also accepts demo/report envelopes as historical data.
        // Those are not a ranking observation, even if they embed a decision.
        if case.historical_decision.get("kind").is_some() {
            return Err(invalid(
                "gap replay history must be a validated ranking decision",
            ));
        }
        let observed_at = case.local_evidence.as_of_unix_ms;
        if observed_at == 0
            || observed_at > case.created_at_unix_ms
            || case.created_at_unix_ms > self.now_unix_ms
        {
            return Err(invalid(
                "gap replay timestamps require 0 < observed <= created <= now",
            ));
        }
        let expires_at = observed_at
            .checked_add(MAX_RETENTION_MS)
            .ok_or_else(|| invalid("gap replay expiry cannot be represented"))?;
        let expired = expires_at <= self.now_unix_ms;
        let (event_id, identity_source) = match case.historical_decision["event_id"].as_str() {
            Some(id) => (id, "historical_event_id"),
            None => (case.case_id.as_str(), "case_id"),
        };
        if !valid_identity(event_id) || self.event_ids.contains(event_id) {
            return Err(invalid(
                "gap replay cases require unique bounded derived event identities",
            ));
        }
        let origin = case.manifest.evidence_origin.as_str();
        let synthetic = origin == "synthetic";
        let mut provenance = GapReplayCaseProvenance {
            case_id: case.case_id.clone(),
            event_id: event_id.into(),
            identity_source: identity_source.into(),
            evidence_origin: origin.into(),
            frozen_inputs_present: case.frozen_inputs.is_some(),
            text_present: case.captured_request.context_text.is_some(),
            text_expired: case.captured_request.context_text.is_some() && expired,
            text_truncated: false,
        };
        let mut redactions = 0;
        let mut example = None;
        let mut observation = None;
        if !synthetic {
            let history = &case.historical_decision;
            let decision = history["decision"]
                .as_str()
                .ok_or_else(|| invalid("gap replay history lacks a ranking decision"))?;
            let reason = history["reason"]
                .as_str()
                .or_else(|| history["error"]["kind"].as_str())
                .unwrap_or("unspecified");
            let event = GapObservationInput {
                event_id: event_id.into(),
                decision: decision.into(),
                reason: reason.into(),
                needs_skill: case
                    .recorded_responses
                    .wide
                    .as_ref()
                    .and_then(|wide| wide.gate_score),
                max_fit: case.recorded_responses.rerank.as_ref().and_then(|rerank| {
                    rerank.fits.iter().map(|fit| fit.fit).max_by(f64::total_cmp)
                }),
                // Neither a low fit nor an absent alternative is a judgment.
                negative_feedback: false,
                context_complete: context_completeness(case),
                phase: case
                    .frozen_inputs
                    .as_ref()
                    .and_then(|frozen| frozen.phase()),
            };
            validate_gap_observations(std::slice::from_ref(&event))?;
            observation = Some(event);
            if let Some(raw) = &case.captured_request.context_text {
                // The replay contract bounds this entire field to 1 MiB. Scan
                // it before adapting it to the smaller gap-input scalar cap.
                let (text, count) = redact_whole(raw)?;
                redactions = count;
                provenance.text_truncated = text.chars().count() > MAX_EXCERPT_SCALARS;
                example = Some(GapTextExample {
                    event_id: event_id.into(),
                    excerpt: head_tail_truncate(&text, MAX_EXCERPT_SCALARS),
                    captured_at_unix_ms: observed_at,
                    expires_at_unix_ms: expires_at,
                });
            }
        }
        // All potentially failing operations precede these mutations.
        self.case_ids.insert(case.case_id.clone());
        self.event_ids.insert(event_id.into());
        self.projected_bytes += bytes;
        let coverage = &mut self.input.coverage;
        coverage.supplied_cases += 1;
        if synthetic {
            coverage.synthetic_cases_excluded += 1;
        } else {
            coverage.imported_cases += 1;
            coverage.live_cases += usize::from(origin == "live");
            coverage.recorded_cases += usize::from(origin == "recorded");
            coverage.missing_text_cases += usize::from(!provenance.text_present);
            coverage.expired_cases += usize::from(expired);
            coverage.redactions += redactions;
            coverage.truncated_excerpts += usize::from(provenance.text_truncated);
            coverage.case_id_fallbacks += usize::from(identity_source == "case_id");
        }
        coverage.cases.push(provenance);
        if let Some(observation) = observation {
            self.input.observations.push(observation);
        }
        if let Some(example) = example {
            self.input.evidence.examples.push(example);
        }
        Ok(())
    }

    pub fn finish(mut self) -> GapReplayAnalysisInput {
        self.input
            .observations
            .sort_by(|left, right| left.event_id.cmp(&right.event_id));
        self.input
            .evidence
            .examples
            .sort_by(|left, right| left.event_id.cmp(&right.event_id));
        self.input
            .coverage
            .cases
            .sort_by(|left, right| left.case_id.cmp(&right.case_id));
        self.input
    }
}

fn context_completeness(case: &ReplayCase) -> Option<bool> {
    let history = &case.historical_decision;
    // Minimal pre-input errors have no context assessment. For full decisions,
    // preserve every quality confounder used by the live ledger projection.
    history["event_id"].as_str()?;
    let summary = history["context_quality"].as_str()?;
    let quality = history["quality"].as_object()?;
    Some(
        summary == "complete"
            && quality.get("prompt_complete")?.as_bool()?
            && quality.get("task_anchor_known")?.as_bool()?
            && !quality.get("history_windowed")?.as_bool()?
            && !quality.get("attachments_omitted")?.as_bool()?
            && !quality.get("source_gaps")?.as_bool()?,
    )
}

fn bounded_case_bytes(case: &ReplayCase, max: usize) -> Result<usize, ExperimentError> {
    struct Counter {
        bytes: usize,
        max: usize,
    }
    impl Write for Counter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            let next = self
                .bytes
                .checked_add(buffer.len())
                .filter(|next| *next <= self.max)
                .ok_or_else(|| io::Error::other("gap replay input exceeds its byte limit"))?;
            self.bytes = next;
            Ok(buffer.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter { bytes: 0, max };
    serde_json::to_writer(&mut counter, case)
        .map_err(|_| invalid("gap replay input exceeds its per-case or 32 MiB aggregate bound"))?;
    Ok(counter.bytes)
}
