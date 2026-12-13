#![cfg(unix)]
//! Native context changes must stop additional paid work, not only suppress
//! publication after both stages and all retries have already been sent.

mod support;

use asupersync::Cx;
use serde_json::{Value, json};
use skillranker::config::ConfigSources;
use skillranker::context::source::SourceOptions;
use skillranker::effects::{EffectGate, Scope};
use skillranker::identity::HarnessId;
use skillranker::jev::OriginScopedCredential;
use skillranker::jev::client::{TransportError, TransportErrorKind, TransportFuture};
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct Fixture {
    root: PathBuf,
    transcript: PathBuf,
    config_root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = support::private_store_dir("context-admission");
        let skill = root.join(".claude/skills/tester");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: tester\ndescription: Run and repair failing Rust tests\n---\nRun the test procedure.\n",
        )
        .unwrap();
        let transcript = root.join("session.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type":"user","uuid":"u1","parentUuid":null,
                    "sessionId":"session-1","cwd":root,
                    "message":{"role":"user","content":"Repair the Rust tests"}})
            ),
        )
        .unwrap();
        let config_root = root.join("config");
        fs::create_dir_all(config_root.join("sr")).unwrap();
        fs::write(
            config_root.join("sr/config.toml"),
            "[network]\nenabled = true\n",
        )
        .unwrap();
        Self {
            root,
            transcript,
            config_root,
        }
    }

    fn run(&self, provider: &Provider) -> Value {
        self.run_with_network_flag(provider, true)
    }

    fn run_with_network_flag(&self, provider: &Provider, allow_network: bool) -> Value {
        let clock = EntryClock::capture_with(
            DurationMillis::new("test", 10_000, 30_000).unwrap(),
            DurationMillis::new("cleanup", 500, 30_000).unwrap(),
        )
        .unwrap();
        let invocation = ProcessInvocation::from_clock(clock).unwrap();
        let cx = invocation.request_cx().unwrap();
        let args = RankArgs {
            workspace: self.root.clone(),
            user_config_root: Some(self.config_root.clone()),
            home: None,
            cache_dir: Some(self.root.join("cache")),
            ledger_dir: Some(self.root.join("ledger")),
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
                    allow_network,
                    no_persist: true,
                    ..Default::default()
                },
                Scope::Rank,
            )
            .unwrap(),
            source_options: SourceOptions {
                transcript: Some(LocalPath::new(self.transcript.clone())),
                harness: Some(HarnessId::new("claude_code").unwrap()),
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
        let document = invocation
            .runtime()
            .block_on(execute_pipeline(&invocation, &cx, args, Some(provider)))
            .expect("admitted failures preserve their complete decision and usage");
        let result = document.as_value().clone();
        assert!(invocation.shutdown());
        result
    }
}

#[derive(Clone, Copy)]
enum Mutation {
    None,
    Complete,
    Incomplete,
    DisableSkill,
    UnrelatedSettings,
    RevokeNetwork,
    NoTools,
    RaiseFits,
    RaiseGate,
    InvalidConfig,
}

struct Provider {
    transcript: PathBuf,
    config_file: PathBuf,
    mutation: Mutation,
    mutate_at: usize,
    fail_at: Option<usize>,
    before_first_send: AtomicBool,
    during_preparation: AtomicBool,
    calls: AtomicUsize,
}

impl Provider {
    fn new(fixture: &Fixture, mutation: Mutation, at: usize, fail: bool) -> Self {
        Self {
            transcript: fixture.transcript.clone(),
            config_file: fixture.config_root.join("sr/config.toml"),
            mutation,
            mutate_at: at,
            fail_at: fail.then_some(at),
            before_first_send: AtomicBool::new(false),
            during_preparation: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
        }
    }

