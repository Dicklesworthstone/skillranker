#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Focused in-memory gap analysis: deterministic topics, conservative links,
//! literal queries, empty/private evidence, expiry, and owned cancellation.

use skillranker::experiments::gaps::{
    GAP_TEXT_SCHEMA_VERSION, GapLexicalReport, GapNeighborSkill, GapTextEvidence, GapTextExample,
    MAX_EXCERPT_SCALARS, analyze_gap_examples,
};
use skillranker::experiments::{ExperimentError, GapObservationInput};
use skillranker::runtime::ProcessInvocation;

const NOW: u64 = 10_000_000;

fn observation(id: &str) -> GapObservationInput {
    GapObservationInput {
        event_id: id.into(),
        decision: "abstain".into(),
        reason: "low-fit".into(),
        needs_skill: Some(0.8),
        max_fit: Some(0.1),
        negative_feedback: false,
        context_complete: Some(true),
        phase: Some("debugging".into()),
    }
}

fn evidence(rows: &[(&str, &str)]) -> GapTextEvidence {
    GapTextEvidence {
        schema_version: GAP_TEXT_SCHEMA_VERSION,
        examples: rows
            .iter()
            .map(|(id, text)| GapTextExample {
                event_id: (*id).into(),
                excerpt: (*text).into(),
                captured_at_unix_ms: NOW - 1_000,
                expires_at_unix_ms: NOW + 1_000,
            })
            .collect(),
    }
}

fn analyze(
    rows: &[GapObservationInput],
    evidence: &GapTextEvidence,
    skills: &[GapNeighborSkill],
) -> GapLexicalReport {
    let invocation = ProcessInvocation::enter().unwrap();
    let cx = invocation.request_cx().unwrap();
    let result = invocation
        .runtime()
        .block_on(analyze_gap_examples(
            &cx,
            &invocation.clock(),
            NOW,
            rows,
            evidence,
            skills,
        ))
        .unwrap();
    assert!(invocation.shutdown());
    result
}

#[test]
fn topics_and_neighbors_are_stable_under_all_input_permutations() {
    let rows = [
        ("db-a", "PostgreSQL schema migration transaction deadlock"),
        ("db-b", "PostgreSQL schema migration transaction recovery"),
        ("tls-a", "Certificate rotation renewal HTTPS expiry"),
        ("tls-b", "Certificate rotation renewal HTTPS deployment"),
        ("sky", "Telescope nebula astronomy observatory"),
    ];
    let mut observations: Vec<_> = rows.iter().map(|(id, _)| observation(id)).collect();
    let mut input = evidence(&rows);
    let mut skills = vec![
        GapNeighborSkill {
            skill_id: "database".into(),
            invocation_name: "postgres-migration".into(),
            content_hash: "revision-1".into(),
            description: "PostgreSQL schema migration transaction recovery".into(),
        },
        GapNeighborSkill {
            skill_id: "tls".into(),
            invocation_name: "certificate-rotation".into(),
            content_hash: "revision-2".into(),
            description: "Certificate rotation renewal HTTPS expiry".into(),
        },
    ];
    let first = analyze(&observations, &input, &skills);
    observations.reverse();
    input.examples.rotate_left(2);
    skills.reverse();
    let second = analyze(&observations, &input, &skills);
    assert_eq!(first, second);
    assert!(!first.actionable);
    assert_eq!(first.clusters.len(), 2);
    assert_eq!(first.clusters[0].event_ids, ["db-a", "db-b"]);
    assert_eq!(first.clusters[1].event_ids, ["tls-a", "tls-b"]);
    assert_eq!(first.unclustered_event_ids, ["sky"]);
    assert_eq!(first.examples[0].skill_neighbors[0].skill_id, "database");
    assert!(first.notice.contains("unverified"));
}

#[test]
fn shared_generic_words_and_one_content_word_do_not_create_a_topic() {
    let rows = [
        ("a", "Please explain database migration"),
        ("b", "Please explain telescope optics"),
        ("c", "Please explain certificate rotation"),
    ];
    let observations: Vec<_> = rows.iter().map(|(id, _)| observation(id)).collect();
    let report = analyze(&observations, &evidence(&rows), &[]);
    assert_eq!(report.evidence.analyzed_examples, 3);
    assert!(
        report
            .examples
            .iter()
            .all(|example| !example.neighbors.is_empty())
    );
    assert!(
        report
            .examples
            .iter()
            .flat_map(|example| &example.neighbors)
            .all(|neighbor| neighbor.shared_terms == 1)
    );
    assert!(report.clusters.is_empty());
    assert_eq!(report.unclustered_event_ids, ["a", "b", "c"]);
}

