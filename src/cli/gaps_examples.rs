//! Explicit, ephemeral text evidence for local coverage-gap inspection.

use super::{
    ConfigFiles, Failure, finish_invocation, invalid, rank_config_sources, read_bounded_eval_bytes,
    roster_manifest, timely, user_config_root,
};
use crate::experiments::gaps::replay::{
    GapReplayAnalysisInput, GapReplayCollector, MAX_REPLAY_CASES, MAX_REPLAY_INPUT_BYTES,
};
use crate::experiments::gaps::{
    GapLexicalReport, GapNeighborSkill, GapTextEvidence, MAX_EVIDENCE_BYTES, analyze_gap_examples,
};
use crate::experiments::{ExperimentError, GapObservationInput};
use crate::runtime::{EntryClock, ProcessInvocation};
use clap::ArgMatches;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn analysis_failure(error: ExperimentError) -> Failure {
    match error {
        ExperimentError::Cancelled => (
            6,
            "timeout",
            "Gap example analysis exceeded its deadline".into(),
        ),
        ExperimentError::EngineFailure(_) => (
            5,
            "retrieval-failure",
            "Quill could not complete bounded gap example analysis".into(),
        ),
        _ => (
            7,
            "malformed-input",
            "Gap examples require valid bounded identities, excerpts, and retention times".into(),
        ),
    }
}

fn sample_time() -> Result<u64, Failure> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .ok_or_else(|| invalid("The current time cannot validate gap example retention"))
}

pub(super) struct ReplayCases {
    pub(super) input: GapReplayAnalysisInput,
    now_unix_ms: u64,
    bytes_read: usize,
}

impl ReplayCases {
    pub(super) fn source(&self) -> Value {
        json!({
            "kind": "replay-cases",
            "events_truncated": false,
            "as_of_unix_ms": self.now_unix_ms,
            "case_limit": MAX_REPLAY_CASES,
            "input_byte_limit": MAX_REPLAY_INPUT_BYTES,
            "bytes_read": self.bytes_read,
            "import": self.input.coverage,
        })
    }
}

/// Stream private cases into bounded metadata and redacted excerpts. No case
/// paths, skill bodies, frozen prompts, or ambient ledger data enter the report.
pub(super) fn load_replay_cases(
    clock: &EntryClock,
    matches: &ArgMatches,
) -> Result<Option<ReplayCases>, Failure> {
    let Some(paths) = matches.get_many::<String>("replay-case") else {
        return Ok(None);
    };
    if paths.len() > MAX_REPLAY_CASES {
        return Err((
            7,
            "malformed-input",
            "Gap analysis accepts at most 32 replay cases".into(),
        ));
    }
    timely(clock)?;
    let now_unix_ms = sample_time()?;
    let mut collector = GapReplayCollector::new(now_unix_ms);
    let mut bytes_read = 0usize;
    for path in paths {
        timely(clock)?;
        let (case, size) = crate::replay::ReplayCase::load_from_file_with_budget(
            Path::new(path),
            MAX_REPLAY_INPUT_BYTES.saturating_sub(bytes_read),
        )
        .map_err(|error| {
            let kind = error.kind();
            (
                kind.exit_code() as u8,
                kind.as_str(),
                "Cannot import a replay case: require a valid owner-only regular file within the case and aggregate byte limits".into(),
            )
        })?;
        timely(clock)?;
        bytes_read += size;
        collector.push(&case).map_err(analysis_failure)?;
        // Drop the full case before loading another: only projected evidence
        // remains, including when the case is expired, synthetic, or incomplete.
    }
    timely(clock)?;
    Ok(Some(ReplayCases {
        input: collector.finish(),
        now_unix_ms,
        bytes_read,
    }))
}

