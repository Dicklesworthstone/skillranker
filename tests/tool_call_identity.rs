//! Load confirmation must belong to one unambiguous invocation. These use the
//! production event join and loaded-record extractor, not a duplicate model.

use serde_json::json;
use skillranker::context::tool::{
    SimpleSkillResolver, SkillMatch, associate_tool_events, extract_loaded_skill_records,
};
use skillranker::context::{
    EventKind, LoadedSkillRecord, NormalizedEvent, PrivateText, Role, SkillUsageKind, ToolEvent,
    ToolStatus,
};
use skillranker::identity::{
    AgentId, BranchId, ContextEpoch, EventId, SkillId, ToolCallId, TurnId,
};

fn invocation(event: &str, call: Option<&str>, skill: &str) -> NormalizedEvent {
    NormalizedEvent {
        event_id: Some(EventId::new(event).unwrap()),
        parent_id: None,
        turn_id: Some(TurnId::new("turn-1").unwrap()),
        agent_id: None,
        branch_id: None,
        role: Role::Assistant,
        kind: EventKind::ToolInvocation,
        timestamp_unix_ms: None,
        text: PrivateText::new(""),
        tool: Some(ToolEvent {
            call_id: call.map(|id| ToolCallId::new(id).unwrap()),
            name: PrivateText::new("Skill"),
            status: ToolStatus::Attempted,
            arguments: Some(PrivateText::new(json!({"skill": skill}).to_string())),
            result: None,
        }),
    }
}

fn result(event: &str, call: Option<&str>) -> NormalizedEvent {
    let mut event = invocation(event, call, "alpha");
    event.role = Role::Tool;
    event.kind = EventKind::ToolResult;
    let tool = event.tool.as_mut().unwrap();
    tool.status = ToolStatus::Succeeded;
    tool.arguments = None;
    tool.result = Some(PrivateText::new("Loaded successfully"));
    event
}

fn loaded(events: &[NormalizedEvent]) -> Vec<LoadedSkillRecord> {
    let mut resolver = SimpleSkillResolver::new();
    for name in ["alpha", "beta", "gamma"] {
        resolver.register_tool(
            name,
            SkillMatch {
                skill_id: SkillId::new(name).unwrap(),
                usage_kind: SkillUsageKind::Workflow,
                source_content: None,
                rendered_content: None,
                has_dynamic_arguments: false,
                turn_scoped: false,
            },
        );
    }
    extract_loaded_skill_records(
        events,
        &resolver,
        None,
        &ContextEpoch::new("epoch-1").unwrap(),
    )
}

#[test]
fn overlapping_same_id_invocations_cannot_credit_either_skill() {
    for names in [["alpha", "beta"], ["beta", "alpha"]] {
        let mut reply = result("result-1", Some("duplicate"));
        // An ambiguous reply carrying its own arguments is not an escape hatch.
        reply.tool.as_mut().unwrap().arguments = Some(PrivateText::new(r#"{"skill":"gamma"}"#));
        let events = [
            invocation("call-1", Some("duplicate"), names[0]),
            invocation("call-2", Some("duplicate"), names[1]),
            reply,
            result("result-2", Some("duplicate")),
        ];
        assert!(loaded(&events).is_empty());
        let joined = associate_tool_events(&events, 200);
        assert!(joined.iter().all(|call| call.status == ToolStatus::Unknown));
        assert_eq!(
            joined.len(),
            4,
            "ambiguity must not drop the local evidence"
        );
    }
}

#[test]
fn a_reused_id_after_completion_invalidates_the_conflicting_evidence() {
    let events = [
        invocation("call-1", Some("reused"), "alpha"),
        result("result-1", Some("reused")),
        invocation("call-2", Some("reused"), "beta"),
        result("result-2", Some("reused")),
    ];
    assert_eq!(loaded(&events[..2]).len(), 1);
    assert!(loaded(&events).is_empty());
}

#[test]
fn duplicate_results_do_not_keep_an_earlier_success_or_create_an_orphan_load() {
    let mut second = result("result-2", Some("call"));
    second.tool.as_mut().unwrap().arguments = Some(PrivateText::new(r#"{"skill":"beta"}"#));
    for status in [ToolStatus::Succeeded, ToolStatus::Failed] {
        second.tool.as_mut().unwrap().status = status;
        let events = [
            invocation("call-1", Some("call"), "alpha"),
            result("result-1", Some("call")),
            second.clone(),
        ];
        assert!(loaded(&events).is_empty());
    }
}

#[test]
fn unique_interleaved_call_ids_still_resolve_their_own_arguments() {
    let events = [
        invocation("call-1", Some("a"), "alpha"),
        invocation("call-2", Some("b"), "beta"),
        result("result-2", Some("b")),
        result("result-1", Some("a")),
    ];
    let loaded = loaded(&events);
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].skill_id.as_str(), "alpha");
    assert_eq!(loaded[0].event_id.as_ref().unwrap().as_str(), "call-1");
    assert_eq!(loaded[1].skill_id.as_str(), "beta");
    assert_eq!(loaded[1].event_id.as_ref().unwrap().as_str(), "call-2");
}

#[test]
fn exact_event_redelivery_is_deduplicated_before_association() {
    let call = invocation("call-1", Some("a"), "alpha");
    let reply = result("result-1", Some("a"));
    let events = [call.clone(), call, reply.clone(), reply];
    assert_eq!(associate_tool_events(&events, 200).len(), 1);
    assert_eq!(loaded(&events).len(), 1);
}

#[test]
fn no_id_matching_is_sequential_not_last_writer_wins() {
    let sequential = [
        invocation("call-1", None, "alpha"),
        result("result-1", None),
        invocation("call-2", None, "beta"),
        result("result-2", None),
    ];
    let records = loaded(&sequential);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].skill_id.as_str(), "alpha");
    assert_eq!(records[1].skill_id.as_str(), "beta");
    let overlapping = [
        sequential[0].clone(),
        sequential[2].clone(),
        sequential[1].clone(),
        sequential[3].clone(),
    ];
    assert!(loaded(&overlapping).is_empty());
}

