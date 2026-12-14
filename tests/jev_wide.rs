use serde_json::{Value, json};
use skillranker::authorized_read::{AuthorizedRoot, AuthorizedRoots};
use skillranker::context::{RenderedContextPayload, RenderedMessage};
use skillranker::identity::{ContentHash, LogicalSkillKey, SkillId, SourceId};
use skillranker::jev::codec::MAX_REQUEST_BYTES;
use skillranker::jev::wide::{
    DEFAULT_GATE, NONE_OPTION, Sizes, WideDecision, WideError, WideRequest, build, evaluate,
    needs_skill,
};
use skillranker::limits::{DurationMillis, SKILL_FILE_BYTES};
use skillranker::output::ContextQuality;
use skillranker::privacy::ContextProfile;
use skillranker::roster::resolution::{
    BindingSpec, OptionMap, ResolutionError, ResolvedRoster, SkillEntry,
};
use skillranker::roster::{InvocationName, InvocationRestrictions, Visibility};
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Exact bytes of the one-candidate request, reviewed when first pinned.
const GOLDEN_ONE: &[u8] = include_bytes!("fixtures/jev-wide-one.json");
/// Digest and length of the exact 254-candidate request bytes.
const GOLDEN_254_HASH: &str = "6a439f4bc7f2786af6d8535ccd13480c948f67a585b92af28bf91e6776c07bc6";
const GOLDEN_254_LEN: usize = 13_729;

fn tree() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "sr-wide-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&path).unwrap();
    path // Retained for inspection.
}

fn roster_with(root: &Path, descriptions: &[String]) -> ResolvedRoster {
    roster_with_source(root, descriptions, "fixture")
}

fn roster_with_source(root: &Path, descriptions: &[String], source: &str) -> ResolvedRoster {
    let clock = EntryClock::capture_with(
        DurationMillis::new("test", 30_000, 30_000).unwrap(),
        DurationMillis::new("cleanup", 500, 30_000).unwrap(),
    )
    .unwrap();
    let runtime = ProcessInvocation::from_clock(clock).unwrap();
    let cx = runtime.request_cx().unwrap();
    let roots = AuthorizedRoots::single(AuthorizedRoot::open_absolute(root).unwrap());
    let entries = descriptions
        .iter()
        .enumerate()
        .map(|(i, description)| {
            let name = format!("skill{i:03}");
            let file = format!("{name}.md");
            fs::write(
                root.join(&file),
                format!("---\nname: {name}\ndescription: {description}\n---\nBody.\n"),
            )
            .unwrap();
            SkillEntry::from_read(
                BindingSpec {
                    source: SourceId::new(source).unwrap(),
                    logical_key: LogicalSkillKey::new(name.as_str()).unwrap(),
                    invocation: InvocationName::new(name.as_str()).unwrap(),
                    priority: Some(1),
                    visibility: Visibility::Verified {
                        contract_version: "fixture-v1".into(),
                    },
                    restrictions: InvocationRestrictions {
                        agent_invocable: true,
                        user_invocable: true,
                    },
                },
                roots
                    .read_bounded(0, Path::new(&file), SKILL_FILE_BYTES)
                    .unwrap(),
            )
            .unwrap()
        })
        .collect();
    ResolvedRoster::resolve(entries, false, &cx, &clock).unwrap()
}

fn plain(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| format!("Helps with task number {i}."))
        .collect()
}

fn ids(roster: &ResolvedRoster) -> Vec<SkillId> {
    roster.advisory().map(|s| s.binding.id.clone()).collect()
}

fn state(messages: Vec<RenderedMessage>, latest: &str) -> RenderedContextPayload {
    RenderedContextPayload {
        schema_version: 1,
        context_profile: ContextProfile::Standard,
        harness: "claude_code".into(),
        context_quality: ContextQuality::Complete,
        project_signals: Default::default(),
        session_state: Default::default(),
        recent_messages: messages,
        latest_user_request: latest.into(),
        task_anchor: None,
    }
}

fn message(text: &str) -> RenderedMessage {
    RenderedMessage {
        role: "user".into(),
        tool: None,
        status: None,
        summary: None,
        text: Some(text.into()),
    }
}

fn default_state() -> RenderedContextPayload {
    state(
        vec![message("Earlier: the parser fails on nested lists.")],
        "Refactor the parser so nested lists round-trip.",
    )
}

