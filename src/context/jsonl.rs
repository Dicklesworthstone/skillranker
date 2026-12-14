//! Bounded native JSONL snapshots and cursor generations.
//!
//! Snapshot file length, process complete records, and defer an incomplete
//! final line. Replacement, truncation, and a changed parser version rebuild
//! bounded state instead of continuing from an invalid offset. The transcript
//! file is never rewritten.
//!
//! Ranking tails and observation deltas use distinct cursors and caps. Neither
//! cursor advances across unprocessed bytes. Branch resolution is a later
//! boundary.

use crate::adapter::{AdapterError, decode_json};
use crate::blocking::{BlockingLeafKind, run_blocking_leaf};
use crate::context::{EventKind, NormalizedEvent, PrivateText, Role, ToolEvent, ToolStatus};
use crate::identity::{AgentId, BranchId, EventId, IdentityError, SessionId, ToolCallId, TurnId};
use crate::limits::{
    NATIVE_TRANSCRIPT_TAIL_BYTES, NATIVE_TRANSCRIPT_TAIL_RECORDS, OBSERVATION_DELTA_BYTES,
    ONE_TRANSCRIPT_RECORD_BYTES,
};
use crate::runtime::{ProcessInvocation, RuntimeError};
use asupersync::Cx;
use nix::errno::Errno;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, SFlag, fstat};
use serde_json::Value;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

// Identity validation and attribution changed: rebuild prior cursor state.
pub const PARSER_VERSION: u32 = 6;

/// Physical records and their logical expansion share a fixed event budget.
/// A single record is never partially admitted or split across cursor commits.
pub(crate) const MAX_NATIVE_PROJECTED_EVENTS: usize = NATIVE_TRANSCRIPT_TAIL_RECORDS.max();

/// How far an observation read rewinds behind its own watermark.
///
/// A pass that sees a tool invocation without its result records an attempted load, which is
/// the correct reading of that evidence. The result usually lands in the next records, so a
/// read that began exactly at the watermark would never see the invocation again and the
/// attempt could never be completed — the load would stay `attempted` for good, and adoption
/// would read low for precisely the skills an agent used. Rewinding a bounded window lets the
/// pair be re-read together; the observation write is idempotent on `source_event_key`, so
/// re-reading costs nothing but the parse.
///
/// This window IS the pending state: nothing is retained between passes, so the bound is also
/// the expiry. The overlap retains at most half the physical and logical record budgets,
/// except that its final physical record is always kept for exact watermark proof. A pair
/// outside either overlap bound is not re-paired and its row stays
/// `attempted`, which undercounts rather than invents. One transcript record is bounded at
/// 256 KiB, so this holds several maximal records, and it is charged against the same
/// OBSERVATION_DELTA_BYTES budget as the new bytes.
pub const OBSERVATION_REPAIR_OVERLAP_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorKind {
    Ranking,
    Observation,
}

impl CursorKind {
    pub fn byte_cap(self) -> u64 {
        match self {
            Self::Ranking => NATIVE_TRANSCRIPT_TAIL_BYTES.max() as u64,
            Self::Observation => OBSERVATION_DELTA_BYTES.max() as u64,
        }
    }

