//! The capability registry of this build: which commands run, which remain
//! planned for a later phase, supported adapters and their evidence, schema
//! versions, compiled features, resource limits and exit codes.
//!
//! `adapter::foundation_capabilities` stays the P0 contract fixture. This
//! registry reports the running build and is what `sr capabilities --json`
//! prints. It claims nothing about phase acceptance, provider availability or
//! an installed harness version.

use crate::adapter::{
    CapabilitiesDocument, FOUNDATION_IMPLEMENTED_CLI, PhaseGate, foundation_capabilities,
};
use crate::limits::{ALL_DEFAULT_LIMITS, LimitUnit};
use crate::output::ErrorKind;
use serde_json::{Value, json};

pub const CAPABILITIES_SCHEMA: &str = "sr.capabilities.v1";

pub const IMPLEMENTED_COMMANDS: &[&str] = &[
    "budget",
    "calibrate",
    "capabilities",
    "demo",
    "doctor",
    "eval",
    "feedback",
    "gaps",
    "hook",
    "install-hook",
    "ledger",
    "observe",
    "rank",
    "replay",
    "roster",
    "snooze",
    "stats",
    "tui",
    "uninstall-hook",
];

/// Documented flags recognized only to explain their unavailable capability.
/// Scope is part of identity: a flag implemented for one command may be planned for another.
pub struct PlannedFlag {
    pub command: &'static str,
    pub flag: &'static str,
    pub phase: PhaseGate,
    pub takes_value: bool,
}

pub const PLANNED_FLAGS: &[PlannedFlag] = &[];

/// The phase a named command is planned for, when this build does not implement
/// it yet. `None` for an implemented command or an unknown name.
///
/// The parser has no subcommand for a planned command, so without this a
/// documented invocation such as `sr hook claude` is refused as unrecognized
/// arguments, which says nothing about why it is unavailable. Both this and the
/// `capabilities` registry read the same foundation inventory, so the refusal
/// and the published status cannot disagree.
pub fn planned_command_phase(name: &str) -> Option<&'static str> {
    if IMPLEMENTED_COMMANDS.contains(&name) || FOUNDATION_IMPLEMENTED_CLI.contains(&name) {
        return None;
    }
    let foundation = foundation_capabilities().ok()?;
    foundation
        .planned_cli
        .iter()
        .find(|command| command.name == name)
        .map(|command| phase_name(command.earliest_phase))
}

const fn unit_name(unit: LimitUnit) -> &'static str {
    match unit {
        LimitUnit::Bytes => "bytes",
        LimitUnit::Records => "records",
        LimitUnit::Items => "items",
        LimitUnit::Depth => "depth",
        LimitUnit::UnicodeScalars => "unicode-scalars",
        LimitUnit::Milliseconds => "milliseconds",
        LimitUnit::Attempts => "attempts",
        LimitUnit::LogicalRequests => "logical-requests",
    }
}

pub(crate) fn phase_name(phase: PhaseGate) -> &'static str {
    match phase {
        PhaseGate::P0 => "p0",
        PhaseGate::P1 => "p1",
        PhaseGate::P2 => "p2",
        PhaseGate::P3 => "p3",
        PhaseGate::P4 => "p4",
        PhaseGate::P5 => "p5",
        PhaseGate::P6 => "p6",
        PhaseGate::P7 => "p7",
        PhaseGate::P8 => "p8",
        PhaseGate::P9 => "p9",
    }
}

