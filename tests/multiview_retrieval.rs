//! Opt-in multi-view overflow through the shipping Quill index.
use skillranker::authorized_read::{AuthorizedRoot, AuthorizedRoots};
use skillranker::identity::{LogicalSkillKey, SkillId, SourceId};
use skillranker::limits::{DurationMillis, SKILL_FILE_BYTES};
use skillranker::roster::resolution::{BindingSpec, ResolvedRoster, SkillEntry};
use skillranker::roster::retrieval::*;
use skillranker::roster::{InvocationName, InvocationRestrictions, Visibility};
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn runtime() -> (EntryClock, ProcessInvocation, asupersync::Cx) {
    let clock = EntryClock::capture_with(
        DurationMillis::new("test", 30_000, 30_000).unwrap(),
        DurationMillis::new("cleanup", 500, 30_000).unwrap(),
    )
    .unwrap();
    let runtime = ProcessInvocation::from_clock(clock).unwrap();
    let cx = runtime.request_cx().unwrap();
    (clock, runtime, cx)
}

fn tree() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "sr-multiview-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

fn entry(root: &Path, name: &str, description: &str, agent: bool) -> SkillEntry {
    let file = format!("{name}.md");
    fs::write(
        root.join(&file),
        format!("---\nname: {name}\ndescription: {description}\n---\nFixture body\n"),
    )
    .unwrap();
    let roots = AuthorizedRoots::single(AuthorizedRoot::open_absolute(root).unwrap());
    SkillEntry::from_read(
        BindingSpec {
            source: SourceId::new("fixture").unwrap(),
            logical_key: LogicalSkillKey::new(file.clone()).unwrap(),
            invocation: InvocationName::new(name).unwrap(),
            priority: Some(1),
            visibility: Visibility::Verified {
                contract_version: "fixture-v1".into(),
            },
            restrictions: InvocationRestrictions {
                agent_invocable: agent,
                user_invocable: true,
            },
        },
        roots
            .read_bounded(0, Path::new(&file), SKILL_FILE_BYTES)
            .unwrap(),
    )
    .unwrap()
}

fn background(root: &Path, count: usize, description: &str) -> Vec<SkillEntry> {
    (0..count)
        .map(|i| entry(root, &format!("background{i:04}"), description, true))
        .collect()
}

fn query<'a>(request: &'a str, task: &'a str, errors: &'a str) -> QueryInput<'a> {
    QueryInput {
        latest_request: request,
        active_task: task,
        recent_errors: errors,
    }
}

fn run<'a>(
    roster: &'a ResolvedRoster,
    input: QueryInput<'_>,
    budget: RetrievalBudget,
    runtime: &ProcessInvocation,
    cx: &asupersync::Cx,
    clock: &EntryClock,
) -> Result<RetrievalSelection<'a>, RetrievalFailure> {
    runtime.runtime().block_on(retrieve_multiview(
        roster,
        &BTreeSet::new(),
        input,
        budget,
        cx,
        clock,
    ))
}

fn ids(selection: &RetrievalSelection<'_>) -> Vec<SkillId> {
    selection
        .candidates
        .iter()
        .map(|skill| skill.record.id.clone())
        .collect()
}

fn report(case: &str, diagnostics: &RetrievalDiagnostics) {
    eprintln!(
        "{}",
        serde_json::json!({
            "schema_version": 1,
            "case_id": case,
            "stage": "multiview-retrieval",
            "policy": diagnostics.policy_version,
            "engine": diagnostics.engine_version,
            "roster_count": diagnostics.roster_count,
            "eligible_count": diagnostics.eligible_count,
            "admitted_count": diagnostics.admitted_count,
            "indexed_bytes": diagnostics.indexed_bytes,
            "build_commit_us": diagnostics.build_commit_us,
            "search_us": diagnostics.search_us,
            "views": diagnostics.multiview.as_ref(),
        })
    );
}

