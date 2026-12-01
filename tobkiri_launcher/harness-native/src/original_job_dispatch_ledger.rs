//! Storage and settlement for the original Calendar Broker's persisted rows.

use crate::OriginalSavedTurnCheck::{self, Live, Publish};
use anyhow::Result;
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tobkiri_canon::{
    AllocationBudget, AllocationKind, AllocationRequest, CanonValue as Value, CoreBuffer, Digest,
    Variant, encode, encode_spaced_legacy, ids::ProfileId, parse,
};
use tobkiri_store::{DataRoot, LegacyRegistryDirectory, LegacyRegistryPublishError, StoreError};

const VERSION: &str = "rumi.job-dispatch-ledger.v1";
const ENVELOPE_VERSION: &str = "tobkiri.job-dispatch-envelope.v1";
const LEDGER_LIMIT: usize = 512 * 1024;
const ROW_LIMIT: usize = 256 * 1024;
const ENVELOPE_LIMIT: usize = 128 * 1024;
const RESULT_LIMIT: usize = 64 * 1024;
const ENVELOPE_FIELDS: [&str; 7] = [
    "action_id",
    "idempotency_key",
    "lease_id",
    "payload",
    "profile_id",
    "schedule_id",
    "version",
];
const FORBIDDEN: [&str; 6] = [
    "approved",
    "approval_token",
    "authority_token",
    "authority_receipt",
    "viewer_host_approved",
    "yolo_mode",
];

type Object = BTreeMap<String, Value>;

/// Outcomes the caller must distinguish before deciding whether to continue.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum OriginalJobDispatchLedgerError {
    /// This data cannot be represented within the native compatibility path.
    /// After a provider query, a caller may only reuse that result for legacy
    /// settlement and must not re-run the provider query.
    #[error("original job dispatch data requires the compatibility codec")]
    LegacyCodec,
    /// The owner, persisted occurrence, or selected provider does not match.
    #[error("original job dispatch status binding changed")]
    Denied,
    /// The execution did not have enough remaining memory.
    #[error("original job dispatch ledger capacity exceeded")]
    Capacity,
    /// The replacement may have happened and could not be confirmed.
    #[error("original job dispatch ledger publication is unconfirmed")]
    Unconfirmed,
}

use OriginalJobDispatchLedgerError as Error;

/// A retained observation or the original Broker's verified terminal response.
#[derive(Debug)]
pub enum OriginalJobDispatchStatusRead {
    /// Continue the pinned Broker's validation and pending Provider handling.
    Observed(CoreBuffer),
    /// Return this terminal row without inspecting or invoking its Provider.
    Final(CoreBuffer),
}

fn directory() -> LegacyRegistryDirectory {
    LegacyRegistryDirectory::parse("rumi_job_action_broker_pack").expect("fixed Broker directory")
}

struct Temporary<'a> {
    budget: &'a Arc<dyn AllocationBudget>,
    bytes: u64,
}

impl<'a> Temporary<'a> {
    fn fund(budget: &'a Arc<dyn AllocationBudget>, bytes: usize) -> Result<Self> {
        let bytes = u64::try_from(bytes).map_err(|_| Error::Capacity)?;
        budget
            .reserve(AllocationRequest {
                kind: AllocationKind::Temporary,
                bytes,
                elements: 0,
                depth: 0,
                work: bytes / 32,
            })
            .map_err(|_| Error::Capacity)?;
        Ok(Self { budget, bytes })
    }
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

fn check(
    deadline: Instant,
    guard: &mut impl FnMut(OriginalSavedTurnCheck) -> Result<()>,
    phase: OriginalSavedTurnCheck,
) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(Error::Denied.into());
    }
    guard(phase)?;
    if Instant::now() >= deadline {
        return Err(Error::Denied.into());
    }
    Ok(())
}

fn validate_key(key: &str) -> Result<()> {
    let mut bytes = key.bytes();
    if key.len() > 256
        || !bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        || !bytes
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
    {
        return Err(Error::Denied.into());
    }
    Ok(())
}

fn text<'a>(record: &'a Object, key: &str) -> Option<&'a str> {
    match record.get(key) {
        Some(Value::Str(text)) => Some(text),
        _ => None,
    }
}

