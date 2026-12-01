# Core Store: operate and recover an unknown outcome

An error after a durable decision or SQL commit attempt does not prove rollback.
Stop resubmitting the affected mutation, retain the exact Profile/request/grant
identity and let its existing owner complete cleanup. Preserve the data root,
SQLite journals, Profile revisions and recovery metadata together. Do not clear
a fence, delete a journal, edit authority tables, move a database by hand or
create a replacement grant to make an uncertain operation run again.

This guide describes the current Rust Core/Store APIs. The CLI has no general
`recover` command. Existing Tobkiri Launcher Setup recovery also has its own
activation metadata; see the [native Setup boundary](native-setup-boundary.md).

## Identify the failure before retrying

| Error | Evidence to retain and inspect through the trusted owner | Current recovery scope |
| --- | --- | --- |
| `storage-sql-commit-unknown` / `StoreError::CommitUnknown` | Profile, Pack/store/tier, original request/grant ID, operation and arguments digest; the target database and its journal, application transaction/receipt record if one exists, and matching reservation/terminal audit records. A live typed transaction reports `SqlTransactionState::CommitUnknown`. | The SQL mutation may have committed. Do not repeat `exec`, `commit`, a write Flow or a tool call to test the result. There is no generic transaction-ID lookup or automatic replay API that can decide an arbitrary guest mutation's outcome. Reconcile with the application's durable record using authorized reads; if it has no adequate record, retain the unknown state for implementation-specific recovery. |
| `storage-pending-data-move` / `StoreError::PendingDataMove` | `profiles/<profile>/data/stores.meta`: the `data_moves` intent ID, `prepared`/`committed` phase and canonical body, plus matching `stores` rows. Retain source/target database and journal identities. Takeover intent includes its original grant; orphan intent includes the captured directory identity. | Access to affected stores/owners remains denied. Startup does not replay moves or guess which side is authoritative. No public move-repair API or CLI is implemented. A trusted, reviewed repair must reconcile the recorded phase, catalog and exact file identities before clearing anything; this guide supplies no manual SQL or rename procedure. |
| `profile-commit-uncertain (<progress>)` / `StoreError::ProfileCommitUncertain` | Profile ID; expected previous head/epoch; candidate revision and plan digests; `profile_commit_progress()`; `profile_save_profile()` and `profile_save_operation()` when present. For coordinated saves retain `approvals.sqlite`'s exact `profile_save_decisions`/`profile_save_members`, reservation/terminal records, the Profile `head` and immutable revision bytes. | Inspect the exact operation, then complete an already-decided coordinated save through the APIs below. The progress label is a last observation, not a receipt, current-head proof or permission to resubmit the save. Errors from older direct head/epoch CAS can have `operation: None`; the coordinated-decision recovery API cannot invent their missing decision. |

The physical paths/table names above identify evidence for maintainers, not a
request to open live databases with a separate write-capable SQLite process.
Store constructors can initialize schemas and SQLite can recover journals; they
are not a forensic read-only tool. Keep diagnostic reports to identifiers and
digests rather than secret bytes or guest arguments.

## Inspect Profile status without starting work

On an existing Core instance, a trusted Rust host can inspect:

```rust,ignore
let status = core.profile_recovery_status(&profile_id)?;
```

This method creates no Gate, Session, guest authority or Ready barrier and does
not complete a pending Profile save. It reports the result of synchronous Core
recovery and checks the durable authority admission status:

| Status | Meaning |
| --- | --- |
| `Dormant` | No fault is reported by this inspection. It is not permission to execute and does not establish that every SQL/data move completed. |
| `IntegrityFault { code }` | Authority evidence is invalid. Effects remain denied; preserve the exact code and records. |
| `RecoveryUnavailable { code }` | Synchronous recovery could not finish. Retain the cause and restore the underlying prerequisite before trying the same recovery path. |

