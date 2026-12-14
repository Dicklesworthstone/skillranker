//! Prepare an explicit inventory from configured roots for an exact harness.
//! Portable normalized input uses the same file contract as manual native
//! adapters; this export does not discover or qualify native harness support.
use super::{Failure, finish_invocation, timely};
use crate::blocking::{BlockingLeafKind, run_blocking_leaf};
use crate::identity::HarnessId;
use crate::privacy::SkillRoot;
use crate::roster::Visibility;
use crate::roster::discovery::{Diagnostic, DiscoveryLimits, configured_roots_plan};
use crate::roster::import::{ROSTER_SCHEMA, import_authorized, read_roster_file};
use crate::roster::resolution::claude_invocation;
use crate::runtime::{EntryClock, ProcessInvocation, RuntimeError};
use asupersync::Cx;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn unusable(message: &str) -> Failure {
    (5, "unusable-roster", message.to_owned())
}

fn runtime_error(error: RuntimeError) -> Failure {
    match error {
        RuntimeError::Deadline(_)
        | RuntimeError::Cancelled
        | RuntimeError::LateResultSuppressed => {
            (6, "timeout", "Roster export exceeded its deadline".into())
        }
        _ => unusable("The roster export worker is unavailable"),
    }
}

fn prepare(
    clock: &EntryClock,
    cx: &Cx,
    workspace: &Path,
    roots: &[SkillRoot],
    harness: &HarnessId,
    include: &BTreeSet<String>,
) -> Result<(Vec<u8>, usize), Failure> {
    if roots.is_empty() {
        return Err(unusable(
            "Set roster.roots to the skill roots used by this session",
        ));
    }
    let plan = configured_roots_plan(workspace, harness, Visibility::Unverified, roots)
        .map_err(|_| unusable("A configured skill root could not be opened"))?;
    let discovery = plan.discover_with_checkpoint(DiscoveryLimits::defaults(), || {
        if cx.is_cancel_requested() {
            return Err(runtime_error(RuntimeError::Cancelled));
        }
        timely(clock)
    })?;
    // Other native inventory is outside the requested scope. A directory link
    // is not a native import slot. All other walk failures need attention.
    if discovery.diagnostics().iter().any(|cause| {
        !matches!(
            cause,
            Diagnostic::SourceNotEnumerated(_) | Diagnostic::SymlinkedDirectorySkipped(_)
        )
    }) {
        return Err(unusable(
            "Configured roots could not be enumerated completely",
        ));
    }
    let wanted = |name: &str| include.is_empty() || include.contains(name);
    if discovery.rejected_candidates().iter().any(|candidate| {
        claude_invocation(candidate.kind(), candidate.relative())
            .is_some_and(|name| wanted(name.as_str()))
    }) {
        return Err(unusable(
            "A selected skill file is oversized or is not a regular file",
        ));
    }
    let mut skills = Vec::new();
    let mut missing = include.clone();
    for candidate in discovery.candidates() {
        let Some(name) = claude_invocation(candidate.kind(), candidate.relative()) else {
            continue;
        };
        if wanted(name.as_str()) {
            missing.remove(name.as_str());
            skills.push(json!({
                "source": candidate.source().as_str(),
                "path": candidate.relative(),
            }));
        }
    }
    if !missing.is_empty() {
        return Err(unusable(
            "A requested invocation is absent from the configured skill roots",
        ));
    }
    if skills.is_empty() {
        return Err(unusable(
            "The configured roots contain no direct-layout skills",
        ));
    }
    let count = skills.len();
    let mut bytes = serde_json::to_vec_pretty(&json!({
        "schema": ROSTER_SCHEMA, "harness": harness.as_str(),
        "mode": "authorized_files", "skills": skills
    }))
    .map_err(|_| unusable("The roster manifest could not be encoded"))?;
    bytes.push(b'\n');
    // Apply the same root containment, metadata, size and duplicate checks as
    // rank and observe before publishing a file for either command.
    import_authorized(&bytes, &plan, &Default::default(), cx, clock).map_err(|error| {
        let kind = error.kind().unwrap_or(crate::output::ErrorKind::Timeout);
        (kind.exit_code() as u8, kind.as_str(), error.to_string())
    })?;
    Ok((bytes, count))
}

