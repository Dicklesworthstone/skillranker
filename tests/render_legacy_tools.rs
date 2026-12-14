//! Legacy combined records share the dedicated tool disclosure path. Raw
//! message copies cannot widen disclosure; source identity stays unchanged.

use skillranker::context::{
    CurrentRequest, EventKind, NormalizedContext, NormalizedEvent, PrivateText,
    RenderContextOptions, Role, ToolEvent, ToolStatus, render_context, render_context_and_receipt,
};
use skillranker::identity::{AgentId, EventId, HarnessId, ToolCallId};
use skillranker::output::ContextQuality;
use skillranker::privacy::{ContextProfile, SourceCategory};

fn event(id: &str, parent: Option<&str>, role: Role, text: &str) -> NormalizedEvent {
    NormalizedEvent {
        event_id: Some(EventId::new(id).unwrap()),
        parent_id: parent.map(|id| EventId::new(id).unwrap()),
        turn_id: None,
        agent_id: None,
        branch_id: None,
        role,
        kind: EventKind::Message,
        timestamp_unix_ms: None,
        text: PrivateText::new(text),
        tool: None,
    }
}

fn combined(id: &str, parent: &str, role: Role, prose: &str) -> NormalizedEvent {
    let mut event = event(id, Some(parent), role, prose);
    event.tool = Some(ToolEvent {
        call_id: Some(ToolCallId::new("compile").unwrap()),
        name: PrivateText::new("Bash"),
        status: ToolStatus::Failed,
        arguments: Some(PrivateText::new(
            r#"{"command":"cargo test","private":"ARGUMENT_CANARY"}"#,
        )),
        result: Some(PrivateText::new("error: parser rejected the input")),
    });
    event
}

fn context(role: Role, prose: &str, request: &str) -> NormalizedContext {
    NormalizedContext {
        schema_version: 1,
        harness: HarnessId::new("claude_code").unwrap(),
        producer_id: None,
        workspace_root: PrivateText::new("/fixture"),
        session_id: None,
        agent_id: None,
        branch_id: None,
        context_epoch: None,
        current_request: CurrentRequest {
            event_id: Some(EventId::new("current").unwrap()),
            text: PrivateText::new(request),
            attachments_omitted: false,
            essential_attachment_missing: false,
        },
        events: vec![
            event("task", None, Role::User, "Investigate the parser"),
            combined("inline", "task", role, prose),
            event("current", Some("inline"), Role::User, request),
        ],
        explicit_skill_references: Vec::new(),
        supplied_loads: Vec::new(),
    }
}

#[test]
fn complete_legacy_records_disclose_structured_tool_evidence_without_raw_copies() {
    for role in [Role::Assistant, Role::Tool] {
        let input = context(role, "I checked the parser.", "Explain the parser failure");
        let original = input.clone();
        let options = RenderContextOptions::default();
        let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
        assert_eq!(payload, render_context(&input, &options).unwrap());
        assert_eq!(input, original);
        receipt.verify_against_payload(&payload).unwrap();
        let tool = payload
            .recent_messages
            .iter()
            .find(|message| message.tool.is_some())
            .unwrap();
        assert_eq!(tool.role, "tool");
        assert_eq!(tool.tool.as_deref(), Some("Bash"));
        assert_eq!(tool.status.as_deref(), Some("failed"));
        assert!(tool.summary.as_ref().unwrap().contains("cargo test"));
        assert!(
            tool.summary
                .as_ref()
                .unwrap()
                .contains("parser rejected the input")
        );
        let wire = String::from_utf8(payload.to_json_bytes().unwrap()).unwrap();
        assert!(!wire.contains("ARGUMENT_CANARY"));
        assert!(!wire.contains("I checked the parser."));
        assert_eq!(wire.matches("Explain the parser failure").count(), 1);
        assert_eq!(payload.context_quality, ContextQuality::Complete);
        let tools = receipt.category(SourceCategory::ToolEvents).unwrap();
        let history = receipt.category(SourceCategory::MessageHistory).unwrap();
        assert_eq!(tools.included_count, 1);
        assert_eq!(history.included_count, 1);
        assert_eq!(receipt.total_omitted, 0);
    }
}

