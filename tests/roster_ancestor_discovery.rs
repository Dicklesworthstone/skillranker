#![cfg(unix)]
//! Real filesystem and CLI coverage of bounded Claude project ancestors.
//! Fixtures are retained for inspection; no Git subprocess is needed.

use serde_json::{Value, json};
use skillranker::limits::{DurationMillis, LimitUnit, ResourceLimit, SKILL_FILE_BYTES};
use skillranker::roster::Visibility;
use skillranker::roster::discovery::{
    CLAUDE_PROJECT_SOURCE, CLAUDE_USER_SOURCE, Diagnostic, Discovery, DiscoveryError,
    DiscoveryLimits, MAX_CLAUDE_ANCESTOR_LEVELS, MAX_ROOT_DEPTH, claude_code_plan,
    claude_code_plan_with_roots_checkpoint,
};
use skillranker::roster::import::{ImportError, RecordProblem, import_authorized};
use skillranker::roster::resolution::{
    ExactResolution, ResolutionError, ResolvedRoster, resolve_claude_plan,
};
use skillranker::roster::revalidation::{RevalidationError, capture, revalidate_claude};
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const ANCESTOR_SOURCE: &str = "claude_code.project-ancestors";

struct Fixture {
    root: PathBuf,
    repository: PathBuf,
    middle: PathBuf,
    workspace: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new(repository_marker: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "sr-ancestor-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let repository = root.join("repository");
        let middle = repository.join("packages");
        let workspace = middle.join("frontend");
        let home = root.join("home");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&home).unwrap();
        if repository_marker {
            fs::create_dir(repository.join(".git")).unwrap();
        }
        Self {
            root,
            repository,
            middle,
            workspace,
            home,
        }
    }

    fn discovery(&self) -> Discovery {
        claude_code_plan(&self.workspace, Some(&self.home), verified())
            .unwrap()
            .discover()
    }

    fn resolve(&self, cx: &asupersync::Cx, clock: &EntryClock) -> ResolvedRoster {
        resolve_claude_plan(
            &claude_code_plan(&self.workspace, Some(&self.home), verified()).unwrap(),
            &BTreeMap::new(),
            cx,
            clock,
        )
        .unwrap()
    }

    fn run(&self, arguments: &[&str]) -> (Output, Value) {
        let output = Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .current_dir(&self.workspace)
            .args(arguments)
            .output()
            .unwrap();
        let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "invalid JSON: {error}; stdout: {}; stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, value)
    }

    fn context(&self) {
        fs::write(
            self.workspace.join("context.json"),
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "harness": "claude_code",
                "producer_id": "ancestor-discovery-regression",
                "workspace_root": self.workspace.to_string_lossy(),
                "session_id": "ancestor-session",
                "agent_id": null,
                "branch_id": null,
                "context_epoch": null,
                "current_request": {
                    "event_id": "request-1",
                    "text": "Help repair the frontend tests.",
                    "attachments_omitted": false,
                    "essential_attachment_missing": false
                },
                "events": [],
                "explicit_skill_references": [],
                "supplied_loads": []
            }))
            .unwrap(),
        )
        .unwrap();
    }
}

fn verified() -> Visibility {
    Visibility::Verified {
        contract_version: "test-claude-ancestors-v1".into(),
    }
}

fn invocation() -> (EntryClock, ProcessInvocation, asupersync::Cx) {
    let clock = EntryClock::capture_with(
        DurationMillis::new("test_total", 30_000, 30_000).unwrap(),
        DurationMillis::new("test_cleanup", 200, 30_000).unwrap(),
    )
    .unwrap();
    let runtime = ProcessInvocation::from_clock(clock).unwrap();
    let cx = runtime.request_cx().unwrap();
    (clock, runtime, cx)
}

fn write_skill(directory: &Path, name: &str, contents: &str) -> PathBuf {
    let path = directory.join(".claude/skills").join(name).join("SKILL.md");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    path
}

