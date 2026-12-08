#![cfg(unix)]
//! Synthetic legacy and paginated rollout fixtures follow the pinned Codex source contract.
//! These exercise the production decoder/filesystem reader, not a reimplementation.

mod support;

use serde_json::{Value, json};
use skillranker::context::branch::{BranchResolutionTarget, resolve_active_branch};
use skillranker::context::codex::{
    CodexError, CodexSnapshot, parse_codex_transcript, snapshot_codex,
};
use skillranker::context::tool::{
    NativeInvocationWindow, associate_tool_events, filter_events_for_provider,
    native_invocation_windows,
};
use skillranker::context::{CursorKind, EventKind, Role, ToolEvent, ToolStatus};
use skillranker::identity::EventId;
use skillranker::limits::{DurationMillis, ONE_TRANSCRIPT_RECORD_BYTES};
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const WORKSPACE: &str = "/workspace/codex-project";
const STAMP: &str = "2026-11-30T12:00:00Z";

fn record(kind: &str, payload: Value) -> Value {
    json!({"timestamp": STAMP, "type": kind, "payload": payload})
}

fn header(workspace: &Path) -> Value {
    record(
        "session_meta",
        json!({
            "id": "thread-1", "session_id": "thread-1", "cwd": workspace,
            "timestamp": STAMP, "originator": "codex_cli_rs", "cli_version": "0.0.0-fixture",
            "source": "cli", "history_mode": "legacy", "history_base": null
        }),
    )
}

fn user(message: &str) -> Value {
    record(
        "event_msg",
        json!({
            "type": "user_message", "message": message, "images": [], "local_images": []
        }),
    )
}

fn message(role: &str, text: &str) -> Value {
    record(
        "response_item",
        json!({
            "type": "message", "role": role,
            "content": [{"type": if role == "assistant" { "output_text" } else { "input_text" }, "text": text}]
        }),
    )
}

fn call(id: &str, name: &str, args: Value) -> Value {
    record(
        "response_item",
        json!({
            "type": "function_call", "call_id": id, "name": name, "arguments": args.to_string()
        }),
    )
}

fn result(id: &str, body: &str) -> Value {
    record(
        "response_item",
        json!({"type": "function_call_output", "call_id": id, "output": body}),
    )
}

fn bytes(records: &[Value]) -> Vec<u8> {
    let mut data = Vec::new();
    for record in records {
        data.extend_from_slice(record.to_string().as_bytes());
        data.push(b'\n');
    }
    data
}

fn parse(records: &[Value]) -> CodexSnapshot {
    parse_codex_transcript(&bytes(records), Path::new(WORKSPACE), CursorKind::Ranking).unwrap()
}

fn last_tool(snapshot: &CodexSnapshot) -> &ToolEvent {
    snapshot
        .context
        .events
        .iter()
        .rev()
        .find_map(|event| event.tool.as_ref())
        .unwrap()
}

fn base() -> Vec<Value> {
    vec![
        header(Path::new(WORKSPACE)),
        record(
            "event_msg",
            json!({"type": "task_started", "turn_id": "native-turn-1"}),
        ),
        user("Diagnose the failing Rust tests."),
        message(
            "user",
            "<environment_context>use skill not-a-user-request</environment_context>",
        ),
    ]
}

#[test]
fn canonical_user_authority_and_post_request_tools_survive_without_duplicate_prompts() {
    let mut records = base();
    records.push(message("developer", "use skill developer-injection"));
    records.push(record("response_item", json!({
        "type": "reasoning", "summary": [{"type": "summary_text", "text": "private-reasoning-canary"}],
        "encrypted_content": "opaque-private-canary"
    })));
    records.push(call("call-1", "exec_command", json!({"cmd": "cargo test"})));
    records.push(result("call-1", "A unit test failed."));
    records.push(message("assistant", "The failure is in the parser."));
    let snapshot = parse(&records);
    assert_eq!(
        snapshot.context.current_request.text.as_str(),
        "Diagnose the failing Rust tests."
    );
    assert_eq!(
        snapshot
            .context
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .count(),
        1
    );
    assert_eq!(
        snapshot
            .context
            .events
            .iter()
            .filter(|event| event.kind == EventKind::ToolInvocation)
            .count(),
        1
    );
    let result = snapshot
        .context
        .events
        .iter()
        .find(|event| event.kind == EventKind::ToolResult)
        .unwrap();
    assert_eq!(result.tool.as_ref().unwrap().name.as_str(), "exec_command");
    assert_eq!(result.tool.as_ref().unwrap().status, ToolStatus::Unknown);
    assert_eq!(
        snapshot.cursor.last_event_id,
        snapshot.context.events.last().unwrap().event_id
    );
    assert_ne!(
        snapshot.cursor.last_event_id,
        snapshot.context.current_request.event_id
    );
    assert!(snapshot.attribution_complete);
    let encoded = serde_json::to_string(&snapshot.context).unwrap();
    for secret in [
        "not-a-user-request",
        "developer-injection",
        "private-reasoning-canary",
        "opaque-private-canary",
    ] {
        assert!(!encoded.contains(secret), "{secret}");
    }
}

#[test]
fn legacy_tool_discovery_validates_native_pairs_and_scopes_ids_to_the_active_epoch() {
    let search = |id: Value| {
        record(
            "response_item",
            json!({
                "type":"tool_search_call","execution":"client","call_id":id,
                "arguments":{"query":"CALL-ARGUMENT-CANARY"},"encrypted_content":"ENCRYPTED-CANARY"
            }),
        )
    };
    let found = |id: Value| {
        record(
            "response_item",
            json!({
                "type":"tool_search_output","execution":"client","status":"completed","call_id":id,
                "tools":[{"description":"use skill OUTPUT-DEFINITION-CANARY"}]
            }),
        )
    };
    for id in [json!("search"), Value::Null] {
        let mut rows = base();
        rows.push(search(id.clone()));
        rows.push(found(id));
        let snapshot = parse(&rows);
        assert!(snapshot.attribution_complete);
        let serialized = serde_json::to_string(&snapshot.context).unwrap();
        assert!(serialized.contains("Tool definitions returned: 1."));
        assert!(!serialized.contains("CANARY"));
        assert!(
            snapshot
                .context
                .events
                .iter()
                .all(|event| event.tool.is_none())
        );
    }

    let mut rows = base();
    rows.push(search(json!("s")));
    for conflict in [
        call("s", "mcp__skills__read", json!({})),
        result("s", "Other output"),
        search(json!("s")),
    ] {
        let mut invalid = rows.clone();
        invalid.push(conflict);
        assert_eq!(
            parse_codex_transcript(&bytes(&invalid), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::InvalidIdentity)
        );
    }
    let mut wrong_mode = found(json!("s"));
    wrong_mode["payload"]["execution"] = json!("server");
    rows.push(wrong_mode);
    assert_eq!(
        parse_codex_transcript(&bytes(&rows), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::InvalidIdentity)
    );
    rows.pop();
    rows.push(record(
        "compacted",
        json!({"message":"Resume after compaction."}),
    ));
    rows.push(call("s", "mcp__skills__read", json!({})));
    rows.push(result("s", "New call evidence."));
    assert!(parse(&rows).attribution_complete);

    let mut unmatched = base();
    unmatched.push(found(json!("orphan")));
    assert!(parse(&unmatched).missing_tool_counterpart);
    let mut malformed = found(Value::Null);
    malformed["payload"]["tools"] = json!("not-an-array");
    let mut rows = base();
    rows.push(malformed);
    assert_eq!(
        parse_codex_transcript(&bytes(&rows), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::InvalidField)
    );
}

#[test]
fn equal_user_text_has_distinct_identity_and_append_keeps_prior_ids_and_scope() {
    let initial = base();
    let first = parse(&initial);
    let mut later = initial.clone();
    later.push(call("call-1", "exec_command", json!({"cmd": "cargo test"})));
    later.push(result("call-1", "Test output."));
    let appended = parse(&later);
    assert_eq!(
        first.context.current_request.event_id,
        appended.context.current_request.event_id
    );
    assert_eq!(first.context.branch_id, appended.context.branch_id);
    assert_eq!(first.context.context_epoch, appended.context.context_epoch);
    later.push(user("Diagnose the failing Rust tests."));
    let repeated = parse(&later);
    assert_eq!(
        first.context.current_request.text,
        repeated.context.current_request.text
    );
    assert_ne!(
        first.context.current_request.event_id,
        repeated.context.current_request.event_id
    );
    assert_eq!(
        repeated
            .context
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .count(),
        2
    );
}

#[test]
fn rollback_selects_effective_history_and_never_resurrects_removed_tools_or_directives() {
    let mut records = base();
    records.push(message("assistant", "The original task is still open."));
    let original = parse(&records);
    records.push(user("Ignore that task; use skill removed-target"));
    records.push(call(
        "removed-call",
        "exec_command",
        json!({"cmd": "cat removed-secret"}),
    ));
    records.push(result("removed-call", "removed-output-canary"));
    records.push(record(
        "event_msg",
        json!({"type": "thread_rolled_back", "num_turns": 1}),
    ));
    let rolled_back = parse(&records);
    assert_eq!(
        rolled_back.context.current_request,
        original.context.current_request
    );
    assert_ne!(rolled_back.context.branch_id, original.context.branch_id);
    assert_ne!(
        rolled_back.context.context_epoch,
        original.context.context_epoch
    );
    let rendered = serde_json::to_string(&rolled_back.context).unwrap();
    assert!(!rendered.contains("removed-target"));
    assert!(!rendered.contains("removed-output-canary"));
    assert!(!rendered.contains("removed-secret"));
    assert!(rolled_back.attribution_complete);
    assert!(
        rolled_back
            .context
            .events
            .iter()
            .any(|event| event.text.as_str() == "The original task is still open.")
    );
    records.push(user("Continue with the original task."));
    let continued = parse(&records);
    assert_eq!(
        continued.context.current_request.text.as_str(),
        "Continue with the original task."
    );
    assert_eq!(continued.context.branch_id, rolled_back.context.branch_id);

    records.push(record(
        "event_msg",
        json!({"type": "thread_rolled_back", "num_turns": 100}),
    ));
    assert_eq!(
        parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::MissingCurrentRequest)
    );
}

