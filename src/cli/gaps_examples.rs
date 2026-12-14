//! Explicit, ephemeral text evidence for local coverage-gap inspection.

use super::{
    ConfigFiles, Failure, finish_invocation, invalid, rank_config_sources, read_bounded_eval_bytes,
    roster_manifest, timely, user_config_root,
};
use crate::experiments::gaps::{
    GapLexicalReport, GapNeighborSkill, GapTextEvidence, MAX_EVIDENCE_BYTES, analyze_gap_examples,
};
use crate::experiments::{ExperimentError, GapObservationInput};
use crate::runtime::{EntryClock, ProcessInvocation};
use clap::ArgMatches;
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

pub(super) fn analyze(
    clock: &EntryClock,
    matches: &ArgMatches,
    observations: &[GapObservationInput],
) -> Result<Option<GapLexicalReport>, Failure> {
    let Some(path) = matches.get_one::<String>("examples") else {
        return Ok(None);
    };
    timely(clock)?;
    let bytes = read_bounded_eval_bytes(path, "gap examples", MAX_EVIDENCE_BYTES)?;
    let evidence = GapTextEvidence::from_json_bytes(&bytes).map_err(analysis_failure)?;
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
    let now_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .ok_or_else(|| invalid("The current time cannot validate gap example retention"))?;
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
                    &evidence,
                    &skills,
                ))
                .map_err(analysis_failure)
        });
    finish_invocation(invocation, result).map(Some)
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
