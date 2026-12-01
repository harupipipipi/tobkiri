from __future__ import annotations

import hashlib
import hmac
import importlib.util
import json
import plistlib
import signal
import stat
import sys
import threading
import time
import uuid
from dataclasses import dataclass, replace
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Callable, Mapping, Optional
from urllib.parse import unquote, urlencode

import pytest


ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "tobkiri_launcher/scripts/verify_macos_launcher_cold_boot.py"
WORKFLOW = ROOT / ".github/workflows/desktop-installers.yml"
CI_ARTIFACT_SCRIPT = ROOT / ".github/scripts/macos_ci_artifact.py"


def _load_script(module_name: str, script: Path):
    """Load a standalone repository script as an isolated test module."""
    spec = importlib.util.spec_from_file_location(
        module_name,
        script,
    )
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {script}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


VERIFY = _load_script("verify_macos_launcher_cold_boot", SCRIPT)
CI_ARTIFACT = _load_script("macos_ci_artifact", CI_ARTIFACT_SCRIPT)
_TEST_EXECUTABLE_NAME = VERIFY.CI_EXECUTABLE_NAME


@pytest.mark.parametrize(
    "header_delay, byte_delay, budget, succeeds",
    [(1.0, 0.0, 2.0, True), (1.0, 0.0, 0.1, False), (0.0, 0.06, 0.2, False)],
)
def test_http_cold_response_obeys_original_budget(
    header_delay: float, byte_delay: float, budget: float, succeeds: bool,
) -> None:
    """Slow valid health can finish; a short budget or trickling body cannot."""
    body = b'{"success":true}'

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            try:
                time.sleep(header_delay)
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                for value in body:
                    self.wfile.write(bytes([value]))
                    self.wfile.flush()
                    time.sleep(byte_delay)
            except (BrokenPipeError, ConnectionResetError):
                pass

        def log_message(self, *_args: object) -> None:
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            started = time.monotonic()
            response = VERIFY._http_request(
                server.server_port, "GET", "/health", {}, b"", budget,
            )
            elapsed = time.monotonic() - started
        finally:
            server.shutdown()
            worker.join(timeout=2)
    if succeeds:
        assert response is not None and response.body == body
    else:
        assert response is None
        assert elapsed < budget + 0.5


def test_http_probe_budget_shrinks_and_late_success_is_rejected() -> None:
    """Each stage uses the remaining boot budget, including panel exchange."""
    clock = _Clock()
    budgets: list[float] = []

    def request(_port, _method, _path, _headers, _body, budget):
        budgets.append(budget)
        clock.value += 29.0
        return VERIFY.HttpResponse(200, {}, b'{"success":true}')

    probes = _probes(clock, request, lambda _pid: None, [])
    args = (probes, 31.0, 18765, "GET", "/health", {}, b"")
    assert VERIFY._request_before_deadline(*args) is not None
    assert VERIFY._request_before_deadline(*args) is None
    assert VERIFY._request_before_deadline(*args) is None
    assert budgets == [30.0, 2.0]


@dataclass
class _Clock:
    value: float = 0.0

    def monotonic(self) -> float:
        return self.value

    def sleep(self, seconds: float) -> None:
        self.value += seconds


class _Process:
    pid = 4242
    stdout = None

    def poll(self) -> Optional[int]:
        return None


def _write_info_plist(app_bundle: Path, executable_name: object) -> None:
    """Write the minimal signed-bundle metadata used by cold-boot tests."""
    info_plist = app_bundle / VERIFY.INFO_PLIST_RELATIVE
    info_plist.parent.mkdir(exist_ok=True)
    with info_plist.open("wb") as output:
        plistlib.dump(
            {
                "CFBundleIdentifier": VERIFY.CI_BUNDLE_IDENTIFIER,
                "CFBundleExecutable": executable_name,
            },
            output,
        )


def _bundle_and_config(
    tmp_path: Path,
    executable_name: str = _TEST_EXECUTABLE_NAME,
) -> tuple[object, Path]:
    app_bundle = tmp_path / VERIFY.CI_APP_NAME
    executable = app_bundle / VERIFY.EXECUTABLE_DIRECTORY_RELATIVE / executable_name
    executable.parent.mkdir(parents=True)
    executable.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    executable.chmod(0o755)
    _write_info_plist(app_bundle, executable_name)

    app_data_parent = tmp_path / "Application Support"
    app_data_parent.mkdir()
    app_data_parent.chmod(0o700)
    diagnostics = tmp_path / "diagnostics"
    diagnostics.mkdir()
    config = VERIFY.ColdBootConfig(
        app_bundle=app_bundle,
        app_data_dir=app_data_parent / VERIFY.CI_APP_DATA_DIRECTORY_NAME,
        diagnostics_dir=diagnostics,
        kernel_port=18765,
        timeout_seconds=5.0,
    )
    return config, diagnostics


