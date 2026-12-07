//! Explicit Pi Rust JSONL v3 input. This is a transcript reader, not a hook,
//! skill-visibility resolver, or support claim for other Pi implementations.
//!
//! The source contract and independently implemented projection are pinned in
//! `docs/adapter-pi-rust-v3.md`. A complete snapshot establishes a conservative
//! derived branch namespace. Windowed or unfinished snapshots cannot authorize
//! durable native observation, cache reuse, or loaded-state suppression.

use crate::adapter::{AdapterError, decode_json};
use crate::blocking::{BlockingLeafKind, run_blocking_leaf};
use crate::context::{
    CurrentRequest, CursorKind, EventKind, FileIdentity, JsonlCursor, NormalizedContext,
    NormalizedEvent, PrivateText, Role, ToolEvent, ToolStatus, sanitize_media_data,
    strip_advisory_from_non_user, strip_thinking_blocks,
};
use crate::identity::{BranchId, ContextEpoch, EventId, HarnessId, SessionId, ToolCallId};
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
use std::path::{Component, Path};

pub const HARNESS_ID: &str = "pi_agent_rust";
pub const CONTRACT_VERSION: &str = "jsonl-v3-4";
pub const PARSER_VERSION: u32 = 4;

/// Persisted native IDs must not collide with another harness using the same
/// opaque session name. Rank and observe share this framing; source event IDs
/// remain unchanged inside the normalized transcript.
pub(crate) fn ledger_session_id(workspace: &Path, session: &str) -> String {
    let bytes = serde_json::to_vec(&serde_json::json!([
        "skillranker.pi-ledger-session.v1",
        HARNESS_ID,
        CONTRACT_VERSION,
        workspace.to_string_lossy(),
        session,
    ]))
    .expect("fixed identity encoding");
    format!("native-pi-session-{}", blake3::hash(&bytes).to_hex())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PiSkillSelection {
    pub event_id: EventId,
    pub name: PrivateText,
    /// An inert local target, resolved only against an authorized roster.
    pub path: LocalPath,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PiSnapshot {
    pub context: NormalizedContext,
    /// Publication witness from the same bounded header and tail read.
    pub source_version: Option<super::freshness::SourceVersion>,
    /// Explicit native expansions on retained user events. These are user
    /// requirements, never successful-load or rendered-version evidence.
    pub skill_selections: Vec<PiSkillSelection>,
    pub cursor: JsonlCursor,
    pub incomplete_tail: bool,
    pub truncated_history: bool,
    pub missing_tool_counterpart: bool,
    /// Required for native ledger attribution, suppression, and cache reuse.
    /// An explicit caller-supplied branch cannot turn false into true.
    pub attribution_complete: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PiError {
    UnsafePath,
    Io,
    Deadline,
    Cancelled,
    InvalidJson,
    DuplicateKey,
    InvalidField,
    UnsupportedVersion,
    UnsupportedRecord,
    LimitExceeded,
    WorkspaceMismatch,
    InvalidGraph,
    IncompleteHistory,
    MissingCurrentRequest,
}

impl PiError {
    pub const fn kind(self) -> ErrorKind {
        match self {
            Self::UnsafePath | Self::Io | Self::WorkspaceMismatch => ErrorKind::InvalidUsage,
            Self::Deadline | Self::Cancelled => ErrorKind::Timeout,
            Self::UnsupportedVersion | Self::UnsupportedRecord => ErrorKind::UnsupportedInput,
            Self::LimitExceeded => ErrorKind::OversizedInput,
            Self::IncompleteHistory | Self::MissingCurrentRequest => ErrorKind::InsufficientContext,
            _ => ErrorKind::MalformedInput,
        }
    }
}

impl std::fmt::Display for PiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::UnsafePath => "Pi transcript path is not a regular file",
            Self::Io => "Pi transcript could not be read consistently",
            Self::Deadline => "Pi transcript read reached its work deadline",
            Self::Cancelled => "Pi transcript read was cancelled",
            Self::InvalidJson => "invalid Pi transcript JSON",
            Self::DuplicateKey => "duplicate Pi transcript field",
            Self::InvalidField => "invalid Pi transcript field",
            Self::UnsupportedVersion => "Pi transcript requires JSONL session version 3",
            Self::UnsupportedRecord => "unsupported Pi transcript record",
            Self::LimitExceeded => "Pi transcript exceeds an input bound",
            Self::WorkspaceMismatch => "Pi transcript belongs to a different workspace",
            Self::InvalidGraph => "invalid Pi transcript parent graph",
            Self::IncompleteHistory => "Pi active branch cannot be established within the snapshot",
            Self::MissingCurrentRequest => "Pi active branch has no retained user request",
        })
    }
}

