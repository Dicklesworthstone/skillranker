//! Authoritative Claude prompt overlay and transcript validation.
//!
//! For Claude `UserPromptSubmit`, the stdin `prompt` is authoritative for the new
//! request; it may not yet appear in the transcript on disk.
//!
//! Invariants:
//! - Stdin prompt is overlaid once into the session history.
//! - Deduplication uses event/message identity (`prompt_id`), never prompt text equality alone.
//!   Repeated identical user messages across turns are distinct turns.
//! - First prompt in a session (transcript file missing on disk) is valid:
//!   records `ContextQuality::PromptOnly`.
//! - Malformed existing transcripts must NOT silently become an empty history;
//!   they are rejected with a sanitized diagnostic.
//! - Transcript paths grant read access only to that specific regular file:
//!   directories, FIFOs, character/block devices, and unauthorized symlinks are rejected.
//! - Session and branch identifiers must match; cross-session reads are forbidden.

use crate::adapter::{ClaudeUserPromptSubmit, decode_json};
use crate::authorized_read::{AuthorizedRoot, AuthorizedRoots, FileKind, ReadError};
use crate::context::branch::{
    ActiveBranch, BranchResolutionTarget, resolve_active_branch_with_response_evidence,
};
use crate::context::jsonl::{
    MAX_NATIVE_PROJECTED_EVENTS, NativeRecordMetadata, SkipKind, parse_snapshot_record,
};
use crate::context::{CurrentRequest, EventKind, NormalizedEvent, PrivateText, Role};
use crate::identity::{BranchId, EventId, SessionId};
use crate::limits::{
    NATIVE_TRANSCRIPT_TAIL_BYTES, NATIVE_TRANSCRIPT_TAIL_RECORDS, ONE_TRANSCRIPT_RECORD_BYTES,
};
use crate::output::ContextQuality;
use crate::runtime::EntryClock;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Error encountered during Claude prompt overlay processing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OverlayError {
    InvalidHookEvent(String),
    MissingPrompt,
    TranscriptPathForbidden(String),
    TranscriptIsDirectory(PathBuf),
    TranscriptIsDeviceOrFifo(PathBuf),
    MalformedTranscript(String),
    SessionMismatch {
        hook_session: SessionId,
        transcript_session: SessionId,
    },
    CrossSessionReadForbidden,
    WorkspaceMismatch,
    SupersededPrompt,
    AmbiguousBranch,
    /// A background-task notification delivered inside a turn already under
    /// way under the same prompt id: not a user turn (sr-jdji).
    NotificationInTurn,
    Deadline,
}

impl fmt::Display for OverlayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHookEvent(name) => write!(f, "unsupported hook event: {name}"),
            Self::MissingPrompt => f.write_str("hook stdin payload is missing prompt text"),
            Self::TranscriptPathForbidden(reason) => {
                write!(f, "transcript path is forbidden: {reason}")
            }
            Self::TranscriptIsDirectory(_) => f.write_str("transcript path is a directory"),
            Self::TranscriptIsDeviceOrFifo(_) => f.write_str("transcript path is a device or FIFO"),
            Self::MalformedTranscript(err) => {
                write!(f, "existing transcript file is malformed: {err}")
            }
            Self::SessionMismatch { .. } => {
                f.write_str("transcript session does not match hook session")
            }
            Self::AmbiguousBranch => f.write_str("transcript branch cannot be resolved"),
            Self::NotificationInTurn => {
                f.write_str("a task notification inside a running turn is not a user turn")
            }
            Self::Deadline => f.write_str("transcript overlay deadline exhausted"),
            Self::CrossSessionReadForbidden => {
                f.write_str("cross-session transcript read is forbidden")
            }
            Self::WorkspaceMismatch => f.write_str("Claude workspace identity does not match"),
            Self::SupersededPrompt => f.write_str("a newer user turn superseded this hook prompt"),
        }
    }
}

impl std::error::Error for OverlayError {}

/// Configuration and inputs for applying the Claude prompt overlay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudeOverlayRequest {
    pub hook_input: ClaudeUserPromptSubmit,
    /// Explicit override for transcript path; defaults to `hook_input.transcript_path`.
    pub transcript_path: Option<PathBuf>,
    /// Optional directory root outside of which transcript reads are forbidden.
    pub authorized_root: Option<PathBuf>,
}

