"""Real registry CAS for finite credential-free policy configuration."""

from __future__ import annotations

import errno
import json
import os
from copy import deepcopy
from pathlib import Path

import pytest

from ecosystem.rumi_provider_registry_pack.runtime.model_access import (
    VERSION,
    compile_connection_parameters,
)
from ecosystem.rumi_provider_registry_pack.runtime.model_access_configuration import (
    execute_model_access,
    prepare_model_access,
)
from ecosystem.rumi_provider_registry_pack.runtime.provider_filters import (
    CAPABILITY_REVISION,
)
from core_runtime.runtime_locks import NamedLock
from ecosystem.rumi_provider_registry_pack.runtime import registry as registry_module
from ecosystem.rumi_provider_registry_pack.runtime.registry import (
    ProviderRegistry,
    ProviderRegistryConflict,
)
from tobkiri_protocol.canonical import canonical_digest, canonical_json


@pytest.fixture
def registry(tmp_path: Path) -> ProviderRegistry:
    """Create a synthetic official connection with an opaque fake credential."""
    owner = ProviderRegistry("defaults", user_data_root=tmp_path)
    owner.save(
        {
            "provider_instance_id": "connection/work",
            "adapter_id": "openai-compatible",
            "display_name": "Work",
            "endpoint": "https://openrouter.ai/api/v1",
            "credential_handle": "credential:synthetic-private-marker",
            "metadata": {"catalog_provider_id": "openrouter"},
        },
        expected_revision=0,
    )
    return owner


def request(policy: dict | None = None) -> dict:
    """Return an exact public request without credential material."""
    return {
        "profile_id": "defaults",
        "provider_instance_id": "connection/work",
        "expected_revision": 1,
        "model_access": policy
        or {
            "version": VERSION,
            "mode": "explicit",
            "model_ids": [],
        },
    }


@pytest.mark.parametrize(
    "mode,ids", [("all", []), ("explicit", []), ("explicit", ["vendor/model", "vendor/model"])]
)
def test_save_preserves_credentials_and_public_result(
    registry: ProviderRegistry,
    mode: str,
    ids: list[str],
) -> None:
    """Policy writes preserve all original connection fields and redact results."""
    original = registry.snapshot()["providers"][0]
    value = request({"version": VERSION, "mode": mode, "model_ids": ids})
    before = registry.path.read_bytes()
    plan = prepare_model_access(registry, value)
    assert registry.path.read_bytes() == before
    result = execute_model_access(registry, {"request": value, "plan": plan})
    saved = registry.snapshot()["providers"][0]
    for field in ("credential_handle", "endpoint", "adapter_id", "metadata"):
        assert saved[field] == original[field]
    assert result["registry_revision"] == 2
    assert result["model_access"]["mode"] == mode
    assert result["model_access"]["model_ids"] == sorted(set(ids))
    for public in (plan, result):
        encoded = json.dumps(public)
        assert "synthetic-private-marker" not in encoded
        assert "endpoint" not in public and "credential_handle" not in public


@pytest.mark.parametrize(
    "extra",
    [
        {"approved": True},
        {"credential_handle": "x"},
        {"native_capability_revision": CAPABILITY_REVISION},
    ],
)
def test_untrusted_fields_cannot_enter_plan(registry: ProviderRegistry, extra: dict) -> None:
    """Public flags cannot attest approval, capability, or replace a credential."""
    with pytest.raises(ValueError):
        prepare_model_access(registry, {**request(), **extra})
    assert registry.snapshot()["revision"] == 1


@pytest.mark.parametrize("changes", [{"profile_id": "foreign"}, {"expected_revision": True}])
def test_scope_and_boolean_revision_rejected(registry: ProviderRegistry, changes: dict) -> None:
    """The captured profile and integer CAS are mandatory."""
    with pytest.raises(ValueError):
        prepare_model_access(registry, {**request(), **changes})


def test_stale_and_deleted_connection_do_not_execute(registry: ProviderRegistry) -> None:
    """An approval cannot modify a removed or subsequently changed connection."""
    value = request()
    plan = prepare_model_access(registry, value)
    registry.delete("connection/work", expected_revision=1)
    with pytest.raises(ProviderRegistryConflict):
        execute_model_access(registry, {"request": value, "plan": plan})
    with pytest.raises(KeyError):
        prepare_model_access(registry, {**value, "expected_revision": 2})