fn skill(directory: &Path, name: &str) -> PathBuf {
    write_skill(
        directory,
        name,
        &format!("---\ndescription: Helps with {name} work.\n---\nBody for {name}.\n"),
    )
}

fn paths(discovery: &Discovery) -> BTreeSet<PathBuf> {
    discovery
        .candidates()
        .iter()
        .map(|candidate| candidate.path().as_path().to_path_buf())
        .collect()
}

fn ancestor_unknown(discovery: &Discovery) -> bool {
    discovery.diagnostics().iter().any(|diagnostic| {
        matches!(
            diagnostic,
            Diagnostic::SourceNotEnumerated(source) if source.as_str() == ANCESTOR_SOURCE
        )
    })
}

fn advice_names(roster: &ResolvedRoster) -> BTreeSet<String> {
    roster
        .advisory()
        .map(|skill| skill.binding.invocation.as_str().to_owned())
        .collect()
}

#[test]
fn nested_start_discovers_unique_ancestors_and_keeps_stable_source_identity() {
    let fixture = Fixture::new(true);
    let root = skill(&fixture.repository, "root-workflow");
    let middle = skill(&fixture.middle, "package-workflow");
    let local = skill(&fixture.workspace, "frontend-workflow");
    // Existence outside the ancestor chain does not establish visibility.
    skill(&fixture.root, "outside-repository");
    skill(&fixture.repository.join("sibling"), "sibling-workflow");
    skill(&fixture.workspace.join("child"), "unvisited-child");
    let unrelated = fixture.repository.join(".codex/skills/codex-only");
    fs::create_dir_all(&unrelated).unwrap();
    fs::write(unrelated.join("SKILL.md"), "# Unrelated\n\nBody.").unwrap();

    let discovered = fixture.discovery();
    assert_eq!(
        paths(&discovered),
        BTreeSet::from([root.clone(), middle.clone(), local.clone()])
    );
    assert!(!ancestor_unknown(&discovered));
    let sources: BTreeMap<_, _> = discovered
        .candidates()
        .iter()
        .map(|candidate| {
            (
                candidate.path().as_path().to_path_buf(),
                candidate.source().as_str().to_owned(),
            )
        })
        .collect();
    assert_eq!(sources[&local], CLAUDE_PROJECT_SOURCE);
    for path in [&root, &middle] {
        assert!(sources[path].starts_with("claude_code.project-ancestor."));
        assert!(!sources[path].contains("packages"));
    }
    assert_ne!(sources[&root], sources[&middle]);

    // A source that remains an ancestor keeps its identity across deep starts.
    // The current directory retains the legacy project source for old manifests.
    let alternate = fixture.middle.join("backend");
    fs::create_dir(&alternate).unwrap();
    let parent = claude_code_plan(&alternate, None, verified())
        .unwrap()
        .discover();
    for candidate in parent.candidates() {
        assert_eq!(
            candidate.source().as_str(),
            sources[candidate.path().as_path()]
        );
    }
    let (clock, runtime, cx) = invocation();
    let roster = fixture.resolve(&cx, &clock);
    assert_eq!(
        advice_names(&roster),
        BTreeSet::from([
            "frontend-workflow".to_owned(),
            "package-workflow".to_owned(),
            "root-workflow".to_owned(),
        ])
    );
    assert!(runtime.shutdown());
}

