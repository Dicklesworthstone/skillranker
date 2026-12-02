//! Read-only, workspace-scoped comparisons of the estimates actually retained
//! in both ranking stages. Metadata cannot reconstruct omitted provider options.

use super::{
    DEFAULT_RETENTION_MS, IN_FLIGHT_REASON, LedgerAccess, LedgerLocation, LedgerOpen, LedgerStore,
    RANKING_EVIDENCE_SCHEMA_VERSION, StoreError, bounded_metadata, check_stamp, check_work,
    open_blocking, refresh_busy_limit,
};
use crate::blocking::{BlockingLeafKind, run_blocking_leaf};
use crate::experiments::{
    DESCRIPTION_HISTORY_EVENT_LIMIT, DescriptionHistoryAccumulator, DescriptionHistoryEvent,
    DescriptionRankingHistory, DescriptionRevision, DescriptionStageEstimate,
};
use crate::runtime::{EntryClock, ProcessInvocation};
use asupersync::Cx;
use rusqlite::{Row, params};
use std::collections::BTreeSet;

const WIDE_CANDIDATE_LIMIT: usize = 254;
const RERANK_CANDIDATE_LIMIT: usize = 32;

fn text(row: &Row<'_>, column: usize, max: usize) -> rusqlite::Result<String> {
    let text = row.get_ref(column)?.as_str()?;
    if !bounded_metadata(text, max) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(text.to_owned())
}