impl std::error::Error for PiError {}

impl From<RuntimeError> for PiError {
    fn from(error: RuntimeError) -> Self {
        match error {
            RuntimeError::Cancelled | RuntimeError::LateResultSuppressed => Self::Cancelled,
            RuntimeError::Deadline(_) | RuntimeError::StdinTimeout => Self::Deadline,
            _ => Self::Io,
        }
    }
}

/// Read an exact file at its captured length. Both modes replay a bounded
/// snapshot: Pi can rewrite its selected leaf without appending an event. An
/// append-only watermark would silently miss that change. Observation callers
/// must reject incomplete attribution and use native event-key idempotence.
pub fn snapshot_pi(
    invocation: &ProcessInvocation,
    cx: &Cx,
    path: &Path,
    expected_workspace: &Path,
    kind: CursorKind,
) -> Result<PiSnapshot, PiError> {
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

fn read_snapshot(path: &Path, workspace: &Path, kind: CursorKind) -> Result<PiSnapshot, PiError> {
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(PiError::UnsafePath);
    }
    let before = fs::symlink_metadata(path).map_err(|_| PiError::Io)?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err(PiError::UnsafePath);
    }
    // NONBLOCK prevents a regular-file-to-FIFO race from parking this worker.
    let fd = open(
        path,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| PiError::UnsafePath)?;
    let stat = fstat(&fd).map_err(|_| PiError::Io)?;
    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
        || before.dev() != stat.st_dev as u64
        || before.ino() != stat.st_ino as u64
        || stat.st_size < 0
    {
        return Err(PiError::UnsafePath);
    }
    let identity = FileIdentity::new(stat.st_dev as u64, stat.st_ino as u64);
    let snapshot_len = stat.st_size as u64;
    let mut file = File::from(fd);
    let opened = file.metadata().map_err(|_| PiError::Io)?;
    if opened.len() != snapshot_len {
        return Err(PiError::Io);
    }
    let header = read_header(&mut file, snapshot_len)?;
    let header_len = header.len() as u64;
    let budget = kind.byte_cap().saturating_sub(header_len);
    let start = header_len.max(snapshot_len.saturating_sub(budget));
    file.seek(SeekFrom::Start(start)).map_err(|_| PiError::Io)?;
    let remaining = snapshot_len.saturating_sub(start);
    let mut bytes = Vec::with_capacity(remaining as usize);
    (&mut file)
        .take(remaining)
        .read_to_end(&mut bytes)
        .map_err(|_| PiError::Io)?;
    if bytes.len() as u64 != remaining {
        return Err(PiError::Io);
    }
    // Pi rewrites the selected leaf in the header. Reject any mutation during
    // this read, including same-length rewrites; a mixed snapshot cannot prove
    // branch attribution. Metadata is an invalidation hint, never identity.
    file.seek(SeekFrom::Start(0)).map_err(|_| PiError::Io)?;
    let mut checked_header = vec![0; header.len()];
    file.read_exact(&mut checked_header)
        .map_err(|_| PiError::Io)?;
    let after = file.metadata().map_err(|_| PiError::Io)?;
    if checked_header != header
        || after.len() != opened.len()
        || after.mtime() != opened.mtime()
        || after.mtime_nsec() != opened.mtime_nsec()
        || after.ctime() != opened.ctime()
        || after.ctime_nsec() != opened.ctime_nsec()
    {
        return Err(PiError::Io);
    }
    let mut snapshot = parse_window(&header, &bytes, workspace, kind, start > header_len)?;
    snapshot.cursor.identity = identity;
    snapshot.cursor.byte_offset = start + complete_prefix_len(&bytes) as u64;
    snapshot.source_version = Some(super::freshness::SourceVersion::captured(
        identity,
        &[(0, &header), (start, &bytes)],
    ));
    Ok(snapshot)
}