/// Result of applying the authoritative Claude prompt overlay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudeOverlayResult {
    pub session_id: Option<SessionId>,
    pub branch_id: Option<BranchId>,
    pub current_request: CurrentRequest,
    /// Merged event history containing the overlaid prompt exactly once.
    pub events: Vec<NormalizedEvent>,
    pub active_branch: Option<ActiveBranch>,
    pub context_quality: ContextQuality,
    pub prompt_overlaid: bool,
    pub deduplicated_by_event_id: bool,
    /// Private publication witness from the exact authorized transcript read.
    pub source_version: Option<super::freshness::SourceVersion>,
    /// Includes sidechains and inactive branches for echo identity validation.
    pub(crate) source_event_ids: BTreeSet<EventId>,
}

/// One pending prompt may be flushed while its hook ranks. Only matching
/// event identity, parentage, session and complete user text prove that this
/// append is the already captured request rather than a newer turn.
#[derive(Clone)]
pub(crate) struct PromptEcho {
    id: EventId,
    workspace: Option<PrivateText>,
    session: Option<SessionId>,
    parent: Option<EventId>,
    text: PrivateText,
    source_event_ids: BTreeSet<EventId>,
}

impl PromptEcho {
    pub(crate) fn from_overlay(
        request: &ClaudeOverlayRequest,
        result: &ClaudeOverlayResult,
    ) -> Option<Self> {
        if !result.prompt_overlaid || result.deduplicated_by_event_id {
            return None;
        }
        let id = request.hook_input.prompt_id.as_ref()?;
        let event = result.events.iter().find(|event| {
            event.event_id.as_ref() == Some(id)
                && event.kind == EventKind::Message
                && event.role == Role::User
        })?;
        Some(Self {
            id: id.clone(),
            workspace: request.hook_input.cwd.clone(),
            session: result.session_id.clone(),
            parent: event.parent_id.clone(),
            text: event.text.clone(),
            source_event_ids: result.source_event_ids.clone(),
        })
    }

    pub(crate) fn accepts(&self, appended: &[u8]) -> bool {
        let mut matched = false;
        for line in appended.split(|byte| *byte == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(record) = project_overlay_record(line) else {
                return false;
            };
            if record.metadata.sidechain
                || !record.workspace_agrees(self.workspace.as_ref())
                || record.metadata.attachments_omitted
                || record.metadata.content_omitted
                || record
                    .metadata
                    .session_id
                    .as_ref()
                    .is_some_and(|id| Some(id) != self.session.as_ref())
            {
                return false;
            }
            // A bookkeeping row with no graph node cannot add another turn.
            if record.events.is_empty() && record.metadata.placeholder.is_none() {
                continue;
            }
            if matched || record.events.len() != 1 {
                return false;
            }
            let event = &record.events[0];
            let Some(event_id) = event.event_id.as_ref() else {
                return false;
            };
            if self.source_event_ids.contains(event_id)
                || (event_id == &self.id
                    && record
                        .recorded_prompt
                        .as_ref()
                        .is_some_and(|id| id != &self.id))
                || record.metadata.session_id != self.session
                || event.kind != EventKind::Message
                || event.role != Role::User
                || event.tool.is_some()
                || event.parent_id != self.parent
                || event.text != self.text
                || event.agent_id.is_some()
                || event.branch_id.is_some()
                || (event_id != &self.id && record.recorded_prompt.as_ref() != Some(&self.id))
            {
                return false;
            }
            matched = true;
        }
        matched
    }
}

/// Apply authoritative Claude `UserPromptSubmit` prompt overlay.
///
/// Validates transcript file safety, detects missing first-turn transcript,
/// verifies session association, and overlays the prompt once into history
/// deduplicating by event ID (never by text equality alone).
pub fn apply_claude_prompt_overlay(
    request: &ClaudeOverlayRequest,
) -> Result<ClaudeOverlayResult, OverlayError> {
    let clock = EntryClock::capture().map_err(|_| OverlayError::Deadline)?;
    apply_claude_prompt_overlay_before(request, &clock)
}