    pub fn record_cap(self) -> usize {
        NATIVE_TRANSCRIPT_TAIL_RECORDS.max()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
}

impl FileIdentity {
    pub const fn new(dev: u64, ino: u64) -> Self {
        Self { dev, ino }
    }

    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JsonlCursor {
    pub kind: CursorKind,
    pub identity: FileIdentity,
    pub generation: u64,
    pub byte_offset: u64,
    pub last_event_id: Option<EventId>,
    pub parser_version: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipKind {
    Oversize,
    Corrupt,
    DuplicateKey,
    /// Valid JSON whose declared record type is not a conversation event this
    /// reader models: harness-internal records such as attachments, queue
    /// operations, titles, or mode markers. Expected on real transcripts and
    /// not evidence of corruption or missing conversation content.
    Unmodeled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SkippedRecord {
    pub byte_offset: u64,
    pub kind: SkipKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JsonlSnapshot {
    pub cursor: JsonlCursor,
    /// Publication witness from the same bounded descriptor read.
    pub source_version: Option<super::freshness::SourceVersion>,
    pub events: Vec<NormalizedEvent>,
    pub incomplete_tail: bool,
    pub truncated_history: bool,
    pub missing_tool_counterpart: bool,
    pub unread_backlog: bool,
    pub rebuilt: bool,
    pub skipped: Vec<SkippedRecord>,
    /// Bounded source metadata in physical record order. Native selection uses
    /// this beside the normalized events; provider payloads never serialize it.
    pub native_records: Vec<NativeRecordMetadata>,
}

/// Local provenance that is lost by ordinary content normalization. The event
/// range refers only to this snapshot's events; a placeholder keeps an opaque
/// native record's parent link without reading its content into the context.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeRecordMetadata {
    /// Complete physical-record watermark; never an internal fragment identity.
    pub source_record_id: Option<EventId>,
    pub byte_end: u64,
    pub event_index: Option<usize>,
    /// Number of consecutive logical events beginning at event_index.
    pub event_count: usize,
    /// The final empty system event is a proven physical-record carrier.
    pub carrier: bool,
    pub placeholder: Option<NormalizedEvent>,
    pub session_id: Option<SessionId>,
    pub workspace: Option<String>,
    pub sidechain: bool,
    pub response_id: Option<String>,
    pub parent_declared: bool,
    pub attachments_omitted: bool,
    pub content_omitted: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JsonlError {
    UnsafePath,
    Io,
    Deadline,
    Cancelled,
    ProjectionLimit,
}

impl std::fmt::Display for JsonlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::UnsafePath => "transcript path is not a regular file",
            Self::Io => "transcript could not be read",
            Self::Deadline => "transcript read reached the cleanup reserve",
            Self::Cancelled => "transcript read cancelled",
            Self::ProjectionLimit => "one transcript record exceeds the logical event limit",
        })
    }
}

impl std::error::Error for JsonlError {}

impl From<RuntimeError> for JsonlError {
    fn from(err: RuntimeError) -> Self {
        match err {
            RuntimeError::Cancelled | RuntimeError::LateResultSuppressed => Self::Cancelled,
            RuntimeError::Deadline(_) | RuntimeError::StdinTimeout => Self::Deadline,
            _ => Self::Io,
        }
    }
}

/// Snapshot `path` at its current length and read complete records only.
pub fn snapshot_jsonl(
    invocation: &ProcessInvocation,
    cx: &Cx,
    path: &Path,
    previous: Option<&JsonlCursor>,
    kind: CursorKind,
) -> Result<JsonlSnapshot, JsonlError> {
    let path = path.to_path_buf();
    let previous = previous.cloned();
    let outcome = run_blocking_leaf(
        invocation,
        cx,
        BlockingLeafKind::Filesystem,
        false,
        move || read_snapshot(&path, previous.as_ref(), kind),
    )?;
    outcome.value
}

fn read_snapshot(
    path: &Path,
    previous: Option<&JsonlCursor>,
    kind: CursorKind,
) -> Result<JsonlSnapshot, JsonlError> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(JsonlError::UnsafePath);
    }
    let link_meta = fs::symlink_metadata(path).map_err(|_| JsonlError::Io)?;
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        return Err(JsonlError::UnsafePath);
    }
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let fd = match open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ELOOP | Errno::EMLINK) => return Err(JsonlError::UnsafePath),
        Err(Errno::ENOENT | Errno::EACCES | Errno::EPERM) => return Err(JsonlError::Io),
        Err(_) => return Err(JsonlError::Io),
    };
    let stat = fstat(&fd).map_err(|_| JsonlError::Io)?;
    let bits = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
    if bits != SFlag::S_IFREG {
        return Err(JsonlError::UnsafePath);
    }
    if link_meta.dev() != stat.st_dev as u64 || link_meta.ino() != stat.st_ino as u64 {
        return Err(JsonlError::UnsafePath);
    }
    let identity = FileIdentity {
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
    };
    let snapshot_len = stat.st_size as u64;
    let cap = kind.byte_cap();
    let mut file = File::from(fd);

    let (start, rebuilt, align_to_record) = match previous {
        Some(cursor)
            if cursor.parser_version == PARSER_VERSION
                && cursor.identity == identity
                && cursor.kind == kind
                && snapshot_len >= cursor.byte_offset =>
        {
            match kind {
                // An observation read resumes at its watermark, minus a bounded rewind so a
                // tool invocation recorded by an earlier pass can be re-paired with a result
                // that has only just arrived (sr-jgez, and the mechanism sr-an94's upgrade
                // depends on). Starting mid-file means the first partial record is skipped,
                // which is what align_to_record does.
                CursorKind::Observation => {
                    let start = cursor
                        .byte_offset
                        .saturating_sub(OBSERVATION_REPAIR_OVERLAP_BYTES);
                    (start, false, start > 0)
                }
                CursorKind::Ranking => (cursor.byte_offset, false, false),
            }
        }
        previous => {
            let rebuilt = previous.is_some();
            match kind {
                CursorKind::Ranking => {
                    let start = snapshot_len.saturating_sub(snapshot_len.min(cap));
                    (start, rebuilt, start > 0)
                }
                CursorKind::Observation => (0, rebuilt, false),
            }
        }
    };

    let snapshot = read_window(
        &mut file,
        ReadWindow {
            identity,
            kind,
            snapshot_len,
            cap,
            start,
            align_to_record,
            generation: generation_after(previous, rebuilt),
            last_event_id: if rebuilt {
                None
            } else {
                previous.and_then(|c| c.last_event_id.clone())
            },
            rebuilt: rebuilt && previous.is_some(),
        },
        previous
            .filter(|cursor| !rebuilt && cursor.last_event_id.is_some())
            .map(|cursor| cursor.byte_offset),
    )?;

    // A resumed observation read has to prove the watermark still describes THIS transcript, and
    // it cannot do that by inode: the ledger persists an offset, a generation and the id of the
    // last complete record, not (dev, ino), so the caller can only supply the identity of the file
    // it just opened. Content is the available proof. The record the watermark names must be
    // inside the projected window -- read_window bounds overlap in logical events as well as
    // physical records, always retaining the last physical record for this proof --
    // and if it is absent the transcript was replaced, rewritten or compacted, so the watermark
    // describes bytes that no longer mean what they meant. Re-read from the beginning rather than
    // trust an offset into a different file, and mark the read rebuilt so the generation advances
    // (sr-jgez).
    if kind == CursorKind::Observation
        && !rebuilt
        && let Some(cursor) = previous
        && let Some(expected) = cursor.last_event_id.as_ref()
        && !snapshot.native_records.iter().any(|record| {
            record.source_record_id.as_ref() == Some(expected)
                && record.byte_end == cursor.byte_offset
        })
    {
        return read_window(
            &mut file,
            ReadWindow {
                identity,
                kind,
                snapshot_len,
                cap,
                start: 0,
                align_to_record: false,
                generation: cursor.generation.saturating_add(1).max(1),
                last_event_id: None,
                rebuilt: true,
            },
            None,
        );
    }

    // The rewind must never cost forward progress. A window is bounded by records as well as by
    // bytes, so on a transcript of very small records the rewind can swallow the whole record
    // budget re-reading history and end at or before the watermark it started from — and then every
    // pass reads the same records for ever, which is the exact defect this resume exists to fix.
    // When that happens, re-read from the watermark itself with no rewind: the repair window is
    // worth having only while it is free, and progress is not negotiable.
    // Note the absence of a `start > 0` condition, which the first version of this guard had and
    // which made it useless in the very case it was written for: when the rewind saturates at the
    // beginning of the file, `start` IS zero, and that is precisely when the whole record budget
    // goes on history.
    if kind == CursorKind::Observation
        && !rebuilt
        && let Some(cursor) = previous
        && cursor.byte_offset > 0
        && snapshot.cursor.byte_offset <= cursor.byte_offset
    {
        return read_window(
            &mut file,
            ReadWindow {
                identity,
                kind,
                snapshot_len,
                cap,
                start: cursor.byte_offset,
                align_to_record: false,
                generation: generation_after(previous, false),
                last_event_id: cursor.last_event_id.clone(),
                rebuilt: false,
            },
            None,
        );
    }
    Ok(snapshot)
}

/// One bounded read of a window and the parse of what it held.
struct ReadWindow {
    identity: FileIdentity,
    kind: CursorKind,
    snapshot_len: u64,
    cap: u64,
    start: u64,
    align_to_record: bool,
    generation: u64,
    last_event_id: Option<EventId>,
    rebuilt: bool,
}