fn read_header(file: &mut File, snapshot_len: u64) -> Result<Vec<u8>, PiError> {
    let limit = ONE_TRANSCRIPT_RECORD_BYTES.max();
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    while bytes.len() <= limit && (bytes.len() as u64) < snapshot_len {
        let wanted = chunk
            .len()
            .min(limit + 1 - bytes.len())
            .min((snapshot_len - bytes.len() as u64) as usize);
        let count = file.read(&mut chunk[..wanted]).map_err(|_| PiError::Io)?;
        if count == 0 {
            return Err(PiError::Io);
        }
        if let Some(end) = chunk[..count].iter().position(|byte| *byte == b'\n') {
            bytes.extend_from_slice(&chunk[..=end]);
            if bytes.len() - 1 > limit {
                return Err(PiError::LimitExceeded);
            }
            return Ok(bytes);
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    Err(if bytes.len() > limit {
        PiError::LimitExceeded
    } else {
        PiError::IncompleteHistory
    })
}

/// Pure decoder for bounded complete-file fixtures and explicit integrations.
/// The filesystem entry point additionally supports a bounded history tail.
pub fn parse_pi_transcript(
    bytes: &[u8],
    expected_workspace: &Path,
    kind: CursorKind,
) -> Result<PiSnapshot, PiError> {
    if bytes.len() as u64 > kind.byte_cap() {
        return Err(PiError::LimitExceeded);
    }
    let header_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or(PiError::IncompleteHistory)?
        + 1;
    let mut snapshot = parse_window(
        &bytes[..header_end],
        &bytes[header_end..],
        expected_workspace,
        kind,
        false,
    )?;
    snapshot.cursor.byte_offset += header_end as u64;
    Ok(snapshot)
}

struct Entry {
    id: EventId,
    parent: Option<EventId>,
    record: Value,
}

fn decode_record(bytes: &[u8]) -> Result<Value, PiError> {
    decode_json(bytes, ONE_TRANSCRIPT_RECORD_BYTES.max()).map_err(|error| match error {
        AdapterError::DuplicateKey => PiError::DuplicateKey,
        AdapterError::LimitExceeded => PiError::LimitExceeded,
        _ => PiError::InvalidJson,
    })
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, PiError> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or(PiError::InvalidField)
}

fn optional_string<'a>(value: &'a Value, name: &str) -> Result<Option<&'a str>, PiError> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        _ => Err(PiError::InvalidField),
    }
}

fn event_id(text: &str) -> Result<EventId, PiError> {
    EventId::new(text).map_err(|_| PiError::InvalidField)
}

fn complete_prefix_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1)
}

