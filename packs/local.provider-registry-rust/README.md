# Provider Registry translation candidate

The Registry and provider-configuration logic are translated from the existing
Python Pack. The production replacement still needs the Launcher settings and
credential-broker bindings.

`Registry<S, C>` also translates record normalization, six state operations,
Host request checks and redacted UI projection. The ordered `MemoryStore` is
the decoded-document test adapter. The optional `component` feature exports
the read-only UI projection and the internal Registry mutation port. It binds
requests to the authenticated Core execution Profile and stores the document
in that Profile's Pack-private SQLite store. New and concurrent updates use
atomic conditional writes. The model-access dependency uses its pure library.

`configuration::prepare_configuration` validates the request and freezes its
original canonical digest, normalized endpoint and Registry revision.
`execute_configuration` checks that plan again before requesting a credential.
An unknown create acknowledgement is neither retried nor compensated. After a
failed connection save, only a newly created handle proven absent from a
readable snapshot may be revoked. Credentialless local connections never call
the credential port. The separately granted Wasm `configuration.prepare-local`
port takes a typed proposal with no key or Profile selector. It reads the
active Profile's private Registry and returns the base plan without a write.
The existing GUI still applies its own generation budget and Broker lifecycle.
The separately granted `legacy-configuration.prepare-local` plans against the
existing Profile Registry. Its native caller supplies two independent read-only
observations from the verified legacy source. The Pack validates both against
the active Profile. A changed revision is rejected during preflight, and the
result contains the base plan only. This path is exercised with actual legacy
files in Core integration tests. Connecting the signed Launcher route and its
generation budget remains part of the product cutover.
The separate `configuration-commit.execute-local` port is exercised through
the trusted Core User entry. It binds the request to the canonical base plan
digest, stages the record, and returns success after the SQL compare-and-swap.
It does not retry or infer that an unconfirmed write succeeded. The existing
GUI's approved-operation status and credential transport still need to be
wired to the new runtime.
Local known policy/CAS failures short-circuit before a
snapshot read; remote failures retain the original compensation evidence order.

Run the focused native tests from the repository root:

```sh
cargo test --locked --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-provider-registry-rust --features component --lib
```

Build the component and author the Registry Pack archive to verify local
preparation against the original Python
plans, plus the separately approved save, stale-plan refusal, Profile
isolation, and recovery through Core:

```sh
cargo build --locked --manifest-path packs/Cargo.toml \
  --target wasm32-wasip2 --release -p tobkiri-pack-provider-registry-rust \
  --features component
cargo build --locked -p tobkiri-cli --bin tobkiri
registry_work="$(mktemp -d)"
python3 -B packs/stage_registry_packs.py --tobkiri target/debug/tobkiri \
  --components packs/target/wasm32-wasip2/release --pack provider-registry \
  --output "$registry_work/registry-packs"
TOBKIRI_TEST_REGISTRY_PACKS="$registry_work/registry-packs" \
  cargo test --locked -p tobkiri-e2e --test provider_registry -- \
  provider_registry_uses_gated_private_storage_and_profile_revisions --ignored --exact
```

Building all three components and omitting `--pack` stages the Provider,
Model, and Saved Conversation archives used in the saved-model CI. The
receipt records the archive hashes and Core manifest pins. The `local.*`
identities use the Core local Pack policy.

The private `legacy-public-configuration-live.prepare-public` port
prepares OpenAI-compatible or Anthropic connections from public fields, an
original request digest and the live Registry reader. The packaged Launcher
admits this operation through the existing signed Settings selection and
receipt-verified Registry archive. The Settings coordinator validates the
complete request, including the secret's bounds and its exclusion from public
fields. The Pack binds the submitted digest to the proposal and performs two
fresh Registry observations before returning a successful result. Fixed source
failure codes preserve the original Settings errors through that same read-only
operation. The existing Settings coordinator owns generation budgets, approvals,
credential storage and execution.

`configuration::prepare_public_configuration` shares plan/record construction
with the original full-request compiler. Its fixed original-Python comparison
covers 20 cases: exact plan JSON and key order, two different synthetic keys
with identical public proposals but different original digests, optional scopes
and metadata, retained policy, independent Registry observations and failures.
The capture invokes the unchanged physical reader on temporary fixture files;
fixture installation is separate from the original owner's zero writes. Only
the sanitized proposals, digests and observed outcomes enter the receipt.
To create a new observation file using the source-bound producer:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -B \
  tools/quality/python_provider_registry_compat/public_configuration_prepare.py \
  --output /absolute/new/public-configuration-prepare-python.json
```

To replay the same inputs through the compiled Wasm export, run these from the
repository root using the development Python with Wasmtime installed.

```sh
cargo build --locked --release --target wasm32-wasip2 \
  --manifest-path packs/Cargo.toml -p tobkiri-pack-provider-registry-rust \
  --features component
python3 -B tools/quality/python_provider_registry_compat/replay_public_configuration_wasm.py \
  packs/target/wasm32-wasip2/release/tobkiri_pack_provider_registry_rust.wasm
```

The Core test uses a staged `.tpk` and reads the physical Profile Registry.

```sh
TOBKIRI_TEST_REGISTRY_PACKS=/absolute/staged/registry \
  cargo test --locked -p tobkiri-e2e --test provider_registry \
  packaged_public_provider_prepare_matches_original_with_physical_registry_reads \
  -- --ignored --exact
```

With `component`, `model_access_effect::model_access_execute_payload` checks
the existing model-access PendingEffect's strict canonical DATA and borrows the
exact request and normalized plan. It checks the closed fields, selected scope,
safe revision and both canonical digests; it owns no Registry read, approval or
execution. The plan's normalized policy may differ from the submitted policy.
Its source-bound 35-case Python observation fixture covers seven successful
payloads, 26 original `ValueError` outcomes and two strict canonical rejections.
Canonical failures retain Core's error type; Python parser diagnostic strings
are not translated. This public library primitive is not a WIT export or a
replacement for the signed settings route. Regenerate the observations without
changing the original source using:

```sh
python3 -ISB tools/quality/python_provider_registry_compat/model_access_effect.py
```

The existing generation-budget owner only admits its fixed credential-backed
OpenRouter connection. Keyless local configuration remains refused under that
explicit policy. Native budget enrollment and credential-backed settings
execution still require the real credential owner and approved lifecycle.

The fixed `evidence/configuration-prepare-python.json` records 23 actual
preparation outcomes from unchanged original Python 3.13 source. Its test checks
the fixture hash, all 346 source hashes and producer hash, then compares native
results, errors and request digests with those observations. Since the live
Python tree continues to change, the tests can verify changed files from the
original capture commit `98bb10ab67480d69fee041a08d1516cafb544ff3`. Preparation
writes no Registry document. Execute tests currently exercise fault-injected
credential ports.

The ordinary package tests include this comparison. The broader decoded
Registry source consumer remains separately invoked with its authenticated
receipt and private evidence directory; an ignored test is not a passing replay.
