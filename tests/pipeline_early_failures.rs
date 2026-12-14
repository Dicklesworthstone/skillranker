#![cfg(unix)]
//! Known turns' local failures reach operational and coverage reports without
//! manufacturing inference evidence or retaining request prose.

mod support;

use asupersync::Cx;
use rusqlite::Connection;
use serde_json::{Value, json};
use skillranker::config::ConfigSources;
use skillranker::context::source::SourceOptions;
use skillranker::effects::{EffectGate, Scope};
use skillranker::experiments::{GapObservationInput, analyze_coverage_gaps};
use skillranker::identity::SkillId;
use skillranker::jev::OriginScopedCredential;
use skillranker::jev::client::TransportFuture;
use skillranker::jev::codec::Request;
use skillranker::limits::DurationMillis;
use skillranker::pipeline::{JevTransport, PipelineFailure, RankArgs, execute_pipeline};
use skillranker::privacy::{EffectFlags, NetworkConsent};
use skillranker::roster::LocalPath;
use skillranker::runtime::{EntryClock, ProcessInvocation};
use skillranker::storage::ledger::GapEventEvidence;
use skillranker::storage::{self, LedgerAccess, LedgerLocation, LedgerOpen, StatsValueReport};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const PRIVATE_REQUEST: &str = "Investigate zqxvretrievaltoken PRIVATE_REQUEST_NOT_FOR_LEDGER";

struct NoProvider;

impl JevTransport for NoProvider {
    fn send<'a>(
        &'a self,
        _request: &'a Request,
        _credential: Option<&'a OriginScopedCredential>,
        _consent: NetworkConsent,
        _cx: &'a Cx,
        _clock: &'a EntryClock,
    ) -> TransportFuture<'a> {
        panic!("local failures and explicit resolution must not call a provider")
    }
}

