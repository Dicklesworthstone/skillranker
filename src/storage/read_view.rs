//! Read complete evaluations atomically, and fence legacy per-stage reads.
//!
//! A deferred transaction protects each row read, not two separate calls to
//! CacheStore::response. Another connection can publish between those calls.
//! data_version detects those commits; total_changes also detects writes made
//! through this same connection. Neither value is compared across connections.

use super::{
    CacheStore, MAX_RESPONSE_TTL_SECONDS, StoreError, boot_clock, check_stamp, check_work,
    configure, refresh_busy_limit, sql_integer,
};
use crate::blocking::{BlockingLeafKind, run_blocking_leaf};
use crate::cache::{CachedEvaluation, CachedResponseEntry, RequestFingerprint, RequestStage};
use crate::jev::codec::Usage;
use crate::runtime::ProcessInvocation;
use asupersync::Cx;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

impl CacheStore {
    /// Read the exact wide answer and its optional rerank from one bounded
    /// SQLite snapshot. The caller validates both response bodies, freshness
    /// and the rerank fingerprint derived from this wide answer before reuse.
    ///
    /// A concurrent publication can leave this read with the old complete
    /// pair or the new complete pair, never stages from different commits.
    /// Unrelated cache/lease writes do not turn a valid pair into a miss.
    /// Store incarnation and generation are checked in the same snapshot and
    /// rechecked after it ends, so a concurrent clear still invalidates reuse.
    pub fn evaluation(
        mut self,
        invocation: &ProcessInvocation,
        cx: &Cx,
        namespace: [u8; 32],
        wide_fingerprint: RequestFingerprint,
    ) -> Result<(Self, Option<CachedEvaluation>), StoreError> {
        let clock = invocation.clock();
        let child = cx.clone();
        run_blocking_leaf(
            invocation,
            cx,
            BlockingLeafKind::Database,
            false,
            move || {
                configure(&self.connection, clock, &child)?;
                self.directory
                    .verify_database_file(&self.file, clock, &child)?;
                refresh_busy_limit(&self.connection, clock, &child)?;
                let generation = sql_integer(self.stamp.generation)?;
                let tx = self
                    .connection
                    .transaction_with_behavior(TransactionBehavior::Deferred)?;
                check_stamp(&tx, self.stamp)?;
                let evaluation =
                    read_evaluation(&tx, generation, namespace, wide_fingerprint, || {
                        check_work(clock, &child)
                    })?;
                tx.finish()?;
                self.directory
                    .verify_database_file(&self.file, clock, &child)?;
                check_stamp(&self.connection, self.stamp)?;
                check_work(clock, &child)?;
                Ok((self, evaluation))
            },
        )
        .map_err(StoreError::Runtime)?
        .value
    }
}

/// Only response rows are read while this transaction is held. Decoding Jev
/// responses, deriving shortlists and all provider work happen after it ends.
fn read_evaluation(
    tx: &Transaction<'_>,
    generation: i64,
    namespace: [u8; 32],
    wide_fingerprint: RequestFingerprint,
    mut checkpoint: impl FnMut() -> Result<(), StoreError>,
) -> Result<Option<CachedEvaluation>, StoreError> {
    let Some(wide) = read_response(
        tx,
        generation,
        namespace,
        RequestStage::Wide,
        wide_fingerprint,
    )?
    else {
        return Ok(None);
    };
    checkpoint()?;
    // Atomic publication retains at most one rerank in each slot. Legacy or
    // malformed slots with multiple reranks cannot prove which was paired;
    // refuse them without allocating every response or disabling the store.
    let mut query = tx.prepare(
        "SELECT fingerprint FROM sr_cache_response \
         WHERE generation=?1 AND namespace=?2 AND stage='rerank' LIMIT 2",
    )?;
    let mut rows = query.query(params![generation, &namespace[..]])?;
    let rerank_fingerprint = rows
        .next()?
        .map(|row| row.get::<_, Vec<u8>>(0))
        .transpose()?;
    if rows.next()?.is_some() {
        return Ok(None);
    }
    let rerank = match rerank_fingerprint {
        Some(bytes) => {
            let fingerprint =
                RequestFingerprint::from_bytes(bytes.try_into().map_err(|_| StoreError::Corrupt)?);
            read_response(tx, generation, namespace, RequestStage::Rerank, fingerprint)?
        }
        None => None,
    };
    checkpoint()?;
    Ok(Some(CachedEvaluation { wide, rerank }))
}

