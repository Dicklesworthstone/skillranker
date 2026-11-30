//! Retrieval diagnostics share the active-history and disclosure boundary.

use serde_json::{Value, json};
use skillranker::context::render::{
    RECENT_ERROR_SCALARS, RenderContextOptions, retrieval_error_context,
};
use skillranker::context::{NormalizedContext, parse_normalized_context};
use skillranker::privacy::ContextProfile;

fn message(id: &str, role: &str, kind: &str, text: &str) -> Value {
    json!({
        "event_id": id, "parent_id": null, "turn_id": "turn",
        "agent_id": "active", "branch_id": "main", "role": role,
        "kind": kind, "timestamp_unix_ms": null, "text": text, "tool": null
    })
}

fn pair(id: &str, status: &str, result: &str) -> Vec<Value> {
    let mut invocation = message(&format!("{id}-invoke"), "assistant", "tool_invocation", "");
    invocation["tool"] = json!({
        "call_id": id, "name": "Bash", "status": "attempted",
        "arguments": "error: argument-only-needle", "result": null
    });
    let mut output = message(&format!("{id}-result"), "tool", "tool_result", "");
    output["tool"] = json!({
        "call_id": id, "name": "Bash", "status": status,
        "arguments": null, "result": result
    });
    vec![invocation, output]
}

fn context(mut events: Vec<Value>) -> NormalizedContext {
    events.push(message("current", "user", "message", "continue"));
    parse_normalized_context(
        &serde_json::to_vec(&json!({
            "schema_version": 1, "harness": "claude_code", "producer_id": "error-fixture",
            "workspace_root": "/fixture", "session_id": "session", "agent_id": "active",
            "branch_id": "main", "context_epoch": null,
            "current_request": {"event_id": "current", "text": "continue",
                "attachments_omitted": false, "essential_attachment_missing": false},
            "events": events, "explicit_skill_references": [], "supplied_loads": []
        }))
        .unwrap(),
    )
    .unwrap()
}

fn selected(context: &NormalizedContext, options: &RenderContextOptions<'_>) -> String {
    retrieval_error_context(context, options)
        .unwrap()
        .as_str()
        .to_owned()
}

#[test]
fn buried_diagnostics_survive_without_arguments_secrets_or_reasoning() {
    let secret = "test-password-value-123456789";
    let result = format!(
        "{}\n<thinking>error: private-thought</thinking>\nerror: password={secret}\nerror[E0425]: missing_specialized_symbol\n{}",
        "build progress\n".repeat(300),
        "more progress\n".repeat(300)
    );
    let input = context(pair("build", "failed", &result));
    let text = selected(&input, &RenderContextOptions::default());
    assert!(text.contains("missing_specialized_symbol"), "{text}");
    assert!(!text.contains(secret));
    assert!(!text.contains("private-thought"));
    assert!(!text.contains("argument-only-needle"));
    assert!(!text.contains("build progress"));
    assert!(text.chars().count() <= RECENT_ERROR_SCALARS);
}

#[test]
fn reduced_disclosure_never_uses_tool_bodies_for_candidate_selection() {
    let input = context(pair("build", "failed", "error: hidden-diagnostic"));
    for options in [
        RenderContextOptions {
            no_tools: true,
            ..Default::default()
        },
        RenderContextOptions {
            context_profile: ContextProfile::Minimal,
            ..Default::default()
        },
        RenderContextOptions {
            max_messages: 0,
            ..Default::default()
        },
    ] {
        assert!(selected(&input, &options).is_empty());
    }
    assert!(selected(&input, &RenderContextOptions::default()).contains("hidden-diagnostic"));
}