def test_plan_tampering_and_unknown_policy_fail_closed(registry: ProviderRegistry) -> None:
    """Changed frozen plans and future policy schemas never write."""
    value = request()
    plan = prepare_model_access(registry, value)
    with pytest.raises(PermissionError):
        execute_model_access(registry, {"request": value, "plan": {**plan, "extra": True}})
    with pytest.raises(ValueError):
        prepare_model_access(registry, request({"version": "future", "mode": "all"}))
    assert registry.snapshot()["revision"] == 1


def test_native_capability_rechecked_on_execute(registry: ProviderRegistry) -> None:
    """Host capability evidence must remain available when approval executes."""
    value = request(
        {
            "version": VERSION,
            "mode": "all",
            "model_ids": [],
            "native_filters": {"revision": CAPABILITY_REVISION},
        }
    )
    with pytest.raises(PermissionError):
        prepare_model_access(registry, value)
    plan = prepare_model_access(registry, value, native_capability_revision=CAPABILITY_REVISION)
    with pytest.raises(PermissionError):
        execute_model_access(registry, {"request": value, "plan": plan})
    result = execute_model_access(
        registry, {"request": value, "plan": plan}, native_capability_revision=CAPABILITY_REVISION
    )
    assert result["native_capability"] == CAPABILITY_REVISION


def test_exact_decimal_price_prepare_execute_and_reload(
    registry: ProviderRegistry,
    tmp_path: Path,
) -> None:
    """Approved exact prices persist canonically and compile at transport only."""
    value = request({
        "version": VERSION,
        "mode": "explicit",
        "model_ids": ["vendor/model"],
        "native_filters": {
            "revision": CAPABILITY_REVISION,
            "routing": {"max_price": {"prompt": "1", "completion": "2.700000"}},
        },
    })
    original = deepcopy(value)
    before = registry.path.read_bytes()
    plan = prepare_model_access(
        registry, value, native_capability_revision=CAPABILITY_REVISION,
    )
    assert value == original
    assert registry.path.read_bytes() == before
    assert plan["request_digest"] == canonical_digest(value)
    assert plan["plan_digest"] == canonical_digest({
        key: item for key, item in plan.items() if key != "plan_digest"
    })
    prices = plan["model_access"]["native_filters"]["routing"]["max_price"]
    assert prices == {"prompt": "1", "completion": "2.7"}
    canonical_json({"request": value, "plan": plan})
    changed = deepcopy(plan)
    changed["model_access"]["native_filters"]["routing"]["max_price"][
        "completion"
    ] = "2.8"
    with pytest.raises(PermissionError, match="changed after preparation"):
        execute_model_access(
            registry, {"request": value, "plan": changed},
            native_capability_revision=CAPABILITY_REVISION,
        )
    assert registry.path.read_bytes() == before
    result = execute_model_access(
        registry, {"request": value, "plan": plan},
        native_capability_revision=CAPABILITY_REVISION,
    )
    reloaded = ProviderRegistry("defaults", user_data_root=tmp_path)
    saved = reloaded.snapshot()["providers"][0]
    assert result["model_access"] == saved["model_access"]
    assert saved["model_access"]["native_filters"]["routing"]["max_price"] == prices
    assert saved["credential_handle"] == "credential:synthetic-private-marker"
    assert compile_connection_parameters(saved, "vendor/model", {}) == {
        "provider": {
            "max_price": {"prompt": 1, "completion": 2.7},
            "allow_fallbacks": False,
        },
    }


def test_all_policy_retains_confirmed_native_capability(
    registry: ProviderRegistry,
) -> None:
    """Saving all models keeps native editing available without saved filters."""
    value = request({"version": VERSION, "mode": "all", "model_ids": []})
    plan = prepare_model_access(
        registry,
        value,
        native_capability_revision=CAPABILITY_REVISION,
    )
    assert plan["native_capability_revision"] == CAPABILITY_REVISION
    with pytest.raises(PermissionError):
        execute_model_access(registry, {"request": value, "plan": plan})
    result = execute_model_access(
        registry,
        {"request": value, "plan": plan},
        native_capability_revision=CAPABILITY_REVISION,
    )
    assert result["native_capability"] == CAPABILITY_REVISION
    assert "native_filters" not in result["model_access"]


def test_server_capability_does_not_attest_foreign_endpoint(
    registry: ProviderRegistry,
) -> None:
    """A matching server revision cannot enable native UI on an arbitrary host."""
    connection = registry.snapshot()["providers"][0]
    registry.save(
        {**connection, "endpoint": "https://provider.invalid/v1"},
        expected_revision=1,
    )
    value = {
        **request({"version": VERSION, "mode": "all", "model_ids": []}),
        "expected_revision": 2,
    }
    plan = prepare_model_access(
        registry,
        value,
        native_capability_revision=CAPABILITY_REVISION,
    )
    result = execute_model_access(
        registry,
        {"request": value, "plan": plan},
        native_capability_revision=CAPABILITY_REVISION,
    )
    assert plan["native_capability_revision"] is None
    assert result["native_capability"] is None


