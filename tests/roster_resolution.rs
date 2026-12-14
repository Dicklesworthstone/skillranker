use skillranker::authorized_read::{AuthorizedRoot, AuthorizedRoots};
use skillranker::identity::{LogicalSkillKey, SourceId};
use skillranker::limits::{DurationMillis, SKILL_FILE_BYTES};
use skillranker::roster::discovery::claude_code_plan;
use skillranker::roster::resolution::*;
use skillranker::roster::{InvocationKind, InvocationName, InvocationRestrictions, Visibility};
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const ALLOW: InvocationRestrictions = InvocationRestrictions {
    agent_invocable: true,
    user_invocable: true,
};
fn verified() -> Visibility {
    Visibility::Verified {
        contract_version: "test-adapter-v1".into(),
    }
}
fn tree() -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "sr-resolution-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&path).unwrap();
    path // Retained for inspection.
}
fn write(root: &Path, relative: &str, bytes: &str) -> PathBuf {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    path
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
fn entry(
    root: &Path,
    relative: &str,
    name: &str,
    source: &str,
    priority: Option<i32>,
    restrictions: InvocationRestrictions,
) -> SkillEntry {
    let roots = AuthorizedRoots::single(AuthorizedRoot::open_absolute(root).unwrap());
    let read = roots
        .read_bounded(0, Path::new(relative), SKILL_FILE_BYTES)
        .unwrap();
    SkillEntry::from_read(
        BindingSpec {
            source: SourceId::new(source).unwrap(),
            logical_key: LogicalSkillKey::new(relative).unwrap(),
            invocation: InvocationName::new(name).unwrap(),
            priority,
            visibility: verified(),
            restrictions,
        },
        read,
    )
    .unwrap()
}
#[test]
fn actual_claude_roots_resolve_personal_winner_and_directory_invocation() {
    let root = tree();
    let home = tree();
    write(
        &root,
        ".claude/skills/deploy/SKILL.md",
        "---\nname: Same Display\ndescription: project\n---\nbody",
    );
    write(
        &home,
        ".claude/skills/deploy/SKILL.md",
        "---\nname: Same Display\ndescription: personal\ndisable-model-invocation: true\n---\nbody",
    );
    write(
        &root,
        ".claude/skills/inspect/SKILL.md",
        "---\nname: Same Display\ndescription: inspect\nuser-invocable: false\naliases: [forged]\n---\nbody",
    );
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&root, Some(&home), verified()).unwrap();
    let roster = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert!(roster.is_partial()); // Plugin/managed inventories are not enumerated.
    assert_eq!(roster.skills().len(), 3);
    assert!(matches!(
        roster.exact_name("deploy"),
        ExactResolution::Resolved {
            kind: InvocationKind::ManualOnly,
            ..
        }
    ));
    assert!(matches!(
        roster.exact_name("inspect"),
        ExactResolution::Resolved {
            kind: InvocationKind::Agent,
            ..
        }
    ));
    assert_eq!(roster.exact_name("Same Display"), ExactResolution::Missing);
    assert_eq!(roster.exact_name("forged"), ExactResolution::Missing);
    let advice: Vec<_> = roster.advisory().collect();
    assert_eq!(advice.len(), 1);
    assert_eq!(advice[0].binding.invocation.as_str(), "inspect");
    assert_eq!(advice[0].record.display_name.as_str(), "Same Display");
    assert_eq!(
        roster
            .skills()
            .iter()
            .flat_map(|s| s.bindings())
            .filter(|b| matches!(b.visibility, Visibility::Shadowed { .. }))
            .count(),
        1
    );
    assert!(runtime.shutdown());
}

#[test]
fn metadata_aliases_preserve_search_text_without_authorizing_explicit_requests() {
    use skillranker::roster::{
        ExplicitResolutionRequest, ExplicitResolutionResult, UnresolvedReason,
        resolve_explicit_requirements,
    };

    let root = tree();
    write(
        &root,
        "skill.md",
        "---\nname: Astronomy\ndescription: neutral\naliases: [supernova, 'release train']\n---\nbody",
    );
    let (clock, runtime, cx) = invocation();
    let roster = ResolvedRoster::resolve(
        vec![entry(
            &root,
            "skill.md",
            "observatory",
            "fixture",
            Some(1),
            ALLOW,
        )],
        false,
        &cx,
        &clock,
    )
    .unwrap();
    let record = roster.skills()[0].record();
    assert_eq!(
        record
            .search_aliases
            .iter()
            .map(|alias| alias.as_str())
            .collect::<Vec<_>>(),
        ["supernova", "release train"]
    );
    assert!(record.aliases.is_empty());
    assert_eq!(roster.skills()[0].bindings().len(), 1);
    assert_eq!(roster.exact_name("supernova"), ExactResolution::Missing);
    assert_eq!(roster.exact_name("release train"), ExactResolution::Missing);
    assert!(!format!("{record:?}").contains("supernova"));
    for request in [
        ExplicitResolutionRequest {
            cli_required_skills: vec!["supernova".into()],
            ..ExplicitResolutionRequest::default()
        },
        ExplicitResolutionRequest {
            user_prompt: Some("Use skill: supernova".into()),
            ..ExplicitResolutionRequest::default()
        },
    ] {
        let ExplicitResolutionResult::Unavailable { unresolved } =
            resolve_explicit_requirements(&request, &roster).unwrap()
        else {
            panic!("metadata cannot authorize an explicit invocation")
        };
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0].reason, UnresolvedReason::Missing);
    }
    assert!(runtime.shutdown());
}