/// The registry for this build. The foundation document supplies the command
/// inventory, phases and adapter evidence, so the two cannot drift apart.
pub fn registry() -> Value {
    let foundation: CapabilitiesDocument =
        foundation_capabilities().expect("the built-in foundation capabilities are valid");
    let mut commands = vec![
        json!({"name": "help", "status": "implemented"}),
        json!({"name": "version", "status": "implemented"}),
    ];
    for command in &foundation.planned_cli {
        let status = if IMPLEMENTED_COMMANDS.contains(&command.name.as_str()) {
            "implemented"
        } else {
            "planned"
        };
        commands.push(json!({
            "name": command.name,
            "status": status,
            "earliest_phase": phase_name(command.earliest_phase),
        }));
    }
    let planned_flags: Vec<Value> = PLANNED_FLAGS
        .iter()
        .map(|entry| {
            json!({
                "command": entry.command,
                "flag": format!("--{}", entry.flag),
                "earliest_phase": phase_name(entry.phase),
            })
        })
        .collect();
    let limits: Vec<Value> = ALL_DEFAULT_LIMITS
        .iter()
        .map(|limit| json!({"name": limit.name, "unit": unit_name(limit.unit), "max": limit.max()}))
        .collect();
    let errors: Vec<Value> = ErrorKind::ALL
        .iter()
        .map(|kind| json!({"kind": kind.as_str(), "exit_code": kind.exit_code() as u8}))
        .collect();
    json!({
        "schema": CAPABILITIES_SCHEMA,
        "sr_version": env!("CARGO_PKG_VERSION"),
        "commands": commands,
        "planned_flags": planned_flags,
        "adapters": foundation.adapters,
        "adapter_contract_version": foundation.adapter_contract_version,
        "roster_discovery": {
            "configured_manifest_export": {
                "harnesses": ["codex", "pi_agent_rust"],
                "additional_normalized_harnesses": "any-valid-harness-id",
                "harness_match": "exact-context-harness",
                "sources": "configured-roots-only",
                "name_filter": "--include-skill",
                "visibility": "unverified",
                "native_discovery": false,
            },
            "claude_code": {
                "personal_profile": {
                    "environment": "CLAUDE_CONFIG_DIR",
                    "default": "HOME/.claude",
                    "scope": ["personal-skills", "personal-settings", "session-discovery", "hook-installation"],
                    "path_policy": "bounded-trusted-absolute-directory",
                    "invalid_explicit_profile": "refuse-claude-operation-without-fallback",
                    "project_roots": "unchanged",
                },
                "project_ancestors": cfg!(unix),
                "max_ancestor_levels": crate::roster::discovery::MAX_CLAUDE_ANCESTOR_LEVELS,
                "boundary": "nearest-git-directory-or-regular-file",
                "unknown_boundary": "current-project-only-with-partial-ancestor-coverage",
                "nested_name_collisions": "ambiguous",
                "qualified_nested_invocations": false,
                "linked_worktree_fallback": false,
                "plugin_inventory": false,
                "installed_harness_qualified": false,
                "skill_overrides": {
                    "states": ["on", "name-only", "user-invocable-only", "off"],
                    "scopes": ["home", "workspace-shared", "workspace-local", "repository-root-local"],
                    "merge": "most-restrictive",
                    "rechecked_per_provider_attempt": true,
                },
            },
        },
        "normalized_context_input": {
            "active_leaf_field": "active_leaf_event_id",
            "commands": ["rank", "observe"],
            "lineage": "exact-agent-and-branch-parent-chain-through-current-request",
            "invalid_leaf": "malformed-input",
        },
        "native_transcript_inputs": {
            "codex": {
                "implemented": cfg!(unix),
                "format": "rollout-jsonl",
                "history_modes": ["legacy", "paginated"],
                "source_contract": "rollout-jsonl-4",
                "commands": ["rank", "observe"],
                "requires": ["explicit-transcript", "exact-workspace", "explicit-roster", "configured-roster-roots", "complete-effective-history"],
                "paginated_revert": {
                    "scope": "same-thread",
                    "predecessor_flag": "--history-base",
                    "order": "nearest-predecessor-first",
                    "boundary": "exclusive-byte-offset-and-record-ordinal",
                    "maximum_predecessors": 32,
                },
                "visibility": "supplied-file-backed-roster",
                "branch_identity": "adapter-derived-from-session-and-effective-history",
                "observation": "bounded-snapshot-replay-with-native-event-idempotence",
                "structured_skill_selections": {
                    "implemented": true,
                    "history_mode": "paginated",
                    "resolution": "exact-authorized-file-and-invocation",
                    "scope": "current-request-or-proven-continuation-anchor",
                    "generic_mentions": false,
                },
                "structured_app_plugin_mentions": {
                    "history_mode": "paginated",
                    "target_schemes": ["app", "plugin"],
                    "projection": "picker-metadata-omitted",
                },
                "discovery": false,
                "hooks": false,
                "installed_harness_qualified": false,
            },
            "pi_agent_rust": {
                "implemented": cfg!(unix),
                "format": "jsonl-v3",
                "source_contract": "jsonl-v3-4",
                "commands": ["rank", "observe"],
                "requires": ["explicit-transcript", "exact-workspace", "explicit-roster", "configured-roster-roots", "complete-branch-attribution"],
                "visibility": "supplied-file-backed-roster",
                "branch_identity": "adapter-derived-from-complete-native-parent-graph",
                "observation": "bounded-snapshot-replay-with-native-event-idempotence",
                "expanded_skill_commands": {
                    "implemented": true,
                    "syntax": "/skill:name args",
                    "resolution": "exact-authorized-file-and-invocation",
                    "scope": "current-request-or-proven-continuation-anchor",
                    "skill_body_is_user_instruction": false,
                    "selection_proves_load": false,
                },
                "discovery": false,
                "hooks": false,
                "installed_harness_qualified": false,
            },
        },
        "schemas": {
            "output": crate::output::SCHEMA_VERSION,
            "configuration": crate::config::CONFIG_SCHEMA_VERSION,
            "roster_import": crate::roster::import::ROSTER_SCHEMA,
            "roster_listing": crate::roster::inspect::LISTING_SCHEMA,
            "roster_snapshot": crate::roster::snapshot::SNAPSHOT_SCHEMA,
            "roster_diff": crate::roster::snapshot::DIFF_SCHEMA,
            "retrieval": crate::roster::retrieval::RETRIEVAL_SCHEMA,
            "wide_questions": crate::jev::wide::WIDE_POLICY_VERSION,
            "rerank_questions": crate::jev::rerank::RERANK_POLICY_VERSION,
            "replay_case": crate::replay::REPLAY_CASE_SCHEMA_VERSION,
            "frozen_replay_inputs": crate::replay::frozen::FORMAT_VERSION,
            "replay_computation": crate::replay::frozen::COMPUTATION_VERSION,
            "description_overlay": crate::experiments::DESCRIPTION_OVERLAY_SCHEMA,
            "description_diagnostics": crate::experiments::DESCRIPTION_DIAGNOSTICS_SCHEMA,
            "monitor": crate::learning::BOUND_MONITOR_SCHEMA,
        },
        "evaluation": {
            "complete_stages": {
                "implemented": true,
                "flag": "--complete-stages",
                "requires": ["dataset", "labels", "online", "max-requests"],
                "requires_network_authorization": true,
                "default_enabled": false,
                "shared_request_and_runtime_limits": true,
                "preserves_production_gate": true,
                "cache_and_ledger_isolated": true,
                "receipt_schema": "sr.stage_measurement.v1",
            },
            "replay_archive": {
                "implemented": true,
                "flag": "--save-replay-evidence",
                "requires": ["dataset", "labels", "online", "max-requests"],
                "default_enabled": false,
                "private_no_clobber": true,
                "canonical_primary_cases_only": true,
                "local_advisory_abstentions": true,
                "max_bytes": crate::limits::EVALUATION_DATASET_BYTES.max(),
                "receipt_schema": "sr.replay_archive.v1",
            },
            "ranking_experiments": {
                "implemented": true,
                "flag": "--ranking-experiment",
                "choices": ["multiview", "passages"],
                "requires": ["labels", "online", "allow-network", "max-requests"],
                "fresh_requests": true,
                "shared_request_and_runtime_limits": true,
                "default_enabled": false,
                "algorithms": {
                    "multiview": crate::roster::retrieval::MULTIVIEW_RETRIEVAL_VERSION,
                    "passages": crate::experiments::PASSAGE_SELECTION_VERSION,
                },
            },
            "description_overlay": {
                "implemented": true,
                "flag": "--description-overlay",
                "requires": ["labels", "online", "allow-network", "max-requests"],
                "fresh_requests": true,
                "default_enabled": false,
            },
            "calibration_export": {
                "implemented": true,
                "flag": "--calibration-output",
                "artifact_schema_version": crate::learning::CALIBRATION_INPUT_SCHEMA_VERSION,
                "preparation_only": true,
                "requires": ["dataset", "labels", "replay-evidence"],
                "source": "independent-labels-and-frozen-replay-evidence",
                "thresholds_only": {
                    "implemented": true,
                    "flag": "--calibration-thresholds-only",
                    "default_enabled": false,
                    "candidate_fields": ["gate_threshold", "fit_threshold"],
                    "frozen_baseline_fields": [
                        "w_fit", "w_prior", "w_phase", "top_k", "shortlist_m",
                        "baseline_prior_snapshot",
                    ],
                    "fits_new_priors": false,
                    "receipt_field": "calibration_export.thresholds_only",
                },
                "local_advisory_abstention": {
                    "implemented": true,
                    "case_field": "local_advisory_abstention",
                    "frozen_provider": "local",
                    "requires_complete_ineligible_roster": true,
                    "provider_calls": false,
                    "compatible_replay_run_status": "complete",
                    "compatible_replay_gate_status": "not-applicable",
                    "positive_case_loss": 1,
                    "no_match_case_loss": 0,
                    "learned_cohort_requires_frozen_snapshot": true,
                },
                "provider_calls": false,
                "policy_applied": false,
                "holdout_evaluated": false,
            },
            "wire_variants": ["option-order", "option-handle-renaming"],
            "wire_variant_source": "prespecified skill Choice reversal or opaque-handle bijection; stable identities/content unchanged",
            "roster_variants": ["decoy-roster", "lookalike-roster", "hostile-description-roster"],
            "roster_source": "explicit authorized file-backed manifests; unchanged baseline plus additions",
            "roster_previews": "separate wide request and complete local inventory bindings",
        },
        "features": {
            "gap_example_analysis": {
                "implemented": true,
                "command": "gaps --examples FILE",
                "evidence_schema_version": crate::experiments::gaps::GAP_TEXT_SCHEMA_VERSION,
                "example_limit": crate::experiments::gaps::MAX_EXAMPLES,
                "evidence_bytes": crate::experiments::gaps::MAX_EVIDENCE_BYTES,
                "max_retention_ms": crate::experiments::gaps::MAX_RETENTION_MS,
                "excerpt_scalars": crate::experiments::gaps::MAX_EXCERPT_SCALARS,
                "display_excerpt_scalars": crate::experiments::gaps::MAX_DISPLAY_EXCERPT_SCALARS,
                "neighbor_limit": crate::experiments::gaps::MAX_NEIGHBORS,
                "roster": "optional-explicit-authorized-manifest",
                "search_engine": "frankensearch-quill",
                "actionable": false,
                "read_only": true,
                "provider_calls": false,
                "retains_text": false,
                "replay_cases": {
                    "implemented": true,
                    "flag": "--replay-case FILE",
                    "repeatable": true,
                    "case_limit": crate::experiments::gaps::replay::MAX_REPLAY_CASES,
                    "input_bytes": crate::experiments::gaps::replay::MAX_REPLAY_INPUT_BYTES,
                    "owner_only_files": true,
                    "expiry_basis": "original-local-evidence-as-of",
                    "synthetic_cases": "counted-and-excluded",
                },
            },
            "description_diagnostics": {
                "implemented": true,
                "command": "doctor --descriptions",
                "history": "retained-ledger",
                "current_revision_only": true,
                "event_limit": crate::experiments::DESCRIPTION_HISTORY_EVENT_LIMIT,
                "correction_example_limit": 3,
                "read_only": true,
                "provider_calls": false,
            },
            "tui": {
                "compiled": cfg!(feature = "tui"),
                "implemented": true,
                "headless_inspection": true,
                "interactive_available": cfg!(all(feature = "tui", unix)),
                "headless_requires_explicit_keys": true,
                "default_mode": "historical",
                "refresh": "pinned-session-and-agent-branch",
                "source": "retained-ledger",
                "historical_references_actionable": false,
                "historical_provider_calls": false,
                "provider_calls": cfg!(all(feature = "tui", unix)),
                "live": {
                    "available": cfg!(all(feature = "tui", unix)),
                    "requires_explicit_flag": true,
                    "sources": ["normalized-file", "claude-transcript", "pi-transcript", "codex-transcript"],
                    "stdin_or_implicit_selection": false,
                    "network_consent": "same-as-rank",
                    "minimum_refresh_interval_ms": crate::experiments::MIN_WATCH_INTERVAL_MS,
                    "concurrent_evaluations": 1,
                    "deadline": "fresh-per-refresh",
                    "budget_scope": "same-as-rank-per-refresh",
                    "watch_may_incur_additional_provider_usage": true,
                    "selection": "current-local-explicit-revalidation",
                    "selection_provider_calls": false,
                    "loader_execution": false,
                    "unknown_usage_reported": true,
                },
            },
        },
        "limits": limits,
        "exit_codes": {"success": 0, "errors": errors},
    })
}
