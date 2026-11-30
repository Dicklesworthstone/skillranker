#![cfg(unix)]
//! Real bounded JSONL reads followed by production native graph selection.
//! No provider, shell command, ledger mutation, or private transcript is needed.

mod support;

use serde_json::{Value, json};
use skillranker::context::branch::{
    BranchResolutionTarget, resolve_active_branch_with_response_evidence,
};
use skillranker::context::claude::{
    ClaudeSelectionError, select_claude_snapshot, validate_claude_snapshot,
};
use skillranker::context::jsonl::{CursorKind, JsonlSnapshot, snapshot_jsonl};
use skillranker::context::{EventKind, Role, ToolStatus};
use skillranker::identity::{EventId, SessionId};
use skillranker::limits::ONE_TRANSCRIPT_RECORD_BYTES;
use skillranker::runtime::ProcessInvocation;
use std::fs;
use std::path::PathBuf;

struct Fixture {
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self {
            workspace: support::private_store_dir("claude-lineage"),
        }
    }

    fn record(&self, id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
        json!({
            "uuid": id, "parentUuid": parent, "type": role,
            "sessionId": "session-1", "cwd": self.workspace,
            "isSidechain": false,
            "message": {"role": role, "content": content}
        })
    }

    fn user(&self, id: &str, parent: Option<&str>, text: &str) -> Value {
        self.record(id, parent, "user", json!([{"type":"text","text":text}]))
    }

    fn assistant(&self, id: &str, parent: &str, response: &str, text: &str) -> Value {
        let mut record = self.record(
            id,
            Some(parent),
            "assistant",
            json!([{"type":"text","text":text}]),
        );
        record["message"]["id"] = json!(response);
        record
    }

    fn call(&self, id: &str, parent: &str, response: &str, call: &str) -> Value {
        let mut record = self.record(
            id,
            Some(parent),
            "assistant",
            json!([{
                "type":"tool_use", "id":call, "name":"Read",
                "input":{"file_path":".claude/skills/review/SKILL.md"}
            }]),
        );
        record["message"]["id"] = json!(response);
        record
    }

    fn result(&self, id: &str, parent: &str, call: &str, text: &str) -> Value {
        self.record(
            id,
            Some(parent),
            "user",
            json!([{
                "type":"tool_result", "tool_use_id":call, "is_error":false, "content":text
            }]),
        )
    }

    fn read(&self, records: &[Value], kind: CursorKind) -> JsonlSnapshot {
        let body = records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>();
        self.read_text(&body, kind)
    }

    fn read_text(&self, body: &str, kind: CursorKind) -> JsonlSnapshot {
        let path = self.workspace.join("session.jsonl");
        fs::write(&path, body).unwrap();
        let invocation = ProcessInvocation::enter().unwrap();
        let cx = invocation.request_cx().unwrap();
        let snapshot = snapshot_jsonl(&invocation, &cx, &path, None, kind).unwrap();
        assert!(invocation.shutdown());
        snapshot
    }

    fn select(
        &self,
        snapshot: &JsonlSnapshot,
    ) -> Result<skillranker::context::claude::ClaudeTranscriptSelection, ClaudeSelectionError> {
        select_claude_snapshot(
            snapshot,
            &self.workspace,
            Some(&SessionId::new("session-1").unwrap()),
            &BranchResolutionTarget::default(),
        )
    }

    fn parallel(&self) -> Vec<Value> {
        vec![
            self.user("u", None, "Repair the failing Rust tests."),
            self.call("call-a", "u", "response-1", "a"),
            self.call("call-b", "call-a", "response-1", "b"),
            self.result("result-b", "call-b", "b", "parallel evidence B"),
            self.result("result-a", "call-a", "a", "parallel evidence A"),
            self.assistant(
                "continue",
                "call-a",
                "response-1",
                "Both tools were requested.",
            ),
            self.assistant(
                "done",
                "continue",
                "response-2",
                "The tests need a fixture repair.",
            ),
        ]
    }
}

fn ids(events: &[skillranker::context::NormalizedEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| event.event_id.as_ref().map(EventId::as_str))
        .collect()
}