#[test]
fn identical_call_ids_remain_independent_across_agent_and_branch_scopes() {
    for by_agent in [false, true] {
        let mut first = invocation("call-1", Some("shared"), "alpha");
        let mut second = invocation("call-2", Some("shared"), "beta");
        let mut first_result = result("result-1", Some("shared"));
        let mut second_result = result("result-2", Some("shared"));
        if by_agent {
            first.agent_id = Some(AgentId::new("agent-a").unwrap());
            second.agent_id = Some(AgentId::new("agent-b").unwrap());
        } else {
            first.branch_id = Some(BranchId::new("branch-a").unwrap());
            second.branch_id = Some(BranchId::new("branch-b").unwrap());
        }
        first_result.agent_id = first.agent_id.clone();
        first_result.branch_id = first.branch_id.clone();
        second_result.agent_id = second.agent_id.clone();
        second_result.branch_id = second.branch_id.clone();
        assert_eq!(
            loaded(&[first, second, second_result, first_result]).len(),
            2
        );
    }
}

#[test]
fn ambiguity_does_not_poison_an_unrelated_identified_call() {
    let events = [
        invocation("bad-1", Some("duplicate"), "alpha"),
        invocation("good", Some("unique"), "gamma"),
        invocation("bad-2", Some("duplicate"), "beta"),
        result("bad-result", Some("duplicate")),
        result("good-result", Some("unique")),
    ];
    let records = loaded(&events);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].skill_id.as_str(), "gamma");
}

#[test]
fn inline_result_errors_receive_the_same_checks_as_separate_results() {
    let mut event = invocation("inline", Some("call"), "alpha");
    let tool = event.tool.as_mut().unwrap();
    tool.status = ToolStatus::Succeeded;
    tool.result = Some(PrivateText::new("error: skill failed to load"));
    assert!(loaded(std::slice::from_ref(&event)).is_empty());
    let joined = associate_tool_events(std::slice::from_ref(&event), 200);
    assert!(!joined[0].error_lines.is_empty());
    assert!(joined[0].result_summary.is_some());
    event.tool.as_mut().unwrap().result = Some(PrivateText::new("Loaded successfully"));
    assert_eq!(loaded(&[event]).len(), 1);
}

#[test]
fn inline_no_id_calls_are_complete_pairs_not_overlapping_attempts() {
    let mut first = invocation("inline-1", None, "alpha");
    let mut second = invocation("inline-2", None, "beta");
    for event in [&mut first, &mut second] {
        let tool = event.tool.as_mut().unwrap();
        tool.status = ToolStatus::Succeeded;
        tool.result = Some(PrivateText::new("Loaded successfully"));
    }
    let records = loaded(&[first, second]);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].skill_id.as_str(), "alpha");
    assert_eq!(records[1].skill_id.as_str(), "beta");
}

#[test]
fn no_id_ambiguity_is_scoped_to_its_turn() {
    let mut next = invocation("next-turn", None, "gamma");
    let mut reply = result("next-result", None);
    next.turn_id = Some(TurnId::new("turn-2").unwrap());
    reply.turn_id = next.turn_id.clone();
    let records = loaded(&[
        invocation("bad-1", None, "alpha"),
        invocation("bad-2", None, "beta"),
        result("bad-result", None),
        next,
        reply,
    ]);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].skill_id.as_str(), "gamma");
}

