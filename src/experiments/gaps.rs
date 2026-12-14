//! Local lexical analysis of explicitly supplied, short-lived gap examples.
//!
//! Metadata determines which observations warrant review. Private prose enters
//! only through the separate opt-in evidence file, is redacted before indexing,
//! and is never recovered from event IDs or written to persistent storage.

pub mod replay;

use super::{
    ExperimentError, GapObservationInput, analyze_coverage_gaps, validate_gap_observations,
};
use crate::context::tool::head_tail_truncate;
use crate::output::table::sanitize_terminal_text;
use crate::privacy::redaction::Redactor;
use crate::roster::retrieval::{MAX_QUERY_TERMS, QueryInput, RetrievalBudget, compile_query};
use crate::runtime::EntryClock;
use asupersync::Cx;
use frankensearch_core::IndexableDocument;
use frankensearch_quill::{
    Analyzer, QuillConfig, QuillIndex, QuillIndexError,
    scribe::{FrankensearchTokenizer, TokenAnalyzer},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const GAP_TEXT_SCHEMA_VERSION: u32 = 1;
pub const GAP_LEXICAL_SCHEMA: &str = "sr.gap_example_analysis.v1";
pub const GAP_LEXICAL_ALGORITHM: &str = "quill-mutual-neighbors-token-jaccard-v1";
pub const MAX_EVIDENCE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub const MAX_EXAMPLES: usize = 1_000;
pub const MAX_EXCERPT_SCALARS: usize = 4_096;
pub const MAX_DISPLAY_EXCERPT_SCALARS: usize = 512;
pub const MAX_NEIGHBORS: usize = 5;
pub const MAX_NEIGHBOR_SKILLS: usize = 10_000;
const MAX_SKILL_FIELD_BYTES: usize = 256 * 1024;
const MAX_SKILL_LABEL_SCALARS: usize = 128;
const MAX_SKILL_DESCRIPTION_SCALARS: usize = 256;
const MAX_SHARED_TERMS: usize = 8;
const MIN_SHARED_TERMS: usize = 2;
const MIN_TOKEN_JACCARD: f64 = 0.25;
const MAX_TOTAL_QUERY_FUEL: u64 = 8_000_000;
const EXAMPLE_KIND: &str = "srgapexamplekind";
const SKILL_KIND: &str = "srgapskillkind";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GapTextExample {
    pub event_id: String,
    pub excerpt: String,
    pub captured_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
}

impl fmt::Debug for GapTextExample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GapTextExample(<private>)")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GapTextEvidence {
    pub schema_version: u32,
    pub examples: Vec<GapTextExample>,
}

impl GapTextEvidence {
    /// Parse a bounded opt-in artifact, rejecting duplicate JSON keys as well
    /// as repeated event identities. Diagnostics never quote supplied prose.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, ExperimentError> {
        if bytes.len() > MAX_EVIDENCE_BYTES {
            return Err(invalid("gap example artifact exceeds its 16 MiB limit"));
        }
        let value = crate::evaluation::parse_bounded_json(bytes, 16)
            .map_err(|_| invalid("invalid or duplicate-key gap example JSON"))?;
        let evidence: Self = serde_json::from_value(value)
            .map_err(|_| invalid("invalid gap example artifact schema"))?;
        evidence.validate()?;
        Ok(evidence)
    }

    fn validate(&self) -> Result<(), ExperimentError> {
        if self.schema_version != GAP_TEXT_SCHEMA_VERSION || self.examples.len() > MAX_EXAMPLES {
            return Err(invalid(
                "gap examples require schema 1 and at most 1000 records",
            ));
        }
        let mut ids = BTreeSet::new();
        let mut bytes = 0usize;
        for example in &self.examples {
            bytes = bytes
                .saturating_add(example.event_id.len())
                .saturating_add(example.excerpt.len());
            if !valid_identity(&example.event_id) || !ids.insert(&example.event_id) {
                return Err(invalid(
                    "gap examples require unique bounded event identities",
                ));
            }
            if example
                .excerpt
                .chars()
                .take(MAX_EXCERPT_SCALARS + 1)
                .count()
                > MAX_EXCERPT_SCALARS
                || bytes > MAX_EVIDENCE_BYTES
            {
                return Err(invalid(
                    "gap example text exceeds its 4096-scalar or aggregate byte limit",
                ));
            }
            if !example
                .expires_at_unix_ms
                .checked_sub(example.captured_at_unix_ms)
                .is_some_and(|duration| duration > 0 && duration <= MAX_RETENTION_MS)
            {
                return Err(invalid(
                    "gap examples require a positive expiry of at most seven days",
                ));
            }
        }
        Ok(())
    }
}