#[test]
fn manual_request_uses_selected_ancestry_and_retains_later_tools() {
    let fixture = Fixture::new();
    let records = [
        fixture.user("u", None, "Repair the Rust test suite."),
        fixture.call("call", "u", "response-1", "read-1"),
        fixture.result(
            "result",
            "call",
            "read-1",
            "The fixture contains the failing assertion.",
        ),
        fixture.assistant(
            "done",
            "result",
            "response-2",
            "I found the relevant assertion.",
        ),
    ];
    let snapshot = fixture.read(&records, CursorKind::Ranking);
    let selected = fixture.select(&snapshot).unwrap();
    assert_eq!(selected.current_request.event_id.unwrap().as_str(), "u");
    assert_eq!(selected.branch.leaf_event_id.unwrap().as_str(), "done");
    assert_eq!(
        ids(&selected.branch.events),
        ["u", "call", "result", "done"]
    );
    let tool = selected.branch.events[2].tool.as_ref().unwrap();
    assert_eq!(
        tool.result.as_ref().unwrap().as_str(),
        "The fixture contains the failing assertion."
    );
    assert_eq!(selected.session_id.unwrap().as_str(), "session-1");
    assert!(!selected.partial);
}

#[test]
fn physically_latest_sidechain_request_does_not_replace_the_main_request() {
    let fixture = Fixture::new();
    let mut side = fixture.user("side-user", Some("u"), "Unrelated subagent instructions.");
    side["isSidechain"] = json!(true);
    let mut side_reply =
        fixture.assistant("side-reply", "side-user", "side-response", "Other task.");
    side_reply["isSidechain"] = json!(true);
    let records = [
        fixture.user("u", None, "Inspect the main task."),
        fixture.assistant("main-reply", "u", "main-response", "Main task evidence."),
        side,
        side_reply,
    ];
    let snapshot = fixture.read(&records, CursorKind::Ranking);
    let selected = fixture.select(&snapshot).unwrap();
    assert_eq!(
        selected.current_request.text.as_str(),
        "Inspect the main task."
    );
    assert_eq!(ids(&selected.events), ["u", "main-reply"]);
    assert_eq!(ids(&selected.branch.events), ["u", "main-reply"]);
}

#[test]
fn competing_user_forks_and_declared_independent_roots_remain_ambiguous() {
    let fixture = Fixture::new();
    for parent in [Some("u"), None] {
        let snapshot = fixture.read(
            &[
                fixture.user("u", None, "Original task."),
                fixture.user("left", Some("u"), "Review branch A."),
                fixture.user("right", parent, "Review branch B."),
            ],
            CursorKind::Ranking,
        );
        assert_eq!(
            fixture.select(&snapshot),
            Err(ClaudeSelectionError::AmbiguousBranch)
        );
    }
}

#[test]
fn completed_parallel_response_evidence_survives_unique_leaf_selection() {
    let fixture = Fixture::new();
    let snapshot = fixture.read(&fixture.parallel(), CursorKind::Ranking);
    let selected = fixture.select(&snapshot).unwrap();
    let retained = ids(&selected.branch.events);
    for id in [
        "call-a", "result-a", "call-b", "result-b", "continue", "done",
    ] {
        assert!(retained.contains(&id), "{retained:?}");
    }
    assert_eq!(retained.first(), Some(&"u"));
    assert_eq!(retained.last(), Some(&"done"));
    assert!(
        retained.iter().position(|id| *id == "call-b").unwrap()
            < retained.iter().position(|id| *id == "result-b").unwrap()
    );
    assert_eq!(selected.branch.leaf_event_id.unwrap().as_str(), "done");
    assert_eq!(selected.branch.task_boundary_count, 0);
    assert_eq!(selected.branch.compaction_count, 0);
}

#[test]
fn failed_parallel_result_is_retained_as_failed_evidence() {
    let fixture = Fixture::new();
    let mut records = fixture.parallel();
    records[3]["message"]["content"][0]["is_error"] = json!(true);
    let snapshot = fixture.read(&records, CursorKind::Ranking);
    let selected = fixture.select(&snapshot).unwrap();
    let failed = selected
        .branch
        .events
        .iter()
        .find(|event| {
            event
                .event_id
                .as_ref()
                .is_some_and(|id| id.as_str() == "result-b")
        })
        .unwrap();
    assert_eq!(failed.tool.as_ref().unwrap().status, ToolStatus::Failed);
    assert_eq!(selected.branch.leaf_event_id.unwrap().as_str(), "done");
}

