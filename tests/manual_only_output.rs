#![cfg(unix)]

use serde_json::{Value, json};
use skillranker::output::OutputDocument;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::process::Command;

fn explicit_value() -> Value {
    let mut value: Value =
        serde_json::from_str(include_str!("fixtures/output-explicit.v1.json")).unwrap();
    value["skills"][0]["invocation_kind"] = json!("manual-only");
    value["skills"][0]["manual_only"] = json!(true);
    value["skills"][0]["path"] = Value::Null;
    value["skills"][1]["invocation_kind"] = json!("agent");
    value["skills"][1]["manual_only"] = json!(false);
    value
}

#[test]
fn mixed_explicit_output_preserves_user_only_restrictions() {
    let doc = OutputDocument::from_value(explicit_value()).unwrap();
    let hook = doc.render_claude_hook(false).unwrap().unwrap();
    let wire = serde_json::to_value(hook).unwrap();
    let text = wire["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(text.contains("User requested skill: rust-code-review."));
    assert!(text.contains("User requested manual-only skill: rust-test-triage."));
    assert!(text.contains("require user invocation"));
    assert!(text.contains("do not invoke them autonomously or read their files"));
    let table = doc.render_table();
    assert!(table.contains("Required (user invocation only)"));
    assert!(table.contains("rust-code-review"));
    assert!(text.chars().count() <= 1_024);
}

#[test]
fn manual_only_output_cannot_be_relabeled_or_expose_a_load_path() {
    for (field, value) in [
        ("manual_only", json!(false)),
        ("manual_only", json!("true")),
        ("invocation_kind", json!("agent")),
        ("invocation_kind", json!("unknown")),
        ("path", json!(".claude/skills/manual/SKILL.md")),
    ] {
        let mut invalid = explicit_value();
        invalid["skills"][0][field] = value;
        assert!(OutputDocument::from_value(invalid).is_err(), "{field}");
    }
    let mut ranked: Value =
        serde_json::from_str(include_str!("fixtures/output-ranked.v1.json")).unwrap();
    ranked["skills"][0]["invocation_kind"] = json!("manual-only");
    ranked["skills"][0]["manual_only"] = json!(true);
    ranked["skills"][0]["path"] = Value::Null;
    assert!(OutputDocument::from_value(ranked).is_err());
    // Existing v1 artifacts without the new metadata still round-trip.
    let legacy =
        OutputDocument::from_json(include_bytes!("fixtures/output-explicit.v1.json")).unwrap();
    assert!(legacy.render_claude_hook(false).unwrap().is_some());
}

#[test]
fn manual_only_rank_returns_a_restricted_reference_without_provider_work() {
    let root = std::env::temp_dir().join(format!(
        "sr-manual-output-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    for directory in [
        "workspace/.claude/skills/manual",
        "workspace/.claude/skills/automatic",
        "home",
        "config",
    ] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join(directory))
            .unwrap();
    }
    let workspace = root.join("workspace");
    for (name, restriction) in [
        ("manual", "disable-model-invocation: true\n"),
        ("automatic", "user-invocable: false\n"),
    ] {
        fs::write(
            workspace.join(format!(".claude/skills/{name}/SKILL.md")),
            format!("---\ndescription: Review a change\n{restriction}---\nReview the change carefully.\n"),
        )
        .unwrap();
    }
    fs::write(
        workspace.join("context.json"),
        json!({
            "schema_version": 1, "harness": "claude_code", "producer_id": "test",
            "workspace_root": workspace, "session_id": "manual-output-session",
            "agent_id": "agent", "branch_id": "main", "context_epoch": "epoch-0",
            "current_request": {"event_id": "request", "text": "Review the change.",
                "attachments_omitted": false, "essential_attachment_missing": false},
            "events": [], "explicit_skill_references": [], "supplied_loads": []
        })
        .to_string(),
    )
    .unwrap();
    for (name, manual) in [("manual", true), ("automatic", false)] {
        let output = Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("SR_TIMEOUT_MS", "20000")
            .current_dir(&workspace)
            .args([
                "rank",
                "--context",
                "context.json",
                "--require-skill",
                name,
                "--offline",
                "--no-persist",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let doc = OutputDocument::from_json(&output.stdout).unwrap();
        let value = doc.as_value();
        assert_eq!(value["decision"], "explicit");
        assert_eq!(value["skills"][0]["manual_only"], manual);
        assert_eq!(value["skills"][0]["path"].is_null(), manual);
        assert_eq!(
            value["skills"][0]["invocation_kind"],
            if manual { "manual-only" } else { "agent" }
        );
        assert_eq!(value["usage"]["http_attempts"], 0);
        let hook = serde_json::to_value(doc.render_claude_hook(false).unwrap().unwrap()).unwrap();
        let text = hook["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert_eq!(text.contains("require user invocation"), manual);
    }
}
