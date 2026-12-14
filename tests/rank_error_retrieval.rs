//! Recent tool diagnostics must reach both production overflow and the
//! evaluation-only lexical baseline, under the same disclosure policy.

mod support;

use asupersync::Cx;
use serde_json::{Value, json};
use skillranker::config::{ConfigSources, RawValue};
use skillranker::context::source::SourceOptions;
use skillranker::effects::{EffectGate, Scope};
use skillranker::jev::OriginScopedCredential;
use skillranker::jev::client::{TransportError, TransportErrorKind};
use skillranker::jev::codec::{Question, Request, Response};
use skillranker::limits::DurationMillis;
use skillranker::pipeline::{
    JevTransport, RankArgs, StageEvidence, execute_pipeline, execute_pipeline_with_context,
};
use skillranker::privacy::{EffectFlags, NetworkConsent};
use skillranker::roster::LocalPath;
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct CaptureWide {
    requests: Mutex<Vec<Request>>,
}

impl JevTransport for CaptureWide {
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
        self.requests.lock().unwrap().push(request.clone());
        let Question::Choice { criteria, .. } = &request.questions()["which"] else {
            panic!("only a wide request is expected");
        };
        let probabilities: serde_json::Map<String, Value> = criteria
            .keys()
            .map(|id| (id.clone(), json!(1.0 / criteria.len() as f64)))
            .collect();
        let phases: serde_json::Map<String, Value> = [
            "planning",
            "implementing",
            "debugging",
            "testing",
            "reviewing",
            "releasing",
            "conversing",
            "other",
        ]
        .into_iter()
        .map(|id| (id.to_string(), json!(0.125)))
        .collect();
        // Stop after wide so these tests isolate retrieval and incur exactly
        // one mock request on success, never a live provider call.
        let answer = json!({
            "model": "jev-test",
            "answers": {
                "which": {"type": "choice", "choice": "__none__",
                    "probabilities": probabilities, "confidence": 0.5},
                "gate::specialized_method": {"type": "noul", "noul": 0.0},
                "gate::material_help": {"type": "noul", "noul": 0.0},
                "gate::context_suffices": {"type": "noul", "noul": 1.0},
                "phase": {"type": "choice", "choice": "debugging",
                    "probabilities": phases, "confidence": 0.5}
            },
            "usage": {"input_tokens": 10, "output_tokens": 10}
        });
        let result = request
            .decode_response(&serde_json::to_vec(&answer).unwrap())
            .map_err(|error| TransportError {
                kind: TransportErrorKind::Response(error),
                http_attempt_started: true,
                retry_after: skillranker::jev::retry::RetryAfter::Absent,
            });
        Box::pin(async move { result })
    }
}

fn skill(root: &Path, name: &str, description: &str) {
    let path = root.join(".claude/skills").join(name);
    fs::create_dir_all(&path).unwrap();
    fs::write(
        path.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\nProcedure.\n"),
    )
    .unwrap();
}

fn event(id: &str, role: &str, kind: &str, text: &str, tool: Value) -> Value {
    json!({
        "event_id": id, "parent_id": null, "turn_id": "turn", "agent_id": null,
        "branch_id": null, "role": role, "kind": kind,
        "timestamp_unix_ms": null, "text": text, "tool": tool
    })
}

fn run(fillers: usize, mode: &str, evaluation: bool) -> (Value, StageEvidence, Vec<Request>) {
    run_with_inline_role(fillers, mode, evaluation, None)
}