/// Shared-deadline variant for invocation orchestration. Filesystem syscalls
/// remain cooperative; no late result is returned as timely completion.
pub fn apply_claude_prompt_overlay_before(
    request: &ClaudeOverlayRequest,
    clock: &EntryClock,
) -> Result<ClaudeOverlayResult, OverlayError> {
    checkpoint(clock)?;
    let hook = &request.hook_input;
    let prompt_text = hook.prompt.as_str().trim();
    if prompt_text.is_empty() {
        return Err(OverlayError::MissingPrompt);
    }

    // Determine target transcript path
    let transcript_path: Option<PathBuf> = request.transcript_path.clone().or_else(|| {
        hook.transcript_path
            .as_ref()
            .map(|p| PathBuf::from(p.as_str()))
    });

    let prompt_event_id = hook.prompt_id.clone();
    let hook_session_id = hook.session_id.clone();

    // If no transcript path is provided at all, rank as prompt_only
    let Some(raw_path) = transcript_path else {
        let current_request = CurrentRequest {
            event_id: prompt_event_id.clone(),
            text: hook.prompt.clone(),
            attachments_omitted: false,
            essential_attachment_missing: false,
        };
        let synthetic_event = NormalizedEvent {
            event_id: prompt_event_id.clone(),
            parent_id: None,
            turn_id: None,
            agent_id: None,
            branch_id: None,
            role: Role::User,
            kind: EventKind::Message,
            timestamp_unix_ms: None,
            text: hook.prompt.clone(),
            tool: None,
        };
        return Ok(ClaudeOverlayResult {
            session_id: hook_session_id,
            branch_id: None,
            current_request,
            events: vec![synthetic_event],
            active_branch: None,
            context_quality: ContextQuality::PromptOnly,
            prompt_overlaid: true,
            deduplicated_by_event_id: false,
            source_version: None,
            source_event_ids: BTreeSet::new(),
        });
    };

    let opened = open_transcript(&raw_path, request.authorized_root.as_deref(), clock)?;
    checkpoint(clock)?;
    if opened.is_none() {
        // First turn of a new session: transcript does not yet exist!
        // Authorized prompt-only ranking with empty history.
        let current_request = CurrentRequest {
            event_id: prompt_event_id.clone(),
            text: hook.prompt.clone(),
            attachments_omitted: false,
            essential_attachment_missing: false,
        };
        let synthetic_event = NormalizedEvent {
            event_id: prompt_event_id.clone(),
            parent_id: None,
            turn_id: None,
            agent_id: None,
            branch_id: None,
            role: Role::User,
            kind: EventKind::Message,
            timestamp_unix_ms: None,
            text: hook.prompt.clone(),
            tool: None,
        };
        return Ok(ClaudeOverlayResult {
            session_id: hook_session_id,
            branch_id: None,
            current_request,
            events: vec![synthetic_event],
            active_branch: None,
            context_quality: ContextQuality::PromptOnly,
            prompt_overlaid: true,
            deduplicated_by_event_id: false,
            source_version: Some(super::freshness::SourceVersion::missing()),
            source_event_ids: BTreeSet::new(),
        });
    }

    // Read only a fixed-length tail from the descriptor whose authority/type
    // was checked. Never reopen a path after checking it.
    let mut file = opened.ok_or_else(|| malformed("missing opened transcript"))?;
    let before = file
        .metadata()
        .map_err(|_| malformed("cannot inspect transcript"))?;
    let length = before.len();
    let start = length.saturating_sub(NATIVE_TRANSCRIPT_TAIL_BYTES.max() as u64);
    file.seek(SeekFrom::Start(start))
        .map_err(|_| malformed("cannot seek transcript"))?;
    let mut file_bytes = vec![0; (length - start) as usize];
    file.read_exact(&mut file_bytes)
        .map_err(|_| malformed("transcript changed during read"))?;
    let after = file
        .metadata()
        .map_err(|_| malformed("cannot inspect transcript"))?;
    if after.len() < length
        || (after.len() == length && before.modified().ok() != after.modified().ok())
    {
        return Err(malformed("transcript changed during read"));
    }
    let source_version = super::freshness::SourceVersion::captured(
        super::jsonl::FileIdentity::from_metadata(&before),
        &[(start, &file_bytes)],
    );
    checkpoint(clock)?;
    let mut partial = start > 0 || (!file_bytes.is_empty() && !file_bytes.ends_with(b"\n"));
    let aligned = if start == 0 {
        0
    } else {
        file_bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(file_bytes.len(), |p| p + 1)
    };
    let complete_end = file_bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(aligned, |p| p + 1);
    let complete = &file_bytes[aligned..complete_end.max(aligned)];
    let mut records = complete
        .rsplit(|b| *b == b'\n')
        .filter(|line| !line.is_empty());
    let mut lines = records
        .by_ref()
        .take(NATIVE_TRANSCRIPT_TAIL_RECORDS.max())
        .collect::<Vec<_>>();
    partial |= records.next().is_some();
    lines.reverse();
    let mut retained: VecDeque<OverlayRecord> = VecDeque::new();
    let mut projected_count = 0usize;
    for line in lines {
        checkpoint(clock)?;
        let record = project_overlay_record(line)?;
        while projected_count + record.events.len() > MAX_NATIVE_PROJECTED_EVENTS {
            let Some(previous) = retained.pop_front() else {
                return Err(malformed(
                    "one transcript record exceeds the logical event limit",
                ));
            };
            projected_count -= previous.events.len();
            partial = true;
        }
        projected_count += record.events.len();
        retained.push_back(record);
    }

    let mut parsed_events = Vec::with_capacity(projected_count);
    let mut event_ids = BTreeSet::new();
    let mut source_parents = BTreeSet::new();
    let mut fragment_ids = BTreeSet::new();
    let mut responses: BTreeMap<EventId, String> = BTreeMap::new();
    // Only the actual user text event can bind promptId to the record UUID.
    // Its accompanying tool-result fragments retain their own identities.
    let mut prompt_records: BTreeSet<EventId> = BTreeSet::new();
    let mut omitted_attachments = BTreeSet::new();
    let mut turn_under_way = false;
    let mut native_lineage = false;
    for record in retained {
        checkpoint(clock)?;
        if !record.workspace_agrees(hook.cwd.as_ref()) {
            return Err(OverlayError::WorkspaceMismatch);
        }
        if let Some(observed) = &record.metadata.session_id {
            match hook_session_id.as_ref() {
                Some(expected) if expected != observed => {
                    return Err(OverlayError::SessionMismatch {
                        hook_session: expected.clone(),
                        transcript_session: observed.clone(),
                    });
                }
                None => return Err(OverlayError::CrossSessionReadForbidden),
                Some(_) => {}
            }
        }
        partial |= record.metadata.content_omitted;
        native_lineage |= !record.metadata.sidechain && record.had_parent_links;
        if let Some(parent) = record
            .events
            .first()
            .and_then(|event| event.parent_id.as_ref())
        {
            source_parents.insert(parent.clone());
        }
        if record.events.len() > 1 {
            fragment_ids.extend(
                record.events[..record.events.len() - 1]
                    .iter()
                    .filter_map(|event| event.event_id.clone()),
            );
        }
        let last = record.events.len().checked_sub(1);
        for (position, event) in record.events.into_iter().enumerate() {
            if let Some(id) = &event.event_id {
                if !event_ids.insert(id.clone()) {
                    return Err(malformed("duplicate transcript event identity"));
                }
                if let Some(response) = &record.metadata.response_id {
                    let carrier = record.metadata.carrier && last == Some(position);
                    if event.role != Role::Assistant && !carrier {
                        return Err(malformed(
                            "response identity belongs to a non-assistant record",
                        ));
                    }
                    responses.insert(id.clone(), response.clone());
                }
            } else if record.metadata.response_id.is_some() {
                return Err(malformed("response fragment lacks event identity"));
            }
            // Source identity is still checked above, but a sidechain never
            // becomes main-agent context, even in an anonymous legacy file.
            if record.metadata.sidechain {
                continue;
            }
            if record.metadata.attachments_omitted
                && event.role == Role::User
                && event.kind == EventKind::Message
                && let Some(id) = &event.event_id
            {
                omitted_attachments.insert(id.clone());
            }
            if let Some(prompt_id) = &prompt_event_id
                && let Some(recorded_prompt) = &record.recorded_prompt
            {
                if event.event_id.as_ref() == Some(prompt_id) && recorded_prompt != prompt_id {
                    return Err(malformed("conflicting transcript prompt identity"));
                }
                let notification = event.role == Role::System
                    && record.notification_origin
                    && record.task_notification
                    && prompt_text.starts_with(TASK_NOTIFICATION);
                if recorded_prompt == prompt_id
                    && event.kind == EventKind::Message
                    && (event.role == Role::User || notification)
                {
                    let id = event
                        .event_id
                        .clone()
                        .ok_or_else(|| malformed("recorded prompt lacks event identity"))?;
                    prompt_records.insert(id);
                }
            }
            parsed_events.push(event);
        }
        if let Some(prompt_id) = &prompt_event_id
            && !record.metadata.sidechain
            && record.recorded_prompt.as_ref() == Some(prompt_id)
            && !record.task_notification
        {
            turn_under_way = true;
        }
    }

    if !source_parents.is_disjoint(&fragment_ids) {
        return Err(malformed(
            "native parent refers to an internal content fragment",
        ));
    }

    // Claude runs this hook again when a background task finishes inside a
    // running turn. That payload repeats the turn's prompt id, and its prompt
    // is the `<task-notification>` text, not a request the user submitted, so
    // it must not be ranked as the turn's request (sr-jdji).
    if turn_under_way && prompt_text.starts_with(TASK_NOTIFICATION) {
        return Err(OverlayError::NotificationInTurn);
    }

    let had_parent_links = native_lineage;

    // 3. Overlay the authoritative prompt

    // Sidechains were excluded record by record after source validation.
    // Remaining main-agent forks still require an unambiguous continuation.
    let mut work_events = parsed_events;

    let mut matched_index = None;
    if let Some(target_pid) = &prompt_event_id {
        let linked: Vec<usize> = work_events
            .iter()
            .enumerate()
            .filter_map(|(index, event)| {
                event
                    .event_id
                    .as_ref()
                    .filter(|id| prompt_records.contains(id))
                    .map(|_| index)
            })
            .collect();
        if linked.len() > 1 {
            return Err(malformed(
                "multiple transcript messages name the hook prompt",
            ));
        }
        matched_index = linked.first().copied();
        for (idx, ev) in work_events.iter().enumerate() {
            if ev.event_id.as_ref() == Some(target_pid) {
                if matched_index.is_some_and(|linked| linked != idx) {
                    return Err(malformed(
                        "hook prompt identity collides with a transcript event",
                    ));
                }
                matched_index = Some(idx);
                break;
            }
        }
    }

    let attachments_omitted = matched_index
        .and_then(|idx| work_events[idx].event_id.as_ref())
        .is_some_and(|id| omitted_attachments.contains(id));
    if let Some(idx) = matched_index {
        // Event identity cannot turn an assistant/tool record into a user turn.
        let linked = work_events[idx]
            .event_id
            .as_ref()
            .is_some_and(|id| prompt_records.contains(id));
        if work_events[idx].kind != EventKind::Message
            || (work_events[idx].role != Role::User && !linked)
        {
            return Err(malformed("prompt identity refers to a non-user message"));
        }
        // Check native identity before rebasing a transcript UUID onto promptId.
        if super::branch::has_subsequent_user_turn(&work_events, idx, had_parent_links, &responses)
        {
            return Err(OverlayError::SupersededPrompt);
        }
        // Preserve the hook's stable turn identity before and after transcript
        // flush. Rebase only the bounded in-memory view, never the source file,
        // and keep parent edges consistent when uuid differs from promptId.
        if let (Some(record_id), Some(prompt_id)) =
            (work_events[idx].event_id.clone(), prompt_event_id.as_ref())
            && &record_id != prompt_id
        {
            work_events[idx].event_id = Some(prompt_id.clone());
            for event in &mut work_events {
                if event.parent_id.as_ref() == Some(&record_id) {
                    event.parent_id = Some(prompt_id.clone());
                }
            }
        }
        // Prompt is already recorded in the transcript; overlay the authoritative prompt text
        work_events[idx].text = hook.prompt.clone();
        work_events[idx].role = Role::User;
        work_events[idx].kind = EventKind::Message;
    } else {
        // Prompt not yet in transcript.
        // Even if an earlier turn has identical prompt text, do NOT deduplicate by text:
        // repeated identical user messages are distinct turns!
        let parent_id = if had_parent_links {
            resolve_active_branch_with_response_evidence(
                &work_events,
                &BranchResolutionTarget {
                    target_event_id: None,
                    target_branch_id: None,
                    target_agent_id: None,
                },
                &responses,
            )
            .active_branch()
            .ok_or(OverlayError::AmbiguousBranch)?
            .leaf_event_id
            .clone()
        } else {
            // Legacy linear normalized records have no parent links. This
            // fallback never resolves an explicit fork by physical file order.
            work_events.iter().rev().find_map(|e| e.event_id.clone())
        };

        let new_event = NormalizedEvent {
            event_id: prompt_event_id.clone(),
            parent_id,
            turn_id: None,
            agent_id: None,
            branch_id: None,
            role: Role::User,
            kind: EventKind::Message,
            timestamp_unix_ms: None,
            text: hook.prompt.clone(),
            tool: None,
        };
        work_events.push(new_event);
    }

    let current_request = CurrentRequest {
        event_id: prompt_event_id.clone(),
        text: hook.prompt.clone(),
        attachments_omitted,
        essential_attachment_missing: false,
    };

    // 4. Resolve active branch using the authoritative prompt
    let branch_target = BranchResolutionTarget {
        target_event_id: prompt_event_id,
        target_branch_id: None,
        target_agent_id: None,
    };
    // A pending prompt without an event ID is not a node in the native DAG.
    // Resolve the historical lineage first, then append that prompt exactly once.
    let anonymous_prompt = if had_parent_links && branch_target.target_event_id.is_none() {
        work_events.pop()
    } else {
        None
    };
    let branch_res =
        resolve_active_branch_with_response_evidence(&work_events, &branch_target, &responses);
    let mut active_branch = branch_res.active_branch().cloned();
    if let (Some(branch), Some(prompt)) = (active_branch.as_mut(), anonymous_prompt) {
        branch.events.push(prompt);
        branch.leaf_event_id = None;
    }
    let branch_id = active_branch.as_ref().and_then(|b| b.branch_id.clone());
    if had_parent_links {
        let branch = active_branch
            .as_ref()
            .ok_or(OverlayError::AmbiguousBranch)?;
        partial |= branch.ancestor_chain_truncated;
        parsed_events = branch.events.clone();
    } else {
        parsed_events = work_events;
    }
    checkpoint(clock)?;

    Ok(ClaudeOverlayResult {
        session_id: hook_session_id,
        branch_id,
        current_request,
        events: parsed_events,
        active_branch,
        context_quality: if partial {
            ContextQuality::Partial
        } else {
            ContextQuality::Complete
        },
        prompt_overlaid: true,
        deduplicated_by_event_id: matched_index.is_some(),
        source_version: Some(source_version),
        source_event_ids: event_ids,
    })
}

