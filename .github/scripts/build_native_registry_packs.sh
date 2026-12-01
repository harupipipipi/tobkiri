#!/usr/bin/env bash
set -euo pipefail

if [[ "$#" -ne 1 || -z "${1:-}" ]]; then
  printf 'usage: %s ABSOLUTE_OUTPUT_DIRECTORY\n' "$0" >&2
  exit 2
fi
output="$1"
case "$output" in
  /*) ;;
  *)
    printf 'Registry Pack output must be an absolute path\n' >&2
    exit 2
    ;;
esac
: "${CARGO_TARGET_DIR:?CARGO_TARGET_DIR must be supplied by the caller}"
case "$CARGO_TARGET_DIR" in
  /*) ;;
  *)
    printf 'CARGO_TARGET_DIR must be an absolute path\n' >&2
    exit 2
    ;;
esac
if [[ ! -f packs/Cargo.toml || ! -f packs/stage_registry_packs.py ]]; then
  printf 'run this script from the repository root\n' >&2
  exit 2
fi
if [[ -e "$output" || -L "$output" ]]; then
  printf 'Registry Pack output must be a new directory\n' >&2
  exit 2
fi

cargo build --locked --release --target wasm32-wasip2 --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-provider-registry-rust -p tobkiri-pack-model-registry-rust \
  -p tobkiri-pack-saved-conversation-rust -p tobkiri-pack-saved-turn-runtime-rust \
  -p tobkiri-pack-saved-orchestration-rust -p tobkiri-pack-provider-adapter-rust \
  -p tobkiri-pack-ai-routing-rust \
  --features component >&2

host="$(rustc -vV | sed -n 's/^host: //p')"
if [[ -z "$host" ]]; then
  printf 'could not determine the Rust host triple\n' >&2
  exit 1
fi
export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER="$(rustc --print sysroot)/lib/rustlib/$host/bin/wasm-component-ld"

cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-shell-policy-rust --features registry-component \
  -- -C link-arg=--wasi-adapter=none >&2
cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-mcp-gateway-rust --features component \
  -- -C link-arg=--wasi-adapter=none >&2
cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-media-inspect-rust --features component \
  -- -C link-arg=--wasi-adapter=none >&2
cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-ui-model-state-rust --features component \
  -- -C link-arg=--wasi-adapter=none >&2
cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-ui-preferences-rust --features component \
  -- -C link-arg=--wasi-adapter=none >&2
cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-ui-settings-view-rust --features component \
  -- -C link-arg=--wasi-adapter=none >&2
cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-calculator-rust --features component \
  -- -C link-arg=--wasi-adapter=none >&2
cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-application-presentation-rust --features component \
  -- -C link-arg=--wasi-adapter=none >&2
cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-conversation-complete-rust --features component \
  -- -C link-arg=--wasi-adapter=none >&2
cargo rustc --locked --release --target wasm32-unknown-unknown --manifest-path packs/Cargo.toml \
  -p tobkiri-pack-workflow-messages-rust --features component \
  -- -C link-arg=--wasi-adapter=none >&2

cp "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_application_presentation_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_conversation_complete_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_workflow_messages_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_shell_policy_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_mcp_gateway_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_media_inspect_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_ui_model_state_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_ui_preferences_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_ui_settings_view_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_calculator_rust.wasm" \
  "$CARGO_TARGET_DIR/wasm32-wasip2/release/"

cargo build --locked -p tobkiri-cli --bin tobkiri >&2
python3 -B packs/stage_registry_packs.py \
  --tobkiri "$CARGO_TARGET_DIR/debug/tobkiri" \
  --components "$CARGO_TARGET_DIR/wasm32-wasip2/release" \
  --pack provider-registry --pack model-registry --pack saved-conversation \
  --pack saved-turn-runtime --pack saved-orchestration --pack provider-adapter \
  --pack ai-routing --pack application-presentation --pack conversation-complete \
  --pack workflow-messages --pack shell-policy --pack mcp-gateway --pack media-inspect \
  --pack ui-model-state --pack ui-preferences --pack ui-settings-view \
  --pack calculator \
  --output "$output" >&2

receipt_sha256="$(shasum -a 256 "$output/receipt.json" | awk '{print $1}')"
if [[ ! "$receipt_sha256" =~ ^[0-9a-f]{64}$ ]]; then
  printf 'staged Registry Pack receipt has an invalid SHA-256\n' >&2
  exit 1
fi
printf '%s\n' "$receipt_sha256"