#[test]
fn personal_precedence_and_manual_restrictions_cover_all_project_ancestors() {
    let fixture = Fixture::new(true);
    let projects: Vec<_> = [&fixture.repository, &fixture.middle, &fixture.workspace]
        .into_iter()
        .map(|directory| skill(directory, "review"))
        .collect();
    let personal = write_skill(
        &fixture.home,
        "review",
        "---\ndescription: Personal review.\ndisable-model-invocation: true\n---\nBody.\n",
    );
    skill(&fixture.middle, "inspect");
    let discovered = fixture.discovery();
    let personal_priority = discovered
        .candidates()
        .iter()
        .find(|candidate| candidate.source().as_str() == CLAUDE_USER_SOURCE)
        .unwrap()
        .priority();
    let project_priorities: BTreeSet<_> = discovered
        .candidates()
        .iter()
        .filter(|candidate| candidate.source().as_str() != CLAUDE_USER_SOURCE)
        .map(|candidate| candidate.priority())
        .collect();
    assert_eq!(project_priorities.len(), 1);
    assert!(
        project_priorities
            .iter()
            .all(|priority| *priority < personal_priority)
    );

    let (clock, runtime, cx) = invocation();
    let roster = fixture.resolve(&cx, &clock);
    assert!(matches!(
        roster.exact_file(&personal, "review"),
        ExactResolution::Resolved {
            kind: skillranker::roster::InvocationKind::ManualOnly,
            ..
        }
    ));
    for path in projects {
        assert_eq!(
            roster.exact_file(&path, "review"),
            ExactResolution::Shadowed
        );
    }
    assert_eq!(
        advice_names(&roster),
        BTreeSet::from(["inspect".to_owned()])
    );
    assert!(runtime.shutdown());
}

#[test]
fn nearest_repository_and_worktree_markers_stop_ancestor_discovery() {
    for linked_worktree in [false, true] {
        let fixture = Fixture::new(true);
        skill(&fixture.repository, "outer-project");
        let marker = fixture.middle.join(".git");
        if linked_worktree {
            // The target is deliberately outside this worktree. A .git file is
            // a boundary, not authorization to read the main checkout's skills.
            fs::write(
                &marker,
                format!("gitdir: {}\n", fixture.repository.join(".git").display()),
            )
            .unwrap();
        } else {
            fs::create_dir(&marker).unwrap();
        }
        let nested = skill(&fixture.middle, "nested-project");
        let local = skill(&fixture.workspace, "local-project");
        let discovered = fixture.discovery();
        assert_eq!(paths(&discovered), BTreeSet::from([nested, local]));
        assert!(!ancestor_unknown(&discovered));
    }
}

#[test]
fn absent_or_symlinked_boundary_keeps_only_current_project_authority() {
    for symlinked_marker in [false, true] {
        // A symlink before a genuine outer marker must stop the search, not
        // merely be skipped on the way to that marker.
        let fixture = Fixture::new(symlinked_marker);
        skill(&fixture.repository, "unproven-root");
        skill(&fixture.middle, "unproven-parent");
        let local = skill(&fixture.workspace, "local-project");
        if symlinked_marker {
            let target = fixture.root.join("external-git");
            fs::create_dir(&target).unwrap();
            symlink(&target, fixture.middle.join(".git")).unwrap();
        }
        let discovered = fixture.discovery();
        assert_eq!(paths(&discovered), BTreeSet::from([local]));
        assert!(discovered.is_partial());
        assert!(ancestor_unknown(&discovered));
        let (clock, runtime, cx) = invocation();
        let roster = fixture.resolve(&cx, &clock);
        assert_eq!(
            advice_names(&roster),
            BTreeSet::from(["local-project".to_owned()])
        );
        assert_eq!(roster.exact_name("unproven-root"), ExactResolution::Missing);
        assert_eq!(
            roster.exact_name("unproven-parent"),
            ExactResolution::Missing
        );
        assert!(runtime.shutdown());
    }
}

#[test]
fn ancestor_level_ceiling_has_a_successful_last_level_and_safe_overflow() {
    let fixture = Fixture::new(true);
    let root = skill(&fixture.repository, "root-project");
    let mut within = fixture.repository.clone();
    for _ in 1..MAX_CLAUDE_ANCESTOR_LEVELS {
        within.push("d");
    }
    fs::create_dir_all(&within).unwrap();
    let last = skill(&within, "last-supported");
    let complete = claude_code_plan(&within, None, verified())
        .unwrap()
        .discover();
    assert_eq!(paths(&complete), BTreeSet::from([root, last]));
    assert!(!ancestor_unknown(&complete));

    let beyond = within.join("one-more");
    fs::create_dir(&beyond).unwrap();
    let current = skill(&beyond, "current-only");
    let partial = claude_code_plan(&beyond, None, verified())
        .unwrap()
        .discover();
    assert_eq!(paths(&partial), BTreeSet::from([current]));
    assert!(ancestor_unknown(&partial));
}

