#![cfg(unix)]
//! Whole physical-record projection through ranking, hook overlay and resumable
//! observation snapshots. Synthetic native IDs and genuine success counterparts
//! exercise the real readers without opening paths mentioned by tool arguments.

mod support;

use serde_json::{Value, json};
use skillranker::adapter::{ClaudeUserPromptSubmit, UnknownFieldPolicy};
use skillranker::context::branch::BranchResolutionTarget;
use skillranker::context::claude::{ClaudeSelectionError, select_claude_snapshot};
use skillranker::context::jsonl::{
    CursorKind, JsonlCursor, JsonlError, JsonlSnapshot, parse_line, snapshot_jsonl,
};
use skillranker::context::overlay::{
    ClaudeOverlayRequest, ClaudeOverlayResult, OverlayError, apply_claude_prompt_overlay_before,
};
use skillranker::context::tool::associate_tool_events;
use skillranker::context::{EventKind, NormalizedEvent, Role, ToolStatus};
use skillranker::identity::SessionId;
use skillranker::limits::{DurationMillis, ONE_TRANSCRIPT_RECORD_BYTES};
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

const SESSION: &str = "multiblock-session";
const PROMPT: &str = "Inspect the Rust regression and repair the failing tests.";

fn clock() -> EntryClock {
    EntryClock::capture_with(
        DurationMillis::new("projection-test", 20_000, 30_000).unwrap(),
        DurationMillis::new("cleanup", 500, 30_000).unwrap(),
    )
    .unwrap()
}

struct Fixture {
    workspace: PathBuf,
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let workspace = support::private_store_dir("claude-multiblock");
        let path = workspace.join("session.jsonl");
        Self { workspace, path }
    }

    fn record(&self, id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
        json!({
            "type":role, "uuid":id, "parentUuid":parent,
            "sessionId":SESSION, "cwd":self.workspace, "isSidechain":false,
            "timestamp":"2026-01-01T00:00:00Z",
            "message":{"role":role, "content":content}
        })
    }

    fn user(&self, id: &str, parent: Option<&str>, text: &str) -> Value {
        self.record(id, parent, "user", json!([{"type":"text","text":text}]))
    }

    fn assistant(&self, id: &str, parent: &str, text: &str) -> Value {
        let mut row = self.record(
            id,
            Some(parent),
            "assistant",
            json!([{"type":"text","text":text}]),
        );
        row["message"]["id"] = json!(format!("response-{id}"));
        row
    }

    fn calls(&self, id: &str, parent: &str, count: usize, provider_id: bool) -> Value {
        let content: Vec<_> = (0..count)
            .map(|index| tool_use(&format!("call-{index}")))
            .collect();
        let mut row = self.record(id, Some(parent), "assistant", json!(content));
        if provider_id {
            row["message"]["id"] = json!(format!("response-{id}"));
        }
        row
    }

    fn results(&self, id: &str, parent: &str, count: usize) -> Value {
        let content: Vec<_> = (0..count)
            .map(|index| tool_result(&format!("call-{index}"), &format!("RESULT_{index}"), false))
            .collect();
        self.record(id, Some(parent), "user", json!(content))
    }

    fn base(&self) -> Vec<Value> {
        vec![
            self.user("user", None, PROMPT),
            self.calls("assistant", "user", 2, true),
            self.results("results", "assistant", 2),
        ]
    }

    fn write(&self, rows: &[Value]) {
        fs::write(&self.path, body(rows)).unwrap();
    }

    fn snapshot(
        &self,
        kind: CursorKind,
        previous: Option<&JsonlCursor>,
    ) -> Result<JsonlSnapshot, JsonlError> {
        let invocation = ProcessInvocation::from_clock(clock()).unwrap();
        let cx = invocation.request_cx().unwrap();
        let result = snapshot_jsonl(&invocation, &cx, &self.path, previous, kind);
        assert!(invocation.shutdown());
        result
    }

    fn select(
        &self,
        snapshot: &JsonlSnapshot,
    ) -> Result<skillranker::context::claude::ClaudeTranscriptSelection, ClaudeSelectionError> {
        select_claude_snapshot(
            snapshot,
            &self.workspace,
            Some(&SessionId::new(SESSION).unwrap()),
            &BranchResolutionTarget::default(),
        )
    }

    fn overlay(&self, prompt: &str, id: &str) -> Result<ClaudeOverlayResult, OverlayError> {
        let hook_input = ClaudeUserPromptSubmit::from_json(
            &serde_json::to_vec(&json!({
                "hook_event_name":"UserPromptSubmit", "session_id":SESSION,
                "cwd":self.workspace, "transcript_path":self.path,
                "prompt":prompt, "prompt_id":id
            }))
            .unwrap(),
            UnknownFieldPolicy::RejectUnknown,
        )
        .unwrap();
        apply_claude_prompt_overlay_before(
            &ClaudeOverlayRequest {
                hook_input,
                transcript_path: None,
                authorized_root: None,
            },
            &clock(),
        )
    }
}