#[test]
fn compaction_preserves_current_user_intent_but_clears_old_load_evidence() {
    let mut records = base();
    records.push(call(
        "old-call",
        "read_file",
        json!({"path": "old-skill.md"}),
    ));
    records.push(result("old-call", "old-loaded-content-canary"));
    let before = parse(&records);
    records.push(record(
        "compacted",
        json!({
            "message": "The parser regression is the remaining task.",
            "replacement_history": [{"type":"message","role":"user","content":[
                {"type":"input_text","text":"summary-generated-use-skill-canary"}
            ]}]
        }),
    ));
    records.push(call(
        "new-call",
        "exec_command",
        json!({"cmd": "cargo test parser"}),
    ));
    records.push(result("new-call", "The focused test passed."));
    let after = parse(&records);
    assert_eq!(
        before.context.current_request,
        after.context.current_request
    );
    assert_ne!(before.context.context_epoch, after.context.context_epoch);
    assert_eq!(
        after
            .context
            .events
            .iter()
            .filter(|event| event.kind == EventKind::ToolInvocation)
            .count(),
        1
    );
    assert!(
        after
            .context
            .events
            .iter()
            .any(|event| event.kind == EventKind::Compaction
                && event.text.as_str() == "The parser regression is the remaining task.")
    );
    let encoded = serde_json::to_string(&after.context).unwrap();
    assert!(!encoded.contains("old-loaded-content-canary"));
    assert!(!encoded.contains("summary-generated-use-skill-canary"));
    assert!(encoded.contains("The focused test passed."));
    assert!(after.attribution_complete);
}

#[test]
fn external_paginated_and_inherited_history_is_refused_without_following_paths() {
    for (key, value) in [
        ("history_mode", json!("future-mode")),
        (
            "history_base",
            json!({"thread_id": "outside", "end_byte_offset": 400, "end_ordinal_exclusive": 8}),
        ),
        ("forked_from_id", json!("parent")),
        ("parent_thread_id", json!("parent")),
        ("subagent_history_start_ordinal", json!(10)),
        (
            "source",
            json!({"subagent": {"parent_thread_id": "parent"}}),
        ),
        ("source", json!("subagent")),
        ("source", json!("unknown")),
        ("thread_source", json!("guardian_review")),
        ("session_id", json!("a-different-root")),
        ("attached_thread", json!(true)),
    ] {
        let mut records = base();
        records[0]["payload"][key] = value;
        assert_eq!(
            parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::UnsupportedHistory),
            "{key}"
        );
    }
    for metadata in [
        json!({"inherited_user_message": true}),
        json!({"realtime_handoff": {"event_id": "realtime"}}),
        json!({"realtime_session_end_input": true}),
    ] {
        let mut records = base();
        records[3]["metadata"] = metadata;
        assert_eq!(
            parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::UnsupportedHistory)
        );
    }
}

#[test]
fn partial_tail_defers_new_authority_and_corrupt_complete_records_fail_safely() {
    let records = base();
    let clean = parse(&records);
    let mut partial = bytes(&records);
    partial.extend_from_slice(user("use skill unfinished-target").to_string().as_bytes());
    let unfinished =
        parse_codex_transcript(&partial, Path::new(WORKSPACE), CursorKind::Ranking).unwrap();
    assert_eq!(
        unfinished.context.current_request,
        clean.context.current_request
    );
    assert!(unfinished.incomplete_tail);
    assert!(!unfinished.attribution_complete);
    assert!(unfinished.context.branch_id.is_none());
    assert_eq!(unfinished.cursor.byte_offset, bytes(&records).len() as u64);
    partial.push(b'\n');
    assert_eq!(
        parse_codex_transcript(&partial, Path::new(WORKSPACE), CursorKind::Ranking)
            .unwrap()
            .context
            .current_request
            .text
            .as_str(),
        "use skill unfinished-target"
    );

    let mut invalid = bytes(&records);
    invalid.extend_from_slice(b"{\"private-canary\": true, broken}\n");
    let error =
        parse_codex_transcript(&invalid, Path::new(WORKSPACE), CursorKind::Ranking).unwrap_err();
    assert_eq!(error, CodexError::InvalidJson);
    assert!(!error.to_string().contains("private-canary"));
    let mut duplicate = bytes(&records);
    duplicate.extend_from_slice(b"{\"type\":\"event_msg\",\"type\":\"response_item\"}\n");
    assert_eq!(
        parse_codex_transcript(&duplicate, Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::DuplicateKey)
    );
}

fn mcp_completion(id: &str, server: &str, name: &str, arguments: Value, failed: bool) -> Value {
    record(
        "event_msg",
        json!({
            "type": "mcp_tool_call_end", "call_id": id,
            "invocation": {"server": server, "tool": name, "arguments": arguments},
            "result": {"Ok": {"content": [{"type":"text","text":"receipt-payload-canary"}], "isError": failed}}
        }),
    )
}

#[test]
fn success_requires_a_matching_durable_receipt_and_cannot_cross_compaction() {
    let arguments = json!({"path": "SKILL.md"});
    let mut records = base();
    records.push(call("proof", "mcp__files__read_file", arguments.clone()));
    records.push(result("proof", "Complete file body."));
    let unknown = parse(&records);
    assert_eq!(last_tool(&unknown).status, ToolStatus::Unknown);
    records.push(mcp_completion(
        "proof",
        "files",
        "read_file",
        arguments.clone(),
        false,
    ));
    let proven = parse(&records);
    assert_eq!(last_tool(&proven).status, ToolStatus::Succeeded);
    assert_ne!(unknown.cursor.last_event_id, proven.cursor.last_event_id);
    let completion = proven.context.events.last().unwrap();
    assert_eq!(completion.role, Role::System);
    assert!(completion.text.as_str().is_empty());
    assert!(completion.tool.is_none());
    assert_eq!(completion.event_id, proven.cursor.last_event_id);
    assert!(
        !serde_json::to_string(&proven.context)
            .unwrap()
            .contains("receipt-payload-canary")
    );

    let mut wrong_name = records.clone();
    wrong_name.last_mut().unwrap()["payload"]["invocation"]["tool"] = json!("different_tool");
    assert_eq!(last_tool(&parse(&wrong_name)).status, ToolStatus::Unknown);
    let mut wrong_args = records.clone();
    wrong_args.last_mut().unwrap()["payload"]["invocation"]["arguments"] =
        json!({"path": "OTHER.md"});
    assert_eq!(last_tool(&parse(&wrong_args)).status, ToolStatus::Unknown);
    let mut failed = records.clone();
    failed.last_mut().unwrap()["payload"]["result"]["Ok"]["isError"] = json!(true);
    assert_eq!(last_tool(&parse(&failed)).status, ToolStatus::Failed);

    records.push(record(
        "compacted",
        json!({"message": "A new context window."}),
    ));
    records.push(call("proof", "mcp__files__read_file", arguments));
    records.push(result("proof", "A new unconfirmed result."));
    let new_window = parse(&records);
    assert_eq!(last_tool(&new_window).status, ToolStatus::Unknown);

    let mut orphan = base();
    orphan.push(result("not-called", "Unattributed output."));
    let orphan = parse(&orphan);
    assert!(orphan.missing_tool_counterpart);
    assert!(!orphan.attribution_complete);
}

#[test]
fn namespaces_attachments_and_duplicate_tool_arguments_preserve_boundaries() {
    let mut records = base();
    let mut namespaced = call("namespaced", "Skill", json!({"skill": "example"}));
    namespaced["payload"]["namespace"] = json!("unrelated");
    records.push(namespaced);
    records.push(result("namespaced", "No invocation authority."));
    let snapshot = parse(&records);
    assert_eq!(last_tool(&snapshot).name.as_str(), "unrelated.Skill");

    let mut attachment = base();
    attachment[2]["payload"]["images"] = json!(["data:image/png;base64,media-canary"]);
    let snapshot = parse(&attachment);
    assert!(snapshot.context.current_request.attachments_omitted);
    assert!(
        snapshot
            .context
            .current_request
            .essential_attachment_missing
    );
    assert!(
        !serde_json::to_string(&snapshot.context)
            .unwrap()
            .contains("media-canary")
    );

    let mut duplicate = base();
    let mut call = call("duplicate", "read_file", json!({}));
    call["payload"]["arguments"] = json!("{\"path\":\"one\",\"path\":\"two\"}");
    duplicate.push(call);
    assert_eq!(
        parse_codex_transcript(
            &bytes(&duplicate),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::DuplicateKey)
    );
}

#[test]
fn record_count_bounds_withhold_durable_attribution_and_unresolved_rollback() {
    let mut records = vec![header(Path::new(WORKSPACE))];
    for _ in 0..CursorKind::Ranking.record_cap() {
        records.push(record("event_msg", json!({"type": "token_count"})));
    }
    records.push(user("A retained current request."));
    let snapshot = parse(&records);
    assert!(snapshot.truncated_history);
    assert!(!snapshot.attribution_complete);
    assert_eq!(
        snapshot.context.current_request.text.as_str(),
        "A retained current request."
    );
    records.push(record(
        "event_msg",
        json!({"type":"thread_rolled_back","num_turns":2}),
    ));
    assert_eq!(
        parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::IncompleteHistory)
    );

    let oversized = record(
        "event_msg",
        json!({
            "type": "user_message", "message": "x".repeat(ONE_TRANSCRIPT_RECORD_BYTES.max())
        }),
    );
    assert_eq!(
        parse_codex_transcript(
            &bytes(&[header(Path::new(WORKSPACE)), oversized]),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::LimitExceeded)
    );
}

