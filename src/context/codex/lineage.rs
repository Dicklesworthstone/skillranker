//! Manual reconstruction of a paginated same-thread revert. The operator
//! supplies every path. A header supplies only an expected physical rollout
//! ID and an exclusive position in that already-authorized file.
use super::*;
use crate::context::freshness::SourceVersion;

pub const MAX_HISTORY_BASES: usize = 32;

pub fn snapshot_codex_with_bases(
    invocation: &ProcessInvocation,
    cx: &Cx,
    path: &Path,
    expected_workspace: &Path,
    kind: CursorKind,
    bases: &[PathBuf],
) -> Result<CodexSnapshot, CodexError> {
    if bases.is_empty() {
        return snapshot_codex(invocation, cx, path, expected_workspace, kind);
    }
    if bases.len() > MAX_HISTORY_BASES {
        return Err(CodexError::LimitExceeded);
    }
    let path = path.to_owned();
    let workspace = expected_workspace.to_owned();
    let bases = bases.to_owned();
    let clock = invocation.clock();
    let work = cx.clone();
    run_blocking_leaf(
        invocation,
        cx,
        BlockingLeafKind::Filesystem,
        false,
        move || {
            read_lineage(&path, &workspace, kind, &bases, || {
                if work.is_cancel_requested() {
                    return Err(CodexError::Cancelled);
                }
                clock.admit_new_work().map(|_| ()).map_err(CodexError::from)
            })
        },
    )?
    .value
}

/// HistoryPosition.thread_id names a physical rollout. SessionMeta.id alone
/// cannot distinguish two incarnations of one thread after a revert.
struct Boundary {
    rollout: String,
    bytes: u64,
    ordinal: u64,
}

fn uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}

fn rollout_ids(path: &Path) -> Result<(&str, &str), CodexError> {
    let stem = path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("rollout-"))
        .and_then(|s| s.strip_suffix(".jsonl"))
        .ok_or(CodexError::InvalidIdentity)?;
    let stamp = stem
        .get(..19)
        .filter(|s| s.is_ascii())
        .ok_or(CodexError::InvalidIdentity)?;
    if stamp.as_bytes()[13] != b'-' || stamp.as_bytes()[16] != b'-' {
        return Err(CodexError::InvalidIdentity);
    }
    let utc = format!("{}:{}:{}Z", &stamp[..13], &stamp[14..16], &stamp[17..]);
    time::OffsetDateTime::parse(&utc, &time::format_description::well_known::Rfc3339)
        .map_err(|_| CodexError::InvalidIdentity)?;
    let ids = stem[19..]
        .strip_prefix('-')
        .ok_or(CodexError::InvalidIdentity)?;
    let (thread, rollout) = ids.split_once('_').unwrap_or((ids, ids));
    if !uuid(thread) || !uuid(rollout) {
        return Err(CodexError::InvalidIdentity);
    }
    Ok((thread, rollout))
}

fn base_position(meta: &Value) -> Result<Option<Boundary>, CodexError> {
    let Some(raw) = meta.get("history_base").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let rollout = text(raw, "thread_id")?;
    if !uuid(rollout) {
        return Err(CodexError::InvalidIdentity);
    }
    Ok(Some(Boundary {
        rollout: rollout.to_owned(),
        bytes: raw["end_byte_offset"]
            .as_u64()
            .ok_or(CodexError::InvalidField)?,
        ordinal: raw["end_ordinal_exclusive"]
            .as_u64()
            .ok_or(CodexError::InvalidField)?,
    }))
}

struct Segment {
    records: Vec<Record>,
    parent: Option<Boundary>,
    version: SourceVersion,
    identity: FileIdentity,
    complete_end: u64,
    incomplete: bool,
    /// Immutable prefix bytes for a predecessor, only the header for the leaf.
    branch_digest: blake3::Hash,
}

