//! Canonical prior revision keys must preserve evidence integrity and policy isolation.

#[cfg(unix)]
mod support;

use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, LearningError, PriorJudgmentRecord, PriorSnapshot,
    beta_shrunk_prior_delta, current_prior_delta,
};

const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn judgments() -> Vec<PriorJudgmentRecord> {
    (0..25)
        .map(|index| PriorJudgmentRecord {
            event_id: format!("prior-{index}"),
            skill_id: "sk-useful".into(),
            content_hash: if index % 2 == 0 {
                HASH.into()
            } else {
                format!("blake3:{HASH}")
            },
            policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
            phase: Some("debugging".into()),
            useful: index < 22,
            label_source: "independent_judgment".into(),
            judged_at_unix_ms: 100 + index,
        })
        .collect()
}

fn snapshot() -> PriorSnapshot {
    PriorSnapshot::from_judgments(&judgments(), 1_000).unwrap()
}

#[test]
fn digest_spellings_share_evidence_without_crossing_policy_or_revision_boundaries() {
    let mut records = judgments();
    let mut old = records[0].clone();
    old.event_id = "other-policy-event".into();
    old.policy_version = "other-policy".into();
    old.useful = false;
    records.push(old);
    let snapshot = PriorSnapshot::from_judgments(&records, 1_000).unwrap();
    let expected = beta_shrunk_prior_delta(22, 25).unwrap();
    for hash in [HASH.to_owned(), format!("blake3:{HASH}")] {
        assert_eq!(current_prior_delta(&snapshot, "sk-useful", &hash), expected);
        assert_eq!(
            snapshot.prior_delta(
                "sk-useful",
                &hash,
                CURRENT_PRIOR_POLICY_VERSION,
                Some("debugging"),
            ),
            expected,
        );
        assert_eq!(
            snapshot.prior_delta(
                "sk-useful",
                &hash,
                CURRENT_PRIOR_POLICY_VERSION,
                Some("unseen"),
            ),
            expected,
        );
        assert!(snapshot.prior_delta("sk-useful", &hash, "other-policy", None) < 0.0);
        assert_eq!(
            snapshot.prior_delta("sk-useful", &hash, "unknown-policy", None),
            0.0,
        );
    }
    assert_eq!(
        current_prior_delta(&snapshot, "sk-useful", &"b".repeat(64)),
        0.0
    );
    assert_eq!(current_prior_delta(&snapshot, "other-skill", HASH), 0.0);
    let serialized = snapshot.to_serialized();
    assert!(
        serialized
            .pooled
            .iter()
            .all(|cell| cell.content_hash == HASH)
    );
    assert!(
        serialized
            .by_phase
            .iter()
            .all(|cell| cell.content_hash == HASH)
    );
    let cell = serialized
        .pooled
        .iter()
        .find(|cell| cell.policy_version == CURRENT_PRIOR_POLICY_VERSION)
        .unwrap();
    assert_eq!((cell.useful, cell.judged), (22, 25));
}

#[test]
fn mixed_snapshot_spellings_survive_json_and_private_storage_roundtrips() {
    let expected = beta_shrunk_prior_delta(22, 25).unwrap();
    for prefix_pool in [false, true] {
        let mut raw = snapshot().to_serialized();
        if prefix_pool {
            raw.pooled[0].content_hash = format!("blake3:{HASH}");
        } else {
            raw.by_phase[0].content_hash = format!("blake3:{HASH}");
        }
        let decoded = serde_json::from_slice(&serde_json::to_vec(&raw).unwrap()).unwrap();
        let restored = PriorSnapshot::from_serialized(decoded).unwrap();
        assert_eq!(current_prior_delta(&restored, "sk-useful", HASH), expected);
        assert_eq!(
            restored.prior_delta(
                "sk-useful",
                HASH,
                CURRENT_PRIOR_POLICY_VERSION,
                Some("debugging"),
            ),
            expected,
        );
        assert_eq!(restored.to_serialized(), snapshot().to_serialized());
        #[cfg(unix)]
        {
            let dir = support::private_store_dir("prior-hash-roundtrip");
            skillranker::learning::save_active_prior_snapshot(&dir, &restored).unwrap();
            let loaded = skillranker::learning::load_active_prior_snapshot(&dir)
                .unwrap()
                .unwrap();
            assert_eq!(loaded.to_serialized(), restored.to_serialized());
            assert_eq!(current_prior_delta(&loaded, "sk-useful", HASH), expected);
        }
    }
}