def test_revision_race_is_caught_by_registry_cas(
    registry: ProviderRegistry,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A change between execute validation and write cannot overwrite state."""
    value = request()
    plan = prepare_model_access(registry, value)
    original = registry.set_model_access

    def raced(identifier: str, policy: dict, *, expected_revision: int) -> dict:
        original(
            identifier,
            {"version": VERSION, "mode": "all", "model_ids": []},
            expected_revision=expected_revision,
        )
        return original(identifier, policy, expected_revision=expected_revision)

    monkeypatch.setattr(registry, "set_model_access", raced)
    with pytest.raises(ProviderRegistryConflict):
        execute_model_access(registry, {"request": value, "plan": plan})
    assert registry.snapshot()["providers"][0]["model_access"]["mode"] == "all"


@pytest.mark.parametrize(
    "replacement_completed", [False, True],
    ids=["eio-before-replace", "eio-after-replace"],
)
def test_original_replace_error_propagates_under_real_model_access_lock(
    registry: ProviderRegistry,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    replacement_completed: bool,
) -> None:
    """A reported EIO remains an error even when replacement already happened."""
    value = request()
    plan = prepare_model_access(registry, value)
    payload = {"request": value, "plan": plan}
    before = registry.path.read_bytes()
    before_document = json.loads(before)
    lock_path = registry.lock_root / "provider-registry.lock"
    locks: list[NamedLock] = []
    attempts: list[tuple[Path, Path, bytes]] = []
    original_replace = Path.replace
    reported_error = OSError(errno.EIO, "synthetic original replacement failure")

    def recorded_lock(root: Path, name: str) -> NamedLock:
        assert root == registry.lock_root
        assert name == "provider-registry"
        lock = NamedLock(root, name)
        locks.append(lock)
        return lock

    def replace(source: Path, target: str | Path) -> Path:
        destination = Path(target)
        if destination != registry.path:
            return original_replace(source, target)
        assert len(locks) == 1
        lock = locks[0]._lock
        assert lock.path == lock_path
        assert lock._held == 1
        assert lock_path.is_file()
        info = lock.read_info()
        assert info is not None
        assert info["pid"] == os.getpid()
        assert info["owner"] == lock.owner
        assert source.parent == registry.path.parent
        assert source.suffix == ".tmp"
        assert source.stat().st_mode & 0o777 == 0o600
        assert registry.path.parent.stat().st_mode & 0o777 == 0o700
        staged = source.read_bytes()
        attempts.append((source, destination, staged))
        assert registry.path.read_bytes() == before
        if replacement_completed:
            original_replace(source, target)
            assert registry.path.read_bytes() == staged
        raise reported_error

    monkeypatch.setattr(registry_module, "NamedLock", recorded_lock)
    monkeypatch.setattr(Path, "replace", replace)
    with pytest.raises(OSError) as caught:
        execute_model_access(registry, payload)
    assert type(caught.value) is OSError
    assert caught.value is reported_error
    assert caught.value.errno == errno.EIO
    assert len(attempts) == 1
    assert len(locks) == 1
    assert locks[0]._lock._held == 0
    assert locks[0]._lock._holding_thread is None
    assert not lock_path.exists()
    assert locks[0]._lock.read_info() is None

    temporary, destination, staged = attempts[0]
    assert destination == registry.path
    assert staged != before
    staged_document = json.loads(staged)
    staged_record = staged_document["providers"]["connection/work"]
    assert staged_document["revision"] == 2
    assert staged_record["record_revision"] == 2
    assert staged_record["model_access"] == plan["model_access"]
    for field in ("credential_handle", "endpoint", "adapter_id", "metadata"):
        assert staged_record[field] == (
            before_document["providers"]["connection/work"][field]
        )
    after = registry.path.read_bytes()
    assert after == (staged if replacement_completed else before)
    assert json.loads(after)["revision"] == (2 if replacement_completed else 1)
    reloaded = ProviderRegistry(registry.profile_id, user_data_root=tmp_path)
    assert reloaded.snapshot()["revision"] == (2 if replacement_completed else 1)
    if replacement_completed:
        assert not temporary.exists()
        assert reloaded.snapshot()["providers"][0]["model_access"] == plan["model_access"]
    else:
        # The original writer leaves its staged temporary file on replace error.
        assert temporary.read_bytes() == staged
        assert "model_access" not in reloaded.snapshot()["providers"][0]