def _write_embedded_broker_connection(app_data_dir: Path, broker_port: int) -> None:
    connection = app_data_dir / VERIFY.BROKER_CONNECTION_RELATIVE
    connection.parent.mkdir(parents=True)
    connection.write_text(
        json.dumps(
            {
                "version": 1,
                "host": "127.0.0.1",
                "port": broker_port,
                "pid": _Process.pid,
                "token": "not-printed-test-token",
            }
        ),
        encoding="utf-8",
    )
    connection.chmod(0o600)


def _write_embedded_host_contract(app_data_dir: Path) -> None:
    contract = app_data_dir / VERIFY.HOST_CONTRACT_RELATIVE
    contract.parent.mkdir(parents=True, exist_ok=True)
    contract.write_text(
        json.dumps(
            {
                "schema_version": "tobkiri.host-contract.v1",
                "profile_id": "defaults",
                "profile_revision": "sha256:" + "a" * 64,
                "activation_id": "activation:bootstrap-template",
                "plan_digest": "sha256:" + "b" * 64,
                "values": {"panel_bootstrap_secret": "cold-boot-test-secret"},
            }
        ),
        encoding="utf-8",
    )
    contract.chmod(0o600)


def _authenticated_kernel_health_response(
    headers: object, *, packvm_disabled: bool = False,
    mode_challenge: str | None = None,
) -> object:
    assert isinstance(headers, dict)
    challenge = headers[VERIFY.DESKTOP_HEALTH_CHALLENGE_HEADER]
    assert isinstance(challenge, str) and challenge
    challenge_response = hmac.new(
        b"cold-boot-test-secret",
        challenge.encode("utf-8"),
        hashlib.sha256,
    ).hexdigest()
    data = {"panel_ready": True, "desktop_challenge_response": challenge_response}
    if packvm_disabled:
        key = hmac.digest(
            b"tobkiri.desktop-health.packvm-disabled.v1",
            b"cold-boot-test-secret",
            "sha256",
        )
        data.update(
            packvm_disabled=True,
            desktop_packvm_disabled_response=hmac.new(
                key, (mode_challenge or challenge).encode("utf-8"), hashlib.sha256,
            ).hexdigest(),
        )
    return VERIFY.HttpResponse(
        200,
        {"content-type": "application/json"},
        json.dumps(
            {
                "success": True,
                "data": data,
            }
        ).encode("utf-8"),
    )


def _probes(
    clock: _Clock,
    request: Callable[
        [int, str, str, Mapping[str, str], bytes, float], Optional[VERIFY.HttpResponse]
    ],
    parent_pid: Callable[[int], Optional[int]],
    signals: list[tuple[int, signal.Signals]],
) -> object:
    return VERIFY.ColdBootProbes(
        port_available=lambda _port: True,
        reserve_broker_port=lambda _kernel_port: 18770,
        http_request=request,
        listener_pid=lambda _port: 4243,
        parent_pid=parent_pid,
        monotonic=clock.monotonic,
        sleep=clock.sleep,
        kill_process_group=lambda process_group, sent: signals.append(
            (process_group, sent)
        ),
    )


