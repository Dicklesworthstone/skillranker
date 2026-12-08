//! Explicit, bounded Codex legacy and paginated rollout input.
//!
//! This independently implemented reader follows the persisted JSONL
//! contract at openai/codex f7184ab8493eee998df5920d8f27d4c204e04536.
//! It is not a native hook or an inventory/visibility adapter. Externally
//! based paginated reverts require independently supplied predecessor files. No path
//! mentioned by the transcript is opened.
//!
//! Canonical legacy user_message events or paginated UserMessage items carry
//! user authority. Paginated items are scoped to their native turn. Model-facing
//! user/developer response items can contain injected context and are never
//! promoted into current requests or deduplicated by text equality.

use crate::adapter::{AdapterError, decode_json};
use crate::blocking::{BlockingLeafKind, run_blocking_leaf};
use crate::context::{
    CurrentRequest, CursorKind, EventKind, FileIdentity, JsonlCursor, NormalizedContext,
    NormalizedEvent, PrivateText, Role, ToolEvent, ToolStatus, sanitize_media_data,
    strip_advisory_from_non_user, strip_thinking_blocks,
};
use crate::identity::{BranchId, ContextEpoch, EventId, HarnessId, SessionId, ToolCallId, TurnId};
use crate::limits::ONE_TRANSCRIPT_RECORD_BYTES;
use crate::output::ErrorKind;
use crate::roster::{InvocationName, LocalPath};
use crate::runtime::{ProcessInvocation, RuntimeError};
use asupersync::Cx;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, SFlag, fstat};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

mod lineage;
pub use lineage::{MAX_HISTORY_BASES, snapshot_codex_with_bases};

pub const HARNESS_ID: &str = "codex";
pub const CONTRACT_VERSION: &str = "rollout-jsonl-4";
pub const PARSER_VERSION: u32 = 4;

pub(crate) fn ledger_session_id(workspace: &Path, session: &str) -> String {
    let identity = serde_json::json!([
        "skillranker.codex-ledger-session.v1",
        HARNESS_ID,
        CONTRACT_VERSION,
        workspace.to_string_lossy(),
        session
    ]);
    format!(
        "native-codex-session-{}",
        blake3::hash(identity.to_string().as_bytes()).to_hex()
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodexSkillSelection {
    /// Canonical user event that supplied this exact selected target. A name
    /// alone never authorizes substituting another file with the same name.
    pub event_id: EventId,
    pub name: PrivateText,
    /// Inert local data. Only the independently authorized roster can resolve
    /// this path; the transcript reader never opens or canonicalizes it.
    pub path: LocalPath,
}

#[derive(Clone, Eq, PartialEq)]
pub struct CodexSnapshot {
    pub context: NormalizedContext,
    /// Publication witness from the same bounded header and tail read.
    pub source_version: Option<super::freshness::SourceVersion>,
    /// Independently authorized predecessor paths and their immutable prefix witnesses.
    pub(crate) base_versions: Vec<(PathBuf, super::freshness::SourceVersion)>,
    /// Selected targets belonging to retained canonical user events. Callers
    /// must select the current request or its proven task anchor before local
    /// roster resolution; older selections are not global requirements.
    pub skill_selections: Vec<CodexSkillSelection>,
    pub cursor: JsonlCursor,
    pub incomplete_tail: bool,
    pub truncated_history: bool,
    pub missing_tool_counterpart: bool,
    pub attribution_complete: bool,
}

impl std::fmt::Debug for CodexSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexSnapshot")
            .field("context", &self.context)
            .field("source_version", &self.source_version)
            .field("history_base_count", &self.base_versions.len())
            .field("skill_selections", &self.skill_selections)
            .field("cursor", &self.cursor)
            .field("incomplete_tail", &self.incomplete_tail)
            .field("truncated_history", &self.truncated_history)
            .field("missing_tool_counterpart", &self.missing_tool_counterpart)
            .field("attribution_complete", &self.attribution_complete)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexError {
    UnsafePath,
    Io,
    Deadline,
    Cancelled,
    InvalidJson,
    DuplicateKey,
    InvalidField,
    UnsupportedHistory,
    UnsupportedRecord,
    LimitExceeded,
    WorkspaceMismatch,
    InvalidIdentity,
    IncompleteHistory,
    MissingCurrentRequest,
}

impl CodexError {
    pub const fn kind(self) -> ErrorKind {
        match self {
            Self::UnsafePath | Self::Io | Self::WorkspaceMismatch => ErrorKind::InvalidUsage,
            Self::Deadline | Self::Cancelled => ErrorKind::Timeout,
            Self::UnsupportedHistory | Self::UnsupportedRecord => ErrorKind::UnsupportedInput,
            Self::LimitExceeded => ErrorKind::OversizedInput,
            Self::IncompleteHistory | Self::MissingCurrentRequest => ErrorKind::InsufficientContext,
            _ => ErrorKind::MalformedInput,
        }
    }
}

impl std::fmt::Display for CodexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::UnsafePath => "Codex transcript path is not a regular file",
            Self::Io => "Codex transcript could not be read consistently",
            Self::Deadline => "Codex transcript read reached its work deadline",
            Self::Cancelled => "Codex transcript read was cancelled",
            Self::InvalidJson => "invalid Codex transcript JSON",
            Self::DuplicateKey => "duplicate Codex transcript field",
            Self::InvalidField => "invalid Codex transcript field",
            Self::UnsupportedHistory => "Codex history is unsupported or needs each paginated revert predecessor supplied with --history-base",
            Self::UnsupportedRecord => "unsupported Codex transcript record; use normalized input",
            Self::LimitExceeded => "Codex transcript exceeds an input bound",
            Self::WorkspaceMismatch => "Codex transcript belongs to a different workspace",
            Self::InvalidIdentity => "inconsistent Codex transcript identity",
            Self::IncompleteHistory => "Codex active history cannot be established within the snapshot",
            Self::MissingCurrentRequest => "Codex active history has no retained canonical user request",
        })
    }
}

impl std::error::Error for CodexError {}

impl From<RuntimeError> for CodexError {
    fn from(error: RuntimeError) -> Self {
        match error {
            RuntimeError::Cancelled | RuntimeError::LateResultSuppressed => Self::Cancelled,
            RuntimeError::Deadline(_) | RuntimeError::StdinTimeout => Self::Deadline,
            _ => Self::Io,
        }
    }
}

/// Both ranking and observation replay a bounded snapshot. A rollback can
/// invalidate an earlier turn, so an append-only offset cannot establish the
/// effective history by itself. Observation requires complete attribution and
/// uses source-event idempotence.
pub fn snapshot_codex(
    invocation: &ProcessInvocation,
    cx: &Cx,
    path: &Path,
    expected_workspace: &Path,
    kind: CursorKind,
) -> Result<CodexSnapshot, CodexError> {
    let path = path.to_owned();
    let workspace = expected_workspace.to_owned();
    run_blocking_leaf(
        invocation,
        cx,
        BlockingLeafKind::Filesystem,
        false,
        move || read_snapshot(&path, &workspace, kind),
    )?
    .value
}

fn read_snapshot(
    path: &Path,
    workspace: &Path,
    kind: CursorKind,
) -> Result<CodexSnapshot, CodexError> {
    let (mut file, identity, opened) = open_rollout(path)?;
    let snapshot_len = opened.len();
    let header = read_header(&mut file, snapshot_len)?;
    let header_len = header.len() as u64;
    let budget = kind.byte_cap().saturating_sub(header_len);
    let start = header_len.max(snapshot_len.saturating_sub(budget));
    file.seek(SeekFrom::Start(start))
        .map_err(|_| CodexError::Io)?;
    let remaining = snapshot_len.saturating_sub(start);
    let mut bytes = Vec::with_capacity(remaining as usize);
    (&mut file)
        .take(remaining)
        .read_to_end(&mut bytes)
        .map_err(|_| CodexError::Io)?;
    if bytes.len() as u64 != remaining {
        return Err(CodexError::Io);
    }
    file.seek(SeekFrom::Start(0)).map_err(|_| CodexError::Io)?;
    let mut checked_header = vec![0; header.len()];
    file.read_exact(&mut checked_header)
        .map_err(|_| CodexError::Io)?;
    let after = file.metadata().map_err(|_| CodexError::Io)?;
    if checked_header != header
        || after.len() != opened.len()
        || after.mtime() != opened.mtime()
        || after.mtime_nsec() != opened.mtime_nsec()
        || after.ctime() != opened.ctime()
        || after.ctime_nsec() != opened.ctime_nsec()
    {
        return Err(CodexError::Io);
    }
    let mut snapshot = parse_window(&header, &bytes, workspace, kind, start, start > header_len)?;
    snapshot.cursor.identity = identity;
    snapshot.source_version = Some(super::freshness::SourceVersion::captured(
        identity,
        &[(0, &header), (start, &bytes)],
    ));
    Ok(snapshot)
}

fn open_rollout(path: &Path) -> Result<(File, FileIdentity, fs::Metadata), CodexError> {
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(CodexError::UnsafePath);
    }
    let before = fs::symlink_metadata(path).map_err(|_| CodexError::Io)?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err(CodexError::UnsafePath);
    }
    let fd = open(
        path,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| CodexError::UnsafePath)?;
    let stat = fstat(&fd).map_err(|_| CodexError::Io)?;
    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
        || before.dev() != stat.st_dev as u64
        || before.ino() != stat.st_ino as u64
        || stat.st_size < 0
    {
        return Err(CodexError::UnsafePath);
    }
    let identity = FileIdentity::new(stat.st_dev as u64, stat.st_ino as u64);
    let snapshot_len = stat.st_size as u64;
    let file = File::from(fd);
    let opened = file.metadata().map_err(|_| CodexError::Io)?;
    if opened.len() != snapshot_len {
        return Err(CodexError::Io);
    }
    Ok((file, identity, opened))
}

