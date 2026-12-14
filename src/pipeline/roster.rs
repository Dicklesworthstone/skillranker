//! Reload the same selected inventory at capture and publication boundaries.
use super::{
    PROVISIONAL_CLAUDE_CONTRACT, PROVISIONAL_CONFIGURED_CONTRACT, PipelineFailure, failure,
};
use crate::identity::HarnessId;
use crate::identity::SkillId;
use crate::output::ErrorKind;
use crate::privacy::SkillRoot;
use crate::roster::Visibility;
use crate::roster::discovery::{
    DiscoveryError, DiscoveryPlan, claude_code_plan_for_profile_checkpoint, configured_roots_plan,
};
use crate::roster::import::{ImportError, import_authorized, read_roster_file};
use crate::roster::resolution::{
    ResolutionError, ResolvedRoster, resolve_claude_plan, resolve_claude_plan_concurrent,
};
use crate::roster::revalidation::{Dependencies, RevalidationError, capture, revalidate};
use crate::runtime::EntryClock;
use asupersync::Cx;
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) struct Source<'a> {
    pub workspace: &'a Path,
    pub home: Option<&'a Path>,
    /// Trusted personal Claude override captured at invocation entry.
    pub claude_profile: Option<&'a Path>,
    pub manifest: Option<&'a Path>,
    /// Effective `roster.roots`, inspected like `sr roster` does.
    pub configured: &'a [SkillRoot],
    /// The session's actual harness. Other harnesses use configured roots only.
    pub harness: &'a HarnessId,
}

