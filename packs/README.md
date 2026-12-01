# Tobkiri guest Packs

## Choose an extension format

| What you want to add | Entry point |
| --- | --- |
| A new tool, provider, Flow, or isolated UI for the Rust runtime | Create a guest Pack with `pack.json`. A Wasm Pack declares its WIT ports and can include Flow definitions and UI assets. Use a data Pack for static assets without a guest component. |
| An existing Pi extension | Use the [Pi adapter](local.pi-adapter/COMPAT.md). The wrapper produces a guest Pack for a supported Pi extension and records its source provenance. |
| Tools from an existing MCP server | Use the [MCP connection](../tobkiri_runtime/ecosystem/defaultspack/docs/mcp.md) on the existing Harness path. |
| Instructions or reusable prompt content | Use a [skill or a prompt](../tobkiri_runtime/ecosystem/defaultspack/docs/index.md). Tool execution and side effects still follow the selected Pack and Profile permissions. |
| An extension for a deployed v4 Host | Use the [v4 Pack guide](../tobkiri_runtime/docs/pack-development-guide.md). Follow the [v4 UI asset guide](../tobkiri_runtime/ecosystem/defaultspack/docs/frontend_extensions.md) or [v4 template guide](../tobkiri_runtime/ecosystem/defaultspack/docs/templates.md) for those surfaces. |

For an existing deployment, check which Pack format its Launcher supports before
building. A v4 `pack.v4.json` and a guest `pack.json` belong to different
installation paths. Mutable `extensions/` folders, older bundle formats and
dynamic Python tool definitions are compatibility or migration inputs. For the
reviewed path for older tools, see [Writing Tools](../tobkiri_runtime/ecosystem/defaultspack/docs/writing-tools.md).

For a complete Launcher-free create → review → mock run → export/import example,
see the [Profile CLI guide](../crates/tobkiri-cli/README.md). For guest UI assets,
typed port calls, streams and close, see the
[isolated Pack UI example](../sdk/js/pack-ui/README.md).

## Stage a guest Pack

To author a Pack, stage the files it will ship and create a JSON template with
the usual manifest fields. In the template, write `files` as an array of
relative paths (for example, `["assets/theme.json"]`) and supply a `permissions`
object. Use `{}` to request no effects; Wasm Packs also need concrete execution
limits. Tobkiri fills in the file digests, sizes, and omitted permission fields.

For example, this draft describes a local data Pack with one staged file:

```json
{
  "format": "tobkiri.pack/1",
  "id": "local.my-pack",
  "version": "1.0.0",
  "runtime": {"kind": "data"},
  "shapes": [],
  "ports": {"provides": [], "consumes": [], "untyped": []},
  "flows": [],
  "overlays": [],
  "stores": [],
  "permissions": {},
  "files": ["assets/theme.json"]
}
```

```sh
tobkiri pack manifest ./stage --template ./draft.json --output ./stage/pack.json
tobkiri pack build ./stage --output ./my-pack.tpk
tobkiri pack verify ./my-pack.tpk
```

The generator reads only the staged paths you list and preserves any existing
output file. Keep credentials out of the list. If you omit `--output`, it writes
the manifest to stdout. Directory generation uses the secure Unix file reader.
For a signed Pack, declare the publisher key in the template and run
`tobkiri pack sign` before building; verification still needs a trusted publisher
binding. Regenerate the manifest after changing payload bytes, and re-sign if
applicable.

Install the verified archive into an existing Profile. If the Pack needs
permissions or Wasm capacity, put the Pack's limits in a JSON file with the same
fields as the manifest's `permissions` object.

```sh
tobkiri profile add --profile "$profile_id" --pack ./my-pack.tpk --limits ./limits.json
```

Limits must fit within the verified Pack declaration and the Profile ceiling.
Review any new permissions in the ordinary approval prompt. To change the
limits when upgrading the Pack, pass `--limits` to `profile update`. An update
that omits the flag retains the installed limits.