/// A provider answer shaped for this request: `which` probabilities by option,
/// the three gates, and a phase distribution.
fn wide_response_body(which: &BTreeMap<String, f64>, gates: (f64, f64, f64)) -> Vec<u8> {
    let choice = which
        .iter()
        .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(a.0)))
        .unwrap()
        .0
        .clone();
    let body = json!({
        "model": "jev-test",
        "answers": {
            "which": {"type": "choice", "choice": choice, "probabilities": which, "confidence": 0.5},
            "gate::specialized_method": {"type": "noul", "noul": gates.0},
            "gate::material_help": {"type": "noul", "noul": gates.1},
            "gate::context_suffices": {"type": "noul", "noul": gates.2},
            "phase": {"type": "choice", "choice": "implementing", "probabilities": {
                "planning": 0.1, "implementing": 0.5, "debugging": 0.1, "testing": 0.1,
                "reviewing": 0.05, "releasing": 0.05, "conversing": 0.05, "other": 0.05}, "confidence": 0.4}
        },
        "usage": {"input_tokens": 10, "output_tokens": 5}
    });
    serde_json::to_vec(&body).unwrap()
}

fn respond(
    wide: &WideRequest<'_>,
    which: &BTreeMap<String, f64>,
    gates: (f64, f64, f64),
) -> skillranker::jev::codec::Response {
    wide.request()
        .decode_response(&wide_response_body(which, gates))
        .unwrap()
}

fn options(wide: &WideRequest<'_>) -> Vec<String> {
    wide.options()
        .entries()
        .keys()
        .map(|o| o.as_str().to_owned())
        .collect()
}

fn shortlist_names(outcome: &WideDecision<'_>) -> Vec<String> {
    match outcome {
        WideDecision::Shortlist(list) => list
            .iter()
            .map(|s| s.skill.binding.invocation.as_str().to_owned())
            .collect(),
        WideDecision::LowNeed => panic!("expected a shortlist"),
    }
}

#[test]
fn zero_and_overflowing_candidate_sets_build_no_request() {
    let root = tree();
    let roster = roster_with(&root, &plain(255));
    let all = ids(&roster);
    assert_eq!(all.len(), 255);
    assert_eq!(
        build(&roster, &[], &default_state(), "jev-latest", false).err(),
        Some(WideError::NoCandidates)
    );
    assert_eq!(
        build(&roster, &all, &default_state(), "jev-latest", false).err(),
        Some(WideError::TooManyCandidates)
    );
    assert_eq!(WideError::NoCandidates.kind().as_str(), "empty-roster");
}

#[test]
fn one_candidate_request_matches_its_golden_bytes() {
    let root = tree();
    let roster = roster_with(&root, &plain(1));
    let wide = build(
        &roster,
        &ids(&roster),
        &default_state(),
        "jev-latest",
        false,
    )
    .unwrap();
    assert_eq!(wide.bytes(), GOLDEN_ONE);
    let value: Value = serde_json::from_slice(wide.bytes()).unwrap();
    let criteria = value["questions"]["which"]["criteria"].as_object().unwrap();
    assert_eq!(criteria.len(), 2, "one skill plus the sentinel");
    assert!(criteria.contains_key(NONE_OPTION));
    assert_eq!(
        value["questions"].as_object().unwrap().len(),
        5,
        "stuck is optional and off"
    );
    // The same inputs always produce the same bytes.
    let again = build(
        &roster,
        &ids(&roster),
        &default_state(),
        "jev-latest",
        false,
    )
    .unwrap();
    assert_eq!(again.bytes(), wide.bytes());
}

#[test]
fn a_full_254_candidate_request_matches_its_golden_digest() {
    let root = tree();
    let roster = roster_with(&root, &plain(254));
    let wide = build(&roster, &ids(&roster), &default_state(), "jev-latest", true).unwrap();
    assert_eq!(wide.bytes().len(), GOLDEN_254_LEN);
    assert_eq!(
        ContentHash::from_bytes(wide.bytes()).as_str(),
        GOLDEN_254_HASH
    );
    let value: Value = serde_json::from_slice(wide.bytes()).unwrap();
    assert_eq!(
        value["questions"]["which"]["criteria"]
            .as_object()
            .unwrap()
            .len(),
        255
    );
    assert!(value["questions"]["stuck"].is_object());
    assert_eq!(wide.trimming().dropped_messages, 0);
}