@pytest.mark.parametrize(
    ("expect_setup", "expect_packvm_disabled", "mode_proof", "health_handoff"),
    [
        (False, False, False, False),
        (True, False, False, False),
        (True, True, False, False),
        (True, True, True, False),
        (True, True, True, True),
    ],
)
def test_cold_boot_requires_embedded_broker_then_owned_kernel_and_panel(
    tmp_path: Path, expect_setup: bool, expect_packvm_disabled: bool,
    mode_proof: bool, health_handoff: bool,
) -> None:
    config, _diagnostics = _bundle_and_config(tmp_path)
    config = replace(
        config, expect_setup=expect_setup, expect_packvm_disabled=expect_packvm_disabled,
    )
    clock = _Clock()
    signals: list[tuple[int, signal.Signals]] = []
    calls: list[tuple[int, str, str]] = []
    launched_environment: dict[str, str] = {}
    launched_executable: Optional[Path] = None
    kernel_pid = 4243

    def request(
        port: int,
        method: str,
        path: str,
        headers: object,
        body: bytes,
        _timeout: float,
    ) -> Optional[object]:
        nonlocal kernel_pid
        calls.append((port, method, path))
        if port == 18770 and method == "GET" and path == VERIFY.BROKER_HEALTH_PATH:
            _write_embedded_broker_connection(config.app_data_dir, port)
            _write_embedded_host_contract(config.app_data_dir)
            return VERIFY.HttpResponse(
                200,
                {"content-type": "application/json"},
                b'{"ok":true,"status":"running"}',
            )
        if (
            port == config.kernel_port
            and method == "GET"
            and path == VERIFY.KERNEL_HEALTH_PATH
        ):
            if health_handoff:
                kernel_pid = 4244
            return _authenticated_kernel_health_response(headers, packvm_disabled=mode_proof)
        if (
            port == config.kernel_port
            and method == "POST"
            and path == VERIFY.PANEL_AUTH_BOOTSTRAP_PATH
        ):
            assert isinstance(headers, dict)
            assert headers["X-Rumi-Desktop-Bootstrap"] == "cold-boot-test-secret"
            assert body == b"{}"
            return VERIFY.HttpResponse(
                200,
                {"content-type": "application/json"},
                b'{"success":true,"data":{"code":"one-time-code"}}',
            )
        if (
            port == config.kernel_port
            and method == "POST"
            and path == VERIFY.PANEL_AUTH_EXCHANGE_PATH
        ):
            assert isinstance(headers, dict)
            assert headers["Origin"] == f"http://127.0.0.1:{config.kernel_port}"
            assert json.loads(body) == {"code": "one-time-code"}
            return VERIFY.HttpResponse(
                200,
                {
                    "content-type": "application/json",
                    "set-cookie": "rumi_panel_session=sealed-session; HttpOnly; Path=/",
                },
                b'{"success":true,"data":{"csrf_token":"csrf-token"}}',
            )
        if port == config.kernel_port and method == "GET" and path == VERIFY.SETUP_STATUS_PATH:
            assert headers["Cookie"] == "rumi_panel_session=sealed-session"
            return VERIFY.HttpResponse(200, {}, json.dumps({
                "success": True,
                "data": {
                    "setup_state": "profile_transaction_required", "needs_setup": True,
                    "active_profile_ready": False, "launch_ready": False,
                    "host_catalog_verified": True,
                },
            }).encode())
        if port == config.kernel_port and method == "GET" and path == VERIFY.SETUP_PANEL_PATH:
            assert headers["Cookie"] == "rumi_panel_session=sealed-session"
            return VERIFY.HttpResponse(
                200, {"content-type": "text/html; charset=utf-8"},
                b'<div id="root"></div><script type="module" src="/panel/assets/app.js"></script>',
            )
        if port == config.kernel_port and method == "GET" and path == VERIFY.PACKVM_DOCTOR_PATH:
            assert headers["Cookie"] == "rumi_panel_session=sealed-session"
            return VERIFY.HttpResponse(
                200, {},
                b'{"success":true,"data":{"ready":false,"backend_id":"disabled",'
                b'"instance":"disabled","attestation_digest":null}}',
            )
        return None

    class BootProcess(_Process):
        def poll(self) -> Optional[int]:
            return 0 if expect_setup and (self.pid, signal.SIGTERM) in signals else None

    def launch(executable: Path, _bundle: Path, environment: object) -> _Process:
        nonlocal launched_executable
        launched_executable = executable
        launched_environment.update(environment)
        return BootProcess()

    result = VERIFY.verify_cold_boot(
        config,
        probes=replace(
            _probes(clock, request, lambda pid: 4242 if pid in (4243, 4244) else 1, signals),
            listener_pid=lambda port: kernel_pid if port == config.kernel_port else None,
        ),
        launch=launch,
        base_environment={
            "HOME": str(tmp_path),
            "PATH": "/usr/bin:/bin",
            "CI_TEST_SECRET": "must-not-reach-app",
            "OPENAI_API_KEY": "test-canary-must-not-reach-app",
        },
    )

    assert result.kernel_pid == (4244 if health_handoff else 4243)
    assert result.panel_reachable is True
    assert result.setup_panel_reachable is expect_setup
    assert launched_executable == (
        config.app_bundle
        / VERIFY.EXECUTABLE_DIRECTORY_RELATIVE
        / _TEST_EXECUTABLE_NAME
    )
    assert calls == [
        (18770, "GET", VERIFY.BROKER_HEALTH_PATH),
        (config.kernel_port, "GET", VERIFY.KERNEL_HEALTH_PATH),
        *([(config.kernel_port, "GET", VERIFY.KERNEL_HEALTH_PATH)] if health_handoff else []),
        (config.kernel_port, "POST", VERIFY.PANEL_AUTH_BOOTSTRAP_PATH),
        (config.kernel_port, "POST", VERIFY.PANEL_AUTH_EXCHANGE_PATH),
        *([(config.kernel_port, "GET", VERIFY.SETUP_STATUS_PATH)] if expect_setup else []),
        *([(config.kernel_port, "GET", VERIFY.PACKVM_DOCTOR_PATH)]
          if expect_packvm_disabled and not mode_proof else []),
        *([(config.kernel_port, "GET", VERIFY.SETUP_PANEL_PATH)] if expect_setup else []),
    ]
    assert launched_environment["RUMI_VIEWER_BROKER_PORT"] == "18770"
    assert launched_environment[VERIFY.CI_APP_DATA_ROOT_ENV] == str(
        config.app_data_dir
    )
    assert stat.S_IMODE(config.app_data_dir.stat().st_mode) == 0o700
    assert launched_environment["HTTPS_PROXY"] == "http://127.0.0.1:9"
    assert launched_environment["NO_PROXY"] == "127.0.0.1,localhost"
    assert "CI_TEST_SECRET" not in launched_environment
    assert "OPENAI_API_KEY" not in launched_environment
    assert signals == [(4242, signal.SIGTERM)] + ([] if expect_setup else [(4242, signal.SIGKILL)])


