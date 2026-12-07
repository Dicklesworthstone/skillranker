//! A completion can certify only the tool that owns its call ID. Exercise the
//! normalized and native input boundaries through production load extraction.

#![cfg(unix)]

use serde_json::{Value, json};
use skillranker::context::jsonl::{SkipKind, parse_line};
use skillranker::context::pi::{PiError, PiSnapshot, parse_pi_transcript};
use skillranker::context::tool::{SimpleSkillResolver, SkillMatch};
use skillranker::context::{
    CursorKind, LoadState, NormalizedContext, SkillUsageKind, ToolStatus, associate_tool_events,
    extract_load_observations, extract_loaded_skill_records, parse_normalized_context,
};
use skillranker::identity::{ContentHash, ContextEpoch, SkillId};
use std::path::Path;

const BODY: &str = "An independently known complete reference.\n";

fn resolver() -> SimpleSkillResolver {
    let mut resolver = SimpleSkillResolver::new();
    for name in ["reference-loader", "foreign-loader"] {
        let hash = ContentHash::from_bytes(BODY.as_bytes());
        resolver.register_tool(
            name,
            SkillMatch {
                skill_id: SkillId::new(name).unwrap(),
                usage_kind: SkillUsageKind::Reference,
                source_content: Some(hash.clone()),
                rendered_content: Some(hash),
                has_dynamic_arguments: false,
                turn_scoped: false,
            },
        );
    }
    resolver
}

fn normalized(result_name: &str) -> NormalizedContext {
    let mut events = vec![json!({
        "event_id":"invocation", "parent_id":null, "turn_id":"turn",
        "agent_id":null, "branch_id":null, "role":"assistant",
        "kind":"tool_invocation", "timestamp_unix_ms":null, "text":"",
        "tool":{"call_id":"call", "name":"reference-loader", "status":"attempted",
            "arguments":"{}", "result":null}
    })];
    events.push(json!({
        "event_id":"receipt", "parent_id":"invocation", "turn_id":"turn",
        "agent_id":null, "branch_id":null, "role":"tool",
        "kind":"tool_result", "timestamp_unix_ms":null, "text":"",
        "tool":{"call_id":"call", "name":result_name, "status":"succeeded",
            "arguments":"{}", "result":BODY}
    }));
    parse_normalized_context(
        &serde_json::to_vec(&json!({
            "schema_version":1, "harness":"fixture", "producer_id":"test",
            "workspace_root":"/work/project", "session_id":"session",
            "agent_id":null, "branch_id":null, "context_epoch":"epoch",
            "current_request":{"event_id":null, "text":"Review the change",
                "attachments_omitted":false, "essential_attachment_missing":false},
            "events":events
        }))
        .unwrap(),
    )
    .unwrap()
}

fn assert_no_load(context: &NormalizedContext) {
    let resolver = resolver();
    let identity = context.session_identity(None).unwrap();
    let observations = extract_load_observations(&context.events, &identity, &resolver, None);
    assert!(
        !observations.is_empty(),
        "local attempted evidence is retained"
    );
    assert!(
        observations
            .iter()
            .all(|row| row.state == LoadState::Attempted)
    );
    assert!(
        extract_loaded_skill_records(
            &context.events,
            &resolver,
            None,
            &ContextEpoch::new("epoch").unwrap(),
        )
        .is_empty()
    );
}

#[test]
fn normalized_explicit_result_names_cannot_certify_a_different_tool() {
    // Names are exact identities. Generic-looking names are not wildcards,
    // and a second registered skill cannot borrow the first one's invocation.
    for name in ["foreign-loader", "tool", "unknown", "Reference-Loader"] {
        let context = normalized(name);
        let calls = associate_tool_events(&context.events, 200);
        assert_eq!(calls.len(), 2, "{name}");
        assert!(calls.iter().all(|call| call.status == ToolStatus::Unknown));
        assert!(calls[0].result_event_id.is_none());
        assert!(calls[0].raw_result.is_none());
        assert_eq!(calls[1].raw_result.as_ref().unwrap().as_str(), BODY);
        assert_no_load(&context);
    }
}