#[test]
fn unfinished_foreign_response_and_other_user_subtrees_are_not_folded() {
    let fixture = Fixture::new();
    for mode in [
        "unfinished",
        "foreign-response",
        "user-turn",
        "foreign-agent",
    ] {
        let mut records = fixture.parallel();
        match mode {
            "unfinished" => {
                records.remove(3);
            }
            "foreign-response" => records[2]["message"]["id"] = json!("another-response"),
            "user-turn" => {
                records.push(fixture.user("other-user", Some("result-b"), "A different task."))
            }
            "foreign-agent" => {
                records[2]["agent_id"] = json!("other-agent");
                records[3]["agent_id"] = json!("other-agent");
            }
            _ => unreachable!(),
        }
        let snapshot = fixture.read(&records, CursorKind::Ranking);
        assert_eq!(
            fixture.select(&snapshot),
            Err(ClaudeSelectionError::AmbiguousBranch),
            "{mode}"
        );
    }
}

#[test]
fn explicit_prompt_cutoff_retains_only_batches_completed_before_that_prompt() {
    let fixture = Fixture::new();
    let mut records = fixture.parallel();
    let late = records.remove(4);
    records.push(fixture.user("new-prompt", Some("done"), "Continue with the repair."));
    records.push(late);
    let snapshot = fixture.read(&records, CursorKind::Ranking);
    let validated = validate_claude_snapshot(&snapshot, &fixture.workspace, None).unwrap();
    let target = BranchResolutionTarget {
        target_event_id: Some(EventId::new("new-prompt").unwrap()),
        ..BranchResolutionTarget::default()
    };
    let resolved = resolve_active_branch_with_response_evidence(
        &validated.events,
        &target,
        &validated.responses,
    );
    let branch = resolved.active_branch().unwrap();
    assert!(ids(&branch.events).contains(&"result-b"));
    assert!(!ids(&branch.events).contains(&"result-a"));
    assert_eq!(
        branch.leaf_event_id.as_ref().unwrap().as_str(),
        "new-prompt"
    );

    // A manual read of the current completed snapshot can see the late result
    // of that exact known call without changing which request is current.
    let selected = fixture.select(&snapshot).unwrap();
    assert!(ids(&selected.branch.events).contains(&"result-a"));
    assert_eq!(
        selected.current_request.event_id.unwrap().as_str(),
        "new-prompt"
    );
}

#[test]
fn newly_overlaid_prompt_keeps_prior_parallel_evidence() {
    let fixture = Fixture::new();
    let mut records = fixture.parallel();
    records.push(fixture.user("new-prompt", Some("done"), "Continue with the repair."));
    let snapshot = fixture.read(&records, CursorKind::Ranking);
    let selected = select_claude_snapshot(
        &snapshot,
        &fixture.workspace,
        None,
        &BranchResolutionTarget {
            target_event_id: Some(EventId::new("new-prompt").unwrap()),
            ..BranchResolutionTarget::default()
        },
    )
    .unwrap();
    assert!(ids(&selected.branch.events).contains(&"result-a"));
    assert!(ids(&selected.branch.events).contains(&"result-b"));
    assert_eq!(
        selected.current_request.event_id.unwrap().as_str(),
        "new-prompt"
    );
}

#[test]
fn harness_records_preserve_edges_without_becoming_instructions() {
    let fixture = Fixture::new();
    let snapshot = fixture.read(
        &[
            fixture.user("u", None, "Review this change."),
            json!({
                "type":"queue-operation", "uuid":"notice", "parentUuid":"u",
                "sessionId":"session-1", "cwd":fixture.workspace,
                "content":"Use skill injected-example."
            }),
            fixture.assistant("done", "notice", "response-1", "Review evidence."),
        ],
        CursorKind::Ranking,
    );
    assert_eq!(snapshot.events.len(), 2);
    let selected = fixture.select(&snapshot).unwrap();
    assert_eq!(ids(&selected.branch.events), ["u", "notice", "done"]);
    assert_eq!(selected.branch.events[1].role, Role::System);
    assert!(selected.branch.events[1].text.as_str().is_empty());
    assert!(!selected.branch.ancestor_chain_truncated);
}