pub(super) fn analyze(
    clock: &EntryClock,
    matches: &ArgMatches,
    observations: &[GapObservationInput],
    replay: Option<&ReplayCases>,
) -> Result<Option<GapLexicalReport>, Failure> {
    let file_evidence;
    let (evidence, now_unix_ms) = if let Some(replay) = replay {
        (&replay.input.evidence, replay.now_unix_ms)
    } else {
        let Some(path) = matches.get_one::<String>("examples") else {
            return Ok(None);
        };
        timely(clock)?;
        let bytes = read_bounded_eval_bytes(path, "gap examples", MAX_EVIDENCE_BYTES)?;
        file_evidence = GapTextEvidence::from_json_bytes(&bytes).map_err(analysis_failure)?;
        (&file_evidence, sample_time()?)
    };
    timely(clock)?;

    // Only an explicitly selected manifest enables candidate lookup. Reuse
    // ordinary inspection authority and precedence; paths in examples grant
    // no filesystem access and metadata-only reports read no configuration.
    let skills = match matches.get_one::<String>("roster") {
        Some(manifest) => {
            let workspace =
                std::env::current_dir().map_err(|_| invalid("Workspace is unavailable"))?;
            let home = std::env::var_os("HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from);
            let files = ConfigFiles::new(workspace.clone(), user_config_root()?);
            let resolved = files.load(clock, rank_config_sources(None)?)?;
            let (_, roster) = roster_manifest::for_inspection(
                clock,
                &workspace,
                home.as_deref(),
                resolved.effective().roster_roots(),
                Some(Path::new(manifest)),
                None,
            )?;
            roster
                .advisory()
                .map(|skill| GapNeighborSkill {
                    skill_id: skill.binding.id.as_str().to_owned(),
                    invocation_name: skill.binding.invocation.as_str().to_owned(),
                    content_hash: skill.record.source_content.as_str().to_owned(),
                    description: skill.record.description_full.as_str().to_owned(),
                })
                .collect::<Vec<_>>()
        }
        None => Vec::new(),
    };
    timely(clock)?;
    let invocation = ProcessInvocation::from_clock(*clock)
        .map_err(|_| (6, "timeout", "Local analysis runtime unavailable".into()))?;
    let result = invocation
        .request_cx()
        .map_err(|_| (6, "timeout", "Local analysis runtime unavailable".into()))
        .and_then(|cx| {
            invocation
                .runtime()
                .block_on(analyze_gap_examples(
                    &cx,
                    clock,
                    now_unix_ms,
                    observations,
                    evidence,
                    &skills,
                ))
                .map_err(analysis_failure)
        });
    finish_invocation(invocation, result).map(Some)
}

pub(super) fn append_replay_table(out: &mut String, replay: &ReplayCases) {
    use crate::output::table::sanitize_terminal_text as safe;
    let coverage = &replay.input.coverage;
    out.push_str(&format!(
        "Saved cases: supplied={} imported={} synthetic_excluded={} missing_text={} expired={} excerpt_truncations={} bytes={}\n",
        coverage.supplied_cases,
        coverage.imported_cases,
        coverage.synthetic_cases_excluded,
        coverage.missing_text_cases,
        coverage.expired_cases,
        coverage.truncated_excerpts,
        replay.bytes_read,
    ));
    for case in &coverage.cases {
        out.push_str(&format!(
            "  Case {}: observation={} identity={} origin={} text_present={} text_expired={}\n",
            safe(&case.case_id),
            safe(&case.event_id),
            safe(&case.identity_source),
            safe(&case.evidence_origin),
            case.text_present,
            case.text_expired,
        ));
    }
    out.push_str(&format!("{}\n", safe(&coverage.notice)));
}

pub(super) fn append_table(out: &mut String, report: &GapLexicalReport) -> Result<(), Failure> {
    use crate::output::table::sanitize_terminal_text as safe;

    let evidence = &report.evidence;
    out.push_str(&format!(
        "Lexical examples: analyzed={} clusters={} unclustered={} missing={} expired={} unmatched={} degraded={} non_gap={} empty={}\n",
        evidence.analyzed_examples,
        report.clusters.len(),
        report.unclustered_event_ids.len(),
        evidence.missing_text_events,
        evidence.expired_examples,
        evidence.unmatched_examples,
        evidence.degraded_context_examples,
        evidence.non_gap_examples,
        evidence.empty_examples,
    ));
    for cluster in &report.clusters {
        out.push_str(&format!(
            "  Cluster {}: events={} terms={}\n",
            safe(&cluster.cluster_id),
            safe(&cluster.event_ids.join(", ")),
            safe(&cluster.shared_terms.join(", ")),
        ));
    }
    for example in &report.examples {
        out.push_str(&format!(
            "  Example {} [{}; phase={}]: {}\n",
            safe(&example.event_id),
            safe(&example.category),
            safe(&example.phase),
            safe(&example.excerpt),
        ));
        for neighbor in &example.neighbors {
            out.push_str(&format!(
                "    Related example {}: lexical_score={:.3} shared_terms={} overlap={:.3} mutual={}\n",
                safe(&neighbor.event_id),
                neighbor.lexical_score,
                neighbor.shared_terms,
                neighbor.jaccard,
                neighbor.mutual,
            ));
        }
        for neighbor in &example.skill_neighbors {
            out.push_str(&format!(
                "    Nearby skill {} ({}; revision={}): lexical_score={:.3} {}\n",
                safe(&neighbor.invocation_name),
                safe(&neighbor.skill_id),
                safe(&neighbor.content_hash),
                neighbor.lexical_score,
                safe(&neighbor.description_excerpt),
            ));
        }
        if out.len() > crate::output::MAX_OUTPUT_BYTES {
            return Err((
                7,
                "output-limit",
                "The gap example report exceeds the output limit".into(),
            ));
        }
    }
    out.push_str(&format!("{}\n", safe(&report.notice)));
    Ok(())
}