#[test]
fn matching_and_unnamed_receipts_keep_the_unique_invocation_identity() {
    for name in ["reference-loader", ""] {
        let context = normalized(name);
        let calls = associate_tool_events(&context.events, 200);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool_name.as_str(), "reference-loader");
        assert_eq!(calls[0].status, ToolStatus::Succeeded);
        let records = extract_loaded_skill_records(
            &context.events,
            &resolver(),
            None,
            &ContextEpoch::new("epoch").unwrap(),
        );
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].skill_id.as_str(), "reference-loader");
    }
    let mut unknown = normalized("");
    unknown.events[1].tool.as_mut().unwrap().status = ToolStatus::Unknown;
    assert_no_load(&unknown);
}

#[test]
fn later_matching_receipts_cannot_repair_a_conflicting_call_identity() {
    let mut context = normalized("foreign-loader");
    let mut later = normalized("reference-loader").events.pop().unwrap();
    later.event_id = Some(skillranker::identity::EventId::new("later-receipt").unwrap());
    context.events.push(later);
    let calls = associate_tool_events(&context.events, 200);
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|call| call.status == ToolStatus::Unknown));
    assert_no_load(&context);
}

#[test]
fn unnamed_claude_results_remain_unnamed_until_matched_by_call_id() {
    let invocation = parse_line(
        br#"{"type":"tool_use","uuid":"invocation","id":"call","name":"reference-loader","input":{}}"#,
    )
    .unwrap();
    for nested in [false, true] {
        let mut block = json!({
            "type":"tool_result", "tool_use_id":"call", "is_error":false, "content":BODY
        });
        for explicit in [false, true] {
            if explicit {
                block["name"] = json!("tool");
            }
            let row = if nested {
                json!({"type":"user", "uuid":"receipt", "message":{"role":"user", "content":[block.clone()]}})
            } else {
                let mut row = block.clone();
                row["uuid"] = json!("receipt");
                row
            };
            let receipt = parse_line(&serde_json::to_vec(&row).unwrap()).unwrap();
            assert_eq!(
                receipt.tool.as_ref().unwrap().name.as_str(),
                if explicit { "tool" } else { "" }
            );
            let calls = associate_tool_events(&[invocation.clone(), receipt], 200);
            if explicit {
                assert_eq!(calls.len(), 2);
                assert!(calls.iter().all(|call| call.status == ToolStatus::Unknown));
            } else {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].status, ToolStatus::Succeeded);
            }
        }
    }
}

#[test]
fn claude_single_tool_blocks_require_the_native_role_and_call_id() {
    for (role, other, mut block, id) in [
        (
            "assistant",
            "user",
            json!({"type":"tool_use","id":"c","name":"Read"}),
            "id",
        ),
        (
            "user",
            "assistant",
            json!({"type":"tool_result","tool_use_id":"c","is_error":false}),
            "tool_use_id",
        ),
    ] {
        let row = |outer: &str, inner: &str, block: &Value| json!({"type":outer, "uuid":"e", "message":{"role":inner,"content":[block]}});
        let parse = |row: Value| parse_line(&serde_json::to_vec(&row).unwrap());
        assert!(parse(row(role, role, &block)).is_ok());
        for (outer, inner) in [
            (other, other),
            (other, role),
            (role, other),
            (role, "invalid"),
        ] {
            assert_eq!(parse(row(outer, inner, &block)), Err(SkipKind::Corrupt));
        }
        block.as_object_mut().unwrap().remove(id);
        assert_eq!(parse(row(role, role, &block)), Err(SkipKind::Corrupt));
    }
}

#[test]
fn explicit_claude_tool_name_aliases_must_agree_before_inheriting_a_call() {
    for (role, block) in [
        ("assistant", json!({"type":"tool_use","id":"c"})),
        (
            "user",
            json!({"type":"tool_result","tool_use_id":"c","is_error":false}),
        ),
    ] {
        for nested in [false, true] {
            let parse = |names: Value| {
                let mut record = block.clone();
                record
                    .as_object_mut()
                    .unwrap()
                    .extend(names.as_object().unwrap().clone());
                if nested {
                    record = json!({"type":role, "message":{"role":role, "content":[record]}});
                }
                parse_line(&serde_json::to_vec(&record).unwrap())
            };
            for names in [
                json!({"name":"Read","tool_name":"Skill"}),
                json!({"name":null,"tool_name":"Read"}),
                json!({"tool_name":["Read"]}),
                json!({"name":""}),
            ] {
                assert_eq!(parse(names), Err(SkipKind::Corrupt));
            }
            for names in [
                json!({"name":"Read","tool_name":"Read"}),
                json!({"tool_name":"Read"}),
            ] {
                assert_eq!(parse(names).unwrap().tool.unwrap().name.as_str(), "Read");
            }
        }
    }
}