#[test]
fn defaults_with_one_quill_hit_shortlist_and_return_one() {
    let root = tree();
    let roster = roster_with(&root, &plain(1));
    let wide = build(
        &roster,
        &ids(&roster),
        &default_state(),
        "jev-latest",
        false,
    )
    .unwrap();
    let sizes = Sizes::default();
    assert_eq!(sizes.effective(1), (1, 1));
    let only = options(&wide)[0].clone();
    let which = BTreeMap::from([(only, 0.7), (NONE_OPTION.to_owned(), 0.3)]);
    let outcome = evaluate(
        &wide,
        &respond(&wide, &which, (0.8, 0.8, 0.2)),
        DEFAULT_GATE,
        sizes,
    )
    .unwrap();
    assert_eq!(shortlist_names(&outcome.decision), vec!["skill000"]);
    assert_eq!(outcome.top, 1);
    assert_eq!(outcome.none_probability, 0.3);
}

#[test]
fn a_low_gate_mean_skips_the_rerank() {
    let root = tree();
    let roster = roster_with(&root, &plain(3));
    let wide = build(
        &roster,
        &ids(&roster),
        &default_state(),
        "jev-latest",
        false,
    )
    .unwrap();
    let mut which: BTreeMap<String, f64> = options(&wide).into_iter().map(|o| (o, 0.3)).collect();
    which.insert(NONE_OPTION.to_owned(), 0.1);
    // Even a confident skill choice cannot pass a low gate mean.
    let outcome = evaluate(
        &wide,
        &respond(&wide, &which, (0.1, 0.2, 0.9)),
        DEFAULT_GATE,
        Sizes::default(),
    )
    .unwrap();
    assert!(matches!(outcome.decision, WideDecision::LowNeed));
    // The gate decides; evaluation still sees the intrinsic top candidates.
    assert_eq!(outcome.intrinsic_shortlist.len(), 3);
    assert!((outcome.needs_skill - needs_skill(0.1, 0.2, 0.9)).abs() < 1e-12);
    assert!(outcome.needs_skill < DEFAULT_GATE);
    // The same answer passes a lower configured gate.
    let passes = evaluate(
        &wide,
        &respond(&wide, &which, (0.1, 0.2, 0.9)),
        0.1,
        Sizes::default(),
    )
    .unwrap();
    assert!(matches!(passes.decision, WideDecision::Shortlist(_)));
}

#[test]
fn a_winning_wide_sentinel_still_shortlists_for_rescue() {
    let root = tree();
    let roster = roster_with(&root, &plain(3));
    let wide = build(
        &roster,
        &ids(&roster),
        &default_state(),
        "jev-latest",
        false,
    )
    .unwrap();
    let o = options(&wide);
    let which = BTreeMap::from([
        (NONE_OPTION.to_owned(), 0.6),
        (o[0].clone(), 0.05),
        (o[1].clone(), 0.25),
        (o[2].clone(), 0.10),
    ]);
    let outcome = evaluate(
        &wide,
        &respond(&wide, &which, (0.7, 0.6, 0.3)),
        DEFAULT_GATE,
        Sizes::default(),
    )
    .unwrap();
    assert_eq!(outcome.none_probability, 0.6);
    assert_eq!(
        shortlist_names(&outcome.decision),
        vec!["skill001", "skill002", "skill000"]
    );
}

#[test]
fn the_shortlist_keeps_m_best_real_candidates_with_stable_ties() {
    let root = tree();
    let roster = roster_with(&root, &plain(12));
    let wide = build(
        &roster,
        &ids(&roster),
        &default_state(),
        "jev-latest",
        false,
    )
    .unwrap();
    let mut which: BTreeMap<String, f64> = options(&wide).into_iter().map(|o| (o, 0.08)).collect();
    which.insert(NONE_OPTION.to_owned(), 0.04);
    let outcome = evaluate(
        &wide,
        &respond(&wide, &which, (0.9, 0.9, 0.1)),
        DEFAULT_GATE,
        Sizes::new(3, 8).unwrap(),
    )
    .unwrap();
    let names = shortlist_names(&outcome.decision);
    assert_eq!(names.len(), 8);
    assert_eq!(outcome.top, 3);
    // Equal probabilities fall to the ascending stable skill ID.
    let mut expected: Vec<_> = roster
        .advisory()
        .map(|s| {
            (
                s.binding.id.clone(),
                s.binding.invocation.as_str().to_owned(),
            )
        })
        .collect();
    expected.sort();
    let expected: Vec<String> = expected.into_iter().take(8).map(|(_, n)| n).collect();
    assert_eq!(names, expected);
}