#[test]
fn digest_aliases_cannot_hide_duplicate_judgments_even_beyond_the_cutoff() {
    for future in [false, true] {
        for other_policy in [false, true] {
            let mut first = judgments().remove(0);
            if future {
                first.judged_at_unix_ms = 2_000;
            }
            let mut duplicate = first.clone();
            duplicate.content_hash = format!("blake3:{HASH}");
            duplicate.useful = false;
            if other_policy {
                duplicate.policy_version = "other-policy".into();
            }
            assert!(matches!(
                PriorSnapshot::from_judgments(&[first, duplicate], 1_000),
                Err(LearningError::MalformedInput(_)),
            ));
        }
    }
}

#[test]
fn canonical_duplicate_snapshot_cells_are_rejected_instead_of_overwritten() {
    for prefixed in [false, true] {
        let mut raw = snapshot().to_serialized();
        let mut alias = raw.pooled[0].clone();
        if prefixed {
            alias.content_hash = format!("blake3:{HASH}");
        }
        alias.useful = 0;
        raw.pooled.push(alias);
        assert!(matches!(
            PriorSnapshot::from_serialized(raw),
            Err(LearningError::MalformedInput(_)),
        ));
        let mut raw = snapshot().to_serialized();
        let mut alias = raw.by_phase[0].clone();
        if prefixed {
            alias.content_hash = format!("blake3:{HASH}");
        }
        raw.by_phase.push(alias);
        assert!(matches!(
            PriorSnapshot::from_serialized(raw),
            Err(LearningError::MalformedInput(_)),
        ));
    }
}

#[test]
fn canonical_phase_totals_still_cannot_exceed_pooled_evidence() {
    let mut raw = snapshot().to_serialized();
    let mut extra = raw.by_phase[0].clone();
    extra.content_hash = format!("blake3:{HASH}");
    extra.phase = "reviewing".into();
    extra.useful = 0;
    extra.judged = 1;
    raw.by_phase.push(extra);
    assert!(matches!(
        PriorSnapshot::from_serialized(raw),
        Err(LearningError::MalformedInput(_)),
    ));
}

#[test]
fn malformed_and_opaque_legacy_hashes_remain_exact_match_keys() {
    let mut keys = vec![
        "legacy".to_owned(),
        "blake3:legacy".to_owned(),
        "1111".to_owned(),
        "blake3:1111".to_owned(),
        "A".repeat(64),
        format!("blake3:{}", "A".repeat(64)),
    ];
    keys.push(format!("blake3:blake3:{HASH}"));
    let records: Vec<_> = keys
        .iter()
        .enumerate()
        .map(|(index, hash)| {
            let mut record = judgments().remove(0);
            record.event_id = format!("legacy-{index}");
            record.content_hash = hash.clone();
            record.useful = index % 2 == 0;
            record
        })
        .collect();
    let snapshot = PriorSnapshot::from_judgments(&records, 1_000).unwrap();
    assert_eq!(snapshot.to_serialized().pooled.len(), keys.len());
    for (index, hash) in keys.iter().enumerate() {
        assert_eq!(
            current_prior_delta(&snapshot, "sk-useful", hash),
            beta_shrunk_prior_delta(u64::from(index % 2 == 0), 1).unwrap(),
        );
    }
    assert_eq!(current_prior_delta(&snapshot, "sk-useful", HASH), 0.0);
}
