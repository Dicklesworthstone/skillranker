//! Individually gated Phase P9 experiments, diagnostics, and inline TUI
//! contracts (sr-roadmap-l1i.10.1..10.13):
//! 1. Bounded Quill heading-passage selection within chosen skills (`p9_quill_passages`);
//! 2. Multi-query overflow reciprocal-rank fusion (`1 / (60 + rank_v)`);
//! 3. Content-digest-bound description overlays;
//! 4. Roster description quality diagnostics (`sr doctor --descriptions`) and
//!    suspected coverage-gap analysis (`sr gaps`);
//! 5. Historical inspection with explicit headless keys and an optional
//!    controlling-terminal viewer (`p9_frankentui`);
//! 6. Explicit per-feature P9 gate dispositions (`p9_acceptance_gate`).

use crate::limits::{RERANK_BODY_EXCERPT_SCALARS, RERANK_DESCRIPTION_SCALARS};
use crate::output::ErrorKind;
use crate::privacy::redaction::{REDACTION_MARKER, Redactor};
use crate::roster::retrieval::{
    MAX_CANDIDATES, MAX_QUERY_TERMS, QueryInput, RetrievalBudget, compile_query,
};
use asupersync::Cx;
use frankensearch_core::IndexableDocument;
use frankensearch_quill::{QuillConfig, QuillIndex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

struct RedactedText {
    redacted: String,
    total_redactions: usize,
}

fn redact_text(raw: &str) -> RedactedText {
    match Redactor::default().redact_field(raw) {
        Ok(field) => RedactedText {
            total_redactions: field.redaction_count(),
            redacted: field.into_string(),
        },
        Err(_) => RedactedText {
            total_redactions: 1,
            redacted: REDACTION_MARKER.to_owned(),
        },
    }
}

pub const PASSAGES_SCHEMA: &str = "sr.passages_experiment.v1";
pub const GAPS_SCHEMA: &str = "sr.gaps.v1";
pub const DESCRIPTION_DIAGNOSTICS_SCHEMA: &str = "sr.description_diagnostics.v1";
pub const TUI_SCHEMA: &str = "sr.tui.v1";
pub const EXPERIMENTS_GATE_SCHEMA: &str = "sr.p9_dispositions.v1";

pub const MAX_PASSAGES_PER_SKILL: usize = 32;
pub const PASSAGE_SELECTION_VERSION: &str = "quill-heading-passages-v2";
pub const MIN_WATCH_INTERVAL_MS: u64 = 5_000;
pub const RRF_K: f64 = 60.0;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExperimentError {
    InvalidInput(String),
    NonTty(String),
    StaleDigest {
        skill_id: String,
        expected: String,
        actual: String,
    },
    EngineFailure(String),
    Cancelled,
}

impl ExperimentError {
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::InvalidInput(_) | Self::NonTty(_) => ErrorKind::InvalidUsage,
            Self::StaleDigest { .. } => ErrorKind::InvalidConfiguration,
            Self::EngineFailure(_) => ErrorKind::RetrievalFailure,
            Self::Cancelled => ErrorKind::Timeout,
        }
    }
}

impl fmt::Display for ExperimentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid experiment input: {msg}"),
            Self::NonTty(msg) => write!(f, "{msg}"),
            Self::StaleDigest {
                skill_id,
                expected,
                actual,
            } => write!(
                f,
                "stale content_hash for {skill_id}: overlay expects {expected}, current is {actual}"
            ),
            Self::EngineFailure(msg) => write!(f, "Quill passage engine failure: {msg}"),
            Self::Cancelled => f.write_str("experiment cancelled or deadline exceeded"),
        }
    }
}

impl std::error::Error for ExperimentError {}