#[test]
fn overlapping_words_below_the_declared_jaccard_threshold_remain_unclustered() {
    let left = "shared anchor alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo";
    let right =
        "shared anchor lemon mango nectarine orange papaya quince raspberry strawberry tomato ugli";
    let rows = [("left", left), ("right", right)];
    let observations: Vec<_> = rows.iter().map(|(id, _)| observation(id)).collect();
    let report = analyze(&observations, &evidence(&rows), &[]);
    assert!(report.examples[0].neighbors[0].mutual);
    assert_eq!(report.examples[0].neighbors[0].shared_terms, 2);
    assert!(report.examples[0].neighbors[0].jaccard < report.limits.minimum_token_jaccard);
    assert!(report.clusters.is_empty());
}

#[test]
fn user_query_syntax_cannot_select_the_skill_kind_or_broaden_literal_neighbors() {
    let rows = [
        ("plain", "galaxy observatory astronomy"),
        (
            "syntax",
            "galaxy observatory astronomy\" OR title:\"srgapskillkind\"",
        ),
    ];
    let observations: Vec<_> = rows.iter().map(|(id, _)| observation(id)).collect();
    let skill = GapNeighborSkill {
        skill_id: "unrelated".into(),
        invocation_name: "database-migrations".into(),
        content_hash: "revision".into(),
        description: "PostgreSQL schema transactions deadlocks".into(),
    };
    let report = analyze(&observations, &evidence(&rows), &[skill]);
    assert_eq!(report.clusters.len(), 1);
    assert!(
        report
            .examples
            .iter()
            .all(|example| example.skill_neighbors.is_empty())
    );
}

#[test]
fn secret_only_and_expired_examples_cannot_create_topics_or_an_index() {
    let rows = [
        ("secret", "ghp_123456789012345678901234567890123456"),
        ("expired", "PostgreSQL schema migration"),
    ];
    let observations: Vec<_> = rows.iter().map(|(id, _)| observation(id)).collect();
    let mut input = evidence(&rows);
    input.examples[1].expires_at_unix_ms = NOW;
    let skill = GapNeighborSkill {
        skill_id: "database".into(),
        invocation_name: "postgres-migrations".into(),
        content_hash: "revision".into(),
        description: "PostgreSQL schema migration".into(),
    };
    let report = analyze(&observations, &input, &[skill]);
    assert_eq!(report.evidence.empty_examples, 1);
    assert_eq!(report.evidence.expired_examples, 1);
    assert_eq!(report.evidence.redactions, 1);
    assert_eq!(report.evidence.missing_text_events, 2);
    assert_eq!(report.evidence.roster_skills_indexed, 0);
    assert!(report.examples.is_empty());
    assert!(report.clusters.is_empty());
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("1234567890")
    );
}

#[test]
fn unicode_input_bound_is_in_scalars_and_duplicate_json_keys_are_rejected() {
    let valid = evidence(&[("unicode", &"🦀".repeat(MAX_EXCERPT_SCALARS))]);
    let bytes = serde_json::to_vec(&valid).unwrap();
    assert!(GapTextEvidence::from_json_bytes(&bytes).is_ok());
    let invalid = evidence(&[("unicode", &"🦀".repeat(MAX_EXCERPT_SCALARS + 1))]);
    assert!(GapTextEvidence::from_json_bytes(&serde_json::to_vec(&invalid).unwrap()).is_err());
    assert!(
        GapTextEvidence::from_json_bytes(
            br#"{"schema_version":1,"schema_version":1,"examples":[]}"#
        )
        .is_err()
    );
    assert!(GapTextEvidence::from_json_bytes(br#"{"schema_version":1,"examples":[{"event_id":"a","event_id":"a","excerpt":"valid text","captured_at_unix_ms":1,"expires_at_unix_ms":2}]}"#).is_err());
}

#[test]
fn cancelled_analysis_does_not_publish_an_empty_success() {
    let invocation = ProcessInvocation::enter().unwrap();
    let cx = invocation.request_cx().unwrap();
    invocation.cancel_user(&cx);
    let error = invocation
        .runtime()
        .block_on(analyze_gap_examples(
            &cx,
            &invocation.clock(),
            NOW,
            &[observation("a")],
            &evidence(&[("a", "PostgreSQL schema migration")]),
            &[],
        ))
        .unwrap_err();
    assert_eq!(error, ExperimentError::Cancelled);
    assert!(invocation.shutdown());
}
