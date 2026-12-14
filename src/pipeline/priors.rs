//! Required evidence for an explicitly enabled learned scoring policy.
//!
//! Absence is the only state that permits the historical `state/` location.
//! An invalid, inaccessible, empty, or linked current file never authorizes
//! older evidence or an implicit unlearned policy.

use crate::learning::{CURRENT_PRIOR_POLICY_VERSION, PriorSnapshot, SerializedPriorSnapshot};
use crate::limits::{CONFIG_FILE_BYTES, EVALUATION_DATASET_DEPTH};
use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

const SNAPSHOT_FILE: &str = "prior_snapshot.json";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LoadError {
    Missing,
    Unavailable,
    Invalid,
}

impl LoadError {
    pub(super) const fn warning_kind(self) -> &'static str {
        match self {
            Self::Missing => "learned-priors-missing",
            Self::Unavailable => "learned-priors-unavailable",
            Self::Invalid => "learned-priors-invalid",
        }
    }

    pub(super) const fn description(self) -> &'static str {
        match self {
            Self::Missing => "No active learned-prior snapshot is available",
            Self::Unavailable => "The active learned-prior snapshot could not be read safely",
            Self::Invalid => {
                "The active learned-prior snapshot is invalid or has no usable current-policy evidence"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Source {
    Current,
    Legacy,
}

#[derive(Clone, Debug)]
pub(super) struct LoadedPriors {
    snapshot: PriorSnapshot,
    canonical: SerializedPriorSnapshot,
    source: Source,
}

impl PartialEq for LoadedPriors {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source && self.canonical == other.canonical
    }
}

impl LoadedPriors {
    pub(super) fn snapshot(&self) -> &PriorSnapshot {
        &self.snapshot
    }

    pub(super) fn to_serialized(&self) -> SerializedPriorSnapshot {
        self.canonical.clone()
    }
}

fn path_error(error: Errno) -> LoadError {
    match error {
        Errno::ELOOP | Errno::ENOTDIR => LoadError::Invalid,
        _ => LoadError::Unavailable,
    }
}

fn check_directory(stat: &FileStat, leaf: bool) -> Result<(), LoadError> {
    let uid = nix::unistd::geteuid().as_raw();
    let mode = stat.st_mode & 0o7777;
    let sticky_root = !leaf && stat.st_uid == 0 && mode & 0o1000 != 0;
    if SFlag::from_bits_truncate(stat.st_mode) != SFlag::S_IFDIR
        || (leaf && (stat.st_uid != uid || mode != 0o700))
        || (!leaf
            && ((stat.st_uid != uid && stat.st_uid != 0) || (mode & 0o022 != 0 && !sticky_root)))
    {
        return Err(LoadError::Invalid);
    }
    Ok(())
}

/// Match the private-store trust rules with a bounded, read-only descriptor
/// walk. A missing component is distinct from a dangling symlink or unsafe
/// ancestor. Nothing is created, and no pathname is reopened to read the file.
fn open_snapshot(path: &Path) -> Result<Option<File>, LoadError> {
    if path.as_os_str().len() > 4096 {
        return Err(LoadError::Invalid);
    }
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()
            .map_err(|_| LoadError::Unavailable)?
            .join(path)
    };
    let absolute = crate::platform_path::storage_path(absolute);
    if absolute.as_os_str().len() > 4096 {
        return Err(LoadError::Invalid);
    }
    let parts: Vec<_> = absolute.components().take(129).collect();
    if !(2..=128).contains(&parts.len())
        || parts
            .iter()
            .skip(1)
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(LoadError::Invalid);
    }
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut parent = open(Path::new("/"), flags, Mode::empty()).map_err(path_error)?;
    check_directory(&fstat(&parent).map_err(path_error)?, parts.len() == 2)?;
    for (index, part) in parts.iter().enumerate().take(parts.len() - 1).skip(1) {
        parent = match openat(&parent, part.as_os_str(), flags, Mode::empty()) {
            Ok(directory) => directory,
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(path_error(error)),
        };
        check_directory(
            &fstat(&parent).map_err(path_error)?,
            index + 2 == parts.len(),
        )?;
    }
    let name = parts.last().ok_or(LoadError::Invalid)?.as_os_str();
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    match openat(&parent, name, flags, Mode::empty()) {
        Ok(file) => Ok(Some(file.into())),
        Err(Errno::ENOENT) => Ok(None),
        Err(error) => Err(path_error(error)),
    }
}