def test_installed_shutdown_rejects_an_orphaned_kernel_listener(monkeypatch: pytest.MonkeyPatch) -> None:
    clock = _Clock()
    signals: list[tuple[int, signal.Signals]] = []

    class ExitedLauncher(_Process):
        def poll(self) -> int:
            return 0

    probes = replace(
        _probes(clock, lambda *_args: None, lambda _pid: None, signals),
        port_available=lambda port: port != 8765,
    )
    monkeypatch.setattr(VERIFY, "INSTALLED_SHUTDOWN_TIMEOUT_SECONDS", 1.0)
    with pytest.raises(VERIFY.ColdBootError, match="did not release both listeners"):
        VERIFY._stop_installed_launcher(ExitedLauncher(), probes, 8765, 18770)
    assert signals == [(4242, signal.SIGTERM)]


@pytest.mark.parametrize("mode", [
    "adopted", "wrong-plan", "foreign-kernel", "same-kernel", "disabled",
    "legacy-disabled", "legacy-doctor", "replayed-disabled", "health-handoff",
])
def test_user_setup_observes_only_matching_new_kernel(
    tmp_path: Path, mode: str,
) -> None:
    config, _diagnostics = _bundle_and_config(tmp_path)
    config = replace(
        config, expect_setup=True, user_setup_timeout_seconds=5.0,
        expect_packvm_disabled=mode in {
            "disabled", "legacy-disabled", "legacy-doctor", "replayed-disabled", "health-handoff",
        },
    )
    _write_embedded_host_contract(config.app_data_dir)
    contract = config.app_data_dir / VERIFY.HOST_CONTRACT_RELATIVE
    clock = _Clock()
    calls: list[tuple[str, str]] = []
    active = "activation:confirmed-install"
    active_pid = 4244

    def request(_port, method, path, headers, _body, _timeout):
        nonlocal active_pid
        calls.append((method, path))
        if path == VERIFY.KERNEL_HEALTH_PATH:
            if mode == "health-handoff":
                active_pid = 4245
            return _authenticated_kernel_health_response(
                headers, packvm_disabled=mode in {"disabled", "replayed-disabled", "health-handoff"},
                mode_challenge="older-challenge" if mode == "replayed-disabled" else None,
            )
        response_headers = {}
        if path == VERIFY.PANEL_AUTH_BOOTSTRAP_PATH:
            data = {"code": "observer"}
        elif path == VERIFY.PANEL_AUTH_EXCHANGE_PATH:
            response_headers = {"set-cookie": "rumi_panel_session=observe; HttpOnly; Path=/"}
            data = {"csrf_token": "present"}
        elif path == VERIFY.PACKVM_DOCTOR_PATH:
            assert headers["Cookie"] == "rumi_panel_session=observe"
            data = {
                "ready": False, "attestation_digest": None,
                "backend_id": "disabled" if mode == "legacy-disabled" else "macos-vz",
                "instance": "disabled" if mode == "legacy-disabled" else "unprovisioned",
            }
        else:
            assert path == VERIFY.SETUP_STATUS_PATH
            assert headers["Cookie"] == "rumi_panel_session=observe"
            data = {
                "setup_state": "complete",
                "needs_setup": False,
                "active_profile_ready": True,
                "host_catalog_verified": True,
                "launch_ready": True,
                "runtime_ready": clock.value >= 3.0,
                "runtime_status": "runtime_ready" if clock.value >= 3.0 else "panel_ready",
                "profile_id": "defaults",
                "plan_digest": "sha256:" + ("c" if mode == "wrong-plan" else "b") * 64,
                "activation_id": active,
            }
        return VERIFY.HttpResponse(
            200, response_headers, json.dumps({"success": True, "data": data}).encode(),
        )

    def listener_pid(_port: int) -> int:
        if clock.value >= 1.0:
            current = json.loads(contract.read_text(encoding="utf-8"))
            current["activation_id"] = active
            contract.write_text(json.dumps(current), encoding="utf-8")
        if mode == "same-kernel" or clock.value < 2.0:
            return 4243
        return active_pid

    probes = replace(
        _probes(clock, request, lambda _pid: 1 if mode == "foreign-kernel" else 4242, []),
        listener_pid=listener_pid,
    )
    initial = VERIFY.ColdBootResult(18770, config.kernel_port, 4242, 4243, True, True)
    if mode in {"adopted", "disabled", "legacy-disabled", "health-handoff"}:
        setup = VERIFY._wait_for_user_setup_activation(config, probes, _Process(), initial)
        result = setup.result
        assert result.kernel_pid == (4245 if mode == "health-handoff" else 4244)
        assert result.setup_activation_verified is True
        assert setup.contract.activation_id == active
        assert calls == [
            ("GET", VERIFY.KERNEL_HEALTH_PATH),
            *([("GET", VERIFY.KERNEL_HEALTH_PATH)] if mode == "health-handoff" else []),
            ("POST", VERIFY.PANEL_AUTH_BOOTSTRAP_PATH),
            ("POST", VERIFY.PANEL_AUTH_EXCHANGE_PATH),
            *([("GET", VERIFY.SETUP_STATUS_PATH)] if mode != "health-handoff" else []),
            ("GET", VERIFY.SETUP_STATUS_PATH),
            *([("GET", VERIFY.PACKVM_DOCTOR_PATH)] if mode == "legacy-disabled" else []),
        ]
    elif mode == "legacy-doctor":
        with pytest.raises(VERIFY.ColdBootError, match="restarted Kernel Doctor"):
            VERIFY._wait_for_user_setup_activation(config, probes, _Process(), initial)
    elif mode == "replayed-disabled":
        with pytest.raises(VERIFY.ColdBootError, match="health could not verify PackVM"):
            VERIFY._wait_for_user_setup_activation(config, probes, _Process(), initial)
        assert calls == [("GET", VERIFY.KERNEL_HEALTH_PATH)]
    else:
        with pytest.raises(VERIFY.ColdBootError, match="did not reach an active Profile"):
            VERIFY._wait_for_user_setup_activation(config, probes, _Process(), initial)
        if mode in ("foreign-kernel", "same-kernel"):
            assert calls == []