pub(super) fn read_response(
    tx: &Transaction<'_>,
    generation: i64,
    namespace: [u8; 32],
    stage: RequestStage,
    fingerprint: RequestFingerprint,
) -> Result<Option<CachedResponseEntry>, StoreError> {
    let row = tx
        .query_row(
            "SELECT response, received_at_unix_ms, ttl_seconds, model, \
             model_revision, input_tokens, output_tokens, received_boot_id, \
             received_boot_ms FROM sr_cache_response \
             WHERE generation=?1 AND namespace=?2 AND stage=?3 AND fingerprint=?4",
            params![
                generation,
                &namespace[..],
                stage.as_str(),
                &fingerprint.as_bytes()[..]
            ],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                ))
            },
        )
        .optional()?;
    // Preserve boot-clock expiration as well as the caller's wall-clock check:
    // stepping the wall clock backwards cannot extend a response's lifetime.
    let row = row.filter(|(_, _, ttl, _, _, _, _, boot_id, boot_ms)| {
        let (Some(boot_id), Some(boot_ms), Some((now_id, now_ms))) =
            (boot_id, boot_ms, boot_clock())
        else {
            return true;
        };
        let ttl_ms = u64::try_from(*ttl).unwrap_or(0).saturating_mul(1_000);
        *boot_id != now_id || now_ms.saturating_sub(u64::try_from(*boot_ms).unwrap_or(0)) < ttl_ms
    });
    row.map(
        |(response, received, ttl, model, revision, input, output, _, _)| {
            let unsigned = |v: i64| u64::try_from(v).map_err(|_| StoreError::Corrupt);
            Ok(CachedResponseEntry {
                stage,
                request_fingerprint: fingerprint,
                response_bytes: response,
                received_at_unix_ms: unsigned(received)?,
                ttl_seconds: u32::try_from(ttl)
                    .ok()
                    .filter(|t| (1..=MAX_RESPONSE_TTL_SECONDS).contains(t))
                    .ok_or(StoreError::Corrupt)?,
                model,
                model_revision: revision,
                original_usage: Usage {
                    input_tokens: unsigned(input)?,
                    output_tokens: unsigned(output)?,
                },
                attempt_id: None,
            })
        },
    )
    .transpose()
}

#[derive(Clone, Copy)]
struct Revision {
    data_version: i64,
    total_changes: i64,
}

#[derive(Default)]
pub(super) struct ResponseReadView {
    wide: Option<([u8; 32], Revision)>,
}