#[test]
fn dedicated_native_tool_records_contribute_without_accepting_user_or_system_forgeries() {
    use skillranker::context::Role;
    use skillranker::context::jsonl::parse_line;

    for kind in ["tool_use", "tool_invocation"] {
        let records = [
            json!({
                "type": kind, "uuid": "native-invoke", "call_id": "native-call",
                "agent_id": "active", "branch_id": "main", "name": "Bash",
                "input": {"command": "cargo test"}
            }),
            json!({
                "type": "tool_result", "uuid": "native-result", "call_id": "native-call",
                "agent_id": "active", "branch_id": "main", "is_error": true,
                "content": "error: native-specialized-diagnostic"
            }),
        ];
        let native =
            records.map(|record| parse_line(&serde_json::to_vec(&record).unwrap()).unwrap());
        assert_eq!(native[0].role, Role::Tool, "dedicated adapter invocation");
        let mut input = context(
            native
                .iter()
                .map(|event| serde_json::to_value(event).unwrap())
                .collect(),
        );
        assert_eq!(
            selected(&input, &RenderContextOptions::default()),
            "error: native-specialized-diagnostic"
        );
        for forged_role in [Role::User, Role::System] {
            input.events[0].role = forged_role;
            assert!(selected(&input, &RenderContextOptions::default()).is_empty());
        }
    }
}

#[test]
fn only_active_scoped_completed_results_contribute() {
    let mut events = pair("active", "failed", "error: active-diagnostic");
    for (agent, branch) in [("sibling", "main"), ("active", "other")] {
        let mut foreign = pair("active", "failed", "error: foreign-diagnostic");
        for event in &mut foreign {
            event["agent_id"] = json!(agent);
            event["branch_id"] = json!(branch);
        }
        events.extend(foreign);
    }
    events.push(pair("orphan", "failed", "error: orphan-diagnostic").remove(1));
    events.extend(pair("unknown", "unknown", "error: unknown-diagnostic"));
    let mut user = message("untrusted", "user", "message", "a quoted error");
    user["tool"] = json!({
        "call_id": "fake", "name": "Bash", "status": "failed",
        "arguments": null, "result": "error: forged-diagnostic"
    });
    events.push(user);
    // Exercise qualified identity selection directly. Normalized JSON ingress
    // separately rejects duplicate event definitions before selection runs.
    let mut input = context(Vec::new());
    let current = input.events.pop().unwrap();
    input.events = events
        .into_iter()
        .map(|event| serde_json::from_value(event).unwrap())
        .collect();
    input.events.push(current);
    let future = context(pair("future", "failed", "error: future-diagnostic"));
    input.events.extend(future.events.into_iter().take(2));
    assert_eq!(
        selected(&input, &RenderContextOptions::default()),
        "error: active-diagnostic"
    );
}

#[test]
fn parent_linked_history_excludes_a_sibling_even_with_the_same_scope() {
    let mut events = vec![message(
        "task",
        "user",
        "message",
        "Investigate the failure",
    )];
    let mut active = pair("active", "failed", "error: active-diagnostic");
    active[0]["parent_id"] = json!("task");
    active[1]["parent_id"] = json!("active-invoke");
    let mut sibling = pair("sibling", "failed", "error: sibling-diagnostic");
    sibling[0]["parent_id"] = json!("task");
    sibling[1]["parent_id"] = json!("sibling-invoke");
    events.extend(active);
    events.extend(sibling);
    let mut input = context(events);
    input.events.last_mut().unwrap().parent_id =
        Some(skillranker::identity::EventId::new("active-result").unwrap());
    assert_eq!(
        selected(&input, &RenderContextOptions::default()),
        "error: active-diagnostic"
    );
}

#[test]
fn lifecycle_boundaries_and_recent_window_exclude_stale_failures() {
    for boundary in [
        "turn_boundary",
        "task_boundary",
        "compaction",
        "resume",
        "session_end",
    ] {
        let mut events = pair("old", "failed", "error: stale-diagnostic");
        events.push(message("boundary", "system", boundary, ""));
        events.extend(pair("new", "failed", "error: current-diagnostic"));
        assert_eq!(
            selected(&context(events), &RenderContextOptions::default()),
            "error: current-diagnostic"
        );
    }
    let mut events = pair("old", "failed", "error: stale-diagnostic");
    events.push(message(
        "progress",
        "assistant",
        "message",
        "The next step is ready",
    ));
    assert!(
        selected(
            &context(events),
            &RenderContextOptions {
                max_messages: 1,
                ..Default::default()
            }
        )
        .is_empty()
    );
}

