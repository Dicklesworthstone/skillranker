#![cfg(unix)]
//! Real ranking -> qualified SQLite -> coverage analysis. The provider is a
//! deterministic test double; the context, policy, finalization and storage paths
//! are production paths, including abstention and partial provider failure.

mod support;

use asupersync::Cx;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use skillranker::config::ConfigSources;
use skillranker::context::source::SourceOptions;
use skillranker::effects::{EffectGate, Scope};
use skillranker::experiments::{GapObservationInput, analyze_coverage_gaps};
use skillranker::jev::OriginScopedCredential;
use skillranker::jev::client::{TransportError, TransportErrorKind, TransportFuture};
use skillranker::jev::codec::{Question, Request};
use skillranker::jev::retry::RetryAfter;
use skillranker::limits::DurationMillis;
use skillranker::pipeline::{JevTransport, RankArgs, execute_pipeline};
use skillranker::privacy::{EffectFlags, NetworkConsent};
use skillranker::roster::LocalPath;
use skillranker::runtime::{EntryClock, ProcessInvocation};
use skillranker::storage::ledger::{GapEventEvidence, LEDGER_TARGET_SCHEMA_VERSION};
use skillranker::storage::{self, LedgerAccess, LedgerLocation, LedgerOpen, LedgerStore};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn invocation() -> ProcessInvocation {
    ProcessInvocation::from_clock(
        EntryClock::capture_with(
            DurationMillis::new("test", 12_000, 30_000).unwrap(),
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

struct Provider {
    need: f64,
    fit: Option<f64>,
    calls: AtomicUsize,
}

impl Provider {
    fn new(need: f64, fit: Option<f64>) -> Self {
        Self {
            need,
            fit,
            calls: AtomicUsize::new(0),
        }
    }
}

impl JevTransport for Provider {
    fn send<'a>(
        &'a self,
        request: &'a Request,
        _credential: Option<&'a OriginScopedCredential>,
        _consent: NetworkConsent,
        _cx: &'a Cx,
        _clock: &'a EntryClock,
    ) -> TransportFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let wide = request.questions().contains_key("which");
            if !wide && self.fit.is_none() {
                return Err(TransportError {
                    kind: TransportErrorKind::InvalidContentType,
                    http_attempt_started: true,
                    retry_after: RetryAfter::Absent,
                });
            }
            let mut answers = serde_json::Map::new();
            for (key, question) in request.questions() {
                match question {
                    Question::Choice { criteria, .. } => {
                        let phase = key == "phase";
                        let choice = if phase {
                            "debugging"
                        } else {
                            criteria
                                .keys()
                                .find(|id| id.as_str() != "__none__")
                                .unwrap()
                        };
                        let probabilities: serde_json::Map<String, Value> = criteria
                            .keys()
                            .map(|id| {
                                let probability = if phase {
                                    if id == "debugging" { 0.65 } else { 0.05 }
                                } else if id == "__none__" {
                                    0.1
                                } else {
                                    0.9 / (criteria.len() - 1) as f64
                                };
                                (id.clone(), json!(probability))
                            })
                            .collect();
                        answers.insert(
                            key.clone(),
                            json!({
                                "type": "choice", "choice": choice,
                                "probabilities": probabilities, "confidence": 0.7
                            }),
                        );
                    }
                    _ => {
                        let noul = if key == "gate::context_suffices" {
                            1.0 - self.need
                        } else if key.starts_with("gate::") {
                            self.need
                        } else if key == "stuck" {
                            0.1
                        } else {
                            self.fit.expect("rerank Fits measured")
                        };
                        answers.insert(key.clone(), json!({"type": "noul", "noul": noul}));
                    }
                }
            }
            request
                .decode_response(
                    &serde_json::to_vec(&json!({
                        "model": "evidence-test", "answers": answers,
                        "usage": {"input_tokens": 80, "output_tokens": 25}
                    }))
                    .unwrap(),
                )
                .map_err(|error| TransportError {
                    kind: TransportErrorKind::Response(error),
                    http_attempt_started: true,
                    retry_after: RetryAfter::Absent,
                })
        })
    }
}

