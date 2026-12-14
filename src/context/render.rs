//! Select the active request's history before rendering or disclosing any prose.
//! Payload formatting and redaction retain their existing implementation.

mod labels;
mod payload;
mod session;

#[cfg(test)]
mod retrieval_tests;

pub use payload::{
    IMAGE_OMISSION_MARKER, MEDIA_OMISSION_MARKER, RenderContextError, RenderContextOptions,
    RenderedContextPayload, RenderedLoadedReference, RenderedMessage, RenderedProjectSignals,
    RenderedSessionState, detect_languages_from_markers, is_sr_advisory_text, sanitize_media_data,
    strip_advisory_from_non_user, strip_thinking_blocks,
};

pub use labels::TOOL_LABEL_SCALARS;
pub use session::{
    SESSION_REFERENCE_RECORDS, SESSION_REFERENCE_SUMMARY_SCALARS, SESSION_STATE_SCALARS,
};

use crate::context::{
    EventKind, NormalizedContext, NormalizedEvent, PrivateText, Role, ToolStatus,
};
use crate::output::ContextQuality;
use crate::privacy::{ContextProfile, DisclosureReceipt, SourceCategory};
use std::collections::{BTreeMap, BTreeSet};

/// Aggregate local diagnostic context; matches the Quill compiler's per-source
/// input budget. A single tool result cannot consume the whole query source.
pub const RECENT_ERROR_SCALARS: usize = 4096;
const RECENT_ERROR_RESULT_SCALARS: usize = 512;

/// Legacy combined records contain both halves on an assistant/tool message.
/// A tool-shaped payload on user or system prose confers no execution evidence.
fn inline_call(event: &NormalizedEvent) -> bool {
    event.kind == EventKind::Message
        && matches!(event.role, Role::Assistant | Role::Tool)
        && event
            .tool
            .as_ref()
            .is_some_and(|tool| tool.arguments.is_some() && tool.result.is_some())
}

/// Combined receipts participate in the same call-identity checks as separate
/// invocations/results. Preserve uncertainty in provider context before any
/// inline normalization or removal of the current user-turn barrier.
fn mark_ambiguous_inline_calls(events: &mut [NormalizedEvent]) {
    if !events.iter().any(inline_call) {
        return;
    }

    // Association needs presence, identity and status, not private bodies.
    // Temporary positions also support normalized records without event IDs;
    // they never replace the source identities or leave this projection.
    let mut positions = BTreeMap::new();
    let association_events: Vec<_> = events
        .iter()
        .enumerate()
        .map(|(index, event)| {
            let id = crate::identity::EventId::new(format!("provider-tool-{index}"))
                .expect("bounded local event position");
            positions.insert(id.clone(), index);
            NormalizedEvent {
                event_id: Some(id),
                parent_id: None,
                turn_id: event.turn_id.clone(),
                agent_id: event.agent_id.clone(),
                branch_id: event.branch_id.clone(),
                role: event.role,
                kind: event.kind,
                timestamp_unix_ms: None,
                text: PrivateText::default(),
                tool: event.tool.as_ref().map(|tool| crate::context::ToolEvent {
                    call_id: tool.call_id.clone(),
                    name: tool.name.clone(),
                    status: tool.status,
                    arguments: tool.arguments.as_ref().map(|_| PrivateText::default()),
                    result: tool.result.as_ref().map(|_| PrivateText::default()),
                }),
            }
        })
        .collect();
    for call in crate::context::tool::associate_tool_events(&association_events, 0) {
        if call.status != ToolStatus::Unknown {
            continue;
        }
        // Downgrade both sides, including any dedicated record involved in
        // the conflict. Diagnostic text remains available with unknown status.
        for id in [call.invocation_event_id, call.result_event_id]
            .into_iter()
            .flatten()
        {
            if let Some(index) = positions.get(&id)
                && let Some(tool) = &mut events[*index].tool
            {
                tool.status = ToolStatus::Unknown;
            }
        }
    }
}

