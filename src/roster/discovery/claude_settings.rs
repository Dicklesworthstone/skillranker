//! Restrict-only projection of the local Claude settings that affect skill
//! visibility. Unrelated settings are never retained or interpreted.

use super::DiscoveryError;
use crate::authorized_read::{AuthorizedRoot, AuthorizedRoots, ReadError};
use crate::limits::{CONFIG_FILE_BYTES, CONFIG_FILE_DEPTH};
use crate::privacy::WorkspaceRelativeRoot;
use crate::roster::InvocationName;
use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat::fstatat;
use std::collections::BTreeMap;
use std::path::Path;

/// Ordered so a narrower file scope can further restrict a skill but cannot
/// reopen one hidden by a different scope. Absence means no restriction.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ClaudeSkillSetting {
    NameOnly,
    UserOnly,
    Off,
}

pub(super) fn read(
    workspace: &Path,
    user_home: Option<&Path>,
    profile_directory: Option<&Path>,
    repository: Option<&Path>,
    checkpoint: &mut impl FnMut() -> Result<(), DiscoveryError>,
) -> Result<BTreeMap<String, ClaudeSkillSetting>, DiscoveryError> {
    let mut settings = BTreeMap::new();
    if let Some(directory) = profile_directory {
        merge_personal(directory, &mut settings, checkpoint)?;
    } else if let Some(home) = user_home {
        merge_scope(home, &["settings.json"], &mut settings, checkpoint)?;
    }
    merge_scope(
        workspace,
        &["settings.json", "settings.local.json"],
        &mut settings,
        checkpoint,
    )?;
    if let Some(root) = repository.filter(|root| *root != workspace) {
        merge_scope(root, &["settings.local.json"], &mut settings, checkpoint)?;
    }
    Ok(settings)
}

fn merge_personal(
    directory: &Path,
    settings: &mut BTreeMap<String, ClaudeSkillSetting>,
    checkpoint: &mut impl FnMut() -> Result<(), DiscoveryError>,
) -> Result<(), DiscoveryError> {
    checkpoint()?;
    let opened = AuthorizedRoot::open_absolute(directory);
    checkpoint()?;
    let root = match opened {
        Ok(root) => root,
        Err(ReadError::NotFound) => return Ok(()),
        Err(_) => return Err(DiscoveryError::InvalidSkillSettings),
    };
    // The personal profile itself is trusted, while a settings symlink must
    // stay within it. Project files retain their separate workspace boundary.
    let roots = AuthorizedRoots::single(
        root.try_clone()
            .map_err(|_| DiscoveryError::InvalidSkillSettings)?,
    );
    merge_files(&root, &roots, &["settings.json"], settings, checkpoint)
}

fn merge_scope(
    base: &Path,
    files: &[&str],
    settings: &mut BTreeMap<String, ClaudeSkillSetting>,
    checkpoint: &mut impl FnMut() -> Result<(), DiscoveryError>,
) -> Result<(), DiscoveryError> {
    checkpoint()?;
    let opened = AuthorizedRoot::open_absolute(base);
    checkpoint()?;
    let root = match opened {
        Ok(root) => root,
        Err(ReadError::NotFound) => return Ok(()),
        Err(_) => return Err(DiscoveryError::InvalidSkillSettings),
    };
    let present = fstatat(root.as_fd(), ".claude", AtFlags::AT_SYMLINK_NOFOLLOW);
    checkpoint()?;
    match present {
        Err(Errno::ENOENT) => return Ok(()),
        Err(_) => return Err(DiscoveryError::InvalidSkillSettings),
        Ok(_) => {}
    }
    let relative = WorkspaceRelativeRoot::parse(".claude").expect("fixed relative path");
    let directory = root.open_workspace_relative(&relative);
    checkpoint()?;
    let directory = directory.map_err(|_| DiscoveryError::InvalidSkillSettings)?;
    let roots = AuthorizedRoots::single(root);
    merge_files(&directory, &roots, files, settings, checkpoint)
}

fn merge_files(
    directory: &AuthorizedRoot,
    roots: &AuthorizedRoots,
    files: &[&str],
    settings: &mut BTreeMap<String, ClaudeSkillSetting>,
    checkpoint: &mut impl FnMut() -> Result<(), DiscoveryError>,
) -> Result<(), DiscoveryError> {
    for &name in files {
        // An absent optional file is normal, even inside a valid symlinked
        // config directory. An existing dangling or escaping link is an error.
        let present = fstatat(directory.as_fd(), name, AtFlags::AT_SYMLINK_NOFOLLOW);
        checkpoint()?;
        match present {
            Err(Errno::ENOENT) => continue,
            Err(_) => return Err(DiscoveryError::InvalidSkillSettings),
            Ok(_) => {}
        }
        let pending = roots.read_absolute(&directory.absolute_path().join(name), CONFIG_FILE_BYTES);
        checkpoint()?;
        let contents = pending.map_err(|_| DiscoveryError::InvalidSkillSettings)?;
        let parsed = merge_json(contents.bytes(), settings);
        checkpoint()?;
        parsed?;
    }
    Ok(())
}