fn invocation() -> ProcessInvocation {
    ProcessInvocation::from_clock(
        EntryClock::capture_with(
            DurationMillis::new("test", 30_000, 30_000).unwrap(),
            DurationMillis::new("cleanup", 500, 30_000).unwrap(),
        )
        .unwrap(),
    )
    .unwrap()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn offline() -> EffectFlags {
    EffectFlags {
        offline: true,
        ..Default::default()
    }
}

fn assert_cache_not_checked(stats: &StatsValueReport, events: u64) {
    assert_eq!(stats.provider.cache_served_events, 0);
    assert_eq!(stats.provider.cache_lookup_events, 0);
    assert_eq!(stats.provider.cache_not_checked_events, events);
    assert_eq!(stats.provider.cache_unknown_events, 0);
    assert_eq!(stats.provider.cache_hit_rate, None);
}

struct Fixture {
    workspace: PathBuf,
    ledger: PathBuf,
}

impl Fixture {
    fn new(skill_count: usize) -> Self {
        let root = support::private_store_dir("early-ranking-failures");
        let workspace = root.join("workspace");
        fs::create_dir_all(workspace.join(".git")).unwrap();
        for index in 0..skill_count {
            let name = format!("housekeeping_{index}");
            let directory = workspace.join(".claude/skills").join(&name);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("SKILL.md"), format!(
                "---\nname: {name}\ndescription: Housekeeping routines clean spare closets\n---\nProcedure.\n"
            )).unwrap();
        }
        let ledger = root.join("ledger");
        let inv = invocation();
        storage::init_ledger(
            &inv,
            &inv.request_cx().unwrap(),
            LedgerLocation::Directory(ledger.clone()),
        )
        .unwrap();
        assert!(inv.shutdown());
        Self { workspace, ledger }
    }

    fn context(&self, event: &str) -> Value {
        json!({
            "schema_version": 1, "harness": "claude_code", "producer_id": "fixture-producer",
            "workspace_root": self.workspace, "session_id": "fixture-session",
            "agent_id": "agent", "branch_id": "main", "context_epoch": "epoch",
            "current_request": {"event_id": event, "text": PRIVATE_REQUEST,
                "attachments_omitted": false, "essential_attachment_missing": false},
            "events": [
                {"event_id": "prior-user", "parent_id": null, "turn_id": "prior-turn",
                    "agent_id": "agent", "branch_id": "main", "role": "user", "kind": "message",
                    "timestamp_unix_ms": null, "text": "Analyze zqxvpreviousdiagnostic", "tool": null},
                {"event_id": event, "parent_id": "prior-user", "turn_id": event,
                    "agent_id": "agent", "branch_id": "main", "role": "user", "kind": "message",
                    "timestamp_unix_ms": null, "text": PRIVATE_REQUEST, "tool": null}
            ],
            "explicit_skill_references": [], "supplied_loads": []
        })
    }

    fn rank(
        &self,
        context: &Value,
        flags: EffectFlags,
        required: Option<&str>,
    ) -> Result<Value, PipelineFailure> {
        let path = self.workspace.join("context.json");
        fs::write(&path, serde_json::to_vec(context).unwrap()).unwrap();
        let args = RankArgs {
            workspace: self.workspace.clone(),
            user_config_root: None,
            home: None,
            cache_dir: None,
            ledger_dir: Some(self.ledger.clone()),
            sources: ConfigSources::default(),
            gate: EffectGate::new(flags, Scope::Rank).unwrap(),
            source_options: SourceOptions {
                context: Some(LocalPath::new(path)),
                ..Default::default()
            },
            require_skills: required
                .into_iter()
                .map(|id| SkillId::new(id).unwrap())
                .collect(),
            shortlist_ids: Vec::new(),
            roster_file: None,
            explain: false,
            why_not: None,
            cursor: None,
            output_json: true,
            output_table: false,
            dry_run: false,
            save_case: None,
        };
        let inv = invocation();
        let cx = inv.request_cx().unwrap();
        let result = inv
            .runtime()
            .block_on(execute_pipeline(&inv, &cx, args, Some(&NoProvider)))
            .map(|document| document.as_value().clone());
        assert!(inv.shutdown());
        result
    }

    fn reports(&self) -> (Vec<GapEventEvidence>, StatsValueReport) {
        let inv = invocation();
        let cx = inv.request_cx().unwrap();
        let mut store = match storage::open_ledger(
            &inv,
            &cx,
            LedgerAccess::ExistingOnly,
            LedgerLocation::Directory(self.ledger.clone()),
        )
        .unwrap()
        {
            LedgerOpen::Ready(store) => *store,
            other => panic!("expected qualified store: {other:?}"),
        };
        let as_of = now_ms();
        let gaps = store.query_gap_evidence(inv.clock(), &cx, as_of).unwrap();
        let stats = store.query_value_stats(0, as_of, false).unwrap();
        drop(store);
        assert!(inv.shutdown());
        (gaps.events, stats)
    }

    fn database(&self) -> Connection {
        Connection::open(self.ledger.join(storage::LEDGER_FILE)).unwrap()
    }

    fn assert_metadata_only(&self) {
        let counts: (i64, i64, i64, i64) = self.database().query_row(
            "SELECT (SELECT count(*) FROM ranking_candidates),
                    (SELECT count(*) FROM provider_attempts),
                    (SELECT count(*) FROM roster_snapshots),
                    (SELECT count(*) FROM ranking_events
                     WHERE snapshot_id IS NOT NULL OR input_tokens IS NOT NULL OR output_tokens IS NOT NULL)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(counts, (0, 0, 0, 0));
        for file in [
            storage::LEDGER_FILE.to_owned(),
            format!("{}-wal", storage::LEDGER_FILE),
        ] {
            let path = self.ledger.join(file);
            if path.exists() {
                let bytes = fs::read(path).unwrap();
                assert!(
                    !bytes
                        .windows(b"PRIVATE_REQUEST_NOT_FOR_LEDGER".len())
                        .any(|window| window == b"PRIVATE_REQUEST_NOT_FOR_LEDGER"),
                    "failure accounting persisted request prose"
                );
            }
        }
    }
}

#[test]
fn overflow_retrieval_miss_reaches_operational_stats_and_default_gap_analysis() {
    let fixture = Fixture::new(255);
    let document = fixture
        .rank(&fixture.context("overflow"), offline(), None)
        .unwrap();
    assert_eq!(document["error"]["kind"], "retrieval-empty", "{document}");
    assert_eq!(document["usage"]["http_attempts"], 0);
    assert_eq!(document["persistence"], "recorded");
    let (events, stats) = fixture.reports();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_id, document["event_id"]);
    assert_eq!(events[0].decision, "unavailable");
    assert_eq!(events[0].reason, "retrieval-empty");
    assert_eq!(events[0].context_complete, Some(true));
    assert_eq!(events[0].needs_skill, None);
    assert_eq!(events[0].phase, None);
    assert_eq!(events[0].max_fit, None);
    assert_eq!(stats.turns.total_evaluated, 1);
    assert_eq!(stats.turns.operational_failures, 1);
    assert_eq!(stats.turns.in_flight_or_killed, 0);
    assert_eq!(stats.turns.valid_abstentions, 0);
    assert_cache_not_checked(&stats, 1);
    let report = analyze_coverage_gaps(&[GapObservationInput {
        event_id: events[0].event_id.clone(),
        decision: events[0].decision.clone(),
        reason: events[0].reason.clone(),
        needs_skill: events[0].needs_skill,
        max_fit: events[0].max_fit,
        negative_feedback: false,
        context_complete: events[0].context_complete,
        phase: events[0].phase.clone(),
    }]);
    assert_eq!(report.suspected_gap_events, 1);
    assert_eq!(report.clusters[0].category, "lexical-overflow-miss");
    fixture.assert_metadata_only();
}