fn run_with_inline_role(
    fillers: usize,
    mode: &str,
    evaluation: bool,
    inline_role: Option<&str>,
) -> (Value, StageEvidence, Vec<Request>) {
    let workspace = std::env::temp_dir().join(format!(
        "sr-error-retrieval-{}-{}",
        std::process::id(),
        NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
    ));
    skill(
        &workspace,
        "heap_diagnostic",
        "Heap diagnostics for heapbufferuseafterfree",
    );
    for index in 0..fillers {
        skill(
            &workspace,
            &format!("housekeeping_{index}"),
            "General housekeeping routines",
        );
    }
    let mut events = vec![event(
        "task",
        "user",
        "message",
        "Investigate the failure",
        Value::Null,
    )];
    if let Some(role) = inline_role {
        events.push(event(
            "inline",
            role,
            "message",
            "",
            json!({
                "call_id": "compile", "name": "Bash", "status": "failed",
                "arguments": "cargo test", "result": "error: heapbufferuseafterfree"
            }),
        ));
    } else {
        events.extend([
            event(
                "invoke",
                "assistant",
                "tool_invocation",
                "",
                json!({
                    "call_id": "compile", "name": "Bash", "status": "attempted",
                    "arguments": "cargo test", "result": null
                }),
            ),
            event(
                "result",
                "tool",
                "tool_result",
                "",
                json!({
                    "call_id": "compile", "name": "Bash", "status": "failed",
                    "arguments": null, "result": "error: heapbufferuseafterfree"
                }),
            ),
        ]);
    }
    events.push(event("current", "user", "message", "continue", Value::Null));
    let context = serde_json::to_vec(&json!({
        "schema_version": 1, "harness": "claude_code", "producer_id": "error-retrieval-fixture",
        "workspace_root": workspace.to_string_lossy(), "session_id": "session",
        "agent_id": null, "branch_id": null, "context_epoch": null,
        "current_request": {"event_id": "current", "text": "continue",
            "attachments_omitted": false, "essential_attachment_missing": false},
        "events": events,
        "explicit_skill_references": [], "supplied_loads": []
    }))
    .unwrap();
    let context_file = workspace.join("context.json");
    fs::write(&context_file, &context).unwrap();
    let mut sources = ConfigSources::default();
    sources
        .environment
        .push(("TYPESAFE_API_KEY".into(), "test-api-key-xyz".into()));
    match mode {
        "no-tools" => sources
            .cli
            .push(("context.no_tools".into(), RawValue::Bool(true))),
        "minimal" => sources
            .cli
            .push(("context.profile".into(), RawValue::String("minimal".into()))),
        "standard" => {}
        _ => panic!("unknown fixture mode"),
    }
    let clock = EntryClock::capture_with(
        DurationMillis::new("test", 30_000, 30_000).unwrap(),
        DurationMillis::new("cleanup", 500, 30_000).unwrap(),
    )
    .unwrap();
    let invocation = ProcessInvocation::from_clock(clock).unwrap();
    let cx = invocation.request_cx().unwrap();
    let args = RankArgs {
        workspace,
        user_config_root: None,
        home: None,
        cache_dir: Some(support::private_store_dir("error-cache")),
        sources,
        gate: EffectGate::new(
            EffectFlags {
                allow_network: true,
                no_persist: true,
                ..Default::default()
            },
            Scope::Rank,
        )
        .unwrap(),
        source_options: SourceOptions {
            context: Some(LocalPath::new(context_file)),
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
        ledger_dir: Some(support::private_store_dir("error-ledger")),
    };
    let transport = CaptureWide::default();
    let mut evidence = StageEvidence::default();
    let result = if evaluation {
        invocation.runtime().block_on(execute_pipeline_with_context(
            &invocation,
            &cx,
            args,
            Some(&transport),
            context,
            &mut evidence,
            None,
        ))
    } else {
        invocation
            .runtime()
            .block_on(execute_pipeline(&invocation, &cx, args, Some(&transport)))
    };
    let output = match result {
        Ok(document) => document.as_value().clone(),
        Err((code, kind, message)) => {
            json!({"decision": "unavailable", "error": {"code": code, "kind": kind, "message": message}})
        }
    };
    assert!(invocation.shutdown());
    let requests = transport.requests.into_inner().unwrap();
    (output, evidence, requests)
}

#[test]
fn diagnostic_only_match_is_admitted_by_live_and_evaluation_overflow() {
    for evaluation in [false, true] {
        let (output, evidence, requests) = run(254, "standard", evaluation);
        assert_eq!(output["decision"], "abstain", "{output}");
        assert_eq!(output["reason"], "low-need", "{output}");
        assert_eq!(output["roster"]["wide_candidates"], 1, "{output}");
        assert_eq!(requests.len(), 1);
        let Question::Choice { criteria, .. } = &requests[0].questions()["which"] else {
            panic!("expected wide choices");
        };
        assert_eq!(criteria.len(), 2, "one real candidate plus none");
        assert!(
            criteria
                .values()
                .any(|text| text.contains("heapbufferuseafterfree"))
        );
        if evaluation {
            assert!(evidence.quill_ranked);
            assert_eq!(evidence.lexical.as_ref().unwrap().len(), 1);
        }
    }
}

#[test]
fn legacy_inline_diagnostics_reach_production_and_evaluation_candidate_admission() {
    for role in ["assistant", "tool"] {
        for evaluation in [false, true] {
            let (output, evidence, requests) =
                run_with_inline_role(254, "standard", evaluation, Some(role));
            assert_eq!(output["reason"], "low-need", "{role}: {output}");
            assert_eq!(output["roster"]["wide_candidates"], 1, "{output}");
            assert_eq!(requests.len(), 1);
            let Question::Choice { criteria, .. } = &requests[0].questions()["which"] else {
                panic!("expected wide choices");
            };
            assert_eq!(criteria.len(), 2, "one diagnostic match plus none");
            assert!(
                criteria
                    .values()
                    .any(|text| text.contains("heapbufferuseafterfree"))
            );
            let request: Value = serde_json::from_slice(&requests[0].to_json().unwrap()).unwrap();
            assert!(
                request["state"]["recent_messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|message| {
                        message["tool"] == "Bash"
                            && message["status"] == "failed"
                            && message["summary"]
                                .as_str()
                                .is_some_and(|text| text.contains("heapbufferuseafterfree"))
                    }),
                "Jev must receive the diagnostic that admitted its candidate"
            );
            if evaluation {
                assert!(evidence.quill_ranked);
                assert_eq!(evidence.lexical.as_ref().unwrap().len(), 1);
            }
        }
    }
    for mode in ["no-tools", "minimal"] {
        let (output, _, requests) = run_with_inline_role(254, mode, true, Some("assistant"));
        assert_eq!(output["error"]["kind"], "retrieval-empty", "{output}");
        assert!(
            requests.is_empty(),
            "omitted diagnostics cannot authorize a request"
        );
    }
}

#[test]
fn lexical_baseline_receives_the_same_diagnostics_without_filtering_small_rosters() {
    let (output, evidence, requests) = run(2, "standard", true);
    assert_eq!(output["reason"], "low-need", "{output}");
    assert_eq!(output["roster"]["wide_candidates"], 3, "{output}");
    assert!(!evidence.quill_ranked);
    assert_eq!(evidence.lexical.as_ref().unwrap().len(), 1);
    assert_eq!(requests.len(), 1);
}

#[test]
fn reduced_disclosure_removes_diagnostics_from_both_lexical_paths() {
    for mode in ["no-tools", "minimal"] {
        let (overflow, _, requests) = run(254, mode, true);
        assert_eq!(overflow["error"]["kind"], "retrieval-empty", "{overflow}");
        assert!(requests.is_empty());

        let (small, evidence, requests) = run(2, mode, true);
        assert_eq!(small["reason"], "low-need", "{small}");
        assert_eq!(small["roster"]["wide_candidates"], 3, "{small}");
        assert_eq!(evidence.lexical, Some(Vec::new()));
        assert_eq!(requests.len(), 1);
    }
}
