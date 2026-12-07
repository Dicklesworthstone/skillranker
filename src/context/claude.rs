//! Local selection of a Claude transcript's actual main-agent continuation.
//!
//! Normalization intentionally omits source-only session, sidechain and response
//! metadata. This boundary validates that metadata and follows the native graph
//! before deriving the latest user request. It never overlays or invents a user
//! prompt, and it never grants filesystem or network authority.

use crate::context::branch::{
    ActiveBranch, BranchResolutionTarget, resolve_active_branch_with_response_evidence,
};
use crate::context::jsonl::{JsonlSnapshot, SkipKind};
use crate::context::{CurrentRequest, EventKind, NormalizedEvent, Role};
use crate::identity::{AgentId, ContextEpoch, EventId, SessionId};
use crate::output::ErrorKind;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaudeSelectionError {
    MalformedTranscript,
    SessionMismatch,
    WorkspaceMismatch,
    AmbiguousBranch,
    IncompleteHistory,
    MissingCurrentRequest,
}

impl ClaudeSelectionError {
    pub const fn kind(self) -> ErrorKind {
        match self {
            Self::MalformedTranscript => ErrorKind::MalformedInput,
            Self::SessionMismatch => ErrorKind::MissingSession,
            Self::WorkspaceMismatch => ErrorKind::InvalidUsage,
            Self::AmbiguousBranch => ErrorKind::AmbiguousBranch,
            Self::IncompleteHistory | Self::MissingCurrentRequest => ErrorKind::InsufficientContext,
        }
    }
}

impl std::fmt::Display for ClaudeSelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MalformedTranscript => {
                "Claude transcript contains invalid or conflicting records"
            }
            Self::SessionMismatch => "Claude transcript session identity does not match",
            Self::WorkspaceMismatch => "Claude transcript belongs to a different workspace",
            Self::AmbiguousBranch => "Claude transcript has no unambiguous main-agent continuation",
            Self::IncompleteHistory => {
                "Claude snapshot has unread records after its retained window"
            }
            Self::MissingCurrentRequest => {
                "Claude active branch has no complete retained user request"
            }
        })
    }
}

impl std::error::Error for ClaudeSelectionError {}

/// Compare a Claude cwd declaration with the already selected workspace.
/// Source text cannot redirect the reader or authorize a filesystem lookup.
pub(crate) fn workspace_matches(declared: &str, workspace: &Path) -> bool {
    let path = Path::new(declared);
    path.is_absolute()
        && !path.components().any(|part| part == Component::ParentDir)
        && path.components().eq(workspace.components())
}

/// Validated local records, also usable by bounded observation ingestion.
/// An incremental prefix is not proof of the latest live request: callers that
/// need that request must use select_claude_snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudeSnapshotContext {
    pub events: Vec<NormalizedEvent>,
    pub responses: BTreeMap<EventId, String>,
    pub session_id: Option<SessionId>,
    pub agent_id: Option<AgentId>,
    pub partial: bool,
    pub had_parent_links: bool,
    omitted_attachments: BTreeSet<EventId>,
    anonymous_attachments: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudeTranscriptSelection {
    /// Main-agent records including source-only lineage placeholders.
    pub events: Vec<NormalizedEvent>,
    /// Exact native continuation plus proven completed response companions.
    pub branch: ActiveBranch,
    pub current_request: CurrentRequest,
    pub session_id: Option<SessionId>,
    pub agent_id: Option<AgentId>,
    pub partial: bool,
}