fn object(value: Value) -> Result<Object> {
    match value {
        Value::Obj(fields) => Ok(fields),
        _ => Err(Error::LegacyCodec.into()),
    }
}

fn decode(bytes: &[u8]) -> Result<Value> {
    // Cap recursion before entering the legacy JSON parser. JSON syntax
    // validation and legacy numeric conversion still use the shared codec.
    let (mut string, mut escaped, mut depth) = (false, false, 0usize);
    for byte in bytes {
        if escaped {
            escaped = false;
        } else if string && *byte == b'\\' {
            escaped = true;
        } else if *byte == b'"' {
            string = !string;
        } else if !string {
            match byte {
                b'[' | b'{' => {
                    depth += 1;
                    if depth > tobkiri_canon::MAX_DEPTH {
                        return Err(Error::LegacyCodec.into());
                    }
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    Ok(parse(bytes, Variant::LegacyFloat).map_err(|_| Error::LegacyCodec)?)
}

fn encode_legacy(value: &Value) -> Result<Vec<u8>> {
    Ok(encode(value, Variant::LegacyFloat).map_err(|_| Error::LegacyCodec)?)
}

fn ledger(bytes: &[u8]) -> Result<Object> {
    let mut state = object(decode(bytes)?)?;
    if text(&state, "version") != Some(VERSION) {
        return Err(Error::LegacyCodec.into());
    }
    object(state.remove("entries").ok_or(Error::LegacyCodec)?)
}

fn payload_has_authority(value: &Value) -> bool {
    match value {
        Value::Obj(fields) => fields.iter().any(|(name, value)| {
            FORBIDDEN.contains(&name.as_str()) || payload_has_authority(value)
        }),
        Value::Arr(values) => values.iter().any(payload_has_authority),
        _ => false,
    }
}

fn retained_envelope<'a>(row: &'a Object, profile: &ProfileId, key: &str) -> Result<&'a Value> {
    let envelope = row.get("dispatch_envelope").ok_or(Error::Denied)?;
    let Value::Obj(fields) = envelope else {
        return Err(Error::Denied.into());
    };
    let encoded = encode_legacy(envelope)?;
    let digest = Digest::hash(&encoded);
    if encoded.len() > ENVELOPE_LIMIT
        || fields.len() != ENVELOPE_FIELDS.len()
        || ENVELOPE_FIELDS.iter().any(|key| !fields.contains_key(*key))
        || text(fields, "version") != Some(ENVELOPE_VERSION)
        || text(fields, "profile_id") != Some(profile.as_str())
        || text(fields, "action_id") != Some("chat.saved")
        || text(row, "action_id") != Some("chat.saved")
        || text(fields, "idempotency_key") != Some(key)
        || text(row, "idempotency_key") != Some(key)
        || text(row, "dispatch_envelope_digest") != Some(digest.as_str())
        || !matches!(fields.get("payload"), Some(Value::Obj(_)))
        || payload_has_authority(envelope)
    {
        return Err(Error::Denied.into());
    }
    let payload = Value::Obj(
        ["action_id", "payload"]
            .into_iter()
            .map(|field| (field.to_owned(), fields[field].clone()))
            .collect(),
    );
    let digest = Digest::hash(&encode_legacy(&payload)?);
    if text(row, "payload_hash") != Some(digest.hex()) {
        return Err(Error::Denied.into());
    }
    Ok(envelope)
}

fn retained_provider(row: &Object) -> Result<Option<&Value>> {
    let Some(binding @ Value::Obj(fields)) = row.get("provider_binding") else {
        return Ok(None);
    };
    let hash = Digest::hash(&encode_legacy(binding)?);
    if text(row, "provider_binding_digest") != Some(hash.as_str())
        || fields.get("operation_id") != row.get("operation_id")
    {
        return Err(Error::Denied.into());
    }
    Ok(Some(binding))
}

fn pending(status: &str) -> bool {
    matches!(
        status,
        "accepted"
            | "running"
            | "waiting"
            | "waiting_approval"
            | "reconciliation_required"
            | "cancellation_pending"
            | "unknown"
            | "unavailable"
    )
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false) | Value::Int(0)) => false,
        Some(Value::Float(value)) => *value != 0.0,
        Some(Value::Str(value) | Value::BigInt(value)) => !value.is_empty(),
        Some(Value::Arr(value)) => !value.is_empty(),
        Some(Value::Obj(value)) => !value.is_empty(),
        Some(_) => true,
    }
}

