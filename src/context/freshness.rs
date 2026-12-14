//! Publication fencing for a selected local context's captured generation.
//!
//! The witness hashes exactly the bounded complete-record bytes the adapter
//! read. It is private, transient state, never provider input or a persisted
//! context hash. Revalidation shares the invocation deadline and reads only
//! those ranges plus at most one bounded appended record. An unfinished tail
//! is not a new event; a completed append, rewrite, or replaced file is.
//! Live normalized files instead bind every consumed byte and the exact file
//! length: JSON objects have no deferred, unfinished-record exception.

use super::jsonl::FileIdentity;
use super::overlay::{OverlayError, PromptEcho, open_transcript};
use crate::blocking::{BlockingLeafKind, run_blocking_leaf};
use crate::limits::ONE_TRANSCRIPT_RECORD_BYTES;
use crate::runtime::{EntryClock, ProcessInvocation, RuntimeError};
use asupersync::Cx;
use std::fs::Metadata;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Eq, PartialEq)]
struct CapturedRange {
    start: u64,
    len: usize,
    digest: [u8; 32],
}

/// Identity and bounded bytes captured by an authorized local reader. Pure
/// parsers have no filesystem witness and must not manufacture one.
#[derive(Clone, Eq, PartialEq)]
pub struct SourceVersion {
    identity: Option<FileIdentity>,
    ranges: Vec<CapturedRange>,
    complete_end: u64,
    extent: Extent,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Extent {
    CompleteRecords,
    WholeFile,
    InheritedPrefix,
}

impl std::fmt::Debug for SourceVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SourceVersion(<private>)")
    }
}

impl SourceVersion {
    pub(crate) fn missing() -> Self {
        Self {
            identity: None,
            ranges: Vec::new(),
            complete_end: 0,
            extent: Extent::CompleteRecords,
        }
    }

    /// Header and tail ranges can be disjoint. Each comes from the same open
    /// descriptor and the bytes already consumed under the adapter's cap.
    pub(crate) fn captured(identity: FileIdentity, ranges: &[(u64, &[u8])]) -> Self {
        let mut complete_end = 0;
        let ranges = ranges
            .iter()
            .map(|&(start, bytes)| {
                let len = bytes
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .map_or(0, |index| index + 1);
                complete_end = complete_end.max(start + len as u64);
                CapturedRange {
                    start,
                    len,
                    digest: *blake3::hash(&bytes[..len]).as_bytes(),
                }
            })
            .collect();
        Self {
            identity: Some(identity),
            ranges,
            complete_end,
            extent: Extent::CompleteRecords,
        }
    }

    /// A historical read ends at a verified complete-record cutoff. Later
    /// bytes are outside an observation delta or a paginated Codex history
    /// base; appending them does not change the captured evidence.
    pub(crate) fn captured_prefix(identity: FileIdentity, ranges: &[(u64, &[u8])]) -> Self {
        Self {
            extent: Extent::InheritedPrefix,
            ..Self::captured(identity, ranges)
        }
    }

    /// Whole-object input is bound to the exact bytes and identity returned by
    /// one authorized descriptor read, including a final line without '\n'.
    fn captured_exact(read: &crate::authorized_read::BoundedRead) -> Self {
        let identity = read.identity();
        Self {
            identity: Some(FileIdentity::new(identity.device(), identity.inode())),
            ranges: vec![CapturedRange {
                start: 0,
                len: read.len(),
                digest: *blake3::hash(read.bytes()).as_bytes(),
            }],
            complete_end: read.len() as u64,
            extent: Extent::WholeFile,
        }
    }

    #[cfg(test)]
    fn validate(
        &self,
        path: &Path,
        clock: &EntryClock,
        echo: Option<&PromptEcho>,
    ) -> Result<(), FreshnessError> {
        self.validate_version(path, clock, echo).map(|_| ())
    }

