//! Tool and result association, argument allowlisting, head/tail excerpting,
//! remote provider context filtering, and local load evidence extraction.
//!
//! Enforces boundary `p3_tool_associations`:
//! - Bounded argument summaries using allowlisted fields.
//! - Bounded head/tail excerpts for results, preserving error lines.
//! - Association of tool invocations with tool results by `call_id` or sequential turn.
//! - Extraction of local skill load observations (`LoadState::Attempted`, `LoadState::ObservedLoaded`).
//! - Path-only file read evidence leaves content hashes unknown (`None`); current file hash
//!   is NEVER used as consumed historical version.
//! - Sibling fork/branch isolation: tool events in forks do not contaminate other branches.
//! - Local evidence is fully retained even when `--no-tools` strips tool data from remote context.
//! - Idempotent deduplication by event identity.

use crate::context::branch::{ActiveBranch, LoadedSkillRecord, SkillUsageKind};
use crate::context::{
    EventKind, LoadObservation, LoadState, NormalizedEvent, PrivateText, Role, ToolStatus,
};
use crate::identity::{
    AgentId, BranchId, ContentHash, ContextEpoch, EventId, SessionIdentity, SkillId, ToolCallId,
    TurnId,
};
use crate::privacy::redaction::{REDACTION_MARKER, redacted_head_end, redacted_tail_start};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

mod association;
mod dispatch;

/// Default maximum characters for tool argument or result excerpts.
pub const DEFAULT_TOOL_EXCERPT_CHARS: usize = 200;

/// Allowlisted field keys in JSON tool arguments.
pub const ALLOWLISTED_TOOL_ARGUMENT_KEYS: &[&str] = &[
    "command",
    "path",
    "file_path",
    "query",
    "skill",
    "skill_name",
    "name",
    "pattern",
    "target",
    "args",
    "subcommand",
];

/// Known error line indicators to preserve in tool summaries.
const ERROR_INDICATORS: &[&str] = &[
    "error:",
    "error[",
    "failed:",
    "fatal:",
    "panic:",
    "exception:",
    "exit code:",
    "exit status:",
    "[error]",
    "err:",
    "stderr:",
];

/// Head/tail excerpt truncation preserving bounded total length.
pub fn head_tail_truncate(text: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }

    // Measure marker size
    let placeholder_digits = char_count.to_string().len() + 1;
    let sample_marker = format!(
        " ... [{} chars omitted] ... ",
        "0".repeat(placeholder_digits)
    );
    let marker_len = sample_marker.chars().count();

    // Cuts never split a redaction marker or strand an assignment before one:
    // the payload scan would take the leftover for a secret value.
    let byte_at = |chars: usize| {
        text.char_indices()
            .nth(chars)
            .map_or(text.len(), |(i, _)| i)
    };
    if max_chars <= marker_len {
        // Too small for the marker; an ellipsis still shows the cut.
        let Some(kept) = max_chars.checked_sub(1) else {
            return String::new();
        };
        let end = redacted_head_end(text, byte_at(kept), byte_at(kept));
        let head = &text[..end];
        if !head.ends_with(REDACTION_MARKER) {
            return format!("{head}…");
        }
        // Glued to the marker, the ellipsis would make one value of both.
        if head.chars().count() + 2 <= max_chars {
            return format!("{head} …");
        }
        let end = redacted_head_end(text, end - 1, end - 1);
        return format!("{}…", &text[..end]);
    }

    let budget = max_chars - marker_len;
    // The head may take the tail's share to keep a whole marker; the tail
    // gets whatever the head leaves.
    let head_end = redacted_head_end(text, byte_at(budget / 2), byte_at(budget));
    let tail_chars = budget - text[..head_end].chars().count();
    let tail_start = redacted_tail_start(text, byte_at(char_count - tail_chars)).max(head_end);
    let omitted = text[head_end..tail_start].chars().count();
    let marker = format!(" ... [{} chars omitted] ... ", omitted);

    format!("{}{}{}", &text[..head_end], marker, &text[tail_start..])
}