#[test]
fn exact_file_selection_cannot_substitute_a_same_name_winner_or_display_name() {
    let root = tree();
    let home = tree();
    let project = write(
        &root,
        ".claude/skills/review/SKILL.md",
        "---\nname: Display Review\ndescription: project\n---\nbody",
    );
    let personal = write(
        &home,
        ".claude/skills/review/SKILL.md",
        "---\nname: Display Review\ndescription: personal\n---\nbody",
    );
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&root, Some(&home), verified()).unwrap();
    let roster = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert_eq!(
        roster.exact_file(&project, "review"),
        ExactResolution::Shadowed
    );
    assert!(matches!(
        roster.exact_file(&personal, "review"),
        ExactResolution::Resolved {
            kind: InvocationKind::Agent,
            ..
        }
    ));
    for (path, name) in [
        (personal.as_path(), "Display Review"),
        (project.parent().unwrap(), "review"),
        (Path::new("review/SKILL.md"), "review"),
        (Path::new("/unread-selected-file/SKILL.md"), "review"),
    ] {
        assert_eq!(roster.exact_file(path, name), ExactResolution::Missing);
    }
    assert!(runtime.shutdown());
}

#[test]
fn exact_file_selection_preserves_a_deduplicated_alias_and_its_restrictions() {
    let root = tree();
    let first = write(
        &root,
        ".claude/skills/first/SKILL.md",
        "# Reference\n\nbody",
    );
    fs::create_dir_all(root.join(".claude/skills/second")).unwrap();
    let second = root.join(".claude/skills/second/SKILL.md");
    fs::hard_link(&first, &second).unwrap();
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&root, None, verified()).unwrap();
    let overrides = BTreeMap::from([(
        "second".into(),
        InvocationRestrictions {
            agent_invocable: false,
            user_invocable: true,
        },
    )]);
    let roster = resolve_claude_plan(&plan, &overrides, &cx, &clock).unwrap();
    assert_eq!(roster.skills().len(), 1);
    assert!(matches!(
        roster.exact_file(&first, "first"),
        ExactResolution::Resolved {
            kind: InvocationKind::Agent,
            ..
        }
    ));
    assert!(matches!(
        roster.exact_file(&second, "second"),
        ExactResolution::Resolved {
            kind: InvocationKind::ManualOnly,
            ..
        }
    ));
    assert_eq!(
        roster.exact_file(&root.join("unlisted/SKILL.md"), "first"),
        ExactResolution::Missing
    );
    assert!(runtime.shutdown());
}