#[test]
fn small_eligible_rosters_keep_the_original_no_search_path() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    for count in [0, 1, MAX_CANDIDATES] {
        let mut entries = background(&root, count, "neutral");
        entries.push(entry(&root, "manualonly", "neutral", false));
        let roster = ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap();
        let outcome = run(
            &roster,
            query("!!!", "", ""),
            RetrievalBudget {
                query_fuel: 1,
                ..RetrievalBudget::default()
            },
            &runtime,
            &cx,
            &clock,
        );
        if count == 0 {
            assert_eq!(
                outcome.unwrap_err().kind,
                RetrievalError::NoEligibleCandidates
            );
            continue;
        }
        let selected = outcome.unwrap();
        let ordinary = runtime
            .runtime()
            .block_on(retrieve(
                &roster,
                &BTreeSet::new(),
                query("!!!", "", ""),
                RetrievalBudget::default(),
                &cx,
                &clock,
            ))
            .unwrap();
        assert_eq!(ids(&selected), ids(&ordinary));
        assert_eq!(selected.candidates.len(), count);
        assert_eq!(
            selected.diagnostics.method,
            Some(RetrievalMethod::FullRoster)
        );
        assert!(selected.diagnostics.query.is_none());
        assert!(selected.diagnostics.multiview.is_none());
        assert!(selected.diagnostics.build_commit_us.is_none());
    }
    assert!(runtime.shutdown());
}

#[test]
fn disjoint_views_return_the_union_without_padding_and_share_one_index() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    let mut entries = background(&root, 255, "neutral");
    for (name, text) in [
        ("one", "laplacian"),
        ("two", "eigenspace"),
        ("three", "splinefailure"),
    ] {
        entries.push(entry(&root, name, text, true));
    }
    let roster = ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap();
    let selected = run(
        &roster,
        query("laplacian", "eigenspace", "splinefailure"),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap();
    let ordinary = runtime
        .runtime()
        .block_on(retrieve(
            &roster,
            &BTreeSet::new(),
            query("laplacian", "eigenspace", "splinefailure"),
            RetrievalBudget::default(),
            &cx,
            &clock,
        ))
        .unwrap();
    assert_eq!(selected.candidates.len(), 3);
    let mut expected = ids(&ordinary);
    expected.sort();
    assert_eq!(
        ids(&selected),
        expected,
        "equal RRF scores use stable skill IDs"
    );
    assert_eq!(
        selected.diagnostics.indexed_bytes,
        ordinary.diagnostics.indexed_bytes
    );
    assert_eq!(
        selected.diagnostics.method,
        Some(RetrievalMethod::QuillMultiview)
    );
    assert_eq!(
        selected.diagnostics.policy_version,
        MULTIVIEW_RETRIEVAL_VERSION
    );
    let views = selected.diagnostics.multiview.as_ref().unwrap();
    assert_eq!(views.active_views, 3);
    assert_eq!(views.completed_views, 3);
    assert_eq!(views.view_hits, [Some(1), Some(1), Some(1)]);
    assert!(
        views.per_view_query_fuel * views.active_views as u64
            <= RetrievalBudget::default().query_fuel
    );
    report("disjoint-union", &selected.diagnostics);
    assert!(runtime.shutdown());
}

#[test]
fn agreement_across_views_wins_and_input_order_cannot_change_fusion() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    let mut entries = background(&root, 255, "neutral");
    entries.push(entry(&root, "shared", "alphasearch betasearch", true));
    entries.push(entry(&root, "onlyalpha", "alphasearch", true));
    entries.push(entry(&root, "onlybeta", "betasearch", true));
    let mut reversed = entries.clone();
    reversed.reverse();
    let roster = ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap();
    let reverse = ResolvedRoster::resolve(reversed, false, &cx, &clock).unwrap();
    let mut outcomes = Vec::new();
    for roster in [&roster, &reverse] {
        let selected = run(
            roster,
            query("alphasearch", "betasearch", ""),
            RetrievalBudget::default(),
            &runtime,
            &cx,
            &clock,
        )
        .unwrap();
        assert_eq!(selected.candidates.len(), 3);
        assert_eq!(selected.candidates[0].binding.invocation.as_str(), "shared");
        outcomes.push(ids(&selected));
    }
    assert_eq!(outcomes[0], outcomes[1]);
    assert!(runtime.shutdown());
}