fn missing_or_row(row: Option<&Value>, budget: &Arc<dyn AllocationBudget>) -> Result<CoreBuffer> {
    let bytes = encode(row.unwrap_or(&Value::Null), Variant::LegacyPackSig)
        .map_err(|_| Error::LegacyCodec)?;
    if bytes.len() > ROW_LIMIT {
        return Err(Error::LegacyCodec.into());
    }
    Ok(CoreBuffer::copy_from(&bytes, budget).map_err(|_| Error::Capacity)?)
}

fn has_final_status(row: Option<&Value>, profile: &ProfileId, key: &str) -> bool {
    let Some(Value::Obj(row)) = row else {
        return false;
    };
    if !matches!(
        text(row, "status"),
        Some("ok" | "completed" | "failed" | "cancelled")
    ) {
        return false;
    }
    // Validation failures retain the pinned Python operation's distinctions
    // between incomplete records, invalid bindings, and unsupported JSON.
    let Ok(Value::Obj(fields)) = retained_envelope(row, profile, key) else {
        return false;
    };
    let (Some(schedule), Some(lease)) = (text(fields, "schedule_id"), text(fields, "lease_id"))
    else {
        return false;
    };
    key.strip_prefix(schedule)
        .and_then(|suffix| suffix.strip_prefix(':'))
        == Some(lease)
}

/// Read the observed entry for an authenticated Calendar status occurrence.
/// The owner must retain the same occurrence and its bytes until settlement.
/// Verified terminal rows are final without consulting their retained Provider.
/// All other rows remain observations for the pinned Broker's exact semantics.
/// Missing storage and missing keys return observed JSON null without creating state.
pub fn read_original_job_dispatch_entry(
    root: &DataRoot,
    profile: &ProfileId,
    key: &str,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut guard: impl FnMut(OriginalSavedTurnCheck) -> Result<()>,
) -> Result<OriginalJobDispatchStatusRead> {
    check(deadline, &mut guard, Live)?;
    validate_key(key)?;
    let _io = Temporary::fund(budget, 4 * LEDGER_LIMIT)?;
    let file = root
        .read_legacy_job_dispatch_ledger(profile, &directory(), LEDGER_LIMIT)
        .map_err(storage_error)?;
    let _decoded = Temporary::fund(budget, file.as_ref().map_or(0, |file| 48 * file.len()))?;
    let entries = file.as_deref().map(ledger).transpose()?;
    let row = entries.as_ref().and_then(|entries| entries.get(key));
    let result = missing_or_row(row, budget)?;
    let final_status = has_final_status(row, profile, key);
    check(deadline, &mut guard, Live)?;
    Ok(if final_status {
        OriginalJobDispatchStatusRead::Final(result)
    } else {
        OriginalJobDispatchStatusRead::Observed(result)
    })
}