/// Validate only local identity and project the bounded main-agent records.
/// Missing source identity stays unknown; an expected session cannot manufacture
/// one. Contradictory declarations are rejected even on excluded sidechains.
pub fn validate_claude_snapshot(
    snapshot: &JsonlSnapshot,
    workspace: &Path,
    expected_session: Option<&SessionId>,
) -> Result<ClaudeSnapshotContext, ClaudeSelectionError> {
    if snapshot
        .skipped
        .iter()
        .any(|record| matches!(record.kind, SkipKind::Corrupt | SkipKind::DuplicateKey))
    {
        return Err(ClaudeSelectionError::MalformedTranscript);
    }
    let mut events = Vec::new();
    let mut responses = BTreeMap::new();
    let mut observed_session = None;
    let mut main_session = None;
    let mut had_parent_links = false;
    let mut seen_ids = BTreeSet::new();
    let mut seen_indices = BTreeSet::new();
    let mut source_parents = BTreeSet::new();
    let mut fragment_ids = BTreeSet::new();
    let mut omitted_attachments = BTreeSet::new();
    let mut anonymous_attachments = false;
    let mut partial = snapshot.incomplete_tail
        || snapshot.truncated_history
        || snapshot.unread_backlog
        || snapshot.missing_tool_counterpart;

    for record in &snapshot.native_records {
        if let Some(session) = &record.session_id {
            if expected_session.is_some_and(|expected| expected != session)
                || observed_session
                    .as_ref()
                    .is_some_and(|observed| observed != session)
            {
                return Err(ClaudeSelectionError::SessionMismatch);
            }
            observed_session = Some(session.clone());
            if !record.sidechain {
                main_session = Some(session.clone());
            }
        }
        if let Some(declared) = &record.workspace
            && !workspace_matches(declared, workspace)
        {
            return Err(ClaudeSelectionError::WorkspaceMismatch);
        }
        had_parent_links |= !record.sidechain && record.parent_declared;
        partial |= record.content_omitted;
        let projected = match (record.event_index, record.placeholder.as_ref()) {
            (Some(index), None) if record.event_count > 0 => {
                let end = index
                    .checked_add(record.event_count)
                    .ok_or(ClaudeSelectionError::MalformedTranscript)?;
                if !(index..end).all(|index| seen_indices.insert(index)) {
                    return Err(ClaudeSelectionError::MalformedTranscript);
                }
                snapshot
                    .events
                    .get(index..end)
                    .ok_or(ClaudeSelectionError::MalformedTranscript)?
            }
            (None, Some(event)) if record.event_count == 0 && !record.carrier => {
                std::slice::from_ref(event)
            }
            (None, None)
                if record.event_count == 0 && !record.carrier && !record.content_omitted =>
            {
                continue;
            }
            _ => return Err(ClaudeSelectionError::MalformedTranscript),
        };
        // Internal fragment links do not turn a legacy source with no parent
        // declarations into a native graph with several independent roots.
        had_parent_links |= !record.sidechain
            && projected
                .first()
                .is_some_and(|event| event.parent_id.is_some());
        if let Some(parent) = projected.first().and_then(|event| event.parent_id.as_ref()) {
            source_parents.insert(parent.clone());
        }
        if record.event_count > 1 {
            fragment_ids.extend(
                projected[..projected.len() - 1]
                    .iter()
                    .filter_map(|event| event.event_id.clone()),
            );
        }
        if record.carrier && projected.len() < 2 {
            return Err(ClaudeSelectionError::MalformedTranscript);
        }
        for (position, event) in projected.iter().enumerate() {
            if let Some(id) = &event.event_id
                && !seen_ids.insert(id.clone())
            {
                return Err(ClaudeSelectionError::MalformedTranscript);
            }
            let carrier = record.carrier && position + 1 == projected.len();
            if carrier
                && (event.role != Role::System
                    || event.kind != EventKind::Message
                    || !event.text.as_str().is_empty()
                    || event.tool.is_some())
            {
                return Err(ClaudeSelectionError::MalformedTranscript);
            }
            if record.sidechain {
                continue;
            }
            if let Some(response) = &record.response_id {
                let id = event
                    .event_id
                    .as_ref()
                    .ok_or(ClaudeSelectionError::MalformedTranscript)?;
                if event.role != Role::Assistant && !carrier {
                    return Err(ClaudeSelectionError::MalformedTranscript);
                }
                responses.insert(id.clone(), response.clone());
            }
            if record.attachments_omitted {
                match &event.event_id {
                    Some(id) => {
                        omitted_attachments.insert(id.clone());
                    }
                    None => anonymous_attachments = true,
                }
            }
            events.push(event.clone());
        }
    }
    if seen_indices.len() != snapshot.events.len()
        || !source_parents.is_disjoint(&fragment_ids)
        || (had_parent_links && events.iter().any(|event| event.event_id.is_none()))
    {
        return Err(ClaudeSelectionError::MalformedTranscript);
    }
    let agent_id = events
        .first()
        .and_then(|event| event.agent_id.clone())
        .filter(|agent| {
            events
                .iter()
                .all(|event| event.agent_id.as_ref() == Some(agent))
        });
    Ok(ClaudeSnapshotContext {
        events,
        responses,
        session_id: main_session,
        agent_id,
        partial,
        had_parent_links,
        omitted_attachments,
        anonymous_attachments,
    })
}