#[test]
fn normalized_view_deduplication_ignores_order_case_and_repetition() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    let mut entries = background(&root, 255, "neutral");
    entries.push(entry(&root, "alphabet", "alpha beta", true));
    entries.push(entry(&root, "third", "gamma", true));
    let roster = ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap();
    let selected = run(
        &roster,
        query("ALPHA beta alpha", "beta ALPHA", "gamma"),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap();
    let without_duplicate = run(
        &roster,
        query("ALPHA beta alpha", "", "gamma"),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap();
    assert_eq!(ids(&selected), ids(&without_duplicate));
    let views = selected.diagnostics.multiview.as_ref().unwrap();
    assert_eq!(views.active_views, 2);
    assert_eq!(views.duplicate_views, 1);
    assert_eq!(views.view_hits, [Some(1), None, Some(1)]);
    assert_eq!(views.view_query_terms, [2, 0, 1]);
    assert_eq!(
        selected.diagnostics.query.as_ref().unwrap().emitted_terms,
        3
    );
    assert!(runtime.shutdown());
}

#[test]
fn long_requests_share_term_budget_without_starving_small_views() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    let mut entries = background(&root, 255, "neutral");
    entries.push(entry(&root, "tasktarget", "taskterm", true));
    entries.push(entry(&root, "errortarget", "errorterm", true));
    let roster = ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap();
    let long = (0..200)
        .map(|i| format!("word{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let selected = run(
        &roster,
        query(&long, "taskterm", "errorterm"),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap();
    assert_eq!(selected.candidates.len(), 2);
    let queries = selected.diagnostics.query.as_ref().unwrap();
    assert_eq!(queries.emitted_terms, MAX_QUERY_TERMS);
    assert!(queries.query_scalars <= MAX_QUERY_SCALARS);
    assert!(queries.term_limit_reached);
    let views = selected.diagnostics.multiview.as_ref().unwrap();
    assert_eq!(views.view_query_terms, [126, 1, 1]);
    assert_eq!(views.view_hits, [Some(0), Some(1), Some(1)]);
    report("aggregate-term-budget", &selected.diagnostics);
    assert!(runtime.shutdown());
}

#[test]
fn aggregate_scalar_budget_cannot_silently_drop_a_nonempty_view() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    let mut entries = background(&root, 255, "neutral");
    entries.push(entry(&root, "target", "valid", true));
    let roster = ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap();
    // The first literal exactly consumes the shared bound, including quotes.
    let long = "猫".repeat(MAX_QUERY_SCALARS - 2);
    let failure = run(
        &roster,
        query(&long, "valid", ""),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap_err();
    assert_eq!(
        failure.kind,
        RetrievalError::Query(QueryCompileError::UnrepresentableTerms)
    );
    assert!(
        failure
            .diagnostics
            .query
            .as_ref()
            .unwrap()
            .scalar_limit_reached
    );
    assert_eq!(failure.diagnostics.admitted_count, 0);
    assert!(failure.diagnostics.build_commit_us.is_none());
    assert_eq!(
        failure
            .diagnostics
            .multiview
            .as_ref()
            .unwrap()
            .attempted_views,
        0
    );
    // Independent view literals have no OR separator between them: 4089 + 7.
    let smaller = "猫".repeat(MAX_QUERY_SCALARS - 9);
    let selected = run(
        &roster,
        query(&smaller, "valid", ""),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap();
    assert_eq!(selected.candidates.len(), 1);
    assert_eq!(
        selected.diagnostics.query.as_ref().unwrap().query_scalars,
        MAX_QUERY_SCALARS
    );
    assert_eq!(
        selected.diagnostics.multiview.as_ref().unwrap().view_hits,
        [Some(0), Some(1), None]
    );
    assert!(runtime.shutdown());
}

#[test]
fn truncation_that_makes_queries_identical_still_grants_one_vote() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    let mut entries = background(&root, 255, "neutral");
    entries.push(entry(&root, "target", "word0", true));
    let roster = ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap();
    let common = (0..64)
        .map(|i| format!("word{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let request = format!("{common} requesttail");
    let task = format!("{common} tasktail");
    let selected = run(
        &roster,
        query(&request, &task, ""),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap();
    let views = selected.diagnostics.multiview.as_ref().unwrap();
    assert_eq!(views.active_views, 1);
    assert_eq!(views.duplicate_views, 1);
    assert_eq!(
        views.per_view_query_fuel,
        RetrievalBudget::default().query_fuel
    );
    assert_eq!(views.view_query_terms, [64, 0, 0]);
    assert_eq!(selected.candidates.len(), 1);
    assert!(runtime.shutdown());
}

#[test]
fn fusion_caps_large_unions_and_respects_exclusion_before_search() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    let mut entries = background(&root, 300, "alphasearch");
    entries.push(entry(&root, "betatarget", "betasearch", true));
    let roster = ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap();
    let excluded_id = roster
        .skills()
        .iter()
        .find(|skill| {
            skill
                .bindings()
                .iter()
                .any(|binding| binding.invocation.as_str().starts_with("background"))
        })
        .unwrap()
        .record()
        .id
        .clone();
    let excluded = BTreeSet::from([excluded_id]);
    let selected = runtime
        .runtime()
        .block_on(retrieve_multiview(
            &roster,
            &excluded,
            query("alphasearch", "betasearch", ""),
            RetrievalBudget::default(),
            &cx,
            &clock,
        ))
        .unwrap();
    assert_eq!(selected.candidates.len(), MAX_CANDIDATES);
    assert!(
        selected
            .candidates
            .iter()
            .all(|skill| !excluded.contains(&skill.record.id))
    );
    assert!(
        selected
            .candidates
            .iter()
            .any(|skill| skill.binding.invocation.as_str() == "betatarget")
    );
    assert!(selected.diagnostics.hit_limit_reached);
    assert!(selected.diagnostics.truncated);
    assert_eq!(
        ids(&selected).into_iter().collect::<BTreeSet<_>>().len(),
        MAX_CANDIDATES
    );
    assert!(runtime.shutdown());
}

#[test]
fn invalid_or_exhausted_resources_never_return_a_partial_union() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    let roster = ResolvedRoster::resolve(
        background(&root, 255, "alpha beta gamma"),
        false,
        &cx,
        &clock,
    )
    .unwrap();
    for (budget, expected) in [
        (
            RetrievalBudget {
                query_fuel: 0,
                ..RetrievalBudget::default()
            },
            RetrievalError::InvalidBudget,
        ),
        (
            RetrievalBudget {
                query_fuel: 2,
                ..RetrievalBudget::default()
            },
            RetrievalError::QueryFuel,
        ),
        (
            RetrievalBudget {
                query_fuel: 3,
                ..RetrievalBudget::default()
            },
            RetrievalError::QueryFuel,
        ),
        (
            RetrievalBudget {
                document_bytes: 1,
                ..RetrievalBudget::default()
            },
            RetrievalError::InputLimit,
        ),
    ] {
        let failure = run(
            &roster,
            query("alpha", "beta", "gamma"),
            budget,
            &runtime,
            &cx,
            &clock,
        )
        .unwrap_err();
        assert_eq!(failure.kind, expected);
        assert_eq!(failure.diagnostics.admitted_count, 0);
    }
    let selected = run(
        &roster,
        query("alpha", "beta", "gamma"),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap();
    assert_eq!(selected.candidates.len(), MAX_CANDIDATES);
    runtime.cancel_user(&cx);
    let cancelled = run(
        &roster,
        query("alpha", "beta", "gamma"),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap_err();
    assert_eq!(cancelled.kind, RetrievalError::Cancelled);
    assert_eq!(cancelled.diagnostics.admitted_count, 0);
    assert!(runtime.shutdown());
}

#[test]
fn successful_empty_views_are_retained_without_private_diagnostics() {
    let root = tree();
    let (clock, runtime, cx) = runtime();
    let roster =
        ResolvedRoster::resolve(background(&root, 255, "usefulterm"), true, &cx, &clock).unwrap();
    let selected = run(
        &roster,
        query("PrivateQueryCanary", "usefulterm", "!!!"),
        RetrievalBudget::default(),
        &runtime,
        &cx,
        &clock,
    )
    .unwrap();
    let views = selected.diagnostics.multiview.as_ref().unwrap();
    assert_eq!(views.active_views, 2);
    assert_eq!(views.empty_views, 1);
    assert_eq!(views.completed_views, 2);
    assert_eq!(views.view_hits, [Some(0), Some(MAX_CANDIDATES), None]);
    assert!(selected.diagnostics.partial_roster);
    assert!(!format!("{:?}", selected.diagnostics).contains("PrivateQueryCanary"));
    for input in [
        query("PrivateQueryCanary", "nohitstoo", "!!!"),
        query("!!!", "", ""),
    ] {
        let failure = run(
            &roster,
            input,
            RetrievalBudget::default(),
            &runtime,
            &cx,
            &clock,
        )
        .unwrap_err();
        assert_eq!(failure.kind, RetrievalError::RetrievalEmpty);
        assert_eq!(failure.diagnostics.admitted_count, 0);
        assert!(!format!("{failure:?}: {failure}").contains("PrivateQueryCanary"));
    }
    assert!(runtime.shutdown());
}