struct Fixture {
    workspace: PathBuf,
    ledger: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = support::private_store_dir("ranking-gap-evidence");
        let workspace = root.join("workspace");
        for skill in ["alpha", "beta"] {
            let dir = workspace.join(".claude/skills").join(skill);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!(
                "---\nname: {skill}\ndescription: Diagnose and repair Rust tests\n---\nInspect failing tests.\n"
            )).unwrap();
        }
        let ledger = root.join("ledger");
        let inv = invocation();
        let report = storage::init_ledger(
            &inv,
            &inv.request_cx().unwrap(),
            LedgerLocation::Directory(ledger.clone()),
        )
        .unwrap();
        assert_eq!(report.schema_version, LEDGER_TARGET_SCHEMA_VERSION);
        assert!(inv.shutdown());
        Self { workspace, ledger }
    }

    fn database(&self) -> Connection {
        Connection::open(self.ledger.join(storage::LEDGER_FILE)).unwrap()
    }

    fn store(&self, inv: &ProcessInvocation, cx: &Cx) -> LedgerStore {
        match storage::open_ledger(
            inv,
            cx,
            LedgerAccess::ExistingOnly,
            LedgerLocation::Directory(self.ledger.clone()),
        )
        .unwrap()
        {
            LedgerOpen::Ready(store) => *store,
            other => panic!("expected qualified store: {other:?}"),
        }
    }

    fn rank(
        &self,
        event_id: &str,
        provider: &Provider,
        flags: EffectFlags,
        incomplete: bool,
        explicit: bool,
    ) -> Value {
        let context = self.workspace.join("context.json");
        fs::write(&context, serde_json::to_vec(&json!({
            "schema_version": 1, "harness": "claude_code", "producer_id": "evidence-test",
            "workspace_root": self.workspace, "session_id": "session", "agent_id": "agent",
            "branch_id": "main", "context_epoch": "epoch",
            "current_request": {"event_id": event_id, "text": "Diagnose and repair failing Rust tests",
                "attachments_omitted": incomplete, "essential_attachment_missing": false},
            "events": [{"event_id": "prior-user", "parent_id": null, "turn_id": "prior-turn",
                "agent_id": "agent", "branch_id": "main", "role": "user", "kind": "message",
                "timestamp_unix_ms": null, "text": "We are fixing the Rust test suite.", "tool": null},
                {"event_id": event_id, "parent_id": "prior-user", "turn_id": event_id,
                "agent_id": "agent", "branch_id": "main", "role": "user", "kind": "message",
                "timestamp_unix_ms": null, "text": "Diagnose and repair failing Rust tests", "tool": null}],
            "explicit_skill_references": [], "supplied_loads": []
        })).unwrap()).unwrap();
        let mut sources = ConfigSources::default();
        sources
            .environment
            .push(("TYPESAFE_API_KEY".into(), "synthetic-evidence-test".into()));
        let args = RankArgs {
            workspace: self.workspace.clone(),
            user_config_root: None,
            home: None,
            cache_dir: Some(self.ledger.with_file_name("cache")),
            ledger_dir: Some(self.ledger.clone()),
            sources,
            gate: EffectGate::new(flags, Scope::Rank).unwrap(),
            source_options: SourceOptions {
                context: Some(LocalPath::new(context)),
                ..Default::default()
            },
            require_skills: if explicit {
                vec![skillranker::identity::SkillId::new("alpha").unwrap()]
            } else {
                Vec::new()
            },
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
            .block_on(execute_pipeline(&inv, &cx, args, Some(provider)))
            .unwrap();
        let value = result.as_value().clone();
        assert!(inv.shutdown());
        value
    }

    fn evidence(&self) -> Vec<GapEventEvidence> {
        let inv = invocation();
        let cx = inv.request_cx().unwrap();
        let result = self
            .store(&inv, &cx)
            .query_gap_evidence(inv.clock(), &cx, now_ms())
            .unwrap();
        assert!(inv.shutdown());
        result.events
    }

    fn legacy_schema(&self, version: u32) {
        let conn = self.database();
        conn.execute_batch("DROP TABLE ranking_evidence;").unwrap();
        if version == 1 {
            conn.execute_batch("DROP TABLE ledger_audit_log;").unwrap();
        }
        conn.execute(
            "DELETE FROM schema_migrations WHERE version > ?1",
            [version],
        )
        .unwrap();
        conn.execute(
            "UPDATE store_meta SET schema_id = ?1",
            [format!("sr-ledger-v{version}")],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
    }
}

fn flags() -> EffectFlags {
    EffectFlags {
        allow_network: true,
        no_cache: true,
        ..Default::default()
    }
}

#[test]
fn low_fit_abstention_retains_real_need_context_phase_and_every_measured_fit() {
    let fixture = Fixture::new();
    let provider = Provider::new(0.8, Some(0.1));
    let document = fixture.rank("low-fit", &provider, flags(), false, false);
    assert_eq!(document["decision"], "abstain", "{document}");
    assert_eq!(document["reason"], "low-fit");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(document["persistence"], "recorded");
    let events = fixture.evidence();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert!((event.needs_skill.unwrap() - 0.8).abs() < 1e-12);
    assert_eq!(event.context_complete, Some(true));
    assert_eq!(event.phase.as_deref(), Some("debugging"));
    assert_eq!(event.max_fit, Some(0.1));
    let candidates: i64 = fixture.database().query_row(
        "SELECT count(*) FROM ranking_candidates WHERE stage='rerank' AND fit_score=0.1 AND excluded=1 AND exclusion_reason='low-fit'", [], |row| row.get(0)
    ).unwrap();
    assert_eq!(candidates, 2);
    let report = analyze_coverage_gaps(&[GapObservationInput {
        event_id: event.event_id.clone(),
        decision: event.decision.clone(),
        reason: event.reason.clone(),
        needs_skill: event.needs_skill,
        max_fit: event.max_fit,
        negative_feedback: event.negative_feedback,
        context_complete: event.context_complete,
        phase: event.phase.clone(),
    }]);
    let report = serde_json::to_value(report).unwrap();
    assert_eq!(report["suspected_gap_events"], 1);
    assert_eq!(
        report["clusters"][0]["category"],
        "high-need-no-fitting-candidate"
    );
    assert_eq!(report["clusters"][0]["phase"], "debugging");
}

#[test]
fn failed_rerank_keeps_measured_wide_evidence_and_unknown_fits() {
    let fixture = Fixture::new();
    let provider = Provider::new(0.8, None);
    let document = fixture.rank("rerank-failure", &provider, flags(), false, false);
    assert_eq!(document["decision"], "unavailable", "{document}");
    let events = fixture.evidence();
    assert_eq!(events.len(), 1);
    assert!((events[0].needs_skill.unwrap() - 0.8).abs() < 1e-12);
    assert_eq!(events[0].context_complete, Some(true));
    assert_eq!(events[0].phase.as_deref(), Some("debugging"));
    assert_eq!(events[0].max_fit, None);
}

#[test]
fn incomplete_context_and_explicit_paths_do_not_fabricate_complete_stage_evidence() {
    let fixture = Fixture::new();
    fixture.rank(
        "partial-context",
        &Provider::new(0.8, Some(0.1)),
        flags(),
        true,
        false,
    );
    let provider = Provider::new(0.8, Some(0.1));
    let document = fixture.rank(
        "explicit",
        &provider,
        EffectFlags {
            offline: true,
            no_cache: true,
            ..Default::default()
        },
        false,
        true,
    );
    assert_eq!(document["decision"], "explicit", "{document}");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let events = fixture.evidence();
    let partial = events
        .iter()
        .find(|event| event.decision == "abstain")
        .unwrap();
    assert_eq!(partial.context_complete, Some(false));
    let explicit = events
        .iter()
        .find(|event| event.decision == "explicit")
        .unwrap();
    assert_eq!(explicit.needs_skill, None);
    assert_eq!(explicit.phase, None);
    assert_eq!(explicit.max_fit, None);
}

#[test]
fn no_ledger_and_no_persist_write_neither_events_nor_evidence() {
    for disabled in [
        EffectFlags {
            no_ledger: true,
            ..flags()
        },
        EffectFlags {
            no_persist: true,
            ..flags()
        },
    ] {
        let fixture = Fixture::new();
        let document = fixture.rank(
            "disabled",
            &Provider::new(0.8, Some(0.1)),
            disabled,
            false,
            false,
        );
        assert_eq!(document["decision"], "abstain");
        let count: i64 = fixture.database().query_row(
            "SELECT (SELECT count(*) FROM ranking_events) + (SELECT count(*) FROM ranking_evidence)", [], |row| row.get(0)
        ).unwrap();
        assert_eq!(count, 0);
    }
}

#[test]
fn legacy_rows_stay_unknown_through_explicit_migration_and_new_rows_gain_evidence() {
    for version in [1, 2] {
        let fixture = Fixture::new();
        fixture.legacy_schema(version);
        fixture.rank(
            "before-migration",
            &Provider::new(0.8, Some(0.1)),
            flags(),
            false,
            false,
        );
        let old = fixture.evidence();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].needs_skill, None);
        assert_eq!(old[0].context_complete, None);
        assert_eq!(old[0].phase, None);
        assert_eq!(old[0].max_fit, Some(0.1));
        let inv = invocation();
        let cx = inv.request_cx().unwrap();
        let reinit =
            storage::init_ledger(&inv, &cx, LedgerLocation::Directory(fixture.ledger.clone()))
                .unwrap();
        assert_eq!(
            reinit.schema_version, version,
            "reinit must not migrate existing history"
        );
        let mut store = fixture.store(&inv, &cx);
        let report = store.migrate_apply(inv.clock(), &cx).unwrap();
        assert_eq!(report.from_version, version);
        assert_eq!(report.to_version, LEDGER_TARGET_SCHEMA_VERSION);
        assert!(report.backup_bytes > 0);
        drop(store);
        assert!(inv.shutdown());
        fixture.rank(
            "after-migration",
            &Provider::new(0.8, Some(0.1)),
            flags(),
            false,
            false,
        );
        let rows = fixture.evidence();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter().filter(|row| row.needs_skill.is_some()).count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.context_complete == Some(true))
                .count(),
            1
        );
        assert_eq!(rows.iter().filter(|row| row.phase.is_some()).count(), 1);
    }
}