fn read_window(
    file: &mut File,
    window: ReadWindow,
    overlap_watermark: Option<u64>,
) -> Result<JsonlSnapshot, JsonlError> {
    let available = window.snapshot_len.saturating_sub(window.start);
    let to_read = available.min(window.cap);
    let unread_backlog = available > to_read;
    if to_read > 0 {
        file.seek(SeekFrom::Start(window.start))
            .map_err(|_| JsonlError::Io)?;
    }
    let mut buf = vec![0_u8; to_read as usize];
    file.read_exact(&mut buf).map_err(|_| JsonlError::Io)?;

    // Reserve half of both record budgets for forward progress. A physical
    // record can project to many tool events, so counting newlines alone may
    // exhaust the logical budget before reaching the watermark to verify it.
    // Inspect only bytes already read under the existing cap, retaining the
    // newest whole records and always the final record that proves resumption.
    let mut offset = 0;
    if window.kind == CursorKind::Observation
        && let Some(watermark) = overlap_watermark
    {
        let prefix_len = watermark.saturating_sub(window.start).min(buf.len() as u64) as usize;
        offset = bounded_overlap_start(
            &buf[..prefix_len],
            window.align_to_record,
            window.kind.record_cap() / 2,
        )?;
    }
    let mut snapshot = parse_window(
        &buf[offset..],
        window.start + offset as u64,
        offset == 0 && window.align_to_record,
        WindowContext {
            identity: window.identity,
            kind: window.kind,
            generation: window.generation,
            last_event_id: window.last_event_id,
            truncated_history: window.start > 0 || offset > 0,
            unread_backlog,
            rebuilt: window.rebuilt,
        },
    )?;
    snapshot.source_version = Some(if window.kind == CursorKind::Observation {
        // Observation commits a historical delta, not a claim about the live
        // leaf. Bind every consumed byte through its watermark, while later
        // records (including an already-read backlog) remain for the next pass.
        let consumed = snapshot
            .cursor
            .byte_offset
            .checked_sub(window.start)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .filter(|end| *end <= buf.len())
            .ok_or(JsonlError::Io)?;
        super::freshness::SourceVersion::captured_prefix(
            window.identity,
            &[(window.start, &buf[..consumed])],
        )
    } else {
        super::freshness::SourceVersion::captured(window.identity, &[(window.start, &buf)])
    });
    Ok(snapshot)
}

/// Keep complete source records nearest the watermark. The most recent one
/// may consume over half the event budget; retaining it alone still permits
/// identity verification before the no-progress path resumes without overlap.
fn bounded_overlap_start(
    prefix: &[u8],
    leading_partial: bool,
    record_cap: usize,
) -> Result<usize, JsonlError> {
    if prefix.last() != Some(&b'\n') {
        // A rewritten watermark is not a source boundary. Normal parsing and
        // exact byte-end identity validation will rebuild it without guessing.
        return Ok(0);
    }
    let mut end = prefix.len();
    let mut retained_start = end;
    let mut logical_count = 0usize;
    let mut physical_count = 0usize;
    while end > 0 && physical_count < record_cap {
        let line_end = end - 1;
        let start = prefix[..line_end]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1);
        if start == 0 && leading_partial {
            break;
        }
        let (parsed, metadata) = parse_snapshot_record(&prefix[start..line_end])?;
        let projected = parsed.as_ref().map_or_else(
            |_| {
                usize::from(
                    metadata
                        .as_ref()
                        .is_some_and(|record| record.placeholder.is_some()),
                )
            },
            Vec::len,
        );
        if physical_count > 0 && logical_count + projected > MAX_NATIVE_PROJECTED_EVENTS / 2 {
            break;
        }
        retained_start = start;
        logical_count += projected;
        physical_count += 1;
        end = start;
        if logical_count >= MAX_NATIVE_PROJECTED_EVENTS / 2 {
            break;
        }
    }
    Ok(retained_start)
}

fn generation_after(previous: Option<&JsonlCursor>, rebuilt: bool) -> u64 {
    match previous {
        Some(cursor) if rebuilt => cursor.generation.saturating_add(1).max(1),
        Some(cursor) => cursor.generation.max(1),
        None => 1,
    }
}

struct WindowContext {
    identity: FileIdentity,
    kind: CursorKind,
    generation: u64,
    last_event_id: Option<EventId>,
    truncated_history: bool,
    unread_backlog: bool,
    rebuilt: bool,
}

fn parse_window(
    buf: &[u8],
    start: u64,
    align_to_record: bool,
    context: WindowContext,
) -> Result<JsonlSnapshot, JsonlError> {
    let WindowContext {
        identity,
        kind,
        generation,
        mut last_event_id,
        mut truncated_history,
        unread_backlog,
        rebuilt,
    } = context;
    let record_cap = kind.record_cap();
    let mut offset = 0usize;
    if align_to_record {
        match buf.iter().position(|&b| b == b'\n') {
            Some(i) => offset = i + 1,
            None => {
                return Ok(JsonlSnapshot {
                    source_version: None,
                    cursor: JsonlCursor {
                        kind,
                        identity,
                        generation,
                        byte_offset: start,
                        last_event_id,
                        parser_version: PARSER_VERSION,
                    },
                    events: Vec::new(),
                    incomplete_tail: !buf.is_empty(),
                    truncated_history,
                    missing_tool_counterpart: false,
                    unread_backlog,
                    rebuilt,
                    skipped: Vec::new(),
                    native_records: Vec::new(),
                });
            }
        }
    }

    // First bound physical parsing work. Logical expansion below keeps complete
    // record groups, so a tool-rich old record cannot displace the newest turn.
    if kind == CursorKind::Ranking {
        if let Some((index, _)) = buf[offset..]
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(record_cap)
        {
            offset += index + 1;
            truncated_history = true;
        }
    }

    let mut retained = VecDeque::new();
    let mut logical_count = 0usize;
    let mut physical_count = 0usize;
    let mut complete_end = start + offset as u64;
    let mut hit_record_cap = false;
    while offset < buf.len() {
        let rest = &buf[offset..];
        let Some(nl) = rest.iter().position(|&b| b == b'\n') else {
            break;
        };
        if physical_count >= record_cap {
            hit_record_cap = true;
            break;
        }
        let line = &rest[..nl];
        let record_offset = start + offset as u64;
        let (parsed, mut metadata) = parse_snapshot_record(line)?;
        if let Some(record) = metadata.as_mut() {
            record.byte_end = record_offset + nl as u64 + 1;
            record.source_record_id = parsed
                .as_ref()
                .ok()
                .and_then(|events| events.last())
                .or(record.placeholder.as_ref())
                .and_then(|event| event.event_id.clone())
                .or_else(|| Some(source_record_watermark(record_offset, line)));
        }
        let projected = parsed.as_ref().map_or_else(
            |_| {
                usize::from(
                    metadata
                        .as_ref()
                        .is_some_and(|record| record.placeholder.is_some()),
                )
            },
            Vec::len,
        );
        if kind == CursorKind::Observation
            && logical_count + projected > MAX_NATIVE_PROJECTED_EVENTS
        {
            // Re-read this entire record on the next forward cursor pass.
            // No fragment, observation or byte watermark is committed here.
            hit_record_cap = true;
            break;
        }
        while kind == CursorKind::Ranking && logical_count + projected > MAX_NATIVE_PROJECTED_EVENTS
        {
            let Some((_, _, _, prior_count)) = retained.pop_front() else {
                return Err(JsonlError::ProjectionLimit);
            };
            logical_count -= prior_count;
            truncated_history = true;
        }
        retained.push_back((record_offset, parsed, metadata, projected));
        logical_count += projected;
        physical_count += 1;
        offset += nl + 1;
        complete_end = start + offset as u64;
    }

    let mut events = Vec::with_capacity(logical_count);
    let mut skipped = Vec::new();
    let mut native_records = Vec::with_capacity(retained.len());
    let mut invocations = std::collections::BTreeSet::new();
    let mut results = Vec::new();
    for (record_offset, parsed, mut metadata, _) in retained {
        match parsed {
            Ok(projected) => {
                if let Some(record) = metadata.as_mut() {
                    record.event_index = Some(events.len());
                    record.event_count = projected.len();
                }
                for event in projected {
                    if let Some(tool) = event.tool.as_ref()
                        && let Some(id) = tool.call_id.as_ref()
                    {
                        match event.kind {
                            EventKind::ToolInvocation => {
                                invocations.insert(id.as_str().to_owned());
                            }
                            EventKind::ToolResult => results.push(id.as_str().to_owned()),
                            _ => {}
                        }
                    }
                    events.push(event);
                }
            }
            Err(kind) => {
                skipped.push(SkippedRecord {
                    byte_offset: record_offset,
                    kind,
                });
            }
        }
        if let Some(record) = metadata {
            // Source-only records can advance a watermark without inventing
            // conversation content. Byte-end identity verifies exact resumption.
            if let Some(id) = record.source_record_id.clone() {
                last_event_id = Some(id);
            }
            native_records.push(record);
        }
    }
    let incomplete_tail = offset < buf.len() && !hit_record_cap;
    let missing_tool_counterpart = results.iter().any(|id| !invocations.contains(id.as_str()));
    Ok(JsonlSnapshot {
        source_version: None,
        cursor: JsonlCursor {
            kind,
            identity,
            generation,
            byte_offset: complete_end,
            last_event_id,
            parser_version: PARSER_VERSION,
        },
        events,
        incomplete_tail,
        truncated_history,
        missing_tool_counterpart,
        unread_backlog: unread_backlog || hit_record_cap,
        rebuilt,
        skipped,
        native_records,
    })
}

