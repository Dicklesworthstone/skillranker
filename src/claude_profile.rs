//! Resolve the trusted personal Claude directory without reading its contents.
//!
//! Workspace `.claude` directories are a separate authority. An explicit
//! profile never falls back to the default profile, including when it is
//! absent or unreadable; the ordinary bounded readers report those states.

use crate::privacy::TrustedAbsoluteRoot;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};

pub(crate) const ENVIRONMENT_NAME: &str = "CLAUDE_CONFIG_DIR";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClaudeProfile {
    directory: Option<PathBuf>,
    explicit: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProfileError;

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CLAUDE_CONFIG_DIR must be one absolute UTF-8 directory path of at most 4096 bytes, without control characters or '..'")
    }
}

impl ClaudeProfile {
    pub(crate) fn resolve(
        home: Option<&Path>,
        override_value: Option<&OsStr>,
    ) -> Result<Self, ProfileError> {
        let explicit = override_value.is_some();
        let directory = match override_value {
            Some(value) => {
                let text = value.to_str().ok_or(ProfileError)?;
                Some(
                    TrustedAbsoluteRoot::parse(text)
                        .map_err(|_| ProfileError)?
                        .as_path()
                        .to_path_buf(),
                )
            }
            None => home.map(|home| home.join(".claude")),
        };
        Ok(Self {
            directory,
            explicit,
        })
    }

    /// The environment supplied to the ranking pipeline is an invocation
    /// snapshot. Do not reread process state during provider work/watch refresh.
    pub(crate) fn from_snapshot(
        home: Option<&Path>,
        environment: &[(OsString, OsString)],
    ) -> Result<Self, ProfileError> {
        let mut values = environment
            .iter()
            .filter(|(name, _)| name == ENVIRONMENT_NAME)
            .map(|(_, value)| value.as_os_str());
        let value = values.next();
        if values.next().is_some() {
            return Err(ProfileError);
        }
        Self::resolve(home, value)
    }

    pub(crate) fn from_process(home: Option<&Path>) -> Result<Self, ProfileError> {
        Self::resolve(home, std::env::var_os(ENVIRONMENT_NAME).as_deref())
    }

    pub(crate) fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }

    pub(crate) fn override_directory(&self) -> Option<&Path> {
        if self.explicit {
            self.directory()
        } else {
            None
        }
    }

    pub(crate) fn source(&self) -> &'static str {
        if self.explicit {
            "CLAUDE_CONFIG_DIR"
        } else if self.directory.is_some() {
            "HOME/.claude"
        } else {
            "unavailable"
        }
    }

    /// Preserve the existing default-profile snapshot namespace; explicit
    /// profiles use their own directory so a diff cannot cross accounts.
    pub(crate) fn snapshot_namespace<'a>(&'a self, home: Option<&'a Path>) -> Option<&'a Path> {
        if self.explicit {
            self.directory()
        } else {
            home
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_profile_replaces_home_and_needs_no_home() {
        let selected = OsStr::new("/profiles/work");
        for home in [None, Some(Path::new("/home/default"))] {
            let profile = ClaudeProfile::resolve(home, Some(selected)).unwrap();
            assert_eq!(profile.directory(), Some(Path::new("/profiles/work")));
            assert_eq!(profile.source(), ENVIRONMENT_NAME);
            assert_eq!(profile.snapshot_namespace(home), profile.directory());
        }
    }

    #[test]
    fn absent_override_preserves_the_default_and_missing_home() {
        let home = Path::new("/home/default");
        let profile = ClaudeProfile::resolve(Some(home), None).unwrap();
        assert_eq!(
            profile.directory(),
            Some(Path::new("/home/default/.claude"))
        );
        assert_eq!(profile.source(), "HOME/.claude");
        assert_eq!(profile.snapshot_namespace(Some(home)), Some(home));
        assert_eq!(
            ClaudeProfile::resolve(None, None).unwrap().directory(),
            None
        );
    }

    #[test]
    fn invalid_explicit_profile_never_falls_back() {
        for value in [
            "",
            "relative",
            "~/profile",
            "/work/../default",
            "/work\nprofile",
            "/work\0profile",
            "/work\u{202e}profile",
        ] {
            assert!(
                ClaudeProfile::resolve(Some(Path::new("/home/default")), Some(OsStr::new(value)))
                    .is_err()
            );
        }
        let oversized = format!("/{}", "a".repeat(4096));
        assert!(ClaudeProfile::resolve(None, Some(OsStr::new(&oversized))).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(
                ClaudeProfile::resolve(None, Some(OsStr::from_bytes(b"/profile/\xff"))).is_err()
            );
        }
    }

    #[test]
    fn snapshot_is_exact_and_rejects_duplicate_overrides() {
        let value = (OsString::from(ENVIRONMENT_NAME), OsString::from("/profile"));
        assert_eq!(
            ClaudeProfile::from_snapshot(None, std::slice::from_ref(&value))
                .unwrap()
                .directory(),
            Some(Path::new("/profile"))
        );
        assert!(ClaudeProfile::from_snapshot(None, &[value.clone(), value]).is_err());
    }
}