fn read_header(file: &mut File, snapshot_len: u64) -> Result<Vec<u8>, CodexError> {
    let limit = ONE_TRANSCRIPT_RECORD_BYTES.max();
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    while bytes.len() <= limit && (bytes.len() as u64) < snapshot_len {
        let wanted = chunk
            .len()
            .min(limit + 1 - bytes.len())
            .min((snapshot_len - bytes.len() as u64) as usize);
        let count = file
            .read(&mut chunk[..wanted])
            .map_err(|_| CodexError::Io)?;
        if count == 0 {
            return Err(CodexError::Io);
        }
        if let Some(end) = chunk[..count].iter().position(|byte| *byte == b'\n') {
            bytes.extend_from_slice(&chunk[..=end]);
            return if bytes.len() - 1 > limit {
                Err(CodexError::LimitExceeded)
            } else {
                Ok(bytes)
            };
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    Err(if bytes.len() > limit {
        CodexError::LimitExceeded
    } else {
        CodexError::IncompleteHistory
    })
}

pub fn parse_codex_transcript(
    bytes: &[u8],
    expected_workspace: &Path,
    kind: CursorKind,
) -> Result<CodexSnapshot, CodexError> {
    if bytes.len() as u64 > kind.byte_cap() {
        return Err(CodexError::LimitExceeded);
    }
    let header_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or(CodexError::IncompleteHistory)?
        + 1;
    parse_window(
        &bytes[..header_end],
        &bytes[header_end..],
        expected_workspace,
        kind,
        header_end as u64,
        false,
    )
}

fn decode_record(bytes: &[u8]) -> Result<Value, CodexError> {
    decode_json(bytes, ONE_TRANSCRIPT_RECORD_BYTES.max()).map_err(|error| match error {
        AdapterError::DuplicateKey => CodexError::DuplicateKey,
        AdapterError::LimitExceeded => CodexError::LimitExceeded,
        _ => CodexError::InvalidJson,
    })
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, CodexError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or(CodexError::InvalidField)
}

fn optional_text<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>, CodexError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(CodexError::InvalidField),
    }
}

fn optional_bool(value: &Value, key: &str) -> Result<bool, CodexError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(CodexError::InvalidField),
    }
}

fn present(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(|value| !value.is_null())
}

fn timestamp(value: &Value) -> Result<i64, CodexError> {
    let parsed = time::OffsetDateTime::parse(
        text(value, "timestamp")?,
        &time::format_description::well_known::Rfc3339,
    )
    .map_err(|_| CodexError::InvalidField)?;
    i64::try_from(parsed.unix_timestamp_nanos() / 1_000_000).map_err(|_| CodexError::InvalidField)
}

fn clean_text(role: Role, text: &str) -> PrivateText {
    PrivateText::new(sanitize_media_data(&strip_thinking_blocks(
        &strip_advisory_from_non_user(role, text),
    )))
}

fn complete_prefix_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1)
}

struct Record {
    offset: u64,
    id: EventId,
    timestamp: i64,
    value: Value,
}

fn record_id(session: &str, offset: u64, bytes: &[u8]) -> Result<EventId, CodexError> {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sr.codex.legacy-record.v1\0");
    hash.update(&(session.len() as u64).to_le_bytes());
    hash.update(session.as_bytes());
    hash.update(&offset.to_le_bytes());
    hash.update(blake3::hash(bytes).as_bytes());
    EventId::new(format!("codex-event-{}", hash.finalize().to_hex()))
        .map_err(|_| CodexError::InvalidIdentity)
}

fn root_metadata<'a>(
    header: &'a Value,
    workspace: &Path,
) -> Result<(SessionId, &'a str, &'a str), CodexError> {
    if text(header, "type")? != "session_meta" {
        return Err(CodexError::UnsupportedHistory);
    }
    timestamp(header)?;
    let meta = header
        .get("payload")
        .filter(|value| value.is_object())
        .ok_or(CodexError::InvalidField)?;
    let session = SessionId::new(text(meta, "id")?).map_err(|_| CodexError::InvalidIdentity)?;
    if optional_text(meta, "session_id")?.is_some_and(|id| id != session.as_str()) {
        return Err(CodexError::UnsupportedHistory);
    }
    let cwd = text(meta, "cwd")?;
    if !workspace.is_absolute() || !Path::new(cwd).is_absolute() || Path::new(cwd) != workspace {
        return Err(CodexError::WorkspaceMismatch);
    }
    let history_mode = optional_text(meta, "history_mode")?.unwrap_or("legacy");
    if !matches!(history_mode, "legacy" | "paginated")
        || [
            "forked_from_id",
            "parent_thread_id",
            "subagent_history_start_ordinal",
            "forked_from_ordinal_exclusive",
        ]
        .iter()
        .any(|key| present(meta, key))
        || optional_bool(meta, "attached_thread")?
        || meta
            .get("source")
            .is_some_and(|value| !value.is_null() && !value.is_string())
        || optional_text(meta, "source")?
            .is_some_and(|source| !matches!(source, "cli" | "vscode" | "exec" | "mcp"))
        || optional_text(meta, "thread_source")?.is_some_and(|source| source != "user")
    {
        return Err(CodexError::UnsupportedHistory);
    }
    Ok((session, cwd, history_mode))
}

