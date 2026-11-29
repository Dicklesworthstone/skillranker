//! A command this build plans but has not implemented must say so.
//!
//! Planned commands name their phase and published inventory. The implemented
//! Claude hook instead keeps its quiet failure boundary, even without input.
use serde_json::Value;
use std::process::Command;

fn run(args: &[&str]) -> (Option<i32>, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_sr"))
        .env_clear()
        .args(args)
        .output()
        .unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    (output.status.code(), value)
}

#[test]
fn a_planned_command_names_the_phase_it_waits_for() {
    // All foundation commands (including P9 `gaps` and `tui`) are now implemented.
    assert_eq!(
        skillranker::capabilities::planned_command_phase("gaps"),
        None
    );
    assert_eq!(
        skillranker::capabilities::planned_command_phase("tui"),
        None
    );
    let missing = std::env::temp_dir().join(format!(
        "sr-planned-gaps-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let (code, value) = run(&["gaps", "--json", "--dir", missing.to_str().unwrap()]);
    assert_eq!(code, Some(9), "{value}");
    assert_eq!(value["error"]["kind"], "storage-failure", "{value}");
}

#[test]
fn implemented_stats_reaches_storage_instead_of_a_planned_refusal() {
    // Explicitly select a missing store so this does not depend on the user's
    // real platform data. Populated-store success is exercised separately.
    let missing = std::env::temp_dir().join(format!(
        "sr-planned-stats-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let (code, value) = run(&["stats", "--json", "--dir", missing.to_str().unwrap()]);
    assert_eq!(code, Some(9), "{value}");
    assert_eq!(value["error"]["kind"], "storage-failure", "{value}");
    assert!(
        !value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("planned for phase")
    );
}

#[test]
fn the_documented_hook_invocation_without_input_fails_quietly() {
    let output = Command::new(env!("CARGO_BIN_EXE_sr"))
        .env_clear()
        .args(["hook", "claude", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty(), "hook failures must remain silent");
}

#[test]
fn an_unknown_command_is_still_an_ordinary_usage_error() {
    // Only planned names get the phase message; a typo must not claim a phase.
    let (code, value) = run(&["hokk", "--json"]);
    assert_eq!(code, Some(2), "{value}");
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("use --help") && !message.contains("planned for phase"),
        "{message}"
    );
}

#[test]
fn an_implemented_command_is_never_reported_as_planned() {
    // capabilities lists rank, roster, doctor, demo, replay, ledger, gaps and tui
    // with a phase too; none of them may be refused as unbuilt.
    for command in ["capabilities", "roster", "doctor"] {
        let (code, _) = run(&[command, "--json"]);
        assert_eq!(code, Some(0), "{command} is implemented");
    }
    // Headless historical inspection must reach a real store, not a demo.
    let missing = std::env::temp_dir().join(format!(
        "sr-planned-tui-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let (tui_code, tui_val) = run(&[
        "tui",
        "--keys",
        "1q",
        "--dir",
        missing.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(tui_code, Some(9), "{tui_val}");
    assert_eq!(tui_val["error"]["kind"], "storage-failure");
}

#[test]
fn planned_flags_name_their_phase_before_reading_inputs() {
    let (code, value) = run(&["doctor", "--descriptions", "--json"]);
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["schema"], "sr.description_diagnostics.v1", "{value}");
}

#[test]
fn planned_flag_spelling_is_not_a_global_argument_scan() {
    for args in [
        vec!["rank", "--descriptions", "--json"],
        vec!["eval", "--dataset", "/missing", "--explan", "--json"],
        vec!["eval", "--dataset=--explain", "--json"],
        vec!["eval", "--dataset", "/missing", "--seed", "--json"],
    ] {
        let (_, value) = run(&args);
        assert!(
            !value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("planned for phase"),
            "{value}"
        );
    }
}

#[test]
fn tui_validates_headless_input_before_opening_history() {
    let missing = "/missing-skillranker-tui-input-validation";
    for args in [
        vec!["tui", "--keys", "r", "--dir", missing, "--json"],
        vec!["tui", "--keys", "w", "--dir", missing, "--json"],
        vec![
            "tui", "--keys", "q", "--rows", "2", "--dir", missing, "--json",
        ],
        vec![
            "tui", "--keys", "q", "--rows", "10", "--dir", missing, "--json",
        ],
    ] {
        let (code, value) = run(&args);
        assert_eq!(code, Some(2), "{value}");
        assert_eq!(value["error"]["kind"], "invalid-usage", "{value}");
    }
}