/// Atomically settle one previously read Calendar status occurrence.
/// The caller supplies the earlier row and the already bounded result of the
/// authorized provider query. This never calls a provider, creates a missing
/// row, or makes a new dispatch decision.
pub fn settle_original_job_dispatch_status(
    root: &DataRoot,
    profile: &ProfileId,
    key: &str,
    observed_row: &[u8],
    status: &str,
    provider_result: &[u8],
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut guard: impl FnMut(OriginalSavedTurnCheck) -> Result<()>,
) -> Result<CoreBuffer> {
    check(deadline, &mut guard, Live)?;
    validate_key(key)?;
    if observed_row.len() > ROW_LIMIT || provider_result.len() > RESULT_LIMIT {
        return Err(Error::LegacyCodec.into());
    }
    if !pending(status) && !matches!(status, "ok" | "completed" | "failed" | "cancelled") {
        return Err(Error::Denied.into());
    }
    let _input = Temporary::fund(budget, 48 * (observed_row.len() + provider_result.len()))?;
    let mut row = object(decode(observed_row)?)?;
    let result = decode(provider_result)?;
    if !matches!(result, Value::Obj(_)) || !text(&row, "status").is_some_and(pending) {
        return Err(Error::Denied.into());
    }
    retained_envelope(&row, profile, key)?;
    if retained_provider(&row)?.is_none() {
        return Err(Error::Denied.into());
    }
    let directory = directory();
    let deadline = deadline.min(Instant::now() + Duration::from_secs(60));
    let txn = loop {
        check(deadline, &mut guard, Live)?;
        match root.lock_legacy_job_dispatch_ledger(profile, &directory) {
            Ok(transaction) => break transaction,
            Err(StoreError::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {
                thread::sleep(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(25)),
                );
            }
            Err(error) => return Err(storage_error(error)),
        }
    };
    let _io = Temporary::fund(budget, 4 * LEDGER_LIMIT)?;
    let prior = txn
        .read(LEDGER_LIMIT)
        .map_err(storage_error)?
        .ok_or(Error::Denied)?;
    let _decoded = Temporary::fund(budget, 48 * prior.len())?;
    let mut entries = ledger(&prior)?;
    let Some(Value::Obj(current)) = entries.get(key) else {
        return Err(Error::Denied.into());
    };
    if text(current, "payload_hash") != text(&row, "payload_hash")
        || retained_envelope(current, profile, key)? != retained_envelope(&row, profile, key)?
        || retained_provider(current)?
            .is_some_and(|binding| Some(binding) != row.get("provider_binding"))
    {
        return Err(Error::Denied.into());
    }
    let cancel_requested =
        json_truthy(row.get("cancel_requested")) || json_truthy(current.get("cancel_requested"));
    row.insert("cancel_requested".into(), Value::Bool(cancel_requested));
    if text(current, "status") == Some("cancelled") {
        row.insert("status".into(), Value::Str("cancelled".into()));
        row.insert(
            "result".into(),
            current.get("result").cloned().unwrap_or(Value::Null),
        );
    } else {
        row.insert("status".into(), Value::Str(status.into()));
        row.insert("result".into(), result);
    }
    let updated = SystemTime::now().duration_since(UNIX_EPOCH)?;
    row.insert(
        "updated_at_ms".into(),
        Value::Int(i64::try_from(updated.as_millis())?),
    );
    let row = Value::Obj(row);
    let reply = missing_or_row(Some(&row), budget)?;
    entries.insert(key.to_owned(), row);
    let document = Value::Obj(BTreeMap::from([
        ("entries".into(), Value::Obj(entries)),
        ("version".into(), Value::Str(VERSION.into())),
    ]));
    let next = encode_spaced_legacy(&document).map_err(|_| Error::LegacyCodec)?;
    if next.len() > LEDGER_LIMIT {
        return Err(Error::LegacyCodec.into());
    }
    match txn.publish(Some(&prior), &next, LEDGER_LIMIT, || {
        check(deadline, &mut guard, Publish)
    }) {
        Ok(()) => {}
        Err(LegacyRegistryPublishError::Guard(error)) => return Err(error),
        Err(LegacyRegistryPublishError::BeforePublish(error)) => return Err(storage_error(error)),
        Err(
            LegacyRegistryPublishError::ReportedConversationReplacement(_)
            | LegacyRegistryPublishError::ReportedProviderReplacement(_),
        ) => {
            return Err(Error::Unconfirmed.into());
        }
        Err(LegacyRegistryPublishError::Uncertain(_)) => {
            if !txn.confirm_exact(&next, LEDGER_LIMIT).unwrap_or(false) {
                return Err(Error::Unconfirmed.into());
            }
        }
    }
    check(deadline, &mut guard, Live)?;
    Ok(reply)
}

fn storage_error(error: StoreError) -> anyhow::Error {
    match error {
        StoreError::Quota => Error::LegacyCodec.into(),
        StoreError::NotFound => Error::Denied.into(),
        error => error.into(),
    }
}

#[cfg(test)]
#[path = "original_job_dispatch_ledger_tests.rs"]
mod tests;