/// Keep scalar values and argument vectors from allowlisted fields. An opaque
/// custom-tool input (for example, a complete patch) has no field identifying
/// its disclosure category. Nested objects likewise contain undeclared fields.
/// Apply this before redaction, which can rewrite JSON quotes and escapes.
pub fn allowlist_tool_arguments(raw_args: &str) -> String {
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(raw_args) else {
        return "<omitted>".into();
    };
    for (key, value) in &mut map {
        let scalar_or_vector = match value {
            Value::Object(_) => false,
            Value::Array(items) => items
                .iter()
                .all(|item| !item.is_object() && !item.is_array()),
            _ => true,
        };
        if !ALLOWLISTED_TOOL_ARGUMENT_KEYS.contains(&key.as_str()) || !scalar_or_vector {
            *value = Value::String("<omitted>".into());
        }
    }
    Value::Object(map).to_string()
}

/// Summarize tool arguments by retaining only allowlisted JSON keys,
/// then applying bounded head/tail excerpting.
pub fn summarize_tool_arguments(raw_args: &str, max_chars: usize) -> String {
    head_tail_truncate(&allowlist_tool_arguments(raw_args), max_chars)
}

/// Summarize tool results by detecting error lines and applying bounded head/tail excerpting.
pub fn summarize_tool_result(raw_result: &str, max_chars: usize) -> (String, Vec<String>) {
    let mut error_lines = Vec::new();
    for line in raw_result.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if ERROR_INDICATORS.iter().any(|ind| lower.contains(ind)) {
            error_lines.push(trimmed.to_string());
        }
    }

    let excerpt = head_tail_truncate(raw_result, max_chars);
    (excerpt, error_lines)
}

/// An associated tool invocation and its matching result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssociatedToolCall {
    pub call_id: Option<ToolCallId>,
    pub invocation_event_id: Option<EventId>,
    pub result_event_id: Option<EventId>,
    pub turn_id: Option<TurnId>,
    pub agent_id: Option<AgentId>,
    pub branch_id: Option<BranchId>,
    pub tool_name: PrivateText,
    pub status: ToolStatus,
    pub raw_arguments: Option<PrivateText>,
    pub raw_result: Option<PrivateText>,
    pub arguments_summary: Option<PrivateText>,
    pub result_summary: Option<PrivateText>,
    pub error_lines: Vec<String>,
}

/// Source-proven bounds for assigning a native load to an emitted recommendation.
/// Emission must be strictly after the boundary and before the invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeInvocationWindow {
    pub after_unix_ms: u64,
    pub invoked_at_unix_ms: u64,
    pub confirmed_at_unix_ms: Option<u64>,
}

/// Derive attribution windows from the resolved lineage, never collector time.
///
/// Actual user turns and lifecycle boundaries divide the branch into intervals.
/// A matching completion must belong to the invocation's interval; a late result
/// after a new prompt still proves a load, but cannot credit the old suggestion.
/// Missing or contradictory source clocks withhold attribution, not load evidence.
pub fn native_invocation_windows(
    events: &[NormalizedEvent],
    branch: &ActiveBranch,
    as_of_unix_ms: u64,
) -> BTreeMap<EventId, NativeInvocationWindow> {
    let source_time = |event: &NormalizedEvent| {
        let time = u64::try_from(event.timestamp_unix_ms?).ok()?;
        (time <= as_of_unix_ms).then_some(time)
    };
    // Each pair is (exclusive opening boundary, exclusive closing boundary).
    let mut intervals = vec![(None, None)];
    let mut locations = BTreeMap::new();
    let mut greatest_boundary = None;
    let mut session_ended = false;

    for event in &branch.events {
        let time = source_time(event);
        let user = event.kind == EventKind::Message && event.role == Role::User;
        let boundary = user
            || matches!(
                event.kind,
                EventKind::TurnBoundary
                    | EventKind::TaskBoundary
                    | EventKind::Compaction
                    | EventKind::Resume
                    | EventKind::SessionEnd
            );
        if boundary {
            intervals.last_mut().expect("initial interval").1 = time;
            if user
                || matches!(
                    event.kind,
                    EventKind::TurnBoundary | EventKind::TaskBoundary
                )
            {
                session_ended = false;
            } else if event.kind == EventKind::SessionEnd {
                session_ended = true;
            }
            let opening = time.filter(|time| {
                !session_ended && greatest_boundary.is_none_or(|previous| *time >= previous)
            });
            if let Some(time) = time {
                greatest_boundary = Some(greatest_boundary.map_or(time, |old: u64| old.max(time)));
            }
            // Even an undated boundary closes the old interval. It must never
            // fall back to a preceding user turn's timestamp.
            intervals.push((opening, None));
        }
        if let Some(id) = &event.event_id {
            locations.insert(id.clone(), (intervals.len() - 1, time));
        }
    }

    let mut windows = BTreeMap::new();
    for call in associate_tool_event_iter(
        active_tool_events(events, Some(branch)),
        DEFAULT_TOOL_EXCERPT_CHARS,
    ) {
        let Some(id) = call.invocation_event_id.as_ref() else {
            continue;
        };
        // A combined completed record has no independent completion clock or
        // position. Its status can prove a load, but a start time alone cannot
        // prove that completion stayed before a later user/task boundary.
        if call.result_event_id.is_none()
            && (call.raw_result.is_some()
                || matches!(call.status, ToolStatus::Succeeded | ToolStatus::Failed))
        {
            continue;
        }
        let Some(&(interval, Some(invoked_at))) = locations.get(id) else {
            continue;
        };
        let (Some(after), before) = intervals[interval] else {
            continue;
        };
        if invoked_at <= after || before.is_some_and(|end| invoked_at >= end) {
            continue;
        }
        let confirmed_at = if let Some(result_id) = call.result_event_id.as_ref() {
            let Some(&(result_interval, Some(completed_at))) = locations.get(result_id) else {
                continue;
            };
            if result_interval != interval
                || completed_at < invoked_at
                || before.is_some_and(|end| completed_at >= end)
            {
                continue;
            }
            Some(completed_at)
        } else {
            None
        };
        windows.insert(
            id.clone(),
            NativeInvocationWindow {
                after_unix_ms: after,
                invoked_at_unix_ms: invoked_at,
                confirmed_at_unix_ms: confirmed_at,
            },
        );
    }
    windows
}