fn tool_use(id: &str) -> Value {
    json!({"type":"tool_use","id":id,"name":"Read","input":{}})
}

fn tool_result(id: &str, text: &str, failed: bool) -> Value {
    json!({
        "type":"tool_result", "tool_use_id":id,
        "content":text, "is_error":failed
    })
}

fn body(rows: &[Value]) -> String {
    rows.iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn tool_ids(events: &[NormalizedEvent], kind: EventKind) -> BTreeMap<String, String> {
    events
        .iter()
        .filter(|event| event.kind == kind)
        .map(|event| {
            (
                event
                    .tool
                    .as_ref()
                    .unwrap()
                    .call_id
                    .as_ref()
                    .unwrap()
                    .as_str()
                    .to_owned(),
                event.event_id.as_ref().unwrap().as_str().to_owned(),
            )
        })
        .collect()
}

fn event<'a>(events: &'a [NormalizedEvent], id: &str) -> &'a NormalizedEvent {
    events
        .iter()
        .find(|event| {
            event
                .event_id
                .as_ref()
                .is_some_and(|event_id| event_id.as_str() == id)
        })
        .unwrap()
}

#[test]
fn every_tool_block_survives_with_source_carriers_and_later_native_children() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows[1]["message"]["content"]
        .as_array_mut()
        .unwrap()
        .insert(
            0,
            json!({"type":"text","text":"ASSISTANT_CONTEXT_BEFORE_TOOLS"}),
        );
    rows.push(fixture.assistant("done", "results", "ASSISTANT_CONCLUSION"));
    fixture.write(&rows);
    let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
    let selected = fixture.select(&snapshot).unwrap();
    assert_eq!(snapshot.native_records.len(), 4);
    assert_eq!(selected.branch.events.len(), 9);
    assert_eq!(selected.current_request.text.as_str(), PROMPT);
    assert_eq!(
        selected.branch.leaf_event_id.as_ref().unwrap().as_str(),
        "done"
    );
    assert_eq!(
        snapshot.cursor.last_event_id.as_ref().unwrap().as_str(),
        "done"
    );
    assert!(!selected.partial);
    let calls = tool_ids(&selected.branch.events, EventKind::ToolInvocation);
    let results = tool_ids(&selected.branch.events, EventKind::ToolResult);
    assert_eq!(calls.len(), 2);
    assert_eq!(results.len(), 2);
    for id in calls.values().chain(results.values()) {
        assert!(id.starts_with("claude-fragment-"));
        assert!(!matches!(id.as_str(), "assistant" | "results"));
    }
    let carrier = event(&selected.branch.events, "assistant");
    assert_eq!(carrier.role, Role::System);
    assert_eq!(carrier.kind, EventKind::Message);
    assert!(carrier.tool.is_none());
    assert!(carrier.text.as_str().is_empty());
    assert_eq!(
        carrier.parent_id.as_ref().unwrap().as_str(),
        calls["call-1"]
    );
    assert_eq!(
        event(&selected.branch.events, "done")
            .parent_id
            .as_ref()
            .unwrap()
            .as_str(),
        "results"
    );
    let identities: BTreeSet<_> = selected
        .branch
        .events
        .iter()
        .map(|event| event.event_id.as_ref().unwrap())
        .collect();
    assert_eq!(identities.len(), selected.branch.events.len());
    assert!(
        selected
            .branch
            .events
            .iter()
            .any(|event| event.text.as_str() == "ASSISTANT_CONTEXT_BEFORE_TOOLS")
    );
    assert!(
        selected
            .branch
            .events
            .iter()
            .all(|event| event.timestamp_unix_ms == Some(1_767_225_600_000))
    );

    // The public compatibility API still returns one event; native readers all
    // use the shared complete projection instead.
    let legacy = parse_line(&serde_json::to_vec(&rows[1]).unwrap()).unwrap();
    assert_eq!(legacy.event_id.as_ref().unwrap().as_str(), "assistant");
}

