//! Normalized producers may explicitly select a causal cutoff after the current
//! request. Only declared parent edges can prove that relationship.

use super::{ActiveBranch, ContextError, EventKind, NormalizedContext, Role};
use crate::identity::EventId;
use std::collections::{BTreeMap, BTreeSet};

/// A validated local input and its optional explicitly bound event lineage.
/// The full envelope remains available for disclosure omission accounting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NormalizedInput {
    pub context: NormalizedContext,
    pub selected_branch: Option<ActiveBranch>,
}

/// Parse a bounded normalized envelope, including the optional top-level
/// `active_leaf_event_id`. Absent or null selectors retain the caller's legacy
/// cutoff. An invalid selector is a malformed input, never a fallback.
pub fn parse_normalized_input(bytes: &[u8]) -> Result<NormalizedInput, ContextError> {
    let mut value = super::decode_context_value(bytes)?;
    let selector = value
        .as_object_mut()
        .ok_or(ContextError::InvalidField)?
        .remove("active_leaf_event_id")
        .map(serde_json::from_value::<Option<EventId>>)
        .transpose()
        .map_err(|_| ContextError::InvalidActiveLeaf)?
        .flatten();
    let context = super::deserialize_context(value)?;
    let selected_branch = selector
        .as_ref()
        .map(|leaf| select(&context, leaf))
        .transpose()?;
    Ok(NormalizedInput {
        context,
        selected_branch,
    })
}

fn select(context: &NormalizedContext, leaf: &EventId) -> Result<ActiveBranch, ContextError> {
    let invalid = ContextError::InvalidActiveLeaf;
    let request = context.current_request.event_id.as_ref().ok_or(invalid)?;
    // Global event IDs have already been checked for unique definitions.
    // Equality of the optional scope fields is deliberate: null is a scope,
    // never permission to borrow a parent from a labelled agent or branch.
    let by_id: BTreeMap<_, _> = context
        .events
        .iter()
        .filter_map(|event| Some((event.event_id.as_ref()?, event)))
        .collect();
    let mut seen = BTreeSet::new();
    let mut events = Vec::new();
    let mut found_request = false;
    let mut next = Some(leaf);
    while let Some(id) = next {
        let event = by_id.get(id).copied().ok_or(invalid)?;
        if event.agent_id != context.agent_id
            || event.branch_id != context.branch_id
            || !seen.insert(id)
        {
            return Err(invalid);
        }
        if id == request {
            if event.role != Role::User
                || event.kind != EventKind::Message
                || event.text != context.current_request.text
            {
                return Err(invalid);
            }
            found_request = true;
        } else if !found_request
            && ((event.role == Role::User && event.kind == EventKind::Message)
                || event.kind == EventKind::TaskBoundary)
        {
            // A later request or independent task cannot inherit this prompt.
            return Err(invalid);
        }
        events.push(event.clone());
        next = event.parent_id.as_ref();
    }
    if !found_request {
        return Err(invalid);
    }
    events.reverse();
    let compaction_count = events
        .iter()
        .filter(|event| event.kind == EventKind::Compaction)
        .count();
    let task_boundary_count = events
        .iter()
        .filter(|event| event.kind == EventKind::TaskBoundary)
        .count();
    Ok(ActiveBranch {
        branch_id: context.branch_id.clone(),
        leaf_event_id: Some(leaf.clone()),
        events,
        current_epoch: super::branch::epoch_name(compaction_count as u64),
        compaction_count,
        task_boundary_count,
        ancestor_chain_truncated: false,
    })
}