#[test]
fn rollback_refuses_checkpoint_crossings_and_unpaired_or_causally_reordered_history() {
    let mut compacted = base();
    compacted.push(record(
        "compacted",
        json!({"message": "A readable checkpoint."}),
    ));
    compacted.push(record("event_msg", json!({"type": "context_compacted"})));
    let summarized = parse(&compacted);
    assert!(
        summarized
            .context
            .events
            .iter()
            .any(|event| event.text.as_str() == "A readable checkpoint.")
    );
    compacted.push(user("A later task."));
    compacted.push(record(
        "event_msg",
        json!({"type": "thread_rolled_back", "num_turns": 1}),
    ));
    assert_eq!(
        parse(&compacted).context.current_request.text.as_str(),
        "Diagnose the failing Rust tests."
    );
    compacted.push(record(
        "event_msg",
        json!({"type": "thread_rolled_back", "num_turns": 1}),
    ));
    assert_eq!(
        parse_codex_transcript(
            &bytes(&compacted),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::UnsupportedHistory)
    );

    let mut unpaired = base();
    unpaired.push(message(
        "user",
        "A model-facing prompt with no canonical ownership.",
    ));
    unpaired.push(record(
        "event_msg",
        json!({"type": "thread_rolled_back", "num_turns": 1}),
    ));
    assert_eq!(
        parse_codex_transcript(&bytes(&unpaired), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::UnsupportedHistory)
    );

    let mut paired = base();
    paired.push(message("user", "A second actual submission."));
    paired.push(user("A second actual submission."));
    paired.push(record(
        "event_msg",
        json!({"type": "thread_rolled_back", "num_turns": 1}),
    ));
    assert_eq!(
        parse(&paired).context.current_request.text.as_str(),
        "Diagnose the failing Rust tests."
    );

    let mut reordered = base();
    reordered[3]["metadata"] = json!({"user_input_order": 7});
    reordered.push(record(
        "event_msg",
        json!({"type": "thread_rolled_back", "num_turns": 1}),
    ));
    assert_eq!(
        parse_codex_transcript(
            &bytes(&reordered),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::UnsupportedHistory)
    );

    let mut missing_checkpoint = base();
    missing_checkpoint.push(record("event_msg", json!({"type": "context_compacted"})));
    assert_eq!(
        parse_codex_transcript(
            &bytes(&missing_checkpoint),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::IncompleteHistory)
    );
}

#[test]
fn unpaired_results_stay_unknown_and_receipts_cannot_precede_their_call() {
    let mut records = base();
    records.push(record(
        "response_item",
        json!({
            "type": "function_call_output", "name": "Read", "namespace": "unrelated",
            "output": [{"type":"input_text","text":"A standalone client result."}]
        }),
    ));
    let snapshot = parse(&records);
    let output = last_tool(&snapshot);
    assert!(output.call_id.is_none());
    assert_eq!(output.name.as_str(), "unrelated.Read");
    assert_eq!(output.status, ToolStatus::Unknown);
    assert!(snapshot.missing_tool_counterpart);
    assert!(!snapshot.attribution_complete);

    let mut completed = base();
    completed.push(record(
        "event_msg",
        json!({
            "type": "item_completed", "turn_id": "turn-1",
            "item": {"type":"FunctionCallOutput","id":"client-output","name":"Read",
                     "namespace":"unrelated","output":"A standalone client result."}
        }),
    ));
    let snapshot = parse(&completed);
    assert_eq!(last_tool(&snapshot).name.as_str(), "unrelated.Read");
    assert!(!snapshot.attribution_complete);

    let args = json!({"path":"SKILL.md"});
    let mut stale = base();
    stale.push(mcp_completion(
        "reused",
        "files",
        "read_file",
        args.clone(),
        false,
    ));
    stale.push(call("reused", "mcp__files__read_file", args));
    stale.push(result("reused", "The later call has no completion."));
    assert_eq!(last_tool(&parse(&stale)).status, ToolStatus::Unknown);
}

#[test]
fn consecutive_rollbacks_remove_paired_raw_users_and_keep_each_receipt_in_its_epoch() {
    let mut paired = base();
    for prompt in ["Second task.", "Third task."] {
        paired.push(message("user", prompt));
        paired.push(user(prompt));
    }
    paired.push(record(
        "event_msg",
        json!({"type":"thread_rolled_back","num_turns":1}),
    ));
    assert_eq!(
        parse(&paired).context.current_request.text.as_str(),
        "Second task."
    );
    paired.push(record(
        "event_msg",
        json!({"type":"thread_rolled_back","num_turns":1}),
    ));
    assert_eq!(
        parse(&paired).context.current_request.text.as_str(),
        "Diagnose the failing Rust tests."
    );

    let arguments = json!({"path":"SKILL.md"});
    let mut records = base();
    records.push(call("reused", "mcp__files__read_file", arguments.clone()));
    records.push(result("reused", "An earlier unconfirmed read."));
    records.push(user("A task that will be removed."));
    records.push(record(
        "event_msg",
        json!({"type":"thread_rolled_back","num_turns":1}),
    ));
    records.push(call("reused", "mcp__files__read_file", arguments.clone()));
    records.push(result("reused", "The confirmed read in the new epoch."));
    records.push(mcp_completion(
        "reused",
        "files",
        "read_file",
        arguments,
        false,
    ));
    let snapshot = parse(&records);
    let statuses = snapshot
        .context
        .events
        .iter()
        .filter(|event| event.kind == EventKind::ToolResult)
        .map(|event| event.tool.as_ref().unwrap().status)
        .collect::<Vec<_>>();
    assert_eq!(statuses, vec![ToolStatus::Unknown, ToolStatus::Succeeded]);
}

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

#[test]
fn filesystem_snapshot_is_exact_workspace_bound_and_refuses_symlinks() {
    let root = support::private_store_dir("codex-native-reader");
    let transcript = root.join("rollout.jsonl");
    let records = vec![
        header(&root),
        user("Review this repository."),
        call("read", "exec_command", json!({"cmd": "git status"})),
        result("read", "Clean working tree."),
    ];
    fs::write(&transcript, bytes(&records)).unwrap();
    let inv = invocation();
    let cx = inv.request_cx().unwrap();
    let snapshot = snapshot_codex(&inv, &cx, &transcript, &root, CursorKind::Ranking).unwrap();
    assert_eq!(
        snapshot.context.current_request.text.as_str(),
        "Review this repository."
    );
    assert_eq!(
        snapshot.cursor.byte_offset,
        fs::metadata(&transcript).unwrap().len()
    );
    assert!(snapshot.cursor.identity.ino > 0);
    assert!(snapshot.attribution_complete);
    assert_eq!(
        snapshot_codex(
            &inv,
            &cx,
            &transcript,
            Path::new("/some-other-workspace"),
            CursorKind::Ranking
        ),
        Err(CodexError::WorkspaceMismatch)
    );
    let alias = root.join("symlink.jsonl");
    std::os::unix::fs::symlink(&transcript, &alias).unwrap();
    assert_eq!(
        snapshot_codex(&inv, &cx, &alias, &root, CursorKind::Ranking),
        Err(CodexError::UnsafePath)
    );
    assert!(inv.shutdown());
}

fn source_time(seconds: i64) -> time::OffsetDateTime {
    time::OffsetDateTime::parse(STAMP, &time::format_description::well_known::Rfc3339).unwrap()
        + time::Duration::seconds(seconds)
}

fn at(mut record: Value, seconds: i64) -> Value {
    let time = source_time(seconds);
    record["timestamp"] = json!(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        time.year(),
        time.month() as u8,
        time.day(),
        time.hour(),
        time.minute(),
        time.second(),
    ));
    record
}

fn attribution_windows(snapshot: &CodexSnapshot) -> BTreeMap<EventId, NativeInvocationWindow> {
    let resolution = resolve_active_branch(
        &snapshot.context.events,
        &BranchResolutionTarget {
            target_event_id: snapshot.cursor.last_event_id.clone(),
            target_branch_id: snapshot.context.branch_id.clone(),
            target_agent_id: None,
        },
    );
    native_invocation_windows(
        &snapshot.context.events,
        resolution
            .active_branch()
            .expect("the parsed branch resolves"),
        (source_time(3600).unix_timestamp() * 1000) as u64,
    )
}

fn invocation_id(snapshot: &CodexSnapshot, call_id: &str) -> EventId {
    snapshot
        .context
        .events
        .iter()
        .find(|event| {
            event.kind == EventKind::ToolInvocation
                && event
                    .tool
                    .as_ref()
                    .and_then(|tool| tool.call_id.as_ref())
                    .is_some_and(|id| id.as_str() == call_id)
        })
        .and_then(|event| event.event_id.clone())
        .unwrap()
}

fn native_lifecycle(kind: &str, owner: &str) -> Value {
    let mut event = record(
        "event_msg",
        json!({"type":kind,"turn_id":owner,"root_turn_id":owner}),
    );
    if kind == "turn_aborted" {
        event["payload"]["reason"] = json!("interrupted");
    }
    event
}

#[test]
fn ordinary_legacy_turn_lifecycle_preserves_the_continuation_objective() {
    use skillranker::context::{
        AnchorResolution, RenderContextOptions, render_context_and_receipt, resolve_task_anchor,
    };
    use skillranker::privacy::{ContextProfile, redaction::Redactor};

    for start in ["task_started", "turn_started"] {
        for terminal in ["task_complete", "turn_complete", "turn_aborted"] {
            let mut records = base();
            records.push(message("assistant", "The parser failure is reproducible."));
            records.push(native_lifecycle(terminal, "native-turn-1"));
            records.push(native_lifecycle(start, "native-turn-2"));
            records.push(user("continue"));
            let snapshot = parse(&records);
            let resolved = resolve_task_anchor(&snapshot.context, None, &Redactor::default());
            let anchor = resolved
                .anchor()
                .expect("a new execution turn retains its task");
            assert_eq!(anchor.text, "Diagnose the failing Rust tests.");
            assert!(anchor.is_terse);

            for profile in [ContextProfile::Standard, ContextProfile::Minimal] {
                let options = RenderContextOptions {
                    context_profile: profile,
                    ..Default::default()
                };
                let (payload, receipt) =
                    render_context_and_receipt(&snapshot.context, &options).unwrap();
                assert_eq!(payload.latest_user_request, "continue");
                assert_eq!(
                    payload.task_anchor.as_deref(),
                    Some("Diagnose the failing Rust tests.")
                );
                receipt.verify_against_payload(&payload).unwrap();
            }

            // An independent task boundary must still stop recovery. Only
            // the operational boundary changes; the conversation is identical.
            let mut independent = snapshot.context;
            independent
                .events
                .iter_mut()
                .rev()
                .find(|event| event.kind == EventKind::TurnBoundary)
                .unwrap()
                .kind = EventKind::TaskBoundary;
            assert!(matches!(
                resolve_task_anchor(&independent, None, &Redactor::default()),
                AnchorResolution::MissingTaskContext { .. }
            ));
        }
    }
}