    fn mutate(&self) {
        match self.mutation {
            Mutation::None => return,
            Mutation::RevokeNetwork
            | Mutation::NoTools
            | Mutation::RaiseFits
            | Mutation::RaiseGate
            | Mutation::InvalidConfig => {
                let config = match self.mutation {
                    Mutation::RevokeNetwork => "[network]\nenabled = false\n",
                    Mutation::NoTools => {
                        "[network]\nenabled = true\n[context]\nno_tools = true\n"
                    }
                    Mutation::RaiseFits => {
                        "[network]\nenabled = true\n[ranking]\nfits = 0.99\n"
                    }
                    Mutation::RaiseGate => {
                        "[network]\nenabled = true\n[ranking]\ngate = 0.99\n"
                    }
                    Mutation::InvalidConfig => "[network]\nenabled =",
                    _ => unreachable!(),
                };
                fs::write(&self.config_file, config).unwrap();
                return;
            }
            Mutation::DisableSkill | Mutation::UnrelatedSettings => {
                let settings = if matches!(self.mutation, Mutation::DisableSkill) {
                    json!({"skillOverrides": {"tester": "off"}})
                } else {
                    json!({"theme": "dark"})
                };
                fs::write(
                    self.transcript.parent().unwrap().join(".claude/settings.local.json"),
                    serde_json::to_vec(&settings).unwrap(),
                )
                .unwrap();
                return;
            }
            Mutation::Complete | Mutation::Incomplete => {}
        }
        let next = json!({"type":"user","uuid":"u2","parentUuid":"u1",
            "sessionId":"session-1",
            "message":{"role":"user","content":"Review the Rust code"}});
        let mut bytes = next.to_string().into_bytes();
        if matches!(self.mutation, Mutation::Complete) {
            bytes.push(b'\n');
        }
        OpenOptions::new()
            .append(true)
            .open(&self.transcript)
            .unwrap()
            .write_all(&bytes)
            .unwrap();
    }
}

impl JevTransport for Provider {
    fn origin(&self) -> Option<&skillranker::jev::CanonicalOrigin> {
        // The pipeline asks the transport's origin after capturing native
        // context, before its first attempt. This gives a deterministic
        // pre-admission mutation without sleeps or concurrent file races.
        if self.before_first_send.swap(false, Ordering::SeqCst) {
            self.mutate();
        }
        None
    }

    fn send_accounted<'a>(
        &'a self,
        request: &'a Request,
        credential: Option<&'a OriginScopedCredential>,
        consent: NetworkConsent,
        cx: &'a Cx,
        clock: &'a EntryClock,
        on_start: &'a mut (dyn FnMut() -> Result<(), TransportError> + Send),
    ) -> TransportFuture<'a> {
        Box::pin(async move {
            // The retry session has authorized the stage. The real transport
            // prepares the request before invoking this last pre-send callback.
            if self.during_preparation.swap(false, Ordering::SeqCst) {
                self.mutate();
            }
            on_start()?;
            self.send(request, credential, consent, cx, clock).await
        })
    }

    fn send<'a>(
        &'a self,
        request: &'a Request,
        _credential: Option<&'a OriginScopedCredential>,
        _consent: NetworkConsent,
        _cx: &'a Cx,
        _clock: &'a EntryClock,
    ) -> TransportFuture<'a> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == self.mutate_at {
            self.mutate();
        }
        let result = if self.fail_at == Some(call) {
            Err(TransportError {
                kind: TransportErrorKind::TransientIo,
                http_attempt_started: true,
                retry_after: RetryAfter::Absent,
            })
        } else {
            response(request)
        };
        Box::pin(async move { result })
    }
}

fn response(request: &Request) -> Result<Response, TransportError> {
    let mut answers = serde_json::Map::new();
    for (id, question) in request.questions() {
        let answer = match question {
            Question::Choice { criteria, .. } => {
                let chosen = criteria
                    .keys()
                    .find(|key| key.as_str() != "__none__")
                    .unwrap();
                let probabilities: serde_json::Map<String, Value> = criteria
                    .keys()
                    .map(|key| {
                        let score = if criteria.contains_key("__none__") {
                            if key == "__none__" { 0.05 } else { 0.95 }
                        } else {
                            1.0 / criteria.len() as f64
                        };
                        (key.clone(), json!(score))
                    })
                    .collect();
                json!({"type":"choice","choice":chosen,"probabilities":probabilities,"confidence":0.9})
            }
            Question::Noul { .. } => {
                json!({"type":"noul","noul":if id == "gate::context_suffices" {0.05} else {0.95}})
            }
        };
        answers.insert(id.clone(), answer);
    }
    request
        .decode_response(
            &serde_json::to_vec(&json!({
                "model":"jev-admission-fixture","answers":answers,
                "usage":{"input_tokens":100,"output_tokens":20}
            }))
            .unwrap(),
        )
        .map_err(|error| TransportError {
            kind: TransportErrorKind::Response(error),
            http_attempt_started: true,
            retry_after: RetryAfter::Absent,
        })
}