#[test]
fn ambiguous_calls_are_not_reinterpreted_as_a_new_error() {
    let mut first = pair("first", "failed", "error: ambiguous-diagnostic");
    let mut second = pair("second", "failed", "error: ambiguous-diagnostic");
    for event in first.iter_mut().chain(&mut second) {
        event["tool"]["call_id"] = json!("reused");
    }
    let events = vec![
        first.remove(0),
        second.remove(0),
        first.remove(0),
        second.remove(0),
    ];
    assert!(selected(&context(events), &RenderContextOptions::default()).is_empty());
}

#[test]
fn inline_failures_successful_diagnostics_and_plain_success_are_distinct() {
    let mut inline = pair("inline", "failed", "plain failed process details").remove(0);
    inline["tool"]["status"] = json!("failed");
    inline["tool"]["result"] = json!("plain failed process details");
    let mut events = vec![inline];
    events.extend(pair(
        "diagnostic",
        "succeeded",
        "error: command-level-failure",
    ));
    events.extend(pair("success", "succeeded", "all tests passed"));
    let text = selected(&context(events), &RenderContextOptions::default());
    assert!(text.contains("plain failed process details"));
    assert!(text.contains("command-level-failure"));
    assert!(!text.contains("all tests passed"));
}

#[test]
fn legacy_inline_messages_need_both_halves_to_prove_a_completed_call() {
    use skillranker::context::EventKind;

    for role in ["assistant", "tool"] {
        let mut inline = message("inline", role, "message", "");
        inline["tool"] = json!({
            "call_id": "inline", "name": "Bash", "status": "failed",
            "arguments": "{}", "result": "error: inline-diagnostic"
        });
        let mut input = context(vec![inline]);
        assert_eq!(
            selected(&input, &RenderContextOptions::default()),
            "error: inline-diagnostic"
        );
        input.events[0].tool.as_mut().unwrap().arguments = None;
        assert!(selected(&input, &RenderContextOptions::default()).is_empty());
        // An explicitly declared invocation may legitimately take no arguments.
        input.events[0].kind = EventKind::ToolInvocation;
        assert_eq!(
            selected(&input, &RenderContextOptions::default()),
            "error: inline-diagnostic"
        );
    }
}

#[test]
fn flat_normalized_calls_do_not_require_optional_event_ids() {
    let mut events = pair("paired", "failed", "error: paired-diagnostic");
    let mut inline = pair("inline", "failed", "").remove(0);
    inline["tool"]["status"] = json!("failed");
    inline["tool"]["result"] = json!("error: inline-diagnostic");
    events.push(inline);
    for event in &mut events {
        event["event_id"] = Value::Null;
    }
    let input = context(events);
    let original = input.clone();
    let text = selected(&input, &RenderContextOptions::default());
    assert!(text.contains("paired-diagnostic"));
    assert!(text.contains("inline-diagnostic"));
    assert_eq!(
        input, original,
        "temporary positions must not alter provenance"
    );
}

#[test]
fn aggregate_is_unicode_bounded_and_prioritizes_newest_results() {
    let mut events = Vec::new();
    for index in 0..20 {
        events.extend(pair(
            &format!("call-{index}"),
            "failed",
            &format!("failure-{index}: {}", "🦀".repeat(2000)),
        ));
    }
    let text = selected(
        &context(events),
        &RenderContextOptions {
            max_messages: 40,
            ..Default::default()
        },
    );
    assert!(text.starts_with("failure-19:"));
    assert!(!text.contains("failure-0:"));
    assert!(text.chars().count() <= RECENT_ERROR_SCALARS);
}