fn source_record_watermark(offset: u64, bytes: &[u8]) -> EventId {
    let mut hash = blake3::Hasher::new();
    hash.update(b"skillranker.claude-record-watermark.v1\0");
    hash.update(&offset.to_le_bytes());
    hash.update(blake3::hash(bytes).as_bytes());
    EventId::new(format!("claude-watermark-{}", hash.finalize().to_hex()))
        .expect("bounded derived record watermark")
}

pub(crate) fn parse_snapshot_record(
    line: &[u8],
) -> Result<
    (
        Result<Vec<NormalizedEvent>, SkipKind>,
        Option<NativeRecordMetadata>,
    ),
    JsonlError,
> {
    if line.len() > ONE_TRANSCRIPT_RECORD_BYTES.max() {
        return Ok(match opaque_metadata(line) {
            Some(metadata) => (Err(SkipKind::Oversize), Some(metadata)),
            None => (Err(SkipKind::Corrupt), None),
        });
    }
    let value = match decode_json(line, ONE_TRANSCRIPT_RECORD_BYTES.max()) {
        Ok(value) => value,
        Err(AdapterError::DuplicateKey) => return Ok((Err(SkipKind::DuplicateKey), None)),
        Err(_) => return Ok((Err(SkipKind::Corrupt), None)),
    };
    let Some(mut metadata) = native_metadata(&value) else {
        return Ok((Err(SkipKind::Corrupt), None));
    };
    if is_unmodeled_record(&value) {
        let Some(object) = value.as_object() else {
            return Ok((Err(SkipKind::Corrupt), None));
        };
        let Some(event_id) = native_identity(object, &["event_id", "uuid"], EventId::new) else {
            return Ok((Err(SkipKind::Corrupt), None));
        };
        let Some(parent_id) = native_identity(object, &["parent_id", "parentUuid"], EventId::new)
        else {
            return Ok((Err(SkipKind::Corrupt), None));
        };
        if let Some(event_id) = event_id {
            metadata.placeholder = Some(native_placeholder(event_id, parent_id, Role::System));
        }
        return Ok((Err(SkipKind::Unmodeled), Some(metadata)));
    }
    match project_native_events(&value) {
        Ok(projected) => {
            metadata.carrier = projected.carrier;
            Ok((Ok(projected.events), Some(metadata)))
        }
        Err(NativeProjectionError::InvalidRecord) => Ok((Err(SkipKind::Corrupt), Some(metadata))),
        Err(NativeProjectionError::EventLimit) => Err(JsonlError::ProjectionLimit),
    }
}

pub(crate) fn native_metadata(value: &Value) -> Option<NativeRecordMetadata> {
    let object = value.as_object()?;
    let session_id = native_identity(object, &["sessionId", "session_id"], SessionId::new)?;
    let workspace = match object.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if bounded_native_text(value, 4096) => Some(value.clone()),
        _ => return None,
    };
    let sidechain = match object.get("isSidechain") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return None,
    };
    let response_id = if object.get("type").and_then(Value::as_str) == Some("assistant") {
        match value.pointer("/message/id") {
            None | Some(Value::Null) => {
                // Group only this physical record when no provider response ID
                // exists. Provider strings and record groups have disjoint
                // namespaces, so an arbitrary message.id cannot impersonate it.
                native_identity(object, &["event_id", "uuid"], EventId::new)?.map(|id| {
                    let identity = serde_json::json!([
                        session_id.as_ref().map(SessionId::as_str),
                        id.as_str()
                    ]);
                    format!(
                        "claude:record:{}",
                        blake3::hash(identity.to_string().as_bytes()).to_hex()
                    )
                })
            }
            Some(Value::String(value)) if bounded_native_text(value, 256) => {
                Some(format!("claude:provider:{value}"))
            }
            _ => return None,
        }
    } else {
        None
    };
    let attachments_omitted = value
        .pointer("/message/content")
        .or_else(|| value.get("content"))
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks.iter().any(|block| {
                matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("image" | "document")
                )
            })
        });
    Some(NativeRecordMetadata {
        source_record_id: None,
        byte_end: 0,
        event_index: None,
        event_count: 0,
        carrier: false,
        placeholder: None,
        session_id,
        workspace,
        sidechain,
        response_id,
        parent_declared: ["parent_id", "parentUuid", "logicalParentUuid"]
            .iter()
            .any(|key| object.contains_key(*key)),
        attachments_omitted,
        content_omitted: false,
    })
}

fn bounded_native_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

#[derive(Default)]
struct Declared<T> {
    present: bool,
    value: Option<T>,
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Declared<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            present: true,
            value: <Option<T> as serde::Deserialize>::deserialize(deserializer)?,
        })
    }
}