/// The caller supplies the explicitly authorized current roster. These are
/// lexical review neighbors, never historical availability or executable targets.
#[derive(Clone)]
pub struct GapNeighborSkill {
    pub skill_id: String,
    pub invocation_name: String,
    pub content_hash: String,
    pub description: String,
}

impl fmt::Debug for GapNeighborSkill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GapNeighborSkill(<private>)")
    }
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct GapExampleCoverage {
    pub supplied_examples: usize,
    pub matched_examples: usize,
    pub unmatched_examples: usize,
    pub expired_examples: usize,
    pub non_gap_examples: usize,
    pub degraded_context_examples: usize,
    pub empty_examples: usize,
    pub missing_text_events: usize,
    pub analyzed_examples: usize,
    pub redactions: usize,
    pub truncated_examples: usize,
    pub query_truncated_examples: usize,
    pub unknown_context_examples: usize,
    pub roster_skills_indexed: usize,
    pub roster_redactions: usize,
    pub roster_text_truncated: usize,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct GapExampleNeighbor {
    pub event_id: String,
    /// Quill's local BM25 score, not a usefulness probability.
    pub lexical_score: f64,
    pub shared_terms: usize,
    pub jaccard: f64,
    pub mutual: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct GapSkillNeighbor {
    pub skill_id: String,
    pub invocation_name: String,
    pub content_hash: String,
    pub description_excerpt: String,
    pub lexical_score: f64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct AnalyzedGapExample {
    pub event_id: String,
    pub category: String,
    pub phase: String,
    pub context_complete: Option<bool>,
    pub excerpt: String,
    pub captured_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    pub redactions: usize,
    pub excerpt_truncated: bool,
    pub query_truncated: bool,
    pub neighbors: Vec<GapExampleNeighbor>,
    pub skill_neighbors: Vec<GapSkillNeighbor>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct GapTopicCluster {
    pub cluster_id: String,
    /// All members, independent of the older metadata summary's five-ID cap.
    pub event_ids: Vec<String>,
    /// Bounded repeated content terms from already-redacted indexed examples.
    pub shared_terms: Vec<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct GapLexicalLimits {
    pub max_examples: usize,
    pub max_excerpt_scalars: usize,
    pub displayed_excerpt_scalars: usize,
    pub max_retention_ms: u64,
    pub neighbors_per_example: usize,
    pub minimum_shared_terms: usize,
    pub minimum_token_jaccard: f64,
    pub aggregate_query_fuel: u64,
    pub query_fuel_per_search: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct GapLexicalReport {
    pub schema: String,
    pub actionable: bool,
    pub as_of_unix_ms: u64,
    pub algorithm: String,
    pub limits: GapLexicalLimits,
    pub evidence: GapExampleCoverage,
    pub examples: Vec<AnalyzedGapExample>,
    pub clusters: Vec<GapTopicCluster>,
    pub unclustered_event_ids: Vec<String>,
    pub notice: String,
}

struct PreparedExample {
    report: AnalyzedGapExample,
    text: String,
    query_source: String,
    terms: BTreeSet<String>,
}

struct PreparedSkill {
    report: GapSkillNeighbor,
    text: String,
}

fn invalid(message: &str) -> ExperimentError {
    ExperimentError::InvalidInput(message.to_owned())
}

fn valid_identity(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

fn checkpoint(cx: &Cx, clock: &EntryClock) -> Result<(), ExperimentError> {
    cx.checkpoint().map_err(|_| ExperimentError::Cancelled)?;
    clock
        .admit_new_work()
        .map_err(|_| ExperimentError::Cancelled)?;
    Ok(())
}

fn engine_error(error: QuillIndexError) -> ExperimentError {
    match error {
        QuillIndexError::Cancelled { .. } => ExperimentError::Cancelled,
        QuillIndexError::QueryFuelExhausted { .. } => {
            ExperimentError::EngineFailure("gap analysis exhausted its bounded query fuel".into())
        }
        _ => ExperimentError::EngineFailure("bounded gap analysis failed".into()),
    }
}

fn redact_whole(text: &str) -> Result<(String, usize), ExperimentError> {
    let redacted = Redactor::default()
        .redact_field(text)
        .map_err(|_| invalid("gap example or skill text could not be safely redacted"))?;
    let count = redacted.redaction_count();
    let sanitized = sanitize_terminal_text(redacted.as_str());
    // Removing a terminal escape can join fragments into a newly recognizable
    // secret. Recheck after sanitization, still before any truncation/indexing.
    let redacted = Redactor::default()
        .redact_field(&sanitized)
        .map_err(|_| invalid("sanitized gap text could not be safely redacted"))?;
    Ok((
        redacted.as_str().to_owned(),
        count + redacted.redaction_count(),
    ))
}

/// A fixed, versioned lexical filter; it does not claim semantic similarity.
/// Redaction/omission markers and generic English glue cannot create a topic.
fn content_term(term: &str) -> bool {
    term.chars().count() >= 2
        && !matches!(
            term,
            "a" | "an"
                | "and"
                | "are"
                | "as"
                | "at"
                | "be"
                | "been"
                | "but"
                | "by"
                | "can"
                | "could"
                | "did"
                | "do"
                | "does"
                | "for"
                | "from"
                | "had"
                | "has"
                | "have"
                | "how"
                | "if"
                | "in"
                | "into"
                | "is"
                | "it"
                | "its"
                | "me"
                | "my"
                | "of"
                | "on"
                | "or"
                | "our"
                | "please"
                | "should"
                | "some"
                | "than"
                | "that"
                | "the"
                | "their"
                | "them"
                | "then"
                | "there"
                | "these"
                | "they"
                | "this"
                | "to"
                | "use"
                | "using"
                | "was"
                | "we"
                | "were"
                | "what"
                | "when"
                | "where"
                | "which"
                | "while"
                | "will"
                | "with"
                | "would"
                | "you"
                | "your"
                | "redacted"
                | "omitted"
                | "srgapexamplekind"
                | "srgapskillkind"
        )
}

fn content_terms(text: &str) -> (BTreeSet<String>, String) {
    let mut terms = BTreeSet::new();
    let mut original_spellings = Vec::new();
    FrankensearchTokenizer::default().analyze(Analyzer::FrankensearchDefault, text, &mut |token| {
        if content_term(&token.text) && terms.insert(token.text.clone()) {
            // Preserve original spelling for the shared literal compiler;
            // re-analyzing an already-normalized Unicode token can change it.
            original_spellings.push(&text[token.offset_from..token.offset_to]);
        }
    });
    (terms, original_spellings.join(" "))
}

fn prepare_examples(
    cx: &Cx,
    clock: &EntryClock,
    now: u64,
    observations: &[GapObservationInput],
    input: &GapTextEvidence,
    coverage: &mut GapExampleCoverage,
) -> Result<Vec<PreparedExample>, ExperimentError> {
    validate_gap_observations(observations)?;
    input.validate()?;
    let observations: BTreeMap<_, _> = observations
        .iter()
        .map(|event| (event.event_id.as_str(), event))
        .collect();
    let mut suspect_count = 0usize;
    let mut categories = BTreeMap::new();
    for event in observations.values() {
        checkpoint(cx, clock)?;
        // Invoke the existing classifier on each complete observation. Its
        // aggregate example-ID cap must not truncate analysis membership.
        if let Some(group) = analyze_coverage_gaps(std::slice::from_ref(*event))
            .clusters
            .into_iter()
            .next()
        {
            suspect_count += 1;
            categories.insert(event.event_id.as_str(), group.category);
        }
    }
    coverage.supplied_examples = input.examples.len();
    let mut prepared = Vec::new();
    for example in &input.examples {
        checkpoint(cx, clock)?;
        if example.captured_at_unix_ms > now {
            return Err(invalid("gap example capture time is in the future"));
        }
        let Some(event) = observations.get(example.event_id.as_str()) else {
            coverage.unmatched_examples += 1;
            continue;
        };
        coverage.matched_examples += 1;
        if example.expires_at_unix_ms <= now {
            coverage.expired_examples += 1;
            continue;
        }
        if event.context_complete == Some(false) {
            coverage.degraded_context_examples += 1;
            continue;
        }
        let Some(category) = categories.get(example.event_id.as_str()) else {
            coverage.non_gap_examples += 1;
            continue;
        };
        let (text, redactions) = redact_whole(&example.excerpt)?;
        coverage.redactions += redactions;
        let (terms, query_source) = content_terms(&text);
        if terms.is_empty() {
            coverage.empty_examples += 1;
            continue;
        }
        let truncated = text.chars().count() > MAX_DISPLAY_EXCERPT_SCALARS;
        coverage.truncated_examples += usize::from(truncated);
        coverage.unknown_context_examples += usize::from(event.context_complete.is_none());
        prepared.push(PreparedExample {
            report: AnalyzedGapExample {
                event_id: event.event_id.clone(),
                category: category.clone(),
                phase: event.phase.clone().unwrap_or_else(|| "unspecified".into()),
                context_complete: event.context_complete,
                excerpt: head_tail_truncate(&text, MAX_DISPLAY_EXCERPT_SCALARS),
                captured_at_unix_ms: example.captured_at_unix_ms,
                expires_at_unix_ms: example.expires_at_unix_ms,
                redactions,
                excerpt_truncated: truncated,
                query_truncated: false,
                neighbors: Vec::new(),
                skill_neighbors: Vec::new(),
            },
            text,
            query_source,
            terms,
        });
    }
    // Index/order identities are independent of supplied artifact order.
    prepared.sort_by(|left, right| left.report.event_id.cmp(&right.report.event_id));
    coverage.analyzed_examples = prepared.len();
    coverage.missing_text_events = suspect_count.saturating_sub(prepared.len());
    Ok(prepared)
}

fn prepare_skills(
    cx: &Cx,
    clock: &EntryClock,
    skills: &[GapNeighborSkill],
    coverage: &mut GapExampleCoverage,
) -> Result<Vec<PreparedSkill>, ExperimentError> {
    if skills.len() > MAX_NEIGHBOR_SKILLS {
        return Err(invalid("gap neighbor roster exceeds 10000 skills"));
    }
    let mut ids = BTreeSet::new();
    let mut bytes = 0usize;
    let mut prepared = Vec::new();
    for skill in skills {
        checkpoint(cx, clock)?;
        bytes = bytes
            .saturating_add(skill.invocation_name.len())
            .saturating_add(skill.description.len());
        if !valid_identity(&skill.skill_id)
            || !valid_identity(&skill.content_hash)
            || !ids.insert(&skill.skill_id)
            || skill.invocation_name.len() > MAX_SKILL_FIELD_BYTES
            || skill.description.len() > MAX_SKILL_FIELD_BYTES
            || bytes > MAX_EVIDENCE_BYTES
        {
            return Err(invalid(
                "gap neighbor roster requires unique bounded identities and text",
            ));
        }
        // Redact entire bounded fields before either index or display cuts.
        let (name, name_redactions) = redact_whole(&skill.invocation_name)?;
        let (description, description_redactions) = redact_whole(&skill.description)?;
        coverage.roster_redactions += name_redactions + description_redactions;
        coverage.roster_text_truncated +=
            usize::from(name.chars().count() > MAX_SKILL_LABEL_SCALARS)
                + usize::from(description.chars().count() > MAX_EXCERPT_SCALARS);
        let name = head_tail_truncate(&name, MAX_SKILL_LABEL_SCALARS);
        let description = head_tail_truncate(&description, MAX_EXCERPT_SCALARS);
        prepared.push(PreparedSkill {
            report: GapSkillNeighbor {
                skill_id: skill.skill_id.clone(),
                invocation_name: name.clone(),
                content_hash: skill.content_hash.clone(),
                description_excerpt: head_tail_truncate(
                    &description,
                    MAX_SKILL_DESCRIPTION_SCALARS,
                ),
                lexical_score: 0.0,
            },
            text: format!("{name}\n{description}"),
        });
    }
    prepared.sort_by(|left, right| left.report.skill_id.cmp(&right.report.skill_id));
    Ok(prepared)
}

fn search(
    cx: &Cx,
    clock: &EntryClock,
    index: &QuillIndex,
    query: &str,
    kind: &str,
    limit: usize,
    document_count: usize,
) -> Result<Vec<(String, f64)>, ExperimentError> {
    checkpoint(cx, clock)?;
    // The title contains only our fixed type marker. Untrusted content can
    // never create this field constraint; query terms are escaped literals.
    let filtered = format!("title:\"{kind}\" AND ({query})");
    let page = index
        .search_paginated(cx, &filtered, limit, 0, false)
        .map_err(engine_error)?;
    checkpoint(cx, clock)?;
    if !page.diagnostics.is_empty()
        || page.total_count.is_some()
        || page.doc_count != document_count as u64
        || page.hits.len() > limit
        || page.hits.iter().any(|hit| !hit.score.is_finite())
    {
        return Err(ExperimentError::EngineFailure(
            "invalid gap search result".into(),
        ));
    }
    let mut seen = BTreeSet::new();
    if page
        .hits
        .iter()
        .any(|hit| !seen.insert(hit.document_id.as_str()))
    {
        return Err(ExperimentError::EngineFailure(
            "duplicate gap search result".into(),
        ));
    }
    Ok(page
        .hits
        .iter()
        .map(|hit| (hit.document_id.clone(), f64::from(hit.score)))
        .collect())
}

fn topic_clusters(examples: &mut [PreparedExample]) -> (Vec<GapTopicCluster>, Vec<String>) {
    let positions: BTreeMap<_, _> = examples
        .iter()
        .enumerate()
        .map(|(index, example)| (example.report.event_id.clone(), index))
        .collect();
    let selected: Vec<BTreeSet<_>> = examples
        .iter()
        .map(|example| {
            example
                .report
                .neighbors
                .iter()
                .map(|neighbor| neighbor.event_id.clone())
                .collect()
        })
        .collect();
    let mut edges = vec![Vec::new(); examples.len()];
    for (index, example) in examples.iter_mut().enumerate() {
        for neighbor in &mut example.report.neighbors {
            let other = positions[&neighbor.event_id];
            neighbor.mutual = selected[other].contains(&example.report.event_id);
            if neighbor.mutual
                && neighbor.shared_terms >= MIN_SHARED_TERMS
                && neighbor.jaccard >= MIN_TOKEN_JACCARD
            {
                edges[index].push(other);
            }
        }
    }
    let mut visited = BTreeSet::new();
    let mut clusters = Vec::new();
    let mut unclustered = Vec::new();
    for start in 0..examples.len() {
        if !visited.insert(start) {
            continue;
        }
        let mut members = vec![start];
        let mut cursor = 0;
        while cursor < members.len() {
            for &neighbor in &edges[members[cursor]] {
                if visited.insert(neighbor) {
                    members.push(neighbor);
                }
            }
            cursor += 1;
        }
        if members.len() == 1 {
            unclustered.push(examples[start].report.event_id.clone());
            continue;
        }
        members.sort_unstable();
        let mut repeated = BTreeMap::<String, usize>::new();
        for &member in &members {
            for term in &examples[member].terms {
                if term.chars().count() <= 64 {
                    *repeated.entry(term.clone()).or_default() += 1;
                }
            }
        }
        let mut repeated: Vec<_> = repeated
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .collect();
        repeated.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
        clusters.push(GapTopicCluster {
            cluster_id: format!("gap-topic-{}", clusters.len() + 1),
            event_ids: members
                .into_iter()
                .map(|member| examples[member].report.event_id.clone())
                .collect(),
            shared_terms: repeated
                .into_iter()
                .take(MAX_SHARED_TERMS)
                .map(|(term, _)| term)
                .collect(),
        });
    }
    (clusters, unclustered)
}

/// Analyze explicit evidence with one bounded in-memory Quill index. The
/// supplied time is sampled once by the caller; no mutable clock, filesystem,
/// network, configuration, or ledger state is consulted by the analysis.
pub async fn analyze_gap_examples(
    cx: &Cx,
    clock: &EntryClock,
    now_unix_ms: u64,
    observations: &[GapObservationInput],
    evidence: &GapTextEvidence,
    skills: &[GapNeighborSkill],
) -> Result<GapLexicalReport, ExperimentError> {
    checkpoint(cx, clock)?;
    let mut coverage = GapExampleCoverage::default();
    let mut examples = prepare_examples(
        cx,
        clock,
        now_unix_ms,
        observations,
        evidence,
        &mut coverage,
    )?;
    let skills = prepare_skills(cx, clock, skills, &mut coverage)?;
    let searches = examples
        .len()
        .saturating_mul(1 + usize::from(!skills.is_empty()));
    let budget = RetrievalBudget::default();
    let fuel = (MAX_TOTAL_QUERY_FUEL / searches.max(1) as u64).min(budget.query_fuel);
    if !examples.is_empty() {
        let mut docs = Vec::with_capacity(examples.len() + skills.len());
        let mut example_ids = BTreeMap::new();
        let mut skill_ids = BTreeMap::new();
        let mut document_bytes = 0usize;
        for (index, example) in examples.iter().enumerate() {
            let id = format!("e-{index:04}");
            document_bytes =
                document_bytes.saturating_add(id.len() + example.text.len() + EXAMPLE_KIND.len());
            example_ids.insert(id.clone(), index);
            docs.push(IndexableDocument::new(id, example.text.clone()).with_title(EXAMPLE_KIND));
        }
        for (index, skill) in skills.iter().enumerate() {
            let id = format!("s-{index:05}");
            document_bytes =
                document_bytes.saturating_add(id.len() + skill.text.len() + SKILL_KIND.len());
            skill_ids.insert(id.clone(), index);
            docs.push(IndexableDocument::new(id, skill.text.clone()).with_title(SKILL_KIND));
        }
        if document_bytes > budget.document_bytes {
            return Err(invalid("gap index exceeds its aggregate document budget"));
        }
        let config = QuillConfig {
            scribe_shard_budget_bytes: budget.scribe_bytes,
            delta_budget_bytes: budget.delta_bytes,
            max_ingest_shards: 1,
            deterministic_ingest: true,
            query_fuel_budget: fuel,
            glob_expansion_limit: MAX_QUERY_TERMS,
            max_visibility_lag_ms: u64::MAX,
            ..QuillConfig::default()
        };
        let index = QuillIndex::in_memory(config).map_err(engine_error)?;
        checkpoint(cx, clock)?;
        index
            .index_documents(cx, &docs)
            .await
            .map_err(engine_error)?;
        checkpoint(cx, clock)?;
        index.commit(cx).await.map_err(engine_error)?;
        checkpoint(cx, clock)?;
        coverage.roster_skills_indexed = skills.len();
        for current in 0..examples.len() {
            checkpoint(cx, clock)?;
            let compiled = compile_query(
                cx,
                QueryInput {
                    latest_request: &examples[current].query_source,
                    active_task: "",
                    recent_errors: "",
                },
            )
            .map_err(|error| match error {
                crate::roster::retrieval::QueryCompileError::Cancelled => {
                    ExperimentError::Cancelled
                }
                _ => {
                    ExperimentError::EngineFailure("gap example query could not be compiled".into())
                }
            })?;
            let truncated = compiled.diagnostics.omitted_terms > 0
                || compiled
                    .diagnostics
                    .input_truncated
                    .into_iter()
                    .any(|value| value);
            examples[current].report.query_truncated = truncated;
            coverage.query_truncated_examples += usize::from(truncated);
            let Some(query) = compiled.query else {
                continue;
            };
            let neighbors = search(
                cx,
                clock,
                &index,
                query.as_str(),
                EXAMPLE_KIND,
                MAX_NEIGHBORS + 1,
                docs.len(),
            )?;
            for (id, score) in neighbors {
                let &other = example_ids.get(&id).ok_or_else(|| {
                    ExperimentError::EngineFailure("foreign example search identity".into())
                })?;
                if other == current {
                    continue;
                }
                if examples[current].report.neighbors.len() == MAX_NEIGHBORS {
                    break;
                }
                let shared = examples[current]
                    .terms
                    .intersection(&examples[other].terms)
                    .count();
                let union = examples[current].terms.len() + examples[other].terms.len() - shared;
                let neighbor = GapExampleNeighbor {
                    event_id: examples[other].report.event_id.clone(),
                    lexical_score: score,
                    shared_terms: shared,
                    jaccard: if union == 0 {
                        0.0
                    } else {
                        shared as f64 / union as f64
                    },
                    mutual: false,
                };
                examples[current].report.neighbors.push(neighbor);
            }
            if !skills.is_empty() {
                for (id, score) in search(
                    cx,
                    clock,
                    &index,
                    query.as_str(),
                    SKILL_KIND,
                    MAX_NEIGHBORS,
                    docs.len(),
                )? {
                    let &other = skill_ids.get(&id).ok_or_else(|| {
                        ExperimentError::EngineFailure("foreign skill search identity".into())
                    })?;
                    let mut neighbor = skills[other].report.clone();
                    neighbor.lexical_score = score;
                    examples[current].report.skill_neighbors.push(neighbor);
                }
            }
        }
    }
    checkpoint(cx, clock)?;
    let (clusters, unclustered_event_ids) = topic_clusters(&mut examples);
    let report = GapLexicalReport {
        schema: GAP_LEXICAL_SCHEMA.into(),
        actionable: false,
        as_of_unix_ms: now_unix_ms,
        algorithm: GAP_LEXICAL_ALGORITHM.into(),
        limits: GapLexicalLimits {
            max_examples: MAX_EXAMPLES,
            max_excerpt_scalars: MAX_EXCERPT_SCALARS,
            displayed_excerpt_scalars: MAX_DISPLAY_EXCERPT_SCALARS,
            max_retention_ms: MAX_RETENTION_MS,
            neighbors_per_example: MAX_NEIGHBORS,
            minimum_shared_terms: MIN_SHARED_TERMS,
            minimum_token_jaccard: MIN_TOKEN_JACCARD,
            aggregate_query_fuel: MAX_TOTAL_QUERY_FUEL,
            query_fuel_per_search: fuel,
        },
        evidence: coverage,
        examples: examples.into_iter().map(|example| example.report).collect(),
        clusters,
        unclustered_event_ids,
        notice: "Supplied example text and timestamps are unverified assertions, not authenticated transcript evidence. Lexical review only: connected components require mutual top-five Quill neighbors, at least two shared content terms, and token Jaccard >= 0.25. Shared terms are repeated within a component, not necessarily present in every member. Skill neighbors describe the supplied current roster, not historical eligibility, usefulness, or proof that a new skill is needed. Missing, expired, degraded, and unmatched text is excluded; private excerpts are never reconstructed from metadata or retained by this analysis.".into(),
    };
    checkpoint(cx, clock)?;
    Ok(report)
}