fn merge_json(
    bytes: &[u8],
    settings: &mut BTreeMap<String, ClaudeSkillSetting>,
) -> Result<(), DiscoveryError> {
    let value = crate::evaluation::parse_bounded_json(bytes, CONFIG_FILE_DEPTH.max())
        .map_err(|_| DiscoveryError::InvalidSkillSettings)?;
    let object = value
        .as_object()
        .ok_or(DiscoveryError::InvalidSkillSettings)?;
    let Some(overrides) = object.get("skillOverrides") else {
        return Ok(());
    };
    let overrides = overrides
        .as_object()
        .ok_or(DiscoveryError::InvalidSkillSettings)?;
    for (name, value) in overrides {
        InvocationName::new(name.as_str()).map_err(|_| DiscoveryError::InvalidSkillSettings)?;
        let setting = match value.as_str() {
            Some("on") => continue,
            Some("name-only") => ClaudeSkillSetting::NameOnly,
            Some("user-invocable-only") => ClaudeSkillSetting::UserOnly,
            Some("off") => ClaudeSkillSetting::Off,
            _ => return Err(DiscoveryError::InvalidSkillSettings),
        };
        let entry = settings.entry(name.clone()).or_insert(setting);
        *entry = (*entry).max(setting);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, symlink};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fixture() -> PathBuf {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "sr-claude-settings-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed),
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        root
    }

    #[test]
    fn settings_ignore_other_fields_and_intersect_across_only_the_supported_scopes() {
        let root = fixture();
        let home = root.join("home");
        let repo = root.join("repo");
        let workspace = repo.join("packages/frontend");
        for path in [&home, &repo, &workspace] {
            fs::create_dir_all(path.join(".claude")).unwrap();
        }
        fs::write(
            home.join(".claude/settings.json"),
            br#"{"skillOverrides":{"deploy":"off","trace":"name-only","plain":"on"},"hooks":[]}"#,
        )
        .unwrap();
        fs::write(
            repo.join(".claude/settings.json"),
            br#"{"skillOverrides":{"unrelated-root-shared":"off"}}"#,
        )
        .unwrap();
        fs::write(
            repo.join(".claude/settings.local.json"),
            br#"{"skillOverrides":{"repo-local":"user-invocable-only"}}"#,
        )
        .unwrap();
        fs::write(
            workspace.join(".claude/settings.json"),
            br#"{"skillOverrides":{"deploy":"on","trace":"user-invocable-only"}}"#,
        )
        .unwrap();
        fs::write(
            workspace.join(".claude/settings.local.json"),
            br#"{"skillOverrides":{"trace":"name-only","local":"name-only"}}"#,
        )
        .unwrap();
        let settings = read(&workspace, Some(&home), None, Some(&repo), &mut || Ok(())).unwrap();
        assert_eq!(
            settings,
            BTreeMap::from([
                ("deploy".into(), ClaudeSkillSetting::Off),
                ("local".into(), ClaudeSkillSetting::NameOnly),
                ("repo-local".into(), ClaudeSkillSetting::UserOnly),
                ("trace".into(), ClaudeSkillSetting::UserOnly),
            ])
        );
        let unproven = read(&workspace, Some(&home), None, None, &mut || Ok(())).unwrap();
        assert!(!unproven.contains_key("repo-local"));
    }

    #[test]
    fn selected_profile_keeps_personal_and_project_authorities_separate() {
        let root = fixture();
        let home = root.join("home");
        let workspace = root.join("workspace");
        let profile = root.join("profile");
        for directory in [
            home.join(".claude"),
            workspace.join(".claude"),
            profile.clone(),
        ] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::write(
            home.join(".claude/settings.json"),
            br#"{"skillOverrides":{"default-only":"off","allowed":"off"}}"#,
        )
        .unwrap();
        fs::write(
            profile.join("settings.json"),
            br#"{"skillOverrides":{"allowed":"name-only"}}"#,
        )
        .unwrap();
        fs::write(
            workspace.join(".claude/settings.local.json"),
            br#"{"skillOverrides":{"project":"user-invocable-only"}}"#,
        )
        .unwrap();
        let settings = read(
            &workspace,
            Some(&home),
            Some(&profile),
            None,
            &mut || Ok(()),
        )
        .unwrap();
        assert_eq!(
            settings,
            BTreeMap::from([
                ("allowed".into(), ClaudeSkillSetting::NameOnly),
                ("project".into(), ClaudeSkillSetting::UserOnly),
            ])
        );
        let absent = root.join("absent-profile");
        let settings = read(&workspace, Some(&home), Some(&absent), None, &mut || Ok(())).unwrap();
        assert_eq!(
            settings.len(),
            1,
            "an absent profile cannot inherit default settings"
        );
        fs::write(profile.join("settings.json"), b"invalid").unwrap();
        assert_eq!(
            read(
                &workspace,
                Some(&home),
                Some(&profile),
                None,
                &mut || Ok(())
            ),
            Err(DiscoveryError::InvalidSkillSettings)
        );
    }

    #[test]
    fn personal_setting_links_cannot_escape_the_selected_profile() {
        let root = fixture();
        let profile = root.join("profile");
        fs::create_dir(&profile).unwrap();
        let foreign = root.join("foreign.json");
        fs::write(&foreign, b"{}").unwrap();
        symlink(&foreign, profile.join("settings.json")).unwrap();
        assert_eq!(
            read(&root, None, Some(&profile), None, &mut || Ok(())),
            Err(DiscoveryError::InvalidSkillSettings)
        );
    }

    #[test]
    fn invalid_documents_and_ambiguous_keys_cannot_open_up_a_skill() {
        for value in [
            r#"[]"#,
            r#"{"skillOverrides":null}"#,
            r#"{"skillOverrides":{"x":false}}"#,
            r#"{"skillOverrides":{"x":"unsupported"}}"#,
            r#"{"skillOverrides":{"x":"off","x":"on"}}"#,
            r#"{"skillOverrides":{"x":"off"},"skillOverrides":{}}"#,
            r#"{"skillOverrides":{},"unrelated":{"x":1,"x":2}}"#,
            r#"{"skillOverrides":{"":"off"}}"#,
            r#"{}{}"#,
        ] {
            assert_eq!(
                merge_json(value.as_bytes(), &mut BTreeMap::new()),
                Err(DiscoveryError::InvalidSkillSettings)
            );
        }
        let deep = format!(r#"{{"other":{}null{}}}"#, "[".repeat(40), "]".repeat(40));
        assert_eq!(
            merge_json(deep.as_bytes(), &mut BTreeMap::new()),
            Err(DiscoveryError::InvalidSkillSettings)
        );
    }

    #[test]
    fn missing_settings_are_optional_but_present_unusable_files_stop_planning() {
        let root = fixture();
        assert!(
            read(&root, None, None, None, &mut || Ok(()))
                .unwrap()
                .is_empty()
        );
        let directory = root.join(".claude");
        fs::create_dir(&directory).unwrap();
        let path = directory.join("settings.json");
        fs::write(&path, vec![b' '; CONFIG_FILE_BYTES.max() + 1]).unwrap();
        assert_eq!(
            read(&root, None, None, None, &mut || Ok(())),
            Err(DiscoveryError::InvalidSkillSettings)
        );
        fs::write(&path, b"{}").unwrap();
        assert!(
            read(&root, None, None, None, &mut || Ok(()))
                .unwrap()
                .is_empty()
        );
        let outside = fixture();
        fs::write(outside.join("foreign"), b"{}").unwrap();
        symlink(outside.join("foreign"), directory.join("settings.local.json")).unwrap();
        assert_eq!(
            read(&root, None, None, None, &mut || Ok(())),
            Err(DiscoveryError::InvalidSkillSettings)
        );
    }

    #[test]
    fn a_contained_config_directory_link_keeps_missing_files_optional() {
        let root = fixture();
        fs::create_dir(root.join("config")).unwrap();
        symlink("config", root.join(".claude")).unwrap();
        fs::write(
            root.join("config/settings.local.json"),
            br#"{"skillOverrides":{"private":"off"}}"#,
        )
        .unwrap();
        let settings = read(&root, None, None, None, &mut || Ok(())).unwrap();
        assert_eq!(settings.get("private"), Some(&ClaudeSkillSetting::Off));
        symlink("missing", root.join("config/settings.json")).unwrap();
        assert_eq!(
            read(&root, None, None, None, &mut || Ok(())),
            Err(DiscoveryError::InvalidSkillSettings)
        );
    }

    #[test]
    fn interruption_propagates_during_a_settings_read() {
        let root = fixture();
        fs::create_dir(root.join(".claude")).unwrap();
        fs::write(root.join(".claude/settings.json"), b"invalid").unwrap();
        for error in [DiscoveryError::Deadline, DiscoveryError::Cancelled] {
            let mut count = 0;
            let result = read(&root, None, None, None, &mut || {
                count += 1;
                if count == 3 {
                    Err(error)
                } else {
                    Ok(())
                }
            });
            assert_eq!(result, Err(error));
        }
    }
}