/// One physical record and its bounded projection. Source metadata is retained
/// once, while event fragments never carry provider-independent user authority.
struct OverlayRecord {
    events: Vec<NormalizedEvent>,
    metadata: NativeRecordMetadata,
    had_parent_links: bool,
    recorded_prompt: Option<EventId>,
    task_notification: bool,
    notification_origin: bool,
}

impl OverlayRecord {
    fn workspace_agrees(&self, expected: Option<&PrivateText>) -> bool {
        match (&self.metadata.workspace, expected) {
            (Some(declared), Some(expected)) => {
                super::claude::workspace_matches(declared, Path::new(expected.as_str()))
            }
            _ => true,
        }
    }
}

fn project_overlay_record(line: &[u8]) -> Result<OverlayRecord, OverlayError> {
    let (parsed, metadata) =
        parse_snapshot_record(line).map_err(|error| malformed(&error.to_string()))?;
    if matches!(&parsed, Err(SkipKind::DuplicateKey)) {
        return Err(malformed("duplicate key in transcript record"));
    }
    let metadata = metadata.ok_or_else(|| malformed("corrupt transcript JSON record"))?;
    let (events, modeled) = match parsed {
        Ok(events) => (events, true),
        Err(SkipKind::Oversize | SkipKind::Unmodeled) => {
            (metadata.placeholder.iter().cloned().collect(), false)
        }
        Err(SkipKind::DuplicateKey) => return Err(malformed("duplicate key in transcript record")),
        Err(SkipKind::Corrupt) => return Err(malformed("corrupt transcript JSON record")),
    };
    let mut had_parent_links = metadata.parent_declared
        || events
            .first()
            .is_some_and(|event| event.parent_id.is_some());
    let mut recorded_prompt = None;
    let mut task_notification = false;
    let mut notification_origin = false;
    if line.len() <= ONE_TRANSCRIPT_RECORD_BYTES.max() {
        let value = decode_json(line, ONE_TRANSCRIPT_RECORD_BYTES.max())
            .map_err(|_| malformed("corrupt transcript JSON record"))?;
        for key in ["sessionId", "session_id"] {
            if value.get(key).is_some_and(Value::is_null) {
                return Err(malformed("invalid transcript session identity"));
            }
        }
        // Preserve the existing flat normalized-record compatibility. Only
        // native parent declarations are graph evidence; internal fragment
        // links do not establish a relationship between physical records.
        if value.get("role").is_some() && value.get("kind").is_some() {
            had_parent_links = events
                .first()
                .is_some_and(|event| event.parent_id.is_some());
        }
        if modeled && value.get("type").and_then(Value::as_str) == Some("user") {
            recorded_prompt = value
                .get("promptId")
                .map(|value| {
                    value
                        .as_str()
                        .and_then(|value| EventId::new(value).ok())
                        .ok_or_else(|| malformed("invalid transcript prompt identity"))
                })
                .transpose()?;
        }
        task_notification = is_task_notification(value.pointer("/message/content"));
        notification_origin =
            value.pointer("/origin/kind").and_then(Value::as_str) == Some("task-notification");
    }
    Ok(OverlayRecord {
        events,
        metadata,
        had_parent_links,
        recorded_prompt,
        task_notification,
        notification_origin,
    })
}

