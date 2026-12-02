#![cfg(unix)]
//! The production native reader and ranking pipeline must agree on the turn
//! that is still current when a provider result becomes publishable.

mod support;

use asupersync::Cx;
use serde_json::{Value, json};
use skillranker::config::ConfigSources;
use skillranker::context::source::SourceOptions;
use skillranker::effects::{EffectGate, Scope};
use skillranker::identity::{HarnessId, SkillId};
use skillranker::jev::OriginScopedCredential;
use skillranker::jev::client::{TransportError, TransportErrorKind};
use skillranker::jev::codec::{Question, Request, Response};
use skillranker::jev::retry::RetryAfter;
use skillranker::limits::DurationMillis;
use skillranker::pipeline::{JevTransport, RankArgs, execute_pipeline};
use skillranker::privacy::{EffectFlags, NetworkConsent};
use skillranker::roster::LocalPath;
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture {
    workspace: PathBuf,
    transcript: PathBuf,
    cache: PathBuf,
    ledger: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = support::private_store_dir("context-publication");
        let workspace = root.join("workspace");
        for (name, description) in [
            ("tester", "Run and repair failing Rust tests"),
            ("reviewer", "Review Rust changes and invariants"),
        ] {
            let skill = workspace.join(".claude/skills").join(name);
            fs::create_dir_all(&skill).unwrap();
            fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {description}\n---\nUse the {name} procedure.\n"),
            ).unwrap();
        }
        let transcript = workspace.join("session.jsonl");
        let mut initial = user("u1", None, "Repair the Rust tests");
        initial["cwd"] = json!(workspace);
        fs::write(&transcript, format!("{initial}\n")).unwrap();
        Self {
            workspace,
            transcript,
            cache: support::private_store_dir("context-publication-cache"),
            ledger: support::private_store_dir("context-publication-ledger"),
        }
    }

    fn args(&self, cache: bool, explicit: bool) -> RankArgs {
        RankArgs {
            workspace: self.workspace.clone(),
            user_config_root: None,
            home: None,
            cache_dir: Some(self.cache.clone()),
            ledger_dir: Some(self.ledger.clone()),
            sources: ConfigSources {
                environment: vec![
                    (
                        "TYPESAFE_API_KEY".into(),
                        "synthetic-freshness-fixture".into(),
                    ),
                    ("SR_TIMEOUT_MS".into(), "10000".into()),
                ],
                ..Default::default()
            },
            gate: EffectGate::new(
                EffectFlags {
                    offline: explicit,
                    allow_network: !explicit,
                    dry_run: false,
                    no_cache: !cache,
                    no_ledger: true,
                    no_persist: !cache,
                    save_case: false,
                },
                Scope::Rank,
            )
            .unwrap(),
            source_options: SourceOptions {
                transcript: Some(LocalPath::new(self.transcript.clone())),
                harness: Some(HarnessId::new("claude_code").unwrap()),
                ..Default::default()
            },
            require_skills: if explicit {
                vec![SkillId::new("tester").unwrap()]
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
        }
    }

    fn run(&self, transport: &TranscriptTransport, cache: bool, explicit: bool) -> Value {
        let clock = EntryClock::capture_with(
            DurationMillis::new("test", 10_000, 30_000).unwrap(),
            DurationMillis::new("cleanup", 500, 30_000).unwrap(),
        )
        .unwrap();
        let invocation = ProcessInvocation::from_clock(clock).unwrap();
        let cx = invocation.request_cx().unwrap();
        let result = invocation
            .runtime()
            .block_on(async {
                execute_pipeline(
                    &invocation,
                    &cx,
                    self.args(cache, explicit),
                    Some(transport),
                )
                .await
            })
            .expect("admitted outcomes remain full decision documents");
        let value = result.as_value().clone();
        let _ = invocation.shutdown();
        value
    }
}

fn user(id: &str, parent: Option<&str>, text: &str) -> Value {
    json!({"type":"user","uuid":id,"parentUuid":parent,"sessionId":"session-1",
        "message":{"role":"user","content":text}})
}

