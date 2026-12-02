//! Explicitly requested replay evidence from canonical live evaluation cases.
//!
//! Nothing is collected by default. Complete records are retained under one
//! dataset cap and published together through the private no-clobber boundary.
//! The receipt binds the archive to the full declared primary frame, so a
//! sampled, skipped, failed-capture, or interrupted run remains visibly partial.

use super::batch::LiveEvaluationCase;
use super::{CaseKey, EvaluationError};
use crate::limits::{EVALUATION_CASE_RECORDS, EVALUATION_DATASET_BYTES};
use crate::pipeline::EvaluationReplayCapture;
use crate::replay::frozen::FrozenReplayInputs;
use crate::storage::export::{
    DEFAULT_MAX_CASE_BYTES, ExportConfig, ExportError, export_private_atomic,
    validate_private_export_destination,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplayArchiveReceipt {
    pub schema: String,
    pub artifact_digest: String,
    pub frame_digest: String,
    pub bytes: usize,
    /// `published` confirms durable publication; `unconfirmed` means the
    /// attempted export returned an error and its destination must be inspected.
    pub publication_status: String,
    pub declared_primary_cases: usize,
    pub captured_cases: usize,
    pub missing_cases: usize,
    pub nonprimary_cases_excluded: usize,
    pub complete: bool,
    pub capture_failures: BTreeMap<String, usize>,
}

/// Semantic identity of the complete declared live row. Streaming hashing
/// avoids allocating another copy of private context and bounds JSON escaping.
pub fn live_frame_digest(case: &LiveEvaluationCase) -> Result<String, EvaluationError> {
    bounded_live_frame_digest(case, EVALUATION_DATASET_BYTES.max()).map(|(digest, _)| digest)
}

fn bounded_live_frame_digest(
    case: &LiveEvaluationCase,
    max: usize,
) -> Result<(String, usize), EvaluationError> {
    struct DigestWriter {
        hash: blake3::Hasher,
        bytes: usize,
        max: usize,
        oversized: Option<usize>,
    }
    impl Write for DigestWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let next = self.bytes.saturating_add(bytes.len());
            if next > self.max {
                self.oversized = Some(next);
                return Err(std::io::Error::other("live frame exceeds its byte cap"));
            }
            self.hash.update(bytes);
            self.bytes = next;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut hash = blake3::Hasher::new();
    hash.update(b"skillranker:live-evaluation-row:v1\n");
    let mut writer = DigestWriter {
        hash,
        bytes: 0,
        max,
        oversized: None,
    };
    serde_json::to_writer(&mut writer, case).map_err(|_| {
        if let Some(len) = writer.oversized {
            EvaluationError::OversizedDataset { len, max }
        } else {
            invalid("live evaluation row cannot be encoded")
        }
    })?;
    Ok((writer.hash.finalize().to_hex().to_string(), writer.bytes))
}

/// A bounded accumulator. Only its final atomic publication writes a file;
/// neither successful records nor a failed serialization leave partial files.
pub struct ReplayArchive {
    destination: PathBuf,
    expected: BTreeMap<String, CaseKey>,
    row_digests: BTreeMap<String, String>,
    attempted: BTreeSet<String>,
    captured: usize,
    excluded: usize,
    frame_digest: String,
    bytes: Vec<u8>,
    failures: BTreeMap<String, usize>,
}

fn invalid(message: &str) -> EvaluationError {
    EvaluationError::InvalidField(message.into())
}

impl ReplayArchive {
    /// Validate the full case identity before inference and preflight the
    /// destination without creating it. Publication rechecks the destination.
    pub fn new(destination: &Path, cases: &[LiveEvaluationCase]) -> Result<Self, EvaluationError> {
        if cases.len() > EVALUATION_CASE_RECORDS.max() {
            return Err(EvaluationError::RecordLimitReached {
                count: cases.len(),
                max: EVALUATION_CASE_RECORDS.max(),
            });
        }
        let mut expected = BTreeMap::new();
        let mut row_digests = BTreeMap::new();
        let mut frame_bytes = 0usize;
        let mut excluded = 0;
        let mut digest = blake3::Hasher::new();
        digest.update(b"skillranker:live-replay-frame:v1\n");
        for case in cases {
            let (row_digest, row_bytes) = bounded_live_frame_digest(
                case,
                EVALUATION_DATASET_BYTES
                    .max()
                    .saturating_sub(frame_bytes)
                    .saturating_sub(1),
            )?;
            frame_bytes = frame_bytes.saturating_add(row_bytes).saturating_add(1);
            digest.update(&(row_bytes as u64).to_le_bytes());
            digest.update(row_digest.as_bytes());
            if case.key.replicate != 0 {
                excluded += 1;
                continue;
            }
            if [
                &case.key.frame_id,
                &case.key.family_id,
                &case.key.case_id,
                &case.key.policy_id,
            ]
            .into_iter()
            .any(|id| id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control))
                || expected
                    .insert(case.key.case_id.clone(), case.key.clone())
                    .is_some()
            {
                return Err(EvaluationError::CardinalityViolation(
                    "replay capture requires bounded primary identities and unique primary case IDs"
                        .into(),
                ));
            }
            row_digests.insert(case.key.case_id.clone(), row_digest);
        }
        // Preserve the storage error class and its privacy-safe diagnostic.
        validate_private_export_destination(destination)
            .map_err(|error| EvaluationError::Io(std::io::Error::other(error.to_string())))?;
        Ok(Self {
            destination: destination.to_owned(),
            expected,
            row_digests,
            attempted: BTreeSet::new(),
            captured: 0,
            excluded,
            frame_digest: digest.finalize().to_hex().to_string(),
            bytes: Vec::new(),
            failures: BTreeMap::new(),
        })
    }

    /// The original primary context only. The evaluator also invokes its
    /// untagged ranking callback for context ablations; those must never replace
    /// the baseline or become a second capture under the same case ID.
    pub fn wants_case(&self, case: &LiveEvaluationCase) -> bool {
        if self.expected.get(&case.key.case_id) != Some(&case.key)
            || self.attempted.contains(&case.key.case_id)
        {
            return false;
        }
        live_frame_digest(case)
            .is_ok_and(|digest| self.row_digests.get(&case.key.case_id) == Some(&digest))
    }

    /// Bind one settled canonical primary to its declared identity. A capture
    /// failure is counted, while the valid earlier records remain exportable.
    /// Foreign or duplicate inputs are programming/cardinality failures.
    pub fn record(
        &mut self,
        key: &CaseKey,
        capture: EvaluationReplayCapture,
    ) -> Result<(), EvaluationError> {
        if self.expected.get(&key.case_id) != Some(key)
            || !self.attempted.insert(key.case_id.clone())
        {
            return Err(EvaluationError::CardinalityViolation(
                "replay capture received a foreign or repeated primary case".into(),
            ));
        }
        if let Some((_, kind, _)) = capture.error {
            self.note_failure(kind);
            return Ok(());
        }
        let Some(mut replay) = capture.replay else {
            self.note_failure("capture-unavailable");
            return Ok(());
        };
        let Some(frozen) = replay.frozen_inputs.as_mut() else {
            self.note_failure("capture-unavailable");
            return Ok(());
        };
        frozen.evaluation_frame_digest = self.row_digests.get(&key.case_id).cloned();
        replay.case_id = key.case_id.clone();
        if FrozenReplayInputs::seal(&mut replay)
            .and_then(|()| replay.validate())
            .is_err()
        {
            self.note_failure("invalid-capture");
            return Ok(());
        }
        let start = self.bytes.len();
        let mut writer = ArchiveWriter {
            bytes: &mut self.bytes,
            start,
            max_record: DEFAULT_MAX_CASE_BYTES,
            max_total: EVALUATION_DATASET_BYTES.max(),
            failure: None,
        };
        let encoded = serde_json::to_writer(&mut writer, &replay)
            .map_err(std::io::Error::other)
            .and_then(|()| writer.write_all(b"\n"));
        if encoded.is_err() {
            let kind = writer.failure.unwrap_or("capture-encoding-failed");
            self.bytes.truncate(start);
            self.note_failure(kind);
        } else {
            self.captured += 1;
        }
        Ok(())
    }

    fn note_failure(&mut self, kind: &str) {
        *self.failures.entry(kind.to_owned()).or_default() += 1;
    }

    pub fn receipt(&self) -> ReplayArchiveReceipt {
        let missing = self.expected.len().saturating_sub(self.captured);
        ReplayArchiveReceipt {
            schema: "sr.replay_archive.v1".into(),
            artifact_digest: blake3::hash(&self.bytes).to_hex().to_string(),
            frame_digest: self.frame_digest.clone(),
            bytes: self.bytes.len(),
            publication_status: "pending".into(),
            declared_primary_cases: self.expected.len(),
            captured_cases: self.captured,
            missing_cases: missing,
            nonprimary_cases_excluded: self.excluded,
            complete: missing == 0,
            capture_failures: self.failures.clone(),
        }
    }

    /// Publish even a valid empty collection; its receipt reports whether any
    /// declared cases are missing. Never overwrite or unlink a previous export.
    pub fn publish(self) -> Result<(), ExportError> {
        export_private_atomic(
            &self.destination,
            &self.bytes,
            ExportConfig {
                max_bytes: EVALUATION_DATASET_BYTES.max(),
            },
        )
    }
}

