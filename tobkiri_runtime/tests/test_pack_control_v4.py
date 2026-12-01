"""Direct regressions for the captured Pack v4 control plane."""

from __future__ import annotations

import json
import http.cookiejar
import os
import shutil
import threading
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path

import pytest

from core_runtime.pack_control_v4 import (
    CONTROL_PRESENTATION_CONTRACT,
    PACK_CONTROL_CONTRACT,
    PackControlConflict,
    PackControlDenied,
    PackControlOutcomeUnknown,
    PackControlUnavailable,
    PackControlUnapproved,
    capture_pack_control_session,
)
from core_runtime.authority.v4 import AuditUnavailable, AuthorityStore
from core_runtime.pack_api_server import PackAPIServer
from core_runtime.panel_auth import PanelAuthManager
import core_runtime.bootstrap.profile_capture as profile_capture
from core_runtime.bootstrap.profile_capture import (
    capture_default_profile,
    prepare_default_profile_confirmation,
)
import core_runtime.pack_control_v4 as pack_control


TARGET_PACK = "rumi_model_evals_pack"
REQUIRED_PACK = "rumi_file_inspect_pack"


def _capture_control_session(**kwargs):
    """Compose the Defaultspack runtime surface explicitly for direct tests."""

    from ecosystem.defaultspack.domain.runtime_surface_v4 import (
        create_runtime_surface_services,
    )

    return capture_pack_control_session(
        runtime_surface_factory=create_runtime_surface_services,
        **kwargs,
    )


