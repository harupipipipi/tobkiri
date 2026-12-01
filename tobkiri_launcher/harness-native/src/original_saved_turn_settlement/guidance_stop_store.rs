//! Atomic guided-stop publication in the original Turn owner's SQLite store.

use super::{
    DataRoot, Error, Instant, OriginalSavedTurnCheck, PrepFlags, ProfileId, RECORD_LIMIT, Result,
    SELECT_TURN, SQLITE_LOCK_TIMEOUT, SQLITE_WORK_BYTES, TRANSITION_WORK_BYTES, TemporaryCharge,
    Transaction, begin_immediate, commit_current, database_path, indexed_turn_row,
    prepare_connection, sql, storage,
};
use rusqlite::params;
use std::{collections::BTreeSet, sync::Arc};
use tobkiri_canon::{AllocationBudget, CoreBuffer};
use tobkiri_pack_saved_turn_runtime_rust::{
    LEGACY_GUIDANCE_STOP_CHAIN_LEVELS, LEGACY_GUIDANCE_STOP_MAX_ROWS,
    LEGACY_GUIDANCE_STOP_REPLACEMENT_LIMIT, LEGACY_GUIDANCE_STOP_SNAPSHOT_LIMIT,
    LegacyGuidanceStopRow, legacy_guidance_stop_links, legacy_guidance_stop_replacement_updated_at,
};

// Raw bodies retain their own CoreBuffer charges. This separate reservation
// covers the bounded index strings, row vectors and temporary projected links.
// A single shared-codec validation uses the existing 24 MiB charge and drops
// it before invoking the Wasm evaluator or validating the next replacement.
const SNAPSHOT_WORK_BYTES: u64 = 4 * 1024 * 1024;
const UPDATE_TURN: &str =
    "UPDATE turns SET updated_at = ?1, body = ?2 WHERE id = ?3 AND request_id = ?4";

/// Validated updates to publish together under the original capture lock.
#[derive(Debug)]
pub struct OriginalGuidanceStopPlan {
    /// Exact active descendant authorized by the caller, if present.
    pub active_turn_id: Option<String>,
    /// Number of queued auto-send guidance items cancelled by the admitted Pack.
    pub cancelled_guidance: u64,
    /// Replacements keyed only by rows captured in this transaction.
    pub replacements: Vec<OriginalGuidanceStopReplacement>,
}

/// One complete replacement for a captured original owner row.
#[derive(Debug)]
pub struct OriginalGuidanceStopReplacement {
    /// Existing indexed Turn identifier.
    pub turn_id: String,
    /// Exact positive timestamp also present in the replacement body.
    pub updated_at: i64,
    /// Immutable replacement bytes funded by the active owner.
    pub body: CoreBuffer,
}

/// Content-free result of a committed guided stop or an unchanged replay.
#[derive(Debug, PartialEq, Eq)]
pub struct OriginalGuidanceStopReceipt {
    /// Exact active descendant authorized before planning.
    pub active_turn_id: Option<String>,
    /// Number of queued auto-send guidance items cancelled in this publication.
    pub cancelled_guidance: u64,
}

struct CapturedRow {
    turn_id: String,
    request_id: String,
    body: CoreBuffer,
    depth: usize,
}

impl CapturedRow {
    fn borrowed(&self) -> Result<LegacyGuidanceStopRow<'_>> {
        Ok(LegacyGuidanceStopRow {
            turn_id: &self.turn_id,
            request_id: &self.request_id,
            body: self.body.as_str().map_err(|_| Error::InvalidRecord)?,
        })
    }
}