fn parse_window(
    header_bytes: &[u8],
    bytes: &[u8],
    workspace: &Path,
    kind: CursorKind,
    start: u64,
    mut truncated: bool,
) -> Result<CodexSnapshot, CodexError> {
    let header = decode_record(header_bytes.strip_suffix(b"\n").unwrap_or(header_bytes))?;
    let (session, cwd, history_mode) = root_metadata(&header, workspace)?;
    if present(&header["payload"], "history_base") {
        return Err(CodexError::UnsupportedHistory);
    }
    let end = complete_prefix_len(bytes);
    let incomplete_tail = end != bytes.len();
    let first = if truncated {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |end| end + 1)
    } else {
        0
    };
    let mut lines = VecDeque::new();
    let mut offset = first;
    if first <= end {
        for line in bytes[first..end].split_inclusive(|byte| *byte == b'\n') {
            let body = line.strip_suffix(b"\n").unwrap_or(line);
            if !body.iter().all(u8::is_ascii_whitespace) {
                if lines.len() == kind.record_cap() {
                    lines.pop_front();
                    truncated = true;
                }
                lines.push_back((start + offset as u64, body));
            }
            offset += line.len();
        }
    }
    if history_mode == "paginated" {
        return parse_paginated(
            header_bytes,
            lines,
            workspace,
            kind,
            &session,
            cwd,
            start + end as u64,
            truncated,
            incomplete_tail,
        );
    }
    let mut active: Vec<Record> = Vec::new();
    let mut branch_hasher = blake3::Hasher::new();
    branch_hasher.update(b"sr.codex.legacy-branch.v1\0");
    branch_hasher.update(blake3::hash(header_bytes).as_bytes());
    let mut ordinal = None;
    for (offset, bytes) in lines {
        let value = decode_record(bytes)?;
        validate_record(&value, workspace)?;
        if let Some(value) = value.get("ordinal").filter(|value| !value.is_null()) {
            let next = value.as_u64().ok_or(CodexError::InvalidField)?;
            if ordinal.is_some_and(|prior| prior >= next) {
                return Err(CodexError::InvalidIdentity);
            }
            ordinal = Some(next);
        }
        let record = Record {
            offset,
            id: record_id(session.as_str(), offset, bytes)?,
            timestamp: timestamp(&value)?,
            value,
        };
        if is_event(&record.value, "thread_rolled_back") {
            let count = record.value["payload"]["num_turns"]
                .as_u64()
                .filter(|value| *value > 0 && *value <= u32::MAX as u64)
                .ok_or(CodexError::InvalidField)? as usize;
            validate_rollback_history(&active, count)?;
            let users: Vec<usize> = active
                .iter()
                .enumerate()
                .filter_map(|(index, record)| {
                    is_event(&record.value, "user_message").then_some(index)
                })
                .collect();
            if count > users.len() && truncated {
                return Err(CodexError::IncompleteHistory);
            }
            let keep = users.len().saturating_sub(count);
            if let Some(&boundary) = users.get(keep) {
                let boundary = rollback_cut_before_user(&active, boundary)?;
                active.truncate(boundary);
            } else if count > 0 {
                active.clear();
            }
            // Even a later rollback of this marker must not reuse an older
            // branch's observation namespace.
            branch_hasher.update(record.id.as_str().as_bytes());
        }
        active.push(record);
    }

    let complete = !truncated && !incomplete_tail;
    let branch = complete.then(|| {
        BranchId::new(format!(
            "codex-branch-{}",
            branch_hasher.finalize().to_hex()
        ))
        .expect("fixed derived branch")
    });
    let mut epoch = blake3::Hasher::new();
    epoch.update(b"sr.codex.legacy-epoch.v1\0");
    epoch.update(branch_hasher.finalize().as_bytes());
    let mut events: Vec<NormalizedEvent> = Vec::new();
    let mut request = None;
    let mut turn = None;
    // Native task ownership is separate from the canonical submitted request.
    // Startup/terminal events must not fabricate or replace user authority.
    let mut native_turn: Option<TurnId> = None;
    let mut native_turns = BTreeSet::new();
    let mut calls = BTreeMap::<String, NativeCall>::new();
    let mut search_calls = BTreeMap::new();
    let mut result_ids = BTreeSet::new();
    let mut response_ids = BTreeSet::new();
    let mut missing_tool_counterpart = false;
    let mut pending_compaction_notice = false;
    let outcomes = mcp_outcomes(&active)?;
    for record in &active {
        let payload = &record.value["payload"];
        let top = text(&record.value, "type")?;
        if is_event(&record.value, "context_compacted") {
            // The UI notification accompanies the durable checkpoint. It is not
            // a second compaction that should erase the freshly written summary.
            if !pending_compaction_notice {
                return Err(CodexError::IncompleteHistory);
            }
            pending_compaction_notice = false;
            continue;
        }
        let lifecycle = top == "compacted" || is_event(&record.value, "thread_rolled_back");
        if lifecycle {
            epoch.update(record.id.as_str().as_bytes());
            if top == "compacted" {
                pending_compaction_notice = true;
                // Keep identity/ancestry skeletons, but never restore discarded
                // bodies or old load evidence as still present in model context.
                for event in &mut events {
                    if request
                        .as_ref()
                        .is_some_and(|request: &CurrentRequest| request.event_id == event.event_id)
                    {
                        continue;
                    }
                    event.role = Role::System;
                    event.text = PrivateText::default();
                    event.tool = None;
                    if event.kind != EventKind::Compaction {
                        event.kind = EventKind::Message;
                    }
                }
            }
            // Rollback was already applied to the raw active records. Its
            // surviving conversation stays readable; only call-identity scope
            // resets, so later reused IDs cannot borrow a previous receipt.
            calls.clear();
            search_calls.clear();
            result_ids.clear();
            response_ids.clear();
            if is_event(&record.value, "thread_rolled_back") {
                native_turn = None;
            }
            let summary = if top == "compacted" {
                text(payload, "message")?
            } else {
                ""
            };
            push_event(
                &mut events,
                record,
                &branch,
                &turn,
                Role::System,
                EventKind::Compaction,
                clean_text(Role::System, summary),
                None,
            );
            continue;
        }
        if is_event(&record.value, "task_started") || is_event(&record.value, "turn_started") {
            let owner =
                TurnId::new(text(payload, "turn_id")?).map_err(|_| CodexError::InvalidIdentity)?;
            if optional_text(payload, "root_turn_id")?.is_some_and(|root| root != owner.as_str())
                || !native_turns.insert(owner.as_str().to_owned())
            {
                return Err(CodexError::InvalidIdentity);
            }
            native_turn = Some(owner.clone());
            push_event(
                &mut events,
                record,
                &branch,
                &Some(owner),
                Role::System,
                // Upstream TurnStarted uses the legacy task_started wire
                // name. It opens an execution turn, not a new user objective:
                // an ordinary "continue" still needs the prior instruction.
                EventKind::TurnBoundary,
                PrivateText::default(),
                None,
            );
            continue;
        }
        if is_event(&record.value, "task_complete")
            || is_event(&record.value, "turn_complete")
            || is_event(&record.value, "turn_aborted")
        {
            // Older/synthetic aborts may lack ownership. Refuse them instead
            // of guessing whether they close this task or a concurrent one.
            let owner = optional_text(payload, "turn_id")?.ok_or(CodexError::IncompleteHistory)?;
            let owner = TurnId::new(owner).map_err(|_| CodexError::InvalidIdentity)?;
            if optional_text(payload, "root_turn_id")?.is_some_and(|root| root != owner.as_str()) {
                return Err(CodexError::InvalidIdentity);
            }
            if !native_turns.contains(owner.as_str()) {
                return Err(CodexError::IncompleteHistory);
            }
            let current = native_turn.as_ref() == Some(&owner);
            if current {
                native_turn = None;
            }
            push_event(
                &mut events,
                record,
                &branch,
                &Some(owner),
                Role::System,
                if current {
                    // Operational attribution closure, not deletion of the
                    // conversation. An actual user/task boundary reopens it.
                    EventKind::SessionEnd
                } else {
                    // A late older-turn terminal advances source identity but
                    // cannot close the newer task merely by arriving later.
                    EventKind::Message
                },
                PrivateText::default(),
                None,
            );
            continue;
        }
        if is_event(&record.value, "user_message") {
            let body = text(payload, "message")?;
            let has_media = media_attached(payload)?;
            let cleaned = clean_text(Role::User, body);
            if cleaned.as_str().trim().is_empty() && !has_media {
                return Err(CodexError::MissingCurrentRequest);
            }
            turn = Some(
                TurnId::new(format!(
                    "codex-turn-{}",
                    blake3::hash(record.id.as_str().as_bytes()).to_hex()
                ))
                .expect("fixed derived turn"),
            );
            push_event(
                &mut events,
                record,
                &branch,
                &turn,
                Role::User,
                EventKind::Message,
                cleaned.clone(),
                None,
            );
            request = Some(CurrentRequest {
                event_id: Some(record.id.clone()),
                text: cleaned,
                attachments_omitted: has_media,
                // A text-only reader cannot prove that an attached image/audio
                // is immaterial to the submitted request.
                essential_attachment_missing: has_media,
            });
        } else if is_event(&record.value, "item_completed") {
            let item = &payload["item"];
            match text(item, "type")? {
                "Plan" => push_event(
                    &mut events,
                    record,
                    &branch,
                    &turn,
                    Role::Assistant,
                    EventKind::Message,
                    clean_text(Role::Assistant, text(item, "text")?),
                    None,
                ),
                "FunctionCallOutput" => {
                    // Standalone client tool output has no invocation identity.
                    // It is useful context, never successful load evidence.
                    let output = item.get("output").ok_or(CodexError::InvalidField)?;
                    let result = if let Some(raw) = output.as_str() {
                        raw.to_owned()
                    } else {
                        content_text(output)?.0
                    };
                    missing_tool_counterpart = true;
                    push_event(
                        &mut events,
                        record,
                        &branch,
                        &turn,
                        Role::Tool,
                        EventKind::ToolResult,
                        clean_text(Role::Tool, &result),
                        Some(ToolEvent {
                            call_id: None,
                            name: PrivateText::new(qualified_tool_name(item, text(item, "name")?)?),
                            status: ToolStatus::Unknown,
                            arguments: None,
                            result: Some(PrivateText::new(result)),
                        }),
                    );
                }
                "SubAgentActivity" => {}
                _ => return Err(CodexError::UnsupportedRecord),
            }
        } else if is_event(&record.value, "mcp_tool_call_end") {
            // Completion can upgrade an earlier generic output from Unknown.
            // Retain its source identity without its private receipt payload so
            // ranking/idempotence observes that new evidence even when no later
            // assistant text or response item has been appended yet.
            push_event(
                &mut events,
                record,
                &branch,
                &turn,
                Role::System,
                EventKind::Message,
                PrivateText::default(),
                None,
            );
        } else if top == "response_item" {
            if let Some(id) = optional_text(payload, "id")?
                && !response_ids.insert(id.to_owned())
            {
                return Err(CodexError::InvalidIdentity);
            }
            normalize_response(
                &mut events,
                record,
                &branch,
                &turn,
                &mut calls,
                &mut search_calls,
                &mut result_ids,
                &outcomes,
                &mut missing_tool_counterpart,
            )?;
        }
        if events.len() > kind.record_cap() {
            return Err(CodexError::LimitExceeded);
        }
    }
    let request = request.ok_or(CodexError::MissingCurrentRequest)?;
    let leaf = events.last().and_then(|event| event.event_id.clone());
    let context = NormalizedContext {
        schema_version: 1,
        harness: HarnessId::new(HARNESS_ID).expect("fixed harness ID"),
        producer_id: None,
        workspace_root: PrivateText::new(cwd),
        session_id: Some(session),
        agent_id: None,
        branch_id: branch,
        context_epoch: Some(
            ContextEpoch::new(format!("codex-epoch-{}", epoch.finalize().to_hex()))
                .expect("fixed derived epoch"),
        ),
        current_request: request,
        events,
        explicit_skill_references: Vec::new(),
        supplied_loads: Vec::new(),
    };
    context
        .validate_definitions()
        .map_err(|_| CodexError::InvalidIdentity)?;
    Ok(CodexSnapshot {
        context,
        skill_selections: Vec::new(),
        source_version: None,
        base_versions: Vec::new(),
        cursor: JsonlCursor {
            kind,
            identity: FileIdentity::new(0, 0),
            generation: 0,
            byte_offset: start + end as u64,
            last_event_id: leaf,
            parser_version: PARSER_VERSION,
        },
        incomplete_tail,
        truncated_history: truncated,
        missing_tool_counterpart,
        attribution_complete: complete && !missing_tool_counterpart,
    })
}

fn is_event(value: &Value, event: &str) -> bool {
    value.get("type").and_then(Value::as_str) == Some("event_msg")
        && value
            .get("payload")
            .and_then(|payload| payload.get("type"))
            .and_then(Value::as_str)
            == Some(event)
}

fn validate_record(value: &Value, workspace: &Path) -> Result<(), CodexError> {
    let payload = value
        .get("payload")
        .filter(|value| value.is_object())
        .ok_or(CodexError::InvalidField)?;
    match text(value, "type")? {
        "session_meta" => return Err(CodexError::InvalidIdentity),
        "turn_context" => {
            if let Some(cwd) = optional_text(payload, "cwd")?
                && Path::new(cwd) != workspace
            {
                return Err(CodexError::WorkspaceMismatch);
            }
        }
        "response_item" => {
            if let Some(metadata) = value.get("metadata").filter(|value| !value.is_null()) {
                if !metadata.is_object() {
                    return Err(CodexError::InvalidField);
                }
                if optional_bool(metadata, "inherited_user_message")?
                    || optional_bool(metadata, "realtime_session_end_input")?
                    || present(metadata, "realtime_handoff")
                    || present(metadata, "realtime_session_input")
                {
                    return Err(CodexError::UnsupportedHistory);
                }
            }
            match text(payload, "type")? {
                "message"
                | "reasoning"
                | "function_call"
                | "function_call_output"
                | "tool_search_call"
                | "tool_search_output"
                | "custom_tool_call"
                | "custom_tool_call_output"
                | "local_shell_call"
                | "web_search_call"
                | "additional_tools" => {}
                "compaction" | "agent_message" => return Err(CodexError::UnsupportedHistory),
                _ => return Err(CodexError::UnsupportedRecord),
            }
        }
        "compacted" => {
            if clean_text(Role::System, text(payload, "message")?)
                .as_str()
                .trim()
                .is_empty()
            {
                // An opaque replacement without readable summary cannot be
                // projected into a trustworthy bounded text context.
                return Err(CodexError::IncompleteHistory);
            }
            if let Some(replacement) = payload
                .get("replacement_history")
                .filter(|value| !value.is_null())
                && !replacement.is_array()
            {
                return Err(CodexError::InvalidField);
            }
        }
        "event_msg" => match text(payload, "type")? {
            "user_message"
            | "thread_rolled_back"
            | "mcp_tool_call_end"
            | "task_started"
            | "turn_started"
            | "task_complete"
            | "turn_complete"
            | "turn_aborted"
            | "token_count"
            | "agent_message"
            | "agent_reasoning"
            | "agent_reasoning_raw_content"
            | "entered_review_mode"
            | "exited_review_mode"
            | "patch_apply_end"
            | "context_compacted"
            | "web_search_end"
            | "image_generation_end"
            | "thread_goal_updated"
            | "sub_agent_activity" => {}
            "thread_settings_applied" => {
                if let Some(cwd) = payload
                    .get("thread_settings")
                    .and_then(|value| value.get("cwd"))
                    .filter(|value| !value.is_null())
                    && cwd.as_str().is_none_or(|cwd| Path::new(cwd) != workspace)
                {
                    return Err(CodexError::WorkspaceMismatch);
                }
            }
            "item_completed" => {
                let item = payload.get("item").ok_or(CodexError::InvalidField)?;
                match text(item, "type")? {
                    "Plan" | "SubAgentActivity" | "FunctionCallOutput" => {}
                    // Canonical user input is a legacy user_message event.
                    // Accepting the paginated representation would mix formats.
                    _ => return Err(CodexError::UnsupportedRecord),
                }
            }
            _ => return Err(CodexError::UnsupportedRecord),
        },
        "token_usage_record" | "world_state" | "security_risk_score" | "dynamic_tools_updated" => {}
        "retained_context"
        | "inter_agent_communication"
        | "inter_agent_communication_metadata"
        | "realtime_item" => return Err(CodexError::UnsupportedHistory),
        _ => return Err(CodexError::UnsupportedRecord),
    }
    Ok(())
}