/// Resolve a tool reference on the selected lineage. Later leaf activity,
/// another task's result, or an older success must never substitute for the
/// result immediately preceding the referring user instruction. Without
/// any tool history a generic discussion of tool output stays prompt-only.
fn referenced_tool(
    request: &str,
    history: &[NormalizedEvent],
    request_position: usize,
    anchor: Option<usize>,
) -> Result<Option<usize>, RenderContextError> {
    use crate::privacy::is_essential_tool_reference;

    let end = if is_essential_tool_reference(request) {
        request_position
    } else if let Some(index) =
        anchor.filter(|&i| is_essential_tool_reference(history[i].text.as_str()))
    {
        index
    } else {
        return Ok(None);
    };
    let tool_event = |event: &NormalizedEvent| {
        matches!(
            event.kind,
            EventKind::ToolInvocation | EventKind::ToolResult
        ) || (event.kind == EventKind::Message && event.role == Role::Tool)
            || inline_call(event)
    };
    if let Some(index) = history[..end].iter().rposition(tool_event) {
        if !history[index..end]
            .iter()
            .any(|event| matches!(event.kind, EventKind::TaskBoundary | EventKind::SessionEnd))
        {
            return Ok(Some(index));
        }
    } else if !history[end..].iter().any(tool_event) {
        return Ok(None);
    }
    Err(RenderContextError::UnsupportedContext(
        "no tool result belongs to the referring task".to_owned(),
    ))
}

/// Select recent diagnostic text for local retrieval using the same active
/// history and disclosure policy as provider rendering. It never uses tool
/// arguments, follows paths, or gives tool text directive authority.
///
/// Only unambiguously associated, completed tool results in the configured
/// recent window or explicitly referenced by the active task contribute.
/// Lifecycle boundaries discard earlier diagnostics. Sibling agents, future
/// events, orphan results and ambiguous calls cannot influence candidate
/// admission. Redact complete fields before selecting error
/// lines or truncating, including diagnostics buried in otherwise long output.
pub fn retrieval_error_context(
    context: &NormalizedContext,
    options: &RenderContextOptions<'_>,
) -> Result<PrivateText, RenderContextError> {
    retrieval_error_context_at_leaf(context, options, None)
}

pub(crate) fn retrieval_error_context_at_leaf(
    context: &NormalizedContext,
    options: &RenderContextOptions<'_>,
    leaf: Option<&crate::identity::EventId>,
) -> Result<PrivateText, RenderContextError> {
    retrieval_error_context_with_branch(context, options, leaf, None)
}