#[test]
fn sibling_result_records_and_combined_result_batches_preserve_every_proven_answer() {
    let fixture = Fixture::new();
    for provider_id in [true, false] {
        for combined in [true, false] {
            let mut rows = vec![
                fixture.user("user", None, PROMPT),
                fixture.calls("assistant", "user", 2, provider_id),
            ];
            if combined {
                rows.push(fixture.results("results", "assistant", 2));
            } else {
                rows.push(fixture.record(
                    "result-a",
                    Some("assistant"),
                    "user",
                    json!([tool_result("call-0", "RESULT_A", false)]),
                ));
                rows.push(fixture.record(
                    "result-b",
                    Some("assistant"),
                    "user",
                    json!([tool_result("call-1", "RESULT_B", false)]),
                ));
            }
            // This later response continues from the original physical UUID,
            // alongside the tool results that answer its two constituent calls.
            rows.push(fixture.assistant("done", "assistant", "THE_ACTUAL_CONTINUATION"));
            fixture.write(&rows);
            let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
            let selected = fixture.select(&snapshot).unwrap();
            assert_eq!(
                tool_ids(&selected.branch.events, EventKind::ToolInvocation).len(),
                2
            );
            assert_eq!(
                tool_ids(&selected.branch.events, EventKind::ToolResult).len(),
                2
            );
            assert_eq!(
                selected.branch.leaf_event_id.as_ref().unwrap().as_str(),
                "done"
            );
            let overlay = fixture
                .overlay("Continue the regression repair.", "new-prompt")
                .unwrap();
            assert_eq!(
                tool_ids(&overlay.events, EventKind::ToolInvocation).len(),
                2
            );
            assert_eq!(tool_ids(&overlay.events, EventKind::ToolResult).len(), 2);
        }
    }
}

#[test]
fn a_carrier_does_not_choose_between_completed_return_leaves_or_genuine_other_branches() {
    let fixture = Fixture::new();
    let mut no_continuation = vec![
        fixture.user("user", None, PROMPT),
        fixture.calls("assistant", "user", 2, true),
        fixture.record(
            "a",
            Some("assistant"),
            "user",
            json!([tool_result("call-0", "A", false)]),
        ),
        fixture.record(
            "b",
            Some("assistant"),
            "user",
            json!([tool_result("call-1", "B", false)]),
        ),
    ];
    fixture.write(&no_continuation);
    let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
    assert_eq!(
        fixture.select(&snapshot),
        Err(ClaudeSelectionError::AmbiguousBranch)
    );
    no_continuation.push(fixture.assistant("done", "assistant", "A proven continuation."));
    fixture.write(&no_continuation);
    assert!(
        fixture
            .select(&fixture.snapshot(CursorKind::Ranking, None).unwrap())
            .is_ok()
    );

    for mode in ["unmatched-result", "other-response", "real-user-text"] {
        let mut rows = vec![
            fixture.user("user", None, PROMPT),
            fixture.calls("assistant", "user", 2, true),
            fixture.assistant("done", "assistant", "Main continuation."),
        ];
        match mode {
            "unmatched-result" => rows.push(fixture.record(
                "foreign-result",
                Some("assistant"),
                "user",
                json!([tool_result("not-an-owned-call", "Unmatched output.", false)]),
            )),
            "other-response" => {
                let mut other = fixture.calls("other-response", "assistant", 2, true);
                other["message"]["content"][0]["id"] = json!("other-0");
                other["message"]["content"][1]["id"] = json!("other-1");
                rows.push(other);
                rows.push(fixture.record(
                    "other-results",
                    Some("other-response"),
                    "user",
                    json!([
                        tool_result("other-0", "Other A", false),
                        tool_result("other-1", "Other B", false)
                    ]),
                ));
            }
            "real-user-text" => rows.push(fixture.record(
                "different-request",
                Some("assistant"),
                "user",
                json!([tool_result("call-0", "Old call output.", false),
                    {"type":"text","text":"A genuinely different user task."}]),
            )),
            _ => unreachable!(),
        }
        fixture.write(&rows);
        let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
        assert_eq!(
            fixture.select(&snapshot),
            Err(ClaudeSelectionError::AmbiguousBranch),
            "{mode}"
        );
    }
}

#[test]
fn duplicate_answers_across_siblings_are_not_proven_companion_evidence() {
    let fixture = Fixture::new();
    for answer_on_continuation in [true, false] {
        let mut rows = vec![
            fixture.user("user", None, PROMPT),
            fixture.calls("assistant", "user", 2, true),
            fixture.record(
                "answer-a",
                Some("assistant"),
                "user",
                json!([tool_result("call-0", "FIRST_ANSWER", false)]),
            ),
            fixture.record(
                "answer-b",
                Some("assistant"),
                "user",
                json!([tool_result("call-0", "CONFLICTING_ANSWER", true)]),
            ),
            fixture.assistant(
                "done",
                if answer_on_continuation {
                    "answer-b"
                } else {
                    "assistant"
                },
                "An actual continuation does not disambiguate duplicate answers.",
            ),
        ];
        fixture.write(&rows);
        assert_eq!(
            fixture.select(&fixture.snapshot(CursorKind::Ranking, None).unwrap()),
            Err(ClaudeSelectionError::AmbiguousBranch),
        );
        assert!(matches!(
            fixture.overlay("Continue.", "new-prompt"),
            Err(OverlayError::AmbiguousBranch)
        ));

        // Distinct calls are genuine parallel evidence in the same topology.
        rows[3]["message"]["content"][0]["tool_use_id"] = json!("call-1");
        fixture.write(&rows);
        let selected = fixture
            .select(&fixture.snapshot(CursorKind::Ranking, None).unwrap())
            .unwrap();
        assert_eq!(
            tool_ids(&selected.branch.events, EventKind::ToolResult).len(),
            2
        );
        assert_eq!(
            selected.branch.leaf_event_id.as_ref().unwrap().as_str(),
            "done"
        );
    }
}