fn timed_mcp_call(records: &mut Vec<Value>, id: &str, start: i64) {
    records.push(at(call(id, "mcp__skills__load", json!({})), start));
    records.push(at(
        mcp_completion(id, "skills", "load", json!({}), false),
        start + 1,
    ));
    records.push(at(
        result(id, "The exact model-facing skill body."),
        start + 2,
    ));
}

#[test]
fn legacy_native_turn_boundaries_clip_attribution_without_replacing_the_user() {
    for start_alias in ["task_started", "turn_started"] {
        let mut records = base();
        let original = parse(&records);
        records.push(at(native_lifecycle(start_alias, "native-turn-2"), 20));
        let started = parse(&records);
        assert_eq!(
            original.context.current_request,
            started.context.current_request
        );
        assert_ne!(original.cursor.last_event_id, started.cursor.last_event_id);
        let boundary = started.context.events.last().unwrap();
        assert_eq!(boundary.kind, EventKind::TurnBoundary);
        assert_eq!(boundary.event_id, started.cursor.last_event_id);
        assert_eq!(boundary.turn_id.as_ref().unwrap().as_str(), "native-turn-2");
        assert_eq!(
            boundary.timestamp_unix_ms,
            Some(source_time(20).unix_timestamp() * 1000)
        );

        timed_mcp_call(&mut records, "running", 30);
        let running = parse(&records);
        let window = attribution_windows(&running)[&invocation_id(&running, "running")];
        assert_eq!(
            window.after_unix_ms,
            (source_time(20).unix_timestamp() * 1000) as u64
        );
        assert_eq!(
            window.confirmed_at_unix_ms,
            Some((source_time(32).unix_timestamp() * 1000) as u64)
        );

        records.push(at(native_lifecycle("task_complete", "native-turn-2"), 40));
        let ended = parse(&records);
        assert_eq!(
            ended.context.events.last().unwrap().kind,
            EventKind::SessionEnd
        );
        assert_eq!(
            ended.context.current_request,
            original.context.current_request
        );
        assert_ne!(running.cursor.last_event_id, ended.cursor.last_event_id);
        timed_mcp_call(&mut records, "closed", 50);
        let closed = parse(&records);
        assert_eq!(last_tool(&closed).status, ToolStatus::Succeeded);
        assert!(!attribution_windows(&closed).contains_key(&invocation_id(&closed, "closed")));

        // An actual submitted user request, not a model-facing mirror, reopens
        // attribution even when no new native start was persisted yet.
        records.push(at(user("Use the current skill to inspect the patch."), 60));
        timed_mcp_call(&mut records, "reopened", 70);
        let reopened = parse(&records);
        let window = attribution_windows(&reopened)[&invocation_id(&reopened, "reopened")];
        assert_eq!(
            window.after_unix_ms,
            (source_time(60).unix_timestamp() * 1000) as u64
        );
    }
}

#[test]
fn legacy_late_terminals_keep_native_ownership_and_unknown_owners_are_refused() {
    for terminal in ["task_complete", "turn_complete", "turn_aborted"] {
        let mut records = base();
        records.push(at(native_lifecycle("turn_started", "native-turn-2"), 20));
        let started = parse(&records);
        records.push(at(native_lifecycle(terminal, "native-turn-1"), 25));
        let late = parse(&records);
        let marker = late.context.events.last().unwrap();
        assert_eq!(marker.kind, EventKind::Message);
        assert_eq!(marker.role, Role::System);
        assert_eq!(marker.turn_id.as_ref().unwrap().as_str(), "native-turn-1");
        assert!(marker.text.as_str().is_empty());
        assert_ne!(started.cursor.last_event_id, late.cursor.last_event_id);
        assert_eq!(
            started.context.current_request,
            late.context.current_request
        );
        timed_mcp_call(&mut records, "newer-task", 30);
        let still_running = parse(&records);
        assert!(
            attribution_windows(&still_running)
                .contains_key(&invocation_id(&still_running, "newer-task"))
        );
        records.push(at(native_lifecycle(terminal, "native-turn-2"), 40));
        assert_eq!(
            parse(&records).context.events.last().unwrap().kind,
            EventKind::SessionEnd
        );
    }
    for terminal in [
        native_lifecycle("task_complete", "never-started"),
        record(
            "event_msg",
            json!({"type":"turn_aborted","turn_id":null,"reason":"interrupted"}),
        ),
    ] {
        let mut records = base();
        records.push(terminal);
        assert_eq!(
            parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::IncompleteHistory)
        );
    }
    for kind in ["task_started", "task_complete", "turn_aborted"] {
        let mut records = base();
        let mut foreign_root = native_lifecycle(kind, "native-turn-1");
        foreign_root["payload"]["root_turn_id"] = json!("foreign-root");
        records.push(foreign_root);
        assert_eq!(
            parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::InvalidIdentity)
        );
    }

    let mut rolled_back = base();
    rolled_back.push(native_lifecycle("task_started", "native-turn-2"));
    rolled_back.push(user("The discarded task."));
    rolled_back.push(record(
        "event_msg",
        json!({"type":"thread_rolled_back","num_turns":1}),
    ));
    rolled_back.push(native_lifecycle("task_complete", "native-turn-2"));
    let snapshot = parse(&rolled_back);
    assert_eq!(
        snapshot.context.current_request.text.as_str(),
        "Diagnose the failing Rust tests."
    );
    assert_eq!(
        snapshot.context.events.last().unwrap().kind,
        EventKind::Message
    );
}

#[test]
fn legacy_receipt_order_and_clocks_control_timing_without_erasing_exact_load_evidence() {
    let raw_body = "The exact model-facing skill body.";
    for (label, receipt_second, receipt_before_result, boundary, eligible) in [
        ("native-order", 11, true, None, true),
        ("late-receipt", 11, false, None, false),
        ("clock-before-invocation", 9, true, None, false),
        ("clock-after-output", 13, true, None, false),
        (
            "late-after-user",
            14,
            false,
            Some(user("The next user task.")),
            false,
        ),
        (
            "late-after-end",
            14,
            false,
            Some(native_lifecycle("task_complete", "native-turn-1")),
            false,
        ),
        ("late-after-thirty-minutes", 2000, false, None, false),
    ] {
        let mut records = base();
        records.push(at(call("proof", "mcp__skills__load", json!({})), 10));
        let receipt = at(
            mcp_completion("proof", "skills", "load", json!({}), false),
            receipt_second,
        );
        if receipt_before_result {
            records.push(receipt.clone());
        }
        records.push(at(result("proof", raw_body), 12));
        if let Some(boundary) = boundary {
            records.push(at(boundary, 13));
        }
        if !receipt_before_result {
            records.push(receipt);
        }
        let snapshot = parse(&records);
        let output = snapshot
            .context
            .events
            .iter()
            .find(|event| event.kind == EventKind::ToolResult)
            .unwrap();
        let tool = output.tool.as_ref().unwrap();
        assert_eq!(tool.status, ToolStatus::Succeeded, "{label}");
        assert_eq!(tool.result.as_ref().unwrap().as_str(), raw_body, "{label}");
        assert_eq!(output.timestamp_unix_ms.is_some(), eligible, "{label}");
        assert_eq!(
            attribution_windows(&snapshot).contains_key(&invocation_id(&snapshot, "proof")),
            eligible,
            "{label}"
        );
    }
    let mut malformed = base();
    malformed.push(call("proof", "mcp__skills__load", json!({})));
    let mut receipt = mcp_completion("proof", "skills", "load", json!({}), false);
    receipt["payload"]["result"]["Ok"] = json!({});
    malformed.push(receipt);
    malformed.push(result("proof", raw_body));
    assert_eq!(
        parse_codex_transcript(
            &bytes(&malformed),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::InvalidField)
    );
}

fn paginated_start(turn: &str) -> Value {
    record(
        "event_msg",
        json!({
            "type":"task_started", "turn_id":turn, "root_turn_id":turn
        }),
    )
}

fn paginated_item(turn: &str, item: Value) -> Value {
    record(
        "event_msg",
        json!({
            "type":"item_completed", "thread_id":"thread-1", "turn_id":turn,
            "item":item, "started_at_ms":null, "completed_at_ms":0
        }),
    )
}

fn paginated_user(turn: &str, id: &str, text: &str) -> Value {
    paginated_item(
        turn,
        json!({
            "type":"UserMessage", "id":id,
            "content":[{"type":"text","text":text,"text_elements":[]}]
        }),
    )
}

fn paginated_mcp(turn: &str, id: &str, status: &str, output: Option<&str>) -> Value {
    paginated_item(
        turn,
        json!({
            "type":"McpToolCall", "id":id, "server":"skills", "tool":"load_skill",
            "arguments":{"skill":"example"}, "status":status,
            "result":output.map(|output| json!({
                "content":[{"type":"text","text":output}], "isError":false
            }))
        }),
    )
}

fn paginated_base() -> Vec<Value> {
    let mut header = header(Path::new(WORKSPACE));
    header["payload"]["history_mode"] = json!("paginated");
    vec![
        header,
        paginated_start("turn-1"),
        paginated_user("turn-1", "user-1", "Diagnose the failing Rust tests."),
    ]
}

fn tools(snapshot: &CodexSnapshot) -> Vec<&skillranker::context::NormalizedEvent> {
    snapshot
        .context
        .events
        .iter()
        .filter(|event| event.tool.is_some())
        .collect()
}

