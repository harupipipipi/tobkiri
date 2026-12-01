//! Transfer the captured guidance rows and receive a plan from the admitted Wasm port.

use super::{
    Error, OriginalGuidanceStopPlan, OriginalGuidanceStopReplacement, Result, decode_guest_error,
};
use std::sync::Arc;
use tobkiri_canon::{AllocationBudget, CoreBuffer};
use tobkiri_pack_saved_turn_runtime_rust::{
    LEGACY_GUIDANCE_STOP_MAX_ROWS, LegacyGuidanceStopRow, RECORD_LIMIT,
};
use tobkiri_wasm::NativeReadOnlyPort;
use wasmtime::component::{BudgetedBox, BudgetedString, BudgetedVec, BudgetedVecBuilder, Val};

/// Evaluate the verified, read-only Pack on the original owner's snapshot.
///
/// Only the caller's still-open original SQLite transaction can apply the plan.
pub async fn invoke_original_guidance_stop_port<T: Send + 'static>(
    port: NativeReadOnlyPort<'_, T>,
    root_turn_id: &str,
    expected_active_turn_id: Option<&str>,
    rows: &[LegacyGuidanceStopRow<'_>],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<OriginalGuidanceStopPlan>> {
    if rows.len() > LEGACY_GUIDANCE_STOP_MAX_ROWS {
        return Err(Error::Capacity);
    }
    let owner = port.allocation_owners().component().clone();
    let text = |text: &str, depth| {
        BudgetedString::copy_from(text, &owner, depth).map_err(|_| Error::Capacity)
    };
    let active = expected_active_turn_id
        .map(|id| {
            BudgetedBox::new(Val::String(text(id, 1)?), &owner, 0).map_err(|_| Error::Capacity)
        })
        .transpose()?;
    let mut indexed =
        BudgetedVecBuilder::new(rows.len(), &owner, 0).map_err(|_| Error::Capacity)?;
    for row in rows {
        let fields = [
            (text("turn-id", 2)?, Val::String(text(row.turn_id, 2)?)),
            (
                text("request-id", 2)?,
                Val::String(text(row.request_id, 2)?),
            ),
            (text("body", 2)?, Val::String(text(row.body, 2)?)),
        ];
        let record =
            BudgetedVec::from_iter(fields.into_iter(), &owner, 1).map_err(|_| Error::Capacity)?;
        indexed
            .push(Val::Record(record))
            .map_err(|_| Error::Capacity)?;
    }
    let parameters = [
        Val::String(text(root_turn_id, 0)?),
        Val::Option(active),
        Val::List(indexed.finish().map_err(|_| Error::Capacity)?),
    ];
    let output = port.invoke(&parameters).await.map_err(|_| Error::Storage)?;
    decode_guidance_stop(output.as_slice(), budget)
}

fn decode_guidance_stop(
    output: &[Val],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<OriginalGuidanceStopPlan>> {
    let [Val::Result(Ok(Some(outcome)))] = output else {
        return Err(Error::Storage);
    };
    let plan = match &**outcome {
        Val::Result(Ok(Some(plan))) => plan,
        Val::Result(Err(Some(code))) => {
            let Val::Enum(code) = &**code else {
                return Err(Error::Storage);
            };
            return Err(decode_guest_error(code.as_str()));
        }
        _ => return Err(Error::Storage),
    };
    let record = match &**plan {
        Val::Option(None) => return Ok(None),
        Val::Option(Some(record)) => record,
        _ => return Err(Error::Storage),
    };
    let Val::Record(fields) = &**record else {
        return Err(Error::Storage);
    };
    let [
        (target, Val::Option(active)),
        (count, Val::U64(cancelled_guidance)),
        (rows, Val::List(replacements)),
    ] = fields.as_slice()
    else {
        return Err(Error::Storage);
    };
    if target.as_str() != "active-turn-id"
        || count.as_str() != "cancelled-guidance"
        || rows.as_str() != "replacements"
        || replacements.len() > LEGACY_GUIDANCE_STOP_MAX_ROWS
    {
        return Err(Error::Storage);
    }
    let active_turn_id = active
        .as_deref()
        .map(|value| match value {
            Val::String(id) if !id.is_empty() && id.len() <= 256 => Ok(id.as_str().to_owned()),
            _ => Err(Error::InvalidRecord),
        })
        .transpose()?;
    let replacements = replacements
        .iter()
        .map(|replacement| decode_replacement(replacement, budget))
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(OriginalGuidanceStopPlan {
        active_turn_id,
        cancelled_guidance: *cancelled_guidance,
        replacements,
    }))
}

fn decode_replacement(
    value: &Val,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<OriginalGuidanceStopReplacement> {
    let Val::Record(fields) = value else {
        return Err(Error::Storage);
    };
    let [
        (id, Val::String(turn_id)),
        (time, Val::S64(updated_at)),
        (document, Val::String(body)),
    ] = fields.as_slice()
    else {
        return Err(Error::Storage);
    };
    if id.as_str() != "turn-id" || time.as_str() != "updated-at" || document.as_str() != "body" {
        return Err(Error::Storage);
    }
    if turn_id.is_empty() || turn_id.len() > 256 || *updated_at <= 0 || body.len() > RECORD_LIMIT {
        return Err(Error::InvalidRecord);
    }
    Ok(OriginalGuidanceStopReplacement {
        turn_id: turn_id.as_str().to_owned(),
        updated_at: *updated_at,
        body: CoreBuffer::copy_from(body.as_str().as_bytes(), budget)
            .map_err(|_| Error::Capacity)?,
    })
}