// =============================================================================
// 1. Bounded Quill Heading-Passage Selection (sr-roadmap-l1i.10.1)
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillPassage {
    pub passage_index: usize,
    pub heading: String,
    pub body: String,
    pub scalar_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PassageSelectionResult {
    pub skill_id: String,
    pub content_hash: String,
    pub selection_mode: String,
    pub selected_heading: Option<String>,
    pub selected_passage_index: Option<usize>,
    pub passage_count: usize,
    pub excerpt: String,
    pub excerpt_scalars: usize,
    pub max_budget_scalars: usize,
    pub budget_neutral: bool,
    pub secrets_redacted: usize,
}

fn truncate_scalars(text: &str, max_scalars: usize) -> String {
    text.chars().take(max_scalars).collect()
}

/// Split an already-authorized skill markdown body into a lead/purpose prefix
/// and heading-delimited passages (`#`, `##`, `###`), redacting any secrets
/// before indexing or excerpting.
pub fn split_heading_passages(
    raw_body: &str,
    max_passages: usize,
) -> (String, Vec<SkillPassage>, usize) {
    let redaction = redact_text(raw_body);
    let (lead, passages) = split_redacted_passages(&redaction.redacted, max_passages);
    (lead, passages, redaction.total_redactions)
}

/// Fenced examples cannot manufacture headings. Once the passage bound is
/// reached, preserve the rest in the last passage instead of dropping it.
fn split_redacted_passages(clean: &str, max_passages: usize) -> (String, Vec<SkillPassage>) {
    let mut lead_lines = Vec::new();
    let mut passages = Vec::new();
    let mut current_heading: Option<String> = None;
    let mut current_lines: Vec<&str> = Vec::new();
    let mut fence: Option<(char, usize)> = None;

    for line in clean.lines() {
        // Markdown allows up to three ASCII spaces here. Tabs and other
        // whitespace begin code/data, not heading or fence syntax.
        let trimmed = line.trim_start_matches(' ');
        let indentation = line.len() - trimmed.len();
        let was_fenced = fence.is_some();
        if indentation <= 3 {
            if let Some((marker, length)) = fence {
                let run = trimmed.chars().take_while(|c| *c == marker).count();
                if run >= length && trimmed[run..].trim().is_empty() {
                    fence = None;
                }
            } else if let Some(marker @ ('`' | '~')) = trimmed.chars().next() {
                let run = trimmed.chars().take_while(|c| *c == marker).count();
                if run >= 3 && (marker != '`' || !trimmed[run..].contains('`')) {
                    fence = Some((marker, run));
                }
            }
        }
        let heading = !was_fenced
            && fence.is_none()
            && indentation <= 3
            && (trimmed.starts_with("# ")
                || trimmed.starts_with("## ")
                || trimmed.starts_with("### "));
        let occupied = passages.len() + usize::from(current_heading.is_some());
        if heading && occupied < max_passages.min(MAX_PASSAGES_PER_SKILL) {
            if let Some(heading) = current_heading.take() {
                push_passage(&mut passages, heading, &current_lines);
            }
            current_lines.clear();
            let heading_text = trimmed.trim_start_matches('#').trim().to_owned();
            current_heading = Some(if heading_text.is_empty() {
                "Section".to_owned()
            } else {
                heading_text
            });
        } else if current_heading.is_some() {
            current_lines.push(line);
        } else {
            lead_lines.push(line);
        }
    }

    if let Some(heading) = current_heading {
        push_passage(&mut passages, heading, &current_lines);
    }
    let lead = lead_lines.join("\n").trim().to_owned();
    (lead, passages)
}

fn push_passage(passages: &mut Vec<SkillPassage>, heading: String, lines: &[&str]) {
    let body = lines.join("\n").trim().to_owned();
    if !body.is_empty() {
        let scalar_count = heading.chars().count() + 2 + body.chars().count();
        passages.push(SkillPassage {
            passage_index: passages.len(),
            heading,
            body,
            scalar_count,
        });
    }
}

fn passage_checkpoint(
    cx: &Cx,
    clock: Option<&crate::runtime::EntryClock>,
) -> Result<(), ExperimentError> {
    cx.checkpoint().map_err(|_| ExperimentError::Cancelled)?;
    if let Some(clock) = clock {
        clock
            .admit_new_work()
            .map_err(|_| ExperimentError::Cancelled)?;
    }
    Ok(())
}

fn passage_engine_error(error: frankensearch_quill::QuillIndexError) -> ExperimentError {
    use frankensearch_quill::QuillIndexError;
    match error {
        QuillIndexError::Cancelled { .. } => ExperimentError::Cancelled,
        QuillIndexError::QueryFuelExhausted { .. } => {
            ExperimentError::EngineFailure("query fuel exhausted".into())
        }
        _ => ExperimentError::EngineFailure("bounded passage query failed".into()),
    }
}

fn redacted_prefix(text: &str, cap: usize) -> String {
    let end = text
        .char_indices()
        .nth(cap)
        .map_or(text.len(), |(at, _)| at);
    let end = crate::privacy::redaction::redacted_head_end(text, end, end);
    text[..end].to_owned()
}

/// Select the best heading-delimited passage within a chosen skill using Quill
/// while preserving the skill's lead/purpose prefix and strictly enforcing the
/// 700-character (`RERANK_BODY_EXCERPT_SCALARS`) rerank body budget.
///
/// If the query has no analyzed terms or matches no passage, falls back cleanly
/// to the declared opening excerpt (`no-match-lead-fallback`).
pub async fn select_skill_passage_excerpt(
    cx: &Cx,
    skill_id: &str,
    content_hash: &str,
    raw_body: &str,
    query_input: QueryInput<'_>,
) -> Result<PassageSelectionResult, ExperimentError> {
    select_passage(
        cx,
        None,
        skill_id,
        content_hash,
        raw_body,
        query_input,
        RetrievalBudget::default(),
    )
    .await
}

/// Production evaluation boundary. The caller divides aggregate query fuel
/// over the actual shortlist; every selected skill shares the invocation clock.
pub async fn select_skill_passage_excerpt_with_budget(
    cx: &Cx,
    clock: &crate::runtime::EntryClock,
    skill_id: &str,
    content_hash: &str,
    raw_body: &str,
    query_input: QueryInput<'_>,
    budget: RetrievalBudget,
) -> Result<PassageSelectionResult, ExperimentError> {
    select_passage(
        cx,
        Some(clock),
        skill_id,
        content_hash,
        raw_body,
        query_input,
        budget,
    )
    .await
}

async fn select_passage(
    cx: &Cx,
    clock: Option<&crate::runtime::EntryClock>,
    skill_id: &str,
    content_hash: &str,
    raw_body: &str,
    query_input: QueryInput<'_>,
    budget: RetrievalBudget,
) -> Result<PassageSelectionResult, ExperimentError> {
    passage_checkpoint(cx, clock)?;
    let cap = RetrievalBudget::default();
    if raw_body.len() > crate::roster::frontmatter::MAX_SKILL_FILE_BYTES
        || budget.query_fuel == 0
        || budget.query_fuel > cap.query_fuel
        || budget.scribe_bytes == 0
        || budget.scribe_bytes > cap.scribe_bytes
        || budget.delta_bytes == 0
        || budget.delta_bytes > cap.delta_bytes
        || budget.document_bytes == 0
        || budget.document_bytes > cap.document_bytes
    {
        return Err(ExperimentError::InvalidInput(
            "passage input or budget exceeds its bounds".into(),
        ));
    }
    let max_budget = RERANK_BODY_EXCERPT_SCALARS.max();
    let redaction_full = Redactor::default()
        .redact_field(raw_body)
        .map_err(|_| ExperimentError::EngineFailure("full body redaction failed".into()))?;
    passage_checkpoint(cx, clock)?;
    let default_opening = redacted_prefix(redaction_full.as_str().trim(), max_budget);

    let (lead, passages) = split_redacted_passages(redaction_full.as_str(), MAX_PASSAGES_PER_SKILL);
    let secrets_redacted = redaction_full.redaction_count();
    if passages.is_empty() {
        let excerpt_scalars = default_opening.chars().count();
        return Ok(PassageSelectionResult {
            skill_id: skill_id.to_owned(),
            content_hash: content_hash.to_owned(),
            selection_mode: "no-headings-lead-fallback".to_owned(),
            selected_heading: None,
            selected_passage_index: None,
            passage_count: 0,
            excerpt: default_opening,
            excerpt_scalars,
            max_budget_scalars: max_budget,
            budget_neutral: excerpt_scalars <= max_budget,
            secrets_redacted,
        });
    }

    let compiled = compile_query(cx, query_input).map_err(|error| match error {
        crate::roster::retrieval::QueryCompileError::Cancelled => ExperimentError::Cancelled,
        _ => ExperimentError::EngineFailure("passage query compilation failed".into()),
    })?;
    passage_checkpoint(cx, clock)?;
    let Some(literal_query) = compiled.query else {
        let excerpt_scalars = default_opening.chars().count();
        return Ok(PassageSelectionResult {
            skill_id: skill_id.to_owned(),
            content_hash: content_hash.to_owned(),
            selection_mode: "no-match-lead-fallback".to_owned(),
            selected_heading: None,
            selected_passage_index: None,
            passage_count: passages.len(),
            excerpt: default_opening,
            excerpt_scalars,
            max_budget_scalars: max_budget,
            budget_neutral: excerpt_scalars <= max_budget,
            secrets_redacted,
        });
    };

    let config = QuillConfig {
        scribe_shard_budget_bytes: budget.scribe_bytes,
        delta_budget_bytes: budget.delta_bytes,
        max_ingest_shards: 1,
        deterministic_ingest: true,
        query_fuel_budget: budget.query_fuel,
        glob_expansion_limit: MAX_QUERY_TERMS,
        max_visibility_lag_ms: u64::MAX,
        ..QuillConfig::default()
    };
    let index = QuillIndex::in_memory(config).map_err(passage_engine_error)?;

    let mut docs = Vec::with_capacity(passages.len());
    let mut document_bytes = 0usize;
    for p in &passages {
        passage_checkpoint(cx, clock)?;
        let doc_id = format!("p-{:04}", p.passage_index);
        document_bytes =
            document_bytes.saturating_add(doc_id.len() + p.body.len() + p.heading.len());
        if document_bytes > budget.document_bytes {
            return Err(ExperimentError::EngineFailure(
                "passage document budget exhausted".into(),
            ));
        }
        docs.push(IndexableDocument::new(doc_id, p.body.clone()).with_title(p.heading.clone()));
    }
    index
        .index_documents(cx, &docs)
        .await
        .map_err(passage_engine_error)?;
    passage_checkpoint(cx, clock)?;
    index.commit(cx).await.map_err(passage_engine_error)?;
    passage_checkpoint(cx, clock)?;

    let page = index
        .search_paginated(cx, literal_query.as_str(), passages.len(), 0, false)
        .map_err(passage_engine_error)?;
    passage_checkpoint(cx, clock)?;
    if !page.diagnostics.is_empty()
        || page.total_count.is_some()
        || page.doc_count != passages.len() as u64
        || page.hits.len() > passages.len()
        || page.hits.iter().any(|hit| !hit.score.is_finite())
    {
        return Err(ExperimentError::EngineFailure(
            "invalid passage search result".into(),
        ));
    }

    let Some(top_hit) = page.hits.first() else {
        let excerpt_scalars = default_opening.chars().count();
        return Ok(PassageSelectionResult {
            skill_id: skill_id.to_owned(),
            content_hash: content_hash.to_owned(),
            selection_mode: "no-match-lead-fallback".to_owned(),
            selected_heading: None,
            selected_passage_index: None,
            passage_count: passages.len(),
            excerpt: default_opening,
            excerpt_scalars,
            max_budget_scalars: max_budget,
            budget_neutral: excerpt_scalars <= max_budget,
            secrets_redacted,
        });
    };

    let idx = top_hit
        .document_id
        .strip_prefix("p-")
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(|| ExperimentError::EngineFailure("invalid passage doc_id".into()))?;
    let chosen = passages
        .get(idx)
        .ok_or_else(|| ExperimentError::EngineFailure("passage index out of bounds".into()))?;

    // Preserve a bounded lead/purpose prefix (up to 180 scalars) plus the selected heading passage
    // inside the same 700-scalar budget.
    let prefix = if lead.is_empty() && idx > 0 {
        redacted_prefix(redaction_full.as_str().trim(), 180)
    } else {
        redacted_prefix(&lead, 180)
    };
    let composed = if prefix.is_empty() {
        format!("## {}\n{}", chosen.heading, chosen.body)
    } else {
        format!("{prefix}\n\n## {}\n{}", chosen.heading, chosen.body)
    };
    let excerpt = redacted_prefix(&composed, max_budget);
    let excerpt_scalars = excerpt.chars().count();

    Ok(PassageSelectionResult {
        skill_id: skill_id.to_owned(),
        content_hash: content_hash.to_owned(),
        selection_mode: "quill-heading-passage".to_owned(),
        selected_heading: Some(chosen.heading.clone()),
        selected_passage_index: Some(chosen.passage_index),
        passage_count: passages.len(),
        excerpt,
        excerpt_scalars,
        max_budget_scalars: max_budget,
        budget_neutral: excerpt_scalars <= max_budget,
        secrets_redacted,
    })
}

// =============================================================================
// 2. Multi-Query Overflow Reciprocal-Rank Fusion (sr-roadmap-l1i.10.2)
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FusedCandidate {
    pub skill_id: String,
    pub rrf_score: f64,
    pub view_ranks: BTreeMap<String, usize>,
}

/// Fuse up to three Quill query views (`request`, `task`, `error`) using the
/// pinned Reciprocal Rank Fusion rule:
///   `score(d) = sum_v 1.0 / (60.0 + rank_v(d))`
/// where `rank_v(d) >= 1` is 1-indexed, absent hits contribute 0, identical
/// normalized views are deduplicated before fusion, ties break by stable
/// `skill_id`, and at most 254 candidates are returned.
pub fn fuse_overflow_rankings(
    views: &[(&str, &str, Vec<String>)],
) -> Result<Vec<FusedCandidate>, ExperimentError> {
    if views.is_empty() || views.len() > 3 {
        return Err(ExperimentError::InvalidInput(
            "multi-query fusion requires 1 to 3 views".into(),
        ));
    }
    let mut seen_normalized_queries = BTreeSet::new();
    let mut scores: BTreeMap<String, f64> = BTreeMap::new();
    let mut view_ranks: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();

    for (view_name, normalized_query, ranked_ids) in views {
        let norm = normalized_query.trim();
        if norm.is_empty() || !seen_normalized_queries.insert(norm.to_owned()) {
            continue;
        }
        let mut seen_in_view = BTreeSet::new();
        for (idx, skill_id) in ranked_ids.iter().take(MAX_CANDIDATES).enumerate() {
            if !seen_in_view.insert(skill_id.as_str()) {
                return Err(ExperimentError::InvalidInput(format!(
                    "duplicate skill_id {skill_id} in view {view_name}"
                )));
            }
            let rank_1 = idx + 1;
            let contrib = 1.0 / (RRF_K + rank_1 as f64);
            *scores.entry(skill_id.clone()).or_insert(0.0) += contrib;
            view_ranks
                .entry(skill_id.clone())
                .or_default()
                .insert((*view_name).to_owned(), rank_1);
        }
    }

    if scores.is_empty() {
        return Err(ExperimentError::EngineFailure("retrieval-empty".into()));
    }

    let mut fused: Vec<FusedCandidate> = scores
        .into_iter()
        .map(|(skill_id, rrf_score)| FusedCandidate {
            view_ranks: view_ranks.remove(&skill_id).unwrap_or_default(),
            skill_id,
            rrf_score,
        })
        .collect();

    fused.sort_by(|a, b| {
        b.rrf_score
            .total_cmp(&a.rrf_score)
            .then_with(|| a.skill_id.cmp(&b.skill_id))
    });
    fused.truncate(MAX_CANDIDATES);
    Ok(fused)
}

// =============================================================================
// 3. Description Overlays & Roster Description Diagnostics (sr-roadmap-l1i.10.3, .10.4)
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillDescriptionEntry {
    pub skill_id: String,
    pub invocation_name: String,
    pub content_hash: String,
    pub description: String,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DescriptionOverlaySpec {
    pub skill_id: String,
    pub expected_content_hash: String,
    pub proposed_description: String,
}

/// A local, explicitly supplied evaluation artifact. The bytes are never
/// adopted as skill files, invocation authority, or production configuration.
pub const DESCRIPTION_OVERLAY_SCHEMA: &str = "sr.description_overlay.v1";
pub const DESCRIPTION_OVERLAY_MAX_BYTES: usize = 256 * 1024;
pub const DESCRIPTION_OVERLAY_MAX_ENTRIES: usize = 128;

#[derive(Clone)]
pub struct DescriptionOverlays {
    digest: String,
    entries: Vec<DescriptionOverlaySpec>,
}

impl fmt::Debug for DescriptionOverlays {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DescriptionOverlays")
            .field("digest", &self.digest)
            .field("entries", &self.entries.len())
            .finish()
    }
}

/// Public provenance deliberately omits the private description text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescriptionOverlayTarget {
    pub skill_id: String,
    pub expected_content_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescriptionOverlayIdentity {
    pub artifact_digest: String,
    pub targets: Vec<DescriptionOverlayTarget>,
}

impl DescriptionOverlays {
    /// Reject ambiguous JSON and validate the entire bounded artifact before
    /// any source is changed in memory or any evaluation request is admitted.
    pub fn parse(bytes: &[u8]) -> Result<Self, ExperimentError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Artifact {
            schema: String,
            overlays: Vec<DescriptionOverlaySpec>,
        }
        if bytes.len() > DESCRIPTION_OVERLAY_MAX_BYTES {
            return Err(ExperimentError::InvalidInput(
                "description overlay exceeds the 262144-byte limit".into(),
            ));
        }
        let value = crate::evaluation::parse_bounded_json(bytes, 8).map_err(|_| {
            ExperimentError::InvalidInput(
                "description overlay must be bounded JSON without duplicate keys".into(),
            )
        })?;
        let artifact: Artifact = serde_json::from_value(value).map_err(|_| {
            ExperimentError::InvalidInput(
                "description overlay requires schema and overlays with exact fields".into(),
            )
        })?;
        if artifact.schema != DESCRIPTION_OVERLAY_SCHEMA
            || artifact.overlays.is_empty()
            || artifact.overlays.len() > DESCRIPTION_OVERLAY_MAX_ENTRIES
        {
            return Err(ExperimentError::InvalidInput(
                "description overlay requires sr.description_overlay.v1 and 1 to 128 entries"
                    .into(),
            ));
        }
        let mut ids = BTreeSet::new();
        for entry in &artifact.overlays {
            crate::identity::SkillId::new(entry.skill_id.clone())
                .map_err(|_| ExperimentError::InvalidInput("invalid overlay skill_id".into()))?;
            crate::identity::ContentHash::parse(entry.expected_content_hash.clone()).map_err(
                |_| {
                    ExperimentError::InvalidInput(
                        "overlay expected_content_hash must be a lowercase BLAKE3 digest".into(),
                    )
                },
            )?;
            if !ids.insert(&entry.skill_id) {
                return Err(ExperimentError::InvalidInput(
                    "description overlay repeats a skill_id".into(),
                ));
            }
            validate_proposed_description(&entry.proposed_description)?;
        }
        Ok(Self {
            digest: crate::identity::ContentHash::from_bytes(bytes)
                .as_str()
                .to_owned(),
            entries: artifact.overlays,
        })
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Versioned request identity, including edits that the stage's disclosure
    /// cap or redaction makes invisible in its outgoing request bytes.
    pub fn fingerprint_strategy(&self) -> String {
        format!("description-overlay.v1:{}", self.digest())
    }

    pub fn identity(&self) -> DescriptionOverlayIdentity {
        DescriptionOverlayIdentity {
            artifact_digest: self.digest.clone(),
            targets: self
                .entries
                .iter()
                .map(|entry| DescriptionOverlayTarget {
                    skill_id: entry.skill_id.clone(),
                    expected_content_hash: entry.expected_content_hash.clone(),
                })
                .collect(),
        }
    }

    pub(crate) fn entries(&self) -> &[DescriptionOverlaySpec] {
        &self.entries
    }
}

fn validate_proposed_description(description: &str) -> Result<&str, ExperimentError> {
    let trimmed = description.trim();
    if trimmed.is_empty() {
        return Err(ExperimentError::InvalidInput(
            "proposed_description must not be empty".into(),
        ));
    }
    let scalar_len = trimmed.chars().count();
    if scalar_len > RERANK_DESCRIPTION_SCALARS.max() {
        return Err(ExperimentError::InvalidInput(format!(
            "proposed_description has {scalar_len} scalars, exceeding RERANK_DESCRIPTION_SCALARS ({})",
            RERANK_DESCRIPTION_SCALARS.max()
        )));
    }
    Ok(trimmed)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DescriptionDiagnosticFinding {
    pub skill_id: String,
    pub invocation_name: String,
    pub kind: String,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DescriptionDiagnosticsReport {
    pub schema: String,
    pub inspected_skills: usize,
    pub findings: Vec<DescriptionDiagnosticFinding>,
    pub duplicate_wide_prefixes: usize,
    pub missing_or_short_descriptions: usize,
    pub missing_tags: usize,
}

pub fn apply_description_overlay(
    entry: &SkillDescriptionEntry,
    overlay: &DescriptionOverlaySpec,
) -> Result<SkillDescriptionEntry, ExperimentError> {
    if entry.skill_id != overlay.skill_id {
        return Err(ExperimentError::InvalidInput(
            "overlay skill_id does not match target entry".into(),
        ));
    }
    if entry.content_hash != overlay.expected_content_hash {
        return Err(ExperimentError::StaleDigest {
            skill_id: entry.skill_id.clone(),
            expected: overlay.expected_content_hash.clone(),
            actual: entry.content_hash.clone(),
        });
    }
    let trimmed = validate_proposed_description(&overlay.proposed_description)?;
    let mut updated = entry.clone();
    updated.description = redact_text(trimmed).redacted;
    Ok(updated)
}

pub fn inspect_roster_descriptions(
    entries: &[SkillDescriptionEntry],
) -> DescriptionDiagnosticsReport {
    let mut findings = Vec::new();
    let mut prefix_owners: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut missing_or_short_descriptions = 0;
    let mut missing_tags = 0;

    for entry in entries {
        let trimmed = entry.description.trim();
        let scalar_len = trimmed.chars().count();
        if scalar_len < 24 {
            missing_or_short_descriptions += 1;
            findings.push(DescriptionDiagnosticFinding {
                skill_id: entry.skill_id.clone(),
                invocation_name: entry.invocation_name.clone(),
                kind: "short-or-missing-description".into(),
                detail: format!(
                    "description has {scalar_len} scalars (< 24 minimum actionable summary)"
                ),
            });
        }
        if entry.tags.is_empty() {
            missing_tags += 1;
            findings.push(DescriptionDiagnosticFinding {
                skill_id: entry.skill_id.clone(),
                invocation_name: entry.invocation_name.clone(),
                kind: "missing-tags".into(),
                detail: "no searchable tags declared in frontmatter".into(),
            });
        }
        let wide_prefix: String = trimmed
            .chars()
            .take(160)
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if !wide_prefix.is_empty() {
            prefix_owners
                .entry(wide_prefix)
                .or_default()
                .push(entry.skill_id.clone());
        }
    }

    let mut duplicate_wide_prefixes = 0;
    for (prefix, owners) in prefix_owners {
        if owners.len() > 1 {
            duplicate_wide_prefixes += 1;
            for skill_id in &owners {
                let invocation_name = entries
                    .iter()
                    .find(|e| &e.skill_id == skill_id)
                    .map(|e| e.invocation_name.clone())
                    .unwrap_or_default();
                findings.push(DescriptionDiagnosticFinding {
                    skill_id: skill_id.clone(),
                    invocation_name,
                    kind: "duplicate-wide-prefix".into(),
                    detail: format!(
                        "shares 160-scalar wide description prefix ({} chars) with {:?}",
                        prefix.chars().count(),
                        owners
                    ),
                });
            }
        }
    }

    DescriptionDiagnosticsReport {
        schema: DESCRIPTION_DIAGNOSTICS_SCHEMA.to_owned(),
        inspected_skills: entries.len(),
        findings,
        duplicate_wide_prefixes,
        missing_or_short_descriptions,
        missing_tags,
    }
}

// =============================================================================
// 4. Suspected Coverage Gaps (`sr gaps`, sr-roadmap-l1i.10.5)
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GapObservationInput {
    pub event_id: String,
    pub decision: String,
    pub reason: String,
    pub needs_skill: Option<f64>,
    pub max_fit: Option<f64>,
    pub negative_feedback: bool,
    /// Historical metadata may not establish whether the original input was complete.
    #[serde(default)]
    pub context_complete: Option<bool>,
    pub phase: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SuspectedCoverageGap {
    pub category: String,
    pub phase: String,
    pub event_count: usize,
    pub unknown_context_events: usize,
    pub example_event_ids: Vec<String>,
    pub interpretation: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CoverageGapsReport {
    pub schema: String,
    pub total_events_inspected: usize,
    pub degraded_context_excluded: usize,
    pub unknown_context_events: usize,
    pub missing_estimate_events: usize,
    pub suspected_gap_events: usize,
    pub clusters: Vec<SuspectedCoverageGap>,
    pub notice: String,
}

/// Validate externally supplied observations before deriving any diagnostic.
/// Missing estimates stay missing; an absent fit is not a measured zero.
pub fn validate_gap_observations(events: &[GapObservationInput]) -> Result<(), ExperimentError> {
    if events.len() > crate::limits::EVALUATION_CASE_RECORDS.max() {
        return Err(ExperimentError::InvalidInput(
            "too many gap observations".into(),
        ));
    }
    let mut ids = BTreeSet::new();
    for event in events {
        let bounded = |text: &str, max: usize| {
            !text.trim().is_empty()
                && text.chars().count() <= max
                && !text.chars().any(char::is_control)
        };
        if !bounded(&event.event_id, 256)
            || !ids.insert(&event.event_id)
            || !matches!(
                event.decision.as_str(),
                "ranked" | "explicit" | "abstain" | "unavailable"
            )
            || !bounded(&event.reason, 256)
            || event
                .phase
                .as_deref()
                .is_some_and(|phase| !bounded(phase, 64))
            || [event.needs_skill, event.max_fit]
                .into_iter()
                .flatten()
                .any(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err(ExperimentError::InvalidInput(
                "gap observations require unique bounded identities, valid decisions, and estimates in [0, 1]".into(),
            ));
        }
    }
    Ok(())
}

pub fn analyze_coverage_gaps(events: &[GapObservationInput]) -> CoverageGapsReport {
    let mut degraded_context_excluded = 0;
    let mut unknown_context_events = 0;
    let mut missing_estimate_events = 0;
    let mut suspected_gap_events = 0;
    let mut grouped: BTreeMap<(String, String), (Vec<String>, usize)> = BTreeMap::new();

    for ev in events {
        if ev.context_complete == Some(false) {
            degraded_context_excluded += 1;
            continue;
        }
        if ev.context_complete.is_none() {
            unknown_context_events += 1;
        }
        if ev.decision == "abstain" && (ev.needs_skill.is_none() || ev.max_fit.is_none()) {
            missing_estimate_events += 1;
        }
        let high_need_low_fit = ev.decision == "abstain"
            && ev.context_complete == Some(true)
            && ev
                .needs_skill
                .is_some_and(|need| (0.50..=1.0).contains(&need))
            && ev.max_fit.is_some_and(|fit| (0.0..0.30).contains(&fit));
        let retrieval_miss = ev.reason == "retrieval-empty";
        let explicit_miss = ev.negative_feedback;

        let category = if retrieval_miss {
            Some("lexical-overflow-miss")
        } else if high_need_low_fit {
            Some("high-need-no-fitting-candidate")
        } else if explicit_miss {
            Some("judged-not-useful-or-missing-alternative")
        } else {
            None
        };

        if let Some(cat) = category {
            suspected_gap_events += 1;
            let phase = ev.phase.clone().unwrap_or_else(|| "unspecified".into());
            let (ids, unknown) = grouped.entry((cat.to_owned(), phase)).or_default();
            ids.push(ev.event_id.clone());
            *unknown += usize::from(ev.context_complete.is_none());
        }
    }

    let clusters = grouped
        .into_iter()
        .map(|((category, phase), (mut ids, unknown_context_events))| {
            let event_count = ids.len();
            ids.truncate(5);
            SuspectedCoverageGap {
                category,
                phase,
                event_count,
                unknown_context_events,
                example_event_ids: ids,
                interpretation:
                    "Suspected coverage or retrieval gap; verify against full visible roster before authoring a new skill."
                        .into(),
            }
        })
        .collect();

    CoverageGapsReport {
        schema: GAPS_SCHEMA.to_owned(),
        total_events_inspected: events.len(),
        degraded_context_excluded,
        unknown_context_events,
        missing_estimate_events,
        suspected_gap_events,
        clusters,
        notice:
            "Suspected gaps are diagnostic signals, not proof that a skill is missing. Unknown context is reported separately; high-need/low-fit claims require complete context and both measured estimates."
                .into(),
    }
}

// =============================================================================
// 5. Historical Inspection Model (sr-roadmap-l1i.10.6..10.8)
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TuiCandidateRow {
    pub rank: usize,
    pub skill_id: String,
    pub invocation_name: Option<String>,
    pub rank_score: Option<f64>,
    pub fit: Option<f64>,
    pub source: String,
    pub content_hash: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TuiState {
    pub event_id: Option<String>,
    pub recorded_at_unix_ms: Option<u64>,
    pub decision: String,
    pub reason: String,
    pub phase: Option<String>,
    pub needs_skill: Option<f64>,
    #[serde(default)]
    pub context_complete: Option<bool>,
    pub choice_confidence: Option<f64>,
    pub freshness: String,
    pub watch_enabled: bool,
    pub show_evidence: bool,
    pub active_generation: u64,
    pub last_refresh_ms: u64,
    pub selected_skill: Option<TuiCandidateRow>,
    pub candidates: Vec<TuiCandidateRow>,
}

impl Default for TuiState {
    fn default() -> Self {
        Self::empty()
    }
}

impl TuiState {
    /// Missing evidence is unavailable, never an example recommendation.
    pub fn empty() -> Self {
        Self {
            event_id: None,
            recorded_at_unix_ms: None,
            decision: "unavailable".into(),
            reason: "no-recorded-ranking".into(),
            phase: None,
            needs_skill: None,
            context_complete: None,
            choice_confidence: None,
            freshness: "unknown".into(),
            watch_enabled: false,
            show_evidence: false,
            active_generation: 1,
            last_refresh_ms: 0,
            selected_skill: None,
            candidates: Vec::new(),
        }
    }

    /// Bounded historical inspection text; this does not operate a terminal.
    pub fn render_inline(&self, max_rows: usize) -> Vec<String> {
        let cap = max_rows.clamp(3, 9);
        let clean =
            |text: &str| crate::output::table::sanitize_terminal_text(text).replace('\n', " ");
        let metric = |value: Option<f64>| match value {
            Some(value) if value.is_finite() && (0.0..=1.0).contains(&value) => {
                format!("{value:.2}")
            }
            _ => "unknown".into(),
        };
        let mut lines = Vec::with_capacity(cap);
        lines.push(format!(
            "SkillRanker history [decision={} phase={} freshness={}]",
            clean(&self.decision),
            clean(self.phase.as_deref().unwrap_or("unknown")),
            clean(&self.freshness),
        ));
        if cap >= 4 {
            lines.push(format!(
                "Recorded gate={} choice_confidence={}",
                metric(self.needs_skill),
                metric(self.choice_confidence),
            ));
        }
        if self.show_evidence && cap >= 5 {
            lines.push(format!(
                "Event={} recorded_at={} reason={} context={}",
                clean(self.event_id.as_deref().unwrap_or("unknown")),
                self.recorded_at_unix_ms
                    .map_or_else(|| "unknown".into(), |time| time.to_string()),
                clean(&self.reason),
                match self.context_complete {
                    Some(true) => "complete",
                    Some(false) => "incomplete",
                    None => "unknown",
                },
            ));
        }
        let body_slots = cap.saturating_sub(lines.len() + 1);
        for candidate in self.candidates.iter().take(body_slots.min(5)) {
            let target = candidate.invocation_name.as_deref().map_or_else(
                || format!("unresolved ({})", clean(&candidate.skill_id)),
                clean,
            );
            let marker = if self
                .selected_skill
                .as_ref()
                .is_some_and(|selected| selected.skill_id == candidate.skill_id)
            {
                "*"
            } else {
                " "
            };
            lines.push(format!(
                "{marker}[{}] {} score={} fit={} ({})",
                candidate.rank,
                target,
                metric(candidate.rank_score),
                metric(candidate.fit),
                clean(&candidate.source),
            ));
        }
        if self.candidates.is_empty() && lines.len() + 1 < cap {
            lines.push("No recorded candidates".into());
        }
        while lines.len() + 1 < cap {
            lines.push(String::from("  ---"));
        }
        lines.push(String::from(
            "Keys: [1-5] select historical reference  [e] evidence  [q] quit; no skill execution",
        ));
        lines.truncate(cap);
        lines
    }

    /// Select only a recorded rank with an exact historical snapshot binding.
    /// The protected ledger reader supplies names and hashes only for matches.
    /// Selection and quit end the script; neither changes terminal state.
    pub fn handle_key(&mut self, key: char, _now_ms: u64) -> bool {
        match key {
            '1'..='5' => {
                if !matches!(self.decision.as_str(), "ranked" | "explicit")
                    || !self.event_id.as_ref().is_some_and(|id| !id.is_empty())
                {
                    return false;
                }
                let rank = (key as usize) - ('0' as usize);
                let mut matches = self.candidates.iter().filter(|row| row.rank == rank);
                let Some(candidate) = matches.next() else {
                    return false;
                };
                if matches.next().is_some()
                    || candidate.skill_id.is_empty()
                    || !candidate
                        .invocation_name
                        .as_ref()
                        .is_some_and(|name| !name.is_empty())
                    || !candidate
                        .content_hash
                        .as_ref()
                        .is_some_and(|hash| !hash.is_empty())
                {
                    return false;
                }
                self.selected_skill = Some(candidate.clone());
                true
            }
            'w' => {
                self.watch_enabled = !self.watch_enabled;
                false
            }
            'e' => {
                self.show_evidence = !self.show_evidence;
                false
            }
            'q' => true,
            _ => false,
        }
    }

    /// Replace all historical evidence after one bounded refresh. A new
    /// abstention or failed read must not retain the previous candidates.
    pub fn apply_refreshed_state(
        &mut self,
        generation: u64,
        now_ms: u64,
        mut next: Self,
    ) -> Result<bool, &'static str> {
        if generation <= self.active_generation {
            return Err("stale-generation-ignored");
        }
        next.watch_enabled = self.watch_enabled;
        next.show_evidence = self.show_evidence;
        next.selected_skill = None;
        next.active_generation = generation;
        next.last_refresh_ms = now_ms;
        *self = next;
        Ok(true)
    }

    /// Model-only row update fencing. Row-only
    /// updates cannot inherit a previous event's verified snapshot binding.
    pub fn apply_watch_update(
        &mut self,
        candidate_generation: u64,
        now_ms: u64,
        new_candidates: Vec<TuiCandidateRow>,
    ) -> Result<bool, &'static str> {
        if !self.watch_enabled {
            return Ok(false);
        }
        if now_ms.saturating_sub(self.last_refresh_ms) < MIN_WATCH_INTERVAL_MS {
            return Ok(false);
        }
        if candidate_generation <= self.active_generation {
            return Err("stale-generation-ignored");
        }
        self.active_generation = candidate_generation;
        self.last_refresh_ms = now_ms;
        self.selected_skill = None;
        self.event_id = None;
        self.recorded_at_unix_ms = None;
        self.phase = None;
        self.needs_skill = None;
        self.context_complete = None;
        self.choice_confidence = None;
        self.candidates = new_candidates;
        self.freshness = "unverified-update".into();
        Ok(true)
    }
}

/// Validate before any history read. Interactive refresh/watch belong to the
/// optional terminal driver and cannot be simulated by a headless key script.
pub fn validate_tui_headless_input(
    headless_keys: Option<&str>,
    max_rows: usize,
) -> Result<&str, ExperimentError> {
    let keys = headless_keys.ok_or_else(|| {
        ExperimentError::InvalidInput("headless inspection requires explicit --keys".into())
    })?;
    if !(3..=9).contains(&max_rows) {
        return Err(ExperimentError::InvalidInput(
            "--rows must be an integer from 3 to 9".into(),
        ));
    }
    if keys.len() > 1_024 {
        return Err(ExperimentError::InvalidInput(
            "--keys exceeds the 1024-byte headless input limit".into(),
        ));
    }
    if keys.contains(['r', 'w']) {
        return Err(ExperimentError::InvalidInput(
            "refresh and watch are unavailable in headless inspection; run sr tui again to read newer history"
                .into(),
        ));
    }
    if keys
        .chars()
        .any(|key| !matches!(key, '1'..='5' | 'e' | 'q'))
    {
        return Err(ExperimentError::InvalidInput(
            "--keys accepts only 1-5, e (evidence), and q (quit)".into(),
        ));
    }
    Ok(keys)
}

pub fn run_tui_session(
    is_tty: bool,
    headless_keys: Option<&str>,
    max_rows: usize,
) -> Result<Value, ExperimentError> {
    run_tui_session_with_state(is_tty, headless_keys, max_rows, None)
}

pub fn run_tui_session_with_state(
    _is_tty: bool,
    headless_keys: Option<&str>,
    max_rows: usize,
    initial_state: Option<TuiState>,
) -> Result<Value, ExperimentError> {
    let keys = validate_tui_headless_input(headless_keys, max_rows)?;
    let mut state = initial_state.unwrap_or_default();
    // An injected state cannot claim selection or active background work that
    // this headless invocation has not performed.
    state.selected_skill = None;
    state.watch_enabled = false;
    for key in keys.chars() {
        if state.handle_key(key, 0) {
            break;
        }
    }
    Ok(tui_session_document(&state, max_rows, "headless", None))
}

/// Terminal cleanup is measured by the optional driver, never by the reducer.
/// A headless caller supplies None because it never changes terminal modes.
pub(crate) fn tui_session_document(
    state: &TuiState,
    max_rows: usize,
    mode: &str,
    terminal_state_restored: Option<bool>,
) -> Value {
    let rendered_lines = state.render_inline(max_rows);
    json!({
        "schema": TUI_SCHEMA,
        "mode": mode,
        "historical": true,
        "actionable": false,
        "event_id": state.event_id,
        "recorded_at_unix_ms": state.recorded_at_unix_ms,
        "decision": state.decision,
        "reason": state.reason,
        "phase": state.phase,
        "needs_skill": state.needs_skill,
        "context_complete": state.context_complete,
        "choice_confidence": state.choice_confidence,
        "freshness": state.freshness,
        "row_count": rendered_lines.len(),
        "max_rows": max_rows,
        "rendered_lines": rendered_lines,
        "selected_skill": state.selected_skill,
        "candidates": state.candidates,
        "watch_enabled": state.watch_enabled,
        "show_evidence": state.show_evidence,
        "active_generation": state.active_generation,
        "terminal_state_changed": terminal_state_restored.is_some(),
        "terminal_state_restored": terminal_state_restored,
        "loader_executed": false,
    })
}

pub fn p9_experiment_dispositions() -> Value {
    json!({
        "schema": EXPERIMENTS_GATE_SCHEMA,
        "phase": "P9",
        "experiments": [
            {
                "id": "p9_quill_passages",
                "bead": "sr-roadmap-l1i.10.1",
                "disposition": "implemented-opt-in-evaluation",
                "default_production_selector_changed": false,
                "budget_neutral": true,
                "summary": "Heading-delimited Quill passage retrieval within chosen skills under strict 700-scalar rerank body budget with opening-excerpt fallback."
            },
            {
                "id": "p9_multi_query_fusion",
                "bead": "sr-roadmap-l1i.10.2",
                "disposition": "implemented-opt-in-evaluation",
                "default_production_selector_changed": false,
                "budget_neutral": true,
                "summary": "Up to 3 deduplicated Quill query views fused via pinned RRF 1/(60 + rank_v) within shared 254-candidate cap."
            },
            {
                "id": "p9_description_overlays",
                "bead": "sr-roadmap-l1i.10.3",
                "disposition": "implemented-opt-in-evaluation",
                "default_production_selector_changed": false,
                "budget_neutral": true,
                "summary": "sr eval --online --description-overlay compares digest-bound descriptions on the same judged cases with fresh requests, shared budgets, and no skill-file mutation."
            },
            {
                "id": "p9_description_diagnostics_and_gaps",
                "bead": "sr-roadmap-l1i.10.4",
                "disposition": "shipped-cli-diagnostics",
                "default_production_selector_changed": false,
                "budget_neutral": true,
                "summary": "`sr doctor --descriptions` and `sr gaps` report duplicate 160-scalar wide prefixes, missing metadata, and suspected coverage gaps."
            },
            {
                "id": "p9_frankentui",
                "bead": "sr-roadmap-l1i.10.7",
                "disposition": if cfg!(all(feature = "tui", unix)) {
                    "interactive-historical-inspection"
                } else {
                    "headless-historical-inspection"
                },
                "interactive_tui_available": cfg!(all(feature = "tui", unix)),
                "default_production_selector_changed": false,
                "budget_neutral": true,
                "summary": "Explicit --keys inspects recorded history. Optional tui builds provide controlling-terminal refresh/watch and measured cleanup. All selections are snapshot-bound historical references."
            }
        ]
    })
}