#[test]
fn collision_requires_comparable_known_unique_precedence() {
    let root = tree();
    write(&root, "a.md", "# Shared\n\na");
    write(&root, "b.md", "# Shared\n\nb");
    let (clock, runtime, cx) = invocation();
    for priorities in [(Some(2), Some(1)), (None, Some(1)), (Some(1), Some(1))] {
        let roster = ResolvedRoster::resolve(
            vec![
                entry(&root, "a.md", "call", "a", priorities.0, ALLOW),
                entry(&root, "b.md", "call", "b", priorities.1, ALLOW),
            ],
            false,
            &cx,
            &clock,
        )
        .unwrap();
        if priorities.0 == Some(2) {
            assert_eq!(roster.advisory().count(), 1);
            assert!(matches!(
                roster.exact_name("call"),
                ExactResolution::Resolved { .. }
            ));
        } else {
            assert_eq!(roster.advisory().count(), 0);
            assert_eq!(roster.exact_name("call"), ExactResolution::Ambiguous);
        }
    }
    let roster = ResolvedRoster::resolve(
        vec![
            entry(&root, "a.md", "one", "a", None, ALLOW),
            entry(&root, "b.md", "two", "b", None, ALLOW),
        ],
        false,
        &cx,
        &clock,
    )
    .unwrap();
    assert_eq!(roster.advisory().count(), 2); // Display collision does not matter.
    assert!(runtime.shutdown());
}
#[test]
fn canonical_aliases_preserve_restrictions_and_cannot_bypass_option_admission() {
    let root = tree();
    write(&root, "a.md", "# Display\n\nbody");
    fs::hard_link(root.join("a.md"), root.join("b.md")).unwrap();
    let (clock, runtime, cx) = invocation();
    let manual = InvocationRestrictions {
        agent_invocable: false,
        user_invocable: true,
    };
    let roster = ResolvedRoster::resolve(
        vec![
            entry(&root, "a.md", "allowed", "a", Some(1), ALLOW),
            entry(&root, "b.md", "manual", "b", Some(2), manual),
        ],
        false,
        &cx,
        &clock,
    )
    .unwrap();
    assert_eq!(roster.skills().len(), 1);
    assert_eq!(roster.skills()[0].record().aliases.len(), 1);
    let bindings = roster.skills()[0].bindings();
    let denied = bindings
        .iter()
        .find(|b| b.invocation.as_str() == "manual")
        .unwrap();
    assert_eq!(
        OptionMap::new(&roster, std::slice::from_ref(&denied.id)).unwrap_err(),
        ResolutionError::IneligibleOption
    );
    assert!(matches!(
        roster.exact_id(&denied.id),
        ExactResolution::Resolved {
            kind: InvocationKind::ManualOnly,
            ..
        }
    ));
    let allowed = roster.advisory().next().unwrap();
    let map = OptionMap::new(&roster, std::slice::from_ref(&allowed.binding.id)).unwrap();
    assert!(matches!(map.resolve("o000"), Ok(ResolvedOption::Skill(_))));
    for invalid in [
        "allowed",
        "a.md",
        "../../outside",
        "o001",
        allowed.binding.id.as_str(),
    ] {
        assert_eq!(
            map.resolve(invalid).unwrap_err(),
            ResolutionError::UnknownOption
        );
    }
    assert!(matches!(map.resolve("__none__"), Ok(ResolvedOption::None)));
    assert_eq!(
        OptionMap::new(
            &roster,
            &[allowed.binding.id.clone(), allowed.binding.id.clone()]
        )
        .unwrap_err(),
        ResolutionError::DuplicateOption
    );
    let same_name = ResolvedRoster::resolve(
        vec![
            entry(&root, "a.md", "same", "a", Some(1), ALLOW),
            entry(&root, "b.md", "same", "b", Some(2), manual),
        ],
        false,
        &cx,
        &clock,
    )
    .unwrap();
    assert_eq!(same_name.advisory().count(), 0);
    assert!(matches!(
        same_name.exact_name("same"),
        ExactResolution::Resolved {
            kind: InvocationKind::ManualOnly,
            ..
        }
    ));
    assert!(runtime.shutdown());
}
#[test]
fn stable_identity_changes_content_hash_and_detects_inconsistent_alias_reads() {
    let root = tree();
    write(&root, "a.md", "# A\n\nold");
    let (clock, runtime, cx) = invocation();
    let before = entry(&root, "a.md", "a", "a", Some(1), ALLOW);
    fs::write(root.join("a.md"), "# A\n\nnew").unwrap();
    let after = entry(&root, "a.md", "a", "a", Some(1), ALLOW);
    let old = ResolvedRoster::resolve(vec![before.clone()], false, &cx, &clock).unwrap();
    let new = ResolvedRoster::resolve(vec![after], false, &cx, &clock).unwrap();
    assert_eq!(old.skills()[0].record().id, new.skills()[0].record().id);
    assert_ne!(
        old.skills()[0].record().source_content,
        new.skills()[0].record().source_content
    );
    let alias = entry(&root, "a.md", "alias", "alias", Some(1), ALLOW);
    assert_eq!(
        ResolvedRoster::resolve(vec![before, alias], false, &cx, &clock).unwrap_err(),
        ResolutionError::ChangedFile
    );
    let duplicate = entry(&root, "a.md", "a", "a", Some(1), ALLOW);
    assert_eq!(
        ResolvedRoster::resolve(vec![duplicate.clone(), duplicate], false, &cx, &clock)
            .unwrap_err(),
        ResolutionError::DuplicateId
    );
    assert!(runtime.shutdown());
}
#[test]
fn option_boundaries_order_and_debug_privacy() {
    let root = tree();
    let (clock, runtime, cx) = invocation();
    let mut entries = Vec::new();
    for i in 0..255 {
        let file = format!("{i}.md");
        write(&root, &file, "# PrivateCanary\n\ncontent");
        entries.push(entry(
            &root,
            &file,
            &format!("private-canary-{i}"),
            "source",
            Some(1),
            ALLOW,
        ));
    }
    let roster = ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap();
    let selected: Vec<_> = roster.advisory().map(|s| s.binding.id.clone()).collect();
    assert!(OptionMap::new(&roster, &[]).unwrap().entries().is_empty());
    assert_eq!(
        OptionMap::new(&roster, &selected[..1])
            .unwrap()
            .entries()
            .len(),
        1
    );
    let map = OptionMap::new(&roster, &selected[..254]).unwrap();
    assert_eq!(map.entries().len(), 254);
    let mut reverse = selected[..254].to_vec();
    reverse.reverse();
    let reversed = OptionMap::new(&roster, &reverse).unwrap();
    assert_eq!(
        map.entries()
            .iter()
            .map(|(o, s)| (o, &s.binding.id))
            .collect::<Vec<_>>(),
        reversed
            .entries()
            .iter()
            .map(|(o, s)| (o, &s.binding.id))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        OptionMap::new(&roster, &selected).unwrap_err(),
        ResolutionError::Limit
    );
    for debug in [format!("{roster:?}"), format!("{map:?}")] {
        assert!(!debug.contains("PrivateCanary"));
        assert!(!debug.contains("private-canary"));
        assert!(!debug.contains(root.to_str().unwrap()));
    }
    runtime.cancel_user(&cx);
    assert_eq!(
        ResolvedRoster::resolve(Vec::new(), false, &cx, &clock).unwrap_err(),
        ResolutionError::Cancelled
    );
    assert!(runtime.shutdown());
}
#[test]
fn trusted_override_cannot_enable_disabled_skill_and_forbidden_winner_has_no_fallback() {
    let root = tree();
    let home = tree();
    write(&root, ".claude/skills/run/SKILL.md", "# Run\n\nallowed");
    write(
        &home,
        ".claude/skills/run/SKILL.md",
        "---\ndisable-model-invocation: true\nuser-invocable: false\n---\nbody",
    );
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&root, Some(&home), verified()).unwrap();
    let roster =
        resolve_claude_plan(&plan, &BTreeMap::from([("run".into(), ALLOW)]), &cx, &clock).unwrap();
    assert_eq!(roster.exact_name("run"), ExactResolution::Forbidden);
    assert_eq!(roster.advisory().count(), 0);
    assert!(runtime.shutdown());
}

