#![cfg(unix)]
//! Production ranking and feedback paths retain the local eligibility of the
//! historical turn. Jev is a deterministic transport fixture; context parsing,
//! admission, alias discovery, output validation and SQLite are real.

mod support;

use asupersync::Cx;
use rusqlite::Connection;
use serde_json::{Value, json};
use skillranker::config::ConfigSources;
use skillranker::context::source::SourceOptions;
use skillranker::effects::{EffectGate, Scope};
use skillranker::identity::ContentHash;
use skillranker::jev::OriginScopedCredential;
use skillranker::jev::client::{TransportError, TransportErrorKind, TransportFuture};
use skillranker::jev::codec::{Question, Request};
use skillranker::jev::retry::RetryAfter;
use skillranker::limits::DurationMillis;
use skillranker::pipeline::{JevTransport, RankArgs, execute_pipeline};
use skillranker::privacy::{EffectFlags, NetworkConsent};
use skillranker::roster::LocalPath;
use skillranker::runtime::{EntryClock, ProcessInvocation};
use skillranker::storage::{self, LedgerLocation, SnapshotMember};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const TASK: &str = "Diagnose and repair failing Rust tests";
const REFERENCE: &str = "---\nname: beta\ndescription: Diagnose and repair Rust tests\nusage: reference\n---\nComplete static reference for the test suite.\n";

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