pub(super) fn export(
    clock: &EntryClock,
    workspace: PathBuf,
    roots: Vec<SkillRoot>,
    harness: &str,
    include: BTreeSet<String>,
    target: &Path,
) -> Result<String, Failure> {
    let harness_id = HarnessId::new(harness).map_err(|_| unusable("Invalid harness identity"))?;
    let invocation = ProcessInvocation::from_clock(*clock).map_err(runtime_error)?;
    let outcome = invocation
        .request_cx()
        .map_err(runtime_error)
        .and_then(|cx| {
            let work_cx = cx.clone();
            let clock = *clock;
            run_blocking_leaf(
                &invocation,
                &cx,
                BlockingLeafKind::Filesystem,
                false,
                move || prepare(&clock, &work_cx, &workspace, &roots, &harness_id, &include),
            )
            .map_err(runtime_error)?
            .value
        });
    let (bytes, count) = finish_invocation(invocation, outcome)?;
    timely(clock)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use crate::storage::export::{ExportConfig, export_private_atomic};
        export_private_atomic(target, &bytes, ExportConfig::for_snapshot()).map_err(|error| {
            let kind = error.kind();
            (kind.exit_code() as u8, kind.as_str(), error.to_string())
        })?;
        let receipt = json!({
            "schema": ROSTER_SCHEMA, "exported": true, "harness": harness, "records": count
        });
        Ok(format!("{receipt}\n"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (bytes, count, target);
        Err((
            9,
            "storage-failure",
            "Manifest export is unavailable on this platform".into(),
        ))
    }
}

/// Read only the harness selector from the explicit manifest. The ranking
/// source then reopens and validates the full manifest against independently
/// configured roots for that harness. A changed harness fails that import.
pub(super) fn for_inspection(
    clock: &EntryClock,
    workspace: &Path,
    home: Option<&Path>,
    roots: &[SkillRoot],
    manifest: Option<&Path>,
    requested_harness: Option<&str>,
) -> Result<(HarnessId, crate::roster::resolution::ResolvedRoster), Failure> {
    #[derive(serde::Deserialize)]
    struct Header {
        harness: String,
    }

    let runtime_failure = |error| match error {
        RuntimeError::Deadline(_)
        | RuntimeError::Cancelled
        | RuntimeError::LateResultSuppressed => (
            6,
            "timeout",
            "Roster inspection exceeded its deadline".into(),
        ),
        _ => unusable("The roster inspection worker is unavailable"),
    };
    let invocation = ProcessInvocation::from_clock(*clock).map_err(runtime_failure)?;
    let outcome = invocation
        .request_cx()
        .map_err(runtime_failure)
        .and_then(|cx| {
            let name = if let Some(name) = requested_harness {
                name.to_owned()
            } else if let Some(path) = manifest {
                let path = workspace.join(path);
                run_blocking_leaf(
                    &invocation,
                    &cx,
                    BlockingLeafKind::Filesystem,
                    false,
                    move || {
                        let bytes = read_roster_file(&path)
                            .map_err(|_| unusable("The roster manifest could not be read"))?;
                        serde_json::from_slice::<Header>(&bytes)
                            .map(|header| header.harness)
                            .map_err(|_| unusable("The roster manifest header is malformed"))
                    },
                )
                .map_err(runtime_failure)?
                .value?
            } else {
                crate::adapter::CLAUDE_CODE_ID.to_owned()
            };
            // The header selects inspection identity only. The ranking source
            // still requires that harness's independently authorized roots and
            // validates the full manifest before returning any descriptions.
            let harness = HarnessId::new(name).map_err(|_| unusable("Invalid roster harness"))?;
            let profile = (harness.as_str() == crate::adapter::CLAUDE_CODE_ID)
                .then(|| super::claude_profile_from_process(home)).transpose()?;
            let source = crate::pipeline::roster::Source {
                workspace,
                home,
                claude_profile: profile.as_ref().and_then(crate::claude_profile::ClaudeProfile::override_directory),
                configured: roots,
                manifest,
                harness: &harness,
            };
            invocation
                .runtime()
                .block_on(source.load_concurrent(&cx, clock))
                .map(|roster| (harness, roster))
        });
    finish_invocation(invocation, outcome)
}