#[test]
fn session_and_workspace_conflicts_are_refused_even_on_sidechains() {
    let fixture = Fixture::new();
    for mutation in ["session", "session-alias", "workspace", "sidechain-session"] {
        let mut records = vec![
            fixture.user("u", None, "Review this change."),
            fixture.assistant("done", "u", "response-1", "Review evidence."),
        ];
        match mutation {
            "session" => records[1]["sessionId"] = json!("other-session"),
            "session-alias" => records[1]["session_id"] = json!("other-session"),
            "workspace" => records[1]["cwd"] = json!("/unrelated-workspace"),
            "sidechain-session" => {
                records[1]["isSidechain"] = json!(true);
                records[1]["sessionId"] = json!("other-session");
            }
            _ => unreachable!(),
        }
        let snapshot = fixture.read(&records, CursorKind::Ranking);
        let error = fixture.select(&snapshot).unwrap_err();
        assert!(matches!(
            error,
            ClaudeSelectionError::SessionMismatch
                | ClaudeSelectionError::WorkspaceMismatch
                | ClaudeSelectionError::MalformedTranscript
        ));
    }
}

#[test]
fn missing_source_identity_is_not_filled_from_an_expected_session() {
    let fixture = Fixture::new();
    let mut record = fixture.user("u", None, "Review this change.");
    record.as_object_mut().unwrap().remove("sessionId");
    record.as_object_mut().unwrap().remove("cwd");
    let snapshot = fixture.read(&[record], CursorKind::Ranking);
    let selected = fixture.select(&snapshot).unwrap();
    assert!(selected.session_id.is_none());
    assert!(selected.agent_id.is_none());
}

#[test]
fn compaction_preserves_logical_parent_and_advances_the_epoch() {
    let fixture = Fixture::new();
    let snapshot = fixture.read(
        &[
            fixture.user("u", None, "Repair the failing test."),
            fixture.assistant("old-tip", "u", "old-response", "The test is in parser.rs."),
            json!({
                "type":"system","subtype":"compact_boundary","uuid":"boundary",
                "parentUuid":null,"logicalParentUuid":"old-tip",
                "sessionId":"session-1","cwd":fixture.workspace
            }),
            fixture.user("next", Some("boundary"), "Continue the repair."),
            fixture.assistant("done", "next", "new-response", "Inspecting the parser."),
        ],
        CursorKind::Ranking,
    );
    let selected = fixture.select(&snapshot).unwrap();
    assert_eq!(selected.current_request.event_id.unwrap().as_str(), "next");
    assert_eq!(selected.branch.compaction_count, 1);
    assert_eq!(selected.branch.current_epoch.as_str(), "epoch-1");
    assert!(ids(&selected.branch.events).contains(&"old-tip"));
}

#[test]
fn oversized_latest_request_is_not_silently_replaced_by_an_older_request() {
    let fixture = Fixture::new();
    let huge = "x".repeat(ONE_TRANSCRIPT_RECORD_BYTES.max() + 1);
    let mut records = vec![
        fixture.user("u", None, "Old request."),
        fixture.user("huge", Some("u"), &huge),
    ];
    let snapshot = fixture.read(&records, CursorKind::Ranking);
    assert_eq!(
        fixture.select(&snapshot),
        Err(ClaudeSelectionError::MissingCurrentRequest)
    );
    records.push(fixture.user("next", Some("huge"), "A complete newer request."));
    let snapshot = fixture.read(&records, CursorKind::Ranking);
    let selected = fixture.select(&snapshot).unwrap();
    assert!(selected.partial);
    assert_eq!(selected.current_request.event_id.unwrap().as_str(), "next");
    assert_eq!(ids(&selected.branch.events), ["u", "huge", "next"]);
}