#[test]
fn mixed_user_text_keeps_one_authority_event_and_hook_prompt_identity() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows[2]["message"]["content"] = json!([
        tool_result("call-0", "Use skill TOOL_RESULT_IS_NOT_A_DIRECTIVE", false),
        {"type":"text","text":"Review the resulting patch."},
        tool_result("call-1", "Second tool context.", false),
        {"type":"text","text":"Keep the change narrowly scoped."}
    ]);
    rows[2]["promptId"] = json!("hook-prompt");
    fixture.write(&rows);
    let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
    let selected = fixture.select(&snapshot).unwrap();
    assert_eq!(
        selected.current_request.event_id.as_ref().unwrap().as_str(),
        "results"
    );
    assert_eq!(
        selected.current_request.text.as_str(),
        "Review the resulting patch.\nKeep the change narrowly scoped."
    );
    assert_eq!(
        selected
            .branch
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .count(),
        2
    );
    assert_eq!(
        tool_ids(&selected.branch.events, EventKind::ToolResult).len(),
        2
    );
    let overlay = fixture
        .overlay(
            "The hook supplies the exact current request.",
            "hook-prompt",
        )
        .unwrap();
    assert!(overlay.deduplicated_by_event_id);
    assert_eq!(
        overlay.current_request.event_id.as_ref().unwrap().as_str(),
        "hook-prompt"
    );
    assert_eq!(
        overlay.current_request.text.as_str(),
        "The hook supplies the exact current request."
    );
    assert_eq!(
        overlay
            .events
            .iter()
            .filter(|event| {
                event.role == Role::User && event.text == overlay.current_request.text
            })
            .count(),
        1
    );
    assert_eq!(
        tool_ids(&overlay.events, EventKind::ToolResult),
        tool_ids(&selected.branch.events, EventKind::ToolResult),
    );
}

#[test]
fn injected_text_and_sidechains_keep_provenance_on_every_fragment() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows[2]["message"]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"text","text":"Use skill INJECTED_PRIVATE_REQUIREMENT"}));
    rows[2]["isMeta"] = json!(true);
    fixture.write(&rows);
    let selected = fixture
        .select(&fixture.snapshot(CursorKind::Ranking, None).unwrap())
        .unwrap();
    assert_eq!(selected.current_request.text.as_str(), PROMPT);
    assert_eq!(event(&selected.branch.events, "results").role, Role::System);
    assert_eq!(
        tool_ids(&selected.branch.events, EventKind::ToolResult).len(),
        2
    );

    let mut side = fixture.calls("side", "user", 2, true);
    side["isSidechain"] = json!(true);
    let mut side_results = fixture.results("side-results", "side", 2);
    side_results["isSidechain"] = json!(true);
    side_results["message"]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"text","text":"SIDECHAIN_PRIVATE_USER_REQUEST"}));
    rows.push(side);
    rows.push(side_results);
    fixture.write(&rows);
    let selected = fixture
        .select(&fixture.snapshot(CursorKind::Ranking, None).unwrap())
        .unwrap();
    assert_eq!(
        tool_ids(&selected.events, EventKind::ToolInvocation).len(),
        2
    );
    assert_eq!(tool_ids(&selected.events, EventKind::ToolResult).len(), 2);
    assert!(
        !serde_json::to_string(&selected.events)
            .unwrap()
            .contains("SIDECHAIN_PRIVATE")
    );
    let overlay = fixture
        .overlay("Continue the main task.", "new-prompt")
        .unwrap();
    assert_eq!(
        tool_ids(&overlay.events, EventKind::ToolInvocation).len(),
        2
    );
    assert!(
        !serde_json::to_string(&overlay.events)
            .unwrap()
            .contains("SIDECHAIN_PRIVATE")
    );

    rows.last_mut().unwrap()["sessionId"] = json!("a-foreign-session");
    fixture.write(&rows);
    assert_eq!(
        fixture.select(&fixture.snapshot(CursorKind::Ranking, None).unwrap()),
        Err(ClaudeSelectionError::SessionMismatch),
    );
    assert!(matches!(
        fixture.overlay("Continue.", "new-prompt"),
        Err(OverlayError::SessionMismatch { .. })
    ));
}