/// Associate tool invocations and results from a sequence of normalized events.
pub fn associate_tool_events(
    events: &[NormalizedEvent],
    max_excerpt_chars: usize,
) -> Vec<AssociatedToolCall> {
    associate_tool_event_iter(events.iter(), max_excerpt_chars)
}

fn associate_tool_event_iter<'a>(
    events: impl Iterator<Item = &'a NormalizedEvent>,
    max_excerpt_chars: usize,
) -> Vec<AssociatedToolCall> {
    let mut associated = Vec::new();
    let mut pending_by_call_id = BTreeMap::new();
    let mut pending_by_name = BTreeMap::new();
    let mut seen_event_ids = HashSet::new();

    for event in events {
        // IDs belong to an agent/branch namespace, not the whole input slice.
        let scope = (event.agent_id.as_ref(), event.branch_id.as_ref());
        if let Some(eid) = &event.event_id
            && !seen_event_ids.insert((scope, eid))
        {
            continue;
        }

        // Compaction starts a new call-identity epoch for this agent/branch.
        // Keep prior observations and event deduplication, but do not let a
        // completed or ambiguous old key poison an independently reused ID.
        if event.kind == EventKind::Compaction {
            pending_by_call_id.retain(|(owner, _), _| *owner != scope);
            pending_by_name.retain(|(owner, _, _), _| *owner != scope);
            continue;
        }

        // Name-only matching is sequential within one execution turn. Some
        // adapters omit turn IDs, so a real user/lifecycle boundary must retire
        // the old name table even when both records carry turn_id=None (or a
        // reused label). Keep identified calls: an asynchronous completion can
        // still prove a load by its exact call ID after a later prompt, and a
        // new turn cannot authorize reusing that ID within the same epoch.
        if (event.role == Role::User && event.kind == EventKind::Message)
            || matches!(
                event.kind,
                EventKind::TurnBoundary
                    | EventKind::TaskBoundary
                    | EventKind::Resume
                    | EventKind::SessionEnd
            )
        {
            pending_by_name.retain(|(owner, _, _), _| *owner != scope);
        }

        let Some(tool) = &event.tool else {
            continue;
        };

        let tool_name_str = tool.name.as_str();

        match event.kind {
            EventKind::ToolInvocation => {
                let (args_summary, _) = tool
                    .arguments
                    .as_ref()
                    .map(|a| {
                        (
                            Some(summarize_tool_arguments(a.as_str(), max_excerpt_chars)),
                            (),
                        )
                    })
                    .unwrap_or((None, ()));

                // Combined invocation/result records need the same error
                // checks as separately delivered results. Ignoring an inline
                // error would manufacture a successful load.
                let (res_summary, error_lines) = tool
                    .result
                    .as_ref()
                    .map(|r| {
                        let (summary, errors) =
                            summarize_tool_result(r.as_str(), max_excerpt_chars);
                        (Some(summary), errors)
                    })
                    .unwrap_or((None, Vec::new()));
                let idx = associated.len();
                associated.push(AssociatedToolCall {
                    call_id: tool.call_id.clone(),
                    invocation_event_id: event.event_id.clone(),
                    result_event_id: None,
                    turn_id: event.turn_id.clone(),
                    agent_id: event.agent_id.clone(),
                    branch_id: event.branch_id.clone(),
                    tool_name: tool.name.clone(),
                    status: tool.status,
                    raw_arguments: tool.arguments.clone(),
                    raw_result: tool.result.clone(),
                    arguments_summary: args_summary.map(PrivateText::new),
                    result_summary: res_summary.map(PrivateText::new),
                    error_lines,
                });

                // Native combined records may attest terminal status while
                // omitting the result body (e.g. Codex display snapshots).
                let completed = matches!(tool.status, ToolStatus::Succeeded | ToolStatus::Failed);
                if let Some(cid) = &tool.call_id {
                    association::register(
                        &mut pending_by_call_id,
                        (scope, cid),
                        idx,
                        &mut associated,
                        false,
                        completed,
                    );
                } else {
                    // A name is only a sequential fallback within this turn.
                    association::register(
                        &mut pending_by_name,
                        (scope, event.turn_id.as_ref(), tool_name_str),
                        idx,
                        &mut associated,
                        true,
                        completed,
                    );
                }
            }
            EventKind::ToolResult => {
                let (res_summary, error_lines) = tool
                    .result
                    .as_ref()
                    .map(|r| {
                        let (s, errs) = summarize_tool_result(r.as_str(), max_excerpt_chars);
                        (Some(s), errs)
                    })
                    .unwrap_or((None, Vec::new()));

                let idx = associated.len();
                let (matched_idx, mut ambiguous) = if let Some(cid) = &tool.call_id {
                    association::take(
                        &mut pending_by_call_id,
                        (scope, cid),
                        &mut associated,
                        Some(idx),
                    )
                } else {
                    association::take(
                        &mut pending_by_name,
                        (scope, event.turn_id.as_ref(), tool_name_str),
                        &mut associated,
                        None,
                    )
                };

                let matched_idx = matched_idx.filter(|&index| {
                    // Some native result formats carry only the call ID. An
                    // absent name is compatible with that unique invocation;
                    // an explicit, different name is conflicting evidence.
                    // Keep both sides unknown instead of crediting either tool.
                    // The consumed association remains terminal, so a later
                    // receipt cannot repair this ambiguous call ID.
                    if !tool_name_str.is_empty()
                        && tool_name_str != associated[index].tool_name.as_str()
                    {
                        associated[index].status = ToolStatus::Unknown;
                        ambiguous = true;
                        false
                    } else {
                        true
                    }
                });

                if let Some(idx) = matched_idx {
                    let call = &mut associated[idx];
                    call.result_event_id = event.event_id.clone();
                    call.status = tool.status;
                    call.raw_result = tool.result.clone();
                    call.result_summary = res_summary.map(PrivateText::new);
                    call.error_lines = error_lines;
                    if call.turn_id.is_none() {
                        call.turn_id = event.turn_id.clone();
                    }
                } else {
                    // Orphan tool result
                    associated.push(AssociatedToolCall {
                        call_id: tool.call_id.clone(),
                        invocation_event_id: None,
                        result_event_id: event.event_id.clone(),
                        turn_id: event.turn_id.clone(),
                        agent_id: event.agent_id.clone(),
                        branch_id: event.branch_id.clone(),
                        tool_name: tool.name.clone(),
                        status: if ambiguous {
                            ToolStatus::Unknown
                        } else {
                            tool.status
                        },
                        raw_arguments: tool.arguments.clone(),
                        raw_result: tool.result.clone(),
                        arguments_summary: None,
                        result_summary: res_summary.map(PrivateText::new),
                        error_lines,
                    });
                }
            }
            _ => {
                // Event contains tool call and/or result directly
                let args_summary = tool
                    .arguments
                    .as_ref()
                    .map(|a| summarize_tool_arguments(a.as_str(), max_excerpt_chars));
                let (res_summary, error_lines) = tool
                    .result
                    .as_ref()
                    .map(|r| {
                        let (s, errs) = summarize_tool_result(r.as_str(), max_excerpt_chars);
                        (Some(s), errs)
                    })
                    .unwrap_or((None, Vec::new()));

                associated.push(AssociatedToolCall {
                    call_id: tool.call_id.clone(),
                    invocation_event_id: event.event_id.clone(),
                    result_event_id: event.event_id.clone(),
                    turn_id: event.turn_id.clone(),
                    agent_id: event.agent_id.clone(),
                    branch_id: event.branch_id.clone(),
                    tool_name: tool.name.clone(),
                    status: tool.status,
                    raw_arguments: tool.arguments.clone(),
                    raw_result: tool.result.clone(),
                    arguments_summary: args_summary.map(PrivateText::new),
                    result_summary: res_summary.map(PrivateText::new),
                    error_lines,
                });
            }
        }
    }

    associated
}