fn parse_window(
    header_bytes: &[u8],
    bytes: &[u8],
    workspace: &Path,
    kind: CursorKind,
    mut truncated: bool,
) -> Result<PiSnapshot, PiError> {
    let header = decode_record(header_bytes.strip_suffix(b"\n").unwrap_or(header_bytes))?;
    if field(&header, "type")? != "session"
        || header.get("version").and_then(Value::as_u64) != Some(3)
    {
        return Err(PiError::UnsupportedVersion);
    }
    let session = SessionId::new(field(&header, "id")?).map_err(|_| PiError::InvalidField)?;
    let cwd = field(&header, "cwd")?;
    if !workspace.is_absolute() || !Path::new(cwd).is_absolute() || Path::new(cwd) != workspace {
        return Err(PiError::WorkspaceMismatch);
    }
    timestamp(&header)?;
    let explicit_leaf = optional_string(&header, "leafId")?;
    if let Some(leaf) = explicit_leaf.filter(|id| !id.is_empty()) {
        event_id(leaf)?;
    }
    let complete_end = complete_prefix_len(bytes);
    let incomplete_tail = complete_end != bytes.len();
    let first_complete = if truncated {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |end| end + 1)
    } else {
        0
    };
    let mut lines = VecDeque::new();
    if first_complete <= complete_end {
        for line in bytes[first_complete..complete_end].split(|byte| *byte == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if lines.len() == kind.record_cap() {
                lines.pop_front();
                truncated = true;
            }
            lines.push_back(line);
        }
    }
    let mut entries = Vec::with_capacity(lines.len());
    let mut index = BTreeMap::new();
    for line in lines {
        let record = decode_record(line)?;
        let id = event_id(field(&record, "id")?)?;
        let parent = optional_string(&record, "parentId")?
            .map(event_id)
            .transpose()?;
        timestamp(&record)?;
        if index.insert(id.clone(), entries.len()).is_some() {
            return Err(PiError::InvalidGraph);
        }
        entries.push(Entry { id, parent, record });
    }
    validate_graph(&entries, &index, truncated)?;
    let leaf = match explicit_leaf {
        Some("") => return Err(PiError::MissingCurrentRequest),
        Some(id) if index.contains_key(&event_id(id)?) => Some(event_id(id)?),
        // Upstream falls back to the last physical entry for a stale header
        // override. With a window, absence cannot distinguish stale from old.
        Some(_) if truncated || incomplete_tail => return Err(PiError::IncompleteHistory),
        _ => entries.last().map(|entry| entry.id.clone()),
    }
    .ok_or(PiError::MissingCurrentRequest)?;
    let mut path = Vec::new();
    let mut next = Some(&leaf);
    while let Some(id) = next {
        let Some(position) = index.get(id).copied() else {
            truncated = true;
            break;
        };
        path.push(position);
        next = entries[position].parent.as_ref();
    }
    path.reverse();
    let attribution_complete = !truncated && !incomplete_tail;
    let branch = if attribution_complete {
        Some(derived_branch(&entries, &path)?)
    } else {
        None
    };
    let mut events: Vec<NormalizedEvent> = Vec::new();
    let mut skill_selections = Vec::new();
    let mut attachments = BTreeMap::new();
    let mut checkpoints = BTreeMap::new();
    let mut last_compaction = None;
    for (position, entry_index) in path.iter().enumerate() {
        if field(&entries[*entry_index].record, "type")? == "compaction" {
            last_compaction = Some(position);
        }
    }
    // Pi's latest summary precedes the retained messages in model history,
    // even though its durable entry follows some of those messages in the DAG.
    let summary_id = last_compaction.map(|position| &entries[path[position]].id);
    let keep_from = match last_compaction {
        Some(position) => {
            let kept = field(&entries[path[position]].record, "firstKeptEntryId")?;
            path.iter()
                .position(|entry_index| entries[*entry_index].id.as_str() == kept)
                .filter(|kept_position| *kept_position <= position)
                .unwrap_or(position + 1)
        }
        None => 0,
    };
    // A checkpoint denotes the end of the last model-visible message. Its
    // native entry (like labels or excluded shell runs) occupies no message
    // slot. Use normalized offsets so erasing a span preserves all DAG links.
    let mut last_message_end = 0;
    for (position, entry_index) in path.iter().enumerate() {
        let entry = &entries[*entry_index];
        let entry_kind = field(&entry.record, "type")?;
        let mut expanded = normalize_entry(entry)?;
        if events.len().saturating_add(expanded.events.len()) > kind.record_cap() {
            return Err(PiError::LimitExceeded);
        }
        let retained = position >= keep_from || Some(position) == last_compaction;
        if !retained {
            for event in &mut expanded.events {
                erase_body(event);
            }
        }
        if entry_kind == "compaction" && Some(position) != last_compaction {
            for event in &mut expanded.events {
                event.text = PrivateText::default();
            }
        }
        if retained && entry_kind == "custom" {
            match field(&entry.record, "customType")? {
                "checkpoint" => {
                    checkpoints.insert(entry.id.clone(), last_message_end);
                }
                "rewind" => {
                    let data = entry.record.get("data").unwrap_or(&Value::Null);
                    let target = optional_string(data, "checkpointEntryId")?
                        .map(event_id)
                        .transpose()?;
                    if let Some(boundary) = target.and_then(|id| checkpoints.get(&id).copied()) {
                        for event in &mut events[boundary..] {
                            if event.event_id.as_ref() != summary_id {
                                erase_body(event);
                            }
                        }
                        checkpoints.retain(|_, offset| *offset <= boundary);
                        let summary = optional_string(data, "summary")?.unwrap_or("");
                        last_message_end = if summary.is_empty() {
                            boundary
                        } else {
                            events.len() + expanded.events.len()
                        };
                        let event = expanded.events.last_mut().ok_or(PiError::InvalidField)?;
                        event.kind = EventKind::Compaction;
                        event.text = clean_text(Role::System, summary);
                    }
                }
                _ => {}
            }
        }
        if retained {
            let message = &entry.record["message"];
            let excluded_shell =
                message["role"] == "bashExecution" && message["excludeFromContext"] == true;
            if entry_kind == "branch_summary" || (entry_kind == "message" && !excluded_shell) {
                last_message_end = events.len() + expanded.events.len();
            }
        }
        if expanded.attachments_omitted {
            attachments.insert(entry.id.clone(), expanded.essential_attachment_missing);
        }
        for event in &mut expanded.events {
            event.branch_id.clone_from(&branch);
        }
        if retained {
            skill_selections.extend(expanded.skill_selection);
        }
        events.extend(expanded.events);
    }
    // Rewinds erase earlier user bodies in place. A sidecar must not retain
    // hidden selection authority after its originating user event is retired.
    let retained_users: BTreeSet<_> = events
        .iter()
        .filter(|event| event.role == Role::User && event.kind == EventKind::Message)
        .filter_map(|event| event.event_id.clone())
        .collect();
    skill_selections.retain(|selection| retained_users.contains(&selection.event_id));
    let current = events
        .iter()
        .rev()
        .find(|event| event.role == Role::User && event.kind == EventKind::Message)
        .ok_or(PiError::MissingCurrentRequest)?;
    let current_attachment = current.event_id.as_ref().and_then(|id| attachments.get(id));
    let request = CurrentRequest {
        event_id: current.event_id.clone(),
        text: current.text.clone(),
        attachments_omitted: current_attachment.is_some(),
        essential_attachment_missing: current_attachment.copied().unwrap_or(false),
    };
    let missing_tool_counterpart = mark_unpaired_results(&mut events);
    let context = NormalizedContext {
        schema_version: 1,
        harness: HarnessId::new(HARNESS_ID).expect("fixed harness ID"),
        producer_id: None,
        workspace_root: PrivateText::new(cwd),
        session_id: Some(session),
        agent_id: None,
        branch_id: branch,
        context_epoch: Some(
            ContextEpoch::new(format!(
                "epoch-{}",
                events
                    .iter()
                    .filter(|event| event.kind == EventKind::Compaction)
                    .count()
            ))
            .expect("bounded context epoch"),
        ),
        current_request: request,
        events,
        explicit_skill_references: Vec::new(),
        supplied_loads: Vec::new(),
    };
    context
        .validate_definitions()
        .map_err(|_| PiError::InvalidGraph)?;
    Ok(PiSnapshot {
        context,
        skill_selections,
        source_version: None,
        cursor: JsonlCursor {
            kind,
            identity: FileIdentity::new(0, 0),
            generation: 0,
            byte_offset: complete_end as u64,
            last_event_id: Some(leaf),
            parser_version: PARSER_VERSION,
        },
        incomplete_tail,
        truncated_history: truncated,
        missing_tool_counterpart,
        attribution_complete,
    })
}