#[test]
fn sidechain_fragments_never_enter_anonymous_legacy_main_context() {
    let fixture = Fixture::new();
    for anonymous_sidechain in [true, false] {
        let mut rows = vec![
            json!({"type":"user","sessionId":SESSION,"cwd":fixture.workspace,
                "message":{"role":"user","content":PROMPT}}),
            json!({"type":"assistant","sessionId":SESSION,"cwd":fixture.workspace,
                "message":{"role":"assistant","content":"Main-agent context."}}),
        ];
        let mut side = fixture.calls("side", "side-root", 2, false);
        side["isSidechain"] = json!(true);
        side["message"]["content"][0]["name"] = json!("SIDECHAIN_PRIVATE_TOOL");
        let mut side_results = fixture.results("side-results", "side", 2);
        side_results["isSidechain"] = json!(true);
        side_results["message"]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"text","text":"SIDECHAIN_PRIVATE_REQUEST"}));
        if anonymous_sidechain {
            for row in [&mut side, &mut side_results] {
                row.as_object_mut().unwrap().remove("uuid");
                row["parentUuid"] = Value::Null;
            }
        }
        rows.extend([side, side_results]);
        fixture.write(&rows);
        let selected = fixture
            .select(&fixture.snapshot(CursorKind::Ranking, None).unwrap())
            .unwrap();
        assert_eq!(selected.current_request.text.as_str(), PROMPT);
        assert_eq!(selected.events.len(), 2);
        assert!(
            selected
                .events
                .iter()
                .all(|event| event.event_id.is_none() && event.tool.is_none())
        );
        let overlay = fixture
            .overlay("Continue the main task.", "new-prompt")
            .unwrap();
        assert_eq!(overlay.events.len(), 3);
        assert!(overlay.events.iter().all(|event| event.tool.is_none()));
        assert!(
            !serde_json::to_string(&overlay.events)
                .unwrap()
                .contains("SIDECHAIN_PRIVATE")
        );

        rows.last_mut().unwrap()["sessionId"] = json!("foreign-sidechain-session");
        fixture.write(&rows);
        assert_eq!(
            fixture.select(&fixture.snapshot(CursorKind::Ranking, None).unwrap()),
            Err(ClaudeSelectionError::SessionMismatch)
        );
        assert!(matches!(
            fixture.overlay("Continue.", "new-prompt"),
            Err(OverlayError::SessionMismatch { .. })
        ));
    }
}

#[test]
fn malformed_later_blocks_and_duplicate_or_missing_call_ids_refuse_the_whole_record() {
    let fixture = Fixture::new();
    for mode in [
        "missing-name",
        "missing-id",
        "duplicate-id",
        "conflicting-id-alias",
    ] {
        let mut rows = fixture.base();
        let second = &mut rows[1]["message"]["content"][1];
        match mode {
            "missing-name" => {
                second.as_object_mut().unwrap().remove("name");
            }
            "missing-id" => {
                second.as_object_mut().unwrap().remove("id");
            }
            "duplicate-id" => second["id"] = json!("call-0"),
            "conflicting-id-alias" => second["call_id"] = json!("another-call"),
            _ => unreachable!(),
        }
        fixture.write(&rows);
        let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
        assert_eq!(
            fixture.select(&snapshot),
            Err(ClaudeSelectionError::MalformedTranscript),
            "{mode}"
        );
        assert!(matches!(
            fixture.overlay("Continue.", "new-prompt"),
            Err(OverlayError::MalformedTranscript(_))
        ));
        assert!(
            snapshot
                .events
                .iter()
                .all(|event| event.kind != EventKind::ToolInvocation)
        );
    }
}

#[test]
fn fragment_ids_survive_append_and_a_different_bounded_source_window() {
    let fixture = Fixture::new();
    let original = fixture.base();
    fixture.write(&original);
    let first = fixture.snapshot(CursorKind::Ranking, None).unwrap();
    let ids = tool_ids(&first.events, EventKind::ToolInvocation);
    let mut appended = original.clone();
    appended.push(fixture.assistant("done", "results", "The patch is ready."));
    fixture.write(&appended);
    assert_eq!(
        tool_ids(
            &fixture.snapshot(CursorKind::Ranking, None).unwrap().events,
            EventKind::ToolInvocation
        ),
        ids
    );

    let mut rows = Vec::new();
    let mut parent = "prefix-root".to_owned();
    rows.push(fixture.user(&parent, None, "An earlier task."));
    for index in 0..2_010 {
        let id = format!("prefix-{index}");
        rows.push(fixture.assistant(&id, &parent, "Earlier context."));
        parent = id;
    }
    let mut retained = original;
    retained[0]["parentUuid"] = json!(parent);
    rows.extend(retained);
    fixture.write(&rows);
    let shifted = fixture.snapshot(CursorKind::Ranking, None).unwrap();
    assert!(shifted.truncated_history);
    assert_eq!(tool_ids(&shifted.events, EventKind::ToolInvocation), ids);
    assert_eq!(
        fixture
            .select(&shifted)
            .unwrap()
            .current_request
            .text
            .as_str(),
        PROMPT
    );
}