/// Metadata describing a skill match from a tool invocation or file read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillMatch {
    pub skill_id: SkillId,
    pub usage_kind: SkillUsageKind,
    pub source_content: Option<ContentHash>,
    pub rendered_content: Option<ContentHash>,
    pub has_dynamic_arguments: bool,
    pub turn_scoped: bool,
}

/// Resolver interface for identifying skill loads from tool events.
pub trait SkillEvidenceResolver {
    /// Resolve a tool name and optional arguments JSON to a known skill match.
    fn resolve_tool(&self, tool_name: &str, arguments_json: Option<&str>) -> Option<SkillMatch>;

    /// Resolve historical load evidence against the complete, unexcerpted result.
    /// The default preserves versions independently attested by an adapter.
    /// A resolver built from today's inventory must override this method: its
    /// current hashes cannot establish which bytes an earlier call consumed.
    fn resolve_tool_result(
        &self,
        tool_name: &str,
        arguments_json: Option<&str>,
        _result: Option<&str>,
    ) -> Option<SkillMatch> {
        self.resolve_tool(tool_name, arguments_json)
    }

    /// Resolve a file read path to a known skill match.
    fn resolve_file_read(&self, path: &str) -> Option<SkillMatch>;
}

/// Simple in-memory skill evidence resolver.
/// Registered tool hashes represent independently attested historical evidence,
/// not merely the current content of a skill with the same name.
#[derive(Clone, Debug, Default)]
pub struct SimpleSkillResolver {
    pub tool_skills: BTreeMap<String, SkillMatch>,
    pub path_skills: BTreeMap<String, SkillMatch>,
}