    fn validate_version(
        &self,
        path: &Path,
        clock: &EntryClock,
        echo: Option<&PromptEcho>,
    ) -> Result<Option<Metadata>, FreshnessError> {
        checkpoint(clock)?;
        let current = open_transcript(path, None, clock).map_err(source_open_error)?;
        let Some(mut file) = current else {
            return if self.identity.is_none() {
                checkpoint(clock).map(|()| None)
            } else {
                Err(FreshnessError::Changed)
            };
        };
        let before = file.metadata().map_err(|_| FreshnessError::Changed)?;
        let identity = FileIdentity::from_metadata(&before);
        if self.identity.is_some_and(|expected| expected != identity)
            || before.len() < self.complete_end
            || (self.extent == Extent::WholeFile && before.len() != self.complete_end)
        {
            return Err(FreshnessError::Changed);
        }

        // Hash in fixed chunks rather than allocate another transcript copy.
        let mut buffer = [0_u8; 16 * 1024];
        for range in &self.ranges {
            checkpoint(clock)?;
            file.seek(SeekFrom::Start(range.start))
                .map_err(|_| FreshnessError::Changed)?;
            let mut remaining = range.len;
            let mut hash = blake3::Hasher::new();
            while remaining > 0 {
                checkpoint(clock)?;
                let count = remaining.min(buffer.len());
                file.read_exact(&mut buffer[..count])
                    .map_err(|_| FreshnessError::Changed)?;
                hash.update(&buffer[..count]);
                remaining -= count;
            }
            if hash.finalize().as_bytes() != &range.digest {
                return Err(FreshnessError::Changed);
            }
        }

        if self.extent == Extent::CompleteRecords {
            let appended_len = before.len() - self.complete_end;
            if appended_len > ONE_TRANSCRIPT_RECORD_BYTES.max() as u64 + 1 {
                return Err(FreshnessError::Changed);
            }
            file.seek(SeekFrom::Start(self.complete_end))
                .map_err(|_| FreshnessError::Changed)?;
            let mut appended = vec![0_u8; appended_len as usize];
            file.read_exact(&mut appended)
                .map_err(|_| FreshnessError::Changed)?;
            if let Some(last) = appended.iter().rposition(|byte| *byte == b'\n') {
                let complete = &appended[..=last];
                if !complete.iter().all(u8::is_ascii_whitespace)
                    && !echo.is_some_and(|echo| echo.accepts(complete))
                {
                    return Err(FreshnessError::Changed);
                }
            }
        }

        let after = file.metadata().map_err(|_| FreshnessError::Changed)?;
        if !same_version(&before, &after) {
            return Err(FreshnessError::Changed);
        }
        // A rename after the first open must not leave a detached old
        // descriptor attesting to the file now selected by this path.
        let selected = open_transcript(path, None, clock)
            .map_err(source_open_error)?
            .ok_or(FreshnessError::Changed)?;
        let selected = selected.metadata().map_err(|_| FreshnessError::Changed)?;
        if !same_version(&after, &selected) {
            return Err(FreshnessError::Changed);
        }
        checkpoint(clock)?;
        Ok(Some(selected))
    }
}

fn same_version(a: &Metadata, b: &Metadata) -> bool {
    FileIdentity::from_metadata(a) == FileIdentity::from_metadata(b)
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

fn checkpoint(clock: &EntryClock) -> Result<(), FreshnessError> {
    clock
        .admit_new_work()
        .map_err(|_| FreshnessError::Deadline)?;
    Ok(())
}

fn source_open_error(error: OverlayError) -> FreshnessError {
    match error {
        OverlayError::Deadline => FreshnessError::Deadline,
        _ => FreshnessError::Changed,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FreshnessError {
    Changed,
    Deadline,
}

/// The exact selected local source, with an optional identity-proven echo of
/// the authoritative pending hook prompt. Nothing here follows transcript data.
#[derive(Clone)]
pub(crate) struct SourceFence {
    path: PathBuf,
    version: SourceVersion,
    echo: Option<PromptEcho>,
    prefixes: Vec<(PathBuf, SourceVersion)>,
}

impl SourceFence {
    pub(crate) fn new(path: PathBuf, version: SourceVersion, echo: Option<PromptEcho>) -> Self {
        Self {
            path,
            version,
            echo,
            prefixes: Vec::new(),
        }
    }

    pub(crate) fn with_prefixes(mut self, prefixes: Vec<(PathBuf, SourceVersion)>) -> Self {
        self.prefixes = prefixes;
        self
    }

    /// Called on the existing filesystem or ledger worker. After hashing all
    /// prefixes and the live tip, confirm the earlier selections still name
    /// the generations that were hashed. A change midway cannot splice two
    /// incompatible physical histories into a successful publication check.
    pub(crate) fn validate_on_worker(&self, clock: &EntryClock) -> Result<(), FreshnessError> {
        let mut checked = Vec::with_capacity(self.prefixes.len());
        for (path, version) in &self.prefixes {
            let meta = version
                .validate_version(path, clock, None)?
                .ok_or(FreshnessError::Changed)?;
            checked.push((path, meta));
        }
        let tip = self
            .version
            .validate_version(&self.path, clock, self.echo.as_ref())?;
        if !checked.is_empty() {
            checked.push((&self.path, tip.ok_or(FreshnessError::Changed)?));
        }
        for (path, meta) in checked {
            checkpoint(clock)?;
            let now = std::fs::symlink_metadata(path).map_err(|_| FreshnessError::Changed)?;
            if !same_version(&meta, &now) {
                return Err(FreshnessError::Changed);
            }
        }
        checkpoint(clock)
    }

    /// Bind a live normalized source to the same authorized bytes the parser
    /// consumes. Keep the caller-selected path, so retargeting a safe symlink
    /// or replacing its file cannot be hidden by retaining the old target path.
    pub(crate) fn exact_file(path: PathBuf, read: &crate::authorized_read::BoundedRead) -> Self {
        Self::new(path, SourceVersion::captured_exact(read), None)
    }

    pub(crate) fn validate(
        &self,
        invocation: &ProcessInvocation,
        cx: &Cx,
    ) -> Result<(), FreshnessError> {
        let captured = self.clone();
        let clock = invocation.clock();
        run_blocking_leaf(
            invocation,
            cx,
            BlockingLeafKind::Filesystem,
            false,
            move || captured.validate_on_worker(&clock),
        )
        .map_err(|error| match error {
            RuntimeError::Cancelled
            | RuntimeError::Deadline(_)
            | RuntimeError::LateResultSuppressed
            | RuntimeError::StdinTimeout => FreshnessError::Deadline,
            _ => FreshnessError::Changed,
        })?
        .value
    }
}

#[cfg(test)]
mod tests;