@pytest.mark.parametrize("mode", [
    "matches", "configured-openai", "missing-openai-credential", "keyless-openai-route",
    "wrong-provider", "wrong-model", "old-prompt", "partial", "wrong-reference", "changed-kernel",
    "foreign-kernel", "changed-activation",
])
def test_user_chat_checks_the_persisted_turn_on_the_setup_kernel(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str],
    mode: str,
) -> None:
    config, _ = _bundle_and_config(tmp_path)
    _write_embedded_host_contract(config.app_data_dir)
    contract = VERIFY._read_host_contract(config)
    assert contract is not None
    result = VERIFY.ColdBootResult(18770, config.kernel_port, 4242, 4244, True, True, True)
    active = VERIFY._ActivatedSetup(result, contract, "rumi_panel_session=observer-secret")
    openai = mode in {
        "configured-openai", "missing-openai-credential", "keyless-openai-route",
    }
    provider_id = "connection/openai:main" if openai else "connection/llama"
    model_id = "gpt-4.1-mini" if openai else "gemma-3-1b"
    credential_status = "configured" if openai else "not_required"
    if mode in {"wrong-provider", "missing-openai-credential"}:
        credential_status = "missing"
    if mode == "keyless-openai-route":
        credential_status = "not_required"
    expected = VERIFY.UserChatObservation(
        5.0, provider_id, model_id, require_credential=openai,
    )
    clock = _Clock()
    nonce = "test-nonce"
    prompt = f"Reply with a short greeting. Tobkiri verification {nonce}."
    conversation_id = "chat:test"
    records = {
        "/api/connections/status": {"providers": [{
            "provider_instance_id": provider_id,
            "enabled": True,
            "credential_status": credential_status,
        }]},
        "/api/ai/profiles": {"profiles": [{
            "profile_id": "saved-model",
            "model_id": "other" if mode == "wrong-model" else model_id,
            "provider_id": provider_id,
            "route_configured": True,
        }]},
        "/api/chat/conversations": {"conversations": [{
            "id": conversation_id, "model": "saved-model",
        }]},
        "/api/chat/conversation?" + urlencode({"conversation_id": conversation_id}): {
            "id": conversation_id, "model": "saved-model", "conversation_revision": 3,
            "messages": [
                {"id": "user", "role": "user", "content": "old" if mode == "old-prompt" else prompt},
                {"id": "reply", "role": "assistant", "content": [{"type": "text", "text": "Hello"}]},
            ],
        },
        "/api/chat/turns?" + urlencode({"conversation_id": conversation_id}): {"turns": [{
            "profile_id": contract.profile_id,
            "conversation_id": conversation_id,
            "status": "running" if mode == "partial" else "completed",
            "result_reference": {
                "conversation_id": conversation_id, "conversation_revision": 3,
                "user_message_id": "user",
                "assistant_message_id": "other" if mode == "wrong-reference" else "reply",
            },
        }]},
    }
    request_ids: set[uuid.UUID] = set()
    observed: list[str] = []

    def request(port, method, path, headers, body, _timeout):
        assert port == config.kernel_port and method == "GET" and body == b""
        assert headers["Cookie"] == active.cookie
        request_id = uuid.UUID(headers["X-Tobkiri-Request-ID"])
        assert request_id.version == 4 and request_id not in request_ids
        request_ids.add(request_id)
        prefix = "/api/contracts/defaultspack/"
        assert path.startswith(prefix)
        target = unquote(path[len(prefix):]).removeprefix("GET ")
        observed.append(target)
        if mode == "changed-activation" and target.startswith("/api/chat/turns?"):
            monkeypatch.setattr(VERIFY, "_read_host_contract", lambda _: None)
        return VERIFY.HttpResponse(
            200, {}, json.dumps({"success": True, "data": records[target]}).encode(),
        )

    probes = replace(
        _probes(clock, request, lambda _pid: 1 if mode == "foreign-kernel" else 4242, []),
        listener_pid=lambda _port: 4245 if mode == "changed-kernel" else 4244,
    )
    monkeypatch.setattr(VERIFY.secrets, "token_hex", lambda _: nonce)
    if mode in {"matches", "configured-openai"}:
        checked = VERIFY._wait_for_user_chat(config, probes, _Process(), active, expected)
        assert checked == replace(result, saved_chat_verified=True)
        assert observed == list(records)
    elif mode in {"changed-kernel", "foreign-kernel", "changed-activation"}:
        with pytest.raises(VERIFY.ColdBootError, match="Launcher-owned Kernel changed"):
            VERIFY._wait_for_user_chat(config, probes, _Process(), active, expected)
        if mode != "changed-activation":
            assert observed == []
    else:
        with pytest.raises(VERIFY.ColdBootError, match="did not complete and persist"):
            VERIFY._wait_for_user_chat(config, probes, _Process(), active, expected)
    if mode in {"keyless-openai-route", "missing-openai-credential"}:
        assert observed and set(observed) == {"/api/connections/status"}
    output = capsys.readouterr().out
    assert prompt in output
    assert "observer-secret" not in output and "Hello" not in output