pub(crate) fn retrieval_error_context_with_branch(
    context: &NormalizedContext,
    options: &RenderContextOptions<'_>,
    leaf: Option<&crate::identity::EventId>,
    branch: Option<&crate::context::ActiveBranch>,
) -> Result<PrivateText, RenderContextError> {
    use crate::context::tool::{associate_tool_events, head_tail_truncate, summarize_tool_result};

    if options.no_tools || options.context_profile == ContextProfile::Minimal {
        return Ok(PrivateText::new(""));
    }
    let (history, _) =
        super::anchor::history::select_for_tool_association(context, leaf, branch)
            .map_err(|reason| RenderContextError::UnsupportedContext(reason.to_owned()))?;
    let current_position = context.current_request.event_id.as_ref().and_then(|id| {
        history
            .iter()
            .position(|event| event.event_id.as_ref() == Some(id))
    });
    let request = context.current_request.text.as_str();
    let request_position = current_position.unwrap_or(history.len());
    let anchor = if super::anchor::is_terse_continuation(request) {
        super::anchor::task_antecedent(&history[..request_position])
    } else {
        None
    };
    let required_tool = referenced_tool(request, &history, request_position, anchor)?
        .filter(|_| options.max_messages > usize::from(anchor.is_some()));
    // The current request participates only as an association barrier. Keep
    // recency positions identical to the provider history that excludes it.
    let history_position =
        |index: usize| index - usize::from(current_position.is_some_and(|current| current < index));
    let task_start = history
        .iter()
        .rposition(|event| {
            matches!(
                event.kind,
                EventKind::TurnBoundary
                    | EventKind::TaskBoundary
                    | EventKind::Compaction
                    | EventKind::Resume
                    | EventKind::SessionEnd
            )
        })
        .map_or(0, |index| history_position(index) + 1);
    let history_len = history.len() - usize::from(current_position.is_some());
    let mut recent_start = history_len.saturating_sub(options.max_messages);
    // If an essential result predates the window it takes one slot from
    // optional history. It still needs a proved invocation in this task.
    if required_tool.is_some_and(|index| index < recent_start) {
        recent_start += 1;
    }
    // Flat normalized inputs may legitimately omit event IDs. Give every
    // selected clone a unique position-only ID for association; these IDs never
    // escape this local selection or replace the context's actual provenance.
    let mut positions = BTreeMap::new();
    let events: Vec<_> = history
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            let tool_record = match (event.kind, event.role) {
                (EventKind::ToolInvocation, Role::Assistant | Role::Tool)
                | (EventKind::ToolResult, Role::Tool) => true,
                (EventKind::Message, _) => inline_call(event),
                _ => false,
            };
            let barrier = (event.kind == EventKind::Message && event.role == Role::User)
                || matches!(
                    event.kind,
                    EventKind::TurnBoundary
                        | EventKind::TaskBoundary
                        | EventKind::Compaction
                        | EventKind::Resume
                        | EventKind::SessionEnd
                );
            if !tool_record && !barrier {
                return None;
            }
            let mut event = event.clone();
            let id = crate::identity::EventId::new(format!("retrieval-error-{index}"))
                .expect("bounded local event position");
            positions.insert(id.clone(), history_position(index));
            event.event_id = Some(id);
            event.text = PrivateText::default();
            if !tool_record {
                // A user or lifecycle record only retires associations; even
                // a supplied tool payload cannot turn it into a diagnostic.
                event.tool = None;
            } else if let Some(tool) = &mut event.tool {
                // The original legacy message proved that both invocation
                // and result were present. Preserve that fact before removing
                // private arguments: the shared associator deliberately
                // refuses a result-only Message as an orphan. Normalize only
                // this selected clone so calls still pass through its exact
                // identity, ambiguity, and turn-boundary checks.
                if event.kind == EventKind::Message {
                    event.kind = EventKind::ToolInvocation;
                }
                tool.arguments = None;
            }
            Some(event)
        })
        .collect();
    // Keep barriers and earlier call identities until after association. A
    // turn change retires name-only pairs, but only compaction resets exact
    // call-ID collisions. Windowing first would discard that evidence.
    let associated = associate_tool_events(&events, RECENT_ERROR_RESULT_SCALARS);
    let mut completed: Vec<_> = associated
        .iter()
        .filter_map(|call| {
            let invocation = call.invocation_event_id.as_ref()?;
            if !matches!(call.status, ToolStatus::Failed | ToolStatus::Succeeded) {
                return None;
            }
            let result = call.result_event_id.as_ref().unwrap_or(invocation);
            let index = *positions.get(result)?;
            (*positions.get(invocation)? >= task_start
                && (index >= recent_start || Some(index) == required_tool))
                .then_some((index, call))
        })
        .collect();
    completed.sort_by_key(|(index, _)| (Some(*index) != required_tool, std::cmp::Reverse(*index)));

    let mut text = String::new();
    let mut scalars = 0;
    let mut seen = BTreeSet::new();
    for (_, call) in completed {
        let Some(raw) = &call.raw_result else {
            continue;
        };
        let cleaned =
            strip_advisory_from_non_user(Role::Tool, &strip_thinking_blocks(raw.as_str()));
        let sanitized = sanitize_media_data(&cleaned);
        let redacted = options.redactor.redact_field(&sanitized)?.into_string();
        let (excerpt, errors) = summarize_tool_result(&redacted, RECENT_ERROR_RESULT_SCALARS);
        let diagnostic = if errors.is_empty() {
            if call.status != ToolStatus::Failed {
                continue;
            }
            excerpt
        } else {
            // Pick diagnostic lines before excerpting: head/tail alone loses a
            // compiler error surrounded by progress output. Bound each line and
            // the joined result so one long line cannot hide every later one.
            errors
                .iter()
                .take(4)
                .map(|line| head_tail_truncate(line, (RECENT_ERROR_RESULT_SCALARS - 3) / 4))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let remaining = RECENT_ERROR_SCALARS - scalars;
        let separator = usize::from(!text.is_empty());
        if remaining <= separator {
            break;
        }
        let diagnostic = head_tail_truncate(&diagnostic, remaining - separator);
        if diagnostic.is_empty() || !seen.insert(diagnostic.clone()) {
            continue;
        }
        if separator != 0 {
            text.push('\n');
        }
        scalars += separator + diagnostic.chars().count();
        text.push_str(&diagnostic);
    }
    Ok(PrivateText::new(text))
}