#[test]
fn symlinked_starting_directory_keeps_its_current_root_without_ancestor_authority() {
    let fixture = Fixture::new(true);
    skill(&fixture.repository, "root-helper");
    skill(&fixture.middle, "parent-helper");
    let local = skill(&fixture.workspace, "local-helper");
    let linked = fixture.root.join("linked-workspace");
    symlink(&fixture.workspace, &linked).unwrap();

    let plan = claude_code_plan(&linked, None, verified()).unwrap();
    let discovered = plan.discover();
    let linked_skill = linked.join(".claude/skills/local-helper/SKILL.md");
    assert_eq!(paths(&discovered), BTreeSet::from([linked_skill.clone()]));
    assert!(ancestor_unknown(&discovered));
    assert_eq!(plan.roots().len(), 1);
    assert_eq!(
        plan.roots()[0].spec().source().as_str(),
        CLAUDE_PROJECT_SOURCE
    );
    assert_eq!(fs::read(linked_skill).unwrap(), fs::read(local).unwrap());
}

#[test]
fn nonexistent_starting_directory_does_not_authorize_existing_ancestors() {
    let fixture = Fixture::new(true);
    skill(&fixture.repository, "root-helper");
    skill(&fixture.middle, "parent-helper");
    let missing = fixture.middle.join("does-not-exist");
    let plan = claude_code_plan(&missing, None, verified()).unwrap();
    let discovered = plan.discover();
    assert!(discovered.candidates().is_empty());
    assert!(plan.roots().is_empty());
    assert!(ancestor_unknown(&discovered));
    assert!(
        plan.missing()
            .iter()
            .any(|source| source.as_str() == CLAUDE_PROJECT_SOURCE)
    );
    assert!(!missing.exists());
}