#[derive(serde::Deserialize)]
struct OpaqueIdentity {
    #[serde(default)]
    uuid: Declared<String>,
    #[serde(default)]
    event_id: Declared<String>,
    #[serde(default, rename = "parentUuid")]
    parent_uuid: Declared<String>,
    #[serde(default)]
    parent_id: Declared<String>,
    #[serde(default, rename = "logicalParentUuid")]
    logical_parent: Declared<String>,
    #[serde(default, rename = "sessionId")]
    session_camel: Declared<String>,
    #[serde(default)]
    session_id: Declared<String>,
    #[serde(default, rename = "isSidechain")]
    sidechain: Declared<bool>,
    cwd: Option<String>,
    #[serde(rename = "type")]
    native_type: Option<String>,
    subtype: Option<String>,
    role: Option<String>,
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    #[serde(rename = "isCompactSummary")]
    is_compact_summary: Option<bool>,
}

fn merge_declared<T: Eq>(left: Declared<T>, right: Declared<T>) -> Option<Option<T>> {
    if left.present && right.present && left.value != right.value {
        return None;
    }
    Some(left.value.or(right.value))
}

fn opaque_metadata(line: &[u8]) -> Option<NativeRecordMetadata> {
    let identity: OpaqueIdentity = serde_json::from_slice(line).ok()?;
    let event_id = merge_declared(identity.uuid, identity.event_id)?
        .map(EventId::new)
        .transpose()
        .ok()?;
    let parent_declared = identity.parent_uuid.present
        || identity.parent_id.present
        || identity.logical_parent.present;
    let mut parent_id = merge_declared(identity.parent_uuid, identity.parent_id)?
        .map(EventId::new)
        .transpose()
        .ok()?;
    let is_compaction = identity.native_type.as_deref() == Some("compaction")
        || (identity.native_type.as_deref() == Some("system")
            && identity.subtype.as_deref() == Some("compact_boundary"));
    if is_compaction && parent_id.is_none() {
        parent_id = identity
            .logical_parent
            .value
            .map(EventId::new)
            .transpose()
            .ok()?;
    }
    let session_id = merge_declared(identity.session_camel, identity.session_id)?
        .map(SessionId::new)
        .transpose()
        .ok()?;
    let workspace = identity.cwd;
    if workspace
        .as_ref()
        .is_some_and(|cwd| !bounded_native_text(cwd, 4096))
        || (identity.sidechain.present && identity.sidechain.value.is_none())
    {
        return None;
    }
    let submitted_user = (identity.native_type.as_deref() == Some("user")
        || identity.role.as_deref() == Some("user"))
        && identity.is_meta != Some(true)
        && identity.is_compact_summary != Some(true);
    let placeholder = event_id.map(|id| {
        let mut event = native_placeholder(
            id,
            parent_id,
            if submitted_user {
                Role::User
            } else {
                Role::System
            },
        );
        if is_compaction {
            event.kind = EventKind::Compaction;
        }
        event
    });
    Some(NativeRecordMetadata {
        source_record_id: None,
        byte_end: 0,
        event_index: None,
        event_count: 0,
        carrier: false,
        placeholder,
        session_id,
        workspace,
        sidechain: identity.sidechain.value.unwrap_or(false),
        response_id: None,
        parent_declared,
        attachments_omitted: true,
        content_omitted: true,
    })
}

fn native_placeholder(
    event_id: EventId,
    parent_id: Option<EventId>,
    role: Role,
) -> NormalizedEvent {
    NormalizedEvent {
        event_id: Some(event_id),
        parent_id,
        turn_id: None,
        agent_id: None,
        branch_id: None,
        role,
        kind: EventKind::Message,
        timestamp_unix_ms: None,
        text: PrivateText::new(""),
        tool: None,
    }
}