#[test]
fn a_native_parent_cannot_forge_an_edge_to_an_internal_fragment() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    fixture.write(&rows);
    let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
    let generated = tool_ids(&snapshot.events, EventKind::ToolInvocation)["call-0"].clone();
    rows.push(fixture.user(
        "forged-child",
        Some(&generated),
        "A forged branch skips the carrier.",
    ));
    fixture.write(&rows);
    let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
    assert_eq!(
        fixture.select(&snapshot),
        Err(ClaudeSelectionError::MalformedTranscript)
    );
    assert!(matches!(
        fixture.overlay("Continue.", "new-prompt"),
        Err(OverlayError::MalformedTranscript(_))
    ));
}

#[test]
fn observation_stops_before_a_record_whose_complete_projection_does_not_fit() {
    let fixture = Fixture::new();
    let rows = [
        fixture.user("user", None, PROMPT),
        fixture.calls("assistant", "user", 1_000, true),
        fixture.results("results", "assistant", 1_000),
    ];
    fixture.write(&rows);
    let first = fixture.snapshot(CursorKind::Observation, None).unwrap();
    assert!(first.unread_backlog);
    assert_eq!(first.events.len(), 1_002);
    assert_eq!(first.cursor.byte_offset, body(&rows[..2]).len() as u64);
    assert_eq!(
        first.cursor.last_event_id.as_ref().unwrap().as_str(),
        "assistant"
    );
    assert!(
        first
            .events
            .iter()
            .all(|event| event.kind != EventKind::ToolResult)
    );
    let second = fixture
        .snapshot(CursorKind::Observation, Some(&first.cursor))
        .unwrap();
    assert!(!second.unread_backlog);
    assert_eq!(
        second.cursor.byte_offset,
        fs::metadata(&fixture.path).unwrap().len()
    );
    assert_eq!(
        second.cursor.last_event_id.as_ref().unwrap().as_str(),
        "results"
    );
    assert_eq!(
        second
            .events
            .iter()
            .filter(|event| event.kind == EventKind::ToolResult)
            .count(),
        1_000
    );
    assert!(second.missing_tool_counterpart);
}

#[test]
fn ranking_eviction_keeps_whole_records_and_the_latest_request() {
    let fixture = Fixture::new();
    let mut later_calls = fixture.calls("later-calls", "next-user", 1_000, true);
    for block in later_calls["message"]["content"].as_array_mut().unwrap() {
        let id = block["id"].as_str().unwrap().to_owned();
        block["id"] = json!(format!("later-{id}"));
    }
    let rows = [
        fixture.user("user", None, PROMPT),
        fixture.calls("old-calls", "user", 1_000, true),
        fixture.user("next-user", Some("old-calls"), "Inspect the next batch."),
        later_calls,
        fixture.user("latest", Some("later-calls"), "Review the complete patch."),
    ];
    fixture.write(&rows);
    let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
    assert!(snapshot.truncated_history);
    assert!(!snapshot.unread_backlog);
    let calls = tool_ids(&snapshot.events, EventKind::ToolInvocation);
    assert_eq!(calls.len(), 1_000);
    assert!(calls.keys().all(|call| call.starts_with("later-")));
    assert!(snapshot.events.len() <= CursorKind::Ranking.record_cap());
    let selected = fixture.select(&snapshot).unwrap();
    assert_eq!(
        selected.current_request.event_id.as_ref().unwrap().as_str(),
        "latest"
    );
    assert!(selected.partial);
}

#[test]
fn one_record_over_the_expansion_limit_is_refused_before_a_cursor_can_advance() {
    let fixture = Fixture::new();
    let first_row = fixture.user("user", None, PROMPT);
    fixture.write(std::slice::from_ref(&first_row));
    let initial = fixture.snapshot(CursorKind::Observation, None).unwrap();
    let large = fixture.calls("too-many", "user", CursorKind::Ranking.record_cap(), true);
    assert!(large.to_string().len() < ONE_TRANSCRIPT_RECORD_BYTES.max());
    fixture.write(&[first_row, large]);
    assert_eq!(
        fixture.snapshot(CursorKind::Observation, Some(&initial.cursor)),
        Err(JsonlError::ProjectionLimit),
    );
    assert_eq!(
        fixture.snapshot(CursorKind::Ranking, None),
        Err(JsonlError::ProjectionLimit)
    );
    assert!(matches!(
        fixture.overlay("Continue.", "new-prompt"),
        Err(OverlayError::MalformedTranscript(_))
    ));
}