fn category_counts<'a>(events: impl Iterator<Item = &'a NormalizedEvent>) -> [usize; 2] {
    let mut counts = [0usize; 2];
    for event in events {
        match event.kind {
            EventKind::ToolInvocation | EventKind::ToolResult => counts[1] += 1,
            EventKind::Message if event.role == Role::Tool || inline_call(event) => counts[1] += 1,
            EventKind::Message => counts[0] += 1,
            _ => {}
        }
    }
    counts
}

/// Keep the original envelope unchanged. Do not clone all sibling event bodies
/// into a replacement envelope before overwriting its events field.
fn project(
    context: &NormalizedContext,
) -> Result<(NormalizedContext, bool, [usize; 2], usize), RenderContextError> {
    project_at_leaf(context, None)
}

fn project_at_leaf(
    context: &NormalizedContext,
    leaf: Option<&crate::identity::EventId>,
) -> Result<(NormalizedContext, bool, [usize; 2], usize), RenderContextError> {
    project_with_branch(context, leaf, None)
}

fn project_with_branch(
    context: &NormalizedContext,
    leaf: Option<&crate::identity::EventId>,
    branch: Option<&crate::context::ActiveBranch>,
) -> Result<(NormalizedContext, bool, [usize; 2], usize), RenderContextError> {
    let (mut events, incomplete) =
        super::anchor::history::select_for_tool_association(context, leaf, branch)
            .map_err(|reason| RenderContextError::UnsupportedContext(reason.to_owned()))?;
    mark_ambiguous_inline_calls(&mut events);
    // A selected native leaf can include later assistant actions. Keep their
    // history, but a user's "above" refers only to events preceding the turn.
    let request_position = context.current_request.event_id.as_ref().and_then(|id| {
        events
            .iter()
            .position(|event| event.event_id.as_ref() == Some(id))
    });
    if let Some(index) = request_position {
        events.remove(index);
    }
    let request_position = request_position.unwrap_or(events.len());
    if leaf.is_some() {
        // Native lifecycle summaries are current model context, but never
        // become user instructions. Only this provider projection changes
        // their kind; local load extraction retains the original epoch marker.
        for event in &mut events {
            if event.kind == EventKind::Compaction && !event.text.as_str().is_empty() {
                event.kind = EventKind::Message;
                event.role = Role::System;
            }
        }
    }
    // Apply tool disclosure rules before preparing labels or windowing.
    // Some producers duplicate the raw call in message text. Do not send that
    // copy as assistant prose, especially with --no-tools. Keep the original
    // source and the local evidence used for observation untouched.
    for event in &mut events {
        if inline_call(event) {
            event.kind = EventKind::ToolInvocation;
            event.text = PrivateText::default();
        }
    }
    let selected = category_counts(events.iter());
    let original = category_counts(context.events.iter().filter(|event| {
        // Only the actual current event is excluded from history accounting;
        // a foreign event reusing its bare ID is still an omitted event.
        !(context.current_request.event_id.is_some()
            && event.event_id == context.current_request.event_id
            && event.agent_id == context.agent_id
            && event.branch_id == context.branch_id)
    }));
    let omitted = [
        original[0].saturating_sub(selected[0]),
        original[1].saturating_sub(selected[1]),
    ];
    let projected = NormalizedContext {
        schema_version: context.schema_version,
        harness: context.harness.clone(),
        producer_id: context.producer_id.clone(),
        workspace_root: context.workspace_root.clone(),
        session_id: context.session_id.clone(),
        agent_id: context.agent_id.clone(),
        branch_id: context.branch_id.clone(),
        context_epoch: context.context_epoch.clone(),
        current_request: context.current_request.clone(),
        events,
        explicit_skill_references: context.explicit_skill_references.clone(),
        supplied_loads: context.supplied_loads.clone(),
    };
    Ok((projected, incomplete, omitted, request_position))
}