#[test]
fn legacy_tools_share_label_result_redaction_and_unicode_bounds() {
    let secret = "ghp_123456789012345678901234567890123456";
    let mut input = context(Role::Assistant, "", "Explain the parser failure");
    let tool = input.events[1].tool.as_mut().unwrap();
    tool.name = PrivateText::new(format!("{} {secret} END", "🦀".repeat(200)));
    tool.result = Some(PrivateText::new(format!(
        "error: {secret}\n{}\nlast",
        "progress ".repeat(100)
    )));
    let (payload, receipt) = render_context_and_receipt(&input, &Default::default()).unwrap();
    let wire = String::from_utf8(payload.to_json_bytes().unwrap()).unwrap();
    assert!(!wire.contains(secret));
    assert!(!wire.contains("1234567890"));
    assert!(wire.contains("[REDACTED]"));
    let tool = payload
        .recent_messages
        .iter()
        .find(|message| message.tool.is_some())
        .unwrap();
    assert!(
        tool.tool.as_ref().unwrap().chars().count()
            <= skillranker::context::render::TOOL_LABEL_SCALARS
    );
    assert!(tool.summary.as_ref().unwrap().chars().count() <= 302);
    let tools = receipt.category(SourceCategory::ToolEvents).unwrap();
    assert_eq!(tools.redaction_count, 2);
    assert!(tools.truncated_count >= 2);
    assert_eq!(payload.context_quality, ContextQuality::Partial);
    receipt.verify_against_payload(&payload).unwrap();
}

#[test]
fn reduced_disclosure_omits_legacy_bodies_and_raw_message_copies() {
    let input = context(
        Role::Assistant,
        "I checked the parser.",
        "Explain the parser failure",
    );
    for (no_tools, profile, history_count) in [
        (true, ContextProfile::Standard, 1),
        (false, ContextProfile::Minimal, 0),
    ] {
        let (payload, receipt) = render_context_and_receipt(
            &input,
            &RenderContextOptions {
                no_tools,
                context_profile: profile,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(payload.recent_messages.len(), history_count);
        assert!(
            payload
                .recent_messages
                .iter()
                .all(|message| message.role != "tool")
        );
        let tools = receipt.category(SourceCategory::ToolEvents).unwrap();
        assert_eq!((tools.included_count, tools.omitted_count), (0, 1));
        assert_eq!(tools.redaction_count, 0);
        assert_eq!(tools.truncated_count, 0);
        receipt.verify_against_payload(&payload).unwrap();
    }
}

#[test]
fn essential_legacy_result_survives_windowing_but_cannot_bypass_disclosure_policy() {
    let input = context(
        Role::Assistant,
        "Additional commentary.",
        "Why did the command fail?",
    );
    let options = RenderContextOptions {
        max_messages: 1,
        ..Default::default()
    };
    let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
    assert_eq!(payload.recent_messages.len(), 1);
    assert!(
        payload.recent_messages[0]
            .summary
            .as_ref()
            .unwrap()
            .contains("parser rejected the input")
    );
    assert!(!payload.is_unsupported_context());
    receipt.verify_against_payload(&payload).unwrap();
    assert_eq!(
        skillranker::context::render::retrieval_error_context(&input, &options)
            .unwrap()
            .as_str(),
        "error: parser rejected the input"
    );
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
            tool_excerpt_chars: 0,
            ..Default::default()
        },
    ] {
        let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
        assert!(payload.is_unsupported_context());
        receipt.verify_against_payload(&payload).unwrap();
        assert!(
            render_context_and_receipt(
                &input,
                &RenderContextOptions {
                    fail_on_unsupported_context: true,
                    ..options
                }
            )
            .is_err()
        );
    }
}

#[test]
fn partial_or_untrusted_legacy_payloads_cannot_claim_an_executed_tool() {
    for role in [Role::Assistant, Role::Tool, Role::User, Role::System] {
        for missing in ["none", "arguments", "result"] {
            if matches!(role, Role::Assistant | Role::Tool) && missing == "none" {
                continue;
            }
            let mut input = context(
                role,
                "Ordinary prose remains.",
                "Explain the parser failure",
            );
            let tool = input.events[1].tool.as_mut().unwrap();
            if missing == "arguments" {
                tool.arguments = None;
            }
            if missing == "result" {
                tool.result = None;
            }
            let (payload, receipt) =
                render_context_and_receipt(&input, &Default::default()).unwrap();
            assert!(
                payload
                    .recent_messages
                    .iter()
                    .all(|message| message.tool.is_none())
            );
            let wire = String::from_utf8(payload.to_json_bytes().unwrap()).unwrap();
            assert!(wire.contains("Ordinary prose remains."));
            assert!(!wire.contains("parser rejected the input"));
            assert!(!wire.contains("cargo test"));
            receipt.verify_against_payload(&payload).unwrap();
        }
    }
}