fn probability(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<f64>> {
    let value: Option<f64> = row.get(column)?;
    if value.is_some_and(|number| !number.is_finite() || !(0.0..=1.0).contains(&number)) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(value)
}

/// Absence is optional for default doctor inspection. An unreadable or invalid
/// store is an error, not an empty history or a claim of no disagreements.
pub fn inspect_description_history(
    invocation: &ProcessInvocation,
    cx: &Cx,
    location: LedgerLocation,
    workspace: String,
    revisions: Vec<DescriptionRevision>,
) -> Result<Option<DescriptionRankingHistory>, StoreError> {
    if !bounded_metadata(&workspace, 4096) || revisions.len() > crate::limits::DISCOVERY_FILES.max()
    {
        return Err(StoreError::InvalidRecord);
    }
    let mut ids = BTreeSet::new();
    for revision in &revisions {
        if !bounded_metadata(&revision.skill_id, 256)
            || !bounded_metadata(&revision.invocation_name, 1024)
            || !bounded_metadata(&revision.content_hash, 256)
            || !ids.insert(&revision.skill_id)
        {
            return Err(StoreError::InvalidRecord);
        }
    }
    drop(ids);
    let clock = invocation.clock();
    let child = cx.clone();
    let as_of_unix_ms =
        i64::try_from(clock.entry_wall_clock_unix_ms()).map_err(|_| StoreError::InvalidRecord)?;
    run_blocking_leaf(
        invocation,
        cx,
        BlockingLeafKind::Database,
        false,
        move || {
            let store = match open_blocking(clock, &child, LedgerAccess::ReadOnly, location)? {
                LedgerOpen::Ready(store) | LedgerOpen::ReadOnly(store) => store,
                LedgerOpen::Missing => return Ok(None),
                LedgerOpen::Disabled => return Err(StoreError::Uninitialized),
            };
            store
                .description_history(clock, &child, as_of_unix_ms, &workspace, revisions)
                .map(Some)
        },
    )
    .map_err(StoreError::Runtime)?
    .value
}

impl LedgerStore {
    fn description_history(
        &self,
        clock: EntryClock,
        cx: &Cx,
        as_of_unix_ms: i64,
        workspace: &str,
        revisions: Vec<DescriptionRevision>,
    ) -> Result<DescriptionRankingHistory, StoreError> {
        check_work(clock, cx)?;
        self.directory.verify_database_file(&self.file, clock, cx)?;
        refresh_busy_limit(&self.connection, clock, cx)?;
        let cutoff_unix_ms = as_of_unix_ms.saturating_sub(DEFAULT_RETENTION_MS);
        let snapshot = self.connection.unchecked_transaction()?;
        check_stamp(&snapshot, self.stamp)?;
        let schema_version: u32 =
            snapshot.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let (context, join) = if schema_version >= RANKING_EVIDENCE_SCHEMA_VERSION {
            (
                "m.context_complete",
                "LEFT JOIN ranking_evidence m ON m.event_id = e.event_id",
            )
        } else {
            ("NULL", "")
        };
        let mut events = {
            let sql = format!(
                "SELECT e.event_id, e.created_at_unix_ms, {context}
                 FROM ranking_events e {join}
                 WHERE e.workspace_root = ?1
                   AND e.created_at_unix_ms >= ?2 AND e.created_at_unix_ms <= ?3
                   AND e.decision != 'explicit'
                   AND NOT (e.decision = 'unavailable' AND e.exposure_state = 'generated' AND e.reason = ?4)
                 ORDER BY e.created_at_unix_ms DESC, e.event_id ASC LIMIT ?5"
            );
            let mut statement = snapshot.prepare(&sql)?;
            let mut rows = statement.query(params![
                workspace,
                cutoff_unix_ms,
                as_of_unix_ms,
                IN_FLIGHT_REASON,
                DESCRIPTION_HISTORY_EVENT_LIMIT + 1,
            ])?;
            let mut events = Vec::new();
            while let Some(row) = rows.next()? {
                check_work(clock, cx)?;
                let context_complete = match row.get::<_, Option<i64>>(2)? {
                    None => None,
                    Some(0) => Some(false),
                    Some(1) => Some(true),
                    Some(_) => return Err(StoreError::InvalidRecord),
                };
                events.push(DescriptionHistoryEvent {
                    event_id: text(row, 0, 256)?,
                    recorded_at_unix_ms: row.get(1)?,
                    context_complete,
                    wide: Vec::new(),
                    rerank: Vec::new(),
                });
            }
            events
        };
        let events_truncated = events.len() > DESCRIPTION_HISTORY_EVENT_LIMIT;
        events.truncate(DESCRIPTION_HISTORY_EVENT_LIMIT);
        let mut accumulator = DescriptionHistoryAccumulator::new(
            revisions,
            schema_version,
            as_of_unix_ms,
            cutoff_unix_ms,
            events_truncated,
        );
        let mut statement = snapshot.prepare(
            "SELECT stage, skill_id, skill_version,
                    COALESCE(normalized_probability, raw_probability), fit_score,
                    excluded, exclusion_reason
             FROM ranking_candidates WHERE event_id = ?1
             ORDER BY stage, skill_id LIMIT ?2",
        )?;
        for mut event in events {
            check_work(clock, cx)?;
            let mut rows = statement.query(params![
                event.event_id,
                WIDE_CANDIDATE_LIMIT + RERANK_CANDIDATE_LIMIT + 1,
            ])?;
            while let Some(row) = rows.next()? {
                check_work(clock, cx)?;
                let stage = text(row, 0, 16)?;
                let excluded = match row.get::<_, i64>(5)? {
                    0 => false,
                    1 => true,
                    _ => return Err(StoreError::InvalidRecord),
                };
                // Local restrictions and arbitrary legacy reason strings do not
                // become model corrections or get copied into the report.
                let exclusion_reason = if excluded {
                    let reason = row.get_ref(6)?;
                    let reason = if matches!(reason, rusqlite::types::ValueRef::Null) {
                        None
                    } else {
                        Some(reason.as_str()?)
                    };
                    match reason {
                        Some("low-fit") => Some("low-fit".into()),
                        Some("not-above-none") => Some("not-above-none".into()),
                        _ => None,
                    }
                } else {
                    None
                };
                let estimate = DescriptionStageEstimate {
                    skill_id: text(row, 1, 256)?,
                    content_hash: text(row, 2, 256)?,
                    probability: probability(row, 3)?,
                    fit: probability(row, 4)?,
                    exclusion_reason,
                };
                let target = match stage.as_str() {
                    "wide" if event.wide.len() < WIDE_CANDIDATE_LIMIT => &mut event.wide,
                    "rerank" if event.rerank.len() < RERANK_CANDIDATE_LIMIT => &mut event.rerank,
                    _ => return Err(StoreError::InvalidRecord),
                };
                target.push(estimate);
            }
            accumulator.observe(event);
        }
        drop(statement);
        check_stamp(&snapshot, self.stamp)?;
        self.directory.verify_database_file(&self.file, clock, cx)?;
        check_work(clock, cx)?;
        drop(snapshot);
        Ok(accumulator.finish())
    }
}