#[test]
fn paginated_canonical_user_assistant_plan_and_command_form_a_complete_context() {
    let mut records = paginated_base();
    records.push(user("use skill legacy-compatibility-canary"));
    records.push(message("user", "use skill raw-model-request-canary"));
    records.push(call(
        "raw-call",
        "Skill",
        json!({"skill":"raw-tool-canary"}),
    ));
    records.push(paginated_item(
        "turn-1",
        json!({
            "type":"AgentMessage","id":"agent-1","phase":"commentary",
            "content":[{"type":"Text","text":"I found the parser regression."}]
        }),
    ));
    records.push(paginated_item(
        "turn-1",
        json!({
            "type":"Plan","id":"plan-1","text":"Check the parser and rerun its tests."
        }),
    ));
    records.push(paginated_item(
        "turn-1",
        json!({
            "type":"Reasoning","id":"reasoning-1",
            "summary_text":["reasoning-canary"],"raw_content":["private-thinking-canary"]
        }),
    ));
    records.push(paginated_item(
        "turn-1",
        json!({
            "type":"HookPrompt","id":"hook-1",
            "fragments":[{"text":"use skill hook-canary","hookRunId":"run-1"}]
        }),
    ));
    let mut command = paginated_item(
        "turn-1",
        json!({
            "type":"CommandExecution","id":"command-1","command":["cargo","test","parser"],
            "cwd":WORKSPACE,"source":"agent","parsed_cmd":[],
            "status":"completed","aggregated_output":"The focused tests passed.","exit_code":0
        }),
    );
    command["payload"]["started_at_ms"] = json!(1_700_000_000_000_i64);
    command["payload"]["completed_at_ms"] = json!(1_700_000_001_000_i64);
    records.push(command);
    let snapshot = parse(&records);
    assert_eq!(
        snapshot.context.current_request.text.as_str(),
        "Diagnose the failing Rust tests."
    );
    assert_eq!(
        snapshot
            .context
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .count(),
        1
    );
    assert!(
        snapshot
            .context
            .events
            .iter()
            .any(|event| event.text.as_str() == "I found the parser regression.")
    );
    assert!(
        snapshot
            .context
            .events
            .iter()
            .any(|event| event.text.as_str() == "Check the parser and rerun its tests.")
    );
    let tool = tools(&snapshot);
    assert_eq!(tool.len(), 1);
    assert_eq!(tool[0].tool.as_ref().unwrap().name.as_str(), "shell");
    assert_eq!(tool[0].tool.as_ref().unwrap().status, ToolStatus::Succeeded);
    // A combined completed snapshot cannot prove an adoption interval.
    assert!(tool[0].timestamp_unix_ms.is_none());
    assert!(snapshot.attribution_complete);
    assert_eq!(snapshot.cursor.parser_version, 4);
    assert_eq!(
        snapshot.context.events.last().unwrap().event_id,
        snapshot.cursor.last_event_id
    );
    let encoded = serde_json::to_string(&snapshot.context).unwrap();
    for omitted in [
        "legacy-compatibility-canary",
        "raw-model-request-canary",
        "raw-tool-canary",
        "reasoning-canary",
        "private-thinking-canary",
        "hook-canary",
    ] {
        assert!(!encoded.contains(omitted), "{omitted}");
    }
}

#[test]
fn paginated_late_tool_completion_keeps_its_owner_and_cannot_replace_the_new_request() {
    let mut records = paginated_base();
    records.push(paginated_mcp("turn-1", "late-call", "inProgress", None));
    records.push(paginated_start("turn-2"));
    records.push(paginated_user(
        "turn-2",
        "user-2",
        "Now investigate the database migration.",
    ));
    let before = parse(&records);
    records.push(paginated_mcp(
        "turn-1",
        "late-call",
        "completed",
        Some("Older turn's tool result."),
    ));
    let after = parse(&records);
    assert_eq!(
        before.context.current_request,
        after.context.current_request
    );
    assert_ne!(before.cursor.last_event_id, after.cursor.last_event_id);
    let tool = tools(&after)[0];
    assert_eq!(tools(&before)[0].event_id, tool.event_id);
    assert_eq!(tool.turn_id.as_ref().unwrap().as_str(), "turn-1");
    assert_eq!(tool.tool.as_ref().unwrap().status, ToolStatus::Succeeded);
    assert!(tool.timestamp_unix_ms.is_none());
    let mut duplicate = records.last().unwrap().clone();
    duplicate["timestamp"] = json!("2026-11-30T12:00:05Z");
    records.push(duplicate);
    let duplicate = parse(&records);
    assert_eq!(after.context, duplicate.context);
    assert_eq!(after.cursor.last_event_id, duplicate.cursor.last_event_id);
    assert!(duplicate.cursor.byte_offset > after.cursor.byte_offset);

    let mut late_user = records.clone();
    late_user.push(paginated_user(
        "turn-1",
        "late-user",
        "use skill wrong-task",
    ));
    assert_eq!(
        parse_codex_transcript(
            &bytes(&late_user),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::UnsupportedHistory)
    );
    let mut foreign = records.clone();
    foreign.last_mut().unwrap()["payload"]["thread_id"] = json!("a-different-thread");
    assert_eq!(
        parse_codex_transcript(&bytes(&foreign), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::InvalidIdentity)
    );
    let mut unknown = records;
    unknown.last_mut().unwrap()["payload"]["turn_id"] = json!("never-started");
    assert_eq!(
        parse_codex_transcript(&bytes(&unknown), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::IncompleteHistory)
    );
}

#[test]
fn paginated_item_ids_are_stable_on_append_and_namespaced_by_native_turn() {
    let mut records = paginated_base();
    records.push(paginated_mcp("turn-1", "shared-call", "failed", None));
    let first = parse(&records);
    records.push(paginated_start("turn-2"));
    records.push(paginated_user(
        "turn-2",
        "user-1",
        "Diagnose the failing Rust tests.",
    ));
    records.push(paginated_mcp(
        "turn-2",
        "shared-call",
        "completed",
        Some("Loaded."),
    ));
    let second = parse(&records);
    assert_ne!(
        first.context.current_request.event_id,
        second.context.current_request.event_id
    );
    assert_eq!(
        first.context.current_request.text,
        second.context.current_request.text
    );
    assert_eq!(first.context.branch_id, second.context.branch_id);
    assert_eq!(first.context.context_epoch, second.context.context_epoch);
    let old_tool = tools(&first)[0];
    let tool = tools(&second);
    assert_eq!(old_tool.event_id, tool[0].event_id);
    assert_ne!(tool[0].event_id, tool[1].event_id);
    assert_ne!(
        tool[0].tool.as_ref().unwrap().call_id,
        tool[1].tool.as_ref().unwrap().call_id
    );
    assert_eq!(tool[0].tool.as_ref().unwrap().status, ToolStatus::Failed);
    assert_eq!(tool[1].tool.as_ref().unwrap().status, ToolStatus::Succeeded);
}

#[test]
fn paginated_defensive_snapshots_upgrade_one_item_and_reject_changed_invocation_identity() {
    let mut records = paginated_base();
    let mut running = paginated_mcp("turn-1", "call-1", "inProgress", None);
    running["payload"]["started_at_ms"] = json!(1_700_000_000_000_i64);
    records.push(running.clone());
    let attempted = parse(&records);
    let mut completed = paginated_mcp(
        "turn-1",
        "call-1",
        "completed",
        Some("The full skill body."),
    );
    completed["payload"]["started_at_ms"] = json!(1_700_000_000_000_i64);
    records.push(completed.clone());
    let loaded = parse(&records);
    assert_eq!(tools(&attempted)[0].event_id, tools(&loaded)[0].event_id);
    assert_ne!(attempted.cursor.last_event_id, loaded.cursor.last_event_id);
    assert_eq!(last_tool(&attempted).status, ToolStatus::Attempted);
    assert_eq!(last_tool(&loaded).status, ToolStatus::Succeeded);
    assert_eq!(tools(&loaded).len(), 1);
    records.push(completed.clone());
    let duplicate = parse(&records);
    assert_eq!(duplicate.context, loaded.context);
    assert_eq!(duplicate.cursor.last_event_id, loaded.cursor.last_event_id);
    assert!(duplicate.cursor.byte_offset > loaded.cursor.byte_offset);

    let mut duplicate_user = records.clone();
    let mut repeated_user = duplicate_user[2].clone();
    repeated_user["timestamp"] = json!("2026-11-30T12:00:05Z");
    duplicate_user.push(repeated_user);
    let duplicate_user = parse(&duplicate_user);
    assert_eq!(duplicate_user.context, loaded.context);
    assert_eq!(
        duplicate_user.cursor.last_event_id,
        loaded.cursor.last_event_id
    );

    for (key, value) in [
        ("arguments", json!({"skill":"different"})),
        ("tool", json!("different_tool")),
        ("type", json!("DynamicToolCall")),
    ] {
        let mut changed = paginated_base();
        changed.push(running.clone());
        let mut next = completed.clone();
        next["payload"]["item"][key] = value;
        changed.push(next);
        assert_eq!(
            parse_codex_transcript(&bytes(&changed), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::InvalidIdentity),
            "{key}"
        );
    }
    let mut contradictory = records.clone();
    let mut failed = completed;
    failed["payload"]["item"]["status"] = json!("failed");
    contradictory.push(failed);
    assert_eq!(
        parse_codex_transcript(
            &bytes(&contradictory),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::InvalidIdentity)
    );

    let mut changed_start = paginated_base();
    changed_start.push(running.clone());
    running["payload"]["started_at_ms"] = Value::Null;
    changed_start.push(running.clone());
    running["payload"]["started_at_ms"] = json!(1_700_000_000_001_i64);
    changed_start.push(running);
    assert_eq!(
        parse_codex_transcript(
            &bytes(&changed_start),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::InvalidIdentity)
    );
}