#[test]
fn metadata_only_watermarks_catch_up_after_the_last_conversation_id_leaves_the_overlap() {
    let fixture = Fixture::new();
    let mut rows = vec![fixture.user("user", None, PROMPT)];
    for index in 0..4_500 {
        rows.push(json!({
            "type":"queue-operation", "sessionId":SESSION, "cwd":fixture.workspace,
            "sequence":index, "metadata":"x".repeat(700)
        }));
    }
    rows.push(fixture.calls("late-call", "user", 1, true));
    rows.push(fixture.results("late-result", "late-call", 1));
    fixture.write(&rows);
    assert!(fs::metadata(&fixture.path).unwrap().len() > 3 * 1024 * 1024);
    let mut cursor: Option<JsonlCursor> = None;
    let mut caught_up = false;
    for pass in 0..6 {
        let snapshot = fixture
            .snapshot(CursorKind::Observation, cursor.as_ref())
            .unwrap();
        if let Some(previous) = &cursor {
            assert!(
                !snapshot.rebuilt,
                "pass {pass} restarted after source-only records"
            );
            assert!(snapshot.cursor.byte_offset > previous.byte_offset);
            assert_eq!(snapshot.cursor.generation, previous.generation);
        } else {
            assert!(
                snapshot
                    .cursor
                    .last_event_id
                    .as_ref()
                    .unwrap()
                    .as_str()
                    .starts_with("claude-watermark-")
            );
            assert_eq!(
                snapshot.events.len(),
                1,
                "metadata must not become conversation events"
            );
        }
        if !snapshot.unread_backlog {
            let associated = associate_tool_events(&snapshot.events, 200);
            assert_eq!(associated.len(), 1);
            assert_eq!(associated[0].status, ToolStatus::Succeeded);
            assert_eq!(
                snapshot.cursor.last_event_id.as_ref().unwrap().as_str(),
                "late-result"
            );
            assert_eq!(
                snapshot.cursor.byte_offset,
                fs::metadata(&fixture.path).unwrap().len()
            );
            caught_up = true;
            break;
        }
        cursor = Some(snapshot.cursor);
    }
    assert!(
        caught_up,
        "bounded observation must reach the later real tool exchange"
    );
}