/// A result can appear on the selected Pi path after its invocation was
/// discarded by compaction or rewind. Keep its output for context, but only a
/// unique preceding invocation can establish that a named skill was loaded.
fn mark_unpaired_results(events: &mut [NormalizedEvent]) -> bool {
    use std::collections::btree_map::Entry;
    let mut calls = BTreeMap::new();
    let mut missing = false;
    for event in events {
        if event.kind == EventKind::Compaction {
            calls.clear();
        }
        let Some(tool) = &mut event.tool else {
            continue;
        };
        let Some(call) = &tool.call_id else { continue };
        match event.kind {
            EventKind::ToolInvocation => match calls.entry(call) {
                Entry::Vacant(slot) => {
                    slot.insert(tool.result.is_none().then_some(tool.name.as_str()));
                }
                Entry::Occupied(mut slot) => {
                    // Reusing an ID cannot make either invocation unique.
                    slot.insert(None);
                    missing = true;
                }
            },
            EventKind::ToolResult => {
                // Keep consumed and orphaned keys until the next epoch. A
                // second receipt cannot supply a missing invocation.
                let expected = calls.entry(call).or_default().take();
                if expected != Some(tool.name.as_str()) {
                    missing = true;
                    tool.status = ToolStatus::Unknown;
                }
            }
            _ => {}
        }
    }
    missing
}

