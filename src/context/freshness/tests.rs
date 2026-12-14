use super::{FreshnessError, SourceFence, SourceVersion};
use crate::adapter::{ClaudeUserPromptSubmit, UnknownFieldPolicy};
use crate::context::CursorKind;
use crate::context::jsonl::snapshot_jsonl;
use crate::context::overlay::{
    ClaudeOverlayRequest, PromptEcho, apply_claude_prompt_overlay_before,
};
use crate::limits::DurationMillis;
use crate::runtime::{EntryClock, ProcessInvocation};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const STAMP: &str = "2026-11-30T12:00:00Z";

fn clock() -> EntryClock {
    EntryClock::capture_with(
        DurationMillis::new("test", 10_000, 30_000).unwrap(),
        DurationMillis::new("cleanup", 500, 30_000).unwrap(),
    )
    .unwrap()
}

// Retained, following the repository's no-automatic-deletion policy.
fn directory() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "sr-source-generation-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    root
}

fn lines(records: &[Value]) -> Vec<u8> {
    records
        .iter()
        .flat_map(|record| format!("{record}\n").into_bytes())
        .collect()
}

fn append(path: &Path, bytes: &[u8]) {
    OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn user(id: &str, parent: Option<&str>, text: &str) -> Value {
    json!({"type":"user","uuid":id,"parentUuid":parent,"sessionId":"session-1",
        "message":{"role":"user","content":text}})
}

fn capture(path: &Path, invocation: &ProcessInvocation) -> SourceVersion {
    snapshot_jsonl(
        invocation,
        &invocation.request_cx().unwrap(),
        path,
        None,
        CursorKind::Ranking,
    )
    .unwrap()
    .source_version
    .expect("the real reader must capture its exact source generation")
}

#[test]
fn whole_file_fences_cover_unterminated_json_and_bind_the_consumed_bytes() {
    use crate::authorized_read::{AuthorizedRoot, AuthorizedRoots};
    for mutation in ["rewrite-before-fence", "append", "replace"] {
        let root = directory();
        let path = root.join("context.json");
        let original = br#"{"task":"repair"}"#;
        fs::write(&path, original).unwrap();
        let read = AuthorizedRoots::single(AuthorizedRoot::open_absolute(&root).unwrap())
            .read_bounded(
                0,
                Path::new("context.json"),
                crate::limits::NORMALIZED_CONTEXT_JSON_BYTES,
            )
            .unwrap();
        if mutation == "rewrite-before-fence" {
            // Capture must attest to what the parser consumed, never whatever
            // a second read would happen to return after a concurrent rewrite.
            fs::write(&path, br#"{"task":"review"}"#).unwrap();
        }
        let fence = SourceFence::exact_file(path.clone(), &read);
        let invocation = ProcessInvocation::from_clock(clock()).unwrap();
        let cx = invocation.request_cx().unwrap();
        if mutation != "rewrite-before-fence" {
            assert_eq!(fence.validate(&invocation, &cx), Ok(()));
        }
        match mutation {
            "append" => append(&path, b" "),
            "replace" => {
                let replacement = root.join("replacement.json");
                fs::write(&replacement, original).unwrap();
                fs::rename(replacement, &path).unwrap();
            }
            "rewrite-before-fence" => {}
            _ => unreachable!(),
        }
        assert_eq!(
            fence.validate(&invocation, &cx),
            Err(FreshnessError::Changed),
            "{mutation}"
        );
        assert!(invocation.shutdown());
    }
}

#[test]
fn whole_file_fences_preserve_safe_symlink_reads_but_reject_retargeting() {
    use crate::authorized_read::{AuthorizedRoot, AuthorizedRoots};
    use std::os::unix::fs::symlink;
    let root = directory();
    let path = root.join("selected.json");
    for target in ["original.json", "different.json"] {
        fs::write(root.join(target), br#"{"task":"repair"}"#).unwrap();
    }
    symlink("original.json", &path).unwrap();
    let read = AuthorizedRoots::single(AuthorizedRoot::open_absolute(&root).unwrap())
        .read_bounded(
            0,
            Path::new("selected.json"),
            crate::limits::NORMALIZED_CONTEXT_JSON_BYTES,
        )
        .unwrap();
    let fence = SourceFence::exact_file(path.clone(), &read);
    let invocation = ProcessInvocation::from_clock(clock()).unwrap();
    let cx = invocation.request_cx().unwrap();
    assert_eq!(fence.validate(&invocation, &cx), Ok(()));
    let replacement = root.join("replacement-link.json");
    symlink("different.json", &replacement).unwrap();
    fs::rename(replacement, &path).unwrap();
    assert_eq!(
        fence.validate(&invocation, &cx),
        Err(FreshnessError::Changed)
    );
    assert!(invocation.shutdown());
}

#[test]
fn an_exhausted_publication_budget_is_a_deadline_failure() {
    let path = directory().join("session.jsonl");
    let clock = EntryClock::capture_with(
        DurationMillis::new("test", 2, 30_000).unwrap(),
        DurationMillis::new("cleanup", 1, 30_000).unwrap(),
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert_eq!(
        SourceVersion::missing().validate(&path, &clock, None),
        Err(FreshnessError::Deadline)
    );
}

#[test]
fn captured_complete_records_survive_an_unfinished_append_but_not_its_completion() {
    let path = directory().join("session.jsonl");
    fs::write(&path, lines(&[user("u1", None, "Repair tests")])).unwrap();
    let invocation = ProcessInvocation::from_clock(clock()).unwrap();
    let version = capture(&path, &invocation);
    let cx = invocation.request_cx().unwrap();
    let fence = SourceFence::new(path.clone(), version.clone(), None);
    assert_eq!(fence.validate(&invocation, &cx), Ok(()));

    // An incomplete record was not consumed by the adapter and cannot yet
    // change its represented request. The newline makes the new turn real.
    append(
        &path,
        user("u2", Some("u1"), "Different task")
            .to_string()
            .as_bytes(),
    );
    assert_eq!(fence.validate(&invocation, &cx), Ok(()));
    append(&path, b"\n");
    assert_eq!(
        fence.validate(&invocation, &cx),
        Err(FreshnessError::Changed)
    );

    let fresh = capture(&path, &invocation);
    assert_eq!(fresh.validate(&path, &invocation.clock(), None), Ok(()));
    assert_ne!(version, fresh);
    let _ = invocation.shutdown();
}

#[test]
fn inherited_history_checks_every_consumed_prefix_and_the_live_tip() {
    use crate::context::jsonl::FileIdentity;

    let root = directory();
    let leaf = root.join("current.jsonl");
    let bases = [root.join("previous.jsonl"), root.join("origin.jsonl")];
    let retained = b"retained bytes\n";
    let discarded = b"another branch\n";
    let tip = b"new turn\n";
    let identity = |path: &Path| FileIdentity::from_metadata(&fs::metadata(path).unwrap());

    fs::write(&leaf, tip).unwrap();
    let prefixes = bases
        .iter()
        .map(|path| {
            fs::write(path, [retained.as_slice(), discarded].concat()).unwrap();
            let version = SourceVersion::captured_prefix(identity(path), &[(0, retained)]);
            (path.clone(), version)
        })
        .collect();
    let fence = SourceFence::new(
        leaf.clone(),
        SourceVersion::captured(identity(&leaf), &[(0, tip)]),
        None,
    )
    .with_prefixes(prefixes);
    let clock = clock();
    assert_eq!(fence.validate_on_worker(&clock), Ok(()));

    for path in &bases {
        // Later records in an older physical file are outside the fork.
        append(path, b"later record\n");
        assert_eq!(fence.validate_on_worker(&clock), Ok(()));
        fs::write(path, retained).unwrap();
        assert_eq!(fence.validate_on_worker(&clock), Ok(()));

        fs::write(path, b"modified bytes\n").unwrap();
        assert_eq!(
            fence.validate_on_worker(&clock),
            Err(FreshnessError::Changed)
        );
        fs::write(path, retained).unwrap();
    }
    append(&leaf, b"next turn");
    assert_eq!(fence.validate_on_worker(&clock), Ok(()));
    append(&leaf, b"\n");
    assert_eq!(
        fence.validate_on_worker(&clock),
        Err(FreshnessError::Changed)
    );
    fs::write(&leaf, tip).unwrap();

    let replacement = root.join("replacement.jsonl");
    fs::write(&replacement, retained).unwrap();
    fs::rename(replacement, &bases[1]).unwrap();
    assert_eq!(
        fence.validate_on_worker(&clock),
        Err(FreshnessError::Changed)
    );
}

#[test]
fn rewrite_compaction_and_same_bytes_replacement_invalidate_the_captured_generation() {
    for mutation in ["rewrite", "compact", "replace"] {
        let root = directory();
        let path = root.join("session.jsonl");
        let original = lines(&[
            user("u1", None, "Repair tests"),
            user("u2", Some("u1"), "Review tests"),
        ]);
        fs::write(&path, &original).unwrap();
        let invocation = ProcessInvocation::from_clock(clock()).unwrap();
        let version = capture(&path, &invocation);
        match mutation {
            "rewrite" => {
                // Same length, same inode: length and identity alone are not
                // a generation fence.
                let changed = String::from_utf8(original.clone())
                    .unwrap()
                    .replace("Review tests", "Change tests");
                assert_eq!(changed.len(), original.len());
                fs::write(&path, changed).unwrap();
            }
            "compact" => fs::write(&path, lines(&[user("u2", None, "Review tests")])).unwrap(),
            "replace" => {
                let replacement = root.join("replacement.jsonl");
                fs::write(&replacement, &original).unwrap();
                fs::rename(replacement, &path).unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(
            version.validate(&path, &invocation.clock(), None),
            Err(FreshnessError::Changed),
            "{mutation}"
        );
        let _ = invocation.shutdown();
    }
}

fn overlay(
    root: &Path,
    missing: bool,
    prompt_id: Option<&str>,
) -> (PathBuf, SourceVersion, Option<PromptEcho>) {
    let path = root.join("session.jsonl");
    if !missing {
        fs::write(&path, lines(&[user("history", None, "Previous turn")])).unwrap();
    }
    let mut hook = json!({"hook_event_name":"UserPromptSubmit","session_id":"session-1",
        "prompt":"Repair tests","transcript_path":path,"cwd":root});
    if let Some(id) = prompt_id {
        hook["prompt_id"] = json!(id);
    }
    let request = ClaudeOverlayRequest {
        hook_input: ClaudeUserPromptSubmit::from_json(
            &serde_json::to_vec(&hook).unwrap(),
            UnknownFieldPolicy::RetainAdditive,
        )
        .unwrap(),
        transcript_path: Some(path.clone()),
        authorized_root: Some(root.to_path_buf()),
    };
    let result = apply_claude_prompt_overlay_before(&request, &clock()).unwrap();
    let echo = PromptEcho::from_overlay(&request, &result);
    (path, result.source_version.unwrap(), echo)
}

#[test]
fn pending_hook_prompt_can_be_flushed_with_its_own_identity_and_parentage() {
    for missing in [false, true] {
        for different_uuid in [false, true] {
            let root = directory();
            let (path, version, echo) = overlay(&root, missing, Some("pending"));
            let parent = if missing { None } else { Some("history") };
            let mut flushed = user("pending", parent, "Repair tests");
            if different_uuid {
                flushed["uuid"] = json!("native-uuid");
                flushed["promptId"] = json!("pending");
            }
            let bytes = lines(&[flushed]);
            if missing {
                fs::write(&path, bytes).unwrap();
            } else {
                append(&path, &bytes);
            }
            assert_eq!(version.validate(&path, &clock(), echo.as_ref()), Ok(()));
            append(
                &path,
                &lines(&[user("next", Some("pending"), "Repair tests")]),
            );
            assert_eq!(
                version.validate(&path, &clock(), echo.as_ref()),
                Err(FreshnessError::Changed),
                "a repeated identical prompt is still a new turn"
            );
        }
    }
}

#[test]
fn prompt_echo_requires_identity_session_parent_and_text_without_extra_activity() {
    for mismatch in [
        "identity",
        "conflicting-prompt-id",
        "reused-event-id",
        "missing-event-id",
        "session",
        "missing-session",
        "workspace",
        "parent",
        "text",
        "assistant",
        "no-hook-id",
    ] {
        let root = directory();
        let prompt_id = (mismatch != "no-hook-id").then_some("pending");
        let (path, version, echo) = overlay(&root, false, prompt_id);
        let mut flushed = user("pending", Some("history"), "Repair tests");
        match mismatch {
            "identity" => flushed["uuid"] = json!("next"),
            "conflicting-prompt-id" => flushed["promptId"] = json!("another-prompt"),
            "reused-event-id" => {
                flushed["uuid"] = json!("history");
                flushed["promptId"] = json!("pending");
            }
            "missing-event-id" => {
                flushed.as_object_mut().unwrap().remove("uuid");
                flushed["promptId"] = json!("pending");
            }
            "session" => flushed["sessionId"] = json!("foreign-session"),
            "workspace" => flushed["cwd"] = json!("/foreign-workspace"),
            "missing-session" => {
                flushed.as_object_mut().unwrap().remove("sessionId");
            }
            "parent" => flushed["parentUuid"] = json!("foreign-parent"),
            "text" => flushed["message"]["content"] = json!("Delete tests"),
            "assistant" => {
                flushed["type"] = json!("assistant");
                flushed["message"]["role"] = json!("assistant");
            }
            "no-hook-id" => {}
            _ => unreachable!(),
        }
        append(&path, &lines(&[flushed]));
        assert_eq!(
            version.validate(&path, &clock(), echo.as_ref()),
            Err(FreshnessError::Changed),
            "{mismatch}"
        );
    }
}

#[test]
fn pi_selected_leaf_rewrite_is_fenced_even_when_the_transcript_length_is_unchanged() {
    let root = directory();
    let path = root.join("session.jsonl");
    let records = [
        json!({"type":"session","version":3,"id":"pi-session","cwd":root,"timestamp":STAMP,"leafId":"left"}),
        json!({"type":"message","id":"root","parentId":null,"timestamp":STAMP,
            "message":{"role":"user","content":"Original request","timestamp":1}}),
        json!({"type":"message","id":"left","parentId":"root","timestamp":STAMP,
            "message":{"role":"user","content":"Repair tests","timestamp":2}}),
        json!({"type":"message","id":"next","parentId":"root","timestamp":STAMP,
            "message":{"role":"user","content":"Review code","timestamp":3}}),
    ];
    let bytes = lines(&records);
    fs::write(&path, &bytes).unwrap();
    let invocation = ProcessInvocation::from_clock(clock()).unwrap();
    let versions: Vec<_> = [CursorKind::Ranking, CursorKind::Observation]
        .into_iter()
        .map(|kind| {
            crate::context::pi::snapshot_pi(
                &invocation,
                &invocation.request_cx().unwrap(),
                &path,
                &root,
                kind,
            )
            .unwrap()
            .source_version
            .unwrap()
        })
        .collect();
    for version in &versions {
        assert_eq!(version.validate(&path, &invocation.clock(), None), Ok(()));
    }
    let changed = String::from_utf8(bytes.clone()).unwrap().replacen(
        "\"leafId\":\"left\"",
        "\"leafId\":\"next\"",
        1,
    );
    assert_ne!(changed.as_bytes(), bytes);
    assert_eq!(changed.len(), bytes.len());
    fs::write(&path, changed).unwrap();
    for version in &versions {
        assert_eq!(
            version.validate(&path, &invocation.clock(), None),
            Err(FreshnessError::Changed)
        );
    }
    let _ = invocation.shutdown();
}

#[test]
fn codex_rollback_after_capture_invalidates_the_current_turn() {
    let root = directory();
    let path = root.join("rollout.jsonl");
    let record = |kind, payload| json!({"timestamp":STAMP,"type":kind,"payload":payload});
    fs::write(&path, lines(&[
        record("session_meta", json!({"id":"thread-1","session_id":"thread-1","cwd":root,
            "timestamp":STAMP,"originator":"codex_cli_rs","cli_version":"fixture","source":"cli",
            "history_mode":"legacy","history_base":null})),
        record("event_msg", json!({"type":"task_started","turn_id":"turn-1"})),
        record("event_msg", json!({"type":"user_message","message":"Repair tests","images":[],"local_images":[]})),
    ])).unwrap();
    let invocation = ProcessInvocation::from_clock(clock()).unwrap();
    let snapshot = crate::context::codex::snapshot_codex(
        &invocation,
        &invocation.request_cx().unwrap(),
        &path,
        &root,
        CursorKind::Ranking,
    )
    .unwrap();
    let version = snapshot.source_version.unwrap();
    assert_eq!(version.validate(&path, &invocation.clock(), None), Ok(()));
    append(
        &path,
        &lines(&[record(
            "event_msg",
            json!({"type":"thread_rolled_back","num_turns":1}),
        )]),
    );
    assert_eq!(
        version.validate(&path, &invocation.clock(), None),
        Err(FreshnessError::Changed)
    );
    let _ = invocation.shutdown();
}

#[test]
fn claude_observation_fences_consumed_prefix_and_allows_unread_backlog_to_advance() {
    let root = directory();
    let path = root.join("session-1.jsonl");
    let count = CursorKind::Observation.record_cap() + 2;
    let records: Vec<_> = (0..count)
        .map(|index| {
            let parent = index.checked_sub(1).map(|previous| format!("u{previous}"));
            let mut record = user(
                &format!("u{index}"),
                parent.as_deref(),
                &format!("retained request {index}"),
            );
            if index == 0 {
                record["cwd"] = json!(root);
            }
            record
        })
        .collect();
    let original = lines(&records);
    fs::write(&path, &original).unwrap();
    let invocation = ProcessInvocation::from_clock(clock()).unwrap();
    let snapshot = snapshot_jsonl(
        &invocation,
        &invocation.request_cx().unwrap(),
        &path,
        None,
        CursorKind::Observation,
    )
    .unwrap();
    assert!(snapshot.unread_backlog);
    let consumed = snapshot.cursor.byte_offset as usize;
    assert!(consumed < original.len());
    let version = snapshot.source_version.unwrap();
    assert_eq!(version.complete_end, consumed as u64);
    let (session, head) =
        crate::context::discovery::transcript_session_with_version(&path, &root).unwrap();
    assert_eq!(session.unwrap().as_str(), "session-1");
    let fence =
        SourceFence::new(path.clone(), version, None).with_prefixes(vec![(path.clone(), head)]);
    assert_eq!(fence.validate_on_worker(&invocation.clock()), Ok(()));

    append(
        &path,
        &lines(&[user("later", None, "A later complete record")]),
    );
    assert_eq!(fence.validate_on_worker(&invocation.clock()), Ok(()));

    // The reader already buffered this suffix, but its record cap did not
    // admit it. Only the consumed watermark is eligible for this transaction.
    let mut updated = original[..consumed].to_vec();
    updated.extend(lines(&[user("future", None, "Changed unconsumed backlog")]));
    fs::write(&path, &updated).unwrap();
    assert_eq!(fence.validate_on_worker(&invocation.clock()), Ok(()));

    let mut changed = updated.clone();
    changed[consumed / 2] ^= 1;
    fs::write(&path, changed).unwrap();
    assert_eq!(
        fence.validate_on_worker(&invocation.clock()),
        Err(FreshnessError::Changed)
    );
    fs::write(&path, &updated[..consumed - 1]).unwrap();
    assert_eq!(
        fence.validate_on_worker(&invocation.clock()),
        Err(FreshnessError::Changed)
    );

    let replacement = root.join("replacement.jsonl");
    fs::write(&replacement, &updated).unwrap();
    fs::rename(replacement, &path).unwrap();
    assert_eq!(
        fence.validate_on_worker(&invocation.clock()),
        Err(FreshnessError::Changed)
    );
    let _ = invocation.shutdown();
}

#[test]
fn resumed_claude_observation_also_fences_the_earlier_attribution_head() {
    let root = directory();
    let path = root.join("session-1.jsonl");
    let text = "x".repeat(16_000);
    let records: Vec<_> = (0usize..96)
        .map(|index| {
            let parent = index.checked_sub(1).map(|previous| format!("u{previous}"));
            let mut record = user(&format!("u{index}"), parent.as_deref(), &text);
            if index == 0 {
                record["cwd"] = json!(root);
            }
            record
        })
        .collect();
    fs::write(&path, lines(&records)).unwrap();
    let invocation = ProcessInvocation::from_clock(clock()).unwrap();
    let cx = invocation.request_cx().unwrap();
    let first = snapshot_jsonl(&invocation, &cx, &path, None, CursorKind::Observation).unwrap();
    assert!(!first.unread_backlog);
    append(&path, &lines(&[user("u96", Some("u95"), "Next request")]));
    let (session, head) =
        crate::context::discovery::transcript_session_with_version(&path, &root).unwrap();
    assert_eq!(session.unwrap().as_str(), "session-1");
    let resumed = snapshot_jsonl(
        &invocation,
        &cx,
        &path,
        Some(&first.cursor),
        CursorKind::Observation,
    )
    .unwrap();
    assert!(!resumed.rebuilt);
    assert!(!resumed.unread_backlog);
    let delta = resumed.source_version.unwrap();
    assert!(
        delta
            .ranges
            .iter()
            .all(|range| { range.start > crate::context::discovery::HEAD_BYTES as u64 })
    );
    let fence = SourceFence::new(path.clone(), delta.clone(), None)
        .with_prefixes(vec![(path.clone(), head)]);
    assert_eq!(fence.validate_on_worker(&invocation.clock()), Ok(()));

    let original = fs::read_to_string(&path).unwrap();
    let changed = original.replacen(
        "\"sessionId\":\"session-1\"",
        "\"sessionId\":\"session-2\"",
        1,
    );
    assert_ne!(changed, original);
    assert_eq!(changed.len(), original.len());
    fs::write(&path, changed).unwrap();
    // The delta is unchanged; the independent head witness prevents the
    // earlier session declaration from being silently reinterpreted.
    assert_eq!(delta.validate(&path, &invocation.clock(), None), Ok(()));
    assert_eq!(
        fence.validate_on_worker(&invocation.clock()),
        Err(FreshnessError::Changed)
    );
    let _ = invocation.shutdown();
}

#[test]
fn explicit_transcript_filename_does_not_manufacture_or_require_a_session_id() {
    let root = directory();
    let path = root.join("selected-transcript.txt");
    let mut record = user("u1", None, "Repair tests");
    record["cwd"] = json!(root);
    fs::write(&path, lines(&[record])).unwrap();
    let (session, version) =
        crate::context::discovery::transcript_session_with_version(&path, &root).unwrap();
    assert!(session.is_none());
    assert!(crate::context::discovery::transcript_session(&path, &root).is_none());
    assert_eq!(version.validate(&path, &clock(), None), Ok(()));
}

#[test]
fn incomplete_head_record_has_no_session_authority_until_its_newline_arrives() {
    let root = directory();
    let path = root.join("session-1.jsonl");
    let mut record = user("u1", None, "Repair tests");
    record["cwd"] = json!(root);
    fs::write(&path, record.to_string()).unwrap();
    let (session, pending) =
        crate::context::discovery::transcript_session_with_version(&path, &root).unwrap();
    assert!(session.is_none());
    assert_eq!(pending.complete_end, 0);
    assert!(pending.ranges.iter().all(|range| range.len == 0));
    append(&path, b"\n");
    let (session, complete) =
        crate::context::discovery::transcript_session_with_version(&path, &root).unwrap();
    assert_eq!(session.unwrap().as_str(), "session-1");
    assert_eq!(complete.complete_end, fs::metadata(&path).unwrap().len());
    assert_eq!(complete.validate(&path, &clock(), None), Ok(()));
}