`Core::open` itself performs synchronous recovery of recorded Profile saves and
reservation expiry; opening Core is not a promise of zero filesystem writes.
Starting a Profile still passes `ensure_admission` and its asynchronous recovery,
outbox and readiness barrier using current durable state. A `Dormant` observation
does not skip that barrier or override an integrity fault.

## Reconcile a coordinated Profile save

1. Retain the original operation from the typed error or the native review's
   recorded checkpoint. Keep it paired with its Profile, candidate revision,
   plan digest and epoch; a head digest alone cannot identify the operation.
2. `Core::profile_save_outcome(&profile, &operation)` reads an exact **settled**
   receipt. `Some(receipt)` proves that recorded save, not that the saved head
   is still current. `None` can mean there is no decision or it is unsettled;
   it does not prove that retry is safe.
3. `Core::recover_profile_save_receipt_for_operation(&profile, &operation)`
   returns or completes that exact recorded decision. A different pending save
   is left to its own owner. To complete an unsettled decision, recovery verifies
   the candidate/membership and current head under the Profile lock, completes
   the head's durability and settles the decision. It does not rerun prompts,
   permission effects or epoch
   advancement. Corrupt evidence or an unrelated head remains an error.
   `Core::recover_profile_save(&profile)` is the broader host API for its pending
   decision; use the operation-specific method when native recovery names one.
4. A product activation must still validate its own activation metadata and
   current binding. `recover_profile_start_for_operation` additionally checks
   the recovered Core start inputs against the current snapshot; it does not
   authorize activation. Ordinary `start_bound` still applies its checks.
5. If there is no decision, a trusted Setup owner may request
   `profile_save_retry_proof` using the exact operation, revision, plan and
   epoch. Only matching durable **before-use** terminal evidence can yield a
   proof. That proof permits the owner to consider a fresh review; it does not
   reuse the old approval or grant. No proof means keep recovery unresolved.

Progress labels are `epoch-commit-attempted`, `epoch-advanced` and
`head-replaced`. A directory sync or audit delivery failure can occur after the
head changed. Reissuing `profile create`, `profile add` or `save_profile` would
be a new mutation, not reconciliation. Direct CAS uncertainty with no recorded
operation, corrupt save membership, quarantined authority evidence and pending
data moves have no universal user repair procedure. Preserve them for the
owning implementation; do not treat absence of a recovery command as rollback.

## Audit redelivery and explicit repair

The authority `terminal_outbox` stores an immutable terminal decision keyed by
grant ID with an `event_id`. The verified chain in `audit.sqlite` uses that event
identity for idempotent delivery. The Gate's `flush_outbox` /
`flush_outbox_through` sends existing decisions and acknowledges delivery; it
does not re-run SQL, a file move, a Profile save, a tool or an external request.
A successful flush is not proof that the original SQL committed, nor that an
original metadata/cleanup owner has acknowledged and finished its own work.
Let that retained owner complete its normal wait/close path too.

Profile conflict repair is a different operation. `tobkiri profile repair`
inspects a rejected candidate and optionally invokes a declared repair generator;
it does not repair storage journals or apply the result automatically.
`Core::apply_repair` checks the original revision/Pack pins, preserves them,
forbids permission widening and uses ordinary save and approval. It cannot clear
an authority fault or settle an unknown SQL/data-move outcome. Authority fault
records require a separately defined verified repair; deleting them is not one.

Source contracts: [Store errors](../../../crates/tobkiri-store/src/lib.rs),
[SQL state](../../../crates/tobkiri-store/src/sql.rs),
[move intents](../../../crates/tobkiri-store/src/data_moves.rs),
[Profile decisions/recovery](../../../crates/tobkiri-store/src/profile_save.rs),
[Core status and exact-operation APIs](../../../crates/tobkiri-core/src/core.rs),
[Gate outbox delivery](../../../crates/tobkiri-gate/src/engine.rs) and
[Profile conflict repair](../../../crates/tobkiri-core/src/repair.rs).