impl ResponseReadView {
    /// Call after check_stamp has established the transaction's read snapshot,
    /// before reading a response. A new Wide starts a fresh pair lookup. A
    /// standalone Rerank or one in another namespace does not reuse its view.
    /// Unrelated committed changes may conservatively reject a cache hit.
    pub(super) fn observe(
        &mut self,
        tx: &Transaction<'_>,
        namespace: [u8; 32],
        stage: RequestStage,
    ) -> Result<(), StoreError> {
        let revision = Revision {
            data_version: tx.pragma_query_value(None, "data_version", |row| row.get(0))?,
            total_changes: tx.query_row("SELECT total_changes()", [], |row| row.get(0))?,
        };
        match stage {
            RequestStage::Wide => self.wide = Some((namespace, revision)),
            RequestStage::Rerank => {
                if let Some((wide_namespace, wide)) = self.wide
                    && wide_namespace == namespace
                    && (wide.data_version != revision.data_version
                        || wide.total_changes != revision.total_changes)
                {
                    return Err(StoreError::StaleGeneration);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const NAMESPACE: [u8; 32] = [3; 32];
    const WIDE: RequestFingerprint = RequestFingerprint::from_bytes([4; 32]);
    const RERANK: RequestFingerprint = RequestFingerprint::from_bytes([5; 32]);

    fn database() -> (Connection, Connection) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path: PathBuf = std::env::temp_dir().join(format!(
            "sr-atomic-cache-read-{}-{}-{}.sqlite3",
            std::process::id(),
            super::super::cache_wall_clock_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let mut reader = Connection::open(&path).unwrap();
        reader.pragma_update(None, "journal_mode", "WAL").unwrap();
        reader.execute_batch(super::super::RESPONSE_DDL).unwrap();
        let writer = Connection::open(path).unwrap();
        let tx = reader.transaction().unwrap();
        for (stage, fingerprint, body) in [
            (RequestStage::Wide, WIDE, b"old-wide".as_slice()),
            (RequestStage::Rerank, RERANK, b"old-rerank".as_slice()),
        ] {
            let now = super::super::cache_wall_clock_ms();
            super::super::publication::write_response(
                &tx,
                0,
                NAMESPACE,
                &CachedResponseEntry {
                    stage,
                    request_fingerprint: fingerprint,
                    response_bytes: body.to_vec(),
                    received_at_unix_ms: now,
                    ttl_seconds: 600,
                    model: "jev-test".into(),
                    model_revision: None,
                    original_usage: Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                    },
                    attempt_id: None,
                },
                now,
            )
            .unwrap();
        }
        tx.commit().unwrap();
        (reader, writer)
    }

    fn bodies(evaluation: CachedEvaluation) -> (Vec<u8>, Vec<u8>) {
        (
            evaluation.wide.response_bytes,
            evaluation.rerank.unwrap().response_bytes,
        )
    }

    #[test]
    fn atomic_pair_read_retains_the_original_pair_across_concurrent_replacement() {
        let (mut reader, writer) = database();
        let tx = reader.transaction().unwrap();
        let mut committed = false;
        let pair = read_evaluation(&tx, 0, NAMESPACE, WIDE, || {
            if !committed {
                // This commit occurs after the wide row was read and before
                // reading its rerank. A separate transaction per stage would
                // either mix these generations or reject an otherwise valid hit.
                writer
                    .execute_batch(
                        "BEGIN IMMEDIATE; \
                     UPDATE sr_cache_response SET response=CAST('new-' || stage AS BLOB); \
                     COMMIT;",
                    )
                    .unwrap();
                committed = true;
            }
            Ok(())
        })
        .unwrap()
        .unwrap();
        assert!(committed);
        assert_eq!(bodies(pair), (b"old-wide".to_vec(), b"old-rerank".to_vec()));
        tx.finish().unwrap();
        let tx = reader.transaction().unwrap();
        let pair = read_evaluation(&tx, 0, NAMESPACE, WIDE, || Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(bodies(pair), (b"new-wide".to_vec(), b"new-rerank".to_vec()));
    }

    #[test]
    fn unrelated_committed_write_does_not_refuse_an_atomic_pair_hit() {
        let (mut reader, writer) = database();
        writer
            .execute_batch("CREATE TABLE peer_activity (value INTEGER)")
            .unwrap();
        let tx = reader.transaction().unwrap();
        let pair = read_evaluation(&tx, 0, NAMESPACE, WIDE, || {
            writer
                .execute("INSERT INTO peer_activity VALUES (1)", [])
                .unwrap();
            Ok(())
        })
        .unwrap()
        .unwrap();
        assert_eq!(bodies(pair), (b"old-wide".to_vec(), b"old-rerank".to_vec()));
        tx.finish().unwrap();
        assert_eq!(
            writer
                .query_row("SELECT count(*) FROM peer_activity", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn atomic_pair_read_requires_the_exact_wide_and_unique_rerank() {
        let (mut reader, writer) = database();
        let tx = reader.transaction().unwrap();
        assert!(
            read_evaluation(&tx, 0, [9; 32], WIDE, || Ok(()))
                .unwrap()
                .is_none()
        );
        assert!(
            read_evaluation(&tx, 1, NAMESPACE, WIDE, || Ok(()))
                .unwrap()
                .is_none()
        );
        assert!(
            read_evaluation(&tx, 0, NAMESPACE, RERANK, || Ok(()))
                .unwrap()
                .is_none()
        );
        tx.finish().unwrap();
        writer.execute(
            "INSERT INTO sr_cache_response \
             SELECT generation,namespace,stage,?1,response,received_at_unix_ms,ttl_seconds, \
                    model,model_revision,input_tokens,output_tokens,received_boot_id,received_boot_ms \
             FROM sr_cache_response WHERE stage='rerank'",
            [&[9u8; 32][..]],
        ).unwrap();
        let tx = reader.transaction().unwrap();
        assert!(
            read_evaluation(&tx, 0, NAMESPACE, WIDE, || Ok(()))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn atomic_pair_read_preserves_wide_only_and_boot_clock_expiration() {
        let (mut reader, writer) = database();
        writer
            .execute("DELETE FROM sr_cache_response WHERE stage='rerank'", [])
            .unwrap();
        let tx = reader.transaction().unwrap();
        let pair = read_evaluation(&tx, 0, NAMESPACE, WIDE, || Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(pair.wide.response_bytes, b"old-wide");
        assert!(pair.rerank.is_none());
        tx.finish().unwrap();
        if let Some((boot_id, boot_ms)) = boot_clock() {
            // Keep the wall-clock receipt fresh: only the monotonic boot
            // witness proves this response expired after a clock adjustment.
            if boot_ms >= 1_000 {
                writer.execute(
                    "UPDATE sr_cache_response SET ttl_seconds=1,received_boot_id=?1,received_boot_ms=?2",
                    params![boot_id, sql_integer(boot_ms - 1_000).unwrap()],
                ).unwrap();
                let tx = reader.transaction().unwrap();
                assert!(
                    read_evaluation(&tx, 0, NAMESPACE, WIDE, || Ok(()))
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
}