#[test]
fn duplicate_finished_delivery_keeps_first_outcome_and_candidate_evidence() {
    let fixture = Fixture::new();
    let first = fixture.rank(
        "same-turn",
        &Provider::new(0.8, Some(0.1)),
        flags(),
        false,
        false,
    );
    let second = fixture.rank(
        "same-turn",
        &Provider::new(0.95, Some(0.9)),
        flags(),
        false,
        false,
    );
    assert_eq!(first["event_id"], second["event_id"]);
    let events = fixture.evidence();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].decision, "abstain");
    assert!((events[0].needs_skill.unwrap() - 0.8).abs() < 1e-12);
    assert_eq!(events[0].max_fit, Some(0.1));
    let count: i64 = fixture
        .database()
        .query_row(
            "SELECT count(*) FROM ranking_candidates WHERE event_id=?1 AND stage='rerank'",
            params![events[0].event_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn successful_retry_replaces_failed_outcome_and_its_partial_evidence_together() {
    let fixture = Fixture::new();
    let failed = fixture.rank(
        "retry-turn",
        &Provider::new(0.8, None),
        flags(),
        false,
        false,
    );
    assert_eq!(failed["decision"], "unavailable");
    let succeeded = fixture.rank(
        "retry-turn",
        &Provider::new(0.65, Some(0.1)),
        flags(),
        false,
        false,
    );
    assert_eq!(succeeded["decision"], "abstain");
    assert_eq!(failed["event_id"], succeeded["event_id"]);
    let events = fixture.evidence();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].decision, "abstain");
    assert!((events[0].needs_skill.unwrap() - 0.65).abs() < 1e-12);
    assert_eq!(events[0].max_fit, Some(0.1));
}

