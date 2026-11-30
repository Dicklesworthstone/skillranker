#![cfg(unix)]
//! Synthetic legacy rollout fixtures follow the pinned Codex source contract.
//! These exercise the production decoder/filesystem reader, not a reimplementation.

mod support;

use serde_json::{Value, json};
use skillranker::context::codex::{
    CodexError, CodexSnapshot, parse_codex_transcript, snapshot_codex,
};
use skillranker::context::{CursorKind, EventKind, Role, ToolEvent, ToolStatus};
use skillranker::limits::{DurationMillis, ONE_TRANSCRIPT_RECORD_BYTES};
use skillranker::runtime::{EntryClock, ProcessInvocation};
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
        ("history_mode", json!("paginated")),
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