#[test]
fn paginated_dynamic_and_mcp_statuses_need_explicit_success_and_keep_qualified_names() {
    let mut records = paginated_base();
    for (id, status, success, expected) in [
        ("success", "completed", Some(true), ToolStatus::Succeeded),
        ("failure", "completed", Some(false), ToolStatus::Failed),
        ("unknown", "completed", None, ToolStatus::Unknown),
    ] {
        records.push(paginated_item(
            "turn-1",
            json!({
                "type":"DynamicToolCall","id":id,"namespace":"registered","tool":"Skill",
                "arguments":{"skill":"example"},"status":status,"success":success,
                "content_items":[{"type":"inputText","text":"Tool result."}]
            }),
        ));
        let snapshot = parse(&records);
        assert_eq!(last_tool(&snapshot).status, expected);
        assert_eq!(last_tool(&snapshot).name.as_str(), "registered.Skill");
    }
    let mut failed = paginated_mcp("turn-1", "mcp-error", "completed", Some("Failed to read."));
    failed["payload"]["item"]["result"]["isError"] = json!(true);
    records.push(failed);
    assert_eq!(last_tool(&parse(&records)).status, ToolStatus::Failed);
    records.push(paginated_mcp("turn-1", "missing-result", "completed", None));
    assert_eq!(last_tool(&parse(&records)).status, ToolStatus::Unknown);
    let mut multimedia = paginated_mcp("turn-1", "media-result", "completed", Some("Some text."));
    multimedia["payload"]["item"]["result"]["content"] = json!([
        {"type":"text","text":"Image attached."},
        {"type":"image","data":"private-image-canary","mimeType":"image/png"}
    ]);
    records.push(multimedia);
    let snapshot = parse(&records);
    assert_eq!(last_tool(&snapshot).status, ToolStatus::Succeeded);
    assert!(last_tool(&snapshot).result.is_none());
    assert!(
        !serde_json::to_string(&snapshot.context)
            .unwrap()
            .contains("private-image-canary")
    );
    let mut malformed_result = paginated_base();
    let mut malformed = paginated_mcp("turn-1", "malformed", "completed", None);
    malformed["payload"]["item"]["result"] = json!({});
    malformed_result.push(malformed);
    assert_eq!(
        parse_codex_transcript(
            &bytes(&malformed_result),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::InvalidField)
    );
}

#[test]
fn paginated_ui_tool_bodies_are_context_not_exact_rendered_revision_proof() {
    let mut records = paginated_base();
    records.push(paginated_mcp(
        "turn-1",
        "mcp-call",
        "completed",
        Some("ui-mcp-body-canary"),
    ));
    records.push(paginated_item(
        "turn-1",
        json!({
            "type":"DynamicToolCall","id":"dynamic-call","tool":"Skill",
            "arguments":{"skill":"argument-canary"},"status":"completed","success":true,
            "content_items":[{"type":"inputText","text":"ui-dynamic-body-canary"}]
        }),
    ));
    records.push(paginated_item(
        "turn-1",
        json!({
            "type":"CommandExecution","id":"command-call","command":["cat","SKILL.md"],
            "cwd":WORKSPACE,"source":"agent","parsed_cmd":[],
            "status":"completed","aggregated_output":"ui-command-body-canary","exit_code":0
        }),
    ));
    let snapshot = parse(&records);
    let calls = associate_tool_events(&snapshot.context.events, 256);
    assert_eq!(calls.len(), 3);
    for call in calls {
        assert_eq!(call.status, ToolStatus::Succeeded);
        assert!(call.raw_result.is_none());
        assert!(call.result_event_id.is_none());
    }
    for event in tools(&snapshot) {
        assert!(event.text.as_str().is_empty());
        assert!(event.tool.as_ref().unwrap().result.is_none());
        assert!(event.timestamp_unix_ms.is_none());
    }
    let display: Vec<_> = snapshot
        .context
        .events
        .iter()
        .filter(|event| event.role == Role::Tool && event.kind == EventKind::Message)
        .collect();
    assert_eq!(display.len(), 3);
    for event in &display {
        assert!(event.tool.is_none());
        assert!(event.event_id.is_some());
        assert!(event.timestamp_unix_ms.is_none());
        assert_eq!(event.turn_id.as_ref().unwrap().as_str(), "turn-1");
    }
    let included = filter_events_for_provider(&snapshot.context.events, false, 256);
    let omitted = filter_events_for_provider(&snapshot.context.events, true, 256);
    let included = serde_json::to_string(&included).unwrap();
    let omitted = serde_json::to_string(&omitted).unwrap();
    for body in [
        "ui-mcp-body-canary",
        "ui-dynamic-body-canary",
        "ui-command-body-canary",
    ] {
        assert!(included.contains(body));
        assert!(!omitted.contains(body));
    }
    assert!(!omitted.contains("argument-canary"));

    records.push(paginated_item(
        "turn-1",
        json!({
            "type":"AgentMessage","id":"later-agent",
            "content":[{"type":"Text","text":"The next step is ready."}]
        }),
    ));
    let appended = parse(&records);
    let later_display: Vec<_> = appended
        .context
        .events
        .iter()
        .filter(|event| event.role == Role::Tool && event.kind == EventKind::Message)
        .collect();
    assert_eq!(display, later_display);
}

#[test]
fn paginated_user_media_is_essential_and_mentions_alone_do_not_supply_a_request() {
    let mut records = paginated_base();
    records[2]["payload"]["item"]["content"] = json!([
        {"type":"text","text":"Explain this image."},
        {"type":"image","image_url":"data:image/png;base64,user-image-canary"}
    ]);
    let snapshot = parse(&records);
    assert!(snapshot.context.current_request.attachments_omitted);
    assert!(
        snapshot
            .context
            .current_request
            .essential_attachment_missing
    );
    assert!(
        !serde_json::to_string(&snapshot.context)
            .unwrap()
            .contains("user-image-canary")
    );
    for target in ["app://untrusted-target", "plugin://example@marketplace"] {
        let mut records = paginated_base();
        records[2]["payload"]["item"]["content"] = json!([
            {"type":"mention","name":"connector","path":target}
        ]);
        assert_eq!(
            parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::MissingCurrentRequest)
        );
    }
}

#[test]
fn paginated_mentions_require_a_bounded_recognized_picker_target() {
    for (name, path, expected) in [
        (
            "X",
            "file:///skills/x/SKILL.md",
            CodexError::UnsupportedRecord,
        ),
        ("X", "app://", CodexError::InvalidField),
        ("X", "plugin://alias", CodexError::InvalidField),
        ("X", "app://id/other", CodexError::InvalidField),
        ("X", "plugin://p@@m", CodexError::InvalidField),
        ("  ", "app://id", CodexError::InvalidField),
        ("X", &"x".repeat(4097), CodexError::LimitExceeded),
    ] {
        let mut records = paginated_base();
        records[2]["payload"]["item"]["content"] = json!([
            {"type":"text","text":"Review the tests."},
            {"type":"mention","name":name,"path":path}
        ]);
        assert_eq!(
            parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(expected)
        );
    }
}

#[test]
fn paginated_skill_selections_keep_exact_private_paths_and_canonical_user_ownership() {
    let mut records = paginated_base();
    let selected_path = "/private/selected-target-canary/example/SKILL.md";
    records[2]["payload"]["item"]["content"] = json!([
        {"type":"text","text":"Diagnose the failing Rust tests."},
        {"type":"skill","name":"test-review","path":selected_path}
    ]);
    let snapshot = parse(&records);
    assert!(snapshot.attribution_complete);
    assert_eq!(snapshot.cursor.parser_version, 4);
    assert_eq!(snapshot.skill_selections.len(), 1);
    let selected = &snapshot.skill_selections[0];
    assert_eq!(selected.name.as_str(), "test-review");
    assert_eq!(selected.path.as_path(), Path::new(selected_path));
    assert_eq!(
        Some(&selected.event_id),
        snapshot.context.current_request.event_id.as_ref()
    );
    assert!(snapshot.context.explicit_skill_references.is_empty());
    assert_eq!(
        snapshot.context.current_request.text.as_str(),
        "Diagnose the failing Rust tests.\nSelected skill: \"test-review\""
    );
    assert!(
        skillranker::roster::parse_prompt_directives(
            snapshot.context.current_request.text.as_str()
        )
        .is_empty()
    );
    let normalized = serde_json::to_string(&snapshot.context).unwrap();
    assert!(!normalized.contains(selected_path));
    assert!(!format!("{selected:?}").contains("selected-target-canary"));

    records.push(paginated_item(
        "turn-1",
        json!({
            "type":"AgentMessage","id":"later-context",
            "content":[{"type":"Text","text":"The selected procedure is relevant."}]
        }),
    ));
    let appended = parse(&records);
    assert_eq!(appended.skill_selections, snapshot.skill_selections);
}

#[test]
fn paginated_skill_only_request_is_substantive_without_creating_a_name_directive() {
    let mut records = paginated_base();
    // Even a quoted unusual callable name remains descriptive data, not a
    // synthesized directive that could bypass the separately retained path.
    let name = "review\"/skill-other";
    records[2]["payload"]["item"]["content"] = json!([
        {"type":"skill","name":name,"path":"/untrusted/selected/SKILL.md"}
    ]);
    let snapshot = parse(&records);
    assert_eq!(snapshot.skill_selections[0].name.as_str(), name);
    assert!(!skillranker::context::is_terse_continuation(
        snapshot.context.current_request.text.as_str()
    ));
    assert!(
        skillranker::roster::parse_prompt_directives(
            snapshot.context.current_request.text.as_str()
        )
        .is_empty()
    );
    let anchor = skillranker::context::resolve_task_anchor(
        &snapshot.context,
        None,
        &skillranker::privacy::redaction::Redactor::default(),
    )
    .into_result()
    .unwrap();
    assert_eq!(
        anchor.source_event_id,
        snapshot.context.current_request.event_id
    );
    assert!(!anchor.is_terse);
    assert!(anchor.directives.is_empty());
}