/// Expansion is local source projection, not additional native event authority.
/// The original UUID is always the final event so native children retain the
/// complete physical record. Tools in an expanded record never reuse the UUID
/// that older single-event readers attributed to only one of its blocks.
pub(crate) struct NativeProjection {
    pub events: Vec<NormalizedEvent>,
    pub carrier: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NativeProjectionError {
    InvalidRecord,
    EventLimit,
}

pub(crate) fn project_native_events(
    value: &Value,
) -> Result<NativeProjection, NativeProjectionError> {
    let invalid = NativeProjectionError::InvalidRecord;
    let template = event_from_value(value).ok_or(invalid)?;
    let object = value.as_object().ok_or(invalid)?;
    let blocks = value
        .pointer("/message/content")
        .or_else(|| object.get("content"))
        .and_then(Value::as_array);
    let Some(blocks) = blocks else {
        return Ok(NativeProjection {
            events: vec![template],
            carrier: false,
        });
    };
    if (object.contains_key("role") && object.contains_key("kind"))
        || matches!(template.kind, EventKind::Compaction | EventKind::Resume)
    {
        return Ok(NativeProjection {
            events: vec![template],
            carrier: false,
        });
    }
    let tool_count = blocks
        .iter()
        .filter(|block| {
            matches!(
                block.get("type").and_then(Value::as_str),
                Some("tool_use" | "tool_result")
            )
        })
        .count();
    let has_text = !template.text.as_str().is_empty();
    if tool_count == 0 || (tool_count == 1 && !has_text) {
        return Ok(NativeProjection {
            events: vec![template],
            carrier: false,
        });
    }

    let default_role = map_native_type(string_field(object, &["type"]).unwrap_or("message")).0;
    let role = match value.pointer("/message/role").and_then(Value::as_str) {
        Some("user") => Role::User,
        Some("assistant") => Role::Assistant,
        Some("tool") => Role::Tool,
        Some("system") => Role::System,
        Some(_) => return Err(invalid),
        None => default_role,
    };
    // A real submitted user text remains one authoritative physical message,
    // after its accompanying tool-result context. Other expanded containers
    // finish with an empty carrier, keeping every tool's identity separate.
    let user_tail = role == Role::User && has_text;
    let carrier = !user_tail;
    let count = tool_count + usize::from(has_text) + usize::from(carrier);
    if count > MAX_NATIVE_PROJECTED_EVENTS {
        return Err(NativeProjectionError::EventLimit);
    }
    let mut fragments: Vec<(u64, NormalizedEvent)> = Vec::with_capacity(count);
    let event = |role, kind, text, tool| NormalizedEvent {
        event_id: template.event_id.clone(),
        parent_id: None,
        turn_id: template.turn_id.clone(),
        agent_id: template.agent_id.clone(),
        branch_id: template.branch_id.clone(),
        role,
        kind,
        timestamp_unix_ms: template.timestamp_unix_ms,
        text,
        tool,
    };
    let text_role = if role == Role::User && injected_user_record(object, template.text.as_str()) {
        Role::System
    } else {
        role
    };
    if has_text && !user_tail {
        fragments.push((
            u64::MAX,
            event(text_role, EventKind::Message, template.text.clone(), None),
        ));
    }
    let mut calls = std::collections::BTreeSet::new();
    for (index, block) in blocks.iter().enumerate() {
        let block_type = block.get("type").and_then(Value::as_str).ok_or(invalid)?;
        if !matches!(block_type, "tool_use" | "tool_result") {
            continue;
        }
        let parsed =
            parse_blocks(std::slice::from_ref(block), role, EventKind::Message).ok_or(invalid)?;
        let tool = parsed.tool.ok_or(invalid)?;
        let call = tool.call_id.as_ref().ok_or(invalid)?;
        if !calls.insert(call.clone()) {
            return Err(invalid);
        }
        fragments.push((
            index as u64,
            event(parsed.role, parsed.kind, PrivateText::default(), Some(tool)),
        ));
    }
    if user_tail {
        fragments.push((
            u64::MAX,
            event(text_role, EventKind::Message, template.text.clone(), None),
        ));
    } else {
        fragments.push((
            u64::MAX - 1,
            event(
                Role::System,
                EventKind::Message,
                PrivateText::default(),
                None,
            ),
        ));
    }
    let mut parent = template.parent_id.clone();
    let last = fragments.len() - 1;
    let session =
        native_identity(object, &["sessionId", "session_id"], SessionId::new).ok_or(invalid)?;
    for (position, (block, fragment)) in fragments.iter_mut().enumerate() {
        fragment.event_id = if position == last {
            template.event_id.clone()
        } else {
            fragment_identity(&template, session.as_ref(), *block)?
        };
        fragment.parent_id = parent;
        parent = fragment.event_id.clone();
    }
    Ok(NativeProjection {
        events: fragments.into_iter().map(|(_, event)| event).collect(),
        carrier,
    })
}

fn fragment_identity(
    source: &NormalizedEvent,
    session: Option<&SessionId>,
    block: u64,
) -> Result<Option<EventId>, NativeProjectionError> {
    let Some(id) = source.event_id.as_ref() else {
        // No native UUID means no durable fragment identity. Legacy invocation-
        // local selection can still retain the complete bounded sequence.
        return Ok(None);
    };
    let identity = serde_json::json!([
        "skillranker.claude-content-fragment.v1",
        session.map(SessionId::as_str),
        source.agent_id.as_ref().map(AgentId::as_str),
        source.branch_id.as_ref().map(BranchId::as_str),
        id.as_str(),
        block,
    ]);
    EventId::new(format!(
        "claude-fragment-{}",
        blake3::hash(identity.to_string().as_bytes()).to_hex(),
    ))
    .map(Some)
    .map_err(|_| NativeProjectionError::InvalidRecord)
}

pub fn parse_line(line: &[u8]) -> Result<NormalizedEvent, SkipKind> {
    if line.len() > ONE_TRANSCRIPT_RECORD_BYTES.max() {
        return Err(SkipKind::Oversize);
    }
    if line.is_empty() {
        return Err(SkipKind::Corrupt);
    }
    let value =
        decode_json(line, ONE_TRANSCRIPT_RECORD_BYTES.max()).map_err(|error| match error {
            AdapterError::DuplicateKey => SkipKind::DuplicateKey,
            _ => SkipKind::Corrupt,
        })?;
    if is_unmodeled_record(&value) {
        return Err(SkipKind::Unmodeled);
    }
    event_from_value(&value).ok_or(SkipKind::Corrupt)
}

/// Record types this reader models as conversation events. A record whose
/// declared `type` is anything else is harness-internal metadata, not a
/// malformed event: current Claude transcripts interleave attachment, queue,
/// title, and mode records with conversation records.
const MODELED_NATIVE_TYPES: &[&str] = &[
    "user",
    "assistant",
    "tool_use",
    "tool_invocation",
    "tool_result",
    "compaction",
    "resume",
    "system",
];

fn is_unmodeled_record(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|object| object.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|native_type| !MODELED_NATIVE_TYPES.contains(&native_type))
}
// A timestamp is evidence, never a guess from the file's mtime or collection
// clock. Conflicting representations and invalid metadata leave timing unknown
// while preserving the conversational/tool record.
fn native_timestamp(object: &serde_json::Map<String, Value>) -> Option<i64> {
    let numeric = || {
        object
            .get("timestamp_unix_ms")?
            .as_i64()
            .filter(|ms| *ms >= 0)
    };
    let rfc3339 = || {
        let text = object.get("timestamp")?.as_str()?;
        if text.len() > 64 {
            return None;
        }
        let date =
            time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
                .ok()?;
        let ms = date.unix_timestamp_nanos().div_euclid(1_000_000);
        i64::try_from(ms).ok().filter(|ms| *ms >= 0)
    };
    match (
        object.contains_key("timestamp_unix_ms"),
        object.contains_key("timestamp"),
    ) {
        (true, true) => {
            let ms = numeric()?;
            (rfc3339()? == ms).then_some(ms)
        }
        (true, false) => numeric(),
        (false, true) => rfc3339(),
        (false, false) => None,
    }
}

fn event_from_value(value: &Value) -> Option<NormalizedEvent> {
    let object = value.as_object()?;
    if object.contains_key("role") && object.contains_key("kind") {
        return serde_json::from_value(value.clone()).ok();
    }
    let event_id = native_identity(object, &["event_id", "uuid"], EventId::new)?;
    let parent_id = native_identity(object, &["parent_id", "parentUuid"], EventId::new)?;
    let turn_id = native_identity(object, &["turn_id"], TurnId::new)?;
    let agent_id = native_identity(object, &["agent_id"], AgentId::new)?;
    let branch_id = native_identity(object, &["branch_id"], BranchId::new)?;
    let native_type = string_field(object, &["type"]).unwrap_or("message");
    let (default_role, mut default_kind) = map_native_type(native_type);
    let timestamp_unix_ms = native_timestamp(object);
    // Claude starts the post-compaction chain at a parentless boundary and
    // names the pre-compaction tip only as its logical parent. Linking the
    // two keeps the old tip an ancestor, not a second conversation leaf, and
    // puts the compaction on the lineage so epochs advance.
    let mut parent_id = parent_id;
    if native_type == "system" && string_field(object, &["subtype"]) == Some("compact_boundary") {
        default_kind = EventKind::Compaction;
        if parent_id.is_none() {
            parent_id = native_identity(object, &["logicalParentUuid"], EventId::new)?;
        }
    }

    if matches!(default_kind, EventKind::Compaction | EventKind::Resume) {
        let text = string_field(object, &["text"]).unwrap_or("").to_owned();
        return Some(NormalizedEvent {
            event_id,
            parent_id,
            turn_id,
            agent_id,
            branch_id,
            role: default_role,
            kind: default_kind,
            timestamp_unix_ms,
            text: PrivateText::new(text),
            tool: None,
        });
    }

    let parsed = match parse_native_content(object, default_role, default_kind) {
        Some(parsed) => parsed,
        // System-typed records without message content are harness metadata
        // (turn duration, API status, boundaries): keep an empty system
        // event for structure instead of declaring the transcript corrupt.
        None if native_type == "system"
            && !object.contains_key("message")
            && !object.contains_key("content")
            && !object.contains_key("text") =>
        {
            ParsedContent {
                role: Role::System,
                kind: default_kind,
                text: String::new(),
                tool: None,
            }
        }
        // A user record the user did not submit (an injected attachment,
        // such as a document the agent read) is context, not the request.
        // With nothing usable left it keeps its place in the lineage as an
        // empty system event. A submitted prompt with no usable content
        // stays essential-missing input.
        None if native_type == "user" && injected_by_provenance(object) => ParsedContent {
            role: Role::System,
            kind: default_kind,
            text: String::new(),
            tool: None,
        },
        None => return None,
    };
    // A user message the user did not submit is context, never the request.
    let role = if parsed.role == Role::User
        && parsed.kind == EventKind::Message
        && injected_user_record(object, &parsed.text)
    {
        Role::System
    } else {
        parsed.role
    };
    Some(NormalizedEvent {
        event_id,
        parent_id,
        turn_id,
        agent_id,
        branch_id,
        role,
        kind: parsed.kind,
        timestamp_unix_ms,
        text: PrivateText::new(parsed.text),
        tool: parsed.tool,
    })
}