#[test]
fn mixed_skill_root_preserves_valid_names_and_withholds_only_failed_competitors() {
    let root = tree();
    let home = tree();
    for name in ["helpful", "blocked"] {
        write(
            &root,
            &format!(".claude/skills/{name}/SKILL.md"),
            "# Valid\n\nUseful skill",
        );
    }
    for name in ["README.md", ".marker", "research/notes.md"] {
        write(&home, &format!(".claude/skills/{name}"), "Not a skill");
    }
    write(
        &home,
        ".claude/skills/examples/nested/SKILL.md",
        "# Example\n\nNot a supported invocation layout",
    );
    write(
        &home,
        ".claude/skills/blocked/SKILL.md",
        &"x".repeat(SKILL_FILE_BYTES.max() + 1),
    );
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&root, Some(&home), verified()).unwrap();
    let roster = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert!(roster.is_partial());
    assert_eq!(
        roster.advisory().count(),
        1,
        "unrelated malformed layouts must not suppress useful skills"
    );
    assert!(matches!(
        roster.exact_name("helpful"),
        ExactResolution::Resolved { .. }
    ));
    assert_eq!(roster.exact_name("blocked"), ExactResolution::Unverified);
    assert_eq!(roster.exact_name("nested"), ExactResolution::Missing);
    assert!(
        roster
            .diagnostics()
            .iter()
            .any(|(_, e)| *e == ResolutionError::UnsupportedLayout)
    );
    // `blocked` exceeds SKILL_FILE_BYTES, which now reports Oversized rather
    // than Read: the file is present and readable, just too large to parse.
    assert!(
        roster
            .diagnostics()
            .iter()
            .any(|(_, e)| *e == ResolutionError::Oversized)
    );
    assert!(runtime.shutdown());
}

#[test]
fn unreadable_root_still_withholds_otherwise_valid_skills() {
    let root = tree();
    let home = tree();
    write(
        &root,
        ".claude/skills/helpful/SKILL.md",
        "# Valid\n\nUseful skill",
    );
    write(
        &home,
        ".claude/skills",
        "A file cannot enumerate competing names",
    );
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&root, Some(&home), verified()).unwrap();
    let roster = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert!(roster.is_partial());
    assert_eq!(roster.advisory().count(), 0);
    assert_eq!(roster.exact_name("helpful"), ExactResolution::Unverified);
    assert!(runtime.shutdown());
}