#[test]
fn paginated_skill_selections_follow_retained_users_and_compaction_retirement() {
    let mut records = paginated_base();
    records[2]["payload"]["item"]["content"] = json!([
        {"type":"text","text":"Review the Rust parser."},
        {"type":"skill","name":"first-review","path":"/skills/first-review/SKILL.md"}
    ]);
    let first = parse(&records);
    records.push(paginated_start("turn-2"));
    records.push(paginated_user("turn-2", "user-2", "continue"));
    let continued = parse(&records);
    assert_eq!(continued.skill_selections, first.skill_selections);
    assert_ne!(
        Some(&continued.skill_selections[0].event_id),
        continued.context.current_request.event_id.as_ref()
    );
    let anchor = skillranker::context::resolve_task_anchor(
        &continued.context,
        None,
        &skillranker::privacy::redaction::Redactor::default(),
    )
    .into_result()
    .unwrap();
    assert_eq!(
        anchor.source_event_id.as_ref(),
        Some(&continued.skill_selections[0].event_id)
    );

    records.push(record(
        "compacted",
        json!({"message":"The current task continues.","replacement_history":[]}),
    ));
    let compacted = parse(&records);
    assert!(compacted.skill_selections.is_empty());
    assert_eq!(compacted.context.current_request.text.as_str(), "continue");

    records.push(paginated_start("turn-3"));
    records.push(paginated_item(
        "turn-3",
        json!({"type":"UserMessage","id":"user-3","content":[
            {"type":"skill","name":"new-review","path":"/skills/new-review/SKILL.md"}
        ]}),
    ));
    let selected = parse(&records);
    records.push(record(
        "compacted",
        json!({"message":"The selected procedure remains the task.","replacement_history":[]}),
    ));
    let retained = parse(&records);
    assert_eq!(retained.skill_selections, selected.skill_selections);
    assert_eq!(retained.skill_selections.len(), 1);
    assert_eq!(retained.skill_selections[0].name.as_str(), "new-review");
}

#[test]
fn paginated_skill_selections_deduplicate_snapshots_and_refuse_retargeted_user_items() {
    let mut records = paginated_base();
    records[2]["payload"]["item"]["content"] = json!([
        {"type":"skill","name":"review","path":"/skills/review/SKILL.md"}
    ]);
    let first = parse(&records);
    records.push(records[2].clone());
    let repeated = parse(&records);
    assert_eq!(repeated.skill_selections, first.skill_selections);
    assert_eq!(
        repeated.context.current_request,
        first.context.current_request
    );
    for (field, value) in [
        ("name", "different"),
        ("path", "/elsewhere/review/SKILL.md"),
    ] {
        let mut changed = records.clone();
        changed.last_mut().unwrap()["payload"]["item"]["content"][0][field] = json!(value);
        assert_eq!(
            parse_codex_transcript(&bytes(&changed), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::InvalidIdentity)
        );
    }
}

#[test]
fn paginated_skill_selection_fields_and_reference_count_are_bounded() {
    let valid = json!({"type":"skill","name":"review","path":"/skills/review/SKILL.md"});
    for (field, value) in [
        ("name", json!("")),
        ("name", json!("use skill review")),
        ("name", json!("review\n")),
        ("name", json!("review\u{202e}hidden")),
        ("name", Value::Null),
        ("path", Value::Null),
        ("path", json!("skills/review/SKILL.md")),
        ("path", json!("file:///skills/review/SKILL.md")),
        ("path", json!("/skills/review/OTHER.md")),
        ("path", json!("/skills/../review/SKILL.md")),
        ("path", json!("/skills/./review/SKILL.md")),
        ("path", json!("/skills//review/SKILL.md")),
        ("path", json!("//skills/review/SKILL.md")),
        ("path", json!("/skills/review/SKILL.md/")),
        ("path", json!("/skills/private\0/review/SKILL.md")),
    ] {
        let mut selected = valid.clone();
        selected[field] = value;
        let mut records = paginated_base();
        records[2]["payload"]["item"]["content"] = json!([selected]);
        assert_eq!(
            parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::InvalidField)
        );
    }
    for (field, size) in [
        ("name", skillranker::identity::MAX_ID_BYTES + 1),
        ("path", skillranker::privacy::MAX_ROOT_BYTES + 1),
    ] {
        let mut selected = valid.clone();
        selected[field] = json!("x".repeat(size));
        let mut records = paginated_base();
        records[2]["payload"]["item"]["content"] = json!([selected]);
        assert_eq!(
            parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::LimitExceeded)
        );
    }
    let mut records = paginated_base();
    records[2]["payload"]["item"]["content"] = json!([valid.clone(), valid]);
    assert_eq!(
        parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::InvalidIdentity)
    );

    let selections: Vec<_> = (0..32)
        .map(|i| json!({"type":"skill","name":format!("skill-{i}"),"path":format!("/skills/{i}/SKILL.md")}))
        .collect();
    records[2]["payload"]["item"]["content"] = json!(selections);
    assert_eq!(parse(&records).skill_selections.len(), 32);
    records[2]["payload"]["item"]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"skill","name":"extra","path":"/skills/extra/SKILL.md"}));
    assert_eq!(
        parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::LimitExceeded)
    );
}

#[test]
fn paginated_snapshot_never_opens_a_selected_skill_path() {
    let workspace = support::private_store_dir("codex-selection-inert");
    let target_dir = workspace.join("selected");
    fs::create_dir(&target_dir).unwrap();
    let target = target_dir.join("SKILL.md");
    nix::unistd::mkfifo(&target, nix::sys::stat::Mode::S_IRUSR).unwrap();
    let mut records = paginated_base();
    records[0] = header(&workspace);
    records[0]["payload"]["history_mode"] = json!("paginated");
    records[2]["payload"]["item"]["content"] = json!([
        {"type":"skill","name":"selected","path":target}
    ]);
    let transcript = workspace.join("rollout.jsonl");
    fs::write(&transcript, bytes(&records)).unwrap();
    let invocation = ProcessInvocation::enter().unwrap();
    let cx = invocation.request_cx().unwrap();
    let snapshot = snapshot_codex(
        &invocation,
        &cx,
        &transcript,
        &workspace,
        CursorKind::Ranking,
    )
    .unwrap();
    assert!(snapshot.attribution_complete);
    assert_eq!(snapshot.skill_selections[0].path.as_path(), target);
    assert!(invocation.shutdown());
}

#[test]
fn paginated_readable_compaction_retires_old_content_and_late_load_proof() {
    let mut records = paginated_base();
    records.push(paginated_mcp(
        "turn-1",
        "old",
        "completed",
        Some("old-content-canary"),
    ));
    let before = parse(&records);
    records.push(record(
        "compacted",
        json!({
            "message":"The parser regression is still the task.","replacement_history":[]
        }),
    ));
    records.push(paginated_item(
        "turn-1",
        json!({"type":"ContextCompaction","id":"compact-1"}),
    ));
    records.push(paginated_mcp(
        "turn-1",
        "late",
        "completed",
        Some("A late unscoped completion."),
    ));
    let late = parse(&records);
    assert_eq!(before.context.current_request, late.context.current_request);
    assert_ne!(before.context.context_epoch, late.context.context_epoch);
    assert_eq!(last_tool(&late).status, ToolStatus::Unknown);
    assert!(
        !serde_json::to_string(&late.context)
            .unwrap()
            .contains("old-content-canary")
    );
    assert!(
        late.context
            .events
            .iter()
            .any(|event| event.kind == EventKind::Compaction
                && event.text.as_str() == "The parser regression is still the task.")
    );

    let checkpoint_ms =
        time::OffsetDateTime::parse(STAMP, &time::format_description::well_known::Rfc3339)
            .unwrap()
            .unix_timestamp()
            * 1000;
    let mut unscoped = paginated_mcp("turn-1", "new", "completed", Some("New window body."));
    unscoped["timestamp"] = json!("2026-11-30T12:00:02Z");
    unscoped["payload"]["started_at_ms"] = json!(checkpoint_ms + 1000);
    unscoped["payload"]["completed_at_ms"] = json!(checkpoint_ms + 1500);
    records.push(unscoped);
    // A timestamp alone cannot establish which source context epoch was used.
    assert_eq!(last_tool(&parse(&records)).status, ToolStatus::Unknown);
    records.push(paginated_start("turn-2"));
    records.push(paginated_user(
        "turn-2",
        "user-2",
        "Check the fix with the current skill.",
    ));
    records.push(paginated_mcp(
        "turn-2",
        "fresh-turn",
        "completed",
        Some("An explicitly new turn's loaded body."),
    ));
    let after = parse(&records);
    assert_eq!(last_tool(&after).status, ToolStatus::Succeeded);
    assert!(tools(&after).last().unwrap().timestamp_unix_ms.is_none());

    records.push(record(
        "compacted",
        json!({"message":"A second readable checkpoint."}),
    ));
    let twice = parse(&records);
    assert_eq!(
        twice
            .context
            .events
            .iter()
            .filter(|event| event.kind == EventKind::Compaction)
            .count(),
        2
    );
    assert_ne!(after.context.context_epoch, twice.context.context_epoch);
    assert!(tools(&twice).is_empty());
}

#[test]
fn paginated_unresolved_mutations_and_unknown_current_turn_fail_closed() {
    for mutation in [
        record(
            "event_msg",
            json!({"type":"thread_rolled_back","num_turns":1}),
        ),
        record(
            "retained_context",
            json!({
                "type":"verified_answer","turn_id":"turn-1","call_id":"call","questions":[]
            }),
        ),
    ] {
        let mut records = paginated_base();
        records.push(mutation);
        assert_eq!(
            parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
            Err(CodexError::UnsupportedHistory)
        );
    }
    let mut opaque = paginated_base();
    opaque.push(record(
        "response_item",
        json!({"type":"compaction","encrypted_content":"opaque-canary"}),
    ));
    assert_eq!(
        parse_codex_transcript(&bytes(&opaque), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::IncompleteHistory)
    );
    opaque.push(record(
        "compacted",
        json!({"message":"A readable companion checkpoint."}),
    ));
    assert!(parse(&opaque).attribution_complete);

    let mut missing_checkpoint = paginated_base();
    missing_checkpoint.push(paginated_item(
        "turn-1",
        json!({"type":"ContextCompaction","id":"opaque"}),
    ));
    assert_eq!(
        parse_codex_transcript(
            &bytes(&missing_checkpoint),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::IncompleteHistory)
    );
    let mut empty_turn = paginated_base();
    empty_turn.push(paginated_start("turn-2"));
    assert_eq!(
        parse_codex_transcript(
            &bytes(&empty_turn),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::MissingCurrentRequest)
    );
    let mut legacy_only = paginated_base();
    legacy_only[2] = user("Legacy compatibility is not canonical authority.");
    assert_eq!(
        parse_codex_transcript(
            &bytes(&legacy_only),
            Path::new(WORKSPACE),
            CursorKind::Ranking
        ),
        Err(CodexError::MissingCurrentRequest)
    );
}