#[derive(Clone, Copy)]
enum Mutation {
    None,
    CompleteTurn,
    IncompleteTurn,
    Rewrite,
    Replace,
}

struct TranscriptTransport {
    path: PathBuf,
    mutation: Mutation,
    low_need: bool,
    calls: AtomicUsize,
}

impl TranscriptTransport {
    fn new(fixture: &Fixture, mutation: Mutation, low_need: bool) -> Self {
        Self {
            path: fixture.transcript.clone(),
            mutation,
            low_need,
            calls: AtomicUsize::new(0),
        }
    }

    fn mutate(&self) {
        match self.mutation {
            Mutation::None => {}
            Mutation::CompleteTurn | Mutation::IncompleteTurn => {
                let mut next = user("u2", Some("u1"), "Review the Rust code").to_string();
                if matches!(self.mutation, Mutation::CompleteTurn) {
                    next.push('\n');
                }
                OpenOptions::new()
                    .append(true)
                    .open(&self.path)
                    .unwrap()
                    .write_all(next.as_bytes())
                    .unwrap();
            }
            Mutation::Rewrite => {
                let before = fs::read_to_string(&self.path).unwrap();
                let after = before.replace("Repair the Rust tests", "Review the Rust tests");
                assert_eq!(before.len(), after.len());
                assert_ne!(before, after);
                fs::write(&self.path, after).unwrap();
            }
            Mutation::Replace => {
                let replacement = self.path.with_extension("replacement");
                fs::write(&replacement, fs::read(&self.path).unwrap()).unwrap();
                fs::rename(replacement, &self.path).unwrap();
            }
        }
    }
}

impl JevTransport for TranscriptTransport {
    fn send<'a>(
        &'a self,
        request: &'a Request,
        _credential: Option<&'a OriginScopedCredential>,
        _consent: NetworkConsent,
        _cx: &'a Cx,
        _clock: &'a EntryClock,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Response, TransportError>> + Send + 'a>,
    > {
        self.calls.fetch_add(1, Ordering::Relaxed);
        // This is after the production source read and before the final
        // provider stage completes, with no sleeps or scheduler races.
        if self.low_need || request.questions().contains_key("rerank") {
            self.mutate();
        }
        let mut answers = serde_json::Map::new();
        for (id, question) in request.questions() {
            let answer = match question {
                Question::Choice { criteria, .. } => {
                    let real: Vec<_> = criteria
                        .keys()
                        .filter(|key| key.as_str() != "__none__")
                        .collect();
                    let chosen = real[0];
                    let mut probabilities = serde_json::Map::new();
                    if criteria.contains_key("__none__") {
                        let other = if real.len() > 1 {
                            0.05 / (real.len() - 1) as f64
                        } else {
                            0.0
                        };
                        for key in criteria.keys() {
                            let probability = if key == "__none__" {
                                0.05
                            } else if key == chosen {
                                if real.len() > 1 { 0.90 } else { 0.95 }
                            } else {
                                other
                            };
                            probabilities.insert(key.clone(), json!(probability));
                        }
                    } else {
                        for key in criteria.keys() {
                            probabilities.insert(key.clone(), json!(1.0 / criteria.len() as f64));
                        }
                    }
                    json!({"type":"choice","choice":chosen,"probabilities":probabilities,"confidence":0.95})
                }
                Question::Noul { .. } => {
                    let positive = id != "gate::context_suffices";
                    let score = if positive != self.low_need {
                        0.95
                    } else {
                        0.05
                    };
                    json!({"type":"noul","noul":score})
                }
            };
            answers.insert(id.clone(), answer);
        }
        let bytes = serde_json::to_vec(&json!({
            "model":"jev-freshness-fixture","answers":answers,
            "usage":{"input_tokens":100,"output_tokens":20}
        }))
        .unwrap();
        let response = request
            .decode_response(&bytes)
            .map_err(|error| TransportError {
                kind: TransportErrorKind::Response(error),
                http_attempt_started: true,
                retry_after: RetryAfter::Absent,
            });
        Box::pin(async move { response })
    }
}