fn boundary(kind: EventKind, role: Role) -> NormalizedEvent {
    let mut event = invocation("boundary", None, "unused");
    event.kind = kind;
    event.role = role;
    event.turn_id = None;
    event.tool = None;
    event.text = PrivateText::new("Work on the next request.");
    event
}

#[test]
fn name_fallback_cannot_cross_real_boundaries_without_fresh_turn_ids() {
    for (kind, role) in [
        (EventKind::Message, Role::User),
        (EventKind::TurnBoundary, Role::System),
        (EventKind::TaskBoundary, Role::System),
        (EventKind::Resume, Role::System),
        (EventKind::SessionEnd, Role::System),
    ] {
        for missing_turn in [true, false] {
            let mut call = invocation("call", None, "alpha");
            let mut reply = result("receipt", None);
            if missing_turn {
                call.turn_id = None;
                reply.turn_id = None;
            }
            let events = [call, boundary(kind, role), reply];
            let calls = associate_tool_events(&events, 200);
            assert_eq!(calls.len(), 2, "{kind:?}, missing_turn={missing_turn}");
            assert_eq!(calls[0].status, ToolStatus::Attempted);
            assert!(calls[0].result_event_id.is_none());
            assert!(
                loaded(&events).is_empty(),
                "a receipt cannot borrow old arguments"
            );
        }
    }
}

#[test]
fn name_fallback_keeps_same_turn_pairs_across_non_user_context() {
    for role in [Role::Assistant, Role::System, Role::Tool] {
        let mut call = invocation("call", None, "alpha");
        let mut reply = result("receipt", None);
        call.turn_id = None;
        reply.turn_id = None;
        let events = [call, boundary(EventKind::Message, role), reply];
        let records = loaded(&events);
        assert_eq!(records.len(), 1, "{role:?}");
        assert_eq!(records[0].skill_id.as_str(), "alpha");
        assert_eq!(records[0].event_id.as_ref().unwrap().as_str(), "call");
    }
}

#[test]
fn name_ambiguity_retires_at_a_real_turn_boundary_without_turn_ids() {
    let mut events = [
        invocation("old-alpha", None, "alpha"),
        invocation("old-beta", None, "beta"),
        result("old-receipt", None),
        boundary(EventKind::Message, Role::User),
        invocation("fresh-gamma", None, "gamma"),
        result("fresh-receipt", None),
    ];
    for event in &mut events {
        event.turn_id = None;
    }
    let records = loaded(&events);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].skill_id.as_str(), "gamma");
    assert_eq!(
        records[0].event_id.as_ref().unwrap().as_str(),
        "fresh-gamma"
    );
}

#[test]
fn another_agent_or_branch_boundary_does_not_retire_this_turns_name_pairs() {
    for by_agent in [false, true] {
        let mut events = [
            invocation("call", None, "alpha"),
            boundary(EventKind::Message, Role::User),
            result("receipt", None),
        ];
        for (index, event) in events.iter_mut().enumerate() {
            event.turn_id = None;
            let scope = if index == 1 { "other" } else { "owner" };
            if by_agent {
                event.agent_id = Some(AgentId::new(scope).unwrap());
            } else {
                event.branch_id = Some(BranchId::new(scope).unwrap());
            }
        }
        assert_eq!(loaded(&events).len(), 1);
    }
}

#[test]
fn exact_call_ids_keep_late_completions_and_collision_detection_across_turns() {
    for (kind, role) in [
        (EventKind::Message, Role::User),
        (EventKind::TurnBoundary, Role::System),
        (EventKind::TaskBoundary, Role::System),
        (EventKind::Resume, Role::System),
        (EventKind::SessionEnd, Role::System),
    ] {
        let mut call = invocation("call", Some("exact-call"), "alpha");
        let mut reply = result("receipt", Some("exact-call"));
        call.turn_id = None;
        reply.turn_id = None;
        let mut events = vec![call, boundary(kind, role), reply];
        let records = loaded(&events);
        assert_eq!(records.len(), 1, "{kind:?}");
        assert_eq!(records[0].skill_id.as_str(), "alpha");
        let calls = associate_tool_events(&events, 200);
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].result_event_id.as_ref().unwrap().as_str(),
            "receipt"
        );

        events.insert(2, invocation("reused", Some("exact-call"), "beta"));
        assert!(loaded(&events).is_empty(), "{kind:?} cannot reset call IDs");
    }
}