fn superseded(value: &Value) {
    assert_eq!(value["decision"], "unavailable", "{value}");
    assert_eq!(value["error"]["kind"], "superseded", "{value}");
    assert!(value["skills"].as_array().unwrap().is_empty(), "{value}");
}

#[test]
fn a_new_turn_before_initial_admission_sends_nothing() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Mutation::Complete, usize::MAX, false);
    provider.before_first_send.store(true, Ordering::SeqCst);
    let value = fixture.run(&provider);
    superseded(&value);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0, "{value}");
    assert_eq!(value["usage"]["http_attempts"], 0, "{value}");
    assert_eq!(value["usage"]["unknown_usage_attempts"], 0, "{value}");
}

#[test]
fn a_new_turn_after_wide_does_not_pay_for_a_rerank() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Mutation::Complete, 0, false);
    let value = fixture.run(&provider);
    superseded(&value);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1, "{value}");
    assert_eq!(value["usage"]["requests"], 1, "{value}");
    assert_eq!(value["usage"]["http_attempts"], 1, "{value}");
    assert_eq!(value["usage"]["input_tokens"], 100, "{value}");
    assert_eq!(value["usage"]["unknown_usage_attempts"], 0, "{value}");
    assert!(
        !value
            .to_string()
            .contains(fixture.transcript.to_str().unwrap())
    );
}

#[test]
fn a_new_turn_stops_wide_and_rerank_retries_preserving_unknown_usage() {
    for stage_attempt in [0, 1] {
        let fixture = Fixture::new();
        let provider = Provider::new(&fixture, Mutation::Complete, stage_attempt, true);
        let value = fixture.run(&provider);
        superseded(&value);
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            stage_attempt + 1,
            "{value}"
        );
        assert_eq!(value["usage"]["requests"], stage_attempt + 1, "{value}");
        assert_eq!(
            value["usage"]["http_attempts"],
            stage_attempt + 1,
            "{value}"
        );
        assert_eq!(
            value["usage"]["input_tokens"],
            stage_attempt * 100,
            "{value}"
        );
        assert_eq!(value["usage"]["unknown_usage_attempts"], 1, "{value}");
    }
}

#[test]
fn adding_a_claude_override_during_transport_preparation_prevents_the_first_send() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Mutation::DisableSkill, usize::MAX, false);
    provider.during_preparation.store(true, Ordering::SeqCst);
    let value = fixture.run(&provider);
    assert_eq!(value["decision"], "unavailable", "{value}");
    assert_eq!(value["error"]["kind"], "roster-changed", "{value}");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert_eq!(value["usage"]["requests"], 0);
    assert_eq!(value["usage"]["http_attempts"], 0);
    assert_eq!(value["usage"]["unknown_usage_attempts"], 0);
}

#[test]
fn disabling_a_skill_after_a_send_stops_rerank_and_retries_without_losing_charged_usage() {
    for (changed_at, transient) in [(0, false), (0, true), (1, true)] {
        let fixture = Fixture::new();
        let provider = Provider::new(&fixture, Mutation::DisableSkill, changed_at, transient);
        let value = fixture.run(&provider);
        assert_eq!(value["decision"], "unavailable", "{value}");
        assert_eq!(value["error"]["kind"], "roster-changed", "{value}");
        assert_eq!(provider.calls.load(Ordering::SeqCst), changed_at + 1);
        assert_eq!(value["usage"]["requests"], changed_at + 1);
        assert_eq!(value["usage"]["http_attempts"], changed_at + 1);
        assert_eq!(value["usage"]["unknown_usage_attempts"], usize::from(transient));
        let successful = changed_at + 1 - usize::from(transient);
        assert_eq!(value["usage"]["input_tokens"], 100 * successful);
        assert!(value["skills"].as_array().unwrap().is_empty());
        assert!(!value.to_string().contains(fixture.root.to_str().unwrap()));
    }
}

#[test]
fn unrelated_claude_settings_changes_allow_an_authorized_retry() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Mutation::UnrelatedSettings, 0, true);
    let value = fixture.run(&provider);
    assert_eq!(value["decision"], "ranked", "{value}");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    assert_eq!(value["usage"]["http_attempts"], 3);
    assert_eq!(value["usage"]["unknown_usage_attempts"], 1);
}

