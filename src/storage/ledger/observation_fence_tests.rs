use super::*;
use crate::context::freshness::{SourceFence, SourceVersion};
use crate::context::jsonl::FileIdentity;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::time::{SystemTime, UNIX_EPOCH};

fn private_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "sr-{name}-fence-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    root
}

#[test]
fn changed_predecessor_rolls_back_load_cursor_and_generation_together() {
    let root = private_root("observation");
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
    let counts = || {
        db.query_row(
            "SELECT (SELECT COUNT(*) FROM observations),
                    (SELECT COUNT(*) FROM session_cursors),
                    data_generation FROM store_meta WHERE singleton = 1",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
        )
        .unwrap()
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

#[test]
fn source_change_during_ranking_transaction_rolls_back_advice_and_preserves_paid_attempts() {
    let root = private_root("rank");
    let source = root.join("tip.jsonl");
    let tip = b"selected turn\n";
    fs::write(&source, tip).unwrap();
    let identity = FileIdentity::from_metadata(&fs::metadata(&source).unwrap());
    let fence = SourceFence::new(
        source.clone(),
        SourceVersion::captured(identity, &[(0, tip)]),
        None,
    );
    let invocation = ProcessInvocation::enter().unwrap();
    let clock = invocation.clock();
    let cx = invocation.request_cx().unwrap();
    let location = LedgerLocation::Directory(root.join("ledger"));
    init_ledger(&invocation, &cx, location.clone()).unwrap();
    let LedgerOpen::Ready(mut store) =
        open_blocking(clock, &cx, LedgerAccess::ExistingOnly, location).unwrap()
    else {
        panic!("expected a writable ledger");
    };
    let mut event = NewRankingEvent {
        event_id: "rank-fence".into(),
        verified_delivery_key: None,
        workspace_root: root.to_string_lossy().into_owned(),
        session_id: "session".into(),
        agent_branch: "main".into(),
        mode_channel: "cli".into(),
        policy_version: "ranking-v1".into(),
        schema_version: 1,
        decision: DecisionKind::Unavailable,
        reason: IN_FLIGHT_REASON.into(),
        exposure_state: ExposureState::Generated,
        elapsed_ms: 1,
        created_at_unix_ms: 1000,
        input_tokens: None,
        output_tokens: None,
        snapshot_id: None,
    };
    let mut attempt = NewProviderAttempt {
        attempt_id: "owned-attempt".into(),
        owner_event_id: event.event_id.clone(),
        stage: CandidateStage::Wide,
        request_fingerprint: "fingerprint".into(),
        admitted_at_unix_ms: 1000,
        sent_at_unix_ms: Some(1001),
        completed_at_unix_ms: None,
        status: AttemptStatus::Sent,
        input_tokens: None,
        output_tokens: None,
        http_status: None,
        error_kind: None,
    };
    let stamp = store.stamp();
    store.record_ranking_event_with_attempts(
        clock, &cx, &event, &[], None, std::slice::from_ref(&attempt), stamp,
    ).unwrap();
    event.decision = DecisionKind::Ranked;
    event.reason = "eligible".into();
    event.exposure_state = ExposureState::Prepared;
    attempt.status = AttemptStatus::Completed;
    attempt.completed_at_unix_ms = Some(1002);
    attempt.input_tokens = Some(25);
    attempt.output_tokens = Some(3);
    attempt.http_status = Some(200);

    // Trigger after SQLite has begun writing success. The source was fresh
    // before the writer began and changes before it can commit.
    store.connection.update_hook(Some(move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
        if table == "ranking_events" {
            fs::write(&source, b"another turn\n").unwrap();
        }
    }));
    assert_eq!(fence.validate_on_worker(&clock), Ok(()));
    assert_eq!(
        store.record_ranking_event_with_source(
            clock, &cx, &event, &[], None, std::slice::from_ref(&attempt), None, stamp, Some(&fence),
        ),
        Err(StoreError::TranscriptChanged)
    );
    let read_state = |connection: &Connection| -> (String, String, String, Option<i64>) {
        connection.query_row(
            "SELECT e.decision, e.exposure_state, p.status, p.input_tokens
             FROM ranking_events e JOIN provider_attempts p ON p.owner_event_id = e.event_id
             WHERE e.event_id = 'rank-fence'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap()
    };
    assert_eq!(
        read_state(&store.connection),
        ("unavailable".into(), "generated".into(), "sent".into(), None)
    );
    event.decision = DecisionKind::Unavailable;
    event.reason = "superseded".into();
    store.record_ranking_event_with_attempts(
        clock, &cx, &event, &[], None, std::slice::from_ref(&attempt), stamp,
    ).unwrap();
    assert_eq!(
        read_state(&store.connection),
        ("unavailable".into(), "prepared".into(), "completed".into(), Some(25))
    );
}