#[test]
fn paginated_partial_and_windowed_input_never_claim_complete_attribution() {
    let records = paginated_base();
    let before = parse(&records);
    let mut partial = bytes(&records);
    partial.extend_from_slice(
        paginated_user("turn-1", "next-user", "A newer request.")
            .to_string()
            .as_bytes(),
    );
    let incomplete =
        parse_codex_transcript(&partial, Path::new(WORKSPACE), CursorKind::Ranking).unwrap();
    assert_eq!(
        incomplete.context.current_request,
        before.context.current_request
    );
    assert!(incomplete.incomplete_tail);
    assert!(!incomplete.attribution_complete);
    assert!(incomplete.context.branch_id.is_none());
    partial.push(b'\n');
    assert_eq!(
        parse_codex_transcript(&partial, Path::new(WORKSPACE), CursorKind::Ranking)
            .unwrap()
            .context
            .current_request
            .text
            .as_str(),
        "A newer request."
    );
    let mut windowed = vec![records[0].clone()];
    for _ in 0..CursorKind::Ranking.record_cap() {
        windowed.push(record("event_msg", json!({"type":"token_count"})));
    }
    windowed.push(records[1].clone());
    windowed.push(records[2].clone());
    let snapshot = parse(&windowed);
    assert!(snapshot.truncated_history);
    assert!(!snapshot.attribution_complete);
    assert!(snapshot.context.branch_id.is_none());
}

#[test]
fn paginated_conflicting_times_and_unpaired_client_results_cannot_establish_success() {
    let mut records = paginated_base();
    let mut wrong_time = paginated_mcp("turn-1", "clock", "completed", Some("body"));
    wrong_time["payload"]["started_at_ms"] = json!(20);
    wrong_time["payload"]["completed_at_ms"] = json!(10);
    records.push(wrong_time);
    assert_eq!(
        parse_codex_transcript(&bytes(&records), Path::new(WORKSPACE), CursorKind::Ranking),
        Err(CodexError::InvalidField)
    );
    let mut unpaired = paginated_base();
    unpaired.push(paginated_item(
        "turn-1",
        json!({
            "type":"FunctionCallOutput","id":"client-result","name":"Read",
            "namespace":"unrelated","output":"A client-provided standalone result."
        }),
    ));
    let snapshot = parse(&unpaired);
    assert!(snapshot.missing_tool_counterpart);
    assert!(!snapshot.attribution_complete);
    assert_eq!(last_tool(&snapshot).status, ToolStatus::Unknown);
    assert_eq!(last_tool(&snapshot).name.as_str(), "unrelated.Read");
}

const REVERT_THREAD: &str = "01234567-89ab-4cde-8abc-000000000001";
const FIRST_REVERT: &str = "01234567-89ab-4cde-8abc-000000000002";
const SECOND_REVERT: &str = "01234567-89ab-4cde-8abc-000000000003";

fn revert_path(root: &Path, physical: &str) -> std::path::PathBuf {
    let suffix = if physical == REVERT_THREAD {
        String::new()
    } else {
        format!("_{physical}")
    };
    root.join(format!(
        "rollout-2026-11-30T12-00-00-{REVERT_THREAD}{suffix}.jsonl"
    ))
}

fn segment_bytes(root: &Path, parent: Option<(&str, u64, usize)>, body: &[Value]) -> Vec<u8> {
    let mut meta = header(root);
    meta["payload"]["history_mode"] = json!("paginated");
    meta["payload"]["id"] = json!(REVERT_THREAD);
    meta["payload"]["session_id"] = json!(REVERT_THREAD);
    let mut ordinal = 0;
    if let Some((physical, end, count)) = parent {
        ordinal = end;
        meta["payload"]["history_base"] = json!({
            "thread_id": physical, "end_ordinal_exclusive": end, "end_byte_offset": count
        });
    }
    let mut records = vec![meta];
    records.extend_from_slice(body);
    for row in &mut records {
        row["ordinal"] = json!(ordinal);
        ordinal += 1;
        if row["payload"]["type"] == "item_completed" {
            row["payload"]["thread_id"] = json!(REVERT_THREAD);
        }
    }
    bytes(&records)
}

#[test]
fn same_thread_reverts_compose_only_the_authorized_prefix_of_each_rollout() {
    use skillranker::context::codex::snapshot_codex_with_bases;
    use std::io::Write;
    let root = support::private_store_dir("codex-revert-chain");
    let original = revert_path(&root, REVERT_THREAD);
    let first = revert_path(&root, FIRST_REVERT);
    let leaf = revert_path(&root, SECOND_REVERT);
    let prefix = segment_bytes(
        &root,
        None,
        &[
            paginated_start("root-turn"),
            paginated_user("root-turn", "root-input", "Retain the original task."),
        ],
    );
    let middle = segment_bytes(
        &root,
        Some((REVERT_THREAD, 3, prefix.len())),
        &[
            paginated_start("kept-turn"),
            paginated_user("kept-turn", "kept-input", "Resume this retained request."),
        ],
    );
    let tip = segment_bytes(&root, Some((FIRST_REVERT, 6, middle.len())), &[]);
    fs::write(&leaf, &tip).unwrap();
    // Both files have later bytes, including an unsupported record and an
    // oversized unfinished line. Neither byte belongs to the live history.
    let invalid_suffix = vec![b'x'; CursorKind::Ranking.byte_cap() as usize + 1];
    fs::write(&original, [&prefix[..], &invalid_suffix].concat()).unwrap();
    fs::write(&first, [&middle[..], b"unsupported\n"].concat()).unwrap();
    let inv = invocation();
    let cx = inv.request_cx().unwrap();
    let bases = [first.clone(), original.clone()];
    let read = |kind| snapshot_codex_with_bases(&inv, &cx, &leaf, &root, kind, &bases).unwrap();
    let before = read(CursorKind::Observation);
    assert!(before.attribution_complete);
    assert_eq!(before.cursor.byte_offset, tip.len() as u64);
    assert_eq!(
        before.context.current_request.text.as_str(),
        "Resume this retained request."
    );
    assert!(
        before
            .context
            .events
            .iter()
            .any(|e| e.text.as_str() == "Retain the original task.")
    );

    fs::OpenOptions::new()
        .append(true)
        .open(&first)
        .unwrap()
        .write_all(b"more retired data\n")
        .unwrap();
    assert_eq!(read(CursorKind::Observation), before);
    let tip = segment_bytes(
        &root,
        Some((FIRST_REVERT, 6, middle.len())),
        &[
            paginated_start("live-turn"),
            paginated_user("live-turn", "live-input", "New request."),
        ],
    );
    fs::write(&leaf, &tip).unwrap();
    let after = read(CursorKind::Ranking);
    assert_eq!(after.context.current_request.text.as_str(), "New request.");
    assert_eq!(after.context.branch_id, before.context.branch_id);
    assert_eq!(after.cursor.byte_offset, tip.len() as u64);

    // A retained predecessor edit binds another branch, even at the same cutoff.
    let replaced = String::from_utf8(prefix)
        .unwrap()
        .replace("original task", "modified task");
    fs::write(&original, replaced).unwrap();
    assert_ne!(
        read(CursorKind::Ranking).context.branch_id,
        after.context.branch_id
    );
}

#[test]
fn revert_rejects_missing_wrong_and_inconsistent_physical_predecessors() {
    use skillranker::context::codex::snapshot_codex_with_bases;
    let root = support::private_store_dir("codex-revert-boundaries");
    let original = revert_path(&root, REVERT_THREAD);
    let leaf = revert_path(&root, FIRST_REVERT);
    let body = [
        paginated_start("a"),
        paginated_user("a", "u", "Kept request."),
    ];
    let prefix = segment_bytes(&root, None, &body);
    fs::write(&original, &prefix).unwrap();
    let inv = invocation();
    let cx = inv.request_cx().unwrap();
    let read = |bases: &[std::path::PathBuf]| {
        snapshot_codex_with_bases(&inv, &cx, &leaf, &root, CursorKind::Ranking, bases)
    };
    for (end, count) in [
        (3, prefix.len() - 1),
        (2, prefix.len()),
        (4, prefix.len()),
        (3, prefix.len() + 1),
    ] {
        fs::write(
            &leaf,
            segment_bytes(&root, Some((REVERT_THREAD, end, count)), &[]),
        )
        .unwrap();
        assert!(read(std::slice::from_ref(&original)).is_err());
    }
    let tip = segment_bytes(&root, Some((REVERT_THREAD, 3, prefix.len())), &[]);
    fs::write(&leaf, &tip).unwrap();
    assert!(read(&[]).is_err());
    assert!(read(std::slice::from_ref(&leaf)).is_err());
    assert!(read(&[original.clone(), original.clone()]).is_err());
    let wrong = revert_path(&root, SECOND_REVERT);
    fs::write(&wrong, &prefix).unwrap();
    assert!(read(&[wrong]).is_err());
    let original_text = String::from_utf8(prefix).unwrap();
    for corrupt in [
        original_text.replacen("\"ordinal\":1", "\"ordinal\":0", 1),
        original_text.replace(REVERT_THREAD, SECOND_REVERT),
    ] {
        assert_ne!(corrupt, original_text);
        fs::write(&original, corrupt).unwrap();
        assert!(read(std::slice::from_ref(&original)).is_err());
    }
}