#[test]
fn unchanged_or_unfinished_context_still_allows_rerank_and_transient_retry() {
    for mutation in [Mutation::None, Mutation::Incomplete] {
        for retry in [false, true] {
            let fixture = Fixture::new();
            let provider = Provider::new(&fixture, mutation, 0, retry);
            let value = fixture.run(&provider);
            assert_eq!(value["decision"], "ranked", "{value}");
            let expected_attempts = if retry { 3 } else { 2 };
            assert_eq!(
                provider.calls.load(Ordering::SeqCst),
                expected_attempts,
                "{value}"
            );
            assert_eq!(value["usage"]["requests"], 2, "{value}");
            assert_eq!(
                value["usage"]["http_attempts"], expected_attempts,
                "{value}"
            );
            assert_eq!(value["usage"]["input_tokens"], 200, "{value}");
            assert_eq!(
                value["usage"]["unknown_usage_attempts"],
                usize::from(retry),
                "{value}"
            );
        }
    }
}

#[test]
fn a_new_turn_during_transport_preparation_stops_the_prepared_request() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Mutation::Complete, usize::MAX, false);
    provider.during_preparation.store(true, Ordering::SeqCst);
    let value = fixture.run(&provider);
    superseded(&value);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert_eq!(value["usage"]["http_attempts"], 0);
    assert_eq!(value["usage"]["unknown_usage_attempts"], 0);
}

#[test]
fn incomplete_appends_during_transport_preparation_do_not_invent_a_new_turn() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Mutation::Incomplete, usize::MAX, false);
    provider.during_preparation.store(true, Ordering::SeqCst);
    let value = fixture.run(&provider);
    assert_eq!(value["decision"], "ranked", "{value}");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(value["usage"]["http_attempts"], 2);
}

#[test]
fn withdrawn_consent_during_preparation_prevents_disclosure() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Mutation::RevokeNetwork, usize::MAX, false);
    provider.during_preparation.store(true, Ordering::SeqCst);
    let value = fixture.run_with_network_flag(&provider, false);
    assert_eq!(value["decision"], "unavailable", "{value}");
    assert_eq!(value["error"]["kind"], "network-denied", "{value}");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert_eq!(value["usage"]["http_attempts"], 0);
    assert_eq!(value["usage"]["unknown_usage_attempts"], 0);
}

#[test]
fn fixed_cli_consent_survives_an_overridden_file_edit_during_preparation() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Mutation::RevokeNetwork, usize::MAX, false);
    provider.during_preparation.store(true, Ordering::SeqCst);
    let value = fixture.run(&provider);
    assert_eq!(value["decision"], "ranked", "{value}");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(value["usage"]["http_attempts"], 2);
}

#[test]
fn changed_disclosure_or_invalid_config_stops_a_prepared_request() {
    for (mutation, kind) in [
        (Mutation::NoTools, "superseded"),
        (Mutation::InvalidConfig, "invalid-configuration"),
    ] {
        let fixture = Fixture::new();
        let provider = Provider::new(&fixture, mutation, usize::MAX, false);
        provider.during_preparation.store(true, Ordering::SeqCst);
        let value = fixture.run(&provider);
        assert_eq!(value["decision"], "unavailable", "{value}");
        assert_eq!(value["error"]["kind"], kind, "{value}");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        assert_eq!(value["usage"]["http_attempts"], 0);
        assert_eq!(value["usage"]["unknown_usage_attempts"], 0);
    }
}

#[test]
fn admission_refresh_cannot_rebase_the_policy_used_for_final_scoring() {
    for mutation in [Mutation::RaiseFits, Mutation::RaiseGate] {
        let fixture = Fixture::new();
        // The wide answer has already been requested with the original policy.
        // Rerank admission does not depend on the local fit/gate thresholds;
        // it must not replace the scoring snapshot with the newer file values.
        let provider = Provider::new(&fixture, mutation, 0, false);
        let value = fixture.run(&provider);
        superseded(&value);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        assert_eq!(value["usage"]["http_attempts"], 2);
        assert_eq!(value["usage"]["input_tokens"], 200);
        assert_eq!(value["usage"]["unknown_usage_attempts"], 0);
    }
}