#[test]
fn malformed_winner_withholds_its_name_but_unsupported_layout_claims_no_name() {
    let root = tree();
    let home = tree();
    write(
        &root,
        ".claude/skills/other/SKILL.md",
        "# Other\n\nvalid project",
    );
    write(
        &root,
        ".claude/skills/run/SKILL.md",
        "# Run\n\nvalid project",
    );
    write(
        &home,
        ".claude/skills/run/SKILL.md",
        "---\nname: first\nname: duplicate\n---\nbody",
    );
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&root, Some(&home), verified()).unwrap();
    let bad = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert_eq!(bad.advisory().count(), 1);
    assert_eq!(bad.exact_name("run"), ExactResolution::Unverified);
    assert!(matches!(
        bad.exact_name("other"),
        ExactResolution::Resolved { .. }
    ));
    assert!(
        bad.diagnostics()
            .iter()
            .any(|(_, e)| *e == ResolutionError::Metadata)
    );
    fs::write(
        home.join(".claude/skills/run/SKILL.md"),
        "# Fixed\n\nvalid personal",
    )
    .unwrap();
    let good = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert_eq!(good.advisory().count(), 2);
    write(
        &root,
        ".claude/skills/nested/deep/SKILL.md",
        "# Unsupported\n\nbody",
    );
    let unknown = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert!(unknown.is_partial());
    assert_eq!(unknown.advisory().count(), 2);
    assert!(matches!(
        unknown.exact_name("other"),
        ExactResolution::Resolved { .. }
    ));
    assert!(matches!(
        unknown.exact_name("run"),
        ExactResolution::Resolved { .. }
    ));
    assert_eq!(unknown.exact_name("deep"), ExactResolution::Missing);
    assert!(
        unknown
            .diagnostics()
            .iter()
            .any(|(_, e)| *e == ResolutionError::UnsupportedLayout)
    );
    assert!(runtime.shutdown());
}

#[test]
fn read_failure_and_escaping_symlink_continue_and_scope_withholding() {
    let root = tree();
    let outside = tree();
    write(&outside, "escaped.md", "# Escaped\n\nbody");
    // Place escaping symlink alphabetically before valid candidate
    fs::create_dir_all(root.join(".claude/skills/aa-escape")).unwrap();
    std::os::unix::fs::symlink(
        outside.join("escaped.md"),
        root.join(".claude/skills/aa-escape/SKILL.md"),
    )
    .unwrap();
    write(
        &root,
        ".claude/skills/valid/SKILL.md",
        "# Valid\n\nvalid project",
    );
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&root, None, verified()).unwrap();
    let roster = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert!(roster.is_partial());
    assert!(
        roster
            .diagnostics()
            .iter()
            .any(|(_, e)| *e == ResolutionError::Read)
    );
    assert_eq!(roster.advisory().count(), 1);
    assert_eq!(roster.exact_name("aa-escape"), ExactResolution::Missing);
    assert!(matches!(
        roster.exact_name("valid"),
        ExactResolution::Resolved { .. }
    ));
    assert!(runtime.shutdown());
}

#[test]
fn same_file_winning_aliases_intersect_restrictions_even_with_a_loser() {
    let root = tree();
    write(&root, "a.md", "# A\n\nbody");
    write(&root, "b.md", "# B\n\nbody");
    let (clock, runtime, cx) = invocation();
    let manual = InvocationRestrictions {
        agent_invocable: false,
        user_invocable: true,
    };
    let roster = ResolvedRoster::resolve(
        vec![
            entry(&root, "a.md", "call", "a", Some(2), ALLOW),
            entry(&root, "a.md", "call", "alias", Some(2), manual),
            entry(&root, "b.md", "call", "b", Some(1), ALLOW),
        ],
        false,
        &cx,
        &clock,
    )
    .unwrap();
    assert_eq!(roster.advisory().count(), 0);
    assert!(matches!(
        roster.exact_name("call"),
        ExactResolution::Resolved {
            kind: InvocationKind::ManualOnly,
            ..
        }
    ));
    assert!(runtime.shutdown());
}

#[test]
fn mixed_contracts_are_ambiguous_and_unverified_singletons_stay_unverified() {
    let root = tree();
    write(&root, "a.md", "# A\n\nbody");
    write(&root, "b.md", "# B\n\nbody");
    let (clock, runtime, cx) = invocation();
    let roots = AuthorizedRoots::single(AuthorizedRoot::open_absolute(&root).unwrap());
    let make = |visibility| {
        SkillEntry::from_read(
            BindingSpec {
                source: SourceId::new("other").unwrap(),
                logical_key: LogicalSkillKey::new("b.md").unwrap(),
                invocation: InvocationName::new("call").unwrap(),
                priority: Some(3),
                visibility,
                restrictions: ALLOW,
            },
            roots
                .read_bounded(0, Path::new("b.md"), SKILL_FILE_BYTES)
                .unwrap(),
        )
        .unwrap()
    };
    for visibility in [
        Visibility::Unverified,
        Visibility::Verified {
            contract_version: "different-contract".into(),
        },
    ] {
        let roster = ResolvedRoster::resolve(
            vec![
                entry(&root, "a.md", "call", "a", Some(2), ALLOW),
                make(visibility),
            ],
            false,
            &cx,
            &clock,
        )
        .unwrap();
        assert_eq!(roster.exact_name("call"), ExactResolution::Ambiguous);
        assert_eq!(roster.advisory().count(), 0);
    }
    let roster =
        ResolvedRoster::resolve(vec![make(Visibility::Unverified)], false, &cx, &clock).unwrap();
    assert_eq!(roster.exact_name("call"), ExactResolution::Unverified);
    assert!(runtime.shutdown());
}