#[test]
fn rejected_candidates_roll_back_event_and_evidence_and_retention_cascades() {
    let fixture = Fixture::new();
    let inv = invocation();
    let cx = inv.request_cx().unwrap();
    let mut store = fixture.store(&inv, &cx);
    let stamp = store.stamp();
    let event = storage::NewRankingEvent {
        event_id: "atomic-evidence".into(),
        verified_delivery_key: None,
        workspace_root: fixture.workspace.to_string_lossy().into(),
        session_id: "session".into(),
        agent_branch: "main".into(),
        mode_channel: "cli".into(),
        policy_version: "ranking-v1".into(),
        schema_version: 1,
        decision: storage::DecisionKind::Abstain,
        reason: "low-fit".into(),
        exposure_state: storage::ExposureState::Prepared,
        elapsed_ms: 20,
        created_at_unix_ms: now_ms() as u64,
        input_tokens: None,
        output_tokens: None,
        snapshot_id: None,
    };
    let mut candidate = storage::NewRankingCandidate {
        event_id: event.event_id.clone(),
        stage: storage::CandidateStage::Rerank,
        skill_id: "alpha".into(),
        skill_version: "revision".into(),
        raw_probability: None,
        normalized_probability: None,
        fit_score: Some(1.1),
        rank_score: None,
        rank_position: None,
        excluded: true,
        exclusion_reason: Some("low-fit".into()),
    };
    let evidence = storage::RankingEvidence {
        needs_skill: Some(0.8),
        context_complete: Some(true),
        phase: Some("debugging".into()),
        cache_status: None,
    };
    assert!(
        store
            .record_ranking_event_with_evidence(
                inv.clock(),
                &cx,
                &event,
                &[candidate.clone()],
                None,
                &[],
                Some(&evidence),
                stamp,
            )
            .is_err()
    );
    let conn = fixture.database();
    let count: i64 = conn.query_row(
        "SELECT (SELECT count(*) FROM ranking_events) + (SELECT count(*) FROM ranking_evidence)",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(
        count, 0,
        "invalid candidate must roll back the entire recording"
    );

    for invalid in [
        storage::RankingEvidence {
            needs_skill: Some(f64::NAN),
            ..evidence.clone()
        },
        storage::RankingEvidence {
            phase: Some("arbitrary retained prose".into()),
            ..evidence.clone()
        },
    ] {
        assert_eq!(
            store.record_ranking_event_with_evidence(
                inv.clock(),
                &cx,
                &event,
                &[],
                None,
                &[],
                Some(&invalid),
                stamp
            ),
            Err(storage::StoreError::InvalidRecord),
        );
    }
    candidate.fit_score = Some(0.1);
    store
        .record_ranking_event_with_evidence(
            inv.clock(),
            &cx,
            &event,
            &[candidate],
            None,
            &[],
            Some(&evidence),
            stamp,
        )
        .unwrap();
    assert_eq!(
        store
            .query_gap_evidence(inv.clock(), &cx, now_ms())
            .unwrap()
            .events[0]
            .needs_skill,
        Some(0.8)
    );
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    conn.execute(
        "DELETE FROM ranking_events WHERE event_id = ?1",
        [&event.event_id],
    )
    .unwrap();
    let children: i64 = conn.query_row(
        "SELECT (SELECT count(*) FROM ranking_evidence) + (SELECT count(*) FROM ranking_candidates)",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(
        children, 0,
        "retiring the event must retire its evidence as well"
    );
    drop(store);
    assert!(inv.shutdown());
}
