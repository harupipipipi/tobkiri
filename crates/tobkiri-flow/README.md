# Tobkiri Flow

The single interpreter executes the compiled Profile snapshot supplied by
`tobkiri-profile`. It performs no provider discovery and owns no filesystem,
network, process, SQL or wasm effect implementation.

Every call, overlay call, `next` dispatch and stream emission uses `PortInvoker`.
Production invokers resolve the frozen binding, authorize through the core gate,
audit and execute. The gate is not an editable Flow step.

The engine supports calls, subflows addressed by `implements`, branches, bounded
parallel execution and bounded loops. Parallel results retain input order. Each
run retains its original cancellation token, deadline, request ID and plan
digest. Each loop can narrow its Profile limits. Cost units count dispatched
port operations and emitted stream values; they are execution units, not money.

Streams are pull-based. Each value is emitted and optionally collected before
the next pull. The run's output byte ceiling bounds retained stream data. A
`batch-too-large` from a RunStream `pull_final` keeps its uncommitted batch open
for another pull; the next pull respects its own `max`, preserves event order,
and leaves the cursor unchanged if encoding fails again. Dropped streams request
cancellation but do not wait for cleanup. Result-bearing consumers await
`close`, which reports the Flow result and journal failure.

Flow exposes separate lifecycle signals:

| Signal | What it establishes | What it does not establish |
| --- | --- | --- |
| `Completed`, `Failed`, or `Cancelled` event; `terminal_outcome()` | The run's terminal business outcome. | Physical task release or receipt by an event consumer. |
| `RunJournal::append` and `RunResult` | Each event was appended before channel delivery; `RunResult` includes the terminal append result. | Acknowledgement from an external audit destination or downstream event consumer. |
| `close()` | The source close path completed and reports its Flow result. | For ordinary native runs, a successful return does not prove physical completion: physical uncertainty is retained separately for compatibility. Generation-bound runs surface that uncertainty from `close()`. |
| `physical_completion().wait()` | The same original RunTask completion receipt, including its actual Join, completed successfully. | Any separate audit-delivery acknowledgement owned by the host. |
| `Drop` | A cancellation/close request was recorded when possible. | A returned result, audit acknowledgement, or completed cleanup. |

For stop or update decisions, require success from the exact stream's
`physical_completion().wait()` receipt. Also require any separate audit
destination receipt owned by the host. Do not infer release from a terminal
event, `RunResult`, ordinary native `close()`, or `Drop` alone. The default
source close is for pure sources; effect-owning implementations must override
it. Provider failures and panics become step errors; `on_error` selects failure
or continuation. Cancellation is never continued.

Overlays are already ordered and authorized by the Profile compiler. The
interpreter enforces `next` at most once. Explicit `return` replaces the result;
fall-through after `next` preserves its result; a body without either deletes
the step. Compile-time checks decide whether a deleted output may be omitted.

`RunJournal` persists every transition before it is delivered to a run's event
receiver. The Core audit adapter stores value digests rather than guest values
or secret plaintext.

Run the focused acceptance tests with `cargo test --locked -p tobkiri-flow`.