#[test]
fn malformed_records_and_duplicate_native_ids_cannot_choose_a_request() {
    let fixture = Fixture::new();
    let first = fixture.user("u", None, "Private text that must stay out of diagnostics.");
    let duplicate = fixture.user("u", None, "A conflicting request.");
    let snapshot = fixture.read(&[first.clone(), duplicate], CursorKind::Ranking);
    let error = fixture.select(&snapshot).unwrap_err();
    assert_eq!(error, ClaudeSelectionError::MalformedTranscript);
    assert!(!error.to_string().contains("Private text"));
    let snapshot = fixture.read_text(
        &format!("{first}\n{{\"uuid\":\"bad\",\"uuid\":\"other\",\"type\":\"user\"}}\n"),
        CursorKind::Ranking,
    );
    assert_eq!(
        fixture.select(&snapshot),
        Err(ClaudeSelectionError::MalformedTranscript)
    );
}

#[test]
fn a_ranking_record_cap_keeps_the_latest_complete_records() {
    let fixture = Fixture::new();
    let mut records = vec![fixture.user("root", None, "Original task.")];
    let mut parent = "root".to_owned();
    for index in 0..2_005 {
        let id = format!("assistant-{index}");
        records.push(fixture.assistant(&id, &parent, &format!("response-{index}"), "Working."));
        parent = id;
    }
    records.push(fixture.user("latest", Some(&parent), "Review the resulting patch."));
    records.push(fixture.assistant("tip", "latest", "response-final", "The patch is ready."));
    let snapshot = fixture.read(&records, CursorKind::Ranking);
    assert!(snapshot.truncated_history);
    assert!(!snapshot.unread_backlog);
    assert_eq!(snapshot.events.len(), 2_000);
    let selected = fixture.select(&snapshot).unwrap();
    assert_eq!(
        selected.current_request.event_id.unwrap().as_str(),
        "latest"
    );
    assert_eq!(selected.branch.leaf_event_id.unwrap().as_str(), "tip");
    assert!(selected.partial);
}

#[test]
fn observation_prefixes_validate_without_claiming_to_be_the_latest_request() {
    let fixture = Fixture::new();
    let mut records = vec![fixture.user("u", None, "Original task.")];
    let mut parent = "u".to_owned();
    for index in 0..2_005 {
        let id = format!("event-{index}");
        records.push(fixture.assistant(&id, &parent, &format!("response-{index}"), "Working."));
        parent = id;
    }
    let snapshot = fixture.read(&records, CursorKind::Observation);
    assert!(snapshot.unread_backlog);
    let validated = validate_claude_snapshot(&snapshot, &fixture.workspace, None).unwrap();
    assert_eq!(validated.events.len(), 2_000);
    assert!(validated.partial);
    assert_eq!(
        fixture.select(&snapshot),
        Err(ClaudeSelectionError::IncompleteHistory)
    );
}

#[test]
fn an_incomplete_tail_is_deferred_and_its_quality_remains_partial() {
    let fixture = Fixture::new();
    let complete = fixture.user("u", None, "The complete current request.");
    let snapshot = fixture.read_text(
        &format!("{complete}\n{{\"uuid\":\"pending\",\"type\":\"user\""),
        CursorKind::Ranking,
    );
    assert!(snapshot.incomplete_tail);
    let selected = fixture.select(&snapshot).unwrap();
    assert!(selected.partial);
    assert_eq!(selected.current_request.event_id.unwrap().as_str(), "u");
}

#[test]
fn linear_fallback_requires_absent_parent_fields_and_keeps_later_evidence() {
    let fixture = Fixture::new();
    let mut records = [
        fixture.user("u1", None, "Earlier request."),
        fixture.user("u2", None, "Latest request."),
        fixture.assistant("done", "u2", "response", "Latest evidence."),
    ];
    for record in &mut records {
        record.as_object_mut().unwrap().remove("parentUuid");
    }
    let snapshot = fixture.read(&records, CursorKind::Ranking);
    let selected = fixture.select(&snapshot).unwrap();
    assert_eq!(selected.current_request.event_id.unwrap().as_str(), "u2");
    assert_eq!(ids(&selected.branch.events), ["u1", "u2", "done"]);
    assert_eq!(selected.branch.events[2].kind, EventKind::Message);
}
