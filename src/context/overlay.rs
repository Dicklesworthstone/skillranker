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
use crate::context::jsonl::{SkipKind, parse_line};
use crate::context::{CurrentRequest, EventKind, NormalizedEvent, PrivateText, Role};
use crate::identity::{BranchId, EventId, SessionId};
use crate::limits::{
    NATIVE_TRANSCRIPT_TAIL_BYTES, NATIVE_TRANSCRIPT_TAIL_RECORDS, ONE_TRANSCRIPT_RECORD_BYTES,
};
use crate::output::ContextQuality;
use crate::runtime::EntryClock;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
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
    let mut parsed_events = Vec::with_capacity(lines.len());
    let mut event_ids = BTreeSet::new();
    let mut sidechain_ids: BTreeSet<EventId> = BTreeSet::new();
    let mut responses: BTreeMap<EventId, String> = BTreeMap::new();
    // Native Claude records name the hook turn with promptId and the DAG node
    // with uuid. Only a message that actually represents this hook prompt can
    // bind the two: tool results and injected skill bodies may share promptId.
    let mut prompt_records: BTreeSet<EventId> = BTreeSet::new();
    let mut turn_under_way = false;
    let mut native_lineage = false;
    let check_session = |value: &Value| -> Result<(), OverlayError> {
        for key in ["sessionId", "session_id"] {
            if let Some(observed) = value.get(key) {
                let observed = observed
                    .as_str()
                    .and_then(|v| SessionId::new(v).ok())
                    .ok_or_else(|| malformed("invalid transcript session identity"))?;
                if let Some(expected) = hook_session_id.as_ref() {
                    if expected != &observed {
                        return Err(OverlayError::SessionMismatch {
                            hook_session: expected.clone(),
                            transcript_session: observed,
                        });
                    }
                } else {
                    return Err(OverlayError::CrossSessionReadForbidden);
                }
            }
        }
        Ok(())
    };
    for line in lines {
        checkpoint(clock)?;
        // Harness-internal records (attachments, queue operations, titles,
        // mode markers) carry no conversation content for this overlay, but
        // they ARE lineage nodes: current transcripts chain parentUuid
        // through them, so dropping the node would shatter the graph into
        // hundreds of one-event sub-chains. They become empty system events
        // that preserve the edge; genuine malformation stays fatal because
        // the overlay binds the authoritative prompt.
        let event = match parse_line(line) {
            Err(SkipKind::Oversize) => {
                // Over the per-record parse limit is not malformation: a large
                // tool result or a pasted image. Its content is dropped unread,
                // but the chain runs through it, so its lineage identity is
                // kept and the context is reported partial.
                let identity = serde_json::from_slice::<LineageIdentity>(line)
                    .map_err(|_| malformed("oversized transcript record has no valid identity"))?;
                let sessions = [
                    ("sessionId", identity.session_camel),
                    ("session_id", identity.session_id),
                ];
                check_session(&Value::Object(
                    sessions
                        .into_iter()
                        .filter_map(|(key, value)| Some((key.to_owned(), Value::String(value?))))
                        .collect(),
                ))?;
                partial = true;
                let Some(event_id) = identity
                    .uuid
                    .or(identity.event_id)
                    .and_then(|v| EventId::new(v).ok())
                else {
                    continue;
                };
                if identity.is_sidechain == Some(true) {
                    sidechain_ids.insert(event_id.clone());
                }
                let parent_id = identity
                    .parent_uuid
                    .or(identity.parent_id)
                    .and_then(|v| EventId::new(v).ok());
                native_lineage |= parent_id.is_some();
                if !event_ids.insert(event_id.clone()) {
                    return Err(malformed("duplicate transcript event identity"));
                }
                parsed_events.push(placeholder(event_id, parent_id));
                continue;
            }
            Err(SkipKind::DuplicateKey) => {
                return Err(malformed("duplicate key in transcript record"));
            }
            Err(SkipKind::Corrupt) => {
                return Err(malformed("corrupt transcript JSON record"));
            }
            Ok(event) => event,
            Err(SkipKind::Unmodeled) => {
                // Lineage pass-through: the record carries no conversation
                // content, but current transcripts chain parentUuid through
                // harness-internal records, so the node must survive as an
                // empty system event or the graph shatters into one-event
                // sub-chains.
                let value = decode_json(line, ONE_TRANSCRIPT_RECORD_BYTES.max())
                    .map_err(|_| malformed("corrupt, duplicate or oversized transcript record"))?;
                check_session(&value)?;
                let Some(event_id) = value
                    .get("uuid")
                    .or_else(|| value.get("event_id"))
                    .and_then(Value::as_str)
                    .and_then(|v| EventId::new(v.to_owned()).ok())
                else {
                    continue;
                };
                if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                    sidechain_ids.insert(event_id.clone());
                }
                native_lineage |= value.get("parentUuid").is_some();
                let parent_id = value
                    .get("parentUuid")
                    .or_else(|| value.get("parent_id"))
                    .and_then(Value::as_str)
                    .and_then(|v| EventId::new(v.to_owned()).ok());
                if !event_ids.insert(event_id.clone()) {
                    return Err(malformed("duplicate transcript event identity"));
                }
                parsed_events.push(placeholder(event_id, parent_id));
                continue;
            }
        };
        let value = decode_json(line, ONE_TRANSCRIPT_RECORD_BYTES.max())
            .map_err(|_| malformed("corrupt, duplicate or oversized transcript record"))?;
        if value.get("isSidechain").and_then(Value::as_bool) == Some(true)
            && let Some(id) = &event.event_id
        {
            sidechain_ids.insert(id.clone());
        }
        native_lineage |= value.get("parentUuid").is_some();
        check_session(&value)?;
        if let Some(id) = &event.event_id
            && !event_ids.insert(id.clone())
        {
            return Err(malformed("duplicate transcript event identity"));
        }
        let recorded_prompt = if value.get("type").and_then(Value::as_str) == Some("user") {
            value
                .get("promptId")
                .map(|value| {
                    value
                        .as_str()
                        .and_then(|value| EventId::new(value).ok())
                        .ok_or_else(|| malformed("invalid transcript prompt identity"))
                })
                .transpose()?
        } else {
            None
        };
        if let Some(prompt_id) = &prompt_event_id
            && let Some(recorded_prompt) = &recorded_prompt
        {
            if event.event_id.as_ref() == Some(prompt_id) && recorded_prompt != prompt_id {
                return Err(malformed("conflicting transcript prompt identity"));
            }
            let notification = event.role == Role::System
                && value.pointer("/origin/kind").and_then(Value::as_str)
                    == Some("task-notification")
                && is_task_notification(value.pointer("/message/content"))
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
        // Claude writes each content block of one API response as its own
        // record; they share `message.id`.
        if let Some(id) = &event.event_id
            && value.get("type").and_then(Value::as_str) == Some("assistant")
            && let Some(response) = value.pointer("/message/id").and_then(Value::as_str)
        {
            responses.insert(id.clone(), response.to_owned());
        }
        // A record of this prompt's turn that is not itself a notification
        // proves the turn already began under this prompt id.
        if let Some(prompt_id) = &prompt_event_id
            && recorded_prompt.as_ref() == Some(prompt_id)
            && !is_task_notification(value.pointer("/message/content"))
        {
            turn_under_way = true;
        }
        parsed_events.push(event);
    }

    // Claude runs this hook again when a background task finishes inside a
    // running turn. That payload repeats the turn's prompt id, and its prompt
    // is the `<task-notification>` text, not a request the user submitted, so
    // it must not be ranked as the turn's request (sr-jdji).
    if turn_under_way && prompt_text.starts_with(TASK_NOTIFICATION) {
        return Err(OverlayError::NotificationInTurn);
    }

    let had_parent_links =
        native_lineage || parsed_events.iter().any(|event| event.parent_id.is_some());

    // 3. Overlay the authoritative prompt

    // The overlay advises the main agent, so subagent sidechain records
    // (isSidechain: true) are out of its scope: they are not the chain a new
    // user prompt extends, and their leaves would otherwise be
    // indistinguishable from the main-chain tip, making every session that
    // ever spawned a subagent unresolvable. Excluding them here — not from
    // the normalized model, so observation and ranking semantics are
    // untouched — keeps genuine sibling forks and multiple roots ambiguous,
    // as they must be.
    let mut work_events: Vec<NormalizedEvent> = if had_parent_links {
        parsed_events
            .into_iter()
            .filter(|event| {
                event
                    .event_id
                    .as_ref()
                    .is_none_or(|id| !sidechain_ids.contains(id))
            })
            .collect()
    } else {
        parsed_events
    };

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
        attachments_omitted: false,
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
    })
}

/// The lineage fields of a record whose content is not read. Every other
/// field is skipped without being built, so reading this is bounded by the
/// record's bytes, not by its structure. A repeated identity key is an error.
/// Claude records carry both session key spellings, so each is read and
/// checked, as for any other record.
#[derive(serde::Deserialize)]
struct LineageIdentity {
    uuid: Option<String>,
    event_id: Option<String>,
    #[serde(rename = "parentUuid")]
    parent_uuid: Option<String>,
    parent_id: Option<String>,
    #[serde(rename = "sessionId")]
    session_camel: Option<String>,
    session_id: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
}

/// A content-free system event that keeps a parent link intact.
fn placeholder(event_id: EventId, parent_id: Option<EventId>) -> NormalizedEvent {
    NormalizedEvent {
        event_id: Some(event_id),
        parent_id,
        turn_id: None,
        agent_id: None,
        branch_id: None,
        role: Role::System,
        kind: EventKind::Message,
        timestamp_unix_ms: None,
        text: PrivateText::new(String::new()),
        tool: None,
    }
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

fn open_transcript(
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