#[test]
fn planner_propagates_checkpoint_refusal_at_entry_and_during_ancestor_scan() {
    let fixture = Fixture::new(true);
    skill(&fixture.repository, "root-helper");
    skill(&fixture.middle, "parent-helper");
    skill(&fixture.workspace, "local-helper");
    let mut completed_checks = 0;
    let complete =
        claude_code_plan_with_roots_checkpoint(&fixture.workspace, None, verified(), &[], || {
            completed_checks += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(complete.discover().candidates().len(), 3);
    assert!(completed_checks > 8);

    for failure in [DiscoveryError::Deadline, DiscoveryError::Cancelled] {
        for stop_after in [1, 8] {
            let mut checks = 0;
            let result = claude_code_plan_with_roots_checkpoint(
                &fixture.workspace,
                None,
                verified(),
                &[],
                || {
                    checks += 1;
                    if checks == stop_after {
                        Err(failure)
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(result.unwrap_err(), failure);
            assert_eq!(checks, stop_after, "no further work after refusal");
        }
    }
}

#[test]
fn ambiguous_ancestor_names_are_withheld_without_inventing_invocations() {
    let fixture = Fixture::new(true);
    skill(&fixture.repository, "deploy");
    skill(&fixture.workspace, "deploy");
    skill(&fixture.repository, "root-unique");
    skill(&fixture.workspace, "local-unique");
    let (clock, runtime, cx) = invocation();
    let roster = fixture.resolve(&cx, &clock);
    assert_eq!(roster.exact_name("deploy"), ExactResolution::Ambiguous);
    assert_eq!(
        roster.exact_name("packages/frontend:deploy"),
        ExactResolution::Missing
    );
    assert_eq!(
        advice_names(&roster),
        BTreeSet::from(["local-unique".to_owned(), "root-unique".to_owned()])
    );
    assert!(runtime.shutdown());
}

#[test]
fn rejected_ancestor_definition_cannot_promote_a_same_named_local_skill() {
    for oversized in [false, true] {
        let fixture = Fixture::new(true);
        let contents = if oversized {
            "x".repeat(SKILL_FILE_BYTES.max() + 1)
        } else {
            "---\nname: first\nname: duplicate\n---\nMalformed.\n".to_owned()
        };
        write_skill(&fixture.repository, "review", &contents);
        skill(&fixture.workspace, "review");
        skill(&fixture.workspace, "valid-sibling");
        let (clock, runtime, cx) = invocation();
        let roster = fixture.resolve(&cx, &clock);
        assert_eq!(roster.exact_name("review"), ExactResolution::Unverified);
        assert_eq!(
            advice_names(&roster),
            BTreeSet::from(["valid-sibling".to_owned()])
        );
        let expected = if oversized {
            ResolutionError::Oversized
        } else {
            ResolutionError::Metadata
        };
        assert!(
            roster
                .diagnostics()
                .iter()
                .any(|(_, error)| *error == expected)
        );
        assert!(runtime.shutdown());
    }
}

#[test]
fn ancestor_roots_share_entry_and_byte_budgets() {
    let fixture = Fixture::new(true);
    for (directory, name) in [
        (&fixture.repository, "root"),
        (&fixture.middle, "middle"),
        (&fixture.workspace, "local"),
    ] {
        write_skill(directory, name, "alpha");
    }
    let plan = claude_code_plan(&fixture.workspace, None, verified()).unwrap();
    let limits = |entries, bytes| {
        DiscoveryLimits::new(
            ResourceLimit::try_new("test_entries", LimitUnit::Records, entries).unwrap(),
            ResourceLimit::try_new("test_bytes", LimitUnit::Bytes, bytes).unwrap(),
            MAX_ROOT_DEPTH,
        )
    };
    let complete = plan.discover_with(limits(100, 100));
    assert_eq!(complete.candidates().len(), 3);
    assert_eq!(complete.bytes_examined(), 15);

    // Each individual root fits, but the plan as a whole exceeds either cap.
    let entry_limited = plan.discover_with(limits(3, 100));
    assert!(entry_limited.candidates().len() < 3);
    assert!(
        entry_limited
            .diagnostics()
            .contains(&Diagnostic::EntryLimitReached)
    );
    assert!(entry_limited.entries_examined() <= 4);
    let byte_limited = plan.discover_with(limits(100, 10));
    assert_eq!(byte_limited.candidates().len(), 2);
    assert!(
        byte_limited
            .diagnostics()
            .contains(&Diagnostic::ByteLimitReached)
    );
    assert!(byte_limited.bytes_examined() <= 10);
}

#[test]
fn publication_revalidation_catches_changed_ancestor_content() {
    let fixture = Fixture::new(true);
    let ancestor = write_skill(
        &fixture.repository,
        "root-helper",
        "---\ndescription: Helps frontend tests.\n---\nVersion A.\n",
    );
    let local = skill(&fixture.workspace, "selected");
    let unchanged_local = fs::read(&local).unwrap();
    let (clock, runtime, cx) = invocation();
    let roster = fixture.resolve(&cx, &clock);
    let dependencies = capture(
        &roster,
        roster.advisory().map(|skill| &skill.binding.id),
        &clock,
    )
    .unwrap();
    assert!(
        revalidate_claude(
            &dependencies,
            &fixture.workspace,
            Some(&fixture.home),
            verified(),
            &BTreeMap::new(),
            &cx,
            &clock
        )
        .is_ok()
    );

    // Equal length changes defeat a size-only check; selected bytes stay intact.
    fs::write(
        &ancestor,
        "---\ndescription: Helps frontend tests.\n---\nVersion B.\n",
    )
    .unwrap();
    assert_eq!(
        revalidate_claude(
            &dependencies,
            &fixture.workspace,
            Some(&fixture.home),
            verified(),
            &BTreeMap::new(),
            &cx,
            &clock
        )
        .unwrap_err(),
        RevalidationError::Changed
    );
    assert_eq!(fs::read(&local).unwrap(), unchanged_local);
    assert!(runtime.shutdown());
}

#[test]
fn revalidation_reopens_absent_ancestor_roots_and_detects_a_new_boundary() {
    let fixture = Fixture::new(true);
    skill(&fixture.workspace, "selected");
    let (clock, runtime, cx) = invocation();
    let roster = fixture.resolve(&cx, &clock);
    let dependencies = capture(
        &roster,
        roster.advisory().map(|skill| &skill.binding.id),
        &clock,
    )
    .unwrap();
    // This entire source root was absent when the original plan was opened.
    skill(&fixture.middle, "newly-visible");
    assert_eq!(
        revalidate_claude(
            &dependencies,
            &fixture.workspace,
            Some(&fixture.home),
            verified(),
            &BTreeMap::new(),
            &cx,
            &clock
        )
        .unwrap_err(),
        RevalidationError::Changed
    );

    skill(&fixture.repository, "root-helper");
    let fresh = fixture.resolve(&cx, &clock);
    let before_boundary = capture(
        &fresh,
        fresh.advisory().map(|skill| &skill.binding.id),
        &clock,
    )
    .unwrap();
    fs::create_dir(fixture.middle.join(".git")).unwrap();
    assert_eq!(
        revalidate_claude(
            &before_boundary,
            &fixture.workspace,
            Some(&fixture.home),
            verified(),
            &BTreeMap::new(),
            &cx,
            &clock
        )
        .unwrap_err(),
        RevalidationError::Changed
    );
    assert!(runtime.shutdown());
}

#[test]
fn explicit_inventory_replaces_ancestor_enumeration_with_exact_source_authority() {
    let fixture = Fixture::new(true);
    let root = skill(&fixture.repository, "root-helper");
    let local = skill(&fixture.workspace, "local-helper");
    skill(&fixture.middle, "omitted-helper");
    let plan = claude_code_plan(&fixture.workspace, Some(&fixture.home), verified()).unwrap();
    let discovered = plan.discover();
    let root_source = discovered
        .candidates()
        .iter()
        .find(|candidate| candidate.path().as_path() == root)
        .unwrap()
        .source()
        .as_str()
        .to_owned();
    let manifest = json!({
        "schema": "sr.roster.v1",
        "harness": "claude_code",
        "mode": "authorized_files",
        "skills": [
            {"source": root_source, "path": "root-helper/SKILL.md"},
            {"source": CLAUDE_PROJECT_SOURCE, "path": "local-helper/SKILL.md"}
        ]
    });
    let (clock, runtime, cx) = invocation();
    let imported = import_authorized(
        &serde_json::to_vec(&manifest).unwrap(),
        &plan,
        &BTreeMap::new(),
        &cx,
        &clock,
    )
    .unwrap();
    assert_eq!(imported.skills().len(), 2);
    assert!(!imported.is_partial());
    assert!(matches!(
        imported.exact_file(&root, "root-helper"),
        ExactResolution::Resolved { .. }
    ));
    assert!(matches!(
        imported.exact_file(&local, "local-helper"),
        ExactResolution::Resolved { .. }
    ));
    assert_eq!(
        imported.exact_name("omitted-helper"),
        ExactResolution::Missing
    );

    // A declared root cannot be exchanged for another discovered root merely
    // because the target file exists and would otherwise be loadable.
    let wrong_source = json!({
        "schema": "sr.roster.v1",
        "harness": "claude_code",
        "mode": "authorized_files",
        "skills": [{
            "source": root_source,
            "path": "local-helper/SKILL.md"
        }]
    });
    assert!(matches!(
        import_authorized(
            &serde_json::to_vec(&wrong_source).unwrap(),
            &plan,
            &BTreeMap::new(),
            &cx,
            &clock
        ),
        Err(ImportError::Record {
            problem: RecordProblem::Missing,
            ..
        })
    ));
    assert!(runtime.shutdown());
}

#[test]
fn legacy_project_manifest_keeps_local_target_and_never_substitutes_an_ancestor() {
    let fixture = Fixture::new(true);
    let outer = write_skill(
        &fixture.repository,
        "review",
        "---\ndescription: Outer definition must not replace the selected file.\n---\nOUTER CANARY.\n",
    );
    let local = write_skill(
        &fixture.workspace,
        "review",
        "---\ndescription: Local definition selected by the existing manifest.\n---\nLOCAL CANARY.\n",
    );
    let manifest = serde_json::to_vec(&json!({
        "schema": "sr.roster.v1",
        "harness": "claude_code",
        "mode": "authorized_files",
        "skills": [{
            "source": CLAUDE_PROJECT_SOURCE,
            "path": "review/SKILL.md"
        }]
    }))
    .unwrap();
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&fixture.workspace, None, verified()).unwrap();
    let imported = import_authorized(&manifest, &plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert_eq!(imported.skills().len(), 1);
    assert!(matches!(
        imported.exact_file(&local, "review"),
        ExactResolution::Resolved { .. }
    ));
    assert_eq!(
        imported.exact_file(&outer, "review"),
        ExactResolution::Missing
    );
    assert!(
        imported.skills()[0]
            .record()
            .body_full
            .as_str()
            .contains("LOCAL CANARY")
    );
    assert!(
        !imported.skills()[0]
            .record()
            .body_full
            .as_str()
            .contains("OUTER CANARY")
    );

    // Retain the old file outside the skill root. Its absence must be a failure
    // even though a same-named, otherwise usable ancestor remains discoverable.
    let retained = fixture.workspace.join("retained-local-review.md");
    fs::rename(&local, &retained).unwrap();
    let fresh_plan = claude_code_plan(&fixture.workspace, None, verified()).unwrap();
    let fresh = resolve_claude_plan(&fresh_plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert!(matches!(
        fresh.exact_file(&outer, "review"),
        ExactResolution::Resolved { .. }
    ));
    assert!(matches!(
        import_authorized(&manifest, &fresh_plan, &BTreeMap::new(), &cx, &clock),
        Err(ImportError::Record {
            problem: RecordProblem::Missing,
            ..
        })
    ));
    assert!(
        fs::read_to_string(retained)
            .unwrap()
            .contains("LOCAL CANARY")
    );
    assert!(fs::read_to_string(outer).unwrap().contains("OUTER CANARY"));
    assert!(runtime.shutdown());
}

#[test]
fn actual_cli_lists_and_resolves_ancestor_skills_from_a_nested_workspace() {
    let fixture = Fixture::new(true);
    skill(&fixture.repository, "root-helper");
    skill(&fixture.middle, "package-helper");
    skill(&fixture.workspace, "local-helper");
    skill(&fixture.workspace.join("child"), "unvisited-child");
    fixture.context();

    let (output, capabilities) = fixture.run(&["capabilities", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{capabilities}");
    let discovery = &capabilities["roster_discovery"]["claude_code"];
    assert_eq!(discovery["project_ancestors"], true);
    assert_eq!(discovery["max_ancestor_levels"], MAX_CLAUDE_ANCESTOR_LEVELS);
    assert_eq!(discovery["qualified_nested_invocations"], false);
    assert_eq!(discovery["installed_harness_qualified"], false);

    let (output, listing) = fixture.run(&["roster", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{listing}");
    assert!(output.stderr.is_empty());
    let names: BTreeSet<_> = listing["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["invocation_name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        BTreeSet::from(["local-helper", "package-helper", "root-helper"])
    );

    let (output, ranked) = fixture.run(&[
        "rank",
        "--context",
        "context.json",
        "--offline",
        "--no-persist",
        "--json",
        "--timeout-ms",
        "10000",
        "--require-skill",
        "root-helper",
    ]);
    assert_eq!(output.status.code(), Some(0), "{ranked}");
    assert_eq!(ranked["decision"], "explicit");
    assert_eq!(ranked["skills"][0]["invocation_name"], "root-helper");
    assert_eq!(ranked["usage"]["requests"], 0);
    assert_eq!(ranked["usage"]["http_attempts"], 0);
    assert!(!fixture.root.join("cache").exists());
    assert!(!fixture.root.join("data").exists());
}
