//! Plan the original owner's atomic stop across a completed guidance chain.

use super::{
    Error, LegacySavedTurnCancellation, ObjectFields, RECORD_LIMIT, Result, Transition,
    append_event, cancel, integer, load_record, object, string,
};
use ordered_python_compat::PyValue;
use std::collections::{BTreeMap, BTreeSet};

/// Number of completed owner levels examined by the original stop operation.
pub const LEGACY_GUIDANCE_STOP_CHAIN_LEVELS: usize = 9;
/// Maximum indexed rows held by the native snapshot.
pub const LEGACY_GUIDANCE_STOP_MAX_ROWS: usize = 128;
/// Maximum combined UTF-8 size of the rows and their index fields.
pub const LEGACY_GUIDANCE_STOP_SNAPSHOT_LIMIT: usize = 2 * RECORD_LIMIT;
/// Cumulative replacement bytes with space for the new events.
pub const LEGACY_GUIDANCE_STOP_REPLACEMENT_LIMIT: usize =
    LEGACY_GUIDANCE_STOP_SNAPSHOT_LIMIT + 16 * 1024;

/// One physical row captured by the original Turn owner's SQLite transaction.
pub struct LegacyGuidanceStopRow<'a> {
    /// Turn ID from the SQLite index.
    pub turn_id: &'a str,
    /// Request ID from the SQLite index.
    pub request_id: &'a str,
    /// Exact owner JSON.
    pub body: &'a str,
}

/// The active child and all row updates to commit together under the capture lock.
#[derive(Debug)]
pub struct LegacyGuidanceStopPlan {
    /// Active descendant authorized by the caller, if present.
    pub active_turn_id: Option<String>,
    /// Number of queued auto-send items cancelled across completed owners.
    pub cancelled_guidance: u64,
    /// Completed owners in traversal order, followed by an updated active child.
    pub replacements: Vec<LegacyGuidanceStopReplacement>,
}

/// Owner row replacement keyed by its existing physical index.
#[derive(Debug)]
pub struct LegacyGuidanceStopReplacement {
    /// Existing turn ID.
    pub turn_id: String,
    /// Indexed timestamp from the resulting body.
    pub updated_at: i64,
    /// Exact ordered owner JSON to persist.
    pub body: Vec<u8>,
}

/// Return indexed row references to capture under the original write lock.
/// The plan independently validates the links against the captured target rows.
pub fn legacy_guidance_stop_links(
    profile: &str,
    row: &LegacyGuidanceStopRow<'_>,
) -> Result<Vec<String>> {
    let turn = load_record(profile, row.turn_id, row.request_id, row.body.as_bytes())?;
    if turn.string("status") != Some("completed") {
        return Ok(Vec::new());
    }
    let mut links = Vec::new();
    for id in turn
        .array("guidance")
        .ok_or(Error::InvalidRecord)?
        .iter()
        .filter_map(|item| item.string("followup_turn_id"))
    {
        if id.len() > 256 || links.len() == LEGACY_GUIDANCE_STOP_MAX_ROWS {
            return Err(Error::Capacity);
        }
        links.push(id.to_owned());
    }
    Ok(links)
}

/// Validate identity and read the exact indexed timestamp for a replacement.
pub fn legacy_guidance_stop_replacement_updated_at(
    profile: &str,
    row: &LegacyGuidanceStopRow<'_>,
) -> Result<i64> {
    indexed_timestamp(&load_record(
        profile,
        row.turn_id,
        row.request_id,
        row.body.as_bytes(),
    )?)
}

