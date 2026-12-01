# Isolated UI for Rust/Wasm guest Packs

This SDK connects JavaScript in an isolated Pack iframe to typed Core ports.
The complete example is [local.harness-ui](../../../packs/local.harness-ui/pack.json),
its [HTML](../../../packs/local.harness-ui/ui/index.html),
[app](../../../packs/local.harness-ui/ui/app.js) and
[UI Profile](../../../packs/profiles/harness-ui.profile.json). Its UI is a data
Pack; the Profile supplies Rust-built Wasm input, Flow, provider and storage
Packs. No native JavaScript runtime or direct IPC API is given to the UI.

This contract differs from the
[v4 delegated renderer](../../../tobkiri_runtime/docs/ui-asset-pack-authoring.md),
which runs in its trusted Application's origin. A v4 `pack.v4.json` cannot be
installed as this guest `pack.json` or made isolated by importing this SDK.

## Declare and mount the UI

The following are the relevant fields of the full example manifest, not a
complete standalone manifest:

```json
{
  "runtime": {"kind": "data"},
  "ports": {
    "provides": [],
    "consumes": [
      {"shape": "local.harness-chat.user-input", "version": "1.0", "optional": false},
      {"shape": "local.harness-chat.conversation-store", "version": "1.0", "optional": false}
    ],
    "untyped": []
  },
  "ui": {
    "entry": "ui/index.html",
    "ports_used": [
      "local.harness-chat.user-input@1.0",
      "local.harness-chat.conversation-store@1.0"
    ]
  }
}
```

Every UI asset, including SDK modules, must appear in the manifest's `files`
inventory with its exact digest and size. The UI's `permissions.ports`, its
Profile Pack limits and ceiling must permit the declared exact views; other
effects remain subject to their own permissions. `ui.ports_used` alone is not
an approval. The Profile binds providers and selects `startup.ui` as
`local.harness-ui`. Use the [Pack build/manifest workflow](../../../packs/README.md)
to regenerate changed bytes and Profile pins before ordinary review/install.
Do not modify bytes under an already approved digest.

A supported trusted host starts the approved Profile, receives Core's exact UI
attachment and mounts it through
[mountPackUi](../../../tobkiri_launcher/frontend/src/core-host/isolatedPackUi.ts).
The iframe is sandboxed with `allow-scripts` and an opaque origin. It receives
one `MessagePort` in a `tobkiri-pack-channel` message from its actual parent.
`connectPackUi()` validates the sender window and one-port handoff, then removes
the bootstrap listener. Calls use that port, not arbitrary window messages.
Opening `ui/index.html` directly does not create a Core session and times out.
The [CLI terminal host](../../../crates/tobkiri-cli/README.md) cannot mount it.

## Minimal app against the Harness ports

Stage [index.js](index.js) as `ui/ports.js` and [float.js](float.js) as
`ui/float.js`, beside these two files. The full repository example already
contains those SDK copies. This small variant shows loaded data and raw Flow
events; the full app additionally confirms persisted conversation contents
before showing a saved receipt.

`ui/index.html`:

```html
<!doctype html>
<html lang="en">
<meta charset="utf-8">
<title>Tobkiri Pack example</title>
<label>Message <input id="text" value="Hello"></label>
<button id="send" disabled>Send</button>
<button id="stop" disabled>Stop</button>
<button id="close">Close UI session</button>
<pre id="output" role="status">Connecting…</pre>
<script type="module" src="app.js"></script>
</html>
```

`ui/app.js`:

