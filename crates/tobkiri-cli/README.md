# Run and publish a Profile without Tobkiri Launcher

The `tobkiri` CLI embeds Core in its own process. This is a guest-Pack authoring
and execution path, separate from the default Tobkiri Launcher Setup/Launch
path. It does not activate a Launcher Profile or migrate existing conversations.
The terminal host does not embed a Pack UI; see the
[isolated UI SDK guide](../../sdk/js/pack-ui/README.md) for that surface.

## Prepare the local mock example

Run from the repository root with the `tobkiri` executable from this checkout on
`PATH`. The host binary is built with `cargo build --locked -p tobkiri-cli`.
The checked-in Profile JSON alone is insufficient: first build the guest
components and regenerate their exact pins using the
[Pack build instructions](../../packs/README.md). Keep the resulting Pack
directories available at their recorded paths. The example uses the real
deterministic Wasm mock provider, needs no model server or API key, and uses
only the Profile's declared local permissions.

Use an interactive terminal for creation and approval. Read each review, then
enter exactly the `approve <reservation-id>` command shown by that prompt.
Any other answer denies it. Piped approval answers and `--non-interactive`
cannot supply human approval. There is no `--yes` option.

```sh
profile_id="$(tobkiri profile create \
  --name 'My local mock' \
  --definition packs/profiles/harness-mock.profile.json)"
printf '%s\n' "$profile_id"
tobkiri approve --profile "$profile_id"
tobkiri profile run --profile "$profile_id" \
  --source local.terminal-input \
  --input-shape local.harness-chat.user-input@1.0 \
  --input-op read --once
```

Continue only after creation succeeds. `profile create` returns a **new**
`prof_...` ID and already requests the required approvals; `approve` revisits
the current Profile's permission review. Use the returned ID in every later
command, rather than `prof_harness_mock` from the source definition. Relative
Pack locators in a definition resolve beside that file, then become absolute
stored locators; they do not follow later changes to the shell directory.

At the input prompt, type a message and press Enter. `--once` reads one input
and waits for its declared routes and cleanup to finish. Omit it to continue
reading. Ctrl-C signals cancellation of the existing input or run; the CLI
still waits for the original call's cleanup. An error is not a receipt proving
that a write had no effect; consult the
[state-unknown guide](../../docs/migration/1520/store-recovery.md) before retrying
a storage operation with an uncertain outcome.

`profile run` selects an exact entry from the compiled, frozen
`startup.inputs` list using its source Pack, exact shape view and operation.
The default operation is `read`. Omitted source/view selectors are allowed
only when the result is unique; ambiguity is an error. Each accepted input can
have multiple declared routes. This is not a global single-Flow selector, and
the flags cannot invent a new input entry or choose an undeclared route.

## Export and import structure

Choose a new output path; `profile export` writes the named file. This example
places it beside the source Profile for clarity:

```sh
tobkiri profile export --profile "$profile_id" \
  --output packs/profiles/my-mock.published.json
imported_id="$(tobkiri profile import packs/profiles/my-mock.published.json \
  --name 'Imported local mock')"
printf '%s\n' "$imported_id"
tobkiri approve --profile "$imported_id"
tobkiri profile run --profile "$imported_id" \
  --source local.terminal-input \
  --input-shape local.harness-chat.user-input@1.0 \
  --input-op read --once
```

Import validates the Pack artifacts again, creates another fresh ID and uses
ordinary approval. An optional `--ceiling` JSON file can narrow the published
permission ceiling; it cannot widen it. Pack hashes, declarations, bindings,
limits, overlays and startup structure are published. Conversation data,
private/public store contents, approval records, audit history and vault
credentials are **not** exported. A publication is not a data or credential
backup, and imported Profiles do not inherit prior consent.

Export also does not bundle Pack bytes. To distribute the publication, provide
the matching verified Pack directories or `.tpk` archives separately. Replace
machine-specific absolute `source` locators with relative local locators beside
the publication, preserving each Pack's ID, version and digest. Import resolves
those locators beside the publication and rejects unsupported remote schemes.
Changing payload bytes requires regenerating the manifest and pins, plus any
required signature and approval; editing a locator cannot bless changed bytes.

## Use the live provider

`packs/profiles/harness-live.profile.json` uses a separately running,
OpenAI-compatible model service. The artifact-bound
[provider config](../../packs/local.openai-compat-provider/config.json) currently
selects `http://127.0.0.1:18080/v1`, model `gemma3-1b-local` and secret name
`api-key`. Start and configure that external service independently. The CLI
does not start a model process. Changing these defaults requires rebuilding
and repinning the provider artifacts; there is no CLI config-map override.

Create the live Profile through the same interactive review, then store its
credential using an existing private file containing the exact service key:

```sh
live_id="$(tobkiri profile create --name 'My live model' \
  --definition packs/profiles/harness-live.profile.json)"
tobkiri secrets set --profile "$live_id" --name api-key \
  --from-file /absolute/private/path/to/service-key
tobkiri profile run --profile "$live_id" \
  --source local.terminal-input \
  --input-shape local.harness-chat.user-input@1.0 --input-op read --once
```

The key is scoped to this new Profile. An imported live Profile needs its own
secret and fresh approvals. Keep key files out of Packs, publication files and
version control. Local mock execution, native UI isolation and a live model
conversation are separate verification scopes.

Command semantics are defined by [args.rs](src/args.rs),
[commands.rs](src/commands.rs), [terminal.rs](src/terminal.rs) and Core's
[create/export/import implementation](../tobkiri-core/src/core.rs).