fn validate_graph(
    entries: &[Entry],
    index: &BTreeMap<EventId, usize>,
    windowed: bool,
) -> Result<(), PiError> {
    let mut settled = BTreeSet::new();
    for entry in entries {
        let mut walking = BTreeSet::new();
        let mut next = Some(&entry.id);
        while let Some(id) = next {
            if settled.contains(id) {
                break;
            }
            if !walking.insert(id.clone()) {
                return Err(PiError::InvalidGraph);
            }
            let Some(position) = index.get(id) else {
                if windowed {
                    break;
                }
                return Err(PiError::InvalidGraph);
            };
            next = entries[*position].parent.as_ref();
        }
        settled.extend(walking);
    }
    Ok(())
}

fn derived_branch(entries: &[Entry], path: &[usize]) -> Result<BranchId, PiError> {
    let mut children = BTreeMap::new();
    for entry in entries {
        if let Some(parent) = &entry.parent {
            *children.entry(parent).or_insert(0_usize) += 1;
        }
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"sr.pi-rust.jsonl-v3.branch.v1\0");
    for (position, index) in path.iter().enumerate() {
        let entry = &entries[*index];
        if position == 0
            || entry
                .parent
                .as_ref()
                .is_some_and(|parent| children.get(parent).copied().unwrap_or(0) > 1)
        {
            hasher.update(&(entry.id.as_str().len() as u64).to_le_bytes());
            hasher.update(entry.id.as_str().as_bytes());
        }
    }
    BranchId::new(format!("pi-branch-{}", hasher.finalize().to_hex()))
        .map_err(|_| PiError::InvalidField)
}

fn timestamp(value: &Value) -> Result<i64, PiError> {
    let parsed = time::OffsetDateTime::parse(
        field(value, "timestamp")?,
        &time::format_description::well_known::Rfc3339,
    )
    .map_err(|_| PiError::InvalidField)?;
    i64::try_from(parsed.unix_timestamp_nanos() / 1_000_000).map_err(|_| PiError::InvalidField)
}

fn clean_text(role: Role, text: &str) -> PrivateText {
    PrivateText::new(sanitize_media_data(&strip_thinking_blocks(
        &strip_advisory_from_non_user(role, text),
    )))
}

fn erase_body(event: &mut NormalizedEvent) {
    // Keep every native parent link and previous lifecycle boundary, but never
    // resurrect compacted or rewound prompts, results, or skill-load evidence.
    event.role = Role::System;
    event.text = PrivateText::default();
    event.tool = None;
    if !matches!(event.kind, EventKind::Compaction) {
        event.kind = EventKind::Message;
    }
}

struct ExpandedEntry {
    events: Vec<NormalizedEvent>,
    skill_selection: Option<PiSkillSelection>,
    attachments_omitted: bool,
    essential_attachment_missing: bool,
}

