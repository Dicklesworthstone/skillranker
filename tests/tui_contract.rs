#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Historical inspection requires explicit evidence and explicit headless keys.
//! No test here claims an interactive terminal driver or terminal restoration.
//!
//! Satisfies the available headless portion of contract boundary
//! p9_frankentui mapped in tests/contract_matrix.toml.

use skillranker::experiments::{
    ExperimentError, MIN_WATCH_INTERVAL_MS, TuiCandidateRow, TuiState, run_tui_session,
    run_tui_session_with_state, validate_tui_headless_input,
};

fn recorded_state() -> TuiState {
    TuiState {
        event_id: Some("recorded-event".into()),
        recorded_at_unix_ms: Some(1_700_000_000_000),
        decision: "ranked".into(),
        reason: "ranked".into(),
        phase: Some("testing".into()),
        freshness: "recorded".into(),
        last_refresh_ms: 1_000,
        candidates: vec![TuiCandidateRow {
            rank: 2,
            skill_id: "recorded-skill-id".into(),
            invocation_name: Some("recorded-skill".into()),
            rank_score: Some(0.75),
            fit: Some(0.80),
            source: "claude_code.project".into(),
            content_hash: Some("a".repeat(64)),
        }],
        ..TuiState::empty()
    }
}

#[test]
fn empty_history_never_becomes_a_sample_recommendation() {
    for is_tty in [false, true] {
        assert!(matches!(
            run_tui_session(is_tty, None, 9),
            Err(ExperimentError::InvalidInput(_))
        ));
        let output = run_tui_session(is_tty, Some("1q"), 9).unwrap();
        assert_eq!(output["mode"], "headless");
        assert_eq!(output["historical"], true);
        assert_eq!(output["actionable"], false);
        assert_eq!(output["decision"], "unavailable");
        assert_eq!(output["reason"], "no-recorded-ranking");
        assert_eq!(output["row_count"], 9);
        assert!(output["event_id"].is_null());
        assert!(output["phase"].is_null());
        assert!(output["needs_skill"].is_null());
        assert!(output["context_complete"].is_null());
        assert!(output["choice_confidence"].is_null());
        assert!(output["selected_skill"].is_null());
        assert!(output["candidates"].as_array().unwrap().is_empty());
        assert_eq!(output["terminal_state_changed"], false);
        assert!(output["terminal_state_restored"].is_null());
        assert!(output.get("escape_cleanup_sequence").is_none());
        assert_eq!(output["loader_executed"], false);
    }
}

#[test]
fn selection_uses_recorded_rank_and_preserves_its_historical_binding() {
    let missing_rank =
        run_tui_session_with_state(false, Some("1q"), 9, Some(recorded_state())).unwrap();
    assert!(missing_rank["selected_skill"].is_null());

    let output = run_tui_session_with_state(false, Some("e2"), 9, Some(recorded_state())).unwrap();
    assert_eq!(output["event_id"], "recorded-event");
    assert_eq!(output["selected_skill"]["rank"], 2);
    assert_eq!(output["selected_skill"]["skill_id"], "recorded-skill-id");
    assert_eq!(
        output["selected_skill"]["invocation_name"],
        "recorded-skill"
    );
    assert_eq!(output["selected_skill"]["content_hash"], "a".repeat(64));
    assert_eq!(output["selected_skill"]["rank_score"], 0.75);
    assert_eq!(output["show_evidence"], true);
    assert_eq!(output["historical"], true);
    assert_eq!(output["actionable"], false);
    assert_eq!(output["watch_enabled"], false);
    assert_eq!(output["terminal_state_changed"], false);
    assert!(output["terminal_state_restored"].is_null());
}

#[test]
fn selection_refuses_missing_or_ambiguous_snapshot_evidence() {
    for missing in ["event", "name", "hash", "decision", "duplicate-rank"] {
        let mut state = recorded_state();
        match missing {
            "event" => state.event_id = None,
            "name" => state.candidates[0].invocation_name = None,
            "hash" => state.candidates[0].content_hash = None,
            "decision" => state.decision = "abstain".into(),
            "duplicate-rank" => state.candidates.push(state.candidates[0].clone()),
            _ => unreachable!(),
        }
        assert!(!state.handle_key('2', 2_000), "{missing}");
        assert!(state.selected_skill.is_none(), "{missing}");
    }
}

#[test]
fn unknown_metrics_stay_unknown_and_text_cannot_escape_the_pane() {
    let mut state = recorded_state();
    state.candidates[0].rank_score = None;
    state.candidates[0].fit = None;
    state.candidates[0].source = "\u{1b}[31mproject\ninjected".into();
    let compact = state.render_inline(4);
    assert_eq!(compact.len(), 4);
    assert!(compact.iter().all(|line| !line.contains(['\u{1b}', '\n'])));
    let output = run_tui_session_with_state(false, Some("2"), 9, Some(state)).unwrap();
    assert!(output["selected_skill"]["rank_score"].is_null());
    assert!(output["selected_skill"]["fit"].is_null());
    assert!(output["needs_skill"].is_null());
    assert!(output["choice_confidence"].is_null());
    assert!(
        output["rendered_lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("score=unknown fit=unknown"))
    );
}

#[test]
fn headless_input_cannot_pretend_to_refresh_or_watch() {
    for keys in ["r", "w", "r2", "qw", "x", "\u{1b}"] {
        assert!(matches!(
            validate_tui_headless_input(Some(keys), 9),
            Err(ExperimentError::InvalidInput(_))
        ));
    }
    for rows in [2, 10] {
        assert!(validate_tui_headless_input(Some("q"), rows).is_err());
    }
    assert!(validate_tui_headless_input(Some(&"e".repeat(1_025)), 9).is_err());
    assert!(validate_tui_headless_input(Some(""), 9).is_ok());
    let mut state = recorded_state();
    state.watch_enabled = true;
    state.selected_skill = state.candidates.first().cloned();
    let output = run_tui_session_with_state(false, Some("q"), 9, Some(state)).unwrap();
    assert_eq!(output["watch_enabled"], false);
    assert!(output["selected_skill"].is_null());
}

#[test]
fn model_watch_updates_are_fenced_and_cannot_reuse_an_old_event_binding() {
    let mut state = recorded_state();
    assert!(state.handle_key('2', 1_500));
    state.handle_key('w', 1_500);
    let updated = vec![TuiCandidateRow {
        rank: 2,
        skill_id: "updated-id".into(),
        invocation_name: Some("updated-skill".into()),
        rank_score: Some(0.91),
        fit: Some(0.90),
        source: "claude_code.project".into(),
        content_hash: Some("b".repeat(64)),
    }];
    assert_eq!(
        state.apply_watch_update(2, 1_000 + MIN_WATCH_INTERVAL_MS - 1, updated.clone()),
        Ok(false)
    );
    assert_eq!(
        state.apply_watch_update(1, 1_000 + MIN_WATCH_INTERVAL_MS + 10, updated.clone()),
        Err("stale-generation-ignored")
    );
    assert_eq!(
        state.apply_watch_update(2, 1_000 + MIN_WATCH_INTERVAL_MS + 10, updated),
        Ok(true)
    );
    assert_eq!(state.active_generation, 2);
    assert_eq!(state.candidates[0].skill_id, "updated-id");
    assert!(state.selected_skill.is_none());
    assert!(state.event_id.is_none());
    assert!(state.recorded_at_unix_ms.is_none());
    assert!(!state.handle_key('2', 7_000));
}