/// A readable compaction is sufficient for ranking, but its replacement-history
/// turn ownership is not reconstructed here. Likewise, newer acceptance-order
/// metadata can move assistant facts across a physical user boundary. Refuse
/// such rollbacks instead of restoring a guessed request or load observation.
fn validate_rollback_history(records: &[Record], count: usize) -> Result<(), CodexError> {
    if records.iter().any(|record| {
        record
            .value
            .get("metadata")
            .is_some_and(|metadata| present(metadata, "user_input_order"))
    }) {
        return Err(CodexError::UnsupportedHistory);
    }
    if let Some(checkpoint) = records.iter().rposition(|record| {
        record.value["type"].as_str() == Some("compacted")
            || is_event(&record.value, "context_compacted")
    }) {
        let later_users = records[checkpoint + 1..]
            .iter()
            .filter(|record| is_event(&record.value, "user_message"))
            .count();
        if count > later_users {
            return Err(CodexError::UnsupportedHistory);
        }
    }

    // Legacy raw user messages include both submitted prompts and injected
    // context. On a rollback, every non-contextual raw prompt must have its
    // adjacent canonical event. Pair each event at most once; identical text
    // in two actual submissions remains two independent user turns.
    let mut paired = BTreeSet::new();
    for (index, record) in records.iter().enumerate() {
        let payload = &record.value["payload"];
        if record.value["type"].as_str() != Some("response_item")
            || payload["type"].as_str() != Some("message")
            || payload["role"].as_str() != Some("user")
        {
            continue;
        }
        let (body, media) = content_text(payload.get("content").ok_or(CodexError::InvalidField)?)?;
        let trimmed = body.trim();
        let known_context = [
            ("# AGENTS.md instructions", "</INSTRUCTIONS>"),
            ("<environment_context>", "</environment_context>"),
            ("<skill>", "</skill>"),
            ("<user_shell_command>", "</user_shell_command>"),
            ("<turn_aborted>", "</turn_aborted>"),
            ("<subagent_notification>", "</subagent_notification>"),
            ("<recommended_plugins>", "</recommended_plugins>"),
            ("<goal_context>", "</goal_context>"),
        ]
        .iter()
        .any(|(start, end)| trimmed.starts_with(start) && trimmed.ends_with(end));
        if known_context {
            continue;
        }
        if media {
            return Err(CodexError::UnsupportedHistory);
        }
        let counterpart = [index.checked_sub(1), index.checked_add(1)]
            .into_iter()
            .flatten()
            .find(|candidate| {
                !paired.contains(candidate)
                    && records.get(*candidate).is_some_and(|record| {
                        is_event(&record.value, "user_message")
                            && record.value["payload"]["message"].as_str() == Some(body.as_str())
                    })
            })
            .ok_or(CodexError::UnsupportedHistory)?;
        paired.insert(counterpart);
    }
    Ok(())
}

fn rollback_cut_before_user(records: &[Record], canonical: usize) -> Result<usize, CodexError> {
    let Some(previous) = canonical.checked_sub(1) else {
        return Ok(canonical);
    };
    let value = &records[previous].value;
    let payload = &value["payload"];
    if value["type"].as_str() == Some("response_item")
        && payload["type"].as_str() == Some("message")
        && payload["role"].as_str() == Some("user")
    {
        let (body, media) = content_text(payload.get("content").ok_or(CodexError::InvalidField)?)?;
        if !media && records[canonical].value["payload"]["message"].as_str() == Some(body.as_str())
        {
            return Ok(previous);
        }
    }
    Ok(canonical)
}

fn media_attached(payload: &Value) -> Result<bool, CodexError> {
    let mut attached = false;
    for key in [
        "images",
        "file_ids",
        "local_images",
        "audio",
        "audio_references",
        "local_audio",
    ] {
        if let Some(value) = payload.get(key).filter(|value| !value.is_null()) {
            attached |= !value.as_array().ok_or(CodexError::InvalidField)?.is_empty();
        }
    }
    Ok(attached)
}

struct NativeCall {
    offset: u64,
    timestamp: i64,
    name: String,
    base_name: String,
    namespace: Option<String>,
    arguments: Option<Value>,
}

struct McpOutcome {
    offset: u64,
    timestamp: i64,
    reset_offset: Option<u64>,
    status: ToolStatus,
    legacy_name: String,
    namespaced_name: String,
    arguments: Option<Value>,
}

fn qualified_tool_name(payload: &Value, base_name: &str) -> Result<String, CodexError> {
    match optional_text(payload, "namespace")? {
        Some(namespace) if !namespace.is_empty() => Ok(format!("{namespace}.{base_name}")),
        _ => Ok(base_name.to_owned()),
    }
}

fn mcp_outcomes(records: &[Record]) -> Result<BTreeMap<String, McpOutcome>, CodexError> {
    let mut outcomes = BTreeMap::new();
    // Receipts before a lifecycle reset cannot prove a later call succeeded,
    // even when a producer reuses a call ID in its new context window.
    let first = records
        .iter()
        .rposition(|record| {
            record.value["type"].as_str() == Some("compacted")
                || is_event(&record.value, "thread_rolled_back")
        })
        .map_or(0, |index| index + 1);
    let reset_offset = first.checked_sub(1).map(|index| records[index].offset);
    for record in &records[first..] {
        if !is_event(&record.value, "mcp_tool_call_end") {
            continue;
        }
        let payload = &record.value["payload"];
        let call = text(payload, "call_id")?;
        let result = payload
            .get("result")
            .and_then(Value::as_object)
            .ok_or(CodexError::InvalidField)?;
        let status = match (result.get("Ok"), result.get("Err")) {
            (Some(value), None) if value.is_object() => {
                mcp_result_content(value)?;
                let failed = optional_bool(value, "isError")? || optional_bool(value, "is_error")?;
                if failed {
                    ToolStatus::Failed
                } else {
                    ToolStatus::Succeeded
                }
            }
            (None, Some(Value::String(_))) => ToolStatus::Failed,
            _ => return Err(CodexError::InvalidField),
        };
        let invocation = payload
            .get("invocation")
            .filter(|value| value.is_object())
            .ok_or(CodexError::InvalidField)?;
        let server = text(invocation, "server")?;
        let tool = text(invocation, "tool")?;
        let arguments = invocation
            .get("arguments")
            .filter(|value| !value.is_null())
            .cloned();
        let outcome = McpOutcome {
            offset: record.offset,
            timestamp: record.timestamp,
            reset_offset,
            status,
            legacy_name: format!("mcp__{server}__{tool}"),
            namespaced_name: format!("mcp__{server}.{tool}"),
            arguments,
        };
        if outcomes.insert(call.to_owned(), outcome).is_some() {
            return Err(CodexError::InvalidIdentity);
        }
    }
    Ok(outcomes)
}

#[allow(clippy::too_many_arguments)]
fn push_event(
    events: &mut Vec<NormalizedEvent>,
    record: &Record,
    branch: &Option<BranchId>,
    turn: &Option<TurnId>,
    role: Role,
    kind: EventKind,
    text: PrivateText,
    tool: Option<ToolEvent>,
) {
    events.push(NormalizedEvent {
        event_id: Some(record.id.clone()),
        parent_id: events.last().and_then(|event| event.event_id.clone()),
        turn_id: turn.clone(),
        agent_id: None,
        branch_id: branch.clone(),
        role,
        kind,
        timestamp_unix_ms: Some(record.timestamp),
        text,
        tool,
    });
}