/// A Claude `user` record that is not a prompt the user submitted:
/// - injected meta content, such as skill bodies, scheduled prompts and
///   caveats;
/// - a compaction summary;
/// - a message whose `promptSource` is `system`, or whose `origin.kind` is
///   not `human` (task notifications, auto-continuations, peers);
/// - an interrupt marker or local command output.
///
/// These are unverified harness conventions, so records without such marks
/// stay user messages, and the text markers apply only to records that carry
/// no submission provenance.
pub(crate) fn injected_user_record(object: &serde_json::Map<String, Value>, text: &str) -> bool {
    if injected_by_provenance(object) {
        return true;
    }
    let origin = object
        .get("origin")
        .and_then(|origin| origin.get("kind"))
        .and_then(Value::as_str);
    let source = object.get("promptSource").and_then(Value::as_str);
    // Explicit submission provenance outranks the text heuristics: a typed
    // prompt may itself quote an interrupt marker or command output.
    if source.is_some() || origin.is_some() {
        return false;
    }
    let text = text.trim_start();
    text.starts_with("[Request interrupted by user")
        || text.starts_with("<local-command-stdout>")
        || text.starts_with("<local-command-stderr>")
}

/// The record's own flags say the user did not submit it; no text heuristic.
fn injected_by_provenance(object: &serde_json::Map<String, Value>) -> bool {
    let flagged = |name: &str| object.get(name).and_then(Value::as_bool) == Some(true);
    let origin = object
        .get("origin")
        .and_then(|origin| origin.get("kind"))
        .and_then(Value::as_str);
    flagged("isMeta")
        || flagged("isCompactSummary")
        || object.get("promptSource").and_then(Value::as_str) == Some("system")
        || origin.is_some_and(|kind| kind != "human")
}

fn map_native_type(native_type: &str) -> (Role, EventKind) {
    match native_type {
        "user" => (Role::User, EventKind::Message),
        "assistant" => (Role::Assistant, EventKind::Message),
        "tool_use" | "tool_invocation" => (Role::Tool, EventKind::ToolInvocation),
        "tool_result" => (Role::Tool, EventKind::ToolResult),
        "compaction" => (Role::System, EventKind::Compaction),
        "resume" => (Role::System, EventKind::Resume),
        "system" => (Role::System, EventKind::Message),
        _ => (Role::System, EventKind::Message),
    }
}

fn string_field<'a>(object: &'a serde_json::Map<String, Value>, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|name| object.get(*name).and_then(Value::as_str))
}

struct ParsedContent {
    role: Role,
    kind: EventKind,
    text: String,
    tool: Option<ToolEvent>,
}

fn parse_native_content(
    object: &serde_json::Map<String, Value>,
    default_role: Role,
    default_kind: EventKind,
) -> Option<ParsedContent> {
    // 1. Dedicated tool invocation or result record (top-level)
    if matches!(
        default_kind,
        EventKind::ToolInvocation | EventKind::ToolResult
    ) {
        let call_id = native_identity(object, &["call_id", "tool_use_id", "id"], ToolCallId::new)?;
        let call_id = call_id?;
        let name = native_tool_name(object)?;
        let text = string_field(object, &["text"]).unwrap_or("").to_owned();
        if default_kind == EventKind::ToolInvocation {
            let name = name?;
            let arguments = if let Some(input) = object.get("input") {
                match input {
                    Value::String(s) => Some(PrivateText::new(s.clone())),
                    other => Some(PrivateText::new(serde_json::to_string(other).ok()?)),
                }
            } else if let Some(args) = object.get("arguments") {
                match args {
                    Value::String(s) => Some(PrivateText::new(s.clone())),
                    other => Some(PrivateText::new(serde_json::to_string(other).ok()?)),
                }
            } else {
                None
            };
            return Some(ParsedContent {
                role: default_role,
                kind: EventKind::ToolInvocation,
                text,
                tool: Some(ToolEvent {
                    call_id: Some(call_id),
                    name: PrivateText::new(name),
                    status: ToolStatus::Attempted,
                    arguments,
                    result: None,
                }),
            });
        } else {
            // ToolResult
            let name = name.unwrap_or("");
            let status = match object.get("is_error").and_then(Value::as_bool) {
                Some(true) => ToolStatus::Failed,
                Some(false) => ToolStatus::Succeeded,
                None => ToolStatus::Unknown,
            };
            let result = if let Some(content) = object.get("content") {
                match content {
                    Value::String(s) => Some(PrivateText::new(s.clone())),
                    other => Some(PrivateText::new(serde_json::to_string(other).ok()?)),
                }
            } else if let Some(res) = object.get("result") {
                match res {
                    Value::String(s) => Some(PrivateText::new(s.clone())),
                    other => Some(PrivateText::new(serde_json::to_string(other).ok()?)),
                }
            } else {
                None
            };
            return Some(ParsedContent {
                role: Role::Tool,
                kind: EventKind::ToolResult,
                text,
                tool: Some(ToolEvent {
                    call_id: Some(call_id),
                    name: PrivateText::new(name),
                    status,
                    arguments: None,
                    result,
                }),
            });
        }
    }

    // 2. Message records (Claude / Anthropic style)
    let (content_val, role_hint) = if let Some(msg) = object.get("message") {
        match msg {
            Value::String(_) => (Some(msg), None),
            Value::Object(m) => {
                let role_hint = match m.get("role") {
                    None => None,
                    Some(value) => Some(match value.as_str()? {
                        "user" => Role::User,
                        "assistant" => Role::Assistant,
                        "system" => Role::System,
                        "tool" => Role::Tool,
                        _ => return None,
                    }),
                };
                if matches!(
                    object.get("type").and_then(Value::as_str),
                    Some("user" | "assistant" | "system")
                ) && role_hint.is_some_and(|role| role != default_role)
                {
                    return None;
                }
                if let Some(c) = m.get("content") {
                    (Some(c), role_hint)
                } else {
                    let t = m.get("text")?;
                    (Some(t), role_hint)
                }
            }
            _ => return None,
        }
    } else if let Some(text) = object.get("text") {
        (Some(text), None)
    } else {
        let content = object.get("content")?;
        (Some(content), None)
    };

    let role = role_hint.unwrap_or(default_role);

    match content_val? {
        Value::String(s) => {
            if s.is_empty() {
                return None;
            }
            Some(ParsedContent {
                role,
                kind: default_kind,
                text: s.clone(),
                tool: None,
            })
        }
        Value::Array(blocks) => parse_blocks(blocks, role, default_kind),
        _ => None,
    }
}