impl Source<'_> {
    pub(crate) async fn load_concurrent(
        &self,
        cx: &Cx,
        clock: &EntryClock,
    ) -> Result<ResolvedRoster, PipelineFailure> {
        enum Prepared {
            Manifest(ResolvedRoster),
            Discovery(DiscoveryPlan),
        }
        let workspace = self.workspace.to_owned();
        let home = self.home.map(Path::to_owned);
        let claude_profile = self.claude_profile.map(Path::to_owned);
        let manifest = self.manifest.map(Path::to_owned);
        let configured = self.configured.to_vec();
        let harness = self.harness.clone();
        let work_cx = cx.clone();
        let work_clock = *clock;
        let prepared = crate::blocking::run_blocking_leaf_async(
            *clock,
            cx,
            crate::blocking::BlockingLeafKind::Filesystem,
            false,
            move || {
                let source = Source {
                    workspace: &workspace,
                    home: home.as_deref(),
                    claude_profile: claude_profile.as_deref(),
                    manifest: manifest.as_deref(),
                    configured: &configured,
                    harness: &harness,
                };
                if source.manifest.is_some() {
                    source.load(&work_cx, &work_clock).map(Prepared::Manifest)
                } else {
                    source.plan(&work_cx, &work_clock).map(Prepared::Discovery)
                }
            },
        )
        .await
        .map_err(|error| match error {
            crate::runtime::RuntimeError::Cancelled => resolution_error(ResolutionError::Cancelled),
            crate::runtime::RuntimeError::Deadline(_)
            | crate::runtime::RuntimeError::LateResultSuppressed => {
                validation_error(RevalidationError::Deadline)
            }
            _ => failure(
                ErrorKind::UnusableRoster,
                "Roster blocking pool unavailable",
            ),
        })?
        .value?;
        match prepared {
            Prepared::Manifest(roster) => Ok(roster),
            Prepared::Discovery(plan) => {
                resolve_claude_plan_concurrent(plan, BTreeMap::new(), cx, *clock)
                    .await
                    .map_err(resolution_error)
            }
        }
    }

    fn plan(&self, cx: &Cx, clock: &EntryClock) -> Result<DiscoveryPlan, PipelineFailure> {
        clock
            .admit_new_work()
            .map_err(|_| validation_error(RevalidationError::Deadline))?;
        if cx.is_cancel_requested() {
            return Err(resolution_error(ResolutionError::Cancelled));
        }
        // A manifest replaces enumeration, not the selected harness or its
        // authorized roots. Portable normalized inputs and manual native
        // adapters share the same explicitly configured direct-file contract.
        if self.harness.as_str() != crate::adapter::CLAUDE_CODE_ID {
            if self.configured.is_empty() {
                return Err(failure(
                    ErrorKind::UnusableRoster,
                    "This harness requires explicitly configured roster.roots, including when using --roster",
                ));
            }
            return configured_roots_plan(
                self.workspace,
                self.harness,
                Visibility::Verified {
                    contract_version: PROVISIONAL_CONFIGURED_CONTRACT.into(),
                },
                self.configured,
            )
            .map_err(|_| {
                failure(
                    ErrorKind::UnusableRoster,
                    "Failed to create roster source plan",
                )
            });
        }
        claude_code_plan_for_profile_checkpoint(
            self.workspace,
            self.home,
            self.claude_profile,
            Visibility::Verified {
                contract_version: PROVISIONAL_CLAUDE_CONTRACT.into(),
            },
            self.configured,
            || {
                if cx.is_cancel_requested() {
                    return Err(DiscoveryError::Cancelled);
                }
                clock.admit_new_work().map_err(|_| DiscoveryError::Deadline)
            },
        )
        .map_err(|error| match error {
            DiscoveryError::Deadline => validation_error(RevalidationError::Deadline),
            DiscoveryError::Cancelled => resolution_error(ResolutionError::Cancelled),
            _ => failure(
                ErrorKind::UnusableRoster,
                "Failed to create roster source plan",
            ),
        })
    }

    pub(super) fn load(
        &self,
        cx: &Cx,
        clock: &EntryClock,
    ) -> Result<ResolvedRoster, PipelineFailure> {
        clock
            .admit_new_work()
            .map_err(|_| validation_error(RevalidationError::Deadline))?;
        let plan = self.plan(cx, clock)?;
        let overrides = BTreeMap::new();
        match self.manifest {
            Some(path) => {
                let path = if path.is_absolute() {
                    path.to_owned()
                } else {
                    self.workspace.join(path)
                };
                let bytes = read_roster_file(&path).map_err(import_error)?;
                import_authorized(&bytes, &plan, &overrides, cx, clock).map_err(import_error)
            }
            None => resolve_claude_plan(&plan, &overrides, cx, clock).map_err(resolution_error),
        }
    }

    /// Re-open the selected Claude settings at the provider's pre-send
    /// boundary. The initial map can be empty: a newly created override can
    /// revoke disclosure of a skill already present in the prepared request.
    pub(super) fn validate_provider_settings(
        &self,
        captured: &ResolvedRoster,
        invocation: &crate::runtime::ProcessInvocation,
        cx: &Cx,
        clock: &EntryClock,
    ) -> Result<(), PipelineFailure> {
        if self.harness.as_str() != crate::adapter::CLAUDE_CODE_ID {
            return Ok(());
        }
        let workspace = self.workspace.to_owned();
        let home = self.home.map(Path::to_owned);
        let claude_profile = self.claude_profile.map(Path::to_owned);
        let work_cx = cx.clone();
        let work_clock = *clock;
        let current = crate::blocking::run_blocking_leaf_with_clock(
            invocation,
            work_clock,
            cx,
            crate::blocking::BlockingLeafKind::Filesystem,
            false,
            move || {
                crate::roster::discovery::current_claude_settings(
                    &workspace,
                    home.as_deref(),
                    claude_profile.as_deref(),
                    || {
                        if work_cx.is_cancel_requested() {
                            return Err(DiscoveryError::Cancelled);
                        }
                        work_clock.admit_new_work().map_err(|_| DiscoveryError::Deadline)
                    },
                )
            },
        )
        .map_err(|error| match error {
            crate::runtime::RuntimeError::Cancelled
            | crate::runtime::RuntimeError::Deadline(_)
            | crate::runtime::RuntimeError::LateResultSuppressed => {
                validation_error(RevalidationError::Deadline)
            }
            _ => failure(ErrorKind::IncompleteRoster, "Could not recheck Claude skill settings"),
        })?
        .value
        .map_err(|error| match error {
            DiscoveryError::Deadline | DiscoveryError::Cancelled => {
                validation_error(RevalidationError::Deadline)
            }
            _ => failure(ErrorKind::IncompleteRoster, "Could not recheck Claude skill settings"),
        })?;
        if &current != captured.claude_settings() {
            return Err(failure(
                ErrorKind::RosterChanged,
                "Claude skill settings changed before the provider attempt",
            ));
        }
        Ok(())
    }

    pub(super) async fn validate_concurrent(
        &self,
        captured: &Dependencies,
        cx: &Cx,
        clock: &EntryClock,
    ) -> Result<(), PipelineFailure> {
        // Re-open both the manifest and adapter roots; old open descriptors
        // cannot establish that a replacement still has the same authority.
        let fresh = self.load_concurrent(cx, clock).await?;
        revalidate(captured, &fresh, clock).map_err(validation_error)?;
        Ok(())
    }
}