When a new Pack defines and provides a port that other Packs will call, include
the exact view in the Profile ceiling with `--allow-provided-port`
(`publisher.pack.port@1.0`). The CLI checks the view against the verified Pack.
Install callers with the appropriate declared port limits and review their
permission prompts separately.

Unsigned development Packs use `local.*`. The Rust guest workspace is separate
from the host workspace, targets `wasm32-wasip2`, and pins wit-bindgen 0.62.0
(published 2026-09-10; 0.63.0 was too new under the reviewed dependency rule).

From the repository root, use the Rust 1.94.0 toolchain and
`wasm32-wasip2` target declared in [rust-toolchain.toml](../rust-toolchain.toml).
The default preset publisher also needs PyYAML 6.0.3, pinned in the
[development requirements](../tobkiri_runtime/requirements-dev.txt).

Build the components, refresh their manifest and Profile hashes, and
regenerate the legacy preset Packs and published Profiles:

```sh
python3 -B packs/build.py
python3 -B packs/publish_presets.py
```

To regenerate only the published Profile JSON from existing Pack artifacts and
recorded legacy provenance, use:

```sh
python3 -B packs/publish_presets.py --profiles-only
```

This mode checks the existing Pack pins and the legacy source digests, and
runs without importing PyYAML or rebuilding the components.

The script uses the shared `.work/cargo-target`, two build jobs, no debug symbols
or incremental builds, and the agreed 5 GiB free-space floor. It never invents
component digests. Every guest's `runtime.config` is bound by `files[]`; lifecycle
initialization receives those artifact bytes. Host/CLI configuration maps are
not used. Derived preset Packs publish their own immutable prompt defaults.

`profiles/harness-live.profile.json` uses the external OpenAI-compatible provider
at the explicitly declared origin `http://127.0.0.1:18080`. Its model and `/v1`
URL live in the provider's config; its only secret reference is `api-key`. Set the
secret through `tobkiri secrets set --profile <id> --name api-key --from-file <file>`.
The key is never part of a Pack or published Profile. `harness-mock` uses a real
wasm deterministic provider. `echo` uses an entirely different set of Packs,
shapes and Flow with no Harness Pack.

All chat processing is load → prompt → generation stream tee → append, expressed
in each domain Pack's Flow. Terminal input and output are separate components;
persistence is a guest operation against the private core store.
The provider's SSE framing handles split UTF-8, LF/CRLF, comments, usage and DONE;
dropping a cancelled response closes the external request. Core imports enforce
the gate, cancellation, original deadline, exact origin and opaque secret binding.

The bundled Pi examples retain byte-identical source from a pinned upstream
commit. Install development build tools with `npm ci --prefix sdk/js`, then
build the examples or wrap a local extension:

```sh
node sdk/js/wrap-pi.mjs packs/local.pi-example-hello
node sdk/js/wrap-pi.mjs packs/local.pi-example-protected-paths
node sdk/js/wrap-pi.mjs --source ./my-extension.ts --local-source --out ./my-extension-pack --id local.my-extension
```

The compiler uses build-time esbuild aliases and componentize-js, with direct
WASI HTTP disabled. It ships a Wasm component, source bytes and provenance, with
no native Node runtime. Local builds record the input hash and use local,
unverified provenance. The compatibility guide lists supported Pi APIs.
The adapter and wrapped extension are admitted as two ordinary Packs.

`local.shell-policy-python` is a Python-on-wasm pilot built with the existing
componentize-py 0.25.0 / wasmtime-py 48.0.0 development pins. Its captured legacy
classifier source is SHA-256 pinned; the new pipeline records all sources, WIT,
tool versions, imports and component bytes. Its 91 frozen legacy inspection
fixtures must replay through the Rust host before any handler parity claim.

These are new units and migration pilots. They do not replace the whole old
Defaults webapp, tools, browser, workers or mediators. The seven published style
profiles preserve their legacy specifications in adjacent provenance files;
their capability parity remains pending. `migration/inventory.json` is the
authority for migration status and deliberately keeps the final deletion gate
closed while any old feature lacks evidence.
