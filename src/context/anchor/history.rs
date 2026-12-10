//! One local history selection for directive extraction and provider rendering.
//!
//! Parent-linked inputs use the qualified branch resolver, never vector order
//! or timestamps. Flat normalized inputs retain their supplied order only within
//! the envelope's exact agent/branch namespace. No path or provider effects.

use crate::context::branch::{BranchResolution, BranchResolutionTarget, resolve_active_branch};
use crate::context::{EventKind, NormalizedContext, NormalizedEvent, Role};
use std::collections::BTreeMap;

const AMBIGUOUS: &str = "active request history cannot be resolved unambiguously";
const CONFLICT: &str = "active request history contains conflicting event definitions";
const WRONG_REQUEST: &str = "current request event does not match its declared scope or role";

/// Selected earlier events and whether their parent chain is incomplete.
/// The authoritative current prompt is excluded by identity, never equal text.
/// Selection precedes directive parsing, redaction, and message windowing.
pub(crate) fn select(
    context: &NormalizedContext,
) -> Result<(Vec<NormalizedEvent>, bool), &'static str> {
    select_at_leaf(context, None)
}

/// Native readers can prove that the selected leaf is later than the most
/// recent user message. Preserve that message's authority while including the
/// independently selected tool/lifecycle descendants in current history.
pub(crate) fn select_at_leaf(
    context: &NormalizedContext,
    leaf: Option<&crate::identity::EventId>,
) -> Result<(Vec<NormalizedEvent>, bool), &'static str> {
    select_with_branch(context, leaf, None)
}

/// Native readers retain response-fragment metadata that the normalized
/// envelope does not serialize. Reuse their resolved branch so another
/// metadata-free traversal cannot discard parallel tool descendants.
pub(crate) fn select_with_branch(
    context: &NormalizedContext,
    leaf: Option<&crate::identity::EventId>,
    resolved: Option<&crate::context::ActiveBranch>,
) -> Result<(Vec<NormalizedEvent>, bool), &'static str> {
    select_history(context, leaf, resolved, false)
}

/// Association needs the current user turn as a barrier when a selected leaf
/// includes later tool results. Retain that event in the same proven lineage;
/// callers must not disclose its text or count it as an extra history message.
pub(crate) fn select_for_tool_association(
    context: &NormalizedContext,
    leaf: Option<&crate::identity::EventId>,
    resolved: Option<&crate::context::ActiveBranch>,
) -> Result<(Vec<NormalizedEvent>, bool), &'static str> {
    select_history(context, leaf, resolved, true)
}

fn select_history(
    context: &NormalizedContext,
    leaf: Option<&crate::identity::EventId>,
    resolved: Option<&crate::context::ActiveBranch>,
    keep_current: bool,
) -> Result<(Vec<NormalizedEvent>, bool), &'static str> {
    if let Some(branch) = resolved {
        if leaf.is_some_and(|id| branch.leaf_event_id.as_ref() != Some(id)) {
            return Err(AMBIGUOUS);
        }
        let current = context
            .current_request
            .event_id
            .as_ref()
            .ok_or(WRONG_REQUEST)?;
        let mut found_current = false;
        let mut selected = Vec::with_capacity(branch.events.len());
        for event in &branch.events {
            if event.agent_id != context.agent_id {
                return Err(WRONG_REQUEST);
            }
            if event.event_id.as_ref() == Some(current) {
                if event.role != Role::User || event.kind != EventKind::Message {
                    return Err(WRONG_REQUEST);
                }
                found_current = true;
                if keep_current {
                    selected.push(event.clone());
                }
            } else {
                selected.push(event.clone());
            }
        }
        if !found_current {
            return Err(WRONG_REQUEST);
        }
        return Ok((selected, branch.ancestor_chain_truncated));
    }
    let in_scope = |event: &&NormalizedEvent| {
        event.agent_id == context.agent_id && event.branch_id == context.branch_id
    };
    let current = context.current_request.event_id.as_ref();
    let has_current = current.is_some_and(|id| {
        context
            .events
            .iter()
            .filter(in_scope)
            .any(|event| event.event_id.as_ref() == Some(id))
    });
    if !has_current
        && current.is_some_and(|id| {
            context
                .events
                .iter()
                .any(|event| event.event_id.as_ref() == Some(id))
        })
    {
        // A missing scoped event is not permission to select a foreign event
        // with that ID or to reinterpret some other leaf as the request.
        return Err(WRONG_REQUEST);
    }
    if has_current
        && context.events.iter().filter(in_scope).any(|event| {
            event.event_id.as_ref() == current
                && (event.role != Role::User || event.kind != EventKind::Message)
        })
    {
        return Err(WRONG_REQUEST);
    }

    // The absence of parent links is the existing flat normalized-input
    // contract, not evidence for merging branches. Explicit labels still scope
    // that sequence. Graph-bearing histories must never use this fallback.
    if !context
        .events
        .iter()
        .filter(in_scope)
        .any(|event| event.parent_id.is_some())
    {
        if leaf.is_some_and(|id| Some(id) != current) {
            return Err(AMBIGUOUS);
        }
        let mut selected = Vec::new();
        let mut seen = BTreeMap::new();
        let mut past_current = false;
        for event in context.events.iter().filter(in_scope) {
            if let Some(id) = &event.event_id {
                if let Some(previous) = seen.insert(id, event) {
                    if previous != event {
                        return Err(CONFLICT);
                    }
                    continue;
                }
                if Some(id) == current {
                    if keep_current {
                        selected.push(event.clone());
                    }
                    past_current = true;
                }
            }
            if !past_current {
                selected.push(event.clone());
            }
        }
        return Ok((selected, false));
    }

    // None is the unassigned agent namespace, not a wildcard. The branch
    // resolver can retain real same-agent ancestors but cannot import agents.
    let events: Vec<_> = context
        .events
        .iter()
        .filter(|event| event.agent_id == context.agent_id)
        .cloned()
        .collect();
    let target = BranchResolutionTarget {
        target_event_id: leaf
            .cloned()
            .or_else(|| if has_current { current.cloned() } else { None }),
        target_branch_id: context.branch_id.clone(),
        target_agent_id: context.agent_id.clone(),
    };
    let BranchResolution::Resolved(mut branch) = resolve_active_branch(&events, &target) else {
        return Err(AMBIGUOUS);
    };
    if has_current && current.is_some_and(|id| !branch.contains_event(id)) {
        return Err(WRONG_REQUEST);
    }
    // A graph entry without identity cannot be placed on the selected chain.
    // Count its omission as incomplete, rather than interpreting its prose.
    let incomplete = branch.ancestor_chain_truncated
        || context
            .events
            .iter()
            .filter(in_scope)
            .any(|event| event.event_id.is_none());
    if has_current && !keep_current {
        branch
            .events
            .retain(|event| event.event_id.as_ref() != current);
    }
    Ok((branch.events, incomplete))
}