/// Plan queued guidance cancellation and one linked child's stop intent.
///
/// The owner retains the same transaction for the snapshot and all replacements.
/// The host must authorize the expected active child before calling. The plan
/// carries no authority to signal execution or confirm a terminal outcome.
pub fn prepare_legacy_guidance_stop(
    profile: &str,
    root_turn_id: &str,
    expected_active_turn_id: Option<&str>,
    rows: &[LegacyGuidanceStopRow<'_>],
    clock: &mut impl FnMut() -> Result<i64>,
) -> Result<Option<LegacyGuidanceStopPlan>> {
    if rows.len() > LEGACY_GUIDANCE_STOP_MAX_ROWS {
        return Err(Error::Capacity);
    }
    let mut bytes = 0;
    let mut index = BTreeMap::new();
    for row in rows {
        if row.turn_id.len() > 256 || row.request_id.len() > 256 || row.body.len() > RECORD_LIMIT {
            return Err(Error::Capacity);
        }
        bytes += row.turn_id.len() + row.request_id.len() + row.body.len();
        if bytes > LEGACY_GUIDANCE_STOP_SNAPSHOT_LIMIT {
            return Err(Error::Capacity);
        }
        if index.insert(row.turn_id, row).is_some() {
            return Err(Error::InvalidRequest);
        }
    }

    let load = |id: &str| {
        let row = index.get(id).ok_or(Error::NotFound)?;
        load_record(profile, id, row.request_id, row.body.as_bytes())
    };
    let root = load(root_turn_id)?;
    if root.string("status") != Some("completed") {
        return Ok(None);
    }
    let mut frontier = vec![root];
    let mut scheduled = BTreeSet::from([root_turn_id.to_owned()]);
    let mut owners = Vec::new();
    let mut active = None;
    for _ in 0..LEGACY_GUIDANCE_STOP_CHAIN_LEVELS {
        let mut next_frontier = Vec::new();
        for owner in frontier {
            let owner_id = owner.string("id").ok_or(Error::InvalidRecord)?;
            let items = owner.array("guidance").ok_or(Error::InvalidRecord)?;
            for item in items {
                let Some(child_id) = item.string("followup_turn_id") else {
                    continue;
                };
                let child = load(child_id).map_err(|error| match error {
                    Error::NotFound => Error::Conflict,
                    error => error,
                })?;
                if child.string("guidance_parent_turn_id") != Some(owner_id)
                    || !link_field_matches(child.get("guidance_id"), item.get("id"))?
                    || !link_field_matches(
                        child.get("guidance_source_turn_id"),
                        item.get("followup_source_turn_id"),
                    )?
                {
                    return Err(Error::Conflict);
                }
                match child.string("status") {
                    Some("completed") => {
                        if !scheduled.insert(child_id.to_owned()) {
                            return Err(Error::Conflict);
                        }
                        next_frontier.push(child);
                    }
                    Some("queued" | "running" | "waiting") => {
                        if active.replace(child).is_some() {
                            return Err(Error::Conflict);
                        }
                    }
                    _ => {}
                }
            }
            if items.iter().any(queued_auto_send) {
                owners.push(owner);
            }
        }
        if next_frontier.is_empty() {
            return finish_plan(index, owners, active, expected_active_turn_id, clock);
        }
        frontier = next_frontier;
    }
    Err(Error::Conflict)
}

fn link_field_matches(child: Option<&PyValue>, owner: Option<&PyValue>) -> Result<bool> {
    let printable =
        |value: Option<&PyValue>| matches!(value, None | Some(PyValue::Null | PyValue::String(_)));
    if !printable(child) || !printable(owner) {
        return Err(Error::RequiresLegacyCodec);
    }
    Ok(child.unwrap_or(&PyValue::Null) == owner.unwrap_or(&PyValue::Null))
}

fn queued_auto_send(item: &PyValue) -> bool {
    item.string("status") == Some("queued")
        && item.get("value").and_then(|value| value.get("auto_send")) == Some(&PyValue::Bool(true))
}

fn finish_plan(
    index: BTreeMap<&str, &LegacyGuidanceStopRow<'_>>,
    owners: Vec<PyValue>,
    active: Option<PyValue>,
    expected_active_turn_id: Option<&str>,
    clock: &mut impl FnMut() -> Result<i64>,
) -> Result<Option<LegacyGuidanceStopPlan>> {
    let active_id = active
        .as_ref()
        .and_then(|turn| turn.string("id"))
        .map(str::to_owned);
    if active_id.as_deref() != expected_active_turn_id {
        return Err(Error::Conflict);
    }
    if owners.is_empty() && active.is_none() {
        return Ok(None);
    }
    let changed_at = clock()?;
    let mut plan = LegacyGuidanceStopPlan {
        active_turn_id: active_id,
        cancelled_guidance: 0,
        replacements: Vec::new(),
    };
    let mut output_bytes = 0;
    for mut owner in owners {
        let revision = cancel::next_revision(&owner)?;
        let mut guidance_ids = Vec::new();
        for item in owner
            .array_mut("guidance")
            .ok_or(Error::InvalidRecord)?
            .iter_mut()
            .filter(|item| queued_auto_send(item))
        {
            let id = item.string("id").ok_or(Error::RequiresLegacyCodec)?;
            guidance_ids.push(string(id));
            item.set("status", string("failed"))?;
            item.set("updated_at", integer(changed_at))?;
            item.set("failure_reason", string("cancelled_before_dispatch"))?;
        }
        plan.cancelled_guidance += guidance_ids.len() as u64;
        owner.set("revision", integer(revision))?;
        owner.set("updated_at", integer(changed_at))?;
        append_event(
            &mut owner,
            "turn.guidance_cancelled",
            changed_at,
            object([("guidance_ids", PyValue::Array(guidance_ids))]),
        )?;
        let owner_id = owner.string("id").ok_or(Error::InvalidRecord)?;
        let update = cancel::commit_checked(&owner, changed_at)?;
        append_replacement(&mut plan, &mut output_bytes, owner_id, update)?;
    }
    if let (Some(active), Some(id)) = (active, plan.active_turn_id.clone()) {
        let update = if active
            .array("events")
            .ok_or(Error::InvalidRecord)?
            .iter()
            .any(|event| event.string("name") == Some("turn.cancellation_requested"))
        {
            // The original owner serializes this row on replay as well.
            let previous = index
                .get(id.as_str())
                .ok_or(Error::InvalidRecord)?
                .body
                .as_bytes();
            let existing_at = indexed_timestamp(&active)?;
            match cancel::commit_checked(&active, existing_at)? {
                Transition::Commit { body, .. } if body == previous => Transition::Replay,
                update => update,
            }
        } else {
            LegacySavedTurnCancellation::Request.prepare_indexed(active, clock)?
        };
        append_replacement(&mut plan, &mut output_bytes, &id, update)?;
    }
    Ok(Some(plan))
}

fn indexed_timestamp(turn: &PyValue) -> Result<i64> {
    turn.get("updated_at")
        .and_then(super::exact_u64)
        .and_then(|value| i64::try_from(value).ok())
        .ok_or(Error::RequiresLegacyCodec)
}

fn append_replacement(
    plan: &mut LegacyGuidanceStopPlan,
    bytes: &mut usize,
    turn_id: &str,
    update: Transition,
) -> Result<()> {
    if let Transition::Commit { updated_at, body } = update {
        *bytes += body.len() + turn_id.len();
        if *bytes > LEGACY_GUIDANCE_STOP_REPLACEMENT_LIMIT {
            return Err(Error::Capacity);
        }
        plan.replacements.push(LegacyGuidanceStopReplacement {
            turn_id: turn_id.to_owned(),
            updated_at,
            body,
        });
    }
    Ok(())
}
