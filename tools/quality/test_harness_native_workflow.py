"""Source contracts for the gated whole-component native CI workflow."""
from __future__ import annotations

from pathlib import Path
import os
import re
import subprocess
import textwrap
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/issue-1520-harness-native.yml"
INSTALLERS = ROOT / ".github/workflows/desktop-installers.yml"
REGISTRY_BUILDER = ROOT / ".github/scripts/build_native_registry_packs.sh"


def job(source: str, name: str) -> str:
    """Select one top-level workflow job without third-party YAML tooling."""
    match = re.search(
        rf"^  {re.escape(name)}:\n(.*?)(?=^  [a-z][a-z0-9-]*:\n|\Z)",
        source,
        re.MULTILINE | re.DOTALL,
    )
    if match is None:
        raise AssertionError(f"workflow job is absent: {name}")
    return match.group(1)


def step(source: str, name: str) -> str:
    """Select one named step, including its condition and command."""
    match = re.search(
        rf"^      - name: {re.escape(name)}\n"
        r"(.*?)(?=^      - (?:name|uses):|\Z)",
        source,
        re.MULTILINE | re.DOTALL,
    )
    if match is None:
        raise AssertionError(f"workflow step is absent: {name}")
    return match.group(1)


class NativeWorkflowContracts(unittest.TestCase):
    def setUp(self) -> None:
        self.workflow = WORKFLOW.read_text(encoding="utf-8")
        self.native = job(self.workflow, "execute-original-native-bootstrap")

    def test_registry_launcher_tests_stage_the_native_build_inputs(self) -> None:
        """Compile the declaration checks with the genuine Launcher assets."""
        registry = job(self.workflow, "build-native-registry-packs")
        node = "Install Node for the Registry Launcher checks"
        setup = "Build the isolated Setup assets for the Registry Launcher checks"
        shell = "Build and seal the debug Pack Shell for the Registry Launcher checks"
        verify = "Verify the Launcher UI Settings View declaration against its staged archive"
        self.assertEqual(
            sorted((node, setup, shell, verify), key=lambda name: registry.index(name)),
            [node, setup, shell, verify],
        )
        self.assertIn("node-version: '22.22.0'", step(registry, node))
        self.assertIn("working-directory: tobkiri_launcher/frontend", step(registry, setup))
        self.assertIn("npm ci\n          npm run build:setup-review", step(registry, setup))
        build_shell = step(registry, shell)
        self.assertIn("cargo build --locked --manifest-path pack-shell/Cargo.toml", build_shell)
        self.assertIn("seal_pack_shell.py --target aarch64-apple-darwin", build_shell)
        self.assertIn("--features native-first-setup --lib", step(registry, verify))

    def test_native_resolver_gate_counts_all_unignored_bindings(self) -> None:
        """Keep the result count tied to the complete resolver test module."""
        tests = (
            ROOT / "tobkiri_launcher/harness-native/src/bootstrap_resolver_edges_tests.rs"
        ).read_text(encoding="utf-8")
        count = len(re.findall(r"(?m)^#\[test\]\nfn ", tests))
        self.assertGreater(count, 0)
        gate = step(
            self.native, "Verify ordered bindings and admission of original resolver results"
        )
        self.assertIn(f'harness-native-resolver-edges.log" --expected-passed {count} --', gate)
        self.assertIn("bootstrap_runtime::resolver_edges::tests::", gate)

    def test_registry_public_prepare_requires_the_same_built_archive_and_one_pass(self) -> None:
        registry = job(self.workflow, "build-native-registry-packs")
        replay = step(
            registry, "Prepare public Provider connections through the physical Registry archive"
        )
        self.assertIn(
            "TOBKIRI_TEST_REGISTRY_PACKS: ${{ runner.temp }}/native-registry-packs", replay
        )
        for required in (
            "set -euo pipefail",
            'test -f "$TOBKIRI_TEST_REGISTRY_PACKS/local.provider-registry.tpk"',
            '--log "$RUNNER_TEMP/provider-public-prepare.log" --expected-passed 1 --',
            "cargo test --locked -p tobkiri-e2e --test provider_registry",
            "packaged_public_provider_prepare_matches_original_with_physical_registry_reads"
            " -- --ignored --exact",
        ):
            self.assertIn(required, replay)
        self.assertNotIn("if:", replay)
        self.assertNotIn("continue-on-error", replay)
        self.assertLess(registry.index(replay), registry.index("name: native-registry-packs"))
        self.assertLess(
            replay.index("test -f"), replay.index("issue_1520_ci.py cargo-test")
        )
        environment = dict(os.environ)
        environment.pop("TOBKIRI_TEST_REGISTRY_PACKS", None)
        missing = subprocess.run(
            ["bash", "-c", textwrap.dedent(replay.split("run: |", 1)[1])],
            env=environment,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("TOBKIRI_TEST_REGISTRY_PACKS", missing.stderr)
        evidence = step(registry, "Retain native Provider public preparation evidence")
        self.assertIn("if: always()", evidence)
        self.assertIn("path: ${{ runner.temp }}/provider-public-prepare.log*", evidence)

    def test_schema_diagnostic_is_an_explicit_separate_producer_and_binder(self) -> None:
        self.assertRegex(self.workflow, r"(?m)^        options: \[bootstrap,.*catalog-schema-diagnostic,")
        build = job(self.workflow, "build-whole-native-harness")
        producer = step(build, "Build the actual native Harness dispatcher and original module closure")
        self.assertIn("build_components.py --harness-native", producer)
        self.assertIn("inputs.verification == 'catalog-schema-diagnostic'", producer)
        self.assertIn("&& '--schema-call-diagnostic' || ''", producer)
        binder = step(self.native, "Bind the actual component, original modules and native index")
        self.assertIn("--schema-call-diagnostic", binder)
        self.assertIn('elif [ "$SCHEMA_DIAGNOSTIC" = true ]; then', binder)
        for component in ("harness-native", "harness-native-schema-diagnostic"):
            self.assertIn(f'harness-built/harness-native/{component}/work/component.wasm', binder)
            for path in ("inputs/plan.json", "inputs/provenance.json", "work/component.wasm",
                         "inputs/python/harness_native_dependency_data.py"):
                self.assertIn(f'harness-native/{component}/{path}', build)

    def test_app_backend_runs_the_whole_harness_catalog_and_recovery(self) -> None:
        build = job(self.workflow, "build-whole-native-harness")
        extension = step(build, "Build the source-bound App schema extension offline")
        self.assertIn("build_schema_kernel_extension.py --app-backend", extension)
        self.assertIn("inputs.verification == 'catalog-app-frame'", extension)
        binder = step(self.native, "Bind the actual component, original modules and native index")
        self.assertIn("--app-backend", binder)
        self.assertIn("harness-native-app-frame/work/component.wasm", binder)
        self.assertIn("harness-native-app-frame/inputs/python/harness_native_dependency_data.py", build)
        for name in ("Execute the actual same-guard catalog to constructor entry",
                     "Observe original Profile replacement and Authority initialization",
                     "Independently compare actual catalog reachpoint and effects"):
            self.assertIn("inputs.verification == 'catalog-app-frame'", step(self.native, name))
        launcher = step(self.native, "Stage the verified same-run Wasm through the original Launcher")
        self.assertIn("inputs.verification == 'launcher-staging'", launcher)
        self.assertNotIn("catalog-app-frame", launcher)

    def test_launcher_snapshot_stages_the_attested_app_component(self) -> None:
        mode = "inputs.verification == 'launcher-snapshot-staging'"
        self.assertRegex(self.workflow, r"(?m)^        options: \[bootstrap,.*launcher-snapshot-staging\]")
        self.assertIn("default: bootstrap", self.workflow)
        self.assertIn(mode + " && '-launcher-snapshot' || ''", self.workflow)
        build = job(self.workflow, "build-whole-native-harness")
        for name in (
            "Restore pinned cross compiler and locked App schema kernel archives",
            "Build the source-bound App schema extension offline",
            "Build the actual native Harness dispatcher and original module closure",
        ):
            self.assertIn(mode, step(build, name))
        binder = step(self.native, "Bind the actual component, original modules and native index")
        self.assertIn(mode, binder)
        self.assertIn("harness-native-app-frame/work/component.wasm", binder)
        stage = step(self.native, "Stage the verified same-run Wasm through the original Launcher")
        for required in (
            mode, "features=native-first-setup", "--features \"$features\"",
            'TOBKIRI_SETUP_COMPONENT_SOURCE="$TOBKIRI_TEST_NATIVE_HARNESS_COMPONENT"',
            'TOBKIRI_SETUP_COMPONENT_RECEIPT="$bound/launcher-component.json"',
            'TOBKIRI_SETUP_COMPONENT_RECEIPT_SHA256="$pin"',
            "selected_setup_component::staged_snapshot_receipt_selects_native_setup",
            "-- --ignored --exact", "verify_runtime_resource_manifest", "fingerprint(copied",
        ):
            self.assertIn(required, stage)
        self.assertNotIn("TOBKIRI_TEST_NATIVE_OWNED_CATALOG", stage)
        self.assertNotIn(mode, step(self.native, "Observe actual catalog schema checkpoints without qualification"))
        evidence = step(self.native, "Retain actual native execution evidence")
        self.assertIn("harness-native-launcher-snapshot.log*", evidence)

    def test_snapshot_executes_bound_component_in_verified_hardened_binary(self) -> None:
        signed = step(
            self.native, "Run the original Setup component under Hardened Runtime"
        )
        for required in (
            "inputs.verification == 'launcher-snapshot-staging'",
            "steps.native_inputs.conclusion == 'success'",
            "cargo test --release --locked -p tobkiri-harness-native --lib",
            "--features bootstrap-ci,tobkiri-wasm/macos-pulley",
            'codesign --force --sign - --options runtime "$signed"',
            'codesign --verify --strict "$signed"',
            'codesign -d --entitlements - "$signed"',
            '"$signed" --exact --nocapture',
            "bootstrap_runtime::actual_ci::"
            "actual_original_component_initializes_and_returns_original_profile_id",
            "test result: ok. 1 passed; 0 failed;",
        ):
            self.assertIn(required, signed)
        production = tomllib.loads(
            (ROOT / "tobkiri_launcher/src-tauri/Cargo.toml").read_text()
        )["profile"]["release"]
        # The standalone Tauri manifest owns production's release settings;
        # the workspace's defaults would compile a different optimization mix.
        # Test harness panics remain unwind even though production uses abort.
        for field in ("opt-level", "lto", "codegen-units", "strip"):
            value = production[field]
            encoded = f'"{value}"' if isinstance(value, str) else str(value).lower()
            self.assertIn(f"--config 'profile.release.{field}={encoded}'", signed)
        for package in ("cranelift-codegen", "wasmtime-internal-cranelift"):
            value = production["package"][package]["opt-level"]
            self.assertIn(
                f"--config 'profile.release.package.{package}.opt-level={value}'", signed,
            )
        self.assertLess(
            signed.index('codesign --verify --strict "$signed"'),
            signed.index('"$signed" --exact --nocapture'),
        )
        evidence = step(self.native, "Retain actual native execution evidence")
        self.assertIn("harness-native-signed-runtime.log", evidence)

    def test_snapshot_stage_executes_both_side_chat_environment_proofs(self) -> None:
        stage = step(self.native, "Stage the verified same-run Wasm through the original Launcher")
        command = stage.split('harness-native-side-chat-env.log" --expected-passed 2 --', 1)[1]
        command = command.split("python3 -B tools/quality/issue_1520_ci.py", 1)[0]
        self.assertIn("--lib -- --exact", command)
        self.assertEqual(
            re.findall(r"sealed_python::tests::(\w+)", command),
            [
                "side_chat_append_environment_requires_its_own_launch_proof",
                "side_chat_turn_start_and_provider_snapshot_markers_use_independent_launch_proofs",
            ],
        )

    def test_snapshot_stage_counts_all_launcher_connection_and_job_tests(self) -> None:
        staging = step(self.native, "Stage the verified same-run Wasm through the original Launcher")
        for module, receipt in (
            ("native_provider_prepare_ipc", "harness-native-provider-connection"),
            ("native_provider_prepare_job", "harness-native-provider-job"),
        ):
            with self.subTest(module=module):
                source = (ROOT / "tobkiri_launcher/src-tauri/src" / f"{module}.rs").read_text(
                    encoding="utf-8"
                )
                # These module-wide macOS filters run all their ordinary unit tests.
                count = len(re.findall(r"(?m)^    #\[(?:tokio::)?test(?:\([^\n]*\))?\]$", source))
                self.assertGreater(count, 0)
                self.assertIn(f'{receipt}.log" --expected-passed {count} --', staging)

    def test_snapshot_stage_checks_ui_settings_view_role_marker(self) -> None:
        staging = step(
            self.native, "Stage the verified same-run Wasm through the original Launcher"
        )
        self.assertIn(
            'harness-native-ui-settings-view-marker.log" --expected-passed 1 --',
            staging,
        )
        self.assertIn(
            "sealed_python::tests::ui_settings_view_marker_lists_only_admitted_roles -- --exact",
            staging,
        )

    def test_snapshot_dmg_opt_in_carries_the_verified_same_run_receipt_to_the_mount(self) -> None:
        self.assertRegex(self.workflow, r"package_launcher_dmg:\n[^\n]*\n        type: boolean\n        default: false")
        staging = step(self.native, "Stage the verified same-run Wasm through the original Launcher")
        self.assertIn("steps.launcher_staging.outputs.receipt_sha256", self.native)
        self.assertLess(staging.index("fingerprint(copied"), staging.index('>> "$GITHUB_OUTPUT"'))
        self.assertIn(
            'harness-native-orchestration-evidence.log" --expected-passed 1 --',
            staging,
        )
        self.assertIn(
            "--lib native_harness_bootstrap::launch_metadata::tests::"
            "saved_orchestration_declaration_pins_the_effect_free_step -- --exact",
            staging,
        )
        retained = step(self.native, "Retain actual native execution evidence")
        self.assertIn("/harness-native-orchestration-evidence.log*", retained)
        package = job(self.workflow, "package-native-setup-dmg")
        for required in (
            "inputs.verification == 'launcher-snapshot-staging' && inputs.package_launcher_dmg",
            "needs: [execute-original-native-bootstrap, build-native-registry-packs]",
            "uses: ./.github/workflows/desktop-installers.yml",
            "native_setup: true", "native_packvm_disabled: ${{ inputs.packvm_disabled }}",
            "needs.execute-original-native-bootstrap.outputs.launcher_receipt_sha256",
            "needs.build-native-registry-packs.outputs.receipt_sha256",
        ):
            self.assertIn(required, package)

        installer = job(INSTALLERS.read_text(encoding="utf-8"), "build-installer")
        artifact = step(installer, "Download the same-run Harness component for the CI installer")
        self.assertIn("if: inputs.native_setup", artifact)
        self.assertIn("name: whole-native-harness-component", artifact)
        self.assertNotIn("run-id:", artifact)
        registry = job(self.workflow, "build-native-registry-packs")
        self.assertIn(
            "inputs.verification == 'launcher-snapshot-staging' && "
            "(inputs.release_tag_assets || "
            "(github.event_name == 'workflow_dispatch' && inputs.package_launcher_dmg))",
            registry,
        )
        self.assertIn("runs-on: macos-15", registry)
        self.assertIn("'packs/stage_registry_packs.py'", self.workflow)
        self.assertIn("'packs/local.ui-model-state-rust/**'", self.workflow)
        self.assertIn("'packs/local.ui-preferences-rust/**'", self.workflow)
        self.assertIn("'packs/local.ui-settings-view-rust/**'", self.workflow)
        for source_path in (
            "'tobkiri_launcher/src-tauri/registry_pack_receipt.rs'",
            "'tobkiri_launcher/src-tauri/src/native_launch_metadata.rs'",
            "'tobkiri_launcher/scripts/verify_packaged_python_dmg.py'",
            "'tobkiri_launcher/scripts/tests/test_verify_packaged_python_dmg.py'",
        ):
            self.assertIn(source_path, self.workflow)
        self.assertIn(
            "CARGO_TARGET_DIR: ${{ github.workspace }}/.cargo-native-registry-packs",
            registry,
        )
        physical_owner = step(registry, "Require original supported physical ownership platform")
        for requirement in ('"$(uname -m)" = arm64', '"$(uname -r)" = 24.6.0', "apfs", "pwd -P"):
            self.assertIn(requirement, physical_owner)
        self.assertIn("steps.archives.outputs.receipt_sha256", registry)
        archives = step(registry, "Build and verify the Registry Pack archives")
        self.assertIn(".github/scripts/build_native_registry_packs.sh", archives)
        self.assertIn('"$RUNNER_TEMP/native-registry-packs")', archives)
        self.assertIn('printf \'receipt_sha256=%s\\n\' "$receipt_sha256" >> "$GITHUB_OUTPUT"', archives)
        registry_builder = REGISTRY_BUILDER.read_text(encoding="utf-8")
        for pack in (
            "provider-registry", "model-registry", "saved-conversation",
            "saved-turn-runtime", "saved-orchestration", "provider-adapter",
            "ai-routing", "application-presentation", "conversation-complete",
            "workflow-messages", "shell-policy", "mcp-gateway", "media-inspect",
            "ui-model-state", "ui-preferences", "ui-settings-view",
        ):
            self.assertIn(f"-p tobkiri-pack-{pack}-rust", registry_builder)
            self.assertIn(f"--pack {pack}", registry_builder)
        self.assertIn(
            "cargo build --locked --release --target wasm32-wasip2", registry_builder
        )
        self.assertIn(
            "cargo rustc --locked --release --target wasm32-unknown-unknown",
            registry_builder,
        )
        self.assertIn(
            "-p tobkiri-pack-shell-policy-rust --features registry-component",
            registry_builder,
        )
        self.assertIn(
            "-p tobkiri-pack-mcp-gateway-rust --features component",
            registry_builder,
        )
        self.assertIn(
            "-p tobkiri-pack-media-inspect-rust --features component",
            registry_builder,
        )
        self.assertIn(
            "-p tobkiri-pack-ui-model-state-rust --features component",
            registry_builder,
        )
        self.assertIn(
            "-p tobkiri-pack-ui-preferences-rust --features component",
            registry_builder,
        )
        self.assertIn(
            "-p tobkiri-pack-ui-settings-view-rust --features component",
            registry_builder,
        )
        self.assertIn(
            '"$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_ui_preferences_rust.wasm"',
            registry_builder,
        )
        self.assertIn(
            '"$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/tobkiri_pack_ui_settings_view_rust.wasm"',
            registry_builder,
        )
        self.assertIn("-C link-arg=--wasi-adapter=none", registry_builder)
        self.assertIn("tobkiri_pack_shell_policy_rust.wasm", registry_builder)
        self.assertIn("tobkiri_pack_mcp_gateway_rust.wasm", registry_builder)
        self.assertIn("tobkiri_pack_media_inspect_rust.wasm", registry_builder)
        self.assertIn("tobkiri_pack_ui_model_state_rust.wasm", registry_builder)
        self.assertIn('--output "$output" >&2', registry_builder)
        self.assertIn('shasum -a 256 "$output/receipt.json"', registry_builder)
        self.assertIn("printf '%s\\n' \"$receipt_sha256\"", registry_builder)
        self.assertIn("name: native-registry-packs", registry)
        saved_turn = step(registry, "Verify saved Turn Wasm against the original SQLite owner")
        self.assertIn("/native-registry-packs/local.saved-turn-runtime.tpk", saved_turn)
        self.assertIn("original_saved_turn_settlement::tests::actual_wasm_ -- --ignored", saved_turn)
        self.assertIn("--expected-passed 7", saved_turn)
        self.assertLess(registry.index(saved_turn), registry.index("name: native-registry-packs"))
        orchestration = step(registry, "Replay original saved orchestration against its Wasm component")
        self.assertIn("/native-registry-packs/local.saved-orchestration.tpk", orchestration)
        self.assertIn("original_saved_steps_through_core -- --ignored --exact", orchestration)
        adapter = step(registry, "Compile and project ordinary local Provider chat through the packaged Wasm ports")
        self.assertIn("/native-registry-packs/local.provider-adapter.tpk", adapter)
        self.assertIn("local_provider_response_through_original_core -- --ignored --exact", adapter)
        self.assertLess(registry.index(adapter), registry.index("name: native-registry-packs"))
        routing = step(registry, "Verify AI Routing through the packaged Wasm port")
        self.assertIn("TOBKIRI_AI_ROUTING_TPK:", routing)
        self.assertIn("/native-registry-packs/local.ai-routing.tpk", routing)
        self.assertIn("ai_routing_uses_verified_wasm_port -- --ignored --exact", routing)
        self.assertIn("--expected-passed 1", routing)
        self.assertLess(registry.index(adapter), registry.index(routing))
        self.assertLess(registry.index(routing), registry.index("name: native-registry-packs"))
        presentation = step(registry, "Verify application presentation through the packaged Wasm port")
        self.assertIn("/native-registry-packs/local.application-presentation.tpk", presentation)
        self.assertIn("application_presentation_uses_verified_wasm_port -- --ignored --exact", presentation)
        self.assertLess(registry.index(presentation), registry.index("name: native-registry-packs"))
        completion = step(registry, "Replay the original Conversation complete guest through the packaged Wasm ports")
        self.assertIn("/native-registry-packs/local.conversation-complete.tpk", completion)
        self.assertIn("conversation_complete_replays_original_guest -- --ignored --exact", completion)
        self.assertLess(registry.index(completion), registry.index("name: native-registry-packs"))
        workflow_messages = step(
            registry, "Replay the original Workflow messages guest through the packaged Wasm port"
        )
        self.assertIn("/native-registry-packs/local.workflow-messages.tpk", workflow_messages)
        self.assertIn(
            "workflow_messages_replays_original_guest -- --ignored --exact", workflow_messages
        )
        self.assertLess(
            registry.index(workflow_messages), registry.index("name: native-registry-packs")
        )
        shell_policy = step(
            registry, "Verify Shell policy through the packaged typed Registry component"
        )
        self.assertIn("TOBKIRI_SHELL_POLICY_TPK:", shell_policy)
        self.assertIn("/native-registry-packs/local.shell-policy.tpk", shell_policy)
        self.assertIn(
            "shell_policy_replays_guarded_registry_component -- --ignored --exact",
            shell_policy,
        )
        self.assertIn("--expected-passed 1", shell_policy)
        self.assertLess(registry.index(shell_policy), registry.index("name: native-registry-packs"))
        mcp_gateway = step(
            registry, "Replay the original MCP Gateway through the packaged Wasm ports"
        )
        self.assertIn("/native-registry-packs/local.mcp-gateway.tpk", mcp_gateway)
        self.assertIn(
            "mcp_gateway_replays_original_data_through_declared_wasm_ports -- --ignored --exact",
            mcp_gateway,
        )
        self.assertIn("--expected-passed 1", mcp_gateway)
        self.assertLess(registry.index(mcp_gateway), registry.index("name: native-registry-packs"))
        media_inspect = step(
            registry, "Replay original Media Inspect requests and results through the packaged Wasm ports"
        )
        self.assertIn("/native-registry-packs/local.media-inspect.tpk", media_inspect)
        self.assertIn(
            "media_inspect_replays_original_file_requests_and_results -- --ignored --exact",
            media_inspect,
        )
        self.assertIn("--expected-passed 1", media_inspect)
        self.assertLess(registry.index(media_inspect), registry.index("name: native-registry-packs"))
        ui_preferences = step(
            registry, "Exercise UI Preferences against the verified Registry archive"
        )
        self.assertIn(
            "TOBKIRI_TEST_UI_PREFERENCES_PACKS: ${{ runner.temp }}/native-registry-packs",
            ui_preferences,
        )
        self.assertIn(
            "original_ui_preferences::tests::ui_preferences_ -- --ignored",
            ui_preferences,
        )
        self.assertIn("--expected-passed 2", ui_preferences)
        self.assertLess(registry.index(ui_preferences), registry.index("name: native-registry-packs"))
        ui_settings_view = step(
            registry, "Exercise UI Settings View against the verified Registry archive"
        )
        self.assertIn(
            "TOBKIRI_TEST_UI_SETTINGS_VIEW_PACKS: ${{ runner.temp }}/native-registry-packs",
            ui_settings_view,
        )
        self.assertIn(
            "original_ui_settings_view::tests::ui_settings_view_ -- --ignored",
            ui_settings_view,
        )
        self.assertIn("--expected-passed 1", ui_settings_view)
        self.assertLess(registry.index(ui_settings_view), registry.index("name: native-registry-packs"))
        ui_settings_declaration = step(
            registry,
            "Verify the Launcher UI Settings View declaration against its staged archive",
        )
        self.assertIn(
            "TOBKIRI_TEST_UI_SETTINGS_VIEW_PACKS: ${{ runner.temp }}/native-registry-packs",
            ui_settings_declaration,
        )
        self.assertIn("--expected-passed 1", ui_settings_declaration)
        self.assertIn(
            "ui_settings_view_declaration_matches_the_verified_pack",
            ui_settings_declaration,
        )
        self.assertIn("-- --ignored --exact", ui_settings_declaration)
        self.assertIn("--expected-passed 1", orchestration)
        self.assertLess(registry.index(orchestration), registry.index("name: native-registry-packs"))
        self.assertNotIn("stage_pack(", orchestration)
        registry_download = step(installer, "Download the same-run Registry Packs for the CI installer")
        self.assertIn("if: inputs.native_setup", registry_download)
        self.assertIn("name: native-registry-packs", registry_download)
        self.assertNotIn("run-id:", registry_download)
        bind = step(installer, "Bind the installer to the verified Launcher staging receipt")
        self.assertIn("harness_native_ci_inputs.py", bind)
        self.assertIn("--app-backend", bind)
        self.assertIn('report["launcher_component_receipt"]["sha256"] !=', bind)
        self.assertIn("--github-env \"$RUNNER_TEMP/harness-native-test.env\"", bind)
        stage = step(installer, "Stage the Core Profile for the native Setup installer")
        self.assertIn("if: inputs.native_setup", stage)
        self.assertIn("stage_core_harness_setup.py", stage)
        self.assertIn('--registry-receipt-sha256 "$EXPECTED_REGISTRY_PACKS_RECEIPT_SHA256"', stage)
        self.assertIn('--bundle-core-setup "$EXPECTED_LAUNCHER_RECEIPT_SHA256"', stage)
        self.assertIn("TOBKIRI_NATIVE_SETUP_CORE_RECEIPT_SHA256", stage)
        app = step(installer, "Build non-publishable macOS CI/E2E application")
        self.assertIn("harness-native-core-inputs/launcher-component.json", app)
        self.assertIn('TOBKIRI_SETUP_COMPONENT_RECEIPT_SHA256="$TOBKIRI_NATIVE_SETUP_CORE_RECEIPT_SHA256"', app)
        self.assertLess(installer.index(bind), installer.index(stage))
        self.assertLess(installer.index(stage), installer.index(app))
        self.assertIn("NATIVE_PACKVM_DISABLED: ${{ inputs.native_packvm_disabled || false }}", app)
        self.assertIn('"$NATIVE_PACKVM_DISABLED" == true && "$NATIVE_SETUP" != true', app)
        self.assertRegex(
            app,
            r'features=native-first-setup\s+if \[\[ "\$NATIVE_PACKVM_DISABLED" == true \]\]; then'
            r'\s+features=native-packvm-disabled-probe\s+fi\s+build_args\+=\(--features "\$features"\)',
        )
        self.assertIn("TOBKIRI_SETUP_COMPONENT_RECEIPT_SHA256", app)
        self.assertIn("TOBKIRI_REGISTRY_PACK_SOURCE_DIR", app)
        self.assertIn("TOBKIRI_REGISTRY_PACK_RECEIPT_SHA256", app)
        self.assertIn("--bundles app --ci", app)
        shell = step(installer, "Build verified Tauri Shell artifact")
        self.assertNotIn("TOBKIRI_SETUP_COMPONENT", shell)
        self.assertNotIn("TOBKIRI_REGISTRY_PACK_", shell)
        self.assertNotIn("native-first-setup", shell)
        mounted = step(installer, "Verify mounted macOS installer resources")
        self.assertIn("verify_packaged_python_dmg.sh", mounted)
        self.assertIn("--expected-native-setup-component-sha256", mounted)
        self.assertIn("--expected-native-setup-component-bytes", mounted)
        self.assertIn("--expected-native-registry-packs-receipt-sha256", mounted)
        self.assertIn('--expected-native-core-setup "$RUNNER_TEMP/harness-native-core-inputs/launcher-component.json"', mounted)
        self.assertIn('"$TOBKIRI_NATIVE_SETUP_CORE_RECEIPT_SHA256"', mounted)
        self.assertRegex(
            mounted,
            r'if \[\[ "\$NATIVE_PACKVM_DISABLED" == true \]\]; then'
            r'\s+verify_args\+=\(--expect-packvm-disabled --expect-no-packvm\)',
        )
        self.assertIn('>> "$GITHUB_OUTPUT"', mounted)
        upload = step(installer, "Upload desktop installer")
        self.assertIn("non-publishable-ci-e2e", upload)
        self.assertIn("inputs.native_packvm_disabled && '-packvm-disabled'", upload)
        self.assertIn("steps.verified_dmg.outputs.path", upload)
        stage_helper = step(installer, "Stage authenticated macOS PackVM VZ helper")
        self.assertIn("runner.os == 'macOS' && !inputs.native_packvm_disabled", stage_helper)
        attest = step(installer, "Attest and ad-hoc sign macOS CI/E2E application")
        self.assertIn("bundle_args+=(--expect-no-packvm)", attest)
        self.assertEqual(attest.count('"${bundle_args[@]}"'), 2)
        dmg = step(installer, "Build macOS DMG installer")
        self.assertIn("package_args+=(--expect-no-packvm)", dmg)
        self.assertIn('scripts/package_macos_dmg.sh "${package_args[@]}"', dmg)

    def test_app_diagnostic_uses_same_extension_and_only_the_actual_catalog_trace(self) -> None:
        mode = "catalog-app-frame-diagnostic"
        condition = f"inputs.verification == '{mode}'"
        component = "harness-native-app-frame-diagnostic"
        self.assertRegex(self.workflow, rf"(?m)^        options: \[bootstrap,.*\b{mode},")
        self.assertIn("default: bootstrap", self.workflow)
        build = job(self.workflow, "build-whole-native-harness")
        extension = step(build, "Build the source-bound App schema extension offline")
        self.assertIn(condition, extension)
        self.assertNotIn("--schema-phases", extension)
        producer = step(build, "Build the actual native Harness dispatcher and original module closure")
        self.assertEqual(producer.count(condition), 2)
        self.assertIn("--harness-app-schema-backend --kernel-extension", producer)
        self.assertIn("&& '--schema-call-diagnostic' || ''", producer)
        binder = step(self.native, "Bind the actual component, original modules and native index")
        combined = binder.split('elif [ "$SCHEMA_DIAGNOSTIC" = true ]; then', 1)[0]
        self.assertIn(condition, combined)
        self.assertIn("--schema-call-diagnostic --app-backend", combined)
        self.assertIn(f"{component}/work/component.wasm", combined)
        for name in (
            "Prepare independent original catalog resource fixtures",
            "Observe actual catalog schema checkpoints without qualification",
            "Retain resolved and actually compiled runtime features",
        ):
            self.assertIn(condition, step(self.native, name))
        for name in (
            "Execute the actual same-guard catalog to constructor entry",
            "Observe original Profile replacement and Authority initialization",
            "Independently compare actual catalog reachpoint and effects",
            "Prepare fresh independent original nine-case catalog fixtures",
            "Stage the verified same-run Wasm through the original Launcher",
        ):
            self.assertNotIn(condition, step(self.native, name))
        for path in (
            "inputs/plan.json", "inputs/provenance.json",
            "inputs/python/harness-native-dependencies.json",
            "inputs/python/harness_native_dependency_data.py",
            "work/component.build.json", "work/component.wasm",
        ):
            self.assertIn(f"harness-native/{component}/{path}", build)

    def test_schema_diagnostic_keeps_fresh_originals_and_skips_baseline_acceptance(self) -> None:
        for name in (
            "Checkout pinned original factory and identity references",
            "Install original reference dependencies once",
            "Prepare independent original catalog resource fixtures",
        ):
            source = step(self.native, name)
            self.assertIn("inputs.verification == 'catalog-schema-diagnostic'", source)
            self.assertIn("!cancelled()", source)
        for name in (
            "Execute the actual same-guard catalog to constructor entry",
            "Independently compare actual catalog reachpoint and effects",
            "Prepare fresh independent original nine-case catalog fixtures",
        ):
            source = step(self.native, name)
            condition = re.search(r"(?m)^        if: (.+)$", source).group(1)
            self.assertIn("inputs.verification == 'catalog-prefix'", condition)
            self.assertNotIn("catalog-schema-diagnostic", condition)
        self.assertIn("bootstrap_runtime::catalog_parity_actual_ci::original_catalog_nine_driver", self.native)

    def test_schema_diagnostic_commands_fail_closed_and_preserve_evidence(self) -> None:
        commands = (
            ("Verify bounded Core fixed-import schema checkpoints", 6,
             "cargo test --locked -p tobkiri-wasm --lib --features bootstrap-ci",
             "native_fixed_import_ -- --nocapture"),
            ("Verify bounded Host schema checkpoint state", 7,
             "cargo test --locked -p tobkiri-harness-native --lib --features catalog-diagnostics-ci",
             "ci_schema_checkpoint_ -- --nocapture"),
            ("Observe actual catalog schema checkpoints without qualification", 1,
             "cargo test --locked -p tobkiri-harness-native --lib --features catalog-diagnostics-ci",
             "bootstrap_runtime::catalog_actual_ci::original_catalog_schema_diagnostic_driver"),
        )
        for name, count, cargo, target in commands:
            with self.subTest(step=name):
                source = step(self.native, name)
                for required in (
                    "!cancelled()", "inputs.verification == 'catalog-schema-diagnostic'",
                    "steps.native_platform.conclusion == 'success'",
                    "steps.native_inputs.conclusion == 'success'",
                    f"--expected-passed {count} --", cargo, target,
                ):
                    self.assertIn(required, source)
                for bypass in ("continue-on-error", "|| true", "--skip", "--no-run", "--list"):
                    self.assertNotIn(bypass, source)
        driver = step(self.native, commands[-1][0])
        self.assertIn("steps.catalog_prefix_reference.conclusion == 'success'", driver)
        self.assertIn("-- --ignored --exact --test-threads=1 --nocapture", driver)
        features = step(self.native, "Retain resolved and actually compiled runtime features")
        self.assertIn("--features catalog-diagnostics-ci", features)
        self.assertIn("schema-diagnostic-source-provenance.json", features)
        evidence = step(self.native, "Retain actual native execution evidence")
        self.assertIn("if: always()", evidence)
        for path in (
            "original-catalog-prefix/actual-catalog-observations.json",
            "original-catalog-prefix/actual-catalog-schema-trace.json",
            "harness-native-schema-fixed-import.log*", "harness-native-schema-checkpoint.log*",
            "harness-native-catalog-schema-diagnostic.log*", "harness-native-runtime-features/",
        ):
            self.assertIn(path, evidence)

    def test_platform_and_bound_inputs_are_explicit_prerequisites(self) -> None:
        platform = step(self.native, "Require original supported physical ownership platform")
        binder = step(self.native, "Bind the actual component, original modules and native index")
        download = self.native.index("name: whole-native-harness-component")
        self.assertGreater(
            self.native.rfind("uses: actions/download-artifact@v4", 0, download), -1
        )

        self.assertIn("id: native_platform", platform)
        self.assertIn("test \"$(uname -m)\" = arm64", platform)
        self.assertIn("test \"$(uname -r)\" = 24.6.0", platform)
        self.assertIn("id: native_inputs", binder)
        self.assertIn("harness_native_ci_inputs.py", binder)
        self.assertIn("--artifact", binder)
        self.assertIn("component.wasm", binder)
        self.assertIn("--output", binder)
        self.assertLess(self.native.index(platform), download)
        self.assertLess(download, self.native.index(binder))
        self.assertLess(
            self.native.index(binder),
            self.native.index(step(self.native, "Verify actual source metadata operations without general source rights")),
        )

    def test_diagnostics_ignore_prior_test_failures_but_require_both_prerequisites(self) -> None:
        metadata = step(
            self.native,
            "Verify actual source metadata operations without general source rights",
        )
        guard = (
            "${{ !cancelled() && steps.native_platform.conclusion == 'success' "
            "&& steps.native_inputs.conclusion == 'success' }}"
        )
        for name in (
            "Verify shared component preparation preserves source funding and custody",
            "Preserve init failures and reject unauthorized inspection and cancelled getters",
            "Run actual original Runtime.init Profile identity and opaque root getters",
            "Preserve the actual native owner when Core adopts it",
        ):
            with self.subTest(step=name):
                source = step(self.native, name)
                condition = re.search(r"(?m)^        if: (.+)$", source)
                self.assertIsNotNone(condition, name)
                self.assertEqual(condition.group(1), guard)
                self.assertNotIn("success()", condition.group(1))
                self.assertLess(self.native.index(metadata), self.native.index(source))

    def test_original_launcher_staging_uses_only_the_bound_normal_artifact(self) -> None:
        source = step(
            self.native, "Stage the verified same-run Wasm through the original Launcher"
        )
        for required in (
            "inputs.verification == 'launcher-staging'",
            "steps.native_inputs.conclusion == 'success'",
            '["launcher_component_receipt"]["sha256"]',
            'TOBKIRI_SETUP_COMPONENT_SOURCE="$TOBKIRI_TEST_NATIVE_HARNESS_COMPONENT"',
            'TOBKIRI_SETUP_COMPONENT_RECEIPT="$bound/launcher-component.json"',
            'TOBKIRI_SETUP_COMPONENT_RECEIPT_SHA256="$pin"',
            "features=native-harness-bootstrap,native-setup-review",
            '--features "$features"',
            "--lib native_harness_bootstrap::setup_display_requires_a_completed_listing_and_candidate -- --exact",
            "verify_runtime_resource_manifest(stage)",
            'name = "native-setup/component.wasm"',
            "fingerprint(copied, 32 * 1024**2) != expected",
        ):
            self.assertIn(required, source)
        for unrelated in ("catalog-schema-diagnostic", "--features core-host", "continue-on-error"):
            self.assertNotIn(unrelated, source)
        evidence = step(self.native, "Retain actual native execution evidence")
        self.assertIn("harness-native-launcher-staging.log*", evidence)

    def test_installer_executes_the_same_exact_launcher_setup_worker_test(self) -> None:
        installer = INSTALLERS.read_text(encoding="utf-8")
        source = step(installer, "Verify the original Launcher worker to native Setup boundary")
        self.assertIn(
            "--lib native_harness_bootstrap::setup_display_requires_a_completed_listing_and_candidate",
            source,
        )
        self.assertIn("-- --exact", source)
        launcher = ROOT / "tobkiri_launcher/src-tauri/src/native_harness_bootstrap.rs"
        self.assertIn(
            "fn setup_display_requires_a_completed_listing_and_candidate()",
            launcher.read_text(encoding="utf-8"),
        )

    def test_runtime_features_come_from_the_same_resolved_and_compiled_consumer(self) -> None:
        source = step(self.native, "Retain resolved and actually compiled runtime features")
        self.assertIn("steps.native_platform.conclusion == 'success'", source)
        self.assertIn("steps.native_inputs.conclusion == 'success'", source)
        self.assertIn("!cancelled()", source)
        self.assertIn("cargo tree --locked --offline -p tobkiri-harness-native", source)
        self.assertIn("--features bootstrap-ci", source)
        self.assertIn("--target aarch64-apple-darwin", source)
        self.assertIn("--edges features --invert wasmtime@47.0.4", source)
        self.assertIn('"$CARGO_TARGET_DIR"/debug/.fingerprint/wasmtime-*/lib-wasmtime.json', source)
        self.assertIn('test -s "${fingerprint%.json}"', source)
        self.assertNotIn("continue-on-error", source)
        self.assertLess(
            self.native.index(step(self.native, "Run actual original Runtime.init Profile identity and opaque root getters")),
            self.native.index(source),
        )
        self.assertLess(
            self.native.index(source),
            self.native.index(step(self.native, "Preserve the actual native owner when Core adopts it")),
        )
        self.assertIn("${{ runner.temp }}/harness-native-runtime-features/", self.native)

    def test_mandatory_commands_keep_the_real_metadata_policy_init_and_owner_cases(self) -> None:
        commands = (
            (
                "Verify shared component preparation preserves source funding and custody",
                "--expected-passed 6 --",
                "cargo test --locked -p tobkiri-harness-native --features bootstrap-ci --lib",
                "preparation::tests::",
            ),
            (
                "Verify actual source metadata operations without general source rights",
                "--expected-passed 5 --",
                "cargo test --locked -p tobkiri-harness-native --features bootstrap-ci --lib",
                "source_resolve::tests::",
            ),
            (
                "Preserve init failures and reject unauthorized inspection and cancelled getters",
                "--expected-passed 6 --",
                "cargo test --locked -p tobkiri-harness-native --features bootstrap-ci --lib",
                "bootstrap_runtime::policy_tests::",
            ),
            (
                "Run actual original Runtime.init Profile identity and opaque root getters",
                "--expected-passed 1 --",
                "cargo test --locked -p tobkiri-harness-native --features bootstrap-ci --lib",
                "bootstrap_runtime::actual_ci::actual_original_component_initializes_and_returns_original_profile_id",
            ),
            (
                "Preserve the actual native owner when Core adopts it",
                "--expected-passed 2 --",
                "cargo test --locked -p tobkiri-core --lib",
                "core::runtime_owner_tests::",
            ),
        )
        for name, count, cargo, target in commands:
            with self.subTest(step=name):
                source = step(self.native, name)
                for required in (count, cargo, target):
                    self.assertIn(required, source)
                for bypass in ("continue-on-error", "|| true", "--skip", "--no-run", "--list"):
                    self.assertNotIn(bypass, source)

        actual = (ROOT / "tobkiri_launcher/harness-native/src/bootstrap_actual_ci.rs").read_text(
            encoding="utf-8"
        )
        for operation in (
            "NativeComponentPreparation::new(invocation.clone(), source)?",
            "preparation.compile(input, &expected)?",
            ".initialize_with_profile_schemas(&selected::INDEX, Some(&selected::PROFILE_SCHEMAS))",
            "runtime.bootstrap_profile_id().await?",
        ):
            self.assertTrue(operation in actual, f"missing real consumer operation: {operation}")

    def test_actual_consumer_retains_the_shared_limits_without_ci_overrides(self) -> None:
        capacity = (ROOT / "crates/tobkiri-gate/src/native_setup_capacity.rs").read_text(
            encoding="utf-8"
        )
        store = (ROOT / "crates/tobkiri-wasm/src/native_setup_store.rs").read_text(
            encoding="utf-8"
        )
        permissions = (ROOT / "crates/tobkiri-gate/src/permissions.rs").read_text(
            encoding="utf-8"
        )
        actual = (ROOT / "tobkiri_launcher/harness-native/src/bootstrap_actual_ci.rs").read_text(
            encoding="utf-8"
        )

        self.assertIn("NATIVE_SETUP_MEMORY_BYTES: u64 = 64 * 1024 * 1024", capacity)
        self.assertIn("Duration::from_secs(30)", capacity)
        self.assertIn("const FUEL: u64 = 2_000_000_000", store)
        self.assertIn("4 * 1024 * 1024", permissions)
        for observation in (
            "peak <= tobkiri_gate::NATIVE_SETUP_MEMORY_BYTES",
            "fuel_remaining < 2_000_000_000",
            "elapsed < tobkiri_gate::NATIVE_SETUP_WALL",
        ):
            self.assertIn(observation, actual)

        consumer = step(
            self.native,
            "Run actual original Runtime.init Profile identity and opaque root getters",
        )
        for override in (
            "NATIVE_SETUP_MEMORY_BYTES=",
            "NATIVE_SETUP_WALL=",
            "TOBKIRI_TEST_NATIVE_HARNESS_FUEL=",
            "--fuel",
            "--memory",
        ):
            self.assertNotIn(override, consumer)

    def test_preparation_cannot_start_a_fresh_clock_after_compilation(self) -> None:
        actual = (ROOT / "tobkiri_launcher/harness-native/src/bootstrap_actual_ci.rs").read_text(
            encoding="utf-8"
        )
        self.assertEqual(actual.count("owner.begin_native_setup()?"), 1)
        positions = [actual.index(token) for token in (
            "owner.begin_native_setup()?",
            "NativeComponentPreparation::new(invocation.clone(), source)?",
            "File::open(&path)?",
            "preparation.compile(input, &expected)?",
            "original native deadline exhausted during component preparation",
            ".initialize_with_profile_schemas(&selected::INDEX, Some(&selected::PROFILE_SCHEMAS))",
        )]
        self.assertEqual(positions, sorted(positions))
        self.assertIn("invocation.deadline()? == deadline", actual)
        self.assertIn("std::time::Instant::now() < deadline", actual)

    def test_actual_adapter_and_ci_use_the_same_source_preparation(self) -> None:
        adapter = (ROOT / "tobkiri_launcher/src-tauri/src/native_harness_bootstrap.rs").read_text()
        actual = (ROOT / "tobkiri_launcher/harness-native/src/bootstrap_actual_ci.rs").read_text()
        shared = (ROOT / "tobkiri_launcher/harness-native/src/preparation.rs").read_text()
        metadata = (ROOT / "tobkiri_launcher/harness-native/src/bootstrap_metadata.rs").read_text()
        fixtures = '\n#[cfg(all(test, target_os = "macos"))]\n'
        self.assertEqual(shared.count(fixtures), 1)
        shared = shared.split(fixtures, 1)[0]
        # The finite worker now owns admission, cancellation and compilation;
        # the earlier adapter-local preparation carrier was removed. Check
        # the real current job sequence rather than the deleted spelling.
        current = adapter.split("async fn run_original_job(", 1)[1]
        current = re.sub(r"\s+", "", current)
        positions = [current.index(token) for token in (
            "runtime.begin(&app,&job)?",
            "job.attach_invocation(&invocation)?",
            "OriginalBootstrapInputs::new(app,job.source_custody()?,&invocation,Some(launch))?",
            "source.check_live()?",
            "NativeComponentPreparation::new_with_cancellation_parent(",
            ".compile(artifact,&expected)?",
            "letinitialize=prepared.initialize_with_setup_catalog(index,profile_schemas,catalog_delivery);",
            "caught(initialize).await",
        )]
        self.assertEqual(positions, sorted(positions))
        for caller in (adapter, actual):
            self.assertNotIn("Component::new(", caller)
            self.assertNotIn("WasmEngine::new_", caller)
        self.assertNotIn("begin_native_setup(", shared)
        self.assertNotIn("RuntimeOwner::open", shared)
        self.assertNotIn("deserialize", shared)
        compact = re.sub(r"\s+", "", shared)
        for token in (
            "self.invocation.reserve(CapacityKind::VfsBuffer,",
            "self.invocation.control().reserve(ControlKind::Frame,",
            "bytes.try_reserve_exact(size)?",
            "input.read_exact(&mutbytes)?",
            "&Digest::hash(&bytes)==expected",
            "SetupCatalog::bind(&self.component_digest,profile_schemas,delivery)",
            "Component::new(self.engine.engine(),&bytes)",
            "drop(bytes);", "drop(payload);", "drop(permit);",
        ):
            self.assertTrue(token in compact, f"shared preparation lost {token}")
        self.assertLess(compact.index(".reserve(CapacityKind::VfsBuffer,"),
                        compact.index("bytes.try_reserve_exact(size)?"))
        self.assertLess(compact.index("Component::new("), compact.index("drop(bytes);"))
        self.assertLess(compact.index("drop(bytes);"), compact.index("drop(payload);"))
        self.assertIn("schemas.bind(component)", metadata)
        self.assertLess(compact.index("SetupCatalog::bind(&self.component_digest,profile_schemas,delivery)"),
                        compact.index("NativeBootstrap::prepare_with_cancellation_parent("))
        self.assertIn("self.invocation.deadline()? == self.deadline", shared)
        self.assertIn("self.preparation.invocation", shared)
        self.assertIn("self.preparation.source", shared)

    def test_compiler_choice_is_generic_with_speed_preserved_for_existing_callers(self) -> None:
        engine = (ROOT / "crates/tobkiri-wasm/src/engine.rs").read_text()
        shared = (ROOT / "tobkiri_launcher/harness-native/src/preparation.rs").read_text()
        self.assertIn("Self::new_with_control_and_optimization(control, OptLevel::Speed)", engine)
        self.assertIn("config.cranelift_opt_level(optimization);", engine)
        self.assertIn("config.consume_fuel(true);", engine)
        self.assertIn("config.epoch_interruption(true);", engine)
        self.assertIn("config.memory_init_cow(false);", engine)
        self.assertIn("OptLevel::None", shared)
        self.assertLess(shared.index("let deadline = invocation.deadline()?"),
                        shared.index("WasmEngine::new_with_control_and_optimization("))
        self.assertNotIn("cfg(feature", shared)
        self.assertNotIn("std::env", shared)


if __name__ == "__main__":
    unittest.main()