fn parse_blocks(
    blocks: &[Value],
    default_role: Role,
    default_kind: EventKind,
) -> Option<ParsedContent> {
    if blocks.is_empty() {
        return None;
    }
    let mut text_parts = Vec::new();
    let mut tool_event: Option<ToolEvent> = None;
    let mut kind = default_kind;
    let mut role = default_role;

    for block in blocks {
        let block_obj = block.as_object()?;
        let block_type = block_obj.get("type").and_then(Value::as_str)?;
        match block_type {
            "text" | "input_text" | "output_text" => {
                let part = block_obj.get("text").and_then(Value::as_str)?;
                text_parts.push(part.to_owned());
            }
            "tool_use" | "tool_result"
                if !matches!(
                    (default_role, block_type),
                    (Role::Assistant, "tool_use") | (Role::User, "tool_result")
                ) =>
            {
                return None;
            }
            "tool_use" => {
                let name = native_tool_name(block_obj)??;
                let call_id = native_identity(
                    block_obj,
                    &["call_id", "tool_use_id", "id"],
                    ToolCallId::new,
                )??;
                let arguments = if let Some(input) = block_obj.get("input") {
                    match input {
                        Value::String(s) => Some(PrivateText::new(s.clone())),
                        other => Some(PrivateText::new(serde_json::to_string(other).ok()?)),
                    }
                } else if let Some(args) = block_obj.get("arguments") {
                    match args {
                        Value::String(s) => Some(PrivateText::new(s.clone())),
                        other => Some(PrivateText::new(serde_json::to_string(other).ok()?)),
                    }
                } else {
                    None
                };
                tool_event = Some(ToolEvent {
                    call_id: Some(call_id),
                    name: PrivateText::new(name),
                    status: ToolStatus::Attempted,
                    arguments,
                    result: None,
                });
                kind = EventKind::ToolInvocation;
            }
            "tool_result" => {
                let call_id = native_identity(
                    block_obj,
                    &["call_id", "tool_use_id", "id"],
                    ToolCallId::new,
                )??;
                let status = match block_obj.get("is_error").and_then(Value::as_bool) {
                    Some(true) => ToolStatus::Failed,
                    Some(false) => ToolStatus::Succeeded,
                    None => ToolStatus::Unknown,
                };
                let result = if let Some(content) = block_obj.get("content") {
                    match content {
                        Value::String(s) => Some(PrivateText::new(s.clone())),
                        Value::Array(inner_blocks) => {
                            let mut inner_text = Vec::new();
                            for ib in inner_blocks {
                                if let Some(ibo) = ib.as_object()
                                    && let Some(t) = ibo.get("text").and_then(Value::as_str)
                                {
                                    inner_text.push(t);
                                }
                            }
                            Some(PrivateText::new(inner_text.join("\n")))
                        }
                        other => Some(PrivateText::new(serde_json::to_string(other).ok()?)),
                    }
                } else if let Some(res) = block_obj.get("result") {
                    match res {
                        Value::String(s) => Some(PrivateText::new(s.clone())),
                        other => Some(PrivateText::new(serde_json::to_string(other).ok()?)),
                    }
                } else {
                    None
                };
                let name = native_tool_name(block_obj)?.unwrap_or("");
                tool_event = Some(ToolEvent {
                    call_id: Some(call_id),
                    name: PrivateText::new(name),
                    status,
                    arguments: None,
                    result,
                });
                kind = EventKind::ToolResult;
                role = Role::Tool;
            }
            // Reasoning blocks are dropped by policy, never fatal; the field
            // may be absent, empty, or redacted by the harness.
            "thinking" | "redacted_thinking" => {}
            // Media is dropped by policy: an attached image or document (a
            // PDF the agent read) is binary data, not instruction text.
            "image" | "document" => {}
            // A block type this build does not model is harness evolution in
            // context records: the block is dropped and the event survives
            // with the content this build understands. In a USER record the
            // request is authoritative, so unmodelled content stays fatal —
            // it cannot be silently dropped from the user's own instruction.
            _ if default_role != Role::User => {}
            _ => return None,
        }
    }

    if text_parts.is_empty() && tool_event.is_none() {
        // A context record whose content was entirely droppable
        // (reasoning-only, image-only) still carries lineage identity for
        // branch resolution. A user record with no usable content is
        // essential-missing input, not an empty request.
        if role == Role::User {
            return None;
        }
        return Some(ParsedContent {
            role,
            kind,
            text: String::new(),
            tool: None,
        });
    }

    Some(ParsedContent {
        role,
        kind,
        text: text_parts.join("\n"),
        tool: tool_event,
    })
}

/// Only a missing or null native name may inherit the invoked tool's identity.
pub(crate) fn native_tool_name(object: &serde_json::Map<String, Value>) -> Option<Option<&str>> {
    let name = native_text_identity(object, &["name", "tool_name"])?;
    if name.is_some_and(|value| value.trim().is_empty()) {
        return None;
    }
    Some(name)
}

fn native_identity<T>(
    object: &serde_json::Map<String, Value>,
    names: &[&str],
    construct: impl Fn(String) -> Result<T, IdentityError>,
) -> Option<Option<T>> {
    native_text_identity(object, names)?
        .map(|value| construct(value.to_owned()))
        .transpose()
        .ok()
}

/// Outer None rejects malformed/conflicting declarations; inner None is genuine
/// absence. Null is an explicit absence and cannot mask a conflicting alias.
fn native_text_identity<'a>(
    object: &'a serde_json::Map<String, Value>,
    names: &[&str],
) -> Option<Option<&'a str>> {
    let mut declared = None;
    for name in names {
        if let Some(value) = object.get(*name) {
            let parsed = if value.is_null() {
                None
            } else {
                Some(value.as_str()?)
            };
            if declared.is_some_and(|previous| previous != parsed) {
                return None;
            }
            declared = Some(parsed);
        }
    }
    Some(declared.flatten())
}