/// Capture, evaluate and publish a guided stop in one original writer transaction.
///
/// The evaluator receives only reachable indexed rows and must not reenter the
/// database. Missing linked rows remain absent from its snapshot. A replay or
/// an inapplicable plan rolls back without offering publication permission.
#[allow(clippy::too_many_arguments)]
pub fn prepare_legacy_guidance_stop_from_admitted_port(
    root: &DataRoot,
    profile: &ProfileId,
    root_turn_id: &str,
    expected_active_turn_id: Option<&str>,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut guard: impl FnMut(OriginalSavedTurnCheck) -> Result<()> + Send + 'static,
    evaluate: impl FnOnce(&[LegacyGuidanceStopRow<'_>]) -> Result<Option<OriginalGuidanceStopPlan>>,
) -> Result<Option<OriginalGuidanceStopReceipt>> {
    if root_turn_id.len() > 256 * 4 {
        return Err(Error::NotFound);
    }
    let mut check = move |phase| {
        if Instant::now() >= deadline {
            return Err(Error::Revoked);
        }
        guard(phase)?;
        if Instant::now() >= deadline {
            return Err(Error::Revoked);
        }
        Ok(())
    };
    check(OriginalSavedTurnCheck::Live)?;
    let _sqlite_funding = TemporaryCharge::new(budget, SQLITE_WORK_BYTES)?;
    let _snapshot_funding = TemporaryCharge::new(budget, SNAPSHOT_WORK_BYTES)?;
    let path = database_path(profile);
    root.with_existing_database(&path, |connection| {
        check(OriginalSavedTurnCheck::Live)?;
        prepare_connection(connection, deadline).map_err(sql)?;
        let lock_deadline = (Instant::now() + SQLITE_LOCK_TIMEOUT).min(deadline);
        let transaction = begin_immediate(connection, lock_deadline, &mut || {
            check(OriginalSavedTurnCheck::Live)
        })?;
        let mut live = || check(OriginalSavedTurnCheck::Live);
        let snapshot =
            capture_reachable_rows(&transaction, profile, root_turn_id, budget, &mut live)?;
        live()?;
        let plan = {
            let rows = snapshot
                .iter()
                .map(CapturedRow::borrowed)
                .collect::<Result<Vec<_>>>()?;
            evaluate(&rows)?
        };
        live()?;
        let Some(plan) = plan else {
            transaction.rollback().map_err(sql)?;
            return Ok(None);
        };
        validate_plan(
            profile,
            expected_active_turn_id,
            &snapshot,
            &plan,
            budget,
            &mut live,
        )?;
        if plan.replacements.is_empty() {
            live()?;
            transaction.rollback().map_err(sql)?;
        } else {
            for replacement in &plan.replacements {
                live()?;
                let captured = snapshot
                    .iter()
                    .find(|row| row.turn_id == replacement.turn_id)
                    .ok_or(Error::InvalidRecord)?;
                let body = replacement
                    .body
                    .as_str()
                    .map_err(|_| Error::InvalidRecord)?;
                let changed = transaction
                    .prepare_with_flags(UPDATE_TURN, PrepFlags::SQLITE_PREPARE_NO_VTAB)
                    .map_err(sql)?
                    .execute(params![
                        replacement.updated_at,
                        body,
                        replacement.turn_id,
                        captured.request_id,
                    ])
                    .map_err(sql)?;
                if changed != 1 {
                    return Err(Error::Storage);
                }
            }
            commit_current(connection, transaction, deadline, move || {
                check(OriginalSavedTurnCheck::Live)?;
                check(OriginalSavedTurnCheck::Publish)
            })?;
        }
        Ok(Some(OriginalGuidanceStopReceipt {
            active_turn_id: plan.active_turn_id,
            cancelled_guidance: plan.cancelled_guidance,
        }))
    })
    .map_err(storage)?
}

fn capture_reachable_rows(
    transaction: &Transaction<'_>,
    profile: &ProfileId,
    root_turn_id: &str,
    budget: &Arc<dyn AllocationBudget>,
    live: &mut impl FnMut() -> Result<()>,
) -> Result<Vec<CapturedRow>> {
    let mut total_bytes = 0;
    let root = capture_row(
        transaction,
        profile,
        root_turn_id,
        0,
        LEGACY_GUIDANCE_STOP_MAX_ROWS,
        &mut total_bytes,
        budget,
        live,
    )?
    .ok_or(Error::NotFound)?;
    let mut captured = vec![root];
    let mut next = 0;
    while next < captured.len() {
        live()?;
        let owner = &captured[next];
        let depth = owner.depth;
        // Capture the children of the ninth owner layer, but let the Pack
        // enforce the original depth/cycle rules against those exact rows.
        if depth < LEGACY_GUIDANCE_STOP_CHAIN_LEVELS {
            let links = {
                let _codec_funding = TemporaryCharge::new(budget, TRANSITION_WORK_BYTES)?;
                legacy_guidance_stop_links(profile.as_str(), &owner.borrowed()?)?
            };
            for child_id in links {
                live()?;
                if captured.iter().any(|row| row.turn_id == child_id) {
                    continue;
                }
                if let Some(child) = capture_row(
                    transaction,
                    profile,
                    &child_id,
                    depth + 1,
                    LEGACY_GUIDANCE_STOP_MAX_ROWS - captured.len(),
                    &mut total_bytes,
                    budget,
                    live,
                )? {
                    captured.push(child);
                }
            }
        }
        next += 1;
    }
    Ok(captured)
}

#[allow(clippy::too_many_arguments)]
fn capture_row(
    transaction: &Transaction<'_>,
    profile: &ProfileId,
    turn_id: &str,
    depth: usize,
    remaining_rows: usize,
    total_bytes: &mut usize,
    budget: &Arc<dyn AllocationBudget>,
    live: &mut impl FnMut() -> Result<()>,
) -> Result<Option<CapturedRow>> {
    live()?;
    let mut select = transaction
        .prepare_with_flags(SELECT_TURN, PrepFlags::SQLITE_PREPARE_NO_VTAB)
        .map_err(sql)?;
    let mut rows = select.query([turn_id]).map_err(sql)?;
    live()?;
    let Some(row) = rows.next().map_err(sql)? else {
        return Ok(None);
    };
    let row = indexed_turn_row(row, profile, turn_id)?;
    if remaining_rows == 0 || row.turn_id.len() > 256 || row.request_id.len() > 256 {
        return Err(Error::Capacity);
    }
    let row_bytes = row.turn_id.len() + row.request_id.len() + row.body.len();
    let next_bytes = total_bytes.checked_add(row_bytes).ok_or(Error::Capacity)?;
    if next_bytes > LEGACY_GUIDANCE_STOP_SNAPSHOT_LIMIT {
        return Err(Error::Capacity);
    }
    let captured = CapturedRow {
        turn_id: row.turn_id.to_owned(),
        request_id: row.request_id.to_owned(),
        body: CoreBuffer::copy_from(row.body.as_bytes(), budget).map_err(|_| Error::Capacity)?,
        depth,
    };
    live()?;
    if rows.next().map_err(sql)?.is_some() {
        return Err(Error::InvalidRecord);
    }
    *total_bytes = next_bytes;
    Ok(Some(captured))
}

fn validate_plan(
    profile: &ProfileId,
    expected_active_turn_id: Option<&str>,
    snapshot: &[CapturedRow],
    plan: &OriginalGuidanceStopPlan,
    budget: &Arc<dyn AllocationBudget>,
    live: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    if plan.active_turn_id.as_deref() != expected_active_turn_id {
        return Err(Error::Conflict);
    }
    if plan
        .active_turn_id
        .as_ref()
        .is_some_and(|id| !snapshot.iter().any(|row| row.turn_id == *id))
        || plan.replacements.len() > snapshot.len()
    {
        return Err(Error::InvalidRecord);
    }
    let mut seen = BTreeSet::new();
    let mut total_bytes = 0_usize;
    for replacement in &plan.replacements {
        live()?;
        let captured = snapshot
            .iter()
            .find(|row| row.turn_id == replacement.turn_id)
            .ok_or(Error::InvalidRecord)?;
        if !seen.insert(replacement.turn_id.as_str())
            || replacement.updated_at <= 0
            || replacement.body.len() > RECORD_LIMIT
        {
            return Err(Error::InvalidRecord);
        }
        total_bytes = total_bytes
            .checked_add(replacement.turn_id.len() + replacement.body.len())
            .ok_or(Error::Capacity)?;
        if total_bytes > LEGACY_GUIDANCE_STOP_REPLACEMENT_LIMIT {
            return Err(Error::Capacity);
        }
        let row = LegacyGuidanceStopRow {
            turn_id: &captured.turn_id,
            request_id: &captured.request_id,
            body: replacement
                .body
                .as_str()
                .map_err(|_| Error::InvalidRecord)?,
        };
        let _codec_funding = TemporaryCharge::new(budget, TRANSITION_WORK_BYTES)?;
        if legacy_guidance_stop_replacement_updated_at(profile.as_str(), &row)?
            != replacement.updated_at
        {
            return Err(Error::InvalidRecord);
        }
    }
    live()
}