@pytest.fixture
def captured_session(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    """Capture one isolated canonical Defaults Profile and approval store."""
    user_data = tmp_path / "user-data"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    capture_default_profile(confirmation=prepare_default_profile_confirmation())
    session = _capture_control_session()
    state_path = user_data / "workspaces" / "defaults" / "activation" / "active.json"
    yield session, state_path, user_data


def _invoke(
    session, operation: str, payload: dict | None = None, session_id: str = "session-a"
):
    return session.invoke(
        PACK_CONTROL_CONTRACT,
        operation,
        {**(payload or {}), "_session_id": session_id},
    )


def _approve_target(session) -> None:
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    candidate = _invoke(session, "approval.candidate", {"pack_id": TARGET_PACK})
    _invoke(
        session,
        "approval.approve",
        {"pack_id": TARGET_PACK, "candidate_id": candidate["candidate_id"]},
    )


def _catalog_pack(catalog: dict, pack_id: str) -> dict:
    """Return one Pack projection from a catalog response."""
    return next(item for item in catalog["packs"] if item["pack_id"] == pack_id)


def _catalog_operation(pack: dict, contract_id: str, operation_id: str) -> dict:
    """Return one declared operation from a Pack projection."""
    return next(
        item
        for item in pack["operations"]
        if item["contract_id"] == contract_id and item["operation_id"] == operation_id
    )


def test_catalog_separates_admission_and_active_pack_digests(
    captured_session, caplog: pytest.LogCaptureFixture
) -> None:
    """Execution joins use verified plan artifacts; approvals retain record identity."""
    session, _state_path, _user_data = captured_session
    catalog = _invoke(session, "catalog.read")
    active = capture_default_profile()
    artifacts = {
        item["identity"]: item["artifact_digest"]
        for item in active.resolved.plan["effective_set"]
    }
    records = pack_control.load_pack_catalog()
    for row in catalog["packs"]:
        pack_id = row["pack_id"]
        assert row["artifact_digest"] == pack_control._record_digest(records[pack_id])
        assert row["pack_artifact_digest"] == artifacts.get(pack_id)
    required = _catalog_pack(catalog, REQUIRED_PACK)
    assert required["pack_artifact_digest"] is not None
    assert required["pack_artifact_digest"] != required["artifact_digest"]
    assert _catalog_pack(catalog, TARGET_PACK)["pack_artifact_digest"] is None
    messages = [
        record.getMessage()
        for record in caplog.records
        if record.name == "core_runtime.profile_operation_timing"
    ]
    for phase in ("active_snapshot", "artifact_catalog", "handler"):
        assert any(f"phase={phase}.finish" in message for message in messages)
    assert str(_user_data) not in "\n".join(messages)
    assert len(messages) <= 32


def test_dashboard_counts_only_active_approved_packs_without_catalog_projection(
    captured_session, monkeypatch: pytest.MonkeyPatch
) -> None:
    session, _state_path, _user_data = captured_session
    initial = _invoke(session, "catalog.read")
    initial_enabled = sum(item["enabled"] is True for item in initial["packs"])
    assert _invoke(session, "dashboard.read")["packs"] == {
        "total": initial["count"],
        "enabled": initial_enabled,
        "disabled": initial["count"] - initial_enabled,
    }

    _approve_target(session)
    _invoke(session, "pack.enable", {"pack_id": TARGET_PACK})
    enabled_catalog = _invoke(session, "catalog.read")
    expected_enabled = sum(item["enabled"] is True for item in enabled_catalog["packs"])
    assert expected_enabled == initial_enabled + 1

    def unexpected_projection(*_args, **_kwargs):
        raise AssertionError("Home counts must not project the full Pack catalog")

    monkeypatch.setattr(pack_control, "_catalog_payload", unexpected_projection)
    monkeypatch.setattr(pack_control, "_active_grant_bindings", unexpected_projection)
    assert _invoke(session, "dashboard.read")["packs"] == {
        "total": enabled_catalog["count"],
        "enabled": expected_enabled,
        "disabled": enabled_catalog["count"] - expected_enabled,
    }


def test_dashboard_rejects_stale_inactive_install_binding(
    captured_session, monkeypatch: pytest.MonkeyPatch
) -> None:
    session, _state_path, _user_data = captured_session
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    original = pack_control._require_install_binding

    def reject_target(pack_id, record, entry, binding):
        if pack_id == TARGET_PACK:
            raise pack_control.PackControlDigestMismatch("stale inactive install")
        return original(pack_id, record, entry, binding)

    monkeypatch.setattr(pack_control, "_require_install_binding", reject_target)
    with pytest.raises(pack_control.PackControlDigestMismatch, match="stale inactive install"):
        _invoke(session, "dashboard.read")


@pytest.mark.parametrize("when", ["projection", "physical_exit"])
def test_dashboard_rejects_control_state_change_before_return(
    captured_session, monkeypatch: pytest.MonkeyPatch, when: str,
) -> None:
    """A real concurrent state publication cannot escape the read exit guard."""
    session, _state_path, _user_data = captured_session
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    profile_id = session.profile_id
    assert TARGET_PACK in pack_control._read_control_state(profile_id, read_only=True)

    if when == "projection":
        original_binding_check = pack_control._require_install_binding

        def remove_install_after_check(pack_id, record, entry, binding):
            original_binding_check(pack_id, record, entry, binding)
            if pack_id == TARGET_PACK:
                pack_control._write_control_state(profile_id, {})

        monkeypatch.setattr(
            pack_control, "_require_install_binding", remove_install_after_check,
        )
    else:
        original_read = pack_control._catalog_metadata_read

        @contextmanager
        def remove_install_at_exit(*args, **kwargs):
            with original_read(*args, **kwargs) as read:
                yield read
                pack_control._write_control_state(profile_id, {})

        monkeypatch.setattr(
            pack_control, "_catalog_metadata_read", remove_install_at_exit,
        )

    with pytest.raises(pack_control.PackControlStaleRevision, match="control state"):
        _invoke(session, "dashboard.read")


def test_reconfirmation_excludes_optional_packs_with_stale_approvals(
    captured_session, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A preserved optional Pack whose approval no longer verifies is
    excluded from the reconfirmation candidate instead of denying the
    whole Profile upgrade.  Its stale approval record remains untouched
    and must be re-approved before the Pack can be enabled again."""
    session, _state_path, user_data = captured_session
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    candidate = _invoke(
        session, "approval.candidate", {"pack_id": TARGET_PACK}
    )
    _invoke(
        session,
        "approval.approve",
        {"pack_id": TARGET_PACK, "candidate_id": candidate["candidate_id"]},
    )
    _invoke(session, "pack.enable", {"pack_id": TARGET_PACK})

    resolved, _ = profile_capture._resolve_bootstrap_candidate()
    assert TARGET_PACK in {
        row["pack_id"] for row in resolved.profile["packs"]
    }

    monkeypatch.setattr(
        pack_control,
        "control_catalog_revision",
        lambda: "sha256:" + "0" * 64,
    )
    resolved, _ = profile_capture._resolve_bootstrap_candidate()
    assert TARGET_PACK not in {
        row["pack_id"] for row in resolved.profile["packs"]
    }

    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults"
        / f"{TARGET_PACK}.json"
    )
    assert approval_path.is_file()


@pytest.mark.parametrize(
    "pack_id",
    [TARGET_PACK, "rumi_agent_workroom_pack", "rumi_scheduler_tool_adapter_pack"],
)
def test_catalog_install_approve_enable_and_restart_read_back(captured_session, pack_id: str) -> None:
    """The positive lifecycle survives a fresh captured session."""
    session, _state_path, user_data = captured_session
    initial = _invoke(session, "catalog.read")
    source_catalog = json.loads(
        (Path(__file__).resolve().parents[1] / "schemas" / "pack_v4_catalog.v1.json")
        .read_text(encoding="utf-8")
    )
    expected_pack_ids = set(source_catalog["pack_ids"])
    assert {row["pack_id"] for row in initial["packs"]} == expected_pack_ids
    assert initial["count"] == len(expected_pack_ids)
    target = _catalog_pack(initial, pack_id)
    assert target["installed"] is False
    assert target["enabled"] is False
    assert target["approved"] is False

    assert _invoke(session, "pack.install", {"pack_id": pack_id})["installed"]
    candidate = _invoke(
        session,
        "approval.candidate",
        {"pack_id": pack_id},
    )
    approved = _invoke(
        session,
        "approval.approve",
        {"pack_id": pack_id, "candidate_id": candidate["candidate_id"]},
    )
    assert approved["approved"] is True
    enabled = _invoke(session, "pack.enable", {"pack_id": pack_id})
    assert enabled["enabled"] is True

    restarted = _capture_control_session()
    restarted_catalog = _invoke(restarted, "catalog.read")
    assert {row["pack_id"] for row in restarted_catalog["packs"]} == expected_pack_ids
    assert restarted_catalog["count"] == len(expected_pack_ids)
    status = _invoke(restarted, "pack.status", {"pack_id": pack_id})
    assert status["installed"] is True
    assert status["approved"] is True
    assert status["enabled"] is True

    first_activation = capture_default_profile().activation["activation_id"]
    assert (
        _invoke(restarted, "pack.disable", {"pack_id": pack_id})["enabled"] is False
    )
    recaptured = _capture_control_session()
    assert (
        _invoke(recaptured, "pack.status", {"pack_id": pack_id})["enabled"] is False
    )
    assert capture_default_profile().activation["activation_id"] != first_activation

    from core_runtime.authority.v4 import AuthorityStore

    with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
        assert authority.active_activation_reservation(str(first_activation)) is None


def test_committed_enable_with_failed_recapture_is_never_a_definite_failure(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The active pointer can commit before a read-back exception."""

    session, _state_path, _user_data = captured_session
    _approve_target(session)
    before = capture_default_profile().activation["activation_id"]

    def fail_recapture() -> None:
        raise OSError("read-back unavailable")

    monkeypatch.setattr(session, "_recapture", fail_recapture)
    with pytest.raises(PackControlOutcomeUnknown):
        _invoke(session, "pack.enable", {"pack_id": TARGET_PACK})

    active = capture_default_profile()
    assert active.activation["activation_id"] != before
    assert TARGET_PACK in {item["pack_id"] for item in active.resolved.profile["packs"]}


def test_committed_approval_with_failed_recapture_is_indeterminate(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    session, _state_path, user_data = captured_session
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    candidate = _invoke(session, "approval.candidate", {"pack_id": TARGET_PACK})

    def fail_recapture() -> None:
        raise OSError("read-back unavailable")

    monkeypatch.setattr(session, "_recapture", fail_recapture)
    with pytest.raises(PackControlOutcomeUnknown):
        _invoke(
            session,
            "approval.approve",
            {"pack_id": TARGET_PACK, "candidate_id": candidate["candidate_id"]},
        )

    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults" / f"{TARGET_PACK}.json"
    )
    assert approval_path.is_file()
    assert _invoke(
        _capture_control_session(), "pack.status", {"pack_id": TARGET_PACK}
    )["approved"] is True


def test_install_published_before_persistence_error_is_indeterminate(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A post-publication durability error cannot claim the receipt is absent."""

    session, _state_path, user_data = captured_session
    original = pack_control.SecureDirectory.write_bytes_atomic

    def publish_then_fail(self, relative, data, **kwargs):
        original(self, relative, data, **kwargs)
        if Path(relative) == Path("defaults.v4.json"):
            raise OSError("directory fsync failed after publication")

    monkeypatch.setattr(
        pack_control.SecureDirectory,
        "write_bytes_atomic",
        publish_then_fail,
    )
    with pytest.raises(PackControlOutcomeUnknown):
        _invoke(session, "pack.install", {"pack_id": TARGET_PACK})

    receipt = json.loads(
        (user_data / "pack_control" / "defaults.v4.json").read_text(encoding="utf-8")
    )
    assert TARGET_PACK in receipt["installed"]


def test_committed_revocation_with_failed_recapture_is_indeterminate(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    session, _state_path, user_data = captured_session
    _approve_target(session)
    _invoke(session, "pack.enable", {"pack_id": TARGET_PACK})

    def fail_recapture() -> None:
        raise OSError("read-back unavailable")

    monkeypatch.setattr(session, "_recapture", fail_recapture)
    with pytest.raises(PackControlOutcomeUnknown):
        _invoke(session, "approval.revoke", {"pack_id": TARGET_PACK})

    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults" / f"{TARGET_PACK}.json"
    )
    assert json.loads(approval_path.read_text(encoding="utf-8"))["revoked"] is True
    status = _invoke(_capture_control_session(), "pack.status", {"pack_id": TARGET_PACK})
    assert status["approved"] is False
    assert status["enabled"] is False


def test_profile_activation_readback_failure_is_indeterminate(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    session, _state_path, _user_data = captured_session
    monkeypatch.setattr(
        session._profile_changes,
        "activate",
        lambda *_args, **_kwargs: {"state": "active", "activation_id": "activation:test"},
    )

    def fail_recapture() -> None:
        raise OSError("read-back unavailable")

    monkeypatch.setattr(session, "_recapture", fail_recapture)
    with pytest.raises(PackControlOutcomeUnknown):
        session.invoke(
            CONTROL_PRESENTATION_CONTRACT,
            "profile.change.activate",
            {"_session_id": "a" * 64 + "." + "b" * 24 + ".1"},
        )


def test_scheduler_enable_projects_signed_dependency_edges(captured_session) -> None:
    """Enabling the scheduler Pack admits its signed dependency graph.

    The approved Pack is the only receipt-verified closure root.  Its signed
    dependency Packs are admitted through the graph and receive exact caller
    edges in the resolved Profile: the tool Registry and local executor gain
    consumer edges into the Pack's contributed Contracts, while the Pack's
    Functions gain caller edges into the Providers for its required
    Contracts.
    """
    session, _state_path, user_data = captured_session
    pack_id = "rumi_scheduler_tool_adapter_pack"
    _invoke(session, "pack.install", {"pack_id": pack_id})
    candidate = _invoke(session, "approval.candidate", {"pack_id": pack_id})
    _invoke(
        session,
        "approval.approve",
        {"pack_id": pack_id, "candidate_id": candidate["candidate_id"]},
    )
    assert _invoke(session, "pack.enable", {"pack_id": pack_id})["enabled"] is True

    resolved = capture_default_profile().resolved.profile
    enabled_ids = {str(item["pack_id"]) for item in resolved["packs"]}
    assert {"rumi_schedule_store_pack", "rumi_scheduler_runtime_pack"} <= enabled_ids
    edge_keys = {
        (
            str(edge["caller_function_id"]),
            str(edge["target_provider_id"]),
            str(edge["contract_id"]),
            str(edge["operation_id"]),
        )
        for edge in resolved["requested_edges"]
    }
    # Signed consumers reach the contributed operations through exact edges.
    assert (
        "rumi_tool_registry_pack.tool-registry.definition",
        "rumi_scheduler_tool_adapter_pack.tool-definitions.scheduler",
        "tobkiri.resource.tool.definition.contribution.v1",
        "rumi_scheduler_tool_adapter_pack.scheduler-tool-definitions",
    ) in edge_keys
    assert (
        "rumi_tool_local_executor_pack.tool-executor.local",
        "rumi_scheduler_tool_adapter_pack.tool-adapter.scheduler",
        "tobkiri.service.tool.local.operation.v1",
        "rumi_scheduler_tool_adapter_pack.scheduler-tool-operation",
    ) in edge_keys
    # The adapter's Functions may call the Providers for required Contracts.
    for caller in (
        "rumi_scheduler_tool_adapter_pack.tool-adapter.scheduler",
        "rumi_scheduler_tool_adapter_pack.tool-definitions.scheduler",
    ):
        assert (
            caller,
            "rumi_host_authority_bridge_pack.host-authority.authorize",
            "tobkiri.service.host.authorize.v1",
            "rumi_host_authority_bridge_pack.host-authority",
        ) in edge_keys
    # The Shell reads definitions through the registry. This contribution is
    # consumed by that signed dependency, so it grants no direct Shell edge.
    assert (
        "shell.tauri.default",
        "rumi_scheduler_tool_adapter_pack.tool-definitions.scheduler",
        "tobkiri.resource.tool.definition.contribution.v1",
        "rumi_scheduler_tool_adapter_pack.scheduler-tool-definitions",
    ) not in edge_keys

    from core_runtime.authority.v4 import AuthorityStore
    from core_runtime.bootstrap.production_v4 import capture_production_dispatch
    from ecosystem.defaultspack.defaultspack.runtime_composition import (
        defaultspack_activation_snapshot_loader,
    )
    from ecosystem.defaultspack.domain.runtime_surface_v4 import (
        create_runtime_surface_services,
    )
    from tests.conformance_support.packaged_profile import (
        packaged_profile_bundle_root,
    )
    from tobkiri_host.credential_store import host_credential_store_factory

    contribution_contract = "tobkiri.resource.tool.definition.contribution.v1"
    with AuthorityStore(user_data / "authority" / "v4.sqlite3") as store:
        dispatch = capture_production_dispatch(
            capture_default_profile(),
            bundle_root=packaged_profile_bundle_root(),
            ecosystem_root=Path(__file__).resolve().parents[1] / "ecosystem",
            authority_store=store,
            activation_snapshot_loader=defaultspack_activation_snapshot_loader,
            runtime_surface_factory=create_runtime_surface_services,
            credential_store_factory=host_credential_store_factory,
        )
        providers = dispatch.provider_metadata(contribution_contract)
        assert {
            (str(item["provider_instance_id"]), str(item["operation_id"]))
            for item in providers
        } == {
            (
                "tool-definitions.scheduler",
                "rumi_scheduler_tool_adapter_pack.scheduler-tool-definitions",
            )
        }
        from tobkiri_host.wasm_backend import production_wasm_backend

        backend = production_wasm_backend()
        if not backend.status.ready_for_production:
            return
        catalog = dispatch.invoke(
            "tobkiri.resource.tool.definition.v1",
            "rumi_tool_registry_pack.tool-definition-resource",
            {"operation": "list", "_session_id": "scheduler-enable"},
        )
    tool_ids = {str(item["tool_id"]) for item in catalog["definitions"]}
    assert {"scheduler_list", "scheduler_create", "scheduler_get"} <= tool_ids
    assert {
        str(item["provider_instance_id"])
        for item in catalog.get("contributions") or []
    } == {"tool-definitions.scheduler"}


def test_control_operation_reuses_only_its_scoped_capture(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Projection shares its capture and performs one fresh capture on exit."""

    from ecosystem.defaultspack.domain.runtime_v4 import ActivationStore

    session, _state_path, _user_data = captured_session
    original_load = ActivationStore.load_active_snapshot
    loads = 0

    def counted_load(store):
        nonlocal loads
        loads += 1
        return original_load(store)

    monkeypatch.setattr(
        ActivationStore,
        "load_active_snapshot",
        counted_load,
    )

    assert _invoke(session, "catalog.read")["profile_id"] == "defaults"
    assert loads == 2
    assert _invoke(session, "catalog.read")["profile_id"] == "defaults"
    assert loads == 4


def test_unapproved_revoke_does_not_hold_session_lock_during_slow_capture(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A read-only revoke denial leaves the control session available."""

    session, _state_path, _user_data = captured_session
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    current_active = capture_default_profile()
    blocked_thread_id: int | None = None
    capture_lock = threading.Lock()
    capture_started = threading.Event()
    release_capture = threading.Event()

    def delayed_capture(*_args, **_kwargs):
        nonlocal blocked_thread_id
        current_thread_id = threading.get_ident()
        with capture_lock:
            if blocked_thread_id is None:
                blocked_thread_id = current_thread_id
                should_block = True
                capture_started.set()
            else:
                should_block = current_thread_id == blocked_thread_id
        if should_block:
            assert release_capture.wait(timeout=30)
        return current_active

    monkeypatch.setattr(
        profile_capture,
        "capture_active_profile",
        delayed_capture,
    )
    executor = ThreadPoolExecutor(max_workers=2)
    denied = executor.submit(
        _invoke,
        session,
        "approval.revoke",
        {"pack_id": TARGET_PACK},
    )
    try:
        assert capture_started.wait(timeout=10)
        assert session._lock.acquire(blocking=False)
        session._lock.release()
        catalog = executor.submit(_invoke, session, "catalog.read")
        assert catalog.result(timeout=10)["profile_id"] == "defaults"
        assert not release_capture.is_set()
    finally:
        release_capture.set()
        executor.shutdown(wait=True, cancel_futures=True)
    with pytest.raises(PackControlUnapproved):
        denied.result(timeout=10)


def test_slow_catalog_capture_does_not_own_the_control_session_lock(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Freshness I/O occurs before catalog projection takes the session lock."""

    session, _state_path, _user_data = captured_session
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    current_active = capture_default_profile()
    capture_started = threading.Event()
    release_capture = threading.Event()
    capture_calls = 0
    capture_lock = threading.Lock()

    def delayed_capture(*_args, **_kwargs):
        nonlocal capture_calls
        with capture_lock:
            capture_calls += 1
            should_block = capture_calls == 1
        if should_block:
            capture_started.set()
            assert release_capture.wait(timeout=30)
        return current_active

    monkeypatch.setattr(
        profile_capture,
        "capture_active_profile",
        delayed_capture,
    )
    executor = ThreadPoolExecutor(max_workers=2)
    catalog = executor.submit(_invoke, session, "catalog.read")
    try:
        assert capture_started.wait(timeout=10)
        assert session._lock.acquire(blocking=False)
        session._lock.release()
        denied = executor.submit(
            _invoke,
            session,
            "approval.revoke",
            {"pack_id": TARGET_PACK},
        )
        with pytest.raises(PackControlUnapproved):
            denied.result(timeout=10)
        assert not release_capture.is_set()
    finally:
        release_capture.set()
        executor.shutdown(wait=True, cancel_futures=True)
    assert catalog.result(timeout=10)["profile_id"] == "defaults"


def test_enable_does_not_require_unrelated_pack_install_or_approval(
    captured_session,
) -> None:
    """Activation approval is limited to the requested Pack dependency closure."""

    session, _state_path, _user_data = captured_session
    catalog = _invoke(session, "catalog.read")
    unrelated = next(
        item["pack_id"]
        for item in catalog["packs"]
        if item["pack_id"] != TARGET_PACK and not item["required"]
    )
    assert _invoke(session, "pack.status", {"pack_id": unrelated})["installed"] is False
    _approve_target(session)
    assert _invoke(session, "pack.enable", {"pack_id": TARGET_PACK})["enabled"] is True
    restarted = _capture_control_session()
    assert (
        _invoke(restarted, "pack.status", {"pack_id": unrelated})["approved"] is False
    )


def test_committed_baseline_defaultspack_requires_a_live_grant_to_invoke(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Baseline trust does not bypass the live grant required to invoke it."""

    session, _state_path, _user_data = captured_session
    catalog = _invoke(session, "catalog.read")
    defaultspack = _catalog_pack(catalog, "defaultspack")
    assert defaultspack["required"] is True
    assert defaultspack["installed"] is True
    assert defaultspack["approved"] is True
    assert defaultspack["approval_status"] == "approved"
    assert defaultspack["approval_reason"] is None
    assert defaultspack["enabled"] is True
    complete = _catalog_operation(
        defaultspack,
        "conversation.turn.v1",
        "complete",
    )
    assert complete["invokable"] is False

    monkeypatch.setattr(
        pack_control,
        "_active_grant_bindings",
        lambda _state, *, _inspection=None: {("conversation.turn.v1", "complete")},
    )
    with_live_grant = _catalog_pack(
        _invoke(session, "catalog.read"),
        "defaultspack",
    )
    assert with_live_grant["approved"] is True
    assert with_live_grant["enabled"] is True
    assert (
        _catalog_operation(
            with_live_grant,
            "conversation.turn.v1",
            "complete",
        )["invokable"]
        is True
    )


@pytest.mark.parametrize("required_pack", [REQUIRED_PACK, "tobkiri_workflow_pack"])
def test_required_pack_rejects_disable_and_revoke_before_side_effects(
    captured_session, required_pack: str,
) -> None:
    """A bundled Profile Pack cannot be disabled or partially revoked."""

    session, _state_path, user_data = captured_session
    initial = _invoke(session, "pack.status", {"pack_id": required_pack})
    assert initial["required"] is True
    candidate = _invoke(
        session,
        "approval.candidate",
        {"pack_id": required_pack},
    )
    _invoke(
        session,
        "approval.approve",
        {"pack_id": required_pack, "candidate_id": candidate["candidate_id"]},
    )
    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults" / f"{required_pack}.json"
    )
    approval_before = approval_path.read_bytes()
    activation_before = capture_default_profile().activation["activation_id"]

    with pytest.raises(PackControlDenied, match="required Pack cannot be disabled"):
        _invoke(session, "pack.disable", {"pack_id": required_pack})
    with pytest.raises(
        PackControlDenied, match="required Pack approval cannot be revoked"
    ):
        _invoke(session, "approval.revoke", {"pack_id": required_pack})

    assert approval_path.read_bytes() == approval_before
    assert capture_default_profile().activation["activation_id"] == activation_before
    status = _invoke(session, "pack.status", {"pack_id": required_pack})
    assert status["approved"] is True
    assert status["enabled"] is True


def test_approval_is_session_bound_one_shot_and_not_implicit(captured_session) -> None:
    """Forged/replayed approval and automatic enablement fail closed."""
    session, _state_path, _user_data = captured_session
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    candidate = _invoke(session, "approval.candidate", {"pack_id": TARGET_PACK})
    with pytest.raises(PackControlDenied, match="binding"):
        _invoke(
            session,
            "approval.approve",
            {"pack_id": TARGET_PACK, "candidate_id": candidate["candidate_id"]},
            session_id="forged-session",
        )
    status = _invoke(session, "pack.status", {"pack_id": TARGET_PACK})
    assert status["approved"] is False
    assert status["enabled"] is False
    with pytest.raises(PackControlDenied, match="missing|used"):
        _invoke(
            session,
            "approval.approve",
            {"pack_id": TARGET_PACK, "candidate_id": candidate["candidate_id"]},
        )
    with pytest.raises(PackControlDenied, match="not trusted"):
        _invoke(
            session,
            "pack.enable",
            {"pack_id": TARGET_PACK, "approved": True},
        )


def test_never_approved_revoke_is_unapproved_not_unavailable(captured_session) -> None:
    """A normal missing approval leaf is authoritative absence, not an outage."""

    session, _state_path, _user_data = captured_session
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})

    with pytest.raises(PackControlUnapproved, match="approval_required"):
        _invoke(session, "approval.revoke", {"pack_id": TARGET_PACK})


def test_corrupt_approval_revoke_remains_unavailable(captured_session) -> None:
    """Unreadable approval state must not be normalized into unapproved."""

    session, _state_path, user_data = captured_session
    _approve_target(session)
    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults" / f"{TARGET_PACK}.json"
    )
    approval_path.write_text("{not-json", encoding="utf-8")

    with pytest.raises(PackControlUnavailable, match="approval_unreadable"):
        _invoke(session, "approval.revoke", {"pack_id": TARGET_PACK})


def test_approval_capture_requires_the_same_receipt_after_integrity_check(
    captured_session, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Deny changing the receipt between verification and publication."""
    session, _state_path, user_data = captured_session
    _approve_target(session)
    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults" / f"{TARGET_PACK}.json"
    )
    approved = approval_path.read_bytes()
    expected = json.loads(approved)
    assert pack_control.capture_valid_pack_approval(TARGET_PACK) == expected
    snapshot = pack_control._pack_snapshot

    def rewrite_receipt(pack_id: str, root: Path) -> str:
        digest = snapshot(pack_id, root)
        if pack_id == TARGET_PACK:
            approval_path.write_bytes(approved + b"\n")
        return digest

    monkeypatch.setattr(pack_control, "_pack_snapshot", rewrite_receipt)
    with pytest.raises(PackControlConflict, match="approval changed during read"):
        pack_control.capture_valid_pack_approval(TARGET_PACK)


def test_revoke_persists_audit_and_rejects_revision_replay_after_restart(
    captured_session,
) -> None:
    """Disable and explicit revoke are distinct, durable ceremonies."""

    session, _state_path, user_data = captured_session
    _approve_target(session)
    assert _invoke(session, "pack.enable", {"pack_id": TARGET_PACK})["enabled"]

    restarted = _capture_control_session()
    assert _invoke(restarted, "pack.status", {"pack_id": TARGET_PACK})["enabled"]
    assert not _invoke(restarted, "pack.disable", {"pack_id": TARGET_PACK})["enabled"]
    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults" / f"{TARGET_PACK}.json"
    )
    approved_payload = approval_path.read_bytes()
    revoked = _invoke(restarted, "approval.revoke", {"pack_id": TARGET_PACK})
    assert revoked["approved"] is False
    assert revoked["enabled"] is False
    assert revoked["approval_status"] == "revoked"

    after_restart = _capture_control_session()
    status = _invoke(after_restart, "pack.status", {"pack_id": TARGET_PACK})
    assert status["approved"] is False
    assert status["enabled"] is False
    assert status["approval_reason"] == "approval_revoked"
    with pytest.raises(PackControlDenied, match="approval_revoked"):
        _invoke(after_restart, "approval.revoke", {"pack_id": TARGET_PACK})

    approval_path.write_bytes(approved_payload)
    replayed = _capture_control_session()
    assert (
        _invoke(replayed, "pack.status", {"pack_id": TARGET_PACK})["approval_reason"]
        == "approval_revoked"
    )
    with pytest.raises(PackControlDenied, match="approval_revoked"):
        _invoke(replayed, "pack.enable", {"pack_id": TARGET_PACK})

    replacement = _invoke(
        replayed,
        "approval.candidate",
        {"pack_id": TARGET_PACK},
    )
    _invoke(
        replayed,
        "approval.approve",
        {
            "pack_id": TARGET_PACK,
            "candidate_id": replacement["candidate_id"],
        },
    )
    replacement_payload = json.loads(approval_path.read_text(encoding="utf-8"))
    assert replacement_payload["approval_revision"] != revoked["approval_revision"]
    assert _invoke(replayed, "pack.status", {"pack_id": TARGET_PACK})["approved"]

    with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
        event = next(
            item
            for item in reversed(authority.audit_events())
            if item["event_type"] == "pack_approval_revoked"
        )
    assert event["event_state"] == "committed"
    assert event["payload"]["pack_id"] == TARGET_PACK
    assert event["payload"]["approval_revision"] == revoked["approval_revision"]


def test_revoke_audit_failure_rolls_back_and_leaves_approval_usable(
    captured_session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An unavailable authoritative audit leaves no partial revocation."""

    session, _state_path, user_data = captured_session
    _approve_target(session)
    assert _invoke(session, "pack.enable", {"pack_id": TARGET_PACK})["enabled"]
    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults" / f"{TARGET_PACK}.json"
    )
    approval_before = approval_path.read_bytes()
    original_append = AuthorityStore._append_audit

    def fail_revoke_audit(self, connection, **kwargs):
        if kwargs.get("event_type") == "pack_approval_revoked":
            raise AuditUnavailable("injected audit failure")
        return original_append(self, connection, **kwargs)

    monkeypatch.setattr(AuthorityStore, "_append_audit", fail_revoke_audit)
    with pytest.raises(PackControlDenied, match="not committed"):
        _invoke(session, "approval.revoke", {"pack_id": TARGET_PACK})
    assert approval_path.read_bytes() == approval_before
    with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
        assert not authority.is_revoked(
            "approval",
            json.loads(approval_before)["approval_revision"],
        )
    status = _invoke(session, "pack.status", {"pack_id": TARGET_PACK})
    assert status["approved"] is True
    assert status["enabled"] is True


@pytest.mark.parametrize("pack_id", ["unknown-pack", "../defaultspack", "a/b"])
def test_unknown_and_traversal_pack_ids_fail_closed(
    captured_session, pack_id: str
) -> None:
    """Only an exact canonical catalog identity may cross the boundary."""
    session, _state_path, _user_data = captured_session
    with pytest.raises(PackControlDenied, match="canonical"):
        _invoke(session, "pack.install", {"pack_id": pack_id})


def test_cross_workspace_stale_profile_and_tampered_install_fail_closed(
    captured_session,
) -> None:
    """Workspace, Profile revision, and installed artifact binding are exact."""
    session, state_path, user_data = captured_session
    with pytest.raises(PackControlDenied, match="workspace_id"):
        _invoke(
            session,
            "catalog.read",
            {"workspace_id": "workspace-b"},
        )
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    control_path = user_data / "pack_control" / "defaults.v4.json"
    control = json.loads(control_path.read_text(encoding="utf-8"))
    artifact_digest = control["installed"][TARGET_PACK]["artifact_digest"]
    control["installed"][TARGET_PACK]["artifact_digest"] = "sha256:" + "0" * 64
    control_path.write_text(json.dumps(control), encoding="utf-8")
    with pytest.raises(PackControlDenied, match="tampered"):
        _invoke(session, "pack.status", {"pack_id": TARGET_PACK})
    control["installed"][TARGET_PACK]["artifact_digest"] = artifact_digest
    control_path.write_text(json.dumps(control), encoding="utf-8")

    state = json.loads(state_path.read_text(encoding="utf-8"))
    state["envelope_digest"] = "sha256:" + "0" * 64
    state_path.write_text(json.dumps(state), encoding="utf-8")
    with pytest.raises(PackControlDenied, match="missing|invalid"):
        _invoke(session, "catalog.read")
    with pytest.raises(PackControlDenied, match="missing|invalid"):
        _invoke(session, "profile.reload")


def test_tampered_approval_and_symlinked_pack_fail_closed(
    captured_session, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Approval signatures and Pack filesystem boundaries are authoritative."""
    session, _state_path, user_data = captured_session
    _approve_target(session)
    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults" / f"{TARGET_PACK}.json"
    )
    approval = json.loads(approval_path.read_text(encoding="utf-8"))
    approval["workspace_id"] = "forged-workspace"
    approval_path.write_text(json.dumps(approval), encoding="utf-8")
    with pytest.raises(PackControlDenied, match="signature"):
        _invoke(session, "pack.enable", {"pack_id": TARGET_PACK})

    actual = tmp_path / "actual-pack"
    actual.mkdir()
    (actual / "artifact.txt").write_text("artifact", encoding="utf-8")
    redirected = tmp_path / "redirected-pack"
    redirected.symlink_to(actual, target_is_directory=True)
    monkeypatch.setattr(
        pack_control,
        "resolve_pack_root",
        lambda _pack_id: redirected,
    )
    with pytest.raises(PackControlDenied, match="symlinked"):
        _invoke(session, "pack.install", {"pack_id": TARGET_PACK})


def test_missing_profile_and_symlinked_state_fail_closed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """No session is reconstructed from missing or redirected Profile state."""
    user_data = tmp_path / "missing"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    capture_default_profile(confirmation=prepare_default_profile_confirmation())
    _capture_control_session()
    pointer = user_data / "workspaces" / "defaults" / "activation" / "active.json"
    pointer.unlink()
    outside = tmp_path / "outside.json"
    outside.write_text("{}", encoding="utf-8")
    pointer.symlink_to(outside)
    with pytest.raises(PackControlDenied, match="missing"):
        _capture_control_session()


def test_profile_identity_traversal_fails_before_control_state_access(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Profile persistence cannot escape the Authority-owned control root."""
    user_data = tmp_path / "user-data"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    capture_default_profile(confirmation=prepare_default_profile_confirmation())
    session = _capture_control_session()
    with pytest.raises(PackControlDenied, match="profile_id"):
        _invoke(session, "catalog.read", {"profile_id": "../escaped"})


def test_generic_dispatch_is_retired_without_client_selected_execution(
    captured_session,
) -> None:
    """The generic endpoint never trusts client-selected Broker identities."""
    session, state_path, _user_data = captured_session
    active = profile_capture.capture_active_profile()

    class AuthenticatedDispatch:
        """Expose the active capture fields required by panel authentication."""

        profile_id = str(active.resolved.profile["profile_id"])
        profile_revision = str(active.resolved.plan["profile_revision"])
        activation_id = str(active.activation["activation_id"])
        plan_digest = str(active.resolved.plan["plan_digest"])
        security_epoch = int(active.activation["security_epoch"])

        @staticmethod
        def assert_current() -> None:
            profile_capture.capture_active_profile()

    auth = PanelAuthManager(bootstrap_secret="desktop-bootstrap")
    server = PackAPIServer(
        host="127.0.0.1",
        port=0,
        panel_auth_manager=auth,
        dispatch_session=AuthenticatedDispatch(),
    )
    server.start()
    assert server.server is not None
    port = int(server.server.server_address[1])
    origin = f"http://127.0.0.1:{port}"
    opener = urllib.request.build_opener(
        urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar())
    )

    def post(path: str, body: dict, headers: dict | None = None) -> dict:
        request = urllib.request.Request(
            origin + path,
            data=json.dumps(body).encode("utf-8"),
            headers={
                "Content-Type": "application/json",
                "Origin": origin,
                **(headers or {}),
            },
            method="POST",
        )
        with opener.open(request, timeout=5) as response:
            return json.loads(response.read().decode("utf-8"))

    def assert_post_denied(
        path: str,
        body: dict,
        expected_status: int,
        headers: dict | None = None,
    ) -> None:
        with pytest.raises(urllib.error.HTTPError) as denied:
            post(path, body, headers)
        assert denied.value.code == expected_status
        payload = json.loads(denied.value.read().decode("utf-8"))
        assert payload["data"] == {
            "api_version": "io.tobkiri.pack-api.v4",
            "retired_route": "/api/v4/dispatch",
            "state": "legacy_api_retired",
            "write_set": [],
        }

    try:
        bootstrap = post(
            "/api/panel/auth/bootstrap",
            {},
            {"X-Rumi-Desktop-Bootstrap": "desktop-bootstrap"},
        )
        exchange = post(
            "/api/panel/auth/exchange",
            {"code": bootstrap["data"]["code"]},
        )
        csrf = exchange["data"]["csrf_token"]
        dispatch_body = {
            "contract_id": PACK_CONTROL_CONTRACT,
            "operation_id": "catalog.read",
            "payload": {},
        }
        before = state_path.read_bytes()
        assert_post_denied(
            "/api/v4/dispatch", dispatch_body, 410, {"X-Rumi-CSRF": csrf}
        )
        assert_post_denied(
            "/api/v4/dispatch",
            dispatch_body,
            410,
            {
                "Authorization": "Bearer formerly-valid-internal-token",
                "X-Rumi-CSRF": csrf,
            },
        )
        assert_post_denied(
            "/api/v4/dispatch",
            {
                "contract_id": "attacker.selected.contract",
                "operation_id": "attacker.selected.operation",
                "payload": {"pack_id": TARGET_PACK},
            },
            410,
            {"X-Rumi-CSRF": csrf},
        )
        assert state_path.read_bytes() == before
    finally:
        server.stop()


def test_pack_control_state_hardlink_fails_closed(captured_session) -> None:
    session, _state_path, user_data = captured_session
    state = user_data / "pack_control" / "defaults.v4.json"
    state.parent.mkdir(parents=True, exist_ok=True)
    outside = user_data / "outside-state"
    outside.write_text(
        '{"version":"io.tobkiri.pack-control-state.v4","profile_id":"defaults","installed":{}}\n',
        encoding="utf-8",
    )
    os.link(outside, state)

    with pytest.raises(PackControlDenied, match="state is unreadable"):
        _invoke(session, "catalog.read")


def test_pack_approval_hardlink_fails_closed(captured_session) -> None:
    session, _state_path, user_data = captured_session
    _approve_target(session)
    approval = (
        user_data / "pack_control" / "approvals" / "defaults" / f"{TARGET_PACK}.json"
    )
    outside = user_data / "outside-approval"
    shutil.copyfile(approval, outside)
    approval.unlink()
    os.link(outside, approval)

    status = _invoke(session, "pack.status", {"pack_id": TARGET_PACK})
    assert status["approved"] is False
    assert status["approval_reason"] == "approval_unreadable"


def test_pack_control_root_replacement_fails_closed(captured_session) -> None:
    session, _state_path, user_data = captured_session
    _invoke(session, "catalog.read")
    # Catalog inspection is read-only. Create and pin the real state root
    # through an ordinary mutation before attempting its replacement.
    _invoke(session, "pack.install", {"pack_id": TARGET_PACK})
    root = user_data / "pack_control"
    displaced = user_data / "pack-control-displaced"
    root.rename(displaced)
    root.mkdir()

    with pytest.raises(PackControlDenied, match="state is unreadable"):
        _invoke(session, "catalog.read")


def test_pack_approval_root_replacement_fails_closed(captured_session) -> None:
    session, _state_path, user_data = captured_session
    _approve_target(session)
    root = user_data / "pack_control" / "approvals" / "defaults"
    displaced = user_data / "approval-displaced"
    root.rename(displaced)
    root.mkdir()

    status = _invoke(session, "pack.status", {"pack_id": TARGET_PACK})
    assert status["approved"] is False
    assert status["approval_reason"] == "approval_unreadable"