fn normalize_entry(entry: &Entry) -> Result<ExpandedEntry, PiError> {
    let mut event = NormalizedEvent {
        event_id: Some(entry.id.clone()),
        parent_id: entry.parent.clone(),
        turn_id: None,
        agent_id: None,
        branch_id: None,
        role: Role::System,
        kind: EventKind::Message,
        timestamp_unix_ms: Some(timestamp(&entry.record)?),
        text: PrivateText::default(),
        tool: None,
    };
    let mut omitted = false;
    let mut essential = false;
    let mut calls = Vec::new();
    let mut skill_selection = None;
    match field(&entry.record, "type")? {
        "message" => {
            let message = entry.record.get("message").ok_or(PiError::InvalidField)?;
            if let Some(value) = message.get("timestamp").filter(|value| !value.is_null()) {
                event.timestamp_unix_ms = Some(value.as_i64().ok_or(PiError::InvalidField)?);
            }
            match field(message, "role")? {
                "user" | "assistant" | "toolResult" => {
                    event.role = match field(message, "role")? {
                        "user" => Role::User,
                        "assistant" => Role::Assistant,
                        _ => Role::Tool,
                    };
                    let content = message.get("content").ok_or(PiError::InvalidField)?;
                    let (text, has_media, tool_calls) = content_blocks(content, event.role)?;
                    let text = if event.role == Role::User {
                        match project_skill_expansion(&text, &entry.id)? {
                            Some((projected, selection)) => {
                                skill_selection = Some(selection);
                                projected
                            }
                            None => text,
                        }
                    } else {
                        text
                    };
                    omitted = has_media;
                    event.text = clean_text(event.role, &text);
                    essential = has_media && event.text.as_str().trim().is_empty();
                    calls = tool_calls;
                    if event.role == Role::Tool {
                        event.kind = EventKind::ToolResult;
                        let name = field(message, "toolName")?;
                        if name.trim().is_empty() {
                            return Err(PiError::InvalidField);
                        }
                        let failed = match message.get("isError") {
                            None => false,
                            Some(value) => value.as_bool().ok_or(PiError::InvalidField)?,
                        };
                        event.tool = Some(ToolEvent {
                            call_id: Some(
                                ToolCallId::new(field(message, "toolCallId")?)
                                    .map_err(|_| PiError::InvalidField)?,
                            ),
                            name: PrivateText::new(name),
                            status: if failed {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Succeeded
                            },
                            arguments: None,
                            // Exact private bytes prove the historical file
                            // version. Provider rendering sanitizes before
                            // redaction, summarization, and request capture.
                            result: Some(PrivateText::new(text)),
                        });
                    }
                }
                "custom" => {
                    event.text = clean_text(Role::System, field(message, "content")?);
                }
                "branchSummary" => {
                    event.text = clean_text(Role::System, field(message, "summary")?);
                }
                "compactionSummary" => {
                    event.kind = EventKind::Compaction;
                    event.text = clean_text(Role::System, field(message, "summary")?);
                }
                "bashExecution" => {
                    if message.get("excludeFromContext").and_then(Value::as_bool) != Some(true) {
                        let arguments = serde_json::json!({"command":field(message, "command")?});
                        let output = clean_text(Role::Tool, field(message, "output")?);
                        let exit = message
                            .get("exitCode")
                            .and_then(Value::as_i64)
                            .ok_or(PiError::InvalidField)?;
                        event.role = Role::Tool;
                        event.kind = EventKind::ToolInvocation;
                        event.tool = Some(ToolEvent {
                            call_id: Some(
                                ToolCallId::new(format!(
                                    "pi-bash-{}",
                                    blake3::hash(entry.id.as_str().as_bytes()).to_hex()
                                ))
                                .map_err(|_| PiError::InvalidField)?,
                            ),
                            name: PrivateText::new("bash"),
                            status: if exit != 0
                                || message.get("cancelled").and_then(Value::as_bool) == Some(true)
                            {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Succeeded
                            },
                            arguments: Some(PrivateText::new(arguments.to_string())),
                            result: Some(output),
                        });
                    }
                }
                _ => return Err(PiError::UnsupportedRecord),
            }
        }
        "compaction" => {
            event.kind = EventKind::Compaction;
            event.text = clean_text(Role::System, field(&entry.record, "summary")?);
            event_id(field(&entry.record, "firstKeptEntryId")?)?;
        }
        "branch_summary" => {
            event.text = clean_text(Role::System, field(&entry.record, "summary")?);
        }
        "model_change" | "thinking_level_change" | "label" | "session_info" => {}
        "custom" => {
            field(&entry.record, "customType")?;
        }
        _ => return Err(PiError::UnsupportedRecord),
    }
    let mut events = vec![event];
    for call in calls {
        let mut part = events[0].clone();
        part.kind = EventKind::ToolInvocation;
        part.text = PrivateText::default();
        part.tool = Some(call);
        events.push(part);
    }
    let count = events.len();
    let mut parent = entry.parent.clone();
    for (position, event) in events.iter_mut().enumerate() {
        event.parent_id = parent;
        // The final fragment retains the native ID, so children still point
        // to the exact native parent. Earlier fragments get domain-separated
        // local IDs; duplicate validation also detects source-ID collisions.
        let id = if position + 1 == count {
            entry.id.clone()
        } else {
            let mut hash = blake3::Hasher::new();
            hash.update(b"sr.pi-rust.jsonl-v3.fragment.v1\0");
            hash.update(entry.id.as_str().as_bytes());
            hash.update(&(position as u64).to_le_bytes());
            event_id(&format!("pi-part-{}", hash.finalize().to_hex()))?
        };
        event.event_id = Some(id.clone());
        parent = Some(id);
    }
    Ok(ExpandedEntry {
        events,
        skill_selection,
        attachments_omitted: omitted,
        essential_attachment_missing: essential,
    })
}