#[derive(Default)]
struct Provider {
    calls: AtomicUsize,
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
                        let value = if key == "gate::context_suffices" {
                            0.2
                        } else {
                            0.8
                        };
                        answers.insert(key.clone(), json!({"type": "noul", "noul": value}));
                    }
                }
            }
            request
                .decode_response(
                    &serde_json::to_vec(&json!({
                        "model": "historical-feedback-fixture", "answers": answers,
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
    root: PathBuf,
    workspace: PathBuf,
    ledger: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = support::private_store_dir("ranking-feedback-eligibility");
        let workspace = root.join("workspace");
        for dir in ["home", "config", "cache", "data", "state"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for (name, body) in [
            (
                "alpha",
                "---\nname: alpha\ndescription: Diagnose and repair Rust tests\n---\nInspect failing tests.\n",
            ),
            ("beta", REFERENCE),
        ] {
            let dir = workspace.join(".claude/skills").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), body).unwrap();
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
        Self {
            root,
            workspace,
            ledger,
        }
    }

    fn command(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .current_dir(&self.workspace)
            .args(args)
            .args(["--dir", self.ledger.to_str().unwrap(), "--json"])
            .output()
            .unwrap()
    }

    fn rank(&self, turn: &str, prompt: &str, loaded_result: Option<&str>) -> Value {
        let event =
            |id: &str, parent: Option<&str>, role: &str, kind: &str, text: &str, tool: Value| {
                json!({
                    "event_id": id, "parent_id": parent, "turn_id": "prior-turn",
                    "agent_id": null, "branch_id": null, "role": role, "kind": kind,
                    "timestamp_unix_ms": null, "text": text, "tool": tool
                })
            };
        let mut events = vec![event(
            "root",
            None,
            "user",
            "message",
            "We are fixing the Rust test suite.",
            Value::Null,
        )];
        let parent = if let Some(result) = loaded_result {
            events.push(event(
                "invoke",
                Some("root"),
                "assistant",
                "tool_invocation",
                "",
                json!({
                    "call_id": "reference-call", "name": "Skill", "status": "attempted",
                    "arguments": json!({"skill": "beta"}).to_string(), "result": null
                }),
            ));
            events.push(event(
                "result",
                Some("invoke"),
                "tool",
                "tool_result",
                "",
                json!({
                    "call_id": "reference-call", "name": "Skill", "status": "succeeded",
                    "arguments": null, "result": result
                }),
            ));
            "result"
        } else {
            "root"
        };
        events.push(event(
            turn,
            Some(parent),
            "user",
            "message",
            prompt,
            Value::Null,
        ));
        let context = self.workspace.join(format!("context-{turn}.json"));
        fs::write(
            &context,
            serde_json::to_vec(&json!({
                "schema_version": 1, "harness": "claude_code",
                "producer_id": "historical-feedback-fixture",
                "workspace_root": self.workspace, "session_id": "session",
                "agent_id": null, "branch_id": null, "context_epoch": null,
                "current_request": {"event_id": turn, "text": prompt,
                    "attachments_omitted": false, "essential_attachment_missing": false},
                "events": events, "explicit_skill_references": [], "supplied_loads": []
            }))
            .unwrap(),
        )
        .unwrap();
        let mut sources = ConfigSources::default();
        sources.environment.push((
            "TYPESAFE_API_KEY".into(),
            "synthetic-feedback-fixture".into(),
        ));
        let args = RankArgs {
            workspace: self.workspace.clone(),
            user_config_root: Some(self.root.join("config")),
            home: Some(self.root.join("home")),
            cache_dir: Some(self.root.join("cache")),
            ledger_dir: Some(self.ledger.clone()),
            sources,
            gate: EffectGate::new(
                EffectFlags {
                    allow_network: true,
                    no_cache: true,
                    ..Default::default()
                },
                Scope::Rank,
            )
            .unwrap(),
            source_options: SourceOptions {
                context: Some(LocalPath::new(context)),
                ..Default::default()
            },
            require_skills: Vec::new(),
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
        let provider = Provider::default();
        let inv = invocation();
        let result = inv
            .runtime()
            .block_on(execute_pipeline(
                &inv,
                &inv.request_cx().unwrap(),
                args,
                Some(&provider),
            ))
            .unwrap();
        let value = result.as_value().clone();
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            if value["decision"] == "explicit" {
                0
            } else {
                2
            },
            "{value}"
        );
        assert!(inv.shutdown());
        value
    }

    fn database(&self) -> Connection {
        Connection::open(self.ledger.join(storage::LEDGER_FILE)).unwrap()
    }

    fn snapshot(&self, event: &str) -> (String, Vec<SnapshotMember>) {
        let (id, members): (String, String) = self
            .database()
            .query_row(
                "SELECT s.snapshot_id, s.members_json FROM roster_snapshots s
             JOIN ranking_events e ON e.snapshot_id = s.snapshot_id WHERE e.event_id = ?1",
                [event],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        (id, serde_json::from_str(&members).unwrap())
    }

    fn judgment_count(&self, event: &str) -> i64 {
        self.database()
            .query_row(
                "SELECT count(*) FROM judgments WHERE attributed_event_id = ?1",
                [event],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn correct(&self, event: &str, original: &str, alternative: &str) -> Output {
        self.command(&[
            "feedback",
            event,
            "--skill",
            original,
            "--instead",
            alternative,
        ])
    }

    fn assert_ineligible(&self, event: &str, reason: &str) {
        let (_, members) = self.snapshot(event);
        let beta = member(&members, "beta");
        assert!(!beta.eligible);
        assert_eq!(beta.exclusion_reason.as_deref(), Some(reason));
        let result = self.correct(event, "alpha", "beta");
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        let value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("ineligible"),
            "{value}"
        );
        assert_eq!(self.judgment_count(event), 0);
    }

    fn assert_allowed(&self, event: &str) {
        let result = self.correct(event, "alpha", "beta");
        assert!(result.status.success(), "{result:?}");
        let value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(value["status"], "paired-correction");
        assert_eq!(self.judgment_count(event), 2);
    }
}

fn event_id(doc: &Value) -> &str {
    doc["event_id"].as_str().unwrap()
}

fn member<'a>(members: &'a [SnapshotMember], invocation: &str) -> &'a SnapshotMember {
    members
        .iter()
        .find(|member| member.invocation_name.as_deref() == Some(invocation))
        .unwrap()
}

#[test]
fn exclusions_change_snapshot_identity_and_corrections_use_the_historical_turn() {
    let f = Fixture::new();
    let excluded = f.rank(
        "excluded",
        "Do not use skill beta. Diagnose and repair failing Rust tests",
        None,
    );
    assert_eq!(excluded["decision"], "ranked");
    let allowed = f.rank("allowed", TASK, None);
    let repeated = f.rank("allowed-again", TASK, None);
    let excluded_snapshot = f.snapshot(event_id(&excluded)).0;
    let allowed_snapshot = f.snapshot(event_id(&allowed)).0;
    assert_ne!(excluded_snapshot, allowed_snapshot);
    assert_eq!(allowed_snapshot, f.snapshot(event_id(&repeated)).0);
    // Today's identical disk roster allows beta. The previous turn did not.
    f.assert_ineligible(event_id(&excluded), "excluded");
    f.assert_allowed(event_id(&allowed));
}

#[test]
fn snoozed_alternatives_are_not_missed_recommendations_and_clearing_restores_them() {
    let f = Fixture::new();
    let initial = f.rank("before-snooze", TASK, None);
    let (_, members) = f.snapshot(event_id(&initial));
    let beta_id = &member(&members, "beta").skill_id;
    let muted = f.command(&[
        "snooze",
        event_id(&initial),
        "--skill",
        beta_id,
        "--for",
        "30m",
        "--apply",
    ]);
    assert!(muted.status.success(), "{muted:?}");
    let snoozed = f.rank("during-snooze", TASK, None);
    f.assert_ineligible(event_id(&snoozed), "snoozed");
    let clear = f.command(&["snooze", event_id(&initial), "--clear", "--apply"]);
    assert!(clear.status.success(), "{clear:?}");
    let restored = f.rank("after-snooze", TASK, None);
    assert_eq!(
        f.snapshot(event_id(&initial)).0,
        f.snapshot(event_id(&restored)).0
    );
    f.assert_allowed(event_id(&restored));
    f.assert_ineligible(event_id(&snoozed), "snoozed");
}

#[test]
fn only_proven_loaded_reference_content_is_ineligible_for_a_correction() {
    let f = Fixture::new();
    let loaded = f.rank("proven-load", TASK, Some(REFERENCE));
    f.assert_ineligible(event_id(&loaded), "already-loaded");
    let uncertain = f.rank("unknown-version", TASK, Some("Loaded successfully"));
    let (_, members) = f.snapshot(event_id(&uncertain));
    assert!(member(&members, "beta").eligible);
    assert_ne!(
        f.snapshot(event_id(&loaded)).0,
        f.snapshot(event_id(&uncertain)).0
    );
    f.assert_allowed(event_id(&uncertain));
}

#[test]
fn hardlinked_explicit_aliases_keep_real_paths_hashes_and_one_feedback_identity() {
    let f = Fixture::new();
    let original = f.workspace.join(".claude/skills/alpha/SKILL.md");
    let alias_dir = f.workspace.join(".claude/skills/alias");
    fs::create_dir_all(&alias_dir).unwrap();
    fs::hard_link(&original, alias_dir.join("SKILL.md")).unwrap();
    let content_hash = ContentHash::from_bytes(&fs::read(&original).unwrap());
    // One of these is necessarily a noncanonical binding of the physical file.
    for (turn, name) in [("original-explicit", "alpha"), ("alias-explicit", "alias")] {
        let doc = f.rank(turn, &format!("Use skill {name}."), None);
        assert_eq!(doc["decision"], "explicit", "{doc}");
        assert_eq!(doc["skills"][0]["invocation_name"], name);
        assert_eq!(doc["skills"][0]["content_hash"], content_hash.as_str());
        let path = doc["skills"][0]["path"].as_str().unwrap();
        assert_eq!(fs::read(path).unwrap(), fs::read(&original).unwrap());
    }
    let ranked = f.rank("aliases-advisory", TASK, None);
    let (snapshot_id, members) = f.snapshot(event_id(&ranked));
    assert!(!snapshot_id.is_empty());
    assert_eq!(
        members.len(),
        2,
        "aliases must remain one physical roster member"
    );
    let physical = members
        .iter()
        .find(|entry| !entry.aliases.is_empty())
        .unwrap();
    assert_eq!(physical.aliases.len(), 1);
    let alias = &physical.aliases[0];
    let same = f.correct(event_id(&ranked), &physical.skill_id, &alias.skill_id);
    assert_eq!(same.status.code(), Some(2), "{same:?}");
    assert_eq!(f.judgment_count(event_id(&ranked)), 0);
    let valid = f.correct(event_id(&ranked), "beta", &alias.invocation_name);
    assert!(valid.status.success(), "{valid:?}");
    let value: Value = serde_json::from_slice(&valid.stdout).unwrap();
    assert_eq!(value["alternative_skill_id"], physical.skill_id);
    assert_eq!(f.judgment_count(event_id(&ranked)), 2);
    // Both aliases edit the existing judgment; neither creates a second key.
    let single = f.command(&[
        "feedback",
        event_id(&ranked),
        "--skill",
        &alias.skill_id,
        "--verdict",
        "useful",
    ]);
    assert!(single.status.success(), "{single:?}");
    assert_eq!(f.judgment_count(event_id(&ranked)), 2);
}