#[allow(clippy::too_many_arguments)]
fn normalize_response(
    events: &mut Vec<NormalizedEvent>,
    record: &Record,
    branch: &Option<BranchId>,
    turn: &Option<TurnId>,
    calls: &mut BTreeMap<String, NativeCall>,
    search_calls: &mut BTreeMap<String, String>,
    results: &mut BTreeSet<String>,
    outcomes: &BTreeMap<String, McpOutcome>,
    missing: &mut bool,
) -> Result<(), CodexError> {
    let payload = &record.value["payload"];
    if record.value.get("metadata").is_some_and(|metadata| {
        metadata.get("compaction_output").and_then(Value::as_bool) == Some(true)
    }) {
        return Ok(());
    }
    let mut role = Role::Assistant;
    let mut kind = EventKind::Message;
    let mut body = PrivateText::default();
    let mut tool = None;
    let mut source_timestamp = Some(record.timestamp);
    match text(payload, "type")? {
        "reasoning" | "additional_tools" => return Ok(()),
        "message" => {
            match text(payload, "role")? {
                "user" | "developer" | "system" => return Ok(()),
                "assistant" => {}
                _ => return Err(CodexError::UnsupportedRecord),
            }
            let (content, _) =
                content_text(payload.get("content").ok_or(CodexError::InvalidField)?)?;
            body = clean_text(Role::Assistant, &content);
        }
        search @ ("tool_search_call" | "tool_search_output") => {
            // Deferred-tool discovery lists capabilities. No listed tool has
            // been invoked. Keep only source-proven activity in the tool
            // context, never names, schemas, arguments or encrypted content.
            role = Role::Tool;
            let execution = text(payload, "execution")?;
            if execution.trim().is_empty() {
                return Err(CodexError::InvalidField);
            }
            let id = optional_text(payload, "call_id")?;
            if let Some(id) = id {
                ToolCallId::new(id).map_err(|_| CodexError::InvalidIdentity)?;
                if calls.contains_key(id) || results.contains(id) {
                    return Err(CodexError::InvalidIdentity);
                }
            }
            if search == "tool_search_call" {
                payload.get("arguments").ok_or(CodexError::InvalidField)?;
                let _ = optional_text(payload, "status")?;
                if let Some(id) = id
                    && search_calls
                        .insert(id.to_owned(), execution.to_owned())
                        .is_some()
                {
                    return Err(CodexError::InvalidIdentity);
                }
                body = PrivateText::new("Requested tool discovery.");
            } else {
                text(payload, "status")?;
                let tools = payload
                    .get("tools")
                    .and_then(Value::as_array)
                    .ok_or(CodexError::InvalidField)?;
                if let Some(id) = id {
                    match search_calls.get(id) {
                        Some(mode) if mode != execution => return Err(CodexError::InvalidIdentity),
                        Some(_) => {}
                        None => {
                            *missing = true;
                            search_calls.insert(id.to_owned(), execution.to_owned());
                        }
                    }
                    results.insert(id.to_owned());
                }
                body = PrivateText::new(format!("Tool definitions returned: {}.", tools.len()));
            }
        }
        "function_call" | "custom_tool_call" | "local_shell_call" => {
            kind = EventKind::ToolInvocation;
            let call = if text(payload, "type")? == "local_shell_call" {
                optional_text(payload, "call_id")?
                    .or(optional_text(payload, "id")?)
                    .ok_or(CodexError::InvalidField)?
            } else {
                text(payload, "call_id")?
            };
            let name = if text(payload, "type")? == "local_shell_call" {
                "shell"
            } else {
                text(payload, "name")?
            };
            if name.trim().is_empty() || calls.contains_key(call) || search_calls.contains_key(call)
            {
                return Err(CodexError::InvalidIdentity);
            }
            let mut parsed_arguments = None;
            let arguments = match text(payload, "type")? {
                "function_call" => {
                    let raw = text(payload, "arguments")?;
                    // JSON-encoded tool arguments are decoded with duplicate-key
                    // rejection before later local load-evidence inspection.
                    let value = decode_record(raw.as_bytes())?;
                    if !value.is_object() {
                        return Err(CodexError::InvalidField);
                    }
                    let encoded = value.to_string();
                    parsed_arguments = Some(value);
                    encoded
                }
                "custom_tool_call" => text(payload, "input")?.to_owned(),
                _ => {
                    let action = payload
                        .get("action")
                        .filter(|value| value.is_object())
                        .ok_or(CodexError::InvalidField)?;
                    if text(action, "type")? != "exec" {
                        return Err(CodexError::UnsupportedRecord);
                    }
                    action.to_string()
                }
            };
            let qualified = qualified_tool_name(payload, name)?;
            calls.insert(
                call.to_owned(),
                NativeCall {
                    offset: record.offset,
                    timestamp: record.timestamp,
                    name: qualified.clone(),
                    base_name: name.to_owned(),
                    namespace: optional_text(payload, "namespace")?.map(str::to_owned),
                    arguments: parsed_arguments,
                },
            );
            tool = Some(ToolEvent {
                call_id: Some(ToolCallId::new(call).map_err(|_| CodexError::InvalidIdentity)?),
                name: PrivateText::new(qualified),
                status: ToolStatus::Attempted,
                arguments: Some(PrivateText::new(arguments)),
                result: None,
            });
        }
        "function_call_output" | "custom_tool_call_output" => {
            role = Role::Tool;
            kind = EventKind::ToolResult;
            let call = optional_text(payload, "call_id")?;
            if text(payload, "type")? == "custom_tool_call_output" && call.is_none() {
                return Err(CodexError::InvalidField);
            }
            if let Some(call) = call
                && (search_calls.contains_key(call) || !results.insert(call.to_owned()))
            {
                return Err(CodexError::InvalidIdentity);
            }
            let known = call.and_then(|call| calls.get(call));
            *missing |= known.is_none();
            let explicit = optional_text(payload, "name")?;
            let namespace = optional_text(payload, "namespace")?;
            if let Some(known) = known {
                if explicit.is_some_and(|name| name != known.base_name)
                    || namespace.is_some_and(|name| Some(name) != known.namespace.as_deref())
                {
                    return Err(CodexError::InvalidIdentity);
                }
            }
            let name = match known {
                Some(call) => call.name.clone(),
                None => qualified_tool_name(payload, explicit.unwrap_or("unknown"))?,
            };
            let outcome = call.and_then(|call| outcomes.get(call)).filter(|outcome| {
                known.is_some_and(|call| {
                    outcome.offset > call.offset
                        && outcome.reset_offset.is_none_or(|reset| call.offset > reset)
                        && (call.name == outcome.legacy_name
                            || call.name == outcome.namespaced_name)
                        && call.arguments.is_some()
                        && call.arguments == outcome.arguments
                })
            });
            let status = outcome.map_or(ToolStatus::Unknown, |outcome| outcome.status);
            if status == ToolStatus::Succeeded
                && !outcome.zip(known).is_some_and(|(outcome, call)| {
                    outcome.offset < record.offset
                        && call.timestamp <= outcome.timestamp
                        && outcome.timestamp <= record.timestamp
                })
            {
                // A later receipt still proves the call succeeded and leaves
                // the raw model-facing result intact, but cannot retroactively
                // make that earlier result a timed confirmation. Normal Codex
                // writes the qualified receipt before the raw response output.
                source_timestamp = None;
            }
            let output = payload.get("output").ok_or(CodexError::InvalidField)?;
            let result = if let Some(raw) = output.as_str() {
                raw.to_owned()
            } else {
                content_text(output)?.0
            };
            body = clean_text(Role::Tool, &result);
            tool = Some(ToolEvent {
                call_id: call
                    .map(ToolCallId::new)
                    .transpose()
                    .map_err(|_| CodexError::InvalidIdentity)?,
                name: PrivateText::new(name),
                status,
                arguments: None,
                result: Some(PrivateText::new(result)),
            });
        }
        "web_search_call" => {
            kind = EventKind::ToolInvocation;
            tool = Some(ToolEvent {
                call_id: None,
                name: PrivateText::new("web_search"),
                status: ToolStatus::Unknown,
                arguments: payload
                    .get("action")
                    .map(|value| PrivateText::new(value.to_string())),
                result: None,
            });
        }
        _ => return Err(CodexError::UnsupportedRecord),
    }
    push_event(events, record, branch, turn, role, kind, body, tool);
    events.last_mut().expect("just appended").timestamp_unix_ms = source_timestamp;
    Ok(())
}

#[derive(Clone)]
struct PaginatedTurn {
    id: TurnId,
    start: u64,
    latest_user: Option<usize>,
}

struct PaginatedItem<'a> {
    first: &'a Record,
    latest: &'a Record,
    turn: usize,
    native_id: String,
    started_at_ms: Option<i64>,
}

#[allow(clippy::too_many_arguments)]
fn parse_paginated(
    header: &[u8],
    lines: VecDeque<(u64, &[u8])>,
    workspace: &Path,
    kind: CursorKind,
    session: &SessionId,
    cwd: &str,
    byte_offset: u64,
    truncated: bool,
    incomplete_tail: bool,
) -> Result<CodexSnapshot, CodexError> {
    let mut records = Vec::with_capacity(lines.len());
    let mut ordinal = None;
    for (offset, bytes) in lines {
        let value = decode_record(bytes)?;
        validate_paginated_record(&value, workspace)?;
        if let Some(value) = value.get("ordinal").filter(|value| !value.is_null()) {
            let next = value.as_u64().ok_or(CodexError::InvalidField)?;
            if ordinal.is_some_and(|previous| next <= previous) {
                return Err(CodexError::InvalidIdentity);
            }
            ordinal = Some(next);
        }
        records.push(Record {
            offset,
            id: record_id(session.as_str(), offset, bytes)?,
            timestamp: timestamp(&value)?,
            value,
        });
    }

    project_paginated(
        header,
        records,
        kind,
        session,
        cwd,
        byte_offset,
        truncated,
        incomplete_tail,
    )
}