/// Pi's pinned `/skill:name` expansion wraps a file body in the persisted user
/// message. Its body is resource content, not additional user directives. Keep
/// only the selected name and the user's trailing arguments in authoritative
/// prose; its exact target stays local and is never opened here.
fn project_skill_expansion(
    text: &str,
    event_id: &EventId,
) -> Result<Option<(String, PiSkillSelection)>, PiError> {
    const PREFIX: &str = "<skill name=\"";
    if !text.starts_with(PREFIX) {
        return Ok(None);
    }
    let (header, content) = text.split_once('\n').ok_or(PiError::InvalidField)?;
    let fields = header
        .strip_prefix(PREFIX)
        .and_then(|header| header.strip_suffix("\">"))
        .ok_or(PiError::InvalidField)?;
    let (name, path) = fields
        .split_once("\" location=\"")
        .ok_or(PiError::InvalidField)?;
    if name.len() > crate::identity::MAX_ID_BYTES || path.len() > crate::privacy::MAX_ROOT_BYTES {
        return Err(PiError::LimitExceeded);
    }
    InvocationName::new(name).map_err(|_| PiError::InvalidField)?;
    if name.contains('"')
        || !path.starts_with('/')
        || !path.ends_with("/SKILL.md")
        || path.chars().any(|ch| ch.is_control() || ch == '"')
        || path
            .split('/')
            .skip(1)
            .any(|component| component.is_empty() || matches!(component, "." | ".."))
    {
        return Err(PiError::InvalidField);
    }
    let parent = Path::new(path)
        .parent()
        .and_then(Path::to_str)
        .ok_or(PiError::InvalidField)?;
    let prefix = format!("References are relative to {parent}.\n\n");
    let body = content.strip_prefix(&prefix).ok_or(PiError::InvalidField)?;
    // The upstream wrapper does not escape its file body or arguments. More
    // than one close marker cannot establish which text was authored after the
    // expansion. Reject it instead of promoting embedded body text to authority.
    if body.match_indices("</skill>").count() != 1 {
        return Err(PiError::InvalidField);
    }
    let (_, trailing) = body.split_once("\n</skill>").ok_or(PiError::InvalidField)?;
    let arguments = if trailing.is_empty() {
        ""
    } else {
        trailing
            .strip_prefix("\n\n")
            .filter(|arguments| !arguments.is_empty())
            .ok_or(PiError::InvalidField)?
    };
    let mut projected = format!(
        "Selected skill: {}",
        serde_json::to_string(name).expect("string encoding")
    );
    if !arguments.is_empty() {
        projected.push_str("\n\n");
        projected.push_str(arguments);
    }
    Ok(Some((
        projected,
        PiSkillSelection {
            event_id: event_id.clone(),
            name: PrivateText::new(name),
            path: LocalPath::new(Path::new(path).to_owned()),
        },
    )))
}

fn content_blocks(content: &Value, role: Role) -> Result<(String, bool, Vec<ToolEvent>), PiError> {
    if let Some(text) = content.as_str() {
        return if role == Role::User {
            Ok((text.to_owned(), false, Vec::new()))
        } else {
            Err(PiError::InvalidField)
        };
    }
    let blocks = content.as_array().ok_or(PiError::InvalidField)?;
    let mut text = Vec::new();
    let mut media = false;
    let mut calls = Vec::new();
    for block in blocks {
        match field(block, "type")? {
            "text" => {
                text.push(field(block, "text")?);
            }
            "thinking" | "redacted_thinking" => {}
            "image" | "media" => {
                media = true;
            }
            "toolCall" if role == Role::Assistant => {
                let arguments = block
                    .get("arguments")
                    .filter(|value| value.is_object())
                    .ok_or(PiError::InvalidField)?;
                let name = field(block, "name")?;
                if name.trim().is_empty() {
                    return Err(PiError::InvalidField);
                }
                calls.push(ToolEvent {
                    call_id: Some(
                        ToolCallId::new(field(block, "id")?).map_err(|_| PiError::InvalidField)?,
                    ),
                    name: PrivateText::new(name),
                    status: ToolStatus::Attempted,
                    arguments: Some(PrivateText::new(arguments.to_string())),
                    result: None,
                });
            }
            _ => return Err(PiError::UnsupportedRecord),
        }
    }
    Ok((text.join("\n"), media, calls))
}