impl SimpleSkillResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_tool(&mut self, name: impl Into<String>, skill: SkillMatch) {
        self.tool_skills.insert(name.into(), skill);
    }

    pub fn register_path(&mut self, path: impl Into<String>, skill: SkillMatch) {
        self.path_skills.insert(path.into(), skill);
    }
}

impl SkillEvidenceResolver for SimpleSkillResolver {
    fn resolve_tool(&self, tool_name: &str, arguments_json: Option<&str>) -> Option<SkillMatch> {
        dispatch::resolve_tool(self, tool_name, arguments_json)
    }

    fn resolve_file_read(&self, path: &str) -> Option<SkillMatch> {
        // A registered current revision is not evidence of the bytes consumed
        // by a historical file read. Enforce this for every caller, not just
        // the pipeline's roster-to-resolver registration helper.
        let mut matched = self.path_skills.get(path)?.clone();
        matched.source_content = None;
        matched.rendered_content = None;
        Some(matched)
    }
}

fn result_matches_known_content(result: Option<&str>, matched: &SkillMatch) -> bool {
    let Some(result) = result else {
        return false;
    };
    if matched.source_content.is_none() && matched.rendered_content.is_none() {
        return false;
    }
    let observed = ContentHash::from_bytes(result.as_bytes());
    matched.source_content.as_ref() == Some(&observed)
        || matched.rendered_content.as_ref() == Some(&observed)
}