/// Read without following symlinks or blocking on a FIFO. Validate the opened
/// descriptor, then parse exactly its bounded bytes. Only genuine absence may
/// consult the legacy location; a later read failure cannot change that choice.
fn read_snapshot(path: &Path) -> Result<Option<PriorSnapshot>, LoadError> {
    let Some(file) = open_snapshot(path)? else {
        return Ok(None);
    };
    let metadata = file.metadata().map_err(|_| LoadError::Unavailable)?;
    if !metadata.is_file()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
        || metadata.len() > CONFIG_FILE_BYTES.max() as u64
    {
        return Err(LoadError::Invalid);
    }
    let mut bytes = Vec::new();
    file.take((CONFIG_FILE_BYTES.max() as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| LoadError::Unavailable)?;
    if bytes.len() > CONFIG_FILE_BYTES.max() {
        return Err(LoadError::Invalid);
    }
    let value = crate::evaluation::parse_bounded_json(&bytes, EVALUATION_DATASET_DEPTH.max())
        .map_err(|_| LoadError::Invalid)?;
    let raw: SerializedPriorSnapshot =
        serde_json::from_value(value).map_err(|_| LoadError::Invalid)?;
    if !raw.pooled.iter().any(|cell| cell.judged > 0)
        || raw
            .pooled
            .iter()
            .any(|cell| cell.policy_version != CURRENT_PRIOR_POLICY_VERSION)
        || raw
            .by_phase
            .iter()
            .any(|cell| cell.policy_version != CURRENT_PRIOR_POLICY_VERSION)
    {
        return Err(LoadError::Invalid);
    }
    PriorSnapshot::from_serialized(raw)
        .map(Some)
        .map_err(|_| LoadError::Invalid)
}

pub(super) fn load(directory: &Path, cutoff_unix_ms: u64) -> Result<LoadedPriors, LoadError> {
    let (snapshot, source) = match read_snapshot(&directory.join(SNAPSHOT_FILE))? {
        Some(snapshot) => (snapshot, Source::Current),
        None => (
            read_snapshot(&directory.join("state").join(SNAPSHOT_FILE))?
                .ok_or(LoadError::Missing)?,
            Source::Legacy,
        ),
    };
    // Reuse the invocation's frozen cutoff on subsequent reads. Evidence
    // dated at or after the scored observation cannot become its baseline.
    if snapshot.as_of_unix_ms() >= cutoff_unix_ms {
        return Err(LoadError::Invalid);
    }
    Ok(LoadedPriors {
        canonical: snapshot.to_serialized(),
        snapshot,
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learning::{PooledPriorCell, save_active_prior_snapshot};
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn directory() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "sr-required-priors-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        path
    }

    fn snapshot(useful: u64) -> PriorSnapshot {
        PriorSnapshot::from_serialized(SerializedPriorSnapshot {
            schema_version: 1,
            as_of_unix_ms: 100,
            pooled: vec![PooledPriorCell {
                skill_id: "candidate".into(),
                content_hash: "historical-content".into(),
                policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
                useful,
                judged: 20,
            }],
            by_phase: Vec::new(),
        })
        .unwrap()
    }

    fn private_write(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn current_evidence_wins_and_only_genuine_absence_admits_legacy_evidence() {
        let directory = directory();
        assert_eq!(load(&directory, 200).unwrap_err(), LoadError::Missing);
        let legacy = snapshot(1);
        save_active_prior_snapshot(&directory.join("state"), &legacy).unwrap();
        let loaded = load(&directory, 200).unwrap();
        assert_eq!(loaded.source, Source::Legacy);
        assert_eq!(loaded.to_serialized(), legacy.to_serialized());
        let current = snapshot(19);
        save_active_prior_snapshot(&directory, &current).unwrap();
        let loaded = load(&directory, 200).unwrap();
        assert_eq!(loaded.source, Source::Current);
        assert_eq!(loaded.to_serialized(), current.to_serialized());
        assert_ne!(loaded.to_serialized(), legacy.to_serialized());
    }

    #[test]
    fn invalid_primary_evidence_never_resurrects_a_usable_legacy_snapshot() {
        for defect in [
            "malformed",
            "empty",
            "zero-counts",
            "foreign-policy",
            "duplicate",
            "large",
        ] {
            let directory = directory();
            save_active_prior_snapshot(&directory.join("state"), &snapshot(1)).unwrap();
            let mut raw = snapshot(19).to_serialized();
            let bytes = match defect {
                "malformed" => b"{PRIVATE-INVALID-SNAPSHOT".to_vec(),
                "empty" => {
                    raw.pooled.clear();
                    serde_json::to_vec(&raw).unwrap()
                }
                "zero-counts" => {
                    raw.pooled[0].useful = 0;
                    raw.pooled[0].judged = 0;
                    serde_json::to_vec(&raw).unwrap()
                }
                "foreign-policy" => {
                    raw.pooled[0].policy_version = "another-policy".into();
                    serde_json::to_vec(&raw).unwrap()
                }
                "duplicate" => {
                    raw.pooled.push(raw.pooled[0].clone());
                    serde_json::to_vec(&raw).unwrap()
                }
                "large" => vec![b' '; CONFIG_FILE_BYTES.max() + 1],
                _ => unreachable!(),
            };
            private_write(&directory.join(SNAPSHOT_FILE), &bytes);
            assert_eq!(
                load(&directory, 200).unwrap_err(),
                LoadError::Invalid,
                "{defect}"
            );
        }
    }

    #[test]
    fn symlink_directory_fifo_and_public_files_do_not_authorize_fallback() {
        for defect in [
            "link",
            "dangling-link",
            "directory",
            "fifo",
            "public",
            "hardlink",
        ] {
            let directory = directory();
            let legacy_dir = directory.join("state");
            save_active_prior_snapshot(&legacy_dir, &snapshot(1)).unwrap();
            let path = directory.join(SNAPSHOT_FILE);
            match defect {
                "link" => symlink(legacy_dir.join(SNAPSHOT_FILE), &path).unwrap(),
                "dangling-link" => symlink(directory.join("absent"), &path).unwrap(),
                "directory" => fs::create_dir(&path).unwrap(),
                "fifo" => nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRUSR).unwrap(),
                "public" => {
                    save_active_prior_snapshot(&directory, &snapshot(19)).unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
                }
                "hardlink" => fs::hard_link(legacy_dir.join(SNAPSHOT_FILE), &path).unwrap(),
                _ => unreachable!(),
            }
            assert_eq!(
                load(&directory, 200).unwrap_err(),
                LoadError::Invalid,
                "{defect}"
            );
        }
    }

    #[test]
    fn invalid_parent_and_legacy_evidence_remain_distinct_from_absence() {
        let directory = directory();
        private_write(&directory.join("not-a-directory"), b"blocked");
        assert_eq!(
            load(&directory.join("not-a-directory"), 200).unwrap_err(),
            LoadError::Invalid
        );
        fs::DirBuilder::new()
            .mode(0o700)
            .create(directory.join("state"))
            .unwrap();
        private_write(&directory.join("state").join(SNAPSHOT_FILE), b"{}");
        assert_eq!(load(&directory, 200).unwrap_err(), LoadError::Invalid);
    }

    #[test]
    fn linked_or_unsafe_parent_directories_are_never_treated_as_absent() {
        for defect in [
            "linked-root",
            "dangling-root",
            "linked-legacy",
            "shared-root",
            "shared-ancestor",
        ] {
            let directory = directory();
            let actual = directory.join("actual");
            save_active_prior_snapshot(&actual, &snapshot(19)).unwrap();
            let requested = directory.join("requested");
            match defect {
                "linked-root" => symlink(&actual, &requested).unwrap(),
                "dangling-root" => symlink(directory.join("absent"), &requested).unwrap(),
                "linked-legacy" => {
                    fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&requested)
                        .unwrap();
                    symlink(&actual, requested.join("state")).unwrap();
                }
                "shared-root" => {
                    fs::rename(&actual, &requested).unwrap();
                    fs::set_permissions(&requested, fs::Permissions::from_mode(0o770)).unwrap();
                }
                "shared-ancestor" => {
                    fs::rename(&actual, &requested).unwrap();
                    fs::set_permissions(&directory, fs::Permissions::from_mode(0o777)).unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(
                load(&requested, 200).unwrap_err(),
                LoadError::Invalid,
                "{defect}"
            );
        }
    }

    #[test]
    fn inaccessible_current_file_cannot_revive_legacy_evidence() {
        let directory = directory();
        save_active_prior_snapshot(&directory.join("state"), &snapshot(1)).unwrap();
        save_active_prior_snapshot(&directory, &snapshot(19)).unwrap();
        fs::set_permissions(
            directory.join(SNAPSHOT_FILE),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let error = load(&directory, 200).unwrap_err();
        if nix::unistd::geteuid().is_root() {
            // A privileged process can bypass read permissions, but the opened
            // descriptor still fails the required owner-only file mode.
            assert!(matches!(error, LoadError::Invalid | LoadError::Unavailable));
        } else {
            assert_eq!(error, LoadError::Unavailable);
        }
    }

    #[test]
    fn switching_to_identical_legacy_content_is_a_different_evidence_source() {
        let directory = directory();
        let snapshot = snapshot(19);
        save_active_prior_snapshot(&directory, &snapshot).unwrap();
        save_active_prior_snapshot(&directory.join("state"), &snapshot).unwrap();
        let first = load(&directory, 200).unwrap();
        fs::rename(
            directory.join(SNAPSHOT_FILE),
            directory.join("retired.json"),
        )
        .unwrap();
        let fallback = load(&directory, 200).unwrap();
        assert_eq!(first.to_serialized(), fallback.to_serialized());
        assert_ne!(first, fallback);
    }

    #[test]
    fn future_or_contemporaneous_evidence_cannot_replace_the_frozen_prior_cutoff() {
        for timestamp in [200, 201, u64::MAX] {
            let directory = directory();
            save_active_prior_snapshot(&directory.join("state"), &snapshot(1)).unwrap();
            let mut future = snapshot(19).to_serialized();
            future.as_of_unix_ms = timestamp;
            save_active_prior_snapshot(
                &directory,
                &PriorSnapshot::from_serialized(future).unwrap(),
            )
            .unwrap();
            assert_eq!(load(&directory, 200).unwrap_err(), LoadError::Invalid);
        }
        let directory = directory();
        save_active_prior_snapshot(&directory, &snapshot(19)).unwrap();
        assert!(load(&directory, 101).is_ok());
        assert_eq!(load(&directory, 100).unwrap_err(), LoadError::Invalid);
    }
}