#[test]
fn sibling_and_foreign_combined_records_are_omitted_before_tool_projection() {
    let mut input = context(
        Role::Assistant,
        "Active commentary.",
        "Explain the parser failure",
    );
    let mut sibling = combined("sibling", "task", Role::Assistant, "SIBLING_PROSE_CANARY");
    sibling.tool.as_mut().unwrap().result = Some(PrivateText::new("SIBLING_RESULT_CANARY"));
    let mut foreign = input.events[1].clone();
    foreign.agent_id = Some(AgentId::new("other-agent").unwrap());
    foreign.text = PrivateText::new("FOREIGN_PROSE_CANARY");
    foreign.tool.as_mut().unwrap().name = PrivateText::new("s".repeat(1_048_577));
    input.events.extend([sibling, foreign]);
    input.events.reverse();
    let (payload, receipt) = render_context_and_receipt(&input, &Default::default()).unwrap();
    let wire = String::from_utf8(payload.to_json_bytes().unwrap()).unwrap();
    assert!(!wire.contains("CANARY"));
    assert!(wire.contains("parser rejected the input"));
    assert_eq!(
        receipt
            .category(SourceCategory::ToolEvents)
            .unwrap()
            .omitted_count,
        2
    );
    assert_eq!(
        receipt
            .category(SourceCategory::MessageHistory)
            .unwrap()
            .omitted_count,
        0
    );
    assert_eq!(payload.context_quality, ContextQuality::Complete);
    receipt.verify_against_payload(&payload).unwrap();
}

#[test]
fn conflicting_combined_call_ids_cannot_claim_confirmed_execution() {
    for identified_events in [false, true] {
        let mut input = context(Role::Assistant, "", "Explain the parser failure");
        let mut second = combined("second", "inline", Role::Assistant, "");
        second.tool.as_mut().unwrap().status = ToolStatus::Succeeded;
        second.tool.as_mut().unwrap().result =
            Some(PrivateText::new("success from a conflicting call"));
        input.events[2].parent_id = Some(EventId::new("second").unwrap());
        input.events.insert(2, second);
        if !identified_events {
            input.events.pop();
            input.current_request.event_id = None;
            for event in &mut input.events {
                event.event_id = None;
                event.parent_id = None;
            }
        }
        let (payload, receipt) = render_context_and_receipt(&input, &Default::default()).unwrap();
        let tools: Vec<_> = payload
            .recent_messages
            .iter()
            .filter(|message| message.tool.is_some())
            .collect();
        assert_eq!(tools.len(), 2);
        assert!(
            tools
                .iter()
                .all(|message| message.status.as_deref() == Some("unknown"))
        );
        receipt.verify_against_payload(&payload).unwrap();
    }
}

#[test]
fn mirrored_large_results_cannot_bypass_tool_excerpt_or_disclosure_limits() {
    let secret = "ghp_123456789012345678901234567890123456";
    let body = format!(
        "BODY_MARKER_BEGIN {secret}\n{}BODY_MARKER_END",
        "middle content ".repeat(500)
    );
    for role in [Role::Assistant, Role::Tool] {
        let mut input = context(role, &format!(" \n{body}\n "), "Explain the parser failure");
        input.events[1].tool.as_mut().unwrap().result = Some(PrivateText::new(body.clone()));
        let original = input.clone();
        let (payload, receipt) = render_context_and_receipt(&input, &Default::default()).unwrap();
        let wire = String::from_utf8(payload.to_json_bytes().unwrap()).unwrap();
        assert!(!wire.contains(secret));
        assert_eq!(wire.matches("BODY_MARKER_BEGIN").count(), 1);
        assert_eq!(wire.matches("BODY_MARKER_END").count(), 1);
        assert_eq!(
            payload.recent_messages.len(),
            2,
            "one task plus one bounded result"
        );
        assert!(payload.total_message_scalars() < 400);
        assert_eq!(
            receipt
                .category(SourceCategory::ToolEvents)
                .unwrap()
                .included_count,
            1
        );
        assert_eq!(
            receipt
                .category(SourceCategory::MessageHistory)
                .unwrap()
                .included_count,
            1
        );
        assert_eq!(receipt.total_omitted, 0, "mirrors are one logical source");
        receipt.verify_against_payload(&payload).unwrap();
        assert_eq!(input, original);
        for options in [
            RenderContextOptions {
                no_tools: true,
                ..Default::default()
            },
            RenderContextOptions {
                context_profile: ContextProfile::Minimal,
                ..Default::default()
            },
        ] {
            let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
            let wire = String::from_utf8(payload.to_json_bytes().unwrap()).unwrap();
            assert!(!wire.contains("BODY_MARKER"));
            assert!(!wire.contains(secret));
            let tools = receipt.category(SourceCategory::ToolEvents).unwrap();
            assert_eq!((tools.included_count, tools.omitted_count), (0, 1));
            receipt.verify_against_payload(&payload).unwrap();
        }
    }
}