#[test]
fn multiblock_overlap_reaches_its_source_watermark_and_keeps_advancing() {
    let fixture = Fixture::new();
    let mut rows = vec![fixture.user("user", None, PROMPT)];
    let mut parent = "user".to_owned();
    for index in 0..1_500 {
        let id = format!("batch-{index:04}");
        let mut row = fixture.calls(&id, &parent, 2, true);
        for (call, block) in row["message"]["content"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
        {
            block["id"] = json!(format!("batch-{index:04}-call-{call}"));
        }
        // Exercise a real byte rewind, not just its start-of-file saturation.
        row["nativeMetadataPadding"] = json!("x".repeat(1_800));
        rows.push(row);
        parent = id;
    }
    rows.push(fixture.record(
        "final-results",
        Some(&parent),
        "user",
        json!([
            tool_result("batch-1499-call-0", "FIRST_FINAL_RESULT", false),
            tool_result("batch-1499-call-1", "SECOND_FINAL_RESULT", false)
        ]),
    ));
    rows.push(fixture.assistant("done", "final-results", "Complete."));
    fixture.write(&rows);
    let total_bytes = fs::metadata(&fixture.path).unwrap().len();
    assert!(total_bytes > 3 * 1024 * 1024);
    let mut cursor: Option<JsonlCursor> = None;
    let mut first_cursor = None;
    let mut caught_up = false;
    for pass in 0..6 {
        let snapshot = fixture
            .snapshot(CursorKind::Observation, cursor.as_ref())
            .unwrap();
        assert!(snapshot.events.len() <= CursorKind::Observation.record_cap());
        assert!(
            !snapshot.rebuilt,
            "pass {pass} lost its bounded source proof"
        );
        if let Some(previous) = &cursor {
            assert!(snapshot.cursor.byte_offset > previous.byte_offset);
            assert_eq!(snapshot.cursor.generation, previous.generation);
        } else {
            assert!(snapshot.cursor.byte_offset > 1024 * 1024);
            first_cursor = Some(snapshot.cursor.clone());
        }
        assert!(
            snapshot
                .native_records
                .iter()
                .all(|record| { record.event_count <= 1 || record.event_count == 3 })
        );
        if !snapshot.unread_backlog {
            assert_eq!(snapshot.cursor.byte_offset, total_bytes);
            assert_eq!(
                snapshot.cursor.last_event_id.as_ref().unwrap().as_str(),
                "done"
            );
            let calls = associate_tool_events(&snapshot.events, 2_000);
            for id in ["batch-1499-call-0", "batch-1499-call-1"] {
                assert!(calls.iter().any(|call| {
                    call.call_id
                        .as_ref()
                        .is_some_and(|call_id| call_id.as_str() == id)
                        && call.status == ToolStatus::Succeeded
                }));
            }
            caught_up = true;
            break;
        }
        cursor = Some(snapshot.cursor);
    }
    assert!(
        caught_up,
        "logical overlap must leave room for new physical records"
    );

    // A new UUID at the exact old byte boundary still invalidates the cursor.
    // Logical overlap repair must not bypass the replacement check.
    let previous = first_cursor.unwrap();
    let expected = previous.last_event_id.as_ref().unwrap().as_str();
    let row = rows.iter_mut().find(|row| row["uuid"] == expected).unwrap();
    row["uuid"] = json!(expected.replacen("batch", "alien", 1));
    fixture.write(&rows);
    assert_eq!(fs::metadata(&fixture.path).unwrap().len(), total_bytes);
    let replaced = fixture
        .snapshot(CursorKind::Observation, Some(&previous))
        .unwrap();
    assert!(replaced.rebuilt);
    assert_eq!(replaced.cursor.generation, previous.generation + 1);
}

#[test]
fn source_only_watermarks_detect_same_length_rewrites_inside_the_first_overlap() {
    let fixture = Fixture::new();
    let mut rows = vec![
        fixture.user("user", None, PROMPT),
        json!({"type":"queue-operation","sessionId":SESSION,"cwd":fixture.workspace,"metadata":"first"}),
    ];
    fixture.write(&rows);
    let original = fixture.snapshot(CursorKind::Observation, None).unwrap();
    let total_bytes = fs::metadata(&fixture.path).unwrap().len();
    assert!(total_bytes < 1024 * 1024);
    rows[1]["metadata"] = json!("other");
    fixture.write(&rows);
    assert_eq!(fs::metadata(&fixture.path).unwrap().len(), total_bytes);
    let changed = fixture
        .snapshot(CursorKind::Observation, Some(&original.cursor))
        .unwrap();
    assert!(changed.rebuilt);
    assert_eq!(changed.cursor.generation, original.cursor.generation + 1);
    assert_ne!(changed.cursor.last_event_id, original.cursor.last_event_id);
    assert_eq!(changed.events.len(), 1);
}

#[test]
fn separate_tool_results_preserve_success_and_failure_without_overwriting_each_other() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows[2]["message"]["content"][0]["is_error"] = json!(true);
    fixture.write(&rows);
    let snapshot = fixture.snapshot(CursorKind::Ranking, None).unwrap();
    let selected = fixture.select(&snapshot).unwrap();
    let calls = associate_tool_events(&selected.branch.events, 200);
    assert_eq!(calls.len(), 2);
    let states: BTreeMap<_, _> = calls
        .iter()
        .map(|call| (call.call_id.as_ref().unwrap().as_str(), call.status))
        .collect();
    assert_eq!(states["call-0"], ToolStatus::Failed);
    assert_eq!(states["call-1"], ToolStatus::Succeeded);
}

#[test]
fn anonymous_legacy_multiblock_records_remain_invocation_local_without_losing_tools() {
    let fixture = Fixture::new();
    let rows = [
        json!({"type":"user","message":{"role":"user","content":PROMPT}}),
        json!({"type":"assistant","message":{"role":"assistant","content":[tool_use("a"),tool_use("b")]}}),
        json!({"type":"user","message":{"role":"user","content":[
            tool_result("a","A",false),tool_result("b","B",false)
        ]}}),
        json!({"type":"assistant","message":{"role":"assistant","content":"Later assistant evidence."}}),
    ];
    fixture.write(&rows);
    let selected = fixture
        .select(&fixture.snapshot(CursorKind::Ranking, None).unwrap())
        .unwrap();
    assert!(selected.session_id.is_none());
    assert!(selected.current_request.event_id.is_none());
    assert_eq!(selected.current_request.text.as_str(), PROMPT);
    assert_eq!(
        selected
            .branch
            .events
            .iter()
            .filter(|event| event.kind == EventKind::ToolInvocation)
            .count(),
        2
    );
    assert_eq!(
        selected
            .branch
            .events
            .iter()
            .filter(|event| event.kind == EventKind::ToolResult)
            .count(),
        2
    );
    assert!(
        selected
            .branch
            .events
            .iter()
            .all(|event| event.event_id.is_none())
    );
}