/// Select by the same qualified identity used for call association. A bare
/// event ID is not a membership proof: a different agent or branch may reuse it.
/// Filter before joining results so foreign evidence cannot be relabeled with
/// the selected session identity or borrow its compaction epoch.
fn active_tool_events<'a>(
    events: &'a [NormalizedEvent],
    active_branch: Option<&'a ActiveBranch>,
) -> impl Iterator<Item = &'a NormalizedEvent> {
    let supplied = active_branch.map(|_| {
        events
            .iter()
            .filter_map(|event| {
                let key = (
                    event.agent_id.as_ref(),
                    event.branch_id.as_ref(),
                    event.event_id.as_ref()?,
                );
                Some((key, event))
            })
            .collect::<BTreeMap<_, _>>()
    });
    // Parent links establish the execution order, independently of the order
    // of records in the input. Keep the lineage's non-tool events as barriers
    // even when an observation delta omits them or they have no UUID. Only
    // tool records actually supplied in this pass can yield load evidence.
    active_branch
        .map_or(events, |branch| branch.events.as_slice())
        .iter()
        .filter_map(move |event| {
            let Some(supplied) = &supplied else {
                return Some(event);
            };
            if event.tool.is_none() {
                return Some(event);
            }
            supplied
                .get(&(
                    event.agent_id.as_ref(),
                    event.branch_id.as_ref(),
                    event.event_id.as_ref()?,
                ))
                .copied()
        })
}

/// Extract local skill load observations from normalized events.
///
/// Guarantees:
/// - Sibling fork/branch isolation: tool events in sibling branches are strictly excluded.
/// - Unsuccessful invocations (or failed results) become `LoadState::Attempted`.
/// - Successful invocations become `LoadState::ObservedLoaded`.
/// - Path-only file reads retain unknown versions (`source_content: None, rendered_content: None`);
///   current file hash on disk is NEVER used as historical evidence.
/// - Deduplicated by event identity.
pub fn extract_load_observations(
    events: &[NormalizedEvent],
    session_identity: &SessionIdentity,
    resolver: &impl SkillEvidenceResolver,
    active_branch: Option<&ActiveBranch>,
) -> Vec<LoadObservation> {
    // Resolve the lineage before joining calls. A sibling result must not
    // upgrade an active invocation even when branch labels are absent.
    let active_ids = active_branch.map(|b| b.event_id_set());
    let associated = associate_tool_event_iter(
        active_tool_events(events, active_branch),
        DEFAULT_TOOL_EXCERPT_CHARS,
    );
    let mut observations = Vec::new();

    for call in associated {
        // Enforce branch DAG isolation
        if let Some(branch_id) = &call.branch_id
            && let Some(active) = active_branch
            && active.branch_id.as_ref() != Some(branch_id)
        {
            continue; // Sibling fork/branch
        }

        if let Some(active_set) = &active_ids {
            let inv_in_branch = call
                .invocation_event_id
                .as_ref()
                .map(|id| active_set.contains(id))
                .unwrap_or(false);
            let res_in_branch = call
                .result_event_id
                .as_ref()
                .map(|id| active_set.contains(id))
                .unwrap_or(false);

            if !inv_in_branch && !res_in_branch {
                continue; // Neither invocation nor result is on the active branch
            }
        }

        let args_str = call.raw_arguments.as_ref().map(|a| a.as_str());
        let skill_match = resolver.resolve_tool_result(
            call.tool_name.as_str(),
            args_str,
            call.raw_result.as_ref().map(PrivateText::as_str),
        );

        let Some(matched) = skill_match else {
            continue; // Not a recognized skill tool
        };

        // Determine load state
        let state = match call.status {
            ToolStatus::Succeeded => {
                // A complete matched reference can contain diagnostic examples.
                // Those are content, not a failed loader response.
                if !call.error_lines.is_empty()
                    && !result_matches_known_content(
                        call.raw_result.as_ref().map(PrivateText::as_str),
                        &matched,
                    )
                {
                    LoadState::Attempted
                } else {
                    LoadState::ObservedLoaded
                }
            }
            ToolStatus::Failed | ToolStatus::Attempted | ToolStatus::Unknown => {
                LoadState::Attempted
            }
        };

        let event_id = call.invocation_event_id.or(call.result_event_id);
        // Association already deduplicates event delivery. Distinct loads of
        // the same skill are separate observations, even with equal outcomes.
        observations.push(LoadObservation {
            event_id,
            skill_id: matched.skill_id,
            state,
            source_content: matched.source_content,
            rendered_content: matched.rendered_content,
            identity: session_identity.clone(),
        });
    }

    observations
}

