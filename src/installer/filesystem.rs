//! Descriptor-bound installer backups and nonblocking cooperating locks.
//!
//! An explicit settings path retains its existing authority. Recovery copies
//! have the same owner-only directory boundary as persistent SkillRanker state:
//! no symlink components, trusted ancestors, and an owned 0700 final directory.
//! Existing directory permissions are never repaired implicitly.

use super::InstallerError;
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg, OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fchmod, fstat, mkdirat};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

fn io_error(error: Errno) -> InstallerError {
    InstallerError::from(std::io::Error::from_raw_os_error(error as i32))
}

fn backup_path(
    state: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf, InstallerError> {
    let base = if let Some(state) = state.filter(|path| !path.is_empty()) {
        PathBuf::from(state).join("sr/backups")
    } else if let Some(home) = home.filter(|path| !path.is_empty()) {
        PathBuf::from(home).join(".local/state/sr/backups")
    } else {
        return Err(InstallerError::InvalidUsage(
            "a private backup directory requires HOME or XDG_STATE_HOME".into(),
        ));
    };
    Ok(crate::platform_path::storage_path(base))
}

pub(super) struct BackupDirectory {
    pub(super) path: PathBuf,
    handle: File,
}

impl BackupDirectory {
    pub(super) fn from_process() -> Result<Self, InstallerError> {
        Self::open(
            backup_path(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))?,
            true,
        )
    }

    fn open(path: PathBuf, create: bool) -> Result<Self, InstallerError> {
        if !path.is_absolute() || path.as_os_str().len() > 4096 {
            return Err(InstallerError::InvalidUsage(
                "backup directory must be an absolute path within the path-size bound".into(),
            ));
        }
        let components: Vec<_> = path.components().take(129).collect();
        if components.len() < 2
            || components.len() > 128
            || components
                .iter()
                .skip(1)
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(InstallerError::InvalidUsage(
                "backup directory contains an invalid path component".into(),
            ));
        }
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let mut handle =
            File::from(open(Path::new("/"), flags, Mode::empty()).map_err(io_error)?);
        validate_directory(&fstat(&handle).map_err(io_error)?, false)?;
        for (index, component) in components.iter().enumerate().skip(1) {
            let name = component.as_os_str();
            let opened = match openat(&handle, name, flags, Mode::empty()) {
                Err(Errno::ENOENT) if create => {
                    match mkdirat(&handle, name, Mode::from_bits_truncate(0o700)) {
                        Ok(()) => handle.sync_all()?,
                        Err(Errno::EEXIST) => {}
                        Err(error) => return Err(io_error(error)),
                    }
                    openat(&handle, name, flags, Mode::empty())
                }
                result => result,
            }
            .map_err(io_error)?;
            validate_directory(
                &fstat(&opened).map_err(io_error)?,
                index + 1 == components.len(),
            )?;
            handle = opened.into();
        }
        Ok(Self { path, handle })
    }

    fn revalidate(&self) -> Result<(), InstallerError> {
        let current = Self::open(self.path.clone(), false)?;
        let held = fstat(&self.handle).map_err(io_error)?;
        let now = fstat(&current.handle).map_err(io_error)?;
        if (held.st_dev, held.st_ino) != (now.st_dev, now.st_ino) {
            return Err(InstallerError::ExternalModificationDetected(
                "backup directory changed before settings publication".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn write_original(
        &self,
        name: &OsStr,
        bytes: &[u8],
    ) -> Result<PathBuf, InstallerError> {
        self.revalidate()?;
        let flags = OFlag::O_WRONLY
            | OFlag::O_CREAT
            | OFlag::O_EXCL
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_CLOEXEC;
        let mut file = File::from(
            openat(&self.handle, name, flags, Mode::from_bits_truncate(0o600))
                .map_err(io_error)?,
        );
        // The file was exclusively created by us. Set the exact recovery mode
        // on its held descriptor, even under an unusually restrictive umask.
        fchmod(&file, Mode::from_bits_truncate(0o600)).map_err(io_error)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        self.handle.sync_all()?;
        self.revalidate()?;
        Ok(self.path.join(name))
    }
}

fn validate_directory(stat: &FileStat, leaf: bool) -> Result<(), InstallerError> {
    let uid = nix::unistd::geteuid().as_raw();
    let regular_directory = SFlag::from_bits_truncate(stat.st_mode) == SFlag::S_IFDIR;
    let trusted = if leaf {
        stat.st_uid == uid && stat.st_mode & 0o7777 == 0o700
    } else {
        (stat.st_uid == uid || stat.st_uid == 0)
            && (stat.st_mode & 0o022 == 0
                || (stat.st_uid == 0 && stat.st_mode & 0o1000 != 0))
    };
    if !regular_directory || !trusted {
        return Err(InstallerError::InvalidUsage(
            "backup directory requires trusted ancestors without shared write permission and an owned 0700 directory; existing permissions were not changed".into(),
        ));
    }
    Ok(())
}

/// The settings path was explicitly selected by the user. Its companion lock
/// must still be an owned regular file, never a FIFO, symlink or hard-link alias.
pub(super) struct SettingsLockGuard {
    _flock: Flock<File>,
}

impl SettingsLockGuard {
    pub(super) fn acquire(settings_path: &Path) -> Result<Self, InstallerError> {
        let lock_path = settings_path.with_extension("json.sr-lock");
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC)
            .open(&lock_path)
            .map_err(|error| {
                if error.raw_os_error() == Some(nix::libc::ELOOP) {
                    InstallerError::MalformedSettings(
                        "settings lock must be a regular file, not a symlink".into(),
                    )
                } else {
                    InstallerError::from(error)
                }
            })?;
        let held = file.metadata()?;
        // Older installers created 0644 locks. They contain no settings bytes
        // and remain usable when owned and not writable by another user.
        if !held.is_file()
            || held.uid() != nix::unistd::geteuid().as_raw()
            || held.nlink() != 1
            || held.mode() & 0o022 != 0
        {
            return Err(InstallerError::MalformedSettings(
                "settings lock must be an owned regular file with one link and no shared write permission".into(),
            ));
        }
        let flock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|_| {
            InstallerError::LockBusy(format!(
                "concurrent installer holds lock on {}",
                lock_path.display()
            ))
        })?;
        let current = fs::symlink_metadata(&lock_path)?;
        if !current.is_file() || (held.dev(), held.ino()) != (current.dev(), current.ino()) {
            return Err(InstallerError::ExternalModificationDetected(
                "settings lock changed while acquiring it".into(),
            ));
        }
        Ok(Self { _flock: flock })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn root() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "sr-installer-filesystem-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        root
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o7777
    }

    #[test]
    fn complete_backup_is_private_and_exclusive() {
        let root = root();
        let directory = BackupDirectory::open(root.join("state/sr/backups"), true).unwrap();
        let original = b"{\"private-setting\":\"synthetic-value\"}\n";
        let path = directory
            .write_original(OsStr::new("settings.backup"), original)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&directory.path), 0o700);
        assert!(
            directory
                .write_original(OsStr::new("settings.backup"), b"replacement")
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn unsafe_directory_modes_are_refused_without_chmod_or_backup() {
        for unsafe_leaf in [false, true] {
            let root = root();
            let ancestor = root.join("state");
            let leaf = ancestor.join("backups");
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&leaf)
                .unwrap();
            let changed = if unsafe_leaf { &leaf } else { &ancestor };
            let changed_mode = if unsafe_leaf { 0o755 } else { 0o777 };
            fs::set_permissions(changed, fs::Permissions::from_mode(changed_mode)).unwrap();
            assert!(BackupDirectory::open(leaf.clone(), true).is_err());
            assert_eq!(mode(changed), changed_mode);
            assert_eq!(fs::read_dir(&leaf).unwrap().count(), 0);
        }
    }

    #[test]
    fn symlinked_backup_leaf_and_ancestors_are_never_followed() {
        for linked_leaf in [false, true] {
            let root = root();
            let outside = root.join("outside");
            fs::DirBuilder::new().mode(0o755).create(&outside).unwrap();
            let link = root.join("state");
            symlink(&outside, &link).unwrap();
            let target = if linked_leaf {
                link
            } else {
                link.join("backups")
            };
            assert!(BackupDirectory::open(target, true).is_err());
            assert_eq!(mode(&outside), 0o755);
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        }
    }

    #[test]
    fn changed_backup_directory_withholds_recovery_receipt() {
        let root = root();
        let directory = BackupDirectory::open(root.join("backups"), true).unwrap();
        fs::rename(&directory.path, root.join("old-backups")).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory.path)
            .unwrap();
        assert!(matches!(
            directory.write_original(OsStr::new("settings.backup"), b"original"),
            Err(InstallerError::ExternalModificationDetected(_))
        ));
        assert_eq!(fs::read_dir(&directory.path).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.join("old-backups")).unwrap().count(), 0);
    }

    #[test]
    fn backup_location_does_not_fall_back_from_invalid_or_absent_state() {
        assert!(backup_path(None, None).is_err());
        assert!(backup_path(Some(OsString::new()), Some(OsString::new())).is_err());
        let home = root();
        let invalid = backup_path(
            Some("relative-state".into()),
            Some(home.clone().into_os_string()),
        )
        .unwrap();
        assert!(BackupDirectory::open(invalid, true).is_err());
        assert!(!home.join(".local").exists());
        let fallback = backup_path(
            Some(OsString::new()),
            Some(home.clone().into_os_string()),
        )
        .unwrap();
        assert_eq!(fallback, home.join(".local/state/sr/backups"));
        assert!(BackupDirectory::open(home.join("../escaped-backups"), true).is_err());
    }

    #[test]
    fn foreign_owned_backup_directory_is_refused() {
        let root = root();
        let leaf = root.join("backups");
        fs::DirBuilder::new().mode(0o700).create(&leaf).unwrap();
        // Exercise the actual ownership policy without requiring root/chown.
        let file = File::open(&leaf).unwrap();
        let mut stat = fstat(&file).unwrap();
        stat.st_uid = stat.st_uid.wrapping_add(1);
        assert!(validate_directory(&stat, true).is_err());
        assert!(validate_directory(&stat, false).is_err());
        assert_eq!(mode(&leaf), 0o700);
        assert_eq!(fs::read_dir(leaf).unwrap().count(), 0);
    }

    #[test]
    fn fifo_lock_is_refused_as_a_nonregular_file() {
        let root = root();
        let settings = root.join("settings.json");
        let lock = settings.with_extension("json.sr-lock");
        nix::unistd::mkfifo(&lock, Mode::from_bits_truncate(0o600)).unwrap();
        assert!(matches!(
            SettingsLockGuard::acquire(&settings),
            Err(InstallerError::MalformedSettings(_))
        ));
        assert_eq!(
            SFlag::from_bits_truncate(fs::metadata(lock).unwrap().mode()),
            SFlag::S_IFIFO
        );
    }

    #[test]
    fn symlinked_and_hard_linked_locks_preserve_the_other_file() {
        for symbolic in [false, true] {
            let root = root();
            let target = root.join("unrelated-file");
            let settings = root.join("settings.json");
            let lock = settings.with_extension("json.sr-lock");
            fs::write(&target, b"unrelated bytes").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
            if symbolic {
                symlink(&target, &lock).unwrap();
            } else {
                fs::hard_link(&target, &lock).unwrap();
            }
            assert!(matches!(
                SettingsLockGuard::acquire(&settings),
                Err(InstallerError::MalformedSettings(_))
            ));
            assert_eq!(fs::read(&target).unwrap(), b"unrelated bytes");
            assert_eq!(mode(&target), 0o640);
        }
    }

    #[test]
    fn safe_existing_lock_serializes_installers_and_is_reusable() {
        let root = root();
        let settings = root.join("settings.json");
        let lock = settings.with_extension("json.sr-lock");
        fs::write(&lock, b"").unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
        let held = SettingsLockGuard::acquire(&settings).unwrap();
        assert!(matches!(
            SettingsLockGuard::acquire(&settings),
            Err(InstallerError::LockBusy(_))
        ));
        assert_eq!(mode(&lock), 0o644);
        drop(held);
        assert!(SettingsLockGuard::acquire(&settings).is_ok());
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(matches!(
            SettingsLockGuard::acquire(&settings),
            Err(InstallerError::MalformedSettings(_))
        ));
        assert_eq!(mode(&lock), 0o666);
    }
}