#[test]
fn sizes_and_gate_are_validated_before_adapting_to_candidates() {
    for (top, shortlist) in [(0, 8), (5, 33), (9, 8), (0, 0)] {
        assert_eq!(Sizes::new(top, shortlist), Err(WideError::InvalidSizes));
    }
    assert_eq!(Sizes::new(5, 8).unwrap(), Sizes::default());
    assert_eq!(Sizes::new(32, 32).unwrap().effective(254), (32, 32));
    assert_eq!(Sizes::default().effective(3), (3, 3));
    assert_eq!(Sizes::new(2, 8).unwrap().effective(3), (3, 2));
    let root = tree();
    let roster = roster_with(&root, &plain(1));
    let wide = build(
        &roster,
        &ids(&roster),
        &default_state(),
        "jev-latest",
        false,
    )
    .unwrap();
    let which = BTreeMap::from([
        (options(&wide)[0].clone(), 0.5),
        (NONE_OPTION.to_owned(), 0.5),
    ]);
    for gate in [-0.1, 1.1, f64::NAN] {
        assert_eq!(
            evaluate(
                &wide,
                &respond(&wide, &which, (0.5, 0.5, 0.5)),
                gate,
                Sizes::default()
            )
            .err(),
            Some(WideError::InvalidGate)
        );
    }
}

#[test]
fn budget_pressure_trims_older_context_then_excerpts_but_never_candidates() {
    let root = tree();
    let long: Vec<String> = (0..254)
        .map(|i| format!("Skill {i} {}", "detailed guidance ".repeat(20)))
        .collect();
    let roster = roster_with(&root, &long);
    let messages: Vec<RenderedMessage> = (0..12)
        .map(|i| message(&format!("message {i} {}", "context ".repeat(600))))
        .collect();
    let latest = "Keep this latest request intact.";
    let mut big = state(messages, latest);
    big.task_anchor = Some("Preserve the original parser task while continuing.".to_owned());
    let wide = build(&roster, &ids(&roster), &big, "jev-latest", false).unwrap();
    let trimming = wide.trimming();
    assert!(
        trimming.dropped_messages > 0,
        "older context is trimmed first"
    );
    assert!(wide.bytes().len() <= MAX_REQUEST_BYTES);
    let value: Value = serde_json::from_slice(wide.bytes()).unwrap();
    assert_eq!(
        value["questions"]["which"]["criteria"]
            .as_object()
            .unwrap()
            .len(),
        255,
        "every admitted candidate and the sentinel remain"
    );
    assert_eq!(value["state"]["latest_user_request"], latest);
    assert_eq!(
        value["state"]["task_anchor"],
        big.task_anchor.as_deref().unwrap()
    );
    // The oldest messages go first; the newest that fit remain, in order.
    let kept = value["state"]["recent_messages"].as_array().unwrap();
    assert_eq!(kept.len(), 12 - trimming.dropped_messages);
    if let Some(first) = kept.first() {
        let text = first["text"].as_str().unwrap();
        assert!(text.starts_with(&format!("message {} ", trimming.dropped_messages)));
    }
    let again = build(&roster, &ids(&roster), &big, "jev-latest", false).unwrap();
    assert_eq!(again.bytes(), wide.bytes(), "trimming is deterministic");

    // When even the latest request alone cannot fit, the request is refused.
    let huge = state(Vec::new(), &"x".repeat(MAX_REQUEST_BYTES));
    assert_eq!(
        build(&roster, &ids(&roster), &huge, "jev-latest", false).err(),
        Some(WideError::RequestTooLarge)
    );
    assert_eq!(
        WideError::RequestTooLarge.kind().as_str(),
        "oversized-input"
    );
    // A newer, very large optional message cannot displace the result
    // referred to by the request or its task anchor.
    let mut result = message("error: nested parser failed");
    result.role = "tool".to_owned();
    let mut required = state(
        vec![result, message(&"optional".repeat(MAX_REQUEST_BYTES / 8))],
        "Fix the error above.",
    );
    for anchored in [false, true] {
        if anchored {
            required.task_anchor = Some("Explain the tool output.".to_owned());
            required.latest_user_request = "continue".to_owned();
        }
        let built = build(&roster, &ids(&roster), &required, "jev-latest", false).unwrap();
        let sent: serde_json::Value = serde_json::from_slice(built.bytes()).unwrap();
        let kept = sent["state"]["recent_messages"].as_array().unwrap();
        assert_eq!(built.trimming().dropped_messages, 1);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["text"], "error: nested parser failed");
    }
    required.recent_messages[0].text = Some("x".repeat(MAX_REQUEST_BYTES));
    assert_eq!(
        build(&roster, &ids(&roster), &required, "jev-latest", false).err(),
        Some(WideError::RequestTooLarge)
    );

    let mut huge_anchor = state(Vec::new(), "continue");
    huge_anchor.task_anchor = Some("x".repeat(MAX_REQUEST_BYTES));
    assert_eq!(
        build(&roster, &ids(&roster), &huge_anchor, "jev-latest", false).err(),
        Some(WideError::RequestTooLarge),
        "byte pressure cannot silently discard essential task context"
    );
}

