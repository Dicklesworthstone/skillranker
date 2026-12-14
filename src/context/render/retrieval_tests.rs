//! The current prompt stays a local association barrier when a producer
//! explicitly selects later assistant/tool history.

use super::{RenderContextOptions, retrieval_error_context_with_branch};
use crate::context::parse_normalized_input;
use serde_json::{Value, json};

fn selected_input(identified: bool) -> Value {
    let call = if identified {
        json!("call")
    } else {
        Value::Null
    };
    json!({
        "schema_version":1, "harness":"example", "producer_id":"test",
        "workspace_root":"/fixture", "session_id":"session",
        "agent_id":"agent", "branch_id":"main", "context_epoch":"epoch-0",
        "current_request":{"event_id":"current","text":"Inspect the next change",
            "attachments_omitted":false,"essential_attachment_missing":false},
        "active_leaf_event_id":"receipt",
        "events":[
            {"event_id":"task","agent_id":"agent","branch_id":"main",
                "role":"user","kind":"message","text":"Inspect the first change"},
            {"event_id":"invoke","parent_id":"task","agent_id":"agent","branch_id":"main",
                "role":"assistant","kind":"tool_invocation","text":"",
                "tool":{"call_id":call,"name":"Bash","status":"attempted",
                    "arguments":"{}","result":null}},
            {"event_id":"current","parent_id":"invoke","agent_id":"agent","branch_id":"main",
                "role":"user","kind":"message","text":"Inspect the next change"},
            {"event_id":"receipt","parent_id":"current","agent_id":"agent","branch_id":"main",
                "role":"tool","kind":"tool_result","text":"",
                "tool":{"call_id":call,"name":"Bash","status":"failed",
                    "arguments":null,"result":"error: selected-diagnostic"}}
        ]
    })
}

fn selected(value: &Value, prepared: bool, max_messages: usize) -> String {
    let input = parse_normalized_input(&serde_json::to_vec(value).unwrap()).unwrap();
    let original = input.context.clone();
    let branch = input.selected_branch.as_ref().unwrap();
    let text = retrieval_error_context_with_branch(
        &input.context,
        &RenderContextOptions {
            max_messages,
            ..Default::default()
        },
        branch.leaf_event_id.as_ref(),
        prepared.then_some(branch),
    )
    .unwrap()
    .as_str()
    .to_owned();
    assert_eq!(input.context, original, "association never mutates input");
    text
}

#[test]
fn later_leaf_activity_cannot_replace_output_referenced_by_the_current_user() {
    let mut value = selected_input(true);
    let task = "Fix the error above.";
    value["current_request"]["text"] = json!(task);
    value["events"][2]["text"] = json!(task);
    value["events"][1]["tool"]["status"] = json!("failed");
    value["events"][1]["tool"]["result"] = json!("error: original parser failure");
    value["events"][3]["tool"]["call_id"] = json!("later");
    let input = parse_normalized_input(&serde_json::to_vec(&value).unwrap()).unwrap();
    let branch = input.selected_branch.as_ref().unwrap();
    for prepared in [false, true] {
        assert_eq!(
            selected(&value, prepared, 1),
            "error: original parser failure"
        );
        assert!(selected(&value, prepared, 0).is_empty());
        let (payload, receipt) = super::render_context_and_receipt_with_branch(
            &input.context,
            &RenderContextOptions {
                max_messages: 1,
                ..Default::default()
            },
            branch.leaf_event_id.as_ref(),
            prepared.then_some(branch),
        )
        .unwrap();
        assert!(!payload.is_unsupported_context());
        assert_eq!(payload.recent_messages.len(), 1);
        assert_eq!(
            payload.recent_messages[0].summary.as_deref(),
            Some("error: original parser failure")
        );
        receipt.verify_against_payload(&payload).unwrap();
    }
}

#[test]
fn anchored_diagnostic_can_survive_windowing_but_cannot_bypass_association() {
    let mut value = selected_input(true);
    value["events"][3]["parent_id"] = json!("invoke");
    value["events"][2]["parent_id"] = json!("progress");
    value["events"][2]["text"] = json!("continue");
    value["current_request"]["text"] = json!("continue");
    value["active_leaf_event_id"] = json!("current");
    value["events"].as_array_mut().unwrap().extend([
        json!({"event_id":"anchor","parent_id":"receipt","agent_id":"agent","branch_id":"main",
            "role":"user","kind":"message","text":"Fix the error above."}),
        json!({"event_id":"progress","parent_id":"anchor","agent_id":"agent","branch_id":"main",
            "role":"assistant","kind":"message","text":"Reviewing changes."}),
    ]);
    for prepared in [false, true] {
        assert_eq!(selected(&value, prepared, 2), "error: selected-diagnostic");
        assert!(selected(&value, prepared, 1).is_empty());
        let mut orphan = value.clone();
        orphan["events"][3]["tool"]["call_id"] = json!("other");
        assert!(selected(&orphan, prepared, 2).is_empty());
    }
}

#[test]
fn current_request_is_a_barrier_for_prepared_and_resolved_histories() {
    for prepared in [false, true] {
        for identified in [false, true] {
            for turn in [Value::Null, json!("reused-turn")] {
                let mut input = selected_input(identified);
                for event in input["events"].as_array_mut().unwrap() {
                    event["turn_id"] = turn.clone();
                }
                assert_eq!(
                    selected(&input, prepared, 1),
                    if identified {
                        "error: selected-diagnostic"
                    } else {
                        ""
                    }
                );
                assert!(selected(&input, prepared, 0).is_empty());

                // The same no-ID pair before the current request is complete,
                // and that request does not consume another history slot.
                input["events"][3]["parent_id"] = json!("invoke");
                input["events"][2]["parent_id"] = json!("receipt");
                input["active_leaf_event_id"] = json!("current");
                assert_eq!(selected(&input, prepared, 1), "error: selected-diagnostic");
            }
        }
    }
}

#[test]
fn leaf_selection_preserves_new_pairs_without_importing_siblings_or_future_events() {
    let mut input = selected_input(false);
    let mut fresh_call = input["events"][1].clone();
    fresh_call["event_id"] = json!("fresh-call");
    fresh_call["parent_id"] = json!("current");
    input["events"][3]["parent_id"] = json!("fresh-call");
    let mut sibling = fresh_call.clone();
    sibling["event_id"] = json!("sibling-call");
    sibling["parent_id"] = json!("task");
    let mut future = input["events"][3].clone();
    future["event_id"] = json!("future-receipt");
    future["parent_id"] = json!("receipt");
    future["tool"]["result"] = json!("error: future-diagnostic");
    input["events"]
        .as_array_mut()
        .unwrap()
        .extend([fresh_call, sibling, future]);
    // Deliberately not physical order: the selected parent chain owns the
    // execution order, including the current user turn between the calls.
    input["events"].as_array_mut().unwrap().reverse();
    for prepared in [false, true] {
        assert_eq!(selected(&input, prepared, 1), "error: selected-diagnostic");
    }
}