def test_user_chat_failure_shuts_down_without_copying_app_output(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    config, diagnostics = _bundle_and_config(tmp_path)
    config = replace(
        config, expect_setup=True, user_setup_timeout_seconds=5.0,
        user_chat=VERIFY.UserChatObservation(5.0, "connection/llama", "gemma-3-1b"),
    )
    signals: list[tuple[int, signal.Signals]] = []

    class App(_Process):
        def poll(self) -> int | None:
            return 0 if signals else None

    class Output:
        def __init__(self, _app: App) -> None:
            pass

        def text(self) -> str:
            raise AssertionError("manual observation must omit captured application output")

    def failed_chat(*_args: object) -> None:
        raise VERIFY.ColdBootError("chat verification timed out")

    result = VERIFY.ColdBootResult(18770, config.kernel_port, 4242, 4244, True, True, True)
    monkeypatch.setattr(VERIFY, "_OutputCollector", Output)
    monkeypatch.setattr(VERIFY, "_wait_for_readiness", lambda *_: result)
    monkeypatch.setattr(VERIFY, "_wait_for_user_setup_activation", lambda *_: object())
    monkeypatch.setattr(VERIFY, "_wait_for_user_chat", failed_chat)
    with pytest.raises(VERIFY.ColdBootError, match="chat verification timed out"):
        VERIFY.verify_cold_boot(
            config, probes=_probes(_Clock(), lambda *_: None, lambda _: 4242, signals),
            launch=lambda *_: App(), base_environment={"HOME": str(tmp_path), "PATH": "/usr/bin"},
        )
    assert signals == [(4242, signal.SIGTERM)]
    diagnostic = json.loads((diagnostics / VERIFY.DIAGNOSTIC_FILENAME).read_text())
    assert diagnostic["error"] == "chat verification timed out"
    assert diagnostic["process_output_tail"] == ""


def test_panel_auth_response_rejects_unauthenticated_static_panel() -> None:
    response = VERIFY.HttpResponse(
        200,
        {
            "content-type": "text/html; charset=utf-8",
            "cache-control": "no-store",
        },
        b'<html><script src="/panel/assets/index-test.js"></script></html>',
    )

    assert VERIFY._successful_panel_auth_response(response) is None


@pytest.mark.parametrize("already_active", [False, True])
def test_setup_probe_rejects_bootstrap_or_already_active_profile(
    tmp_path: Path, already_active: bool,
) -> None:
    config, _diagnostics = _bundle_and_config(tmp_path)
    calls: list[str] = []

    def request(_port, _method, path, _headers, _body, _timeout):
        calls.append(path)
        if path == VERIFY.SETUP_STATUS_PATH:
            data = {
                "setup_state": "profile_transaction_required", "needs_setup": True,
                "active_profile_ready": already_active, "launch_ready": already_active,
                "host_catalog_verified": True,
            }
            return VERIFY.HttpResponse(200, {}, json.dumps({"success": True, "data": data}).encode())
        return VERIFY.HttpResponse(
            200, {"content-type": "text/html"}, b'<script src="/panel/bootstrap.js"></script>',
        )

    probes = _probes(_Clock(), request, lambda _pid: 1, [])
    assert not VERIFY._fresh_setup_is_reachable(
        config, probes, "rumi_panel_session=test; HttpOnly; Path=/", 10.0,
        packvm_disabled_proved=False,
    )
    assert calls == [VERIFY.SETUP_STATUS_PATH] + ([] if already_active else [VERIFY.SETUP_PANEL_PATH])


def test_embedded_bootstrap_contract_rejects_reused_profile_and_plan_digest(
    tmp_path: Path,
) -> None:
    config, _diagnostics = _bundle_and_config(tmp_path)
    _write_embedded_host_contract(config.app_data_dir)
    contract = config.app_data_dir / VERIFY.HOST_CONTRACT_RELATIVE
    document = json.loads(contract.read_text(encoding="utf-8"))
    document["plan_digest"] = document["profile_revision"]
    contract.write_text(json.dumps(document), encoding="utf-8")
    contract.chmod(0o600)

    assert VERIFY._read_host_contract(config) is None


@pytest.mark.parametrize(
    ("headers", "body"),
    [
        (
            {"content-type": "text/html; charset=utf-8"},
            (
                b"<!doctype html>Tobkiri Launcher authentication required"
                b"/api/panel/auth/exchange"
            ),
        ),
        (
            {
                "content-type": "text/html; charset=utf-8",
                "cache-control": "no-store",
            },
            b"<!doctype html>Tobkiri Launcher authentication required",
        ),
    ],
)
def test_panel_auth_response_requires_successful_json_envelope(
    headers: dict[str, str],
    body: bytes,
) -> None:
    response = VERIFY.HttpResponse(200, headers, body)

    assert VERIFY._successful_panel_auth_response(response) is None


def test_cold_boot_rejects_healthy_kernel_not_owned_by_launched_app(
    tmp_path: Path,
) -> None:
    config, diagnostics = _bundle_and_config(tmp_path)
    clock = _Clock()
    signals: list[tuple[int, signal.Signals]] = []

    def request(
        port: int,
        method: str,
        path: str,
        headers: object,
        _body: bytes,
        _timeout: float,
    ) -> Optional[object]:
        if port == 18770 and method == "GET" and path == VERIFY.BROKER_HEALTH_PATH:
            _write_embedded_broker_connection(config.app_data_dir, port)
            _write_embedded_host_contract(config.app_data_dir)
            return VERIFY.HttpResponse(200, {}, b'{"ok":true,"status":"running"}')
        if (
            port == config.kernel_port
            and method == "GET"
            and path == VERIFY.KERNEL_HEALTH_PATH
        ):
            return _authenticated_kernel_health_response(headers)
        return None

    with pytest.raises(VERIFY.ColdBootError, match="not owned"):
        VERIFY.verify_cold_boot(
            config,
            probes=_probes(clock, request, lambda _process_id: 1, signals),
            launch=lambda *_args: _Process(),
            base_environment={"HOME": str(tmp_path), "PATH": "/usr/bin:/bin"},
        )

    diagnostic = json.loads(
        (diagnostics / VERIFY.DIAGNOSTIC_FILENAME).read_text(encoding="utf-8")
    )
    assert diagnostic["status"] == "failed"
    assert "not-printed-test-token" not in json.dumps(diagnostic)
    assert signals == [
        (4242, signal.SIGTERM),
        (4242, signal.SIGKILL),
    ]


@pytest.mark.parametrize(
    ("status", "body", "expected"),
    [
        (503, b"secret-response", "http_not_ok"),
        (200, b"not-json-secret", "invalid_envelope"),
        (200, b'{"success":true,"data":null}', "invalid_payload"),
        (200, b'{"success":true,"data":{"panel_ready":false}}', "panel_not_ready"),
        (200, b'{"success":true,"data":{}}', "challenge_missing"),
        (200, b'{"success":true,"data":{"desktop_challenge_response":"private-proof"}}',
         "challenge_mismatch"),
    ],
)
def test_kernel_health_failure_reports_only_fixed_codes(
    status: int, body: bytes, expected: str,
) -> None:
    response = VERIFY.HttpResponse(status, {}, body)
    assert VERIFY._kernel_health_failure(response, "private-key", "nonce") == expected
    assert VERIFY._kernel_is_healthy(response, "private-key", "nonce") is False
    assert VERIFY._kernel_health_failure(None, "private-key", "nonce") == "unreachable"


@pytest.mark.parametrize("case", [
    "unsigned-flag", "missing-flag", "numeric-flag", "enabled", "ordinary-proof", "unicode",
])
def test_modern_packvm_health_refuses_invalid_mode_without_legacy_fallback(case: str) -> None:
    challenge = "current-mode-challenge"
    key = "cold-boot-test-secret"
    response = _authenticated_kernel_health_response(
        {VERIFY.DESKTOP_HEALTH_CHALLENGE_HEADER: challenge},
        packvm_disabled=True,
    )
    document = response.json_object()
    payload = document["data"]
    if case == "unsigned-flag":
        del payload["desktop_packvm_disabled_response"]
    elif case == "missing-flag":
        del payload["packvm_disabled"]
    elif case == "numeric-flag":
        payload["packvm_disabled"] = 1
    elif case == "enabled":
        payload["packvm_disabled"] = False
    elif case == "ordinary-proof":
        payload["desktop_packvm_disabled_response"] = payload["desktop_challenge_response"]
    else:
        payload["desktop_packvm_disabled_response"] = "非ASCII"
    response = replace(response, body=json.dumps(document).encode())

    assert VERIFY._kernel_is_healthy(response, key, challenge)
    with pytest.raises(VERIFY.ColdBootError, match="health could not verify PackVM"):
        VERIFY._has_packvm_disabled_health_proof(response, key, challenge)


@pytest.mark.parametrize(
    "stage",
    ["bootstrap_contract", "authenticated_kernel_health", "panel_authentication"],
)
def test_cold_boot_timeout_identifies_stage_without_response_payload(
    tmp_path: Path, stage: str,
) -> None:
    config, diagnostics = _bundle_and_config(tmp_path)
    clock = _Clock()
    signals: list[tuple[int, signal.Signals]] = []

    def request(
        port: int, method: str, path: str, headers: object, _body: bytes, _timeout: float,
    ) -> Optional[object]:
        if path == VERIFY.BROKER_HEALTH_PATH:
            _write_embedded_broker_connection(config.app_data_dir, port)
            if stage != "bootstrap_contract":
                _write_embedded_host_contract(config.app_data_dir)
            return VERIFY.HttpResponse(200, {}, b'{"ok":true,"status":"running"}')
        if path == VERIFY.KERNEL_HEALTH_PATH and stage == "panel_authentication":
            return _authenticated_kernel_health_response(headers)
        return VERIFY.HttpResponse(503, {}, b'private-response-must-not-be-logged')

    with pytest.raises(VERIFY.ColdBootError, match=f"pending stage: {stage}"):
        VERIFY.verify_cold_boot(
            config,
            probes=_probes(clock, request, lambda _pid: _Process.pid, signals),
            launch=lambda *_args: _Process(),
            base_environment={"HOME": str(tmp_path), "PATH": "/usr/bin:/bin"},
        )
    diagnostic = (diagnostics / VERIFY.DIAGNOSTIC_FILENAME).read_text()
    assert stage in diagnostic
    assert "private-response" not in diagnostic
    assert "cold-boot-test-secret" not in diagnostic
    assert "not-printed-test-token" not in diagnostic
    assert signals == [(4242, signal.SIGTERM), (4242, signal.SIGKILL)]


def test_cold_boot_fails_closed_when_ci_app_data_is_not_fresh(tmp_path: Path) -> None:
    config, _diagnostics = _bundle_and_config(tmp_path)
    config.app_data_dir.mkdir()
    launched = False

    def launch(*_args: object) -> _Process:
        nonlocal launched
        launched = True
        return _Process()

    with pytest.raises(VERIFY.ColdBootError, match="must be fresh"):
        VERIFY.verify_cold_boot(
            config,
            launch=launch,
            base_environment={"HOME": str(tmp_path), "PATH": "/usr/bin:/bin"},
        )

    assert launched is False


def test_cold_boot_executable_matches_the_ci_attestation_contract() -> None:
    attested_executable = Path(CI_ARTIFACT.SIGNED_PATHS[0])

    assert (
        VERIFY.EXECUTABLE_DIRECTORY_RELATIVE / VERIFY.CI_EXECUTABLE_NAME
        == attested_executable
    )


@pytest.mark.parametrize(
    "executable_name",
    [
        "",
        "/tmp/launcher",
        "nested/launcher",
        "../launcher",
        ".",
        "..",
        r"nested\\launcher",
        "unattested-launcher",
    ],
)
def test_cold_boot_rejects_unsafe_cf_bundle_executable(
    tmp_path: Path,
    executable_name: str,
) -> None:
    config, _diagnostics = _bundle_and_config(tmp_path)
    _write_info_plist(config.app_bundle, executable_name)
    launched = False

    def launch(*_args: object) -> _Process:
        nonlocal launched
        launched = True
        return _Process()

    with pytest.raises(VERIFY.ColdBootError, match="CFBundleExecutable"):
        VERIFY.verify_cold_boot(config, launch=launch)

    assert launched is False


def test_cold_boot_rejects_symlink_cf_bundle_executable(tmp_path: Path) -> None:
    config, _diagnostics = _bundle_and_config(tmp_path)
    executable = (
        config.app_bundle
        / VERIFY.EXECUTABLE_DIRECTORY_RELATIVE
        / _TEST_EXECUTABLE_NAME
    )
    outside_executable = tmp_path / "outside-launcher"
    outside_executable.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    outside_executable.chmod(0o755)
    executable.unlink()
    executable.symlink_to(outside_executable)

    with pytest.raises(VERIFY.ColdBootError, match="canonical regular file"):
        VERIFY.verify_cold_boot(config)


def test_workflow_runs_cold_boot_after_host_seal_and_before_dmg() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")

    host_seal = workflow.index("Host-seal and launch-test packaged Python")
    cold_boot = workflow.index("Cold-boot packaged macOS CI/E2E Launcher")
    dmg = workflow.index("Build macOS DMG installer")

    assert host_seal < cold_boot < dmg
    assert "verify_macos_launcher_cold_boot.py" in workflow
    assert "--kernel-port 8765" in workflow
    assert "--timeout-seconds 180" in workflow
    assert "launcher-cold-boot.v1.json" in workflow