#[test]
fn excerpts_shrink_only_after_all_older_context_is_gone() {
    let root = tree();
    let descriptions: Vec<String> = plain(254)
        .iter()
        .map(|d| format!("{d} {}", "more words ".repeat(20)))
        .collect();
    let roster = roster_with(&root, &descriptions);
    let messages: Vec<RenderedMessage> = (0..6)
        .map(|i| message(&format!("m{i} {}", "ctx ".repeat(500))))
        .collect();
    // A long latest request leaves room only once excerpts shrink.
    let latest = "y".repeat(60 * 1024);
    let wide = build(
        &roster,
        &ids(&roster),
        &state(messages, &latest),
        "jev-latest",
        false,
    )
    .unwrap();
    let trimming = wide.trimming();
    assert!(trimming.description_cap < 160, "excerpts had to shrink");
    assert_eq!(trimming.dropped_messages, 6, "all older context went first");
    let value: Value = serde_json::from_slice(wide.bytes()).unwrap();
    assert!(
        value["state"]["recent_messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        value["questions"]["which"]["criteria"]
            .as_object()
            .unwrap()
            .len(),
        255
    );
}

#[test]
fn descriptions_are_redacted_before_truncation_and_the_payload_is_inspected() {
    let root = tree();
    let secret = format!("ghp_{}", "a".repeat(36));
    // The token straddles the 160-scalar excerpt boundary.
    let description = format!("{} {secret} tail", "word ".repeat(30));
    let roster = roster_with(&root, &[description]);
    let wide = build(
        &roster,
        &ids(&roster),
        &default_state(),
        "jev-latest",
        false,
    )
    .unwrap();
    let text = String::from_utf8(wide.bytes().to_vec()).unwrap();
    assert!(!text.contains("ghp_"));
    assert!(wide.trimming().redactions >= 1);
    // Secret-shaped text in the state is refused rather than sent.
    let leaky = state(Vec::new(), &format!("please use {secret}"));
    assert_eq!(
        build(&roster, &ids(&roster), &leaky, "jev-latest", false).err(),
        Some(WideError::Privacy)
    );
}

/// A provider that answers by skill, not by option handle: whatever handle a
/// skill receives, it gets the same probability.
fn respond_by_skill(
    wide: &WideRequest<'_>,
    by_skill: &BTreeMap<String, f64>,
    none: f64,
) -> skillranker::jev::codec::Response {
    let mut which: BTreeMap<String, f64> = wide
        .options()
        .entries()
        .iter()
        .map(|(option, skill)| {
            (
                option.as_str().to_owned(),
                by_skill[skill.binding.invocation.as_str()],
            )
        })
        .collect();
    which.insert(NONE_OPTION.to_owned(), none);
    respond(wide, &which, (0.9, 0.9, 0.1))
}

#[test]
fn candidate_order_preserves_canonical_handles_and_the_decision() {
    let root = tree();
    let roster = roster_with(&root, &plain(6));
    let forward = ids(&roster);
    let mut reversed = forward.clone();
    reversed.reverse();
    let build_with =
        |order: &[SkillId]| build(&roster, order, &default_state(), "jev-latest", false).unwrap();
    let (a, b) = (build_with(&forward), build_with(&reversed));
    // Canonicalization preserves the wire request and handle bindings. This
    // is an array-order control, not a nontrivial provider-handle bijection.
    assert_eq!(a.bytes(), b.bytes());
    let handles = |wide: &WideRequest<'_>| {
        wide.options()
            .entries()
            .iter()
            .map(|(option, skill)| {
                (
                    option.as_str().to_owned(),
                    skill.binding.id.as_str().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(handles(&a), handles(&b));
    // Distinct probabilities, plus a tie between skill001 and skill004 that
    // only the stable skill ID may break.
    let by_skill: BTreeMap<String, f64> = [
        ("skill000", 0.05),
        ("skill001", 0.2),
        ("skill002", 0.3),
        ("skill003", 0.05),
        ("skill004", 0.2),
        ("skill005", 0.1),
    ]
    .into_iter()
    .map(|(name, p)| (name.to_owned(), p))
    .collect();
    let decide = |wide: &WideRequest<'_>| {
        let outcome = evaluate(
            wide,
            &respond_by_skill(wide, &by_skill, 0.1),
            DEFAULT_GATE,
            Sizes::default(),
        )
        .unwrap();
        shortlist_names(&outcome.decision)
    };
    let (from_a, from_b) = (decide(&a), decide(&b));
    assert_eq!(from_a, from_b, "input order changed the shortlist");
    assert_eq!(from_a[0], "skill002");
    // The tie resolves the same way from either order, by stable skill ID.
    let tie_ids: Vec<SkillId> = ["skill001", "skill004"]
        .iter()
        .map(|name| {
            roster
                .advisory()
                .find(|s| s.binding.invocation.as_str() == *name)
                .unwrap()
                .binding
                .id
                .clone()
        })
        .collect();
    let expected_first = if tie_ids[0] < tie_ids[1] {
        "skill001"
    } else {
        "skill004"
    };
    assert_eq!(from_a[1], expected_first, "{from_a:?}");
    // Both requests offer the same skills under unchanged canonical handles.
    let skills = |wide: &WideRequest<'_>| {
        let mut names: Vec<String> = wide
            .options()
            .entries()
            .values()
            .map(|s| s.binding.invocation.as_str().to_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(skills(&a), skills(&b));
    assert_eq!(a.options().entries().len(), b.options().entries().len());
}

#[test]
fn a_skill_content_change_changes_the_request() {
    let root = tree();
    let original = roster_with(&root, &plain(3));
    let request = |roster: &ResolvedRoster| {
        build(roster, &ids(roster), &default_state(), "jev-latest", false)
            .unwrap()
            .bytes()
            .to_vec()
    };
    let before = request(&original);
    // The same files, rebuilt unchanged, give identical bytes.
    assert_eq!(before, request(&roster_with(&root, &plain(3))));
    // A changed description is new provider input, never a cached equivalent.
    let mut changed = plain(3);
    changed[1] = "Now drafts release notes instead.".into();
    let changed = roster_with(&root, &changed);
    assert_eq!(ids(&original), ids(&changed));
    assert_ne!(before, request(&changed));
}

#[test]
fn a_stable_skill_identity_change_invalidates_the_local_map() {
    let root = tree();
    let original = roster_with(&root, &plain(3));
    let rebound = roster_with_source(&root, &plain(3), "fixture-rebound");
    let old_ids = ids(&original);
    let new_ids = ids(&rebound);
    assert_eq!(old_ids.len(), 3);
    assert_eq!(new_ids.len(), 3);
    assert!(old_ids.iter().all(|id| !new_ids.contains(id)));
    let content = |roster: &ResolvedRoster| {
        let mut records: Vec<_> = roster
            .advisory()
            .map(|skill| {
                (
                    skill.binding.invocation.as_str().to_owned(),
                    skill.record.source_content.clone(),
                )
            })
            .collect();
        records.sort();
        records
    };
    assert_eq!(content(&original), content(&rebound));
    // Even if descriptions and wire questions happen to be identical, a
    // real source rebinding must invalidate request/cache provenance. Hold
    // all the other fingerprint inputs fixed to isolate this requirement.
    let fingerprint = |roster: &ResolvedRoster| {
        use skillranker::cache::{
            CacheKey, CacheNamespace, CandidateDigest, RequestFingerprintInput, RequestStage,
            compute_request_fingerprint,
        };
        let candidates: Vec<_> = roster
            .advisory()
            .map(|skill| CandidateDigest {
                skill_id: skill.binding.id.clone(),
                content_hash: skill.record.source_content.clone(),
                excerpt_hash: None,
            })
            .collect();
        compute_request_fingerprint(
            &CacheKey::from_bytes([42; 32]),
            &CacheNamespace::new(
                skillranker::identity::HarnessId::new("claude_code").unwrap(),
                1,
            ),
            &RequestFingerprintInput {
                stage: RequestStage::Wide,
                canonical_redacted_state: b"same synthetic request",
                candidates: &candidates,
                questions_digest: [7; 32],
                endpoint_url: "https://api.typesafe.ai/v1/systemone",
                model: "jev-latest",
                prompt_version: "wide-questions-v1",
                adapter_version: "fixture-v1",
                privacy_policy_version: "v1",
                excerpt_strategy: "default",
                paired_wide: None,
            },
        )
    };
    assert_eq!(fingerprint(&original), fingerprint(&original));
    assert_ne!(fingerprint(&original), fingerprint(&rebound));
    assert!(matches!(
        OptionMap::new(&rebound, &old_ids),
        Err(ResolutionError::IneligibleOption)
    ));
    let current = OptionMap::new(&rebound, &new_ids).unwrap();
    assert_eq!(current.entries().len(), 3);
    assert!(
        current
            .entries()
            .values()
            .all(|skill| new_ids.contains(&skill.binding.id))
    );
}

#[test]
fn genuine_wire_variants_preserve_stable_wide_maps_and_exact_decisions() {
    use skillranker::jev::codec::{Answer, CodecError, Question, RequestFormat, WireVariant};
    use skillranker::jev::wide::build_with_variant;
    let root = tree();
    let roster = roster_with(&root, &plain(3));
    let selected = ids(&roster);
    let canonical = build(&roster, &selected, &default_state(), "typesafe/jev", false).unwrap();
    let bindings = |wide: &WideRequest<'_>| {
        wide.options()
            .entries()
            .values()
            .map(|skill| {
                (
                    skill.binding.id.as_str().to_owned(),
                    (
                        skill.binding.invocation.as_str().to_owned(),
                        skill.record.source_content.as_str().to_owned(),
                    ),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    let canonical_bindings = bindings(&canonical);
    for variant in [
        WireVariant::ReverseOptionOrder,
        WireVariant::RenameOptionHandles,
    ] {
        let varied = build_with_variant(
            &roster,
            &selected,
            &default_state(),
            "typesafe/jev",
            false,
            variant,
        )
        .unwrap();
        assert_eq!(bindings(&canonical), bindings(&varied));
        for format in [RequestFormat::TypeSafe, RequestFormat::Cloudflare] {
            let before = canonical.request().to_wire_json(format).unwrap();
            let after = varied.request().to_wire_json(format).unwrap();
            assert_ne!(before, after);
            assert_eq!(before.len(), after.len());
            if variant == WireVariant::ReverseOptionOrder {
                assert_eq!(options(&canonical), options(&varied));
                assert_eq!(
                    serde_json::from_slice::<Value>(&before).unwrap(),
                    serde_json::from_slice::<Value>(&after).unwrap()
                );
                let Question::Choice { criteria, .. } = &canonical.request().questions()["which"]
                else {
                    unreachable!()
                };
                let original = serde_json::to_string(criteria).unwrap();
                let reversed = format!(
                    "{{{}}}",
                    criteria
                        .iter()
                        .rev()
                        .map(|(key, text)| format!(
                            "{}:{}",
                            serde_json::to_string(key).unwrap(),
                            serde_json::to_string(text).unwrap()
                        ))
                        .collect::<Vec<_>>()
                        .join(",")
                );
                let before = String::from_utf8(before).unwrap();
                assert_eq!(before.matches(&original).count(), 1);
                assert_eq!(
                    String::from_utf8(after).unwrap(),
                    before.replacen(&original, &reversed, 1)
                );
            } else {
                assert!(
                    options(&canonical)
                        .iter()
                        .all(|old| !options(&varied).contains(old))
                );
                for skill in &selected {
                    let old = canonical
                        .options()
                        .entries()
                        .iter()
                        .find(|(_, s)| &s.binding.id == skill)
                        .unwrap();
                    let new = varied
                        .options()
                        .entries()
                        .iter()
                        .find(|(_, s)| &s.binding.id == skill)
                        .unwrap();
                    assert_ne!(old.0, new.0);
                    assert_eq!(old.1.record.description_full, new.1.record.description_full);
                }
            }
        }
        for (probabilities, none) in [
            ([0.7, 0.2, 0.1], 0.0),
            ([0.45, 0.45, 0.1], 0.0),
            ([0.6, 0.3, 0.09], 0.0),
            ([0.3, 0.2, 0.1], 0.4),
        ] {
            let by_name: BTreeMap<_, _> = (0..3)
                .map(|i| (format!("skill{i:03}"), probabilities[i]))
                .collect();
            let body = |wide: &WideRequest<'_>| {
                let mut values: BTreeMap<_, _> = wide
                    .options()
                    .entries()
                    .iter()
                    .map(|(option, skill)| {
                        (
                            option.as_str().to_owned(),
                            by_name[skill.binding.invocation.as_str()],
                        )
                    })
                    .collect();
                values.insert(NONE_OPTION.to_owned(), none);
                wide_response_body(&values, (0.9, 0.9, 0.1))
            };
            let before = body(&canonical);
            let after = body(&varied);
            for native in [false, true] {
                let decode = |wide: &WideRequest<'_>, bytes: &[u8]| {
                    if native {
                        let wire: Value = serde_json::from_slice(bytes).unwrap();
                        skillranker::jev::cloudflare_codec::decode_response(
                            wide.request(),
                            &serde_json::to_vec(&json!({"success":true,"result":{"result":wire}}))
                                .unwrap(),
                        )
                    } else {
                        wide.request().decode_response(bytes)
                    }
                };
                let a = decode(&canonical, &before).unwrap();
                let b = decode(&varied, &after).unwrap();
                for (wide, response) in [(&canonical, &a), (&varied, &b)] {
                    let Answer::Choice(choice) = &response.answers["which"] else {
                        unreachable!()
                    };
                    for (option, skill) in wide.options().entries() {
                        assert_eq!(
                            choice.raw_probabilities()[option.as_str()].to_bits(),
                            by_name[skill.binding.invocation.as_str()].to_bits()
                        );
                    }
                }
                let evaluated = |wide, response| {
                    let outcome = evaluate(wide, response, 0.3, Sizes::default()).unwrap();
                    let actual: Vec<_> = outcome
                        .intrinsic_shortlist
                        .iter()
                        .map(|s| {
                            (
                                s.skill.binding.id.as_str().to_owned(),
                                s.wide_probability.to_bits(),
                            )
                        })
                        .collect();
                    let expected_total = if probabilities[2] == 0.09 { 0.99 } else { 1.0 };
                    for shortlisted in &outcome.intrinsic_shortlist {
                        let name = shortlisted.skill.binding.invocation.as_str();
                        assert!(
                            (shortlisted.wide_probability - by_name[name] / expected_total).abs()
                                < 1e-12
                        );
                    }
                    assert!((outcome.none_probability - none / expected_total).abs() < 1e-12);
                    let mut expected: Vec<_> = selected
                        .iter()
                        .map(|id| {
                            let (name, _) = &canonical_bindings[id.as_str()];
                            (id.as_str().to_owned(), by_name[name])
                        })
                        .collect();
                    expected.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    assert_eq!(
                        actual.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                        expected.iter().map(|(id, _)| id).collect::<Vec<_>>()
                    );
                    assert_eq!(shortlist_names(&outcome.decision).len(), 3);
                    (
                        actual,
                        outcome.none_probability.to_bits(),
                        outcome.needs_skill.to_bits(),
                    )
                };
                assert_eq!(evaluated(&canonical, &a), evaluated(&varied, &b));
                let mut foreign: Value = serde_json::from_slice(&after).unwrap();
                foreign["answers"]["which"]["choice"] = json!("foreign-handle");
                assert_eq!(
                    decode(&varied, &serde_json::to_vec(&foreign).unwrap()).err(),
                    Some(CodecError::InvalidChoice)
                );
                if variant == WireVariant::RenameOptionHandles {
                    assert_eq!(
                        decode(&varied, &before).err(),
                        Some(CodecError::OptionMismatch)
                    );
                    assert_eq!(
                        decode(&canonical, &after).err(),
                        Some(CodecError::OptionMismatch)
                    );
                }
            }
        }
    }
}