fn finalize(
    payload: &mut RenderedContextPayload,
    incomplete: bool,
    options: &RenderContextOptions<'_>,
) -> Result<usize, RenderContextError> {
    if incomplete && payload.context_quality != ContextQuality::Insufficient {
        payload.context_quality = ContextQuality::Partial;
    }
    let bytes = serde_json::to_vec(payload)
        .map_err(|error| RenderContextError::Serialization(error.to_string()))?;
    options.redactor.inspect_payload(&bytes)?;
    Ok(bytes.len())
}

/// Render only selected history, and account for excluded messages by category
/// without inspecting or disclosing their bodies, identifiers, or arguments.
/// Unresolved history returns an error before any payload can be published.
pub fn render_context_and_receipt(
    context: &NormalizedContext,
    options: &RenderContextOptions<'_>,
) -> Result<(RenderedContextPayload, DisclosureReceipt), RenderContextError> {
    render_context_and_receipt_at_leaf(context, options, None)
}

pub(crate) fn render_context_and_receipt_at_leaf(
    context: &NormalizedContext,
    options: &RenderContextOptions<'_>,
    leaf: Option<&crate::identity::EventId>,
) -> Result<(RenderedContextPayload, DisclosureReceipt), RenderContextError> {
    render_context_and_receipt_with_branch(context, options, leaf, None)
}

pub(crate) fn render_context_and_receipt_with_branch(
    context: &NormalizedContext,
    options: &RenderContextOptions<'_>,
    leaf: Option<&crate::identity::EventId>,
    branch: Option<&crate::context::ActiveBranch>,
) -> Result<(RenderedContextPayload, DisclosureReceipt), RenderContextError> {
    let (mut context, incomplete, omitted, request_position) =
        project_with_branch(context, leaf, branch)?;
    let labels = labels::prepare(&mut context, options)?;
    let (prepared, session_receipt) = session::prepare(options)?;
    let incomplete = incomplete
        || session_receipt.omitted_count != 0
        || session_receipt.truncated_count != 0
        || labels.truncated != 0;
    let (mut rendered, mut receipt) =
        payload::render_context_and_receipt(&context, &prepared, request_position)?;
    receipt.disclosed_bytes = finalize(&mut rendered, incomplete, options)?;
    receipt.context_quality = rendered.context_quality;
    for category in &mut receipt.categories {
        if category.category == SourceCategory::SessionState {
            *category = session_receipt.clone();
            continue;
        }
        if category.category == SourceCategory::ToolEvents {
            category.redaction_count += labels.redactions;
            category.truncated_count += labels.truncated;
        }
        let count = match category.category {
            SourceCategory::MessageHistory => omitted[0],
            SourceCategory::ToolEvents => omitted[1],
            _ => 0,
        };
        category.omitted_count += count;
    }
    receipt.total_included = receipt
        .categories
        .iter()
        .map(|category| category.included_count)
        .sum();
    receipt.total_omitted = receipt
        .categories
        .iter()
        .map(|category| category.omitted_count)
        .sum();
    receipt.total_truncated = receipt
        .categories
        .iter()
        .map(|category| category.truncated_count)
        .sum();
    receipt.total_redactions = receipt
        .categories
        .iter()
        .map(|category| category.redaction_count)
        .sum();
    Ok((rendered, receipt))
}

/// Payload-only entry point with the same history and privacy checks as the
/// receipt-producing API. Neither entry point exposes the unprojected renderer.
pub fn render_context(
    context: &NormalizedContext,
    options: &RenderContextOptions<'_>,
) -> Result<RenderedContextPayload, RenderContextError> {
    let (mut context, incomplete, _, request_position) = project(context)?;
    let labels = labels::prepare(&mut context, options)?;
    let (prepared, session_receipt) = session::prepare(options)?;
    let incomplete = incomplete
        || session_receipt.omitted_count != 0
        || session_receipt.truncated_count != 0
        || labels.truncated != 0;
    let mut rendered = payload::render_context(&context, &prepared, request_position)?;
    finalize(&mut rendered, incomplete, options)?;
    Ok(rendered)
}
