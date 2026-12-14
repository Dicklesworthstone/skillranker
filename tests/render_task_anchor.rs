//! A continuation must reach Jev with its actual task, including under minimal
//! disclosure and after optional message/byte windowing. No provider is called.

use skillranker::context::{
    CurrentRequest, EventKind, NormalizedContext, NormalizedEvent, PrivateText, RenderContextError,
    RenderContextOptions, Role, ToolEvent, ToolStatus, render_context_and_receipt,
};
use skillranker::identity::{EventId, HarnessId, SessionId};
use skillranker::output::ContextQuality;
use skillranker::privacy::{ContextProfile, SourceCategory};

const OBJECTIVE: &str = "Repair the Rust parser so nested lists preserve their structure.";

fn event(id: &str, role: Role, text: &str) -> NormalizedEvent {
    NormalizedEvent {
        event_id: Some(EventId::new(id).unwrap()),
        parent_id: None,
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

fn context(events: Vec<NormalizedEvent>, request: &str) -> NormalizedContext {
    NormalizedContext {
        schema_version: 1,
        harness: HarnessId::new("claude_code").unwrap(),
        producer_id: None,
        workspace_root: PrivateText::new("/synthetic-workspace"),
        session_id: Some(SessionId::new("task-anchor-session").unwrap()),
        agent_id: None,
        branch_id: None,
        context_epoch: None,
        current_request: CurrentRequest {
            event_id: Some(EventId::new("current").unwrap()),
            text: PrivateText::new(request),
            attachments_omitted: false,
            essential_attachment_missing: false,
        },
        events,
        explicit_skill_references: Vec::new(),
        supplied_loads: Vec::new(),
    }
}

fn long_conversation() -> NormalizedContext {
    let mut events = vec![event("task", Role::User, OBJECTIVE)];
    for index in 0..18 {
        events.push(event(
            &format!("progress-{index}"),
            Role::Assistant,
            &format!("Checked parser component {index}."),
        ));
    }
    events.push(event("prior-continuation", Role::User, "go ahead"));
    events.push(event("current", Role::User, "continue"));
    context(events, "continue")
}

#[test]
fn both_profiles_preserve_an_anchor_older_than_the_message_window() {
    let input = long_conversation();
    for profile in [ContextProfile::Standard, ContextProfile::Minimal] {
        let options = RenderContextOptions {
            context_profile: profile,
            ..Default::default()
        };
        let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
        assert_eq!(payload.latest_user_request, "continue");
        assert_eq!(payload.task_anchor.as_deref(), Some(OBJECTIVE));
        assert!(payload.recent_messages.len() < options.max_messages);
        assert!(
            payload
                .recent_messages
                .iter()
                .all(|message| message.text.as_deref() != Some(OBJECTIVE)),
            "the anchored event appears once, outside optional history"
        );
        if profile == ContextProfile::Minimal {
            assert!(payload.recent_messages.is_empty());
            assert_eq!(
                receipt
                    .category(SourceCategory::MessageHistory)
                    .unwrap()
                    .included_count,
                1
            );
        }
        receipt.verify_against_payload(&payload).unwrap();
    }
}

#[test]
fn source_event_identity_not_equal_prose_controls_anchor_deduplication() {
    let input = context(
        vec![
            event("first-task", Role::User, OBJECTIVE),
            event("second-task", Role::User, OBJECTIVE),
            event("current", Role::User, "continue"),
        ],
        "continue",
    );
    let (payload, receipt) =
        render_context_and_receipt(&input, &RenderContextOptions::default()).unwrap();
    assert_eq!(payload.task_anchor.as_deref(), Some(OBJECTIVE));
    assert_eq!(payload.recent_messages.len(), 1);
    assert_eq!(payload.recent_messages[0].text.as_deref(), Some(OBJECTIVE));
    assert_eq!(
        receipt
            .category(SourceCategory::MessageHistory)
            .unwrap()
            .included_count,
        2
    );
    receipt.verify_against_payload(&payload).unwrap();
}

#[test]
fn anchors_use_the_selected_lineage_and_do_not_cross_task_boundaries() {
    let root = event("task", Role::User, OBJECTIVE);
    let mut sibling = event(
        "sibling",
        Role::User,
        "A private sibling task must stay local.",
    );
    sibling.parent_id = root.event_id.clone();
    let mut current = event("current", Role::User, "continue");
    current.parent_id = root.event_id.clone();
    let input = context(vec![root.clone(), sibling, current.clone()], "continue");
    let options = RenderContextOptions {
        context_profile: ContextProfile::Minimal,
        ..Default::default()
    };
    let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
    assert_eq!(payload.task_anchor.as_deref(), Some(OBJECTIVE));
    assert!(
        !String::from_utf8(payload.to_json_bytes().unwrap())
            .unwrap()
            .contains("private sibling")
    );
    receipt.verify_against_payload(&payload).unwrap();

    let mut boundary = event("boundary", Role::System, "");
    boundary.parent_id = root.event_id.clone();
    boundary.kind = EventKind::TaskBoundary;
    current.parent_id = boundary.event_id.clone();
    let ended = context(vec![root, boundary, current], "continue");
    assert!(matches!(
        render_context_and_receipt(&ended, &options),
        Err(RenderContextError::UnsupportedContext(_))
    ));
    assert!(matches!(
        render_context_and_receipt(&context(Vec::new(), "continue"), &options),
        Err(RenderContextError::UnsupportedContext(_))
    ));
}

#[test]
fn essential_anchor_uses_the_shared_scalar_budget_without_truncation() {
    let objective = "修復 🦀 parser nested lists.".repeat(4);
    let input = context(vec![event("task", Role::User, &objective)], "continue");
    let exact_budget = objective.chars().count() + "continue".chars().count();
    let options = RenderContextOptions {
        max_total_scalars: exact_budget,
        max_messages: 1,
        ..Default::default()
    };
    let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
    assert_eq!(payload.task_anchor.as_deref(), Some(objective.as_str()));
    assert_eq!(payload.total_message_scalars(), exact_budget);
    assert!(payload.recent_messages.is_empty());
    receipt.verify_against_payload(&payload).unwrap();

    let too_small = RenderContextOptions {
        max_total_scalars: exact_budget - 1,
        ..options
    };
    assert!(matches!(
        render_context_and_receipt(&input, &too_small),
        Err(RenderContextError::UnsupportedContext(_))
    ));
}

#[test]
fn anchors_are_redacted_before_budgeting_and_report_actual_redaction_counts() {
    let secret = format!("ghp_{}", "a".repeat(36));
    let objective = format!("Repair the parser. Example credential: {secret}");
    let input = context(vec![event("task", Role::User, &objective)], "continue");
    let options = RenderContextOptions {
        context_profile: ContextProfile::Minimal,
        max_total_scalars: 70,
        ..Default::default()
    };
    assert!(objective.chars().count() + "continue".len() > options.max_total_scalars);
    let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
    let anchor = payload.task_anchor.as_deref().unwrap();
    assert!(anchor.contains("[REDACTED]"));
    assert!(!anchor.contains(&secret));
    assert_eq!(
        receipt
            .category(SourceCategory::MessageHistory)
            .unwrap()
            .redaction_count,
        1
    );
    assert!(payload.total_message_scalars() <= options.max_total_scalars);
    receipt.verify_against_payload(&payload).unwrap();
}

fn result_event(output: Option<&str>) -> NormalizedEvent {
    let mut tool = event("result", Role::Tool, "");
    tool.kind = EventKind::ToolResult;
    tool.tool = Some(ToolEvent {
        call_id: None,
        name: PrivateText::new("Bash"),
        status: ToolStatus::Failed,
        arguments: None,
        result: output.map(PrivateText::new),
    });
    tool
}

#[test]
fn a_continuation_cannot_hide_its_anchors_essential_tool_dependency() {
    let tool = result_event(Some("error: parser failed"));
    let input = context(
        vec![tool, event("task", Role::User, "Explain the tool output.")],
        "continue",
    );
    let options = RenderContextOptions {
        context_profile: ContextProfile::Minimal,
        ..Default::default()
    };
    let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
    assert_eq!(payload.context_quality, ContextQuality::Insufficient);
    assert!(payload.recent_messages.is_empty());
    receipt.verify_against_payload(&payload).unwrap();
}

#[test]
fn essential_result_keeps_its_place_and_budget_even_before_a_long_continuation() {
    let task = "Explain the tool output.";
    let result = "error: parser failed 🦀";
    let mut events = vec![
        event("earlier", Role::Assistant, "Earlier."),
        result_event(Some(result)),
        event("task", Role::User, task),
    ];
    for index in 0..18 {
        events.push(event(
            &format!("progress-{index}"),
            Role::Assistant,
            "Progress.",
        ));
    }
    events.push(event("other", Role::Tool, "Newer, unrelated output."));
    let input = context(events, "continue");
    let budget = "continue".len() + task.len() + "Bashfailed".len() + result.chars().count();
    let options = RenderContextOptions {
        max_total_scalars: budget,
        max_messages: 2,
        ..Default::default()
    };
    let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
    assert_eq!(payload.context_quality, ContextQuality::Partial);
    assert_eq!(payload.total_message_scalars(), budget);
    assert_eq!(payload.recent_messages.len(), 1);
    assert_eq!(payload.recent_messages[0].summary.as_deref(), Some(result));
    let tools = receipt.category(SourceCategory::ToolEvents).unwrap();
    assert_eq!((tools.included_count, tools.omitted_count), (1, 1));
    receipt.verify_against_payload(&payload).unwrap();

    let roomy = RenderContextOptions {
        max_messages: 3,
        ..Default::default()
    };
    let (payload, _) = render_context_and_receipt(&input, &roomy).unwrap();
    assert_eq!(payload.recent_messages[0].summary.as_deref(), Some(result));
    assert_eq!(
        payload.recent_messages[1].text.as_deref(),
        Some("Newer, unrelated output.")
    );

    for too_small in [
        RenderContextOptions {
            max_total_scalars: budget - 1,
            ..options.clone()
        },
        RenderContextOptions {
            max_messages: 1,
            ..options.clone()
        },
        RenderContextOptions {
            tool_excerpt_chars: 0,
            ..options.clone()
        },
    ] {
        let (payload, receipt) = render_context_and_receipt(&input, &too_small).unwrap();
        assert!(payload.is_unsupported_context());
        receipt.verify_against_payload(&payload).unwrap();
        assert!(matches!(
            render_context_and_receipt(
                &input,
                &RenderContextOptions {
                    fail_on_unsupported_context: true,
                    ..too_small
                }
            ),
            Err(RenderContextError::UnsupportedContext(_))
        ));
    }
}

#[test]
fn inline_calls_share_tool_privacy_receipts_and_retrieval_even_on_assistant_messages() {
    use skillranker::context::render::retrieval_error_context;

    for role in [Role::Assistant, Role::Tool] {
        let mut call = result_event(Some("error: parser failed"));
        call.kind = EventKind::Message;
        call.role = role;
        call.text = PrivateText::new("raw-private-copy");
        call.tool.as_mut().unwrap().arguments = Some(PrivateText::new(
            r#"{"command":"cargo test","opaque":"private-input"}"#,
        ));
        let input = context(
            vec![
                call,
                event("anchor", Role::User, "Fix the error above."),
                event("progress", Role::Assistant, "Reviewing."),
            ],
            "continue",
        );
        let original = input.clone();
        let options = RenderContextOptions {
            max_messages: 2,
            ..Default::default()
        };
        let (payload, receipt) = render_context_and_receipt(&input, &options).unwrap();
        assert!(!payload.is_unsupported_context());
        assert_eq!(payload.recent_messages.len(), 1);
        assert_eq!(payload.recent_messages[0].role, "tool");
        let summary = payload.recent_messages[0].summary.as_deref().unwrap();
        assert!(summary.contains("error: parser failed"));
        assert!(summary.contains("cargo test"));
        assert!(
            !String::from_utf8(payload.to_json_bytes().unwrap())
                .unwrap()
                .contains("private")
        );
        assert_eq!(
            receipt
                .category(SourceCategory::ToolEvents)
                .unwrap()
                .included_count,
            1
        );
        receipt.verify_against_payload(&payload).unwrap();
        assert_eq!(
            retrieval_error_context(&input, &options).unwrap().as_str(),
            "error: parser failed"
        );

        for reduced in [
            RenderContextOptions {
                no_tools: true,
                ..Default::default()
            },
            RenderContextOptions {
                context_profile: ContextProfile::Minimal,
                ..Default::default()
            },
        ] {
            let (payload, receipt) = render_context_and_receipt(&input, &reduced).unwrap();
            assert!(payload.is_unsupported_context());
            let wire = String::from_utf8(payload.to_json_bytes().unwrap()).unwrap();
            for forbidden in ["private", "cargo test", "parser failed"] {
                assert!(!wire.contains(forbidden));
            }
            let category = receipt.category(SourceCategory::ToolEvents).unwrap();
            assert_eq!((category.included_count, category.omitted_count), (0, 1));
            receipt.verify_against_payload(&payload).unwrap();
            assert!(
                retrieval_error_context(&input, &reduced)
                    .unwrap()
                    .as_str()
                    .is_empty()
            );
        }
        assert_eq!(input, original);
    }
}

#[test]
fn buried_diagnostic_is_visible_in_bounded_redacted_tool_evidence() {
    let secret = format!("ghp_{}", "x".repeat(36));
    let log = format!(
        "start\n{}error: nested parser failed {secret}\n{}finished",
        "progress\n".repeat(80),
        "progress\n".repeat(80)
    );
    for source in [result_event(Some(&log)), event("output", Role::Tool, &log)] {
        let input = context(vec![source], "Why did the test fail?");
        let opts = RenderContextOptions::default();
        let (payload, receipt) = render_context_and_receipt(&input, &opts).unwrap();
        let tool = &payload.recent_messages[0];
        let text = tool.summary.as_ref().or(tool.text.as_ref()).unwrap();
        assert!(text.contains("error: nested parser failed"), "{text}");
        assert!(text.contains("[REDACTED]"));
        assert!(!text.contains(&secret));
        assert!(text.chars().count() <= opts.tool_excerpt_chars);
        let category = receipt.category(SourceCategory::ToolEvents).unwrap();
        assert_eq!(category.truncated_count, 1);
        assert_eq!(category.redaction_count, 1);
        receipt.verify_against_payload(&payload).unwrap();
    }
}

#[test]
fn clipping_or_repeating_omission_markers_cannot_manufacture_evidence() {
    let media = "data:image/png;base64,AAAA\ndata:application/pdf;base64,BBBB";
    for source in [
        result_event(Some(media)),
        event("output", Role::Tool, media),
    ] {
        let input = context(vec![source], "Explain the tool output.");
        for tool_excerpt_chars in [6, 200] {
            let options = RenderContextOptions {
                tool_excerpt_chars,
                ..Default::default()
            };
            let (payload, _) = render_context_and_receipt(&input, &options).unwrap();
            assert!(payload.is_unsupported_context());
        }
    }
}

#[test]
fn invocation_metadata_or_an_older_result_cannot_substitute_for_missing_output() {
    for raw in [
        None,
        Some("  "),
        Some("<thinking>private</thinking>"),
        Some("data:image/png;base64,AAAA"),
    ] {
        let mut latest = result_event(raw);
        latest.tool.as_mut().unwrap().arguments =
            Some(PrivateText::new(r#"{"command":"cargo test"}"#));
        let input = context(
            vec![event("old", Role::Tool, "Older success"), latest],
            "Why did the command fail?",
        );
        let (payload, receipt) =
            render_context_and_receipt(&input, &RenderContextOptions::default()).unwrap();
        assert!(payload.is_unsupported_context(), "{raw:?}");
        receipt.verify_against_payload(&payload).unwrap();
    }
    let input = context(
        vec![event("plain", Role::Tool, "error: test failed")],
        "Fix the error above.",
    );
    for opts in [
        RenderContextOptions {
            no_tools: true,
            ..Default::default()
        },
        RenderContextOptions {
            context_profile: ContextProfile::Minimal,
            ..Default::default()
        },
        RenderContextOptions {
            essential_tool_missing: true,
            ..Default::default()
        },
    ] {
        assert!(
            render_context_and_receipt(&input, &opts)
                .unwrap()
                .0
                .is_unsupported_context()
        );
    }
    let (payload, _) =
        render_context_and_receipt(&input, &RenderContextOptions::default()).unwrap();
    assert_eq!(payload.context_quality, ContextQuality::Complete);
    assert_eq!(
        payload.recent_messages[0].text.as_deref(),
        Some("error: test failed")
    );
}

#[test]
fn substantive_requests_do_not_duplicate_the_current_task_or_change_wire_shape() {
    let input = context(Vec::new(), OBJECTIVE);
    let (payload, receipt) =
        render_context_and_receipt(&input, &RenderContextOptions::default()).unwrap();
    assert_eq!(payload.latest_user_request, OBJECTIVE);
    assert!(payload.task_anchor.is_none());
    assert!(payload.to_value().unwrap().get("task_anchor").is_none());
    receipt.verify_against_payload(&payload).unwrap();
}

#[cfg(unix)]
mod cli {
    use super::*;
    use serde_json::Value;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt;
    use std::process::{Command, Output};

    struct Fixture(std::path::PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "sr-task-anchor-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&root)
                .unwrap();
            for directory in ["workspace/.claude/skills/parser", "home", "config"] {
                fs::create_dir_all(root.join(directory)).unwrap();
            }
            fs::write(
                root.join("workspace/.claude/skills/parser/SKILL.md"),
                "---\ndescription: Diagnose and repair Rust parser failures.\n---\nCheck nested syntax and round trips.\n",
            ).unwrap();
            let mut input = long_conversation();
            input.workspace_root = PrivateText::new(root.join("workspace").to_string_lossy());
            fs::write(
                root.join("workspace/context.json"),
                serde_json::to_vec(&input).unwrap(),
            )
            .unwrap();
            Self(root) // Retained for inspection, never touches user state.
        }

        fn preview(&self, profile: &str, extra: &[&str]) -> Output {
            Command::new(env!("CARGO_BIN_EXE_sr"))
                .env_clear()
                .env("HOME", self.0.join("home"))
                .env("XDG_CONFIG_HOME", self.0.join("config"))
                .current_dir(self.0.join("workspace"))
                .args([
                    "rank",
                    "--context",
                    "context.json",
                    "--dry-run",
                    "--json",
                    "--context-profile",
                    profile,
                    "--timeout-ms",
                    "30000",
                ])
                .args(extra)
                .output()
                .unwrap()
        }
    }

    #[test]
    fn real_cli_preserves_the_objective_in_minimal_and_windowed_standard_requests() {
        let fixture = Fixture::new();
        for profile in ["minimal", "standard"] {
            let output = fixture.preview(profile, &[]);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            let preview: Value = serde_json::from_slice(&output.stdout).unwrap();
            let stages = preview["provider_request"]["stages"].as_array().unwrap();
            assert_eq!(stages.len(), 1);
            let request: Value =
                serde_json::from_str(stages[0]["request"].as_str().unwrap()).unwrap();
            assert_eq!(request["state"]["latest_user_request"], "continue");
            assert_eq!(request["state"]["task_anchor"], OBJECTIVE);
            let recent = request["state"]["recent_messages"].as_array().unwrap();
            assert!(recent.len() < 12);
            assert!(recent.iter().all(|message| message["text"] != OBJECTIVE));
            if profile == "minimal" {
                assert!(recent.is_empty());
            }
        }
    }

    #[test]
    fn a_missing_result_cannot_send_a_request_or_record_a_local_abstention() {
        let fixture = Fixture::new();
        let mut input = context(
            vec![result_event(Some("error: parser failed"))],
            "Fix the error above.",
        );
        input.workspace_root = PrivateText::new(fixture.0.join("workspace").to_string_lossy());
        fs::write(
            fixture.0.join("workspace/context.json"),
            serde_json::to_vec(&input).unwrap(),
        )
        .unwrap();
        for (profile, args) in [
            ("standard", &["--no-tools"][..]),
            ("minimal", &["--exclude-skill", "parser"][..]),
        ] {
            let output = fixture.preview(profile, args);
            let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(output.status.code(), Some(7), "{doc}");
            assert_eq!(doc["error"]["kind"], "insufficient-context");
            assert!(doc.get("provider_request").is_none());
        }
        let output = fixture.preview("standard", &[]);
        let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(output.status.success(), "{doc}");
        assert!(
            doc["provider_request"]["stages"][0]["request"]
                .as_str()
                .unwrap()
                .contains("error: parser failed")
        );
    }

    #[test]
    fn real_cli_refuses_a_context_budget_that_cannot_hold_the_essential_task() {
        let fixture = Fixture::new();
        let output = fixture.preview("minimal", &["--budget-chars", "64"]);
        assert_eq!(
            output.status.code(),
            Some(7),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let error: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(error["decision"], "unavailable");
        assert_eq!(error["error"]["kind"], "insufficient-context");
        assert!(error.get("provider_request").is_none());
    }
}