#[test]
fn authorized_file_symlink_deduplicates_but_escape_withholds_authority() {
    use std::os::unix::fs::symlink;
    let root = tree();
    let outside = tree();
    let original = write(
        &root,
        ".claude/skills/original/SKILL.md",
        "# Original\n\nbody",
    );
    fs::create_dir_all(root.join(".claude/skills/alias")).unwrap();
    symlink(&original, root.join(".claude/skills/alias/SKILL.md")).unwrap();
    let (clock, runtime, cx) = invocation();
    let plan = claude_code_plan(&root, None, verified()).unwrap();
    let good = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert_eq!(good.skills().len(), 1);
    assert_eq!(good.skills()[0].bindings().len(), 2);
    assert_eq!(good.advisory().count(), 1);
    let outside_file = write(&outside, "SKILL.md", "# Outside\n\nprivate");
    fs::create_dir_all(root.join(".claude/skills/escape")).unwrap();
    symlink(&outside_file, root.join(".claude/skills/escape/SKILL.md")).unwrap();
    let bad = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert!(bad.is_partial());
    assert_eq!(bad.advisory().count(), 1);
    assert_eq!(bad.exact_name("escape"), ExactResolution::Missing);
    assert!(matches!(
        bad.exact_name("original"),
        ExactResolution::Resolved { .. }
    ));
    assert!(
        bad.diagnostics()
            .iter()
            .any(|(_, e)| *e == ResolutionError::Read)
    );

    // When an escaping file competes with a valid skill under the same name,
    // authority for that specific name is withheld.
    let home = tree();
    fs::create_dir_all(home.join(".claude/skills/original")).unwrap();
    symlink(&outside_file, home.join(".claude/skills/original/SKILL.md")).unwrap();
    let competing_plan = claude_code_plan(&root, Some(&home), verified()).unwrap();
    let competing_bad =
        resolve_claude_plan(&competing_plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert!(competing_bad.is_partial());
    // "original" has a competing escaping definition: authority withheld for "original",
    // while "alias" remains unaffected and advisory!
    assert_eq!(
        competing_bad.exact_name("original"),
        ExactResolution::Unverified
    );
    assert!(matches!(
        competing_bad.exact_name("alias"),
        ExactResolution::Resolved { .. }
    ));
    assert_eq!(competing_bad.advisory().count(), 1);

    // If "alias" also has an escaping competing definition, then all names are withheld.
    fs::create_dir_all(home.join(".claude/skills/alias")).unwrap();
    symlink(&outside_file, home.join(".claude/skills/alias/SKILL.md")).unwrap();
    let both_plan = claude_code_plan(&root, Some(&home), verified()).unwrap();
    let both_bad = resolve_claude_plan(&both_plan, &BTreeMap::new(), &cx, &clock).unwrap();
    assert!(both_bad.is_partial());
    assert_eq!(both_bad.exact_name("original"), ExactResolution::Unverified);
    assert_eq!(both_bad.exact_name("alias"), ExactResolution::Unverified);
    assert_eq!(both_bad.advisory().count(), 0);
    assert!(runtime.shutdown());
}

#[test]
fn expired_deadline_rejects_even_empty_resolution() {
    let clock = EntryClock::capture_with(
        DurationMillis::new("total", 20, 100).unwrap(),
        DurationMillis::new("cleanup", 5, 100).unwrap(),
    )
    .unwrap();
    // Keep the harness cleanup budget independent of the deliberately expired
    // resolver deadline; otherwise shutdown has only 1 ms to drain threads.
    let (_, runtime, cx) = invocation();
    std::thread::sleep(std::time::Duration::from_millis(25));
    assert_eq!(
        ResolvedRoster::resolve(Vec::new(), false, &cx, &clock).unwrap_err(),
        ResolutionError::Deadline
    );
    assert!(runtime.shutdown());
}

#[test]
fn roster_aggregate_limits_are_enforced_before_alias_deduplication() {
    let root = tree();
    write(&root, "a.md", "# A\n\nbody");
    let (clock, runtime, cx) = invocation();
    let item = entry(&root, "a.md", "a", "a", Some(1), ALLOW);
    assert_eq!(
        ResolvedRoster::resolve(vec![item; 10_001], false, &cx, &clock).unwrap_err(),
        ResolutionError::Limit
    );
    fs::write(root.join("a.md"), "x".repeat(256 * 1024)).unwrap();
    let large = entry(&root, "a.md", "a", "a", Some(1), ALLOW);
    assert_eq!(
        ResolvedRoster::resolve(vec![large; 129], false, &cx, &clock).unwrap_err(),
        ResolutionError::Limit
    );
    assert!(runtime.shutdown());
}

fn listing_bytes(roster: &ResolvedRoster) -> Vec<u8> {
    use skillranker::roster::inspect::{listing, page};
    let listing = listing(roster);
    let mut pages = Vec::new();
    let mut cursor = None;
    loop {
        let page = page(&listing, cursor.as_deref(), 128).unwrap();
        cursor = page.next_cursor.clone();
        pages.push(page.to_json());
        if cursor.is_none() {
            break;
        }
    }
    serde_json::to_vec(&pages).unwrap()
}

fn compare_concurrent(
    root: &Path,
    home: &Path,
    overrides: BTreeMap<String, InvocationRestrictions>,
) -> ResolvedRoster {
    let (clock, runtime, cx) = invocation();
    let baseline = resolve_claude_plan(
        &claude_code_plan(root, Some(home), verified()).unwrap(),
        &overrides,
        &cx,
        &clock,
    )
    .unwrap();
    let concurrent = runtime
        .runtime()
        .block_on(resolve_claude_plan_concurrent(
            claude_code_plan(root, Some(home), verified()).unwrap(),
            overrides,
            &cx,
            clock,
        ))
        .unwrap();
    assert_eq!(listing_bytes(&baseline), listing_bytes(&concurrent));
    assert_eq!(baseline.diagnostics(), concurrent.diagnostics());
    assert_eq!(
        baseline.source_diagnostics(),
        concurrent.source_diagnostics()
    );
    assert!(runtime.shutdown());
    concurrent
}

#[test]
fn concurrent_real_rosters_preserve_listing_at_choice_and_batch_boundaries() {
    for count in [0, 1, 3, 4, 5, 205, 254, 255] {
        let root = tree();
        let home = tree();
        for index in 0..count {
            write(
                &root,
                &format!(".claude/skills/skill-{index:03}/SKILL.md"),
                &format!(
                    "---\nname: Skill {index}\ndescription: Explain Rust Unicode λ {index}\n---\nBody {index}\n"
                ),
            );
        }
        let roster = compare_concurrent(&root, &home, BTreeMap::new());
        assert_eq!(roster.skills().len(), count);
        assert_eq!(roster.advisory().count(), count);
    }
}

#[test]
fn concurrent_rejections_and_aliases_preserve_safe_shadowing_and_positives() {
    use std::os::unix::fs::symlink;
    let root = tree();
    let home = tree();
    let outside = tree();
    for name in ["good", "malformed", "large", "escape", "manual", "alias"] {
        write(
            &root,
            &format!(".claude/skills/{name}/SKILL.md"),
            "---\ndescription: Valid project definition\n---\nbody",
        );
    }
    write(
        &home,
        ".claude/skills/malformed/SKILL.md",
        "---\nname: First\nname: Duplicate\n---\nbody",
    );
    write(
        &home,
        ".claude/skills/large/SKILL.md",
        &"x".repeat(SKILL_FILE_BYTES.max() + 1),
    );
    // Unsupported layouts and malformed direct files must retain their
    // sequential diagnostic order even when prefetched in the same batch.
    write(&home, ".claude/skills/SKILL.md", "unsupported root file");
    write(
        &home,
        ".claude/skills/malformed/nested/SKILL.md",
        "unsupported nested file",
    );
    write(
        &home,
        ".claude/skills/manual/SKILL.md",
        "---\ndescription: Manual only\ndisable-model-invocation: true\n---\nbody",
    );
    let target = write(&outside, "SKILL.md", "---\ndescription: Outside\n---\nbody");
    fs::create_dir_all(home.join(".claude/skills/escape")).unwrap();
    symlink(target, home.join(".claude/skills/escape/SKILL.md")).unwrap();
    fs::create_dir_all(home.join(".claude/skills/alias")).unwrap();
    symlink(
        root.join(".claude/skills/good/SKILL.md"),
        home.join(".claude/skills/alias/SKILL.md"),
    )
    .unwrap();
    let roster = compare_concurrent(&root, &home, BTreeMap::from([("good".into(), ALLOW)]));
    assert!(roster.is_partial());
    for name in ["malformed", "large", "escape"] {
        assert_eq!(roster.exact_name(name), ExactResolution::Unverified);
    }
    assert!(matches!(
        roster.exact_name("manual"),
        ExactResolution::Resolved {
            kind: InvocationKind::ManualOnly,
            ..
        }
    ));
    assert!(matches!(
        roster.exact_name("good"),
        ExactResolution::Resolved {
            kind: InvocationKind::Agent,
            ..
        }
    ));
    assert!(
        roster.advisory().count() > 0,
        "valid siblings remain usable"
    );
}

#[test]
fn concurrent_shared_byte_ceiling_preserves_sequential_coverage() {
    let root = tree();
    let home = tree();
    for index in 0..129 {
        write(
            &root,
            &format!(".claude/skills/large-{index:03}/SKILL.md"),
            &"x".repeat(SKILL_FILE_BYTES.max()),
        );
    }
    let roster = compare_concurrent(&root, &home, BTreeMap::new());
    assert_eq!(roster.skills().len(), 128);
    assert!(roster.is_partial());
}

#[test]
fn evaluation_description_view_preserves_physical_identity_and_publication_revalidation() {
    use skillranker::experiments::{DESCRIPTION_OVERLAY_SCHEMA, DescriptionOverlays};
    use skillranker::roster::{evidence::snapshot_id, revalidation};
    let root = tree();
    let source = "---\nname: alpha\ndescription: Original source description\n---\nBody.\n";
    let path = write(&root, "alpha.md", source);
    let (clock, runtime, cx) = invocation();
    let load = || {
        ResolvedRoster::resolve(
            vec![entry(&root, "alpha.md", "alpha", "test", Some(1), ALLOW)],
            false,
            &cx,
            &clock,
        )
        .unwrap()
    };
    let roster = load();
    let skill = &roster.skills()[0];
    let id = skill.bindings()[0].id.clone();
    let proposed = format!("{} revised tail", "x".repeat(180));
    let artifact = serde_json::to_vec(&serde_json::json!({
        "schema": DESCRIPTION_OVERLAY_SCHEMA,
        "overlays": [{
            "skill_id": id.as_str(),
            "expected_content_hash": skill.record().source_content.as_str(),
            "proposed_description": proposed
        }]
    }))
    .unwrap();
    let overlays = DescriptionOverlays::parse(&artifact).unwrap();
    let varied = roster.with_description_overlays(&overlays).unwrap();
    assert_eq!(
        roster.skills()[0].record().description_full.as_str(),
        "Original source description"
    );
    assert_eq!(
        varied.skills()[0].record().description_full.as_str(),
        proposed
    );
    assert_eq!(
        varied.skills()[0]
            .record()
            .description_short
            .as_str()
            .chars()
            .count(),
        160
    );
    assert_eq!(
        varied.skills()[0].record().body_window,
        skill.record().body_window
    );
    assert_eq!(
        varied.skills()[0].record().source_content,
        skill.record().source_content
    );
    assert_eq!(snapshot_id(&roster), snapshot_id(&varied));
    assert_eq!(fs::read(&path).unwrap(), source.as_bytes());
    assert_eq!(roster.exact_id(&id), varied.exact_id(&id));
    let dependencies = revalidation::capture(&varied, [&id], &clock).unwrap();
    assert!(revalidation::revalidate(&dependencies, &roster, &clock).is_ok());

    fs::write(&path, source.replace("Original", "Changed")).unwrap();
    let changed = load();
    assert!(changed.with_description_overlays(&overlays).is_err());
    assert_eq!(
        revalidation::revalidate(&dependencies, &changed, &clock).unwrap_err(),
        revalidation::RevalidationError::Changed
    );
    assert!(runtime.shutdown());
}

#[test]
fn description_overlay_refuses_duplicate_physical_targets_and_manual_only_bindings() {
    use skillranker::experiments::{DESCRIPTION_OVERLAY_SCHEMA, DescriptionOverlays};
    let root = tree();
    write(
        &root,
        "alpha.md",
        "---\nname: alpha\ndescription: Original\n---\nBody",
    );
    write(
        &root,
        "manual.md",
        "---\nname: manual\ndescription: Manual\ndisable-model-invocation: true\n---\nBody",
    );
    let (clock, runtime, cx) = invocation();
    let roster = ResolvedRoster::resolve(
        vec![
            entry(&root, "alpha.md", "alpha", "test", Some(1), ALLOW),
            entry(&root, "alpha.md", "alias", "other-source", Some(1), ALLOW),
            entry(&root, "manual.md", "manual", "test", Some(1), ALLOW),
        ],
        false,
        &cx,
        &clock,
    )
    .unwrap();
    let aliased = roster
        .skills()
        .iter()
        .find(|skill| skill.bindings().len() == 2)
        .unwrap();
    let repeated: Vec<_> = aliased
        .bindings()
        .iter()
        .map(|binding| {
            serde_json::json!({
                "skill_id": binding.id.as_str(),
                "expected_content_hash": aliased.record().source_content.as_str(),
                "proposed_description": "Repeated physical source edit"
            })
        })
        .collect();
    let overlays = DescriptionOverlays::parse(
        &serde_json::to_vec(&serde_json::json!({
            "schema": DESCRIPTION_OVERLAY_SCHEMA, "overlays": repeated
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(roster.with_description_overlays(&overlays).is_err());

    let manual = roster
        .skills()
        .iter()
        .find(|skill| {
            skill
                .bindings()
                .iter()
                .any(|binding| binding.invocation.as_str() == "manual")
        })
        .unwrap();
    let overlays = DescriptionOverlays::parse(
        &serde_json::to_vec(&serde_json::json!({
            "schema": DESCRIPTION_OVERLAY_SCHEMA,
            "overlays": [{
                "skill_id": manual.bindings()[0].id.as_str(),
                "expected_content_hash": manual.record().source_content.as_str(),
                "proposed_description": "An edit cannot grant advisory eligibility"
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(roster.with_description_overlays(&overlays).is_err());
    assert_eq!(roster.advisory().count(), 1);
    assert!(runtime.shutdown());
}