#[test]
fn omitted_essential_context_and_unresolved_explicit_skills_are_recorded_without_inference() {
    let fixture = Fixture::new(1);
    let mut omitted = fixture.context("omitted-attachment");
    omitted["current_request"]["attachments_omitted"] = json!(true);
    omitted["current_request"]["essential_attachment_missing"] = json!(true);
    let document = fixture.rank(&omitted, offline(), None).unwrap();
    assert_eq!(document["error"]["kind"], "insufficient-context");
    let document = fixture
        .rank(
            &fixture.context("missing-explicit"),
            offline(),
            Some("missing-skill"),
        )
        .unwrap();
    assert_eq!(document["error"]["kind"], "unresolved-explicit");
    let (events, stats) = fixture.reports();
    assert_eq!(events.len(), 2);
    assert_eq!(stats.turns.operational_failures, 2);
    assert_cache_not_checked(&stats, 2);
    let omitted = events
        .iter()
        .find(|event| event.reason == "insufficient-context")
        .unwrap();
    assert_eq!(omitted.context_complete, Some(false));
    for event in &events {
        assert_eq!(event.decision, "unavailable");
        assert_eq!((event.needs_skill, event.max_fit), (None, None));
        assert_eq!(event.phase, None);
    }
    fixture.assert_metadata_only();
}

#[test]
fn failures_before_roster_admission_preserve_unknown_context_and_producer_isolation() {
    let fixture = Fixture::new(0);
    let mut context = fixture.context("shared-turn");
    context["events"] = json!([]);
    context["current_request"]["text"] = json!("continue");
    for producer in ["first-producer", "second-producer"] {
        context["producer_id"] = json!(producer);
        let failure = fixture.rank(&context, offline(), None).unwrap_err();
        assert_eq!(failure.1, "insufficient-context");
    }
    let (events, stats) = fixture.reports();
    assert_eq!(events.len(), 2);
    assert_ne!(events[0].event_id, events[1].event_id);
    assert_eq!(stats.turns.operational_failures, 2);
    assert_cache_not_checked(&stats, 2);
    for event in events {
        assert_eq!(event.context_complete, None);
        assert_eq!(event.needs_skill, None);
        assert_eq!(event.max_fit, None);
    }
    let sessions: i64 = fixture
        .database()
        .query_row(
            "SELECT count(DISTINCT session_id) FROM ranking_events",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sessions, 2);
    fixture.assert_metadata_only();
}

