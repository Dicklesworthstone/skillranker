//! Native load evidence and recommendation adoption have different proof needs.
//! These cases exercise boundaries and parallel completion order without I/O.

use skillranker::context::tool::{NativeInvocationWindow, native_invocation_windows};
use skillranker::context::{
    ActiveBranch, EventKind, NormalizedEvent, PrivateText, Role, ToolEvent, ToolStatus,
};
use skillranker::identity::{ContextEpoch, EventId, ToolCallId};
use std::collections::BTreeMap;

fn event(id: &str, role: Role, kind: EventKind, time: Option<i64>) -> NormalizedEvent {
    NormalizedEvent {
        event_id: Some(EventId::new(id).unwrap()),
        parent_id: None,
        turn_id: None,
        agent_id: None,
        branch_id: None,
        role,
        kind,
        timestamp_unix_ms: time,
        text: PrivateText::new(""),
        tool: None,
    }
}

fn user(id: &str, time: Option<i64>) -> NormalizedEvent {
    event(id, Role::User, EventKind::Message, time)
}

fn invocation(id: &str, time: Option<i64>) -> NormalizedEvent {
    let mut event = event(id, Role::Assistant, EventKind::ToolInvocation, time);
    event.tool = Some(ToolEvent {
        call_id: Some(ToolCallId::new(id).unwrap()),
        name: PrivateText::new("Skill"),
        status: ToolStatus::Attempted,
        arguments: Some(PrivateText::new(r#"{"skill":"review"}"#)),
        result: None,
    });
    event
}

fn result(id: &str, call: &str, time: Option<i64>) -> NormalizedEvent {
    let mut event = event(id, Role::Tool, EventKind::ToolResult, time);
    event.tool = Some(ToolEvent {
        call_id: Some(ToolCallId::new(call).unwrap()),
        name: PrivateText::new("Skill"),
        status: ToolStatus::Succeeded,
        arguments: None,
        result: Some(PrivateText::new("Loaded")),
    });
    event
}

fn windows(events: &[NormalizedEvent]) -> BTreeMap<EventId, NativeInvocationWindow> {
    let branch = ActiveBranch {
        branch_id: None,
        leaf_event_id: events.last().and_then(|event| event.event_id.clone()),
        events: events.to_vec(),
        current_epoch: ContextEpoch::new("epoch-0").unwrap(),
        compaction_count: 0,
        task_boundary_count: 0,
        ancestor_chain_truncated: false,
    };
    native_invocation_windows(events, &branch, 1_000)
}

fn window(after: u64, invoked_at: u64, confirmed_at: Option<u64>) -> NativeInvocationWindow {
    NativeInvocationWindow {
        after_unix_ms: after,
        invoked_at_unix_ms: invoked_at,
        confirmed_at_unix_ms: confirmed_at,
    }
}

fn id(value: &str) -> EventId {
    EventId::new(value).unwrap()
}

#[test]
fn completed_load_retains_its_original_user_interval_after_a_later_prompt() {
    let events = [
        user("u1", Some(100)),
        invocation("call", Some(200)),
        result("result", "call", Some(300)),
        user("u2", Some(400)),
    ];
    assert_eq!(
        windows(&events).get(&id("call")),
        Some(&window(100, 200, Some(300)))
    );
}

#[test]
fn injected_context_does_not_open_a_user_attribution_window() {
    let events = [
        user("u1", Some(100)),
        event("injected", Role::System, EventKind::Message, Some(150)),
        invocation("call", Some(200)),
        result("result", "call", Some(300)),
    ];
    assert_eq!(
        windows(&events).get(&id("call")),
        Some(&window(100, 200, Some(300)))
    );
}

#[test]
fn invalid_boundary_closes_old_credit_and_a_later_known_turn_can_recover() {
    for timestamp in [None, Some(-1), Some(1_001)] {
        let events = [
            user("u1", Some(100)),
            user("unknown", timestamp),
            invocation("unproven", Some(200)),
            result("unproven-result", "unproven", Some(250)),
            user("u2", Some(300)),
            invocation("proven", Some(400)),
            result("proven-result", "proven", Some(500)),
        ];
        let actual = windows(&events);
        assert!(!actual.contains_key(&id("unproven")));
        assert_eq!(
            actual.get(&id("proven")),
            Some(&window(300, 400, Some(500)))
        );
    }
}

#[test]
fn a_regressing_boundary_clock_cannot_reopen_the_previous_window() {
    let events = [
        user("u1", Some(200)),
        user("regressed", Some(100)),
        invocation("unproven", Some(300)),
        user("u2", Some(400)),
        invocation("proven", Some(500)),
    ];
    let actual = windows(&events);
    assert!(!actual.contains_key(&id("unproven")));
    assert_eq!(actual.get(&id("proven")), Some(&window(400, 500, None)));
}

#[test]
fn confirmation_cannot_cross_a_user_task_or_resume_boundary() {
    for boundary in [
        user("boundary", Some(300)),
        event("boundary", Role::System, EventKind::TurnBoundary, Some(300)),
        event("boundary", Role::System, EventKind::TaskBoundary, Some(300)),
        event("boundary", Role::System, EventKind::Resume, Some(300)),
    ] {
        let events = [
            user("u1", Some(100)),
            invocation("call", Some(200)),
            boundary,
            result("result", "call", Some(400)),
        ];
        assert!(!windows(&events).contains_key(&id("call")));
    }
}

#[test]
fn an_operational_turn_reopens_attribution_without_crediting_an_older_call() {
    let events = [
        user("u1", Some(100)),
        invocation("old", Some(200)),
        event("ended", Role::System, EventKind::SessionEnd, Some(250)),
        event("turn", Role::System, EventKind::TurnBoundary, Some(300)),
        result("old-result", "old", Some(350)),
        invocation("new", Some(400)),
        result("new-result", "new", Some(500)),
    ];
    let actual = windows(&events);
    assert!(!actual.contains_key(&id("old")));
    assert_eq!(actual.get(&id("new")), Some(&window(300, 400, Some(500))));
}

#[test]
fn compaction_opens_a_new_window_without_reusing_a_pre_compaction_call() {
    let events = [
        user("u1", Some(100)),
        invocation("old", Some(200)),
        event("compact", Role::System, EventKind::Compaction, Some(300)),
        result("orphan", "old", Some(350)),
        invocation("new", Some(400)),
        result("new-result", "new", Some(500)),
    ];
    let actual = windows(&events);
    assert!(!actual.contains_key(&id("orphan")));
    assert_eq!(actual.get(&id("new")), Some(&window(300, 400, Some(500))));
}

#[test]
fn session_end_closes_pending_credit_and_compaction_does_not_restart_it() {
    for end_time in [None, Some(300)] {
        let events = [
            user("u1", Some(100)),
            invocation("call", Some(200)),
            event("end", Role::System, EventKind::SessionEnd, end_time),
            result("late", "call", Some(350)),
            event("compact", Role::System, EventKind::Compaction, Some(400)),
            invocation("after-end", Some(450)),
            user("u2", Some(500)),
            invocation("reopened", Some(600)),
            result("reopened-result", "reopened", Some(700)),
        ];
        let actual = windows(&events);
        assert!(!actual.contains_key(&id("call")));
        assert!(!actual.contains_key(&id("after-end")));
        assert_eq!(
            actual.get(&id("reopened")),
            Some(&window(500, 600, Some(700)))
        );
    }
}

#[test]
fn completed_load_before_session_end_keeps_its_proven_window() {
    let events = [
        user("u1", Some(100)),
        invocation("call", Some(200)),
        result("result", "call", Some(250)),
        event("end", Role::System, EventKind::SessionEnd, Some(300)),
    ];
    assert_eq!(
        windows(&events).get(&id("call")),
        Some(&window(100, 200, Some(250)))
    );
}

#[test]
fn parallel_result_projection_need_not_be_globally_timestamp_sorted() {
    let events = [
        user("u1", Some(100)),
        invocation("a", Some(200)),
        result("a-result", "a", Some(400)),
        invocation("b", Some(300)),
        result("b-result", "b", Some(450)),
    ];
    let actual = windows(&events);
    assert_eq!(actual.get(&id("a")), Some(&window(100, 200, Some(400))));
    assert_eq!(actual.get(&id("b")), Some(&window(100, 300, Some(450))));
}

#[test]
fn same_timestamp_call_and_result_can_use_proven_branch_order() {
    let events = [
        user("u1", Some(100)),
        invocation("call", Some(200)),
        result("result", "call", Some(200)),
    ];
    assert_eq!(
        windows(&events).get(&id("call")),
        Some(&window(100, 200, Some(200)))
    );
}

#[test]
fn missing_or_contradictory_confirmation_time_withholds_attribution() {
    for result_time in [None, Some(-1), Some(150), Some(1_001)] {
        let events = [
            user("u1", Some(100)),
            invocation("call", Some(200)),
            result("result", "call", result_time),
        ];
        assert!(!windows(&events).contains_key(&id("call")));
    }
}

#[test]
fn a_projected_completion_cannot_cross_the_next_prompt_in_source_time() {
    let events = [
        user("u1", Some(100)),
        invocation("call", Some(200)),
        result("result", "call", Some(400)),
        user("u2", Some(350)),
    ];
    assert!(!windows(&events).contains_key(&id("call")));
}

#[test]
fn a_tail_without_its_opening_user_or_task_boundary_cannot_receive_credit() {
    let events = [
        invocation("call", Some(200)),
        result("result", "call", Some(300)),
    ];
    assert!(windows(&events).is_empty());
}

#[test]
fn an_orphan_result_does_not_create_an_invocation_timestamp() {
    let events = [
        user("u1", Some(100)),
        result("result", "missing", Some(300)),
    ];
    assert!(windows(&events).is_empty());
}

#[test]
fn a_combined_completed_record_needs_separate_completion_proof_for_adoption() {
    let mut completed = invocation("call", Some(200));
    let tool = completed.tool.as_mut().unwrap();
    tool.status = ToolStatus::Succeeded;
    tool.result = Some(PrivateText::new("Loaded"));
    let events = [user("u1", Some(100)), completed, user("u2", Some(300))];
    assert!(windows(&events).is_empty());
}