/// The wrapper Claude puts around a background task's completion message.
const TASK_NOTIFICATION: &str = "<task-notification>";

/// Whether a transcript record's `message.content` is a task notification.
fn is_task_notification(content: Option<&Value>) -> bool {
    let text = match content {
        Some(Value::String(text)) => Some(text.as_str()),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .find_map(|block| block.get("text").and_then(Value::as_str)),
        _ => None,
    };
    text.is_some_and(|text| text.trim_start().starts_with(TASK_NOTIFICATION))
}

fn checkpoint(clock: &EntryClock) -> Result<(), OverlayError> {
    clock
        .admit_new_work()
        .map(|_| ())
        .map_err(|_| OverlayError::Deadline)
}
fn malformed(detail: &str) -> OverlayError {
    OverlayError::MalformedTranscript(detail.to_owned())
}

pub(crate) fn open_transcript(
    path: &Path,
    root: Option<&Path>,
    clock: &EntryClock,
) -> Result<Option<std::fs::File>, OverlayError> {
    if !path.is_absolute() {
        return Err(OverlayError::TranscriptPathForbidden(
            "absolute path required".into(),
        ));
    }
    let selected_root = root
        .or_else(|| path.parent())
        .ok_or(OverlayError::CrossSessionReadForbidden)?;
    let unavailable =
        || OverlayError::TranscriptPathForbidden("authorized root unavailable".into());
    let authority = match AuthorizedRoot::open_absolute(selected_root) {
        Ok(authority) => authority,
        Err(ReadError::NotFound) if root.is_none() => {
            if path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            {
                return Err(unavailable());
            }
            // Claude may submit the first prompt before creating this workspace's
            // transcript directory. Prove absence with the descriptor walk from
            // an existing ancestor, so broken links are not treated as absence.
            // This broader anchor never grants a transcript read: if a file races
            // into existence, withhold this invocation rather than read through it.
            for ancestor in selected_root
                .ancestors()
                .skip(1)
                .take(crate::authorized_read::MAX_RESOLUTION_STEPS)
            {
                checkpoint(clock)?;
                match AuthorizedRoot::open_absolute(ancestor) {
                    Ok(anchor) => {
                        return match AuthorizedRoots::single(anchor).open_absolute_file(path) {
                            Err(ReadError::NotFound) => Ok(None),
                            _ => Err(unavailable()),
                        };
                    }
                    Err(ReadError::NotFound) => continue,
                    Err(_) => return Err(unavailable()),
                }
            }
            return Err(unavailable());
        }
        Err(_) => return Err(unavailable()),
    };
    match AuthorizedRoots::single(authority).open_absolute_file(path) {
        Ok(file) => Ok(Some(file)),
        Err(ReadError::NotFound) => Ok(None),
        Err(ReadError::NotRegularFile(FileKind::Directory)) => {
            Err(OverlayError::TranscriptIsDirectory(path.to_path_buf()))
        }
        Err(ReadError::NotRegularFile(_)) => {
            Err(OverlayError::TranscriptIsDeviceOrFifo(path.to_path_buf()))
        }
        Err(ReadError::EscapesAuthorizedRoots) => Err(OverlayError::CrossSessionReadForbidden),
        Err(_) => Err(OverlayError::TranscriptPathForbidden(
            "cannot open authorized transcript".into(),
        )),
    }
}