#[allow(clippy::too_many_arguments)]
fn project_paginated(
    branch_seed: &[u8],
    records: Vec<Record>,
    kind: CursorKind,
    session: &SessionId,
    cwd: &str,
    byte_offset: u64,
    truncated: bool,
    incomplete_tail: bool,
) -> Result<CodexSnapshot, CodexError> {
    // Paginated storage keys items by (thread, turn, item), preserving their
    // first ordinal when a later completed snapshot updates the same item.
    // Turn ownership comes from explicit lifecycle records, never file recency.
    let mut turns: Vec<PaginatedTurn> = Vec::new();
    let mut turn_index = BTreeMap::<String, usize>::new();
    let mut items: Vec<PaginatedItem<'_>> = Vec::new();
    let mut item_index = BTreeMap::<(usize, String), usize>::new();
    let mut checkpoints = Vec::new();
    let mut checkpoint_owner = None;
    let mut latest_relevant = None;
    let mut opaque_checkpoint_pending = false;
    for record in &records {
        let payload = &record.value["payload"];
        match text(&record.value, "type")? {
            "compacted" => {
                checkpoints.push(record);
                checkpoint_owner = turns.len().checked_sub(1);
                opaque_checkpoint_pending = false;
                latest_relevant = Some(record);
            }
            "response_item" => {
                opaque_checkpoint_pending |= matches!(
                    text(payload, "type")?,
                    "compaction" | "compaction_summary" | "context_compaction"
                );
            }
            "event_msg" => match text(payload, "type")? {
                "task_started" | "turn_started" => {
                    let id = text(payload, "turn_id")?;
                    let native = TurnId::new(id).map_err(|_| CodexError::InvalidIdentity)?;
                    if optional_text(payload, "root_turn_id")?.is_some_and(|root| root != id)
                        || turn_index.contains_key(id)
                    {
                        return Err(CodexError::InvalidIdentity);
                    }
                    turn_index.insert(id.to_owned(), turns.len());
                    turns.push(PaginatedTurn {
                        id: native,
                        start: record.offset,
                        latest_user: None,
                    });
                    latest_relevant = Some(record);
                }
                "task_complete" | "turn_complete" | "turn_aborted" => {
                    let id = text(payload, "turn_id")?;
                    if !turn_index.contains_key(id)
                        || optional_text(payload, "root_turn_id")?.is_some_and(|root| root != id)
                    {
                        return Err(CodexError::IncompleteHistory);
                    }
                }
                "thread_settings_applied" => {
                    if optional_text(payload, "thread_id")?
                        .is_some_and(|owner| owner != session.as_str())
                    {
                        return Err(CodexError::InvalidIdentity);
                    }
                }
                "item_completed" => {
                    if text(payload, "thread_id")? != session.as_str() {
                        return Err(CodexError::InvalidIdentity);
                    }
                    let owner = text(payload, "turn_id")?;
                    let turn = *turn_index.get(owner).ok_or(CodexError::IncompleteHistory)?;
                    let item = &payload["item"];
                    let item_type = text(item, "type")?;
                    let native_id = text(item, "id")?;
                    EventId::new(native_id).map_err(|_| CodexError::InvalidIdentity)?;
                    let started_at_ms = paginated_times(record)?.0;
                    let key = (turn, native_id.to_owned());
                    let changed = if let Some(&index) = item_index.get(&key) {
                        validate_paginated_upsert(items[index].latest, record)?;
                        if items[index]
                            .started_at_ms
                            .zip(started_at_ms)
                            .is_some_and(|(previous, next)| previous != next)
                        {
                            return Err(CodexError::InvalidIdentity);
                        }
                        items[index].started_at_ms = items[index].started_at_ms.or(started_at_ms);
                        let changed = items[index].latest.value["payload"]["item"] != *item;
                        if changed {
                            items[index].latest = record;
                        }
                        changed
                    } else {
                        // A newly delivered user item for an older turn cannot
                        // become the new request. It requires a richer history
                        // import than this explicit root-file reader supports.
                        if item_type == "UserMessage" && turn + 1 != turns.len() {
                            return Err(CodexError::UnsupportedHistory);
                        }
                        let index = items.len();
                        item_index.insert(key, index);
                        items.push(PaginatedItem {
                            first: record,
                            latest: record,
                            turn,
                            native_id: native_id.to_owned(),
                            started_at_ms,
                        });
                        if item_type == "UserMessage" {
                            turns[turn].latest_user = Some(index);
                        }
                        true
                    };
                    if item_type == "ContextCompaction"
                        && (checkpoints.last().is_none() || checkpoint_owner != Some(turn))
                    {
                        return Err(CodexError::IncompleteHistory);
                    }
                    if changed
                        && !matches!(item_type, "Reasoning" | "HookPrompt" | "SubAgentActivity")
                    {
                        latest_relevant = Some(record);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    if opaque_checkpoint_pending {
        return Err(CodexError::IncompleteHistory);
    }
    let current_user = turns
        .last()
        .and_then(|turn| turn.latest_user)
        .ok_or(CodexError::MissingCurrentRequest)?;
    let current_id = paginated_item_id(
        session,
        &turns[items[current_user].turn].id,
        &items[current_user].native_id,
    );
    let complete = !truncated && !incomplete_tail;
    let mut branch_hash = blake3::Hasher::new();
    branch_hash.update(b"sr.codex.paginated-branch.v1\0");
    branch_hash.update(blake3::hash(branch_seed).as_bytes());
    let branch = complete.then(|| {
        BranchId::new(format!("codex-branch-{}", branch_hash.finalize().to_hex()))
            .expect("fixed derived branch")
    });
    let mut epoch = blake3::Hasher::new();
    epoch.update(b"sr.codex.paginated-epoch.v1\0");
    epoch.update(branch_hash.finalize().as_bytes());

    // Preserve native creation order. Later snapshots replace an item's body
    // at its original position, rather than manufacturing another user turn or
    // another tool invocation. The source checkpoint below tracks the update.
    let mut timeline: Vec<(u64, Option<usize>, &Record)> = items
        .iter()
        .enumerate()
        .map(|(index, item)| (item.first.offset, Some(index), item.first))
        .collect();
    timeline.extend(
        checkpoints
            .iter()
            .map(|record| (record.offset, None, *record)),
    );
    timeline.sort_by_key(|entry| entry.0);
    let mut events: Vec<NormalizedEvent> = Vec::new();
    let mut request: Option<CurrentRequest> = None;
    let mut skill_selections: Vec<CodexSkillSelection> = Vec::new();
    let mut latest_checkpoint: Option<&Record> = None;
    let mut missing_tool_counterpart = false;
    for (_, index, source) in timeline {
        let Some(index) = index else {
            epoch.update(source.id.as_str().as_bytes());
            latest_checkpoint = Some(source);
            // The same current request that survives compaction keeps its
            // structured selection. Retired user bodies cannot retain hidden
            // selection authority after being replaced by system placeholders.
            skill_selections.retain(|selection| {
                request
                    .as_ref()
                    .is_some_and(|request| request.event_id.as_ref() == Some(&selection.event_id))
            });
            for event in &mut events {
                if request
                    .as_ref()
                    .is_some_and(|request| request.event_id == event.event_id)
                {
                    continue;
                }
                event.role = Role::System;
                if event.kind != EventKind::Compaction {
                    event.kind = EventKind::Message;
                }
                event.text = PrivateText::default();
                event.tool = None;
            }
            push_event(
                &mut events,
                source,
                &branch,
                &None,
                Role::System,
                EventKind::Compaction,
                clean_text(Role::System, text(&source.value["payload"], "message")?),
                None,
            );
            continue;
        };
        let item = &items[index];
        let native = &item.latest.value["payload"]["item"];
        let owner = &turns[item.turn];
        let item_type = text(native, "type")?;
        if matches!(
            item_type,
            "Reasoning" | "HookPrompt" | "SubAgentActivity" | "ContextCompaction"
        ) {
            continue;
        }
        let projected = Record {
            offset: item.first.offset,
            id: paginated_item_id(session, &owner.id, &item.native_id),
            timestamp: item.latest.timestamp,
            value: Value::Null,
        };
        if item_type == "UserMessage" {
            let user = paginated_user_content(native, &projected.id)?;
            let body = clean_text(Role::User, &user.text);
            if body.as_str().trim().is_empty() && !user.media {
                return Err(CodexError::MissingCurrentRequest);
            }
            skill_selections.extend(user.skill_selections);
            push_event(
                &mut events,
                &projected,
                &branch,
                &Some(owner.id.clone()),
                Role::User,
                EventKind::Message,
                body.clone(),
                None,
            );
            request = Some(CurrentRequest {
                event_id: Some(projected.id.clone()),
                text: body,
                attachments_omitted: user.media,
                essential_attachment_missing: user.media,
            });
            continue;
        }
        let (role, kind, body, mut tool) = paginated_item_event(native, session, &owner.id)?;
        if kind == EventKind::ToolResult {
            missing_tool_counterpart = true;
        }
        if let Some(checkpoint) = latest_checkpoint
            && owner.start < checkpoint.offset
            && let Some(tool) = tool.as_mut()
            && tool.status == ToolStatus::Succeeded
        {
            // A late completion may describe work from the retired window.
            // Wall-clock timestamps cannot prove source ordering across the
            // checkpoint. Require an explicit new native turn before granting
            // successful load evidence to the new context epoch.
            tool.status = ToolStatus::Unknown;
        }
        let display_body = tool.is_some().then_some(body.clone());
        push_event(
            &mut events,
            &projected,
            &branch,
            &Some(owner.id.clone()),
            role,
            kind,
            if display_body.is_some() {
                PrivateText::default()
            } else {
                body
            },
            tool,
        );
        if kind == EventKind::ToolInvocation {
            // This is one combined completed snapshot, not separate source
            // invocation/result edges. Completion might cross a newer user
            // boundary. Preserve load evidence without granting timed adoption.
            events.last_mut().expect("just appended").timestamp_unix_ms = None;
        }
        if let Some(body) = display_body.filter(|body| !body.as_str().is_empty()) {
            // Canonical items contain UI-facing output, which can differ from
            // the model-facing response through truncation or transformation.
            // Keep useful context without treating those bytes as exact proof
            // that a skill revision was rendered. Role::Tool also ensures that
            // the provider's no-tools filter removes this separate display text.
            let display = Record {
                offset: projected.offset,
                id: paginated_display_id(&projected.id),
                timestamp: projected.timestamp,
                value: Value::Null,
            };
            push_event(
                &mut events,
                &display,
                &branch,
                &Some(owner.id.clone()),
                Role::Tool,
                EventKind::Message,
                body,
                None,
            );
            // This synthetic display child is not a separate native result edge.
            events.last_mut().expect("just appended").timestamp_unix_ms = None;
        }
    }
    let request = request.ok_or(CodexError::MissingCurrentRequest)?;
    if request.event_id.as_ref() != Some(&current_id) {
        return Err(CodexError::InvalidIdentity);
    }
    let latest_relevant = latest_relevant.ok_or(CodexError::MissingCurrentRequest)?;
    let checkpoint = Record {
        offset: latest_relevant.offset,
        id: EventId::new(format!(
            "codex-source-{}",
            blake3::hash(latest_relevant.id.as_str().as_bytes()).to_hex()
        ))
        .expect("fixed source checkpoint ID"),
        timestamp: latest_relevant.timestamp,
        value: Value::Null,
    };
    push_event(
        &mut events,
        &checkpoint,
        &branch,
        &None,
        Role::System,
        EventKind::Message,
        PrivateText::default(),
        None,
    );
    // Each bounded canonical source item has at most one display-only child,
    // plus one content-free source checkpoint for the complete snapshot.
    if events.len() > kind.record_cap().saturating_mul(2).saturating_add(1) {
        return Err(CodexError::LimitExceeded);
    }
    let context = NormalizedContext {
        schema_version: 1,
        harness: HarnessId::new(HARNESS_ID).expect("fixed harness ID"),
        producer_id: None,
        workspace_root: PrivateText::new(cwd),
        session_id: Some(session.clone()),
        agent_id: None,
        branch_id: branch,
        context_epoch: Some(
            ContextEpoch::new(format!("codex-epoch-{}", epoch.finalize().to_hex()))
                .expect("fixed derived epoch"),
        ),
        current_request: request,
        events,
        explicit_skill_references: Vec::new(),
        supplied_loads: Vec::new(),
    };
    context
        .validate_definitions()
        .map_err(|_| CodexError::InvalidIdentity)?;
    Ok(CodexSnapshot {
        context,
        skill_selections,
        source_version: None,
        base_versions: Vec::new(),
        cursor: JsonlCursor {
            kind,
            identity: FileIdentity::new(0, 0),
            generation: 0,
            byte_offset,
            last_event_id: Some(checkpoint.id),
            parser_version: PARSER_VERSION,
        },
        incomplete_tail,
        truncated_history: truncated,
        missing_tool_counterpart,
        attribution_complete: complete && !missing_tool_counterpart,
    })
}

fn paginated_item_id(session: &SessionId, turn: &TurnId, item: &str) -> EventId {
    let value = serde_json::json!([
        "sr.codex.paginated-item.v1",
        session.as_str(),
        turn.as_str(),
        item
    ]);
    EventId::new(format!(
        "codex-item-{}",
        blake3::hash(value.to_string().as_bytes()).to_hex()
    ))
    .expect("fixed paginated event ID")
}

fn paginated_display_id(parent: &EventId) -> EventId {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sr.codex.paginated-display.v1\0");
    hash.update(parent.as_str().as_bytes());
    EventId::new(format!("codex-display-{}", hash.finalize().to_hex()))
        .expect("fixed paginated display event ID")
}

fn paginated_call_id(session: &SessionId, turn: &TurnId, item: &str) -> ToolCallId {
    let value = serde_json::json!([
        "sr.codex.paginated-call.v1",
        session.as_str(),
        turn.as_str(),
        item
    ]);
    ToolCallId::new(format!(
        "codex-call-{}",
        blake3::hash(value.to_string().as_bytes()).to_hex()
    ))
    .expect("fixed paginated call ID")
}

fn paginated_times(record: &Record) -> Result<(Option<i64>, Option<i64>), CodexError> {
    let payload = &record.value["payload"];
    let started = optional_integer(payload, "started_at_ms")?;
    let completed = optional_integer(payload, "completed_at_ms")?.filter(|value| *value != 0);
    if started.is_some_and(|value| value > record.timestamp)
        || completed.is_some_and(|value| value > record.timestamp)
        || started
            .zip(completed)
            .is_some_and(|(start, end)| start > end)
    {
        return Err(CodexError::InvalidField);
    }
    Ok((started, completed))
}

fn optional_integer(value: &Value, key: &str) -> Result<Option<i64>, CodexError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_i64().map(Some).ok_or(CodexError::InvalidField),
    }
}

fn validate_paginated_record(value: &Value, workspace: &Path) -> Result<(), CodexError> {
    let payload = value
        .get("payload")
        .filter(|value| value.is_object())
        .ok_or(CodexError::InvalidField)?;
    match text(value, "type")? {
        "response_item" => {
            if let Some(metadata) = value.get("metadata").filter(|value| !value.is_null()) {
                if !metadata.is_object() {
                    return Err(CodexError::InvalidField);
                }
                if optional_bool(metadata, "inherited_user_message")?
                    || optional_bool(metadata, "realtime_session_end_input")?
                    || present(metadata, "realtime_handoff")
                    || present(metadata, "realtime_session_input")
                {
                    return Err(CodexError::UnsupportedHistory);
                }
            }
            match text(payload, "type")? {
                "message"
                | "reasoning"
                | "function_call"
                | "function_call_output"
                | "custom_tool_call"
                | "custom_tool_call_output"
                | "local_shell_call"
                | "tool_search_call"
                | "tool_search_output"
                | "additional_tools"
                | "web_search_call"
                | "image_generation_call"
                | "configuration_update"
                | "compaction"
                | "compaction_summary"
                | "context_compaction" => {}
                "agent_message" => return Err(CodexError::UnsupportedHistory),
                _ => return Err(CodexError::UnsupportedRecord),
            }
        }
        "event_msg" if text(payload, "type")? == "thread_rolled_back" => {
            // Paginated revert creates a new rollout/history_base. The native
            // stateless paginated projector does not apply this legacy marker.
            return Err(CodexError::UnsupportedHistory);
        }
        "event_msg" if text(payload, "type")? == "item_completed" => {
            let item = payload
                .get("item")
                .filter(|value| value.is_object())
                .ok_or(CodexError::InvalidField)?;
            match text(item, "type")? {
                "UserMessage" | "AgentMessage" | "Plan" | "Reasoning" | "HookPrompt"
                | "FunctionCallOutput" | "CommandExecution" | "DynamicToolCall" | "McpToolCall"
                | "FileChange" | "WebSearch" | "ImageView" | "ImageGeneration"
                | "SubAgentActivity" | "ContextCompaction" => {}
                _ => return Err(CodexError::UnsupportedRecord),
            }
        }
        _ => validate_record(value, workspace)?,
    }
    Ok(())
}

fn validate_paginated_upsert(previous: &Record, next: &Record) -> Result<(), CodexError> {
    let old = &previous.value["payload"]["item"];
    let new = &next.value["payload"]["item"];
    let item_type = text(old, "type")?;
    if text(new, "type")? != item_type {
        return Err(CodexError::InvalidIdentity);
    }
    let immutable: &[&str] = match item_type {
        "CommandExecution" => &["command", "cwd", "source"],
        "DynamicToolCall" => &["namespace", "tool", "arguments"],
        "McpToolCall" => &["server", "tool", "arguments", "environmentId"],
        "FileChange" => &["changes"],
        "Plan" => &[],
        _ => {
            if old != new {
                return Err(CodexError::InvalidIdentity);
            }
            &[]
        }
    };
    if immutable.iter().any(|key| old.get(*key) != new.get(*key)) {
        return Err(CodexError::InvalidIdentity);
    }
    let old_start = paginated_times(previous)?.0;
    let new_start = paginated_times(next)?.0;
    if old_start.is_some() && new_start.is_some() && old_start != new_start {
        return Err(CodexError::InvalidIdentity);
    }
    // Producers normally complete an item once. Accept defensive snapshots of
    // a running tool, but never overwrite an already terminal success/failure
    // with contradictory evidence or different output.
    if matches!(
        item_type,
        "CommandExecution" | "DynamicToolCall" | "McpToolCall" | "FileChange"
    ) && optional_text(old, "status")?
        .is_some_and(|status| !matches!(status, "in_progress" | "inProgress"))
        && old != new
    {
        return Err(CodexError::InvalidIdentity);
    }
    Ok(())
}

struct PaginatedUserContent {
    text: String,
    media: bool,
    skill_selections: Vec<CodexSkillSelection>,
}

fn paginated_user_content(
    item: &Value,
    event_id: &EventId,
) -> Result<PaginatedUserContent, CodexError> {
    let content = item
        .get("content")
        .and_then(Value::as_array)
        .ok_or(CodexError::InvalidField)?;
    let mut parts = Vec::new();
    let mut media = false;
    let mut skill_selections = Vec::new();
    let mut selected_paths = BTreeSet::new();
    for part in content {
        match text(part, "type")? {
            "text" => parts.push(text(part, "text")?.to_owned()),
            "image" | "local_image" | "audio" | "local_audio" => media = true,
            "skill" => {
                if skill_selections.len() >= crate::limits::MAX_EXPLICIT_REQUESTS.max() {
                    return Err(CodexError::LimitExceeded);
                }
                let name = text(part, "name")?;
                let path = text(part, "path")?;
                if name.len() > crate::identity::MAX_ID_BYTES
                    || path.len() > crate::privacy::MAX_ROOT_BYTES
                {
                    return Err(CodexError::LimitExceeded);
                }
                InvocationName::new(name).map_err(|_| CodexError::InvalidField)?;
                // Check only the lexical target. Resolving a symlink or reading
                // the target here would turn untrusted input into authority.
                if !path.starts_with('/')
                    || !path.ends_with("/SKILL.md")
                    || path.chars().any(char::is_control)
                    || path
                        .split('/')
                        .skip(1)
                        .any(|component| component.is_empty() || matches!(component, "." | ".."))
                {
                    return Err(CodexError::InvalidField);
                }
                if !selected_paths.insert(path) {
                    return Err(CodexError::InvalidIdentity);
                }
                skill_selections.push(CodexSkillSelection {
                    event_id: event_id.clone(),
                    name: PrivateText::new(name),
                    path: LocalPath::new(Path::new(path).to_owned()),
                });
                // Faithfully describe the user action, including a skill-only
                // request, without creating a name-based directive. Exact path
                // resolution remains mandatory and the private path never
                // enters normalized or provider prose.
                parts.push(format!(
                    "Selected skill: {}",
                    serde_json::to_string(name).expect("string encoding")
                ));
            }
            // Picker metadata identifies an app or plugin. Preserve the
            // independently submitted text, including terse continuations.
            "mention" => validate_paginated_mention(part)?,
            _ => return Err(CodexError::UnsupportedRecord),
        }
    }
    Ok(PaginatedUserContent {
        text: parts.join("\n"),
        media,
        skill_selections,
    })
}

/// Accept the two mention target families in the pinned UserInput contract.
/// Neither the label nor the target is read as a skill, path, or directive.
fn validate_paginated_mention(part: &Value) -> Result<(), CodexError> {
    let name = text(part, "name")?;
    let path = text(part, "path")?;
    if name.len() > crate::identity::MAX_ID_BYTES || path.len() > crate::privacy::MAX_ROOT_BYTES {
        return Err(CodexError::LimitExceeded);
    }
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err(CodexError::InvalidField);
    }
    let valid_id = |id: &str| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let valid = if let Some(id) = path.strip_prefix("app://") {
        valid_id(id)
    } else if let Some(target) = path.strip_prefix("plugin://") {
        target
            .split_once('@')
            .is_some_and(|(plugin, marketplace)| valid_id(plugin) && valid_id(marketplace))
    } else {
        return Err(CodexError::UnsupportedRecord);
    };
    if valid {
        Ok(())
    } else {
        Err(CodexError::InvalidField)
    }
}

type PaginatedEvent = (Role, EventKind, PrivateText, Option<ToolEvent>);

fn paginated_item_event(
    item: &Value,
    session: &SessionId,
    turn: &TurnId,
) -> Result<PaginatedEvent, CodexError> {
    let item_type = text(item, "type")?;
    if item_type == "AgentMessage" {
        if optional_text(item, "phase")?
            .is_some_and(|phase| !matches!(phase, "commentary" | "partial_answer" | "final_answer"))
        {
            return Err(CodexError::UnsupportedRecord);
        }
        let content = item
            .get("content")
            .and_then(Value::as_array)
            .ok_or(CodexError::InvalidField)?;
        let mut parts = Vec::new();
        for part in content {
            if text(part, "type")? != "Text" {
                return Err(CodexError::UnsupportedRecord);
            }
            parts.push(text(part, "text")?);
        }
        return Ok((
            Role::Assistant,
            EventKind::Message,
            clean_text(Role::Assistant, &parts.join("\n")),
            None,
        ));
    }
    if item_type == "Plan" {
        return Ok((
            Role::Assistant,
            EventKind::Message,
            clean_text(Role::Assistant, text(item, "text")?),
            None,
        ));
    }
    if item_type == "FunctionCallOutput" {
        let output = item.get("output").ok_or(CodexError::InvalidField)?;
        let (body, _) = if let Some(body) = output.as_str() {
            (body.to_owned(), false)
        } else {
            content_text(output)?
        };
        return Ok((
            Role::Tool,
            EventKind::ToolResult,
            clean_text(Role::Tool, &body),
            Some(ToolEvent {
                call_id: None,
                name: PrivateText::new(qualified_tool_name(item, text(item, "name")?)?),
                status: ToolStatus::Unknown,
                arguments: None,
                result: None,
            }),
        ));
    }
    let call_id = Some(paginated_call_id(session, turn, text(item, "id")?));
    let (name, status, arguments, body) = match item_type {
        "CommandExecution" => {
            let command = item
                .get("command")
                .and_then(Value::as_array)
                .ok_or(CodexError::InvalidField)?;
            if command.iter().any(|part| !part.is_string()) {
                return Err(CodexError::InvalidField);
            }
            let cwd = text(item, "cwd")?;
            let output = optional_text(item, "aggregated_output")?;
            let exit_code = optional_integer(item, "exit_code")?;
            if exit_code.is_some_and(|code| i32::try_from(code).is_err()) {
                return Err(CodexError::InvalidField);
            }
            let status = match text(item, "status")? {
                "in_progress" => ToolStatus::Attempted,
                "failed" | "declined" => ToolStatus::Failed,
                "completed" if exit_code == Some(0) => ToolStatus::Succeeded,
                "completed" if exit_code.is_some() => ToolStatus::Failed,
                "completed" => ToolStatus::Unknown,
                _ => return Err(CodexError::InvalidField),
            };
            let args = serde_json::json!({"command": command, "cwd": cwd});
            let body = output.unwrap_or("").to_owned();
            (
                "shell".to_owned(),
                status,
                Some(PrivateText::new(args.to_string())),
                body,
            )
        }
        "DynamicToolCall" => {
            let name = qualified_tool_name(item, text(item, "tool")?)?;
            let arguments = item.get("arguments").ok_or(CodexError::InvalidField)?;
            let success = optional_flag(item, "success")?;
            let error = optional_text(item, "error")?;
            let status = match text(item, "status")? {
                "in_progress" => ToolStatus::Attempted,
                "failed" => ToolStatus::Failed,
                "completed" if error.is_some() || success == Some(false) => ToolStatus::Failed,
                "completed" if success == Some(true) => ToolStatus::Succeeded,
                "completed" => ToolStatus::Unknown,
                _ => return Err(CodexError::InvalidField),
            };
            let body = match item.get("content_items").filter(|value| !value.is_null()) {
                Some(value) => paginated_dynamic_content(value)?,
                None => error.unwrap_or("").to_owned(),
            };
            (
                name,
                status,
                Some(PrivateText::new(arguments.to_string())),
                body,
            )
        }
        "McpToolCall" => {
            let server = text(item, "server")?;
            let tool = text(item, "tool")?;
            if server.trim().is_empty() || tool.trim().is_empty() {
                return Err(CodexError::InvalidIdentity);
            }
            let arguments = item.get("arguments").ok_or(CodexError::InvalidField)?;
            let result = item.get("result").filter(|value| !value.is_null());
            if result.is_some_and(|value| !value.is_object()) {
                return Err(CodexError::InvalidField);
            }
            let error = item.get("error").filter(|value| !value.is_null());
            let failed = error.is_some()
                || match result {
                    Some(value) => {
                        optional_bool(value, "isError")? || optional_bool(value, "is_error")?
                    }
                    None => false,
                };
            let status = match text(item, "status")? {
                "inProgress" => ToolStatus::Attempted,
                "failed" => ToolStatus::Failed,
                "completed" if failed => ToolStatus::Failed,
                "completed" if result.is_some() => ToolStatus::Succeeded,
                "completed" => ToolStatus::Unknown,
                _ => return Err(CodexError::InvalidField),
            };
            let body = match result {
                Some(value) => paginated_mcp_content(value)?,
                None => error
                    .map(|error| text(error, "message"))
                    .transpose()?
                    .unwrap_or("")
                    .to_owned(),
            };
            (
                format!("mcp__{server}__{tool}"),
                status,
                Some(PrivateText::new(arguments.to_string())),
                body,
            )
        }
        "FileChange" => {
            if !item.get("changes").is_some_and(Value::is_object) {
                return Err(CodexError::InvalidField);
            }
            let status = match optional_text(item, "status")? {
                Some("completed") => ToolStatus::Succeeded,
                Some("failed" | "declined") => ToolStatus::Failed,
                None => ToolStatus::Unknown,
                _ => return Err(CodexError::InvalidField),
            };
            let body = [
                optional_text(item, "stdout")?,
                optional_text(item, "stderr")?,
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");
            // This describes applied changes, not an exact original patch
            // invocation. Never invent loader arguments from changed paths.
            ("apply_patch".to_owned(), status, None, body)
        }
        "WebSearch" => {
            let query = text(item, "query")?;
            let arguments = serde_json::json!({"query": query});
            let body = item
                .get("results")
                .filter(|value| !value.is_null())
                .map(Value::to_string)
                .unwrap_or_default();
            (
                "web_search".to_owned(),
                ToolStatus::Unknown,
                Some(PrivateText::new(arguments.to_string())),
                body,
            )
        }
        "ImageView" | "ImageGeneration" => {
            let name = if item_type == "ImageView" {
                "image_view"
            } else {
                "image_generation"
            };
            (
                name.to_owned(),
                ToolStatus::Unknown,
                None,
                "[non-text content omitted]".to_owned(),
            )
        }
        _ => return Err(CodexError::UnsupportedRecord),
    };
    if name.trim().is_empty() {
        return Err(CodexError::InvalidIdentity);
    }
    Ok((
        Role::Assistant,
        EventKind::ToolInvocation,
        clean_text(Role::Tool, &body),
        Some(ToolEvent {
            call_id,
            name: PrivateText::new(name),
            status,
            arguments,
            result: None,
        }),
    ))
}

fn optional_flag(value: &Value, key: &str) -> Result<Option<bool>, CodexError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_bool().map(Some).ok_or(CodexError::InvalidField),
    }
}

fn paginated_dynamic_content(value: &Value) -> Result<String, CodexError> {
    let content = value.as_array().ok_or(CodexError::InvalidField)?;
    let mut text_parts = Vec::new();
    let mut media = false;
    for part in content {
        match text(part, "type")? {
            "inputText" => text_parts.push(text(part, "text")?),
            "inputImage" | "inputAudio" => media = true,
            _ => return Err(CodexError::UnsupportedRecord),
        }
    }
    if media {
        text_parts.push("[non-text content omitted]");
    }
    Ok(text_parts.join("\n"))
}

fn mcp_result_content(value: &Value) -> Result<&[Value], CodexError> {
    value
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or(CodexError::InvalidField)
}

fn paginated_mcp_content(value: &Value) -> Result<String, CodexError> {
    let content = mcp_result_content(value)?;
    let mut text_parts = Vec::new();
    let mut media = false;
    for part in content {
        match text(part, "type")? {
            "text" => text_parts.push(text(part, "text")?),
            "image" | "audio" | "resource" | "resource_link" => media = true,
            _ => return Err(CodexError::UnsupportedRecord),
        }
    }
    if media {
        text_parts.push("[non-text content omitted]");
    }
    Ok(text_parts.join("\n"))
}

fn content_text(value: &Value) -> Result<(String, bool), CodexError> {
    let items = value.as_array().ok_or(CodexError::InvalidField)?;
    let mut parts = Vec::new();
    let mut media = false;
    for item in items {
        match text(item, "type")? {
            "input_text" | "output_text" | "text" => parts.push(text(item, "text")?),
            "input_image" | "input_audio" | "image" | "audio" | "file" | "encrypted_content" => {
                media = true
            }
            _ => return Err(CodexError::UnsupportedRecord),
        }
    }
    if media {
        parts.push("[non-text content omitted]");
    }
    Ok((parts.join("\n"), media))
}