fn pi_snapshot(name: Option<&str>) -> Result<PiSnapshot, PiError> {
    let mut receipt = json!({
        "role":"toolResult", "toolCallId":"call", "content":[{"type":"text", "text":BODY}],
        "isError":false
    });
    if let Some(name) = name {
        receipt["toolName"] = json!(name);
    }
    let rows: [Value; 4] = [
        json!({"type":"session", "version":3, "id":"pi-session", "cwd":"/work/project"}),
        json!({"type":"message", "id":"user", "parentId":null,
            "message":{"role":"user", "content":"Review changes"}}),
        json!({"type":"message", "id":"invocation", "parentId":"user",
            "message":{"role":"assistant", "content":[{"type":"toolCall", "id":"call",
                "name":"reference-loader", "arguments":{}}]}}),
        json!({"type":"message", "id":"receipt", "parentId":"invocation", "message":receipt}),
    ];
    let mut bytes = Vec::new();
    for mut row in rows {
        row["timestamp"] = json!("2026-11-30T12:00:00Z");
        serde_json::to_writer(&mut bytes, &row).unwrap();
        bytes.push(b'\n');
    }
    parse_pi_transcript(&bytes, Path::new("/work/project"), CursorKind::Ranking)
}

#[test]
fn pi_named_results_preserve_success_but_expose_conflicting_counterparts() {
    for name in ["reference-loader", "foreign-loader", "tool"] {
        let snapshot = pi_snapshot(Some(name)).unwrap();
        let matching = name == "reference-loader";
        assert_eq!(snapshot.missing_tool_counterpart, !matching);
        let calls = associate_tool_events(&snapshot.context.events, 200);
        assert_eq!(calls.len(), if matching { 1 } else { 2 });
        if matching {
            assert_eq!(calls[0].status, ToolStatus::Succeeded);
        } else {
            assert_no_load(&snapshot.context);
        }
    }
}

#[test]
fn pi_requires_its_native_result_tool_name() {
    for name in [None, Some(""), Some(" \t")] {
        assert_eq!(pi_snapshot(name).unwrap_err(), PiError::InvalidField);
    }
}

#[test]
fn name_conflicts_do_not_poison_an_unrelated_call() {
    let mut context = normalized("foreign-loader");
    let mut independent = normalized("reference-loader").events;
    for event in &mut independent {
        let id = event.event_id.as_ref().unwrap().as_str().to_owned();
        event.event_id = Some(skillranker::identity::EventId::new(format!("other-{id}")).unwrap());
        event.tool.as_mut().unwrap().call_id =
            Some(skillranker::identity::ToolCallId::new("independent").unwrap());
    }
    context.events.extend(independent);
    let records = extract_loaded_skill_records(
        &context.events,
        &resolver(),
        None,
        &ContextEpoch::new("epoch").unwrap(),
    );
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].event_id.as_ref().unwrap().as_str(),
        "other-invocation"
    );
}

#[test]
fn standalone_identified_receipts_keep_evidence_only_while_the_id_is_unique() {
    use skillranker::identity::EventId;

    let mut context = normalized("reference-loader");
    let invocation = context.events.remove(0);
    let orphan = &context.events[0];
    let calls = associate_tool_events(std::slice::from_ref(orphan), 200);
    assert_eq!(calls[0].status, ToolStatus::Succeeded);
    assert!(calls[0].invocation_event_id.is_none());
    assert_eq!(
        extract_loaded_skill_records(
            &context.events,
            &resolver(),
            None,
            &ContextEpoch::new("epoch").unwrap(),
        )
        .len(),
        1
    );

    let mut later = orphan.clone();
    later.event_id = Some(EventId::new("second").unwrap());
    context.events.push(later);
    assert_no_load(&context);

    // The first receipt predates this invocation. A fresh-looking receipt
    // after it cannot turn the reused ID into an unambiguous pair.
    context.events.insert(1, invocation);
    assert_no_load(&context);
}

#[test]
fn terminal_invocations_without_a_result_body_cannot_be_completed_twice() {
    for status in [ToolStatus::Succeeded, ToolStatus::Failed] {
        let mut context = normalized("reference-loader");
        let tool = context.events[0].tool.as_mut().unwrap();
        tool.status = status;
        assert!(tool.result.is_none());
        assert_no_load(&context);
    }
}