```js
import { connectPackUi } from "./ports.js";

const input = "local.harness-chat.user-input@1.0";
const store = "local.harness-chat.conversation-store@1.0";
const text = document.querySelector("#text");
const send = document.querySelector("#send");
const stop = document.querySelector("#stop");
const output = document.querySelector("#output");
let client;
let pending;
let stream;
let closed = false;
const show = (value) => { output.textContent = JSON.stringify(value, null, 2); };

send.onclick = async () => {
  if (!client || pending || closed) return;
  pending = new AbortController();
  send.disabled = true;
  stop.disabled = false;
  try {
    const options = { signal: pending.signal };
    // Named WIT parameters; load returns a typed context record.
    show(await client.call(store, "load", { conversation: "e2e" }, options));
    // A stream result becomes an opaque PackStream, not a reusable Core handle.
    stream = await client.call(input, "submit", {
      input: { conversation: "e2e", text: text.value },
    }, options);
    let terminal;
    while (!terminal) {
      const events = await stream.pull(8, options);
      if (!events.length) throw new Error("Stream ended without a terminal receipt");
      show(events);
      terminal = events.find((event) =>
        ["completed", "failed", "cancelled"].includes(event.kind?.kind));
    }
  } catch (error) {
    show({ message: error.message });
  } finally {
    if (stream) {
      try { await stream.cancel(); }
      catch { show({ message: "Stream cleanup was not confirmed" }); }
    }
    stream = undefined;
    pending = undefined;
    stop.disabled = true;
    send.disabled = closed;
  }
};
stop.onclick = () => { pending?.abort(); };
document.querySelector("#close").onclick = () => {
  closed = true;
  pending?.abort();
  client?.close();
  send.disabled = true;
};
try {
  client = await connectPackUi();
  if (closed) client.close();
  else { send.disabled = false; show({ message: "Connected" }); }
} catch (error) { show({ message: error.message }); }
```

Arguments use the exact WIT parameter and record field names. The
[Harness WIT](../../../packs/shapes/harness-chat.wit) is authoritative; Core
checks and projects values at the selected version. Strings, booleans, arrays
and records use their JSON forms; an optional value is `null` or its payload.
Keep integer JSON numbers within the safe range; wider typed integers use
canonical decimal strings. Finite WIT floats use canonical scientific strings,
for example `toCanonFloat(0.1, "f64")`, not a numeric JSON float. Variants use
`{tag, val}`. See the [typed codec](../../../crates/tobkiri-wasm/src/owned_values.rs)
and [canonical contract](../../../docs/migration/1520/rust-contract.md) for exact
width, result and nested-value rules. Do not send `BigInt`, `NaN` or infinity.

`client.call` unwraps a value or returns a `PackStream`. `pull(max)` accepts
1–32 and returns a bounded array; an empty array ends the stream but is not a
successful application terminal receipt. In the Harness example, inspect the
`completed`/`failed`/`cancelled` Flow event. Generic ports may define a different
event type. Stream ownership, scope and the original deadline remain in Core.

Calls default to a 30-second transport timeout, pulls to 300 seconds; explicit
`timeoutMs` must be an integer in 1–300000. These timers do not extend Core's
deadline. `AbortSignal` or timeout rejects the pending request and sends cancel
for its existing request ID. Await `stream.cancel()` for explicit stream
cancellation; a pull failure also requests stream cancellation. An error or a
local timeout does not prove rollback or completed physical cleanup.

`client.close()` is idempotent, rejects pending requests, invalidates local
stream views and sends host detach before closing the port. It is synchronous
and supplies no physical-close receipt. `connectPackUi` automatically closes
on `pagehide`; host retirement also closes the client. Only the trusted host
can complete Core Session shutdown. The UI never supplies a principal, Profile
ID, grant, native invocation token or `approved` flag.

## Verification scope

- [SDK tests](../tests/ports.test.mjs) exercise value/stream decoding, pull
  bounds, abort, timeout, parent handoff and close using a fake MessagePort.
  Run `node --test sdk/js/tests/ports.test.mjs` from the repository root.
- [Iframe host tests](../../../tobkiri_launcher/frontend/src/core-host/isolatedPackUi.test.ts)
  cover frontend framing/transport. [Core UI E2E tests](../../../crates/tobkiri-e2e/tests/ui.rs)
  and [live UI tests](../../../crates/tobkiri-e2e/tests/live_ui.rs) are separate
  Rust host/guest test targets, not proof of an installed desktop conversation.
- The [actual native IPC probe](../../../tools/native-ipc-probe/README.md) is
  limited to the real macOS debug Tauri app, its exact configured root and
  opaque iframe, and the eleven existing commands. Its fixture uses a private
  data-only Profile and test approval host. Its scope does not include real
  native approval, an entire Harness chat, release installers, Linux or Windows.
  Consult a source-matched successful receipt before claiming that native run
  passed; a workflow definition or fake-port test is not such a receipt.

This guide's examples and source links do not promote the opt-in Core-host path
to the default Launcher or close the migration's original GUI acceptance gates.