fn resolution_error(error: ResolutionError) -> PipelineFailure {
    if error == ResolutionError::Deadline {
        validation_error(RevalidationError::Deadline)
    } else {
        failure(
            ErrorKind::UnusableRoster,
            format!("Failed to resolve roster: {error:?}"),
        )
    }
}

pub(super) fn capture_dependencies<'a>(
    roster: &ResolvedRoster,
    content: impl IntoIterator<Item = &'a SkillId>,
    clock: &EntryClock,
) -> Result<Dependencies, PipelineFailure> {
    capture(roster, content, clock).map_err(validation_error)
}

fn import_error(error: ImportError) -> PipelineFailure {
    if matches!(
        error,
        ImportError::Deadline | ImportError::Resolution(ResolutionError::Deadline)
    ) {
        validation_error(RevalidationError::Deadline)
    } else {
        failure(
            ErrorKind::UnusableRoster,
            format!("Failed to import roster: {error}"),
        )
    }
}

fn validation_error(error: RevalidationError) -> PipelineFailure {
    match error {
        RevalidationError::Changed => failure(
            ErrorKind::RosterChanged,
            "Roster changed before publication",
        ),
        RevalidationError::Incomplete => failure(
            ErrorKind::IncompleteRoster,
            "Roster scope incomplete during revalidation",
        ),
        RevalidationError::Deadline => failure(
            ErrorKind::Timeout,
            "Deadline exceeded during roster validation",
        ),
        other => failure(
            ErrorKind::UnusableRoster,
            format!("Roster validation failed: {other:?}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::DurationMillis;
    use crate::roster::resolution::ExactResolution;
    use crate::runtime::ProcessInvocation;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        clock: EntryClock,
        invocation: ProcessInvocation,
        harness: HarnessId,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "sr-publication-roster-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir_all(&root).unwrap();
            let clock = EntryClock::capture_with(
                DurationMillis::new("test", 30_000, 30_000).unwrap(),
                DurationMillis::new("cleanup", 200, 30_000).unwrap(),
            )
            .unwrap();
            let invocation = ProcessInvocation::from_clock(clock).unwrap();
            let fixture = Self {
                root,
                clock,
                invocation,
                harness: HarnessId::new(crate::adapter::CLAUDE_CODE_ID).unwrap(),
            };
            fixture.skill(
                "alpha",
                "disable-model-invocation: true\n",
                "Original body.",
            );
            fixture.skill("beta", "", "Unrelated body.");
            fixture
        }

        fn source(&self, manifest: bool) -> Source<'_> {
            Source {
                workspace: &self.root,
                home: None,
                claude_profile: None,
                manifest: manifest.then_some(Path::new("roster.json")),
                configured: &[],
                harness: &self.harness,
            }
        }

        fn skill(&self, name: &str, flags: &str, body: &str) {
            let dir = self.root.join(".claude/skills").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: Help review Rust code\n{flags}---\n{body}\n"
                ),
            )
            .unwrap();
        }

        fn manifest(&self, names: &[&str]) {
            let records: Vec<_> = names
                .iter()
                .map(|name| {
                    json!({
                        "source": "claude_code.project", "path": format!("{name}/SKILL.md")
                    })
                })
                .collect();
            fs::write(
                self.root.join("roster.json"),
                serde_json::to_vec(&json!({
                    "schema": "sr.roster.v1", "harness": "claude_code",
                    "mode": "authorized_files", "skills": records
                }))
                .unwrap(),
            )
            .unwrap();
        }

        fn capture(&self, manifest: bool) -> Dependencies {
            let cx = self.invocation.request_cx().unwrap();
            let roster = self.source(manifest).load(&cx, &self.clock).unwrap();
            let id = match roster.exact_name("alpha") {
                ExactResolution::Resolved { id, .. } => id,
                other => panic!("alpha must resolve, including manual-only: {other:?}"),
            };
            capture_dependencies(&roster, [id], &self.clock).unwrap()
        }

        fn validate(&self, manifest: bool, captured: &Dependencies) -> Result<(), PipelineFailure> {
            self.invocation
                .runtime()
                .block_on(self.source(manifest).validate_concurrent(
                    captured,
                    &self.invocation.request_cx().unwrap(),
                    &self.clock,
                ))
        }
    }

    #[test]
    fn selected_profile_settings_are_rechecked_before_provider_admission() {
        for manifest in [false, true] {
            let fixture = Fixture::new();
            fixture.manifest(&["alpha"]);
            let home = fixture.root.join("default-home");
            let profile = fixture.root.join("selected-profile");
            fs::create_dir_all(home.join(".claude")).unwrap();
            fs::create_dir(&profile).unwrap();
            fs::write(
                home.join(".claude/settings.json"),
                b"invalid default profile",
            )
            .unwrap();
            let cx = fixture.invocation.request_cx().unwrap();
            let source = Source {
                home: Some(&home),
                claude_profile: Some(&profile),
                ..fixture.source(manifest)
            };
            let roster = source.load(&cx, &fixture.clock).unwrap();
            let check = || {
                source.validate_provider_settings(&roster, &fixture.invocation, &cx, &fixture.clock)
            };
            assert_eq!(check(), Ok(()));
            fs::write(
                profile.join("settings.json"),
                br#"{"skillOverrides":{"alpha":"off"}}"#,
            )
            .unwrap();
            assert_eq!(check().unwrap_err().1, "roster-changed");
            fs::write(profile.join("settings.json"), b"invalid selected profile").unwrap();
            assert_eq!(check().unwrap_err().1, "incomplete-roster");
        }
    }

    #[test]
    fn changed_claude_settings_stop_manifest_and_discovered_sends_but_skip_other_harnesses() {
        for manifest in [false, true] {
            let fixture = Fixture::new();
            fixture.manifest(&["alpha"]);
            let cx = fixture.invocation.request_cx().unwrap();
            let source = fixture.source(manifest);
            let roster = source.load(&cx, &fixture.clock).unwrap();
            let check = || {
                source.validate_provider_settings(&roster, &fixture.invocation, &cx, &fixture.clock)
            };
            assert!(roster.claude_settings().is_empty());
            assert_eq!(check(), Ok(()));
            let path = fixture.root.join(".claude/settings.local.json");
            fs::write(&path, br#"{"skillOverrides":{"alpha":"off"}}"#).unwrap();
            assert_eq!(check().unwrap_err().1, "roster-changed");
            fs::write(&path, b"{").unwrap();
            assert_eq!(check().unwrap_err().1, "incomplete-roster");

            // Even an unreadable Claude policy has no authority over this
            // separately selected harness and must not block its provider.
            let harness = HarnessId::new("normalized").unwrap();
            let other = Source { harness: &harness, ..fixture.source(manifest) };
            assert_eq!(
                other.validate_provider_settings(&roster, &fixture.invocation, &cx, &fixture.clock),
                Ok(())
            );
        }
    }

    #[test]
    fn explicit_target_content_and_restrictions_are_revalidated() {
        for manifest in [false, true] {
            for change_restriction in [false, true] {
                let f = Fixture::new();
                f.manifest(&["alpha"]);
                let captured = f.capture(manifest);
                assert_eq!(f.validate(manifest, &captured), Ok(()));
                if change_restriction {
                    f.skill(
                        "alpha",
                        "disable-model-invocation: true\nuser-invocable: false\n",
                        "Original body.",
                    );
                } else {
                    f.skill(
                        "alpha",
                        "disable-model-invocation: true\n",
                        "Modified body.",
                    );
                }
                assert_eq!(
                    f.validate(manifest, &captured).unwrap_err().1,
                    "roster-changed"
                );
            }
        }
    }

    #[test]
    fn imported_subset_is_not_replaced_by_filesystem_discovery() {
        let f = Fixture::new();
        f.manifest(&["alpha"]);
        let captured = f.capture(true);
        assert_eq!(f.validate(true, &captured), Ok(()));
        f.skill("beta", "user-invocable: false\n", "Changed unlisted skill.");
        f.skill("gamma", "", "New unlisted skill.");
        assert_eq!(f.validate(true, &captured), Ok(()));
        f.manifest(&["alpha", "gamma"]);
        assert_eq!(f.validate(true, &captured).unwrap_err().1, "roster-changed");
    }

    #[test]
    fn discovered_membership_is_revalidated() {
        let f = Fixture::new();
        let captured = f.capture(false);
        assert_eq!(f.validate(false, &captured), Ok(()));
        f.skill("gamma", "", "New discovered skill.");
        assert_eq!(
            f.validate(false, &captured).unwrap_err().1,
            "roster-changed"
        );
    }

    #[test]
    fn replaced_manifest_cannot_fall_back_to_discovery() {
        let f = Fixture::new();
        f.manifest(&["alpha"]);
        let captured = f.capture(true);
        fs::write(f.root.join("roster.json"), b"not json").unwrap();
        assert_eq!(
            f.validate(true, &captured).unwrap_err().1,
            "unusable-roster"
        );
    }

    #[test]
    fn publication_validation_cannot_extend_the_deadline() {
        let f = Fixture::new();
        let captured = f.capture(false);
        let expired = EntryClock::capture_with(
            DurationMillis::new("test", 2, 30_000).unwrap(),
            DurationMillis::new("cleanup", 1, 30_000).unwrap(),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let failure = f
            .invocation
            .runtime()
            .block_on(f.source(false).validate_concurrent(
                &captured,
                &f.invocation.request_cx().unwrap(),
                &expired,
            ))
            .unwrap_err();
        assert_eq!((failure.0, failure.1), (6, "timeout"));
    }

    #[test]
    fn configured_scope_revalidates_without_importing_another_harness_inventory() {
        let mut f = Fixture::new();
        f.harness = HarnessId::new("normalized").unwrap();
        fs::create_dir_all(f.root.join("custom/alpha")).unwrap();
        fs::write(
            f.root.join("custom/alpha/SKILL.md"),
            "---\nname: alpha\ndescription: Review Rust tests\n---\nReview tests.\n",
        )
        .unwrap();
        let configured = [SkillRoot::WorkspaceRelative(
            crate::privacy::WorkspaceRelativeRoot::parse("custom").unwrap(),
        )];
        let source = Source {
            configured: &configured,
            ..f.source(false)
        };
        let cx = f.invocation.request_cx().unwrap();
        let roster = source.load(&cx, &f.clock).unwrap();
        assert_eq!(source.plan(&cx, &f.clock).unwrap().harness(), &f.harness);
        assert_eq!(roster.skills().len(), 1);
        assert!(
            roster.is_partial(),
            "the undeclared harness inventory stays unknown"
        );
        let id = match roster.exact_name("alpha") {
            ExactResolution::Resolved { id, .. } => id,
            other => panic!("configured alpha must resolve: {other:?}"),
        };
        let captured = capture_dependencies(&roster, [id], &f.clock).unwrap();
        let validate = || {
            f.invocation
                .runtime()
                .block_on(source.validate_concurrent(&captured, &cx, &f.clock))
        };
        assert_eq!(validate(), Ok(()));
        f.skill("gamma", "", "Outside the selected roots.");
        assert_eq!(validate(), Ok(()));
        fs::create_dir_all(f.root.join("custom/beta")).unwrap();
        fs::write(
            f.root.join("custom/beta/SKILL.md"),
            "---\nname: beta\ndescription: Added candidate\n---\nNew candidate.\n",
        )
        .unwrap();
        assert_eq!(validate().unwrap_err().1, "roster-changed");
    }
}