#[test]
fn completed_turn_rewrite_and_replacement_suppress_paid_provider_results() {
    for mutation in [Mutation::CompleteTurn, Mutation::Rewrite, Mutation::Replace] {
        let fixture = Fixture::new();
        let transport = TranscriptTransport::new(&fixture, mutation, false);
        let value = fixture.run(&transport, false, false);
        assert_eq!(transport.calls.load(Ordering::Relaxed), 2, "{value}");
        assert_eq!(value["decision"], "unavailable", "{value}");
        assert_eq!(value["error"]["kind"], "superseded", "{value}");
        assert!(value["skills"].as_array().unwrap().is_empty(), "{value}");
        assert_eq!(value["usage"]["requests"], 2, "{value}");
        assert_eq!(value["usage"]["http_attempts"], 2, "{value}");
        assert_eq!(value["usage"]["input_tokens"], 200, "{value}");
        assert!(
            !value
                .to_string()
                .contains(fixture.transcript.to_str().unwrap())
        );
    }
}

#[test]
fn unchanged_source_and_unfinished_tail_still_publish_ranked_decisions() {
    for mutation in [Mutation::None, Mutation::IncompleteTurn] {
        let fixture = Fixture::new();
        let transport = TranscriptTransport::new(&fixture, mutation, false);
        let value = fixture.run(&transport, false, false);
        assert_eq!(value["decision"], "ranked", "{value}");
        assert_eq!(value["usage"]["requests"], 2, "{value}");
    }
}

#[test]
fn a_new_turn_also_supersedes_a_wide_only_abstention() {
    let fixture = Fixture::new();
    let transport = TranscriptTransport::new(&fixture, Mutation::CompleteTurn, true);
    let value = fixture.run(&transport, false, false);
    assert_eq!(transport.calls.load(Ordering::Relaxed), 1, "{value}");
    assert_eq!(value["decision"], "unavailable", "{value}");
    assert_eq!(value["error"]["kind"], "superseded", "{value}");
    assert_eq!(value["usage"]["requests"], 1, "{value}");
}

#[test]
fn a_current_explicit_selection_keeps_its_zero_provider_path() {
    let fixture = Fixture::new();
    let transport = TranscriptTransport::new(&fixture, Mutation::None, false);
    let value = fixture.run(&transport, false, true);
    assert_eq!(transport.calls.load(Ordering::Relaxed), 0, "{value}");
    assert_eq!(value["decision"], "explicit", "{value}");
    assert_eq!(value["skills"][0]["invocation_name"], "tester", "{value}");
    assert_eq!(value["usage"]["requests"], 0, "{value}");
}

#[test]
fn current_cached_results_reuse_but_a_new_turn_captures_a_new_request() {
    let fixture = Fixture::new();
    let transport = TranscriptTransport::new(&fixture, Mutation::None, false);
    let first = fixture.run(&transport, true, false);
    assert_eq!(first["decision"], "ranked", "{first}");
    assert_eq!(transport.calls.load(Ordering::Relaxed), 2, "{first}");
    let cached = fixture.run(&transport, true, false);
    assert_eq!(cached["decision"], "ranked", "{cached}");
    assert_eq!(cached["cache"]["hit"], true, "{cached}");
    assert_eq!(transport.calls.load(Ordering::Relaxed), 2, "{cached}");
    assert_eq!(cached["usage"]["requests"], 0, "{cached}");

    OpenOptions::new()
        .append(true)
        .open(&fixture.transcript)
        .unwrap()
        .write_all(format!("{}\n", user("u2", Some("u1"), "Review the Rust code")).as_bytes())
        .unwrap();
    let new_turn = fixture.run(&transport, true, false);
    assert_eq!(new_turn["decision"], "ranked", "{new_turn}");
    assert_eq!(new_turn["cache"]["hit"], false, "{new_turn}");
    assert_eq!(transport.calls.load(Ordering::Relaxed), 4, "{new_turn}");
}