/// Extract verified `LoadedSkillRecord`s for eligibility and suppression evaluation.
pub fn extract_loaded_skill_records(
    events: &[NormalizedEvent],
    resolver: &impl SkillEvidenceResolver,
    active_branch: Option<&ActiveBranch>,
    current_epoch: &ContextEpoch,
) -> Vec<LoadedSkillRecord> {
    let active_ids = active_branch.map(|b| b.event_id_set());
    let associated = associate_tool_event_iter(
        active_tool_events(events, active_branch),
        DEFAULT_TOOL_EXCERPT_CHARS,
    );
    let epochs = active_branch.map(super::branch::event_epochs);
    let mut records = Vec::new();

    for call in associated {
        // Enforce branch DAG isolation
        if let Some(branch_id) = &call.branch_id
            && let Some(active) = active_branch
            && active.branch_id.as_ref() != Some(branch_id)
        {
            continue; // Sibling fork/branch
        }

        if let Some(active_set) = &active_ids {
            let inv_in_branch = call
                .invocation_event_id
                .as_ref()
                .map(|id| active_set.contains(id))
                .unwrap_or(false);
            let res_in_branch = call
                .result_event_id
                .as_ref()
                .map(|id| active_set.contains(id))
                .unwrap_or(false);

            if !inv_in_branch && !res_in_branch {
                continue;
            }
        }

        let args_str = call.raw_arguments.as_ref().map(|a| a.as_str());
        let skill_match = resolver.resolve_tool_result(
            call.tool_name.as_str(),
            args_str,
            call.raw_result.as_ref().map(PrivateText::as_str),
        );

        let Some(matched) = skill_match else {
            continue;
        };

        // Only successful loads without errors count as proven loaded records
        if call.status != ToolStatus::Succeeded
            || (!call.error_lines.is_empty()
                && !result_matches_known_content(
                    call.raw_result.as_ref().map(PrivateText::as_str),
                    &matched,
                ))
        {
            continue;
        }

        let event_id = call.invocation_event_id.or(call.result_event_id);
        // A load keeps the epoch of its own event; a later compaction must be
        // able to invalidate it. Without a branch no suppression is possible.
        let epoch = match (&epochs, &event_id) {
            (Some(epochs), Some(id)) => match epochs.get(id) {
                Some(epoch) => epoch.clone(),
                None => continue,
            },
            (Some(_), None) => continue,
            (None, _) => current_epoch.clone(),
        };
        // Retain each identified load: an earlier epoch or content revision
        // cannot erase later evidence that the reference is present again.
        records.push(LoadedSkillRecord {
            skill_id: matched.skill_id,
            event_id,
            turn_id: call.turn_id,
            usage_kind: matched.usage_kind,
            epoch,
            source_content: matched.source_content,
            rendered_content: matched.rendered_content,
            has_dynamic_arguments: matched.has_dynamic_arguments,
            turn_scoped: matched.turn_scoped,
        });
    }

    records
}

/// Filter events for remote provider context.
///
/// When `no_tools` is true:
/// - Tool arguments and results are stripped from all events.
/// - Tool role messages have text omitted.
///
/// When `no_tools` is false:
/// - Arguments and results are summarized to bounded length.
pub fn filter_events_for_provider(
    events: &[NormalizedEvent],
    no_tools: bool,
    max_excerpt_chars: usize,
) -> Vec<NormalizedEvent> {
    events
        .iter()
        .map(|event| {
            let mut filtered = event.clone();
            if let Some(tool) = &mut filtered.tool {
                if no_tools {
                    tool.arguments = None;
                    tool.result = None;
                } else {
                    if let Some(args) = &tool.arguments {
                        tool.arguments = Some(PrivateText::new(summarize_tool_arguments(
                            args.as_str(),
                            max_excerpt_chars,
                        )));
                    }
                    if let Some(res) = &tool.result {
                        let (excerpt, _) = summarize_tool_result(res.as_str(), max_excerpt_chars);
                        tool.result = Some(PrivateText::new(excerpt));
                    }
                }
            }

            if no_tools && filtered.role == Role::Tool {
                filtered.text = PrivateText::new("");
            }

            filtered
        })
        .collect()
}