#[allow(clippy::too_many_arguments)]
fn read_segment(
    path: &Path,
    workspace: &Path,
    thread: &str,
    physical: &str,
    cutoff: Option<&Boundary>,
    bytes_left: &mut u64,
    records_left: &mut usize,
    check: &impl Fn() -> Result<(), CodexError>,
) -> Result<Segment, CodexError> {
    let (mut file, identity, opened) = open_rollout(path)?;
    let length = cutoff.map_or(opened.len(), |end| end.bytes);
    if length > opened.len() {
        return Err(CodexError::IncompleteHistory);
    }
    *bytes_left = bytes_left
        .checked_sub(length)
        .ok_or(CodexError::LimitExceeded)?;
    let mut bytes = vec![0; length as usize];
    file.read_exact(&mut bytes).map_err(|_| CodexError::Io)?;
    let after = file.metadata().map_err(|_| CodexError::Io)?;
    if after.len() != opened.len()
        || after.mtime() != opened.mtime()
        || after.mtime_nsec() != opened.mtime_nsec()
        || after.ctime() != opened.ctime()
        || after.ctime_nsec() != opened.ctime_nsec()
    {
        return Err(CodexError::Io);
    }
    let complete = complete_prefix_len(&bytes);
    let incomplete = complete != bytes.len();
    if complete == 0 || (cutoff.is_some() && incomplete) {
        return Err(CodexError::IncompleteHistory);
    }
    let mut lines = bytes[..complete].split_inclusive(|b| *b == b'\n');
    let header_line = lines.next().ok_or(CodexError::IncompleteHistory)?;
    let decode = |line: &[u8]| decode_record(&line[..line.len() - 1]);
    let header = decode(header_line)?;
    let (session, _, mode) = root_metadata(&header, workspace)?;
    if session.as_str() != thread || mode != "paginated" {
        return Err(CodexError::InvalidIdentity);
    }
    let parent = base_position(&header["payload"])?;
    if parent.is_some() && physical == thread {
        return Err(CodexError::InvalidIdentity);
    }
    // The replacement header itself occupies the first ordinal after the
    // inherited prefix. Every subsequent line advances exactly once.
    let first = parent.as_ref().map_or(0, |end| end.ordinal);
    if header["ordinal"].as_u64() != Some(first) {
        return Err(CodexError::InvalidIdentity);
    }
    let mut next = first.checked_add(1).ok_or(CodexError::InvalidIdentity)?;
    *records_left = records_left
        .checked_sub(1)
        .ok_or(CodexError::LimitExceeded)?;
    let mut records = Vec::new();
    for line in lines {
        check()?;
        *records_left = records_left
            .checked_sub(1)
            .ok_or(CodexError::LimitExceeded)?;
        let body = &line[..line.len() - 1];
        let value = decode_record(body)?;
        if value["ordinal"].as_u64() != Some(next) {
            return Err(CodexError::InvalidIdentity);
        }
        validate_paginated_record(&value, workspace)?;
        records.push(Record {
            offset: next,
            id: record_id(thread, next, body)?,
            timestamp: timestamp(&value)?,
            value,
        });
        next = next.checked_add(1).ok_or(CodexError::InvalidIdentity)?;
    }
    if cutoff.is_some_and(|end| end.ordinal != next) {
        return Err(CodexError::InvalidIdentity);
    }
    let ranges = [(0, bytes.as_slice())];
    let (version, branch_digest) = if cutoff.is_some() {
        (
            SourceVersion::captured_prefix(identity, &ranges),
            blake3::hash(&bytes),
        )
    } else {
        (
            SourceVersion::captured(identity, &ranges),
            blake3::hash(header_line),
        )
    };
    Ok(Segment {
        records,
        parent,
        version,
        identity,
        complete_end: complete as u64,
        incomplete,
        branch_digest,
    })
}

fn read_lineage(
    path: &Path,
    workspace: &Path,
    kind: CursorKind,
    bases: &[PathBuf],
    check: impl Fn() -> Result<(), CodexError>,
) -> Result<CodexSnapshot, CodexError> {
    let (thread, _) = rollout_ids(path)?;
    let mut segments = Vec::with_capacity(1 + bases.len());
    let mut cutoff: Option<Boundary> = None;
    let mut bytes_left = kind.byte_cap();
    let mut records_left = kind.record_cap();
    let mut physical_ids = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut seed = blake3::Hasher::new_derive_key("skillranker.codex.revert-lineage.v1");
    for (i, selected) in std::iter::once(path)
        .chain(bases.iter().map(PathBuf::as_path))
        .enumerate()
    {
        check()?;
        let (owner, physical) = rollout_ids(selected)?;
        if owner != thread
            || !physical_ids.insert(physical)
            || (i > 0 && cutoff.as_ref().is_none_or(|end| end.rollout != physical))
        {
            return Err(CodexError::InvalidIdentity);
        }
        let mut segment = read_segment(
            selected,
            workspace,
            thread,
            physical,
            cutoff.as_ref(),
            &mut bytes_left,
            &mut records_left,
            &check,
        )?;
        if !files.insert((segment.identity.dev, segment.identity.ino)) {
            return Err(CodexError::InvalidIdentity);
        }
        seed.update(physical.as_bytes());
        seed.update(segment.branch_digest.as_bytes());
        cutoff = segment.parent.take();
        segments.push(segment);
    }
    if cutoff.is_some() {
        return Err(CodexError::IncompleteHistory);
    }
    let leaf = &segments[0];
    let identity = leaf.identity;
    let version = leaf.version.clone();
    let end = leaf.complete_end;
    let incomplete = leaf.incomplete;
    let base_versions = bases
        .iter()
        .cloned()
        .zip(segments.iter().skip(1).map(|s| s.version.clone()))
        .collect();
    let records = segments.into_iter().rev().flat_map(|s| s.records).collect();
    let session = SessionId::new(thread).map_err(|_| CodexError::InvalidIdentity)?;
    let mut snapshot = project_paginated(
        seed.finalize().as_bytes(),
        records,
        kind,
        &session,
        workspace.to_str().ok_or(CodexError::WorkspaceMismatch)?,
        end,
        false,
        incomplete,
    )?;
    snapshot.source_version = Some(version);
    snapshot.base_versions = base_versions;
    snapshot.cursor.identity = identity;
    check()?;
    Ok(snapshot)
}