/// Bound each JSONL record and the whole archive before allocation, including
/// JSON escaping and the trailing newline. Failed records are rolled back.
struct ArchiveWriter<'a> {
    bytes: &'a mut Vec<u8>,
    start: usize,
    max_record: usize,
    max_total: usize,
    failure: Option<&'static str>,
}

impl Write for ArchiveWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let next = self.bytes.len().saturating_add(bytes.len());
        if next > self.max_total || next.saturating_sub(self.start) > self.max_record {
            self.failure = Some("oversized-capture");
            return Err(std::io::Error::other("replay archive exceeds its byte cap"));
        }
        if next > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(4096)
                .max(next)
                .min(self.max_total);
            if self
                .bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .is_err()
            {
                self.failure = Some("capture-allocation-failed");
                return Err(std::io::Error::other(
                    "replay archive allocation unavailable",
                ));
            }
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::ArchiveWriter;
    use std::io::Write;

    #[test]
    fn archive_writer_enforces_record_and_total_limits_before_writing() {
        let mut bytes = b"old\n".to_vec();
        let mut writer = ArchiveWriter {
            bytes: &mut bytes,
            start: 4,
            max_record: 4,
            max_total: 9,
            failure: None,
        };
        writer.write_all(b"abc").unwrap();
        writer.write_all(b"\n").unwrap();
        assert!(writer.write_all(b"x").is_err());
        assert_eq!(writer.bytes, b"old\nabc\n");
        writer.start = 8;
        writer.failure = None;
        writer.write_all(b"x").unwrap();
        assert!(writer.write_all(b"y").is_err());
        assert_eq!(writer.bytes, b"old\nabc\nx");
    }
}