/// Select the continuation by source graph structure, then choose the latest
/// actual user instruction on that continuation. A known unread suffix cannot
/// be treated as a completed live snapshot. A bounded historical tail may still
/// retain a useful request, but remains explicitly partial.
pub fn select_claude_snapshot(
    snapshot: &JsonlSnapshot,
    workspace: &Path,
    expected_session: Option<&SessionId>,
    target: &BranchResolutionTarget,
) -> Result<ClaudeTranscriptSelection, ClaudeSelectionError> {
    if snapshot.unread_backlog {
        return Err(ClaudeSelectionError::IncompleteHistory);
    }
    let validated = validate_claude_snapshot(snapshot, workspace, expected_session)?;
    let branch = if validated.had_parent_links {
        resolve_active_branch_with_response_evidence(
            &validated.events,
            target,
            &validated.responses,
        )
        .active_branch()
        .cloned()
        .ok_or(ClaudeSelectionError::AmbiguousBranch)?
    } else {
        legacy_linear_branch(&validated.events, target, snapshot.truncated_history)?
    };
    let current = branch
        .events
        .iter()
        .rev()
        .find(|event| event.role == Role::User && event.kind == EventKind::Message)
        .ok_or(ClaudeSelectionError::MissingCurrentRequest)?;
    if current.text.as_str().trim().is_empty() {
        return Err(ClaudeSelectionError::MissingCurrentRequest);
    }
    let attachments_omitted = current
        .event_id
        .as_ref()
        .map_or(validated.anonymous_attachments, |id| {
            validated.omitted_attachments.contains(id)
        });
    let current_request = CurrentRequest {
        event_id: current.event_id.clone(),
        text: current.text.clone(),
        attachments_omitted,
        essential_attachment_missing: false,
    };
    let agent_id = branch
        .events
        .last()
        .and_then(|event| event.agent_id.clone());
    let partial = validated.partial || branch.ancestor_chain_truncated;
    Ok(ClaudeTranscriptSelection {
        events: validated.events,
        branch,
        current_request,
        session_id: validated.session_id,
        agent_id,
        partial,
    })
}

/// Older linear records omit parent fields entirely. This explicit fallback is
/// never applied to multiple declared native roots, a native fork, or mixed
/// agent/branch namespaces. No source links or event identities are invented.
pub(crate) fn legacy_linear_branch(
    events: &[NormalizedEvent],
    target: &BranchResolutionTarget,
    truncated: bool,
) -> Result<ActiveBranch, ClaudeSelectionError> {
    let selected: Vec<_> = events
        .iter()
        .filter(|event| {
            target
                .target_agent_id
                .as_ref()
                .is_none_or(|id| event.agent_id.as_ref() == Some(id))
                && target
                    .target_branch_id
                    .as_ref()
                    .is_none_or(|id| event.branch_id.as_ref() == Some(id))
        })
        .collect();
    let first = selected
        .first()
        .ok_or(ClaudeSelectionError::MissingCurrentRequest)?;
    if selected
        .iter()
        .any(|event| event.agent_id != first.agent_id || event.branch_id != first.branch_id)
    {
        return Err(ClaudeSelectionError::AmbiguousBranch);
    }
    let end = match target.target_event_id.as_ref() {
        Some(id) => selected
            .iter()
            .position(|event| event.event_id.as_ref() == Some(id))
            .ok_or(ClaudeSelectionError::AmbiguousBranch)?,
        None => selected.len() - 1,
    };
    let events: Vec<_> = selected[..=end]
        .iter()
        .map(|event| (**event).clone())
        .collect();
    let compaction_count = events
        .iter()
        .filter(|event| event.kind == EventKind::Compaction)
        .count();
    let task_boundary_count = events
        .iter()
        .filter(|event| event.kind == EventKind::TaskBoundary)
        .count();
    Ok(ActiveBranch {
        branch_id: events.last().and_then(|event| event.branch_id.clone()),
        leaf_event_id: events.last().and_then(|event| event.event_id.clone()),
        events,
        current_epoch: ContextEpoch::new(format!("epoch-{compaction_count}"))
            .map_err(|_| ClaudeSelectionError::MalformedTranscript)?,
        compaction_count,
        task_boundary_count,
        ancestor_chain_truncated: truncated,
    })
}