fn combined(event: &str, call: Option<&str>, skill: &str) -> NormalizedEvent {
    let mut event = invocation(event, call, skill);
    event.kind = EventKind::Message;
    let tool = event.tool.as_mut().unwrap();
    tool.status = ToolStatus::Succeeded;
    tool.result = Some(PrivateText::new("Loaded successfully"));
    event
}

#[test]
fn user_system_and_lifecycle_payloads_are_not_tool_execution_evidence() {
    for role in [Role::User, Role::System, Role::Assistant, Role::Tool] {
        for kind in [
            EventKind::Message,
            EventKind::ToolInvocation,
            EventKind::ToolResult,
            EventKind::TurnBoundary,
            EventKind::TaskBoundary,
            EventKind::Compaction,
            EventKind::Resume,
            EventKind::SessionEnd,
        ] {
            let accepted = matches!(
                (kind, role),
                (EventKind::ToolInvocation | EventKind::Message, Role::Assistant | Role::Tool)
                    | (EventKind::ToolResult, Role::Tool)
            );
            let mut event = combined("payload", Some("call"), "alpha");
            event.kind = kind;
            event.role = role;
            let events = [event];
            assert_eq!(
                associate_tool_events(&events, 200).len(),
                usize::from(accepted),
                "{role:?}/{kind:?}"
            );
            assert_eq!(loaded(&events).len(), usize::from(accepted));
        }
    }
}

#[test]
fn wrong_role_receipts_cannot_complete_or_consume_an_actual_invocation() {
    for role in [Role::User, Role::System, Role::Assistant] {
        let mut alleged = result("not-a-receipt", Some("call"));
        alleged.role = role;
        // Even self-contained skill arguments cannot elevate the wrong role.
        alleged.tool.as_mut().unwrap().arguments =
            Some(PrivateText::new(r#"{"skill":"beta"}"#));
        let mut events = vec![invocation("invoke", Some("call"), "alpha"), alleged];
        assert!(loaded(&events).is_empty());
        let pending = associate_tool_events(&events, 200);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].status, ToolStatus::Attempted);
        assert!(pending[0].result_event_id.is_none());

        events.push(result("actual-receipt", Some("call")));
        let records = loaded(&events);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].skill_id.as_str(), "alpha");
    }
}

#[test]
fn legacy_messages_need_both_tool_halves_and_keep_sequential_successes() {
    for role in [Role::Assistant, Role::Tool] {
        for missing_arguments in [false, true] {
            let mut event = combined("incomplete", Some("call"), "alpha");
            event.role = role;
            let tool = event.tool.as_mut().unwrap();
            // A direct tool name would otherwise resolve without arguments.
            tool.name = PrivateText::new("alpha");
            if missing_arguments {
                tool.arguments = None;
            } else {
                tool.result = None;
            }
            assert!(associate_tool_events(std::slice::from_ref(&event), 200).is_empty());
            assert!(loaded(&[event]).is_empty());
        }
        for identified in [false, true] {
            let mut first = combined("first", identified.then_some("one"), "alpha");
            let mut second = combined("second", identified.then_some("two"), "beta");
            first.role = role;
            second.role = role;
            let events = [first.clone(), first, second];
            let records = loaded(&events);
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].skill_id.as_str(), "alpha");
            assert_eq!(records[1].skill_id.as_str(), "beta");
        }
    }
}

#[test]
fn legacy_completed_messages_share_collision_checks_with_dedicated_calls() {
    for first_is_message in [false, true] {
        for second_is_message in [false, true] {
            let mut first = combined("first", Some("reused"), "alpha");
            let mut second = combined("second", Some("reused"), "beta");
            if !first_is_message {
                first.kind = EventKind::ToolInvocation;
            }
            if !second_is_message {
                second.kind = EventKind::ToolInvocation;
            }
            let events = [first, second];
            assert!(loaded(&events).is_empty());
            assert!(
                associate_tool_events(&events, 200)
                    .iter()
                    .all(|call| call.status == ToolStatus::Unknown)
            );
        }
    }

    // A combined receipt cannot evade an overlapping pending call by changing
    // record kind. A duplicate result cannot re-confirm a completed message.
    for id in [None, Some("reused")] {
        let events = [
            invocation("pending", id, "alpha"),
            combined("combined", id, "beta"),
            result("receipt", id),
        ];
        assert!(loaded(&events).is_empty());
        assert!(
            loaded(&[
                combined("combined", id, "alpha"),
                result("duplicate", id)
            ])
            .is_empty()
        );
    }
}
