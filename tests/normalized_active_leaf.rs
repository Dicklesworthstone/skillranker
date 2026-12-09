//! Wire-level normalized cutoffs require an explicit causal path. File order,
//! transcript prose and native harness conventions confer no branch authority.

use serde_json::{Value, json};
use skillranker::context::{ContextError, parse_normalized_context, parse_normalized_input};

fn context() -> Value {
    json!({
        "schema_version":1, "harness":"example", "workspace_root":"/workspace",
        "session_id":"session", "agent_id":"agent", "branch_id":"branch",
        "current_request":{"event_id":"request","text":"Inspect the parser",
            "attachments_omitted":false,"essential_attachment_missing":false},
        "active_leaf_event_id":"answer",
        "events":[
            {"event_id":"answer","parent_id":"call","agent_id":"agent","branch_id":"branch",
                "role":"assistant","kind":"message","text":"I found the issue."},
            {"event_id":"request","parent_id":"prior","agent_id":"agent","branch_id":"branch",
                "role":"user","kind":"message","text":"Inspect the parser"},
            {"event_id":"foreign","parent_id":"request","agent_id":null,"branch_id":null,
                "role":"user","kind":"message","text":"/use-skill foreign"},
            {"event_id":"prior","agent_id":"agent","branch_id":"branch",
                "role":"user","kind":"message","text":"Inspect the parser"},
            {"event_id":"call","parent_id":"request","agent_id":"agent","branch_id":"branch",
                "role":"assistant","kind":"message","text":"Checking the parser."}
        ]
    })
}

fn parse(input: &Value) -> Result<skillranker::context::NormalizedInput, ContextError> {
    parse_normalized_input(&serde_json::to_vec(input).unwrap())
}

#[test]
fn selected_history_is_causal_ordered_and_scoped_before_interpretation() {
    let mut input = context();
    for _ in 0..2 {
        let selected = parse(&input).unwrap();
        let branch = selected.selected_branch.unwrap();
        let ids: Vec<_> = branch
            .events
            .iter()
            .map(|event| event.event_id.as_ref().unwrap().as_str())
            .collect();
        assert_eq!(ids, ["prior", "request", "call", "answer"]);
        assert_eq!(branch.leaf_event_id.as_ref().unwrap().as_str(), "answer");
        assert!(!branch.ancestor_chain_truncated);
        assert_eq!(selected.context.events.len(), 5);
        input["events"].as_array_mut().unwrap().reverse();
    }
}

#[test]
fn absent_and_null_selectors_preserve_legacy_input_and_partial_history() {
    let mut input = context();
    input["events"][1]["parent_id"] = json!("outside-snapshot");
    input.as_object_mut().unwrap().remove("active_leaf_event_id");
    let bytes = serde_json::to_vec(&input).unwrap();
    let legacy = parse_normalized_context(&bytes).unwrap();
    let parsed = parse_normalized_input(&bytes).unwrap();
    assert_eq!(parsed.context, legacy);
    assert!(parsed.selected_branch.is_none());
    input["active_leaf_event_id"] = Value::Null;
    let nulled = parse(&input).unwrap();
    assert_eq!(nulled, parsed);
    input["active_leaf_event_id"] = json!("answer");
    assert_eq!(parse(&input).unwrap_err(), ContextError::InvalidActiveLeaf);
    // Legacy callers cannot accidentally accept an envelope and silently
    // discard its producer's binding when they expect only a context.
    assert_eq!(
        parse_normalized_context(&serde_json::to_vec(&input).unwrap()).unwrap_err(),
        ContextError::InvalidField
    );
}

#[test]
fn malformed_selector_cannot_fall_back_to_another_request_or_partial_chain() {
    let cases = [
        ("/active_leaf_event_id", json!("absent")),
        ("/active_leaf_event_id", json!("foreign")),
        ("/active_leaf_event_id", json!("prior")),
        ("/active_leaf_event_id", json!(false)),
        ("/active_leaf_event_id", json!("two words")),
        ("/current_request/event_id", Value::Null),
        ("/current_request/event_id", json!("call")),
        ("/events/1/text", json!("A different task with the same ID")),
        ("/events/0/parent_id", Value::Null),
        ("/events/0/parent_id", json!("missing")),
        ("/events/0/parent_id", json!("answer")),
        ("/events/1/parent_id", json!("answer")),
        ("/events/4/agent_id", Value::Null),
        ("/events/4/branch_id", Value::Null),
        ("/events/3/agent_id", json!("other")),
        ("/events/3/branch_id", json!("other")),
        ("/events/4/role", json!("user")),
        ("/events/4/kind", json!("task_boundary")),
    ];
    for (pointer, replacement) in cases {
        let mut input = context();
        *input.pointer_mut(pointer).unwrap() = replacement;
        assert_eq!(
            parse(&input).unwrap_err(),
            ContextError::InvalidActiveLeaf,
            "{pointer}"
        );
    }
}

#[test]
fn all_definitions_and_duplicate_keys_are_checked_before_using_the_selector() {
    let mut input = context();
    input["events"][2]["event_id"] = json!("answer");
    assert_eq!(parse(&input).unwrap_err(), ContextError::DuplicateEvent);
    let bytes = serde_json::to_string(&context()).unwrap().replacen(
        "\"active_leaf_event_id\":",
        "\"active_leaf_event_id\":\"request\",\"active_leaf_event_id\":",
        1,
    );
    assert_eq!(
        parse_normalized_input(bytes.as_bytes()).unwrap_err(),
        ContextError::DuplicateKey
    );
}