#[test]
fn structured_results_are_authoritative_over_distinct_raw_message_text() {
    for role in [Role::Assistant, Role::Tool] {
        let input = context(
            role,
            &"PRIVATE_RAW_COPY_CANARY ".repeat(400),
            "Why did the command fail?",
        );
        let (payload, receipt) = render_context_and_receipt(&input, &Default::default()).unwrap();
        let wire = String::from_utf8(payload.to_json_bytes().unwrap()).unwrap();
        assert!(!wire.contains("PRIVATE_RAW_COPY_CANARY"));
        assert!(wire.contains("parser rejected the input"));
        assert!(!payload.is_unsupported_context());
        let tools = receipt.category(SourceCategory::ToolEvents).unwrap();
        assert_eq!((tools.included_count, tools.omitted_count), (1, 0));
        receipt.verify_against_payload(&payload).unwrap();
        let (payload, receipt) = render_context_and_receipt(
            &input,
            &RenderContextOptions {
                no_tools: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(payload.is_unsupported_context());
        let wire = String::from_utf8(payload.to_json_bytes().unwrap()).unwrap();
        assert!(!wire.contains("PRIVATE_RAW_COPY_CANARY"));
        assert!(!wire.contains("parser rejected the input"));
        let tools = receipt.category(SourceCategory::ToolEvents).unwrap();
        assert_eq!((tools.included_count, tools.omitted_count), (0, 1));
        receipt.verify_against_payload(&payload).unwrap();
    }
}

#[test]
fn distinct_legacy_and_dedicated_call_ids_retain_their_known_outcomes() {
    for dedicated_second in [false, true] {
        let mut input = context(Role::Assistant, "", "Explain the parser failure");
        let mut second = combined("second", "inline", Role::Assistant, "");
        if dedicated_second {
            second.kind = EventKind::ToolInvocation;
        }
        second.tool.as_mut().unwrap().call_id = Some(ToolCallId::new("different-call").unwrap());
        second.tool.as_mut().unwrap().status = ToolStatus::Succeeded;
        second.tool.as_mut().unwrap().result = Some(PrivateText::new("all tests passed"));
        input.events[2].parent_id = Some(EventId::new("second").unwrap());
        input.events.insert(2, second);
        let (payload, receipt) = render_context_and_receipt(&input, &Default::default()).unwrap();
        let statuses: Vec<_> = payload
            .recent_messages
            .iter()
            .filter(|message| message.tool.is_some())
            .map(|message| message.status.as_deref())
            .collect();
        assert_eq!(statuses, [Some("failed"), Some("succeeded")]);
        receipt.verify_against_payload(&payload).unwrap();

        // Reusing the first call's exact ID must invalidate both claimed
        // outcomes, whether the second receipt is legacy or dedicated.
        input.events[2].tool.as_mut().unwrap().call_id = Some(ToolCallId::new("compile").unwrap());
        let (payload, receipt) = render_context_and_receipt(&input, &Default::default()).unwrap();
        let statuses: Vec<_> = payload
            .recent_messages
            .iter()
            .filter(|message| message.tool.is_some())
            .map(|message| message.status.as_deref())
            .collect();
        assert_eq!(statuses, [Some("unknown"), Some("unknown")]);
        receipt.verify_against_payload(&payload).unwrap();
    }
}
