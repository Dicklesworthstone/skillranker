//! Live normalized files are current-session inputs, while ordinary normalized
//! imports retain their existing snapshot semantics. These transports mutate a
//! real selected file at deterministic provider boundaries without network I/O.

use super::*;
use crate::effects::Scope;
use crate::jev::OriginScopedCredential;
use crate::jev::client::{TransportError, TransportErrorKind, TransportFuture};
use crate::jev::codec::Question;
use crate::jev::retry::RetryAfter;
use crate::limits::DurationMillis;
use crate::privacy::{EffectFlags, NetworkConsent};
use crate::roster::LocalPath;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

struct Fixture {
    root: PathBuf,
    context: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "sr-live-normalized-freshness-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let skill = root.join(".claude/skills/tester");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: tester\ndescription: Run and repair failing Rust tests\n---\nRun the test procedure.\n",
        )
        .unwrap();
        let context = root.join("context.json");
        // Deliberately no trailing newline: this is a whole JSON object, not
        // a complete-record JSONL window.
        fs::write(
            &context,
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "harness": "claude_code",
                "producer_id": "live-freshness-fixture",
                "workspace_root": root,
                "session_id": "session-1",
                "agent_id": "agent-1",
                "branch_id": "main",
                "context_epoch": "epoch-1",
                "current_request": {
                    "event_id": "request-1",
                    "text": "Repair the Rust tests",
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
        Self { root, context }
    }

    fn run(&self, provider: &Provider, live: bool) -> Value {
        let clock = EntryClock::capture_with(
            DurationMillis::new("test", 10_000, 30_000).unwrap(),
            DurationMillis::new("cleanup", 500, 30_000).unwrap(),
        )
        .unwrap();
        let invocation = ProcessInvocation::from_clock(clock).unwrap();
        let cx = invocation.request_cx().unwrap();
        let args = RankArgs {
            workspace: self.root.clone(),
            user_config_root: None,
            home: None,
            cache_dir: None,
            ledger_dir: None,
            sources: ConfigSources {
                environment: vec![
                    (
                        "TYPESAFE_API_KEY".into(),
                        "synthetic-live-freshness-fixture".into(),
                    ),
                    ("SR_TIMEOUT_MS".into(), "10000".into()),
                ],
                ..Default::default()
            },
            gate: EffectGate::new(
                EffectFlags {
                    allow_network: true,
                    no_cache: true,
                    no_ledger: true,
                    no_persist: true,
                    ..Default::default()
                },
                Scope::Rank,
            )
            .unwrap(),
            source_options: SourceOptions {
                // Exercise the selected relative path as well as exact bytes.
                context: Some(LocalPath::new("context.json")),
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
        let binding = TuiScopeBinding::default();
        let result = invocation.runtime().block_on(async {
            if live {
                execute_pipeline_for_tui(&invocation, &cx, args, Some(provider), &binding)
                    .await
                    .map(|outcome| outcome.document)
            } else {
                execute_pipeline(&invocation, &cx, args, Some(provider)).await
            }
        });
        let document = result.expect("admitted failures retain a full usage receipt");
        if live {
            assert!(binding.snapshot().is_some());
        }
        assert!(invocation.shutdown());
        document.as_value().clone()
    }
}

struct Provider {
    path: PathBuf,
    before_first_send: AtomicBool,
    mutate_at: Option<usize>,
    calls: AtomicUsize,
}

impl Provider {
    fn new(fixture: &Fixture, mutate_at: Option<usize>) -> Self {
        Self {
            path: fixture.context.clone(),
            before_first_send: AtomicBool::new(false),
            mutate_at,
            calls: AtomicUsize::new(0),
        }
    }

    fn mutate(&self) {
        let mut context: Value = serde_json::from_slice(&fs::read(&self.path).unwrap()).unwrap();
        // Keep all stable scope fields unchanged: identity pinning alone
        // cannot detect a new task arriving during the current request.
        context["current_request"]["event_id"] = json!("request-2");
        context["current_request"]["text"] = json!("Review the Rust code changes");
        fs::write(&self.path, serde_json::to_vec(&context).unwrap()).unwrap();
    }
}

impl JevTransport for Provider {
    fn origin(&self) -> Option<&crate::jev::CanonicalOrigin> {
        if self.before_first_send.swap(false, Ordering::SeqCst) {
            self.mutate();
        }
        None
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
        if self.mutate_at == Some(call) {
            self.mutate();
        }
        let result = response(request);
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
                        let probability = if criteria.contains_key("__none__") {
                            if key == "__none__" { 0.05 } else { 0.95 }
                        } else {
                            1.0 / criteria.len() as f64
                        };
                        (key.clone(), json!(probability))
                    })
                    .collect();
                json!({"type":"choice","choice":chosen,
                    "probabilities":probabilities,"confidence":0.9})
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
                "model":"jev-live-freshness-fixture","answers":answers,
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

fn assert_superseded(document: &Value, attempts: usize) {
    assert_eq!(document["decision"], "unavailable", "{document}");
    assert_eq!(document["error"]["kind"], "superseded", "{document}");
    assert!(
        document["skills"].as_array().unwrap().is_empty(),
        "{document}"
    );
    assert_eq!(document["usage"]["requests"], attempts, "{document}");
    assert_eq!(document["usage"]["http_attempts"], attempts, "{document}");
    assert_eq!(
        document["usage"]["input_tokens"],
        100 * attempts,
        "{document}"
    );
    assert_eq!(
        document["usage"]["output_tokens"],
        20 * attempts,
        "{document}"
    );
    assert_eq!(document["usage"]["unknown_usage_attempts"], 0, "{document}");
}

#[test]
fn live_normalized_mutation_before_admission_sends_nothing() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, None);
    provider.before_first_send.store(true, Ordering::SeqCst);
    let document = fixture.run(&provider, true);
    assert_superseded(&document, 0);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn live_normalized_mutation_during_wide_blocks_rerank_and_preserves_paid_usage() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Some(0));
    let document = fixture.run(&provider, true);
    assert_superseded(&document, 1);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert!(
        !document
            .to_string()
            .contains(fixture.context.to_str().unwrap())
    );
}

#[test]
fn live_normalized_mutation_during_rerank_suppresses_publication_with_full_usage() {
    let fixture = Fixture::new();
    let provider = Provider::new(&fixture, Some(1));
    let document = fixture.run(&provider, true);
    assert_superseded(&document, 2);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn unchanged_live_files_and_ordinary_import_snapshots_keep_their_existing_behavior() {
    for (live, mutation) in [(true, None), (false, Some(0))] {
        let fixture = Fixture::new();
        let provider = Provider::new(&fixture, mutation);
        let document = fixture.run(&provider, live);
        assert_eq!(document["decision"], "ranked", "{document}");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        assert_eq!(document["usage"]["input_tokens"], 200);
        assert_eq!(document["usage"]["output_tokens"], 40);
    }
}
