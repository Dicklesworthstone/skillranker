//! Bounded historical ranking inspection through the qualified ledger connection.
//! A retained record does not establish that a skill is currently loadable.

use super::{
    CACHE_EVIDENCE_SCHEMA_VERSION, CacheLookupStatus, DEFAULT_RETENTION_MS, LedgerAccess,
    LedgerLocation, LedgerOpen, LedgerStore, MAX_SNAPSHOT_METADATA_BYTES,
    RANKING_EVIDENCE_SCHEMA_VERSION, RankingEvidence, SnapshotMember, StoreError, bounded_metadata,
    check_stamp, check_work, open_blocking, read_snapshot, refresh_busy_limit, validated_snapshot,
};
use crate::blocking::{BlockingLeafKind, run_blocking_leaf};
use crate::runtime::{EntryClock, ProcessInvocation};
use asupersync::Cx;
use rusqlite::{OptionalExtension, Row, params};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InspectionScope {
    pub workspace_root: String,
    pub session_id: String,
    pub agent_branch: String,
}

#[derive(Clone, Debug)]
pub enum InspectionQuery {
    Unambiguous,
    Event(String),
    LatestInScope(InspectionScope),
}

#[derive(Clone, Debug, PartialEq)]
pub struct InspectionCandidate {
    pub rank: usize,
    pub skill_id: String,
    pub invocation_name: Option<String>,
    pub content_hash: Option<String>,
    pub rank_score: Option<f64>,
    pub fit: Option<f64>,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RankingInspection {
    pub scope: InspectionScope,
    pub event_id: String,
    pub recorded_at_unix_ms: u64,
    pub decision: String,
    pub reason: String,
    pub evidence: RankingEvidence,
    pub candidates: Vec<InspectionCandidate>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InspectionRead {
    Empty,
    Ambiguous,
    Found(RankingInspection),
}

fn bounded_text(row: &Row<'_>, index: usize, max: usize) -> rusqlite::Result<String> {
    let value = row.get_ref(index)?.as_str()?;
    if !bounded_metadata(value, max) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(value.to_owned())
}

fn optional_text(row: &Row<'_>, index: usize, max: usize) -> rusqlite::Result<Option<String>> {
    if matches!(row.get_ref(index)?, rusqlite::types::ValueRef::Null) {
        Ok(None)
    } else {
        bounded_text(row, index, max).map(Some)
    }
}

fn probability(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<f64>> {
    let value: Option<f64> = row.get(index)?;
    if value.is_some_and(|number| !number.is_finite() || !(0.0..=1.0).contains(&number)) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(value)
}

pub fn inspect_recorded_ranking(
    invocation: &ProcessInvocation,
    cx: &Cx,
    location: LedgerLocation,
    query: InspectionQuery,
) -> Result<InspectionRead, StoreError> {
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
            let store = match open_blocking(clock, &child, LedgerAccess::ExistingOnly, location)? {
                LedgerOpen::Ready(store) | LedgerOpen::ReadOnly(store) => store,
                LedgerOpen::Missing => return Err(StoreError::Missing),
                LedgerOpen::Disabled => return Err(StoreError::Uninitialized),
            };
            store.inspect_ranking(clock, &child, as_of_unix_ms, &query)
        },
    )
    .map_err(StoreError::Runtime)?
    .value
}

impl LedgerStore {
    pub fn inspect_ranking(
        &self,
        clock: EntryClock,
        cx: &Cx,
        as_of_unix_ms: i64,
        query: &InspectionQuery,
    ) -> Result<InspectionRead, StoreError> {
        check_work(clock, cx)?;
        self.directory.verify_database_file(&self.file, clock, cx)?;
        refresh_busy_limit(&self.connection, clock, cx)?;
        if as_of_unix_ms < 0 {
            return Err(StoreError::InvalidRecord);
        }
        let event_id = match query {
            InspectionQuery::Unambiguous | InspectionQuery::LatestInScope(_) => None,
            InspectionQuery::Event(id) if bounded_metadata(id, 256) => Some(id.as_str()),
            InspectionQuery::Event(_) => return Err(StoreError::InvalidRecord),
        };
        let selected_scope = match query {
            InspectionQuery::LatestInScope(scope) => {
                if !bounded_metadata(&scope.workspace_root, 4096)
                    || !bounded_metadata(&scope.session_id, 256)
                    || !bounded_metadata(&scope.agent_branch, 256)
                {
                    return Err(StoreError::InvalidRecord);
                }
                Some(scope)
            }
            _ => None,
        };
        let cutoff = as_of_unix_ms.saturating_sub(DEFAULT_RETENTION_MS);
        let snapshot = self.connection.unchecked_transaction()?;
        check_stamp(&snapshot, self.stamp)?;

        // Never guess which live session the user meant from a global newest row.
        if matches!(query, InspectionQuery::Unambiguous) {
            let scopes = {
                let mut statement = snapshot.prepare(
                    "SELECT DISTINCT workspace_root, session_id, agent_branch
                     FROM ranking_events
                     WHERE created_at_unix_ms >= ?1 AND created_at_unix_ms <= ?2
                     LIMIT 2",
                )?;
                let rows = statement.query_map(params![cutoff, as_of_unix_ms], |row| {
                    Ok((
                        bounded_text(row, 0, 4096)?,
                        bounded_text(row, 1, 256)?,
                        bounded_text(row, 2, 256)?,
                    ))
                })?;
                rows.collect::<Result<Vec<_>, _>>()?
            };
            if scopes.len() > 1 {
                self.directory.verify_database_file(&self.file, clock, cx)?;
                check_work(clock, cx)?;
                return Ok(InspectionRead::Ambiguous);
            }
        }
        let event = snapshot
            .query_row(
                "SELECT event_id, created_at_unix_ms, decision, reason, snapshot_id,
                        workspace_root, session_id, agent_branch
                 FROM ranking_events
                 WHERE created_at_unix_ms >= ?1 AND created_at_unix_ms <= ?2
                   AND (?3 IS NULL OR event_id = ?3)
                   AND (?4 IS NULL OR (workspace_root = ?4 AND session_id = ?5 AND agent_branch = ?6))
                 ORDER BY created_at_unix_ms DESC, event_id ASC LIMIT 1",
                params![
                    cutoff,
                    as_of_unix_ms,
                    event_id,
                    selected_scope.map(|scope| scope.workspace_root.as_str()),
                    selected_scope.map(|scope| scope.session_id.as_str()),
                    selected_scope.map(|scope| scope.agent_branch.as_str()),
                ],
                |row| {
                    let scope = InspectionScope {
                        workspace_root: bounded_text(row, 5, 4096)?,
                        session_id: bounded_text(row, 6, 256)?,
                        agent_branch: bounded_text(row, 7, 256)?,
                    };
                    Ok((
                        bounded_text(row, 0, 256)?,
                        u64::try_from(row.get::<_, i64>(1)?)
                            .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        bounded_text(row, 2, 32)?,
                        bounded_text(row, 3, 256)?,
                        optional_text(row, 4, 256)?,
                        scope,
                    ))
                },
            )
            .optional()?;
        let result = if let Some((id, recorded_at, decision, reason, snapshot_id, scope)) = event {
            // Read the measurements in the same snapshot as the selected event.
            // Older compatible ledgers and events without retained measurements
            // stay unknown; a decision or candidate score cannot replace them.
            let schema_version: u32 =
                snapshot.pragma_query_value(None, "user_version", |row| row.get(0))?;
            let evidence = if schema_version >= RANKING_EVIDENCE_SCHEMA_VERSION {
                let cache_field = if schema_version >= CACHE_EVIDENCE_SCHEMA_VERSION {
                    "cache_status"
                } else {
                    "NULL"
                };
                snapshot
                    .query_row(
                        &format!(
                            "SELECT needs_skill, context_complete, phase, {cache_field}
                             FROM ranking_evidence WHERE event_id = ?1"
                        ),
                        [&id],
                        |row| {
                            let context_complete = match row.get::<_, Option<i64>>(1)? {
                                None => None,
                                Some(0) => Some(false),
                                Some(1) => Some(true),
                                Some(_) => return Err(rusqlite::Error::InvalidQuery),
                            };
                            Ok(RankingEvidence {
                                needs_skill: probability(row, 0)?,
                                context_complete,
                                phase: optional_text(row, 2, 32)?,
                                cache_status: optional_text(row, 3, 16)?
                                    .map(|value| {
                                        CacheLookupStatus::parse(&value)
                                            .ok_or(rusqlite::Error::InvalidQuery)
                                    })
                                    .transpose()?,
                            })
                        },
                    )
                    .optional()?
                    .unwrap_or_default()
            } else {
                RankingEvidence::default()
            };
            evidence.validate()?;
            let stage = match decision.as_str() {
                "ranked" => Some("rerank"),
                "explicit" => Some("wide"),
                "abstain" | "unavailable" => None,
                _ => return Err(StoreError::InvalidRecord),
            };
            let mut candidates = Vec::new();
            if let Some(stage) = stage {
                let (members, complete): (Vec<SnapshotMember>, bool) =
                    if let Some(snapshot_id) = snapshot_id {
                        let bytes: i64 = snapshot.query_row(
                            "SELECT length(CAST(members_json AS BLOB))
                         FROM roster_snapshots WHERE snapshot_id = ?1",
                            [&snapshot_id],
                            |row| row.get(0),
                        )?;
                        if bytes < 0 || bytes as u64 > MAX_SNAPSHOT_METADATA_BYTES as u64 {
                            return Err(StoreError::InvalidRecord);
                        }
                        let roster = read_snapshot(&snapshot, &snapshot_id)?
                            .ok_or(StoreError::InvalidRecord)?;
                        if roster.workspace_root != scope.workspace_root {
                            return Err(StoreError::InvalidRecord);
                        }
                        validated_snapshot(&roster)?;
                        (
                            Self::parse_snapshot_members(&roster)?,
                            roster.membership_coverage == super::MembershipCoverage::Complete,
                        )
                    } else {
                        (Vec::new(), false)
                    };
                let mut statement = snapshot.prepare(
                    "SELECT rank_position, skill_id, skill_version, rank_score, fit_score
                     FROM ranking_candidates
                     WHERE event_id = ?1 AND stage = ?2 AND excluded = 0
                       AND rank_position BETWEEN 1 AND 5
                     ORDER BY rank_position ASC, skill_id ASC LIMIT 6",
                )?;
                let mut rows = statement.query(params![id, stage])?;
                let mut ranks = BTreeSet::new();
                while let Some(row) = rows.next()? {
                    check_work(clock, cx)?;
                    let rank = usize::try_from(row.get::<_, i64>(0)?)
                        .map_err(|_| StoreError::InvalidRecord)?;
                    if !ranks.insert(rank) || candidates.len() >= 5 {
                        return Err(StoreError::InvalidRecord);
                    }
                    let skill_id = bounded_text(row, 1, 256)?;
                    let version = bounded_text(row, 2, 256)?;
                    let member = members.iter().find(|member| {
                        member.skill_id == skill_id
                            && member.eligible
                            && member.content_hash.as_deref() == Some(version.as_str())
                    });
                    let bound = member.filter(|member| {
                        complete
                            && member.invocation_name.as_ref().is_some_and(|name| {
                                members
                                    .iter()
                                    .filter(|other| {
                                        other.eligible
                                            && other.invocation_name.as_ref() == Some(name)
                                    })
                                    .count()
                                    == 1
                            })
                    });
                    candidates.push(InspectionCandidate {
                        rank,
                        skill_id,
                        invocation_name: bound.and_then(|member| member.invocation_name.clone()),
                        content_hash: bound.and_then(|member| member.content_hash.clone()),
                        rank_score: probability(row, 3)?,
                        fit: probability(row, 4)?,
                        source: member
                            .map_or_else(|| "ledger".into(), |member| member.source.clone()),
                    });
                }
            }
            InspectionRead::Found(RankingInspection {
                scope,
                event_id: id,
                recorded_at_unix_ms: recorded_at,
                decision,
                reason,
                evidence,
                candidates,
            })
        } else {
            InspectionRead::Empty
        };
        check_stamp(&snapshot, self.stamp)?;
        self.directory.verify_database_file(&self.file, clock, cx)?;
        check_work(clock, cx)?;
        drop(snapshot);
        Ok(result)
    }
}
