use super::*;
use crate::context::freshness::{SourceFence, SourceVersion};
use crate::context::jsonl::FileIdentity;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn changed_predecessor_rolls_back_load_cursor_and_generation_together() {
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "sr-observation-fence-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let location = LedgerLocation::Directory(root.join("ledger"));
    let invocation = ProcessInvocation::enter().unwrap();
    let cx = invocation.request_cx().unwrap();
    init_ledger(&invocation, &cx, location.clone()).unwrap();

    let leaf = root.join("leaf.jsonl");
    let base = root.join("base.jsonl");
    let prefix = b"original\n";
    let tip = b"current\n";
    fs::write(&base, prefix).unwrap();
    fs::write(&leaf, tip).unwrap();
    let identity = |path: &Path| FileIdentity::from_metadata(&fs::metadata(path).unwrap());
    let fence = SourceFence::new(
        leaf.clone(),
        SourceVersion::captured(identity(&leaf), &[(0, tip)]),
        None,
    )
    .with_prefixes(vec![(
        base.clone(),
        SourceVersion::captured_prefix(identity(&base), &[(0, prefix)]),
    )]);
    let cursor = SessionCursor {
        workspace_root: root.to_string_lossy().into_owned(),
        session_id: "codex-session".into(),
        agent_branch: "codex-fork".into(),
        cursor_kind: CursorKind::Observation,
        transcript_generation: 1,
        last_complete_event_id: "effective-leaf".into(),
        last_offset_bytes: tip.len() as u64,
        updated_at_unix_ms: 1000,
    };
    let observation = NewObservation {
        observation_id: "obs-codex".into(),
        source_event_key: "source-codex".into(),
        workspace_root: cursor.workspace_root.clone(),
        session_id: cursor.session_id.clone(),
        agent_branch: cursor.agent_branch.clone(),
        attributed_event_id: None,
        skill_id: "review".into(),
        evidence_state: EvidenceState::Loaded,
        observed_at_unix_ms: 1000,
    };
    let record = || {
        record_native_observations_with_cursor(
            &invocation,
            &cx,
            LedgerAccess::ExistingOnly,
            location.clone(),
            std::slice::from_ref(&observation),
            &cursor,
            Some(0),
            BTreeMap::new(),
            Some(fence.clone()),
        )
    };
    let db = Connection::open_with_flags(
        root.join("ledger").join(LEDGER_FILE),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let counts =
        || {
            db.query_row(
        "SELECT (SELECT COUNT(*) FROM observations), (SELECT COUNT(*) FROM session_cursors),
                data_generation FROM store_meta WHERE singleton = 1",
        [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
    ).unwrap()
        };
    let initial = counts();
    assert_eq!((initial.0, initial.1), (0, 0));
    fs::write(&base, b"modified\n").unwrap();
    assert_eq!(record(), Err(StoreError::TranscriptChanged));
    assert_eq!(counts(), initial);

    fs::write(&base, b"original\nignored suffix\n").unwrap();
    assert_eq!(record(), Ok(true));
    assert_eq!(counts(), (1, 1, initial.2 + 1));
}