#[test]
fn unavailable_documents_from_empty_roster_also_finalize_a_failure() {
    let fixture = Fixture::new(0);
    let document = fixture
        .rank(&fixture.context("empty-roster"), offline(), None)
        .unwrap();
    assert_eq!(document["error"]["kind"], "empty-roster");
    let (events, stats) = fixture.reports();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].reason, "empty-roster");
    assert_eq!(stats.turns.operational_failures, 1);
    assert_cache_not_checked(&stats, 1);
    fixture.assert_metadata_only();
}

#[test]
fn unknown_import_attribution_never_gets_a_guessed_early_event() {
    for field in [
        "producer_id",
        "session_id",
        "agent_id",
        "branch_id",
        "context_epoch",
    ] {
        let fixture = Fixture::new(1);
        let mut context = fixture.context("unattributed");
        context[field] = Value::Null;
        context["current_request"]["essential_attachment_missing"] = json!(true);
        let document = fixture.rank(&context, offline(), None).unwrap();
        assert_eq!(document["decision"], "unavailable", "{field}: {document}");
        assert!(
            fixture.reports().0.is_empty(),
            "{field} supplied a fallback identity"
        );
    }

    // Even when later normalization derives an invocation-local prompt ID,
    // the original missing event identity cannot establish an early ledger row.
    let fixture = Fixture::new(0);
    let mut context = fixture.context("anonymous-request");
    context["current_request"]["event_id"] = Value::Null;
    context["current_request"]["text"] = json!("continue");
    context["events"] = json!([]);
    let failure = fixture.rank(&context, offline(), None).unwrap_err();
    assert_eq!(failure.1, "insufficient-context");
    assert!(fixture.reports().0.is_empty());
}

#[test]
fn no_ledger_no_persist_and_dry_run_do_not_record_early_failures() {
    for flags in [
        EffectFlags {
            no_ledger: true,
            ..offline()
        },
        EffectFlags {
            no_persist: true,
            ..offline()
        },
        EffectFlags {
            dry_run: true,
            ..offline()
        },
    ] {
        let fixture = Fixture::new(1);
        let mut context = fixture.context("disabled");
        context["current_request"]["essential_attachment_missing"] = json!(true);
        let document = fixture.rank(&context, flags, None).unwrap();
        assert_eq!(document["decision"], "unavailable");
        assert!(fixture.reports().0.is_empty());
        fixture.assert_metadata_only();
    }
}

#[test]
fn a_later_success_replaces_one_failed_turn_without_duplicate_or_failure_overwrite() {
    let fixture = Fixture::new(1);
    let context = fixture.context("retry-turn");
    let failure = fixture
        .rank(&context, offline(), Some("missing-skill"))
        .unwrap();
    assert_eq!(failure["decision"], "unavailable");
    let success = fixture
        .rank(&context, offline(), Some("housekeeping_0"))
        .unwrap();
    assert_eq!(success["decision"], "explicit");
    assert_eq!(failure["event_id"], success["event_id"]);
    let repeated = fixture
        .rank(&context, offline(), Some("missing-skill"))
        .unwrap();
    assert_eq!(repeated["decision"], "unavailable");
    let (events, stats) = fixture.reports();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].decision, "explicit");
    assert_eq!(stats.turns.operational_failures, 0);
    assert_eq!(stats.turns.explicit_requirements, 1);
    assert_cache_not_checked(&stats, 1);
}
