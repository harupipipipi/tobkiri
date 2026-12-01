"""Typed Launcher runtime-surface tests over canonical Protocol v4 records."""

from __future__ import annotations

from dataclasses import replace
from concurrent.futures import ThreadPoolExecutor
import json
import multiprocessing
from pathlib import Path
import shutil
from types import SimpleNamespace
import threading
import time

import pytest
from jsonschema import Draft202012Validator

from core_runtime.bootstrap.profile_capture import (
    capture_default_profile,
    host_profile_catalog,
    prepare_default_profile_confirmation,
    runtime_user_data_root,
)
from core_runtime.authority.v4 import AuthorityStore
from core_runtime.packvm_lifecycle_v4 import PackVMLifecycleV4
from ecosystem.defaultspack.backend.sandbox.isolation.macos_vz_provisioner import (
    MacOSVZProvisioner,
)
from ecosystem.defaultspack.domain.runtime_surface_v4 import (
    RUNTIME_SURFACE_API_VERSION,
    RuntimeSurfaceErrorCode,
    RuntimeProfileChangeService,
    RuntimeSurfaceError,
    RuntimeSurfaceService,
)
import ecosystem.defaultspack.domain.runtime_surface_v4 as runtime_surface
from ecosystem.defaultspack.domain.runtime_v4 import BundledCatalog
from ecosystem.defaultspack.domain.runtime_v4 import ProfileResolutionDenied
from ecosystem.defaultspack.domain.runtime_v4 import ResolvedDefaultProfile
from tobkiri_protocol.canonical import canonical_digest


RUNTIME_ROOT = Path(__file__).resolve().parents[1]
BUNDLE_ROOT = RUNTIME_ROOT / "ecosystem" / "defaultspack" / "v4"
FLOW_UI_FIXTURE = (
    RUNTIME_ROOT
    / "tests"
    / "fixtures"
    / "runtime_surface_v4"
    / "operations_flow_ui.ready.v1.json"
)
FLOW_UI_CALLER_ID = "rumi_model_registry_pack.model-registry.manage"


def _approve_profile_process(
    candidate_id: str,
    candidate_digest: str,
    session_id: str,
    results: multiprocessing.queues.Queue,
    bundle_root: str | None = None,
) -> None:
    try:
        from ecosystem.defaultspack.defaultspack.profile_runtime_composition import (
            install_defaultspack_profile_runtime,
        )

        install_defaultspack_profile_runtime()
        service = RuntimeProfileChangeService(
            bundle_root=Path(bundle_root) if bundle_root is not None else None,
            surface_service=(
                RuntimeSurfaceService(
                    catalog_loader=lambda: host_profile_catalog(
                        bundle_root=Path(bundle_root)
                    )
                )
                if bundle_root is not None
                else None
            ),
        )
        approved = service.approve(
            {
                "candidate_id": candidate_id,
                "candidate_digest": candidate_digest,
            },
            session_id=session_id,
        )
        results.put(
            (
                "approved",
                approved["approval_id"],
                approved["approval_digest"],
            )
        )
    except Exception as error:  # pragma: no cover - reported to parent assertion
        results.put(("error", type(error).__name__, str(error)))


def _bundle_root() -> Path:
    from tests.conformance_support.packaged_profile import packaged_profile_bundle_root

    return packaged_profile_bundle_root()


@pytest.fixture
def active_runtime(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(tmp_path / "user-data"))
    return capture_default_profile(confirmation=prepare_default_profile_confirmation())


def _service(active_runtime, **kwargs) -> RuntimeSurfaceService:
    return RuntimeSurfaceService(
        snapshot_loader=lambda: active_runtime,
        catalog_loader=lambda: BundledCatalog.load(_bundle_root()),
        **kwargs,
    )


def _control_output_schema() -> dict[str, object]:
    catalog = json.loads(
        (RUNTIME_ROOT / "ecosystem" / "tobkiri_host_pack_control" / "contracts.v4.json").read_text(
            encoding="utf-8"
        )
    )
    contract = next(
        item
        for item in catalog["contracts"]
        if item["contract_id"] == "tobkiri.host.control-presentation.v4"
    )
    digest = contract["operations"][0]["output_schema_digest"]
    return contract["schema_catalog"][digest]


def _capability_snapshot(active_runtime, operations) -> dict[str, object]:
    targets = [
        {
            "contribution_id": f"pack.{row['owner_pack_id']}.{row['operation_id']}",
            "contract_id": row["contract_id"],
            "operation_id": row["operation_id"],
            "provider_id": row["target_provider_id"],
            "function_id": row["function_id"],
            "artifact_digest": row["artifact_digest"],
            "owner_pack_id": row["owner_pack_id"],
            "read_only": False,
        }
        for row in operations
    ]
    digest_targets = [
        {key: target[key] for key in target if key != "owner_pack_id"} for target in targets
    ]
    profile_id = str(active_runtime.resolved.profile["profile_id"])
    profile_revision = str(active_runtime.resolved.plan["profile_revision"])
    activation_id = str(active_runtime.activation["activation_id"])
    plan_digest = str(active_runtime.resolved.plan["plan_digest"])
    application_digest = "sha256:" + "b" * 64
    return {
        "profile_id": profile_id,
        "profile_revision": profile_revision,
        "activation_id": activation_id,
        "plan_digest": plan_digest,
        "application_artifact_digest": application_digest,
        "catalog_hash": canonical_digest(
            {
                "profile_id": profile_id,
                "profile_revision": profile_revision,
                "activation_id": activation_id,
                "plan_digest": plan_digest,
                "application_artifact_digest": application_digest,
                "contributions": digest_targets,
            }
        ),
        "targets": targets,
    }


def _project_fixture_shape(value: object, template: object) -> object:
    if isinstance(template, dict):
        assert isinstance(value, dict)
        return {
            key: _project_fixture_shape(value[key], child)
            for key, child in template.items()
        }
    if isinstance(template, list):
        assert isinstance(value, list) and len(value) == len(template)
        return [
            _project_fixture_shape(child, expected)
            for child, expected in zip(value, template, strict=True)
        ]
    return value


def _normalize_flow_ui_envelope(
    envelope: dict[str, object],
    fixture: dict[str, object],
) -> tuple[
    dict[str, object],
    dict[str, object],
    dict[str, object],
    dict[str, object],
]:
    data = envelope["data"]
    assert isinstance(data, dict)
    flow = next(
        item for item in data["flows"]
        if item["flow_id"] == FLOW_UI_CALLER_ID
    )
    assert len(flow["edges"]) == 1
    edge = flow["edges"][0]
    identity_keys = (
        "caller_function_id",
        "target_provider_id",
        "contract_id",
        "operation_id",
    )
    operation = next(
        item for item in data["operations"]
        if all(item[key] == edge[key] for key in identity_keys)
    )
    pack = next(
        item for item in data["packs"]
        if item["pack_id"] == operation["owner_pack_id"]
    )
    operation_key = f"{operation['contract_id']}::{operation['operation_id']}"
    selected = {
        **envelope,
        "data": {
            "packs": [{**pack, "invokable_operations": [operation_key]}],
            "operations": [operation],
            "flows": [flow],
        },
    }
    normalized = _project_fixture_shape(selected, fixture)
    assert isinstance(normalized, dict)
    for key in ("profile_revision", "plan_digest", "catalog_revision", "records"):
        normalized[key] = fixture[key]
    normalized_pack = normalized["data"]["packs"][0]
    fixture_pack = fixture["data"]["packs"][0]
    for key in ("artifact_digest", "artifact_ref"):
        normalized_pack[key] = fixture_pack[key]
    normalized_operation = normalized["data"]["operations"][0]
    fixture_operation = fixture["data"]["operations"][0]
    volatile_keys = (
        "artifact_digest", "invocation_catalog_hash", "catalog_digest",
        "activation_id", "function_principal_id", "authority_reference",
        # This ID includes the complete source-bound Function principal.
        # Its real binding is checked before comparing the presentation fixture.
        "contribution_id",
    )
    for key in volatile_keys:
        normalized_operation[key] = fixture_operation[key]
    return normalized, operation, pack, edge


def test_capability_invocation_hash_binds_the_application_map() -> None:
    active = SimpleNamespace(
        resolved=SimpleNamespace(profile={"profile_id": "test"},
                                 plan={"profile_revision": "revision", "plan_digest": "plan"}),
        activation={"activation_id": "activation"},
    )
    operation = {"owner_pack_id": "example", "contract_id": "example.read.v1",
                 "operation_id": "read", "target_provider_id": "example.reader",
                 "function_id": "example.reader", "artifact_digest": "sha256:" + "a" * 64}
    snapshot = _capability_snapshot(active, [operation])
    resolve = runtime_surface._capability_invocation_target
    assert resolve(snapshot, active=active, operation=operation) == snapshot["targets"][0]
    for changed in (None, "sha256:" + "c" * 64):
        assert resolve({**snapshot, "application_artifact_digest": changed},
                       active=active, operation=operation) is None
    for changed in (
        {"read_only": True},
        {"read_only": "false"},
        {"input_schema_digest": "sha256:" + "d" * 64},
    ):
        tampered = {
            **snapshot,
            "targets": [{**snapshot["targets"][0], **changed}],
        }
        assert resolve(tampered, active=active, operation=operation) is None


@pytest.mark.parametrize("surface", ["profile", "operations"])
def test_projection_reuses_host_catalog_only_within_one_read(
    active_runtime, monkeypatch, surface,
) -> None:
    catalog = runtime_surface._captured_lifecycle_projection()
    calls = []

    def reader():
        calls.append(True)
        return _capability_snapshot(active_runtime, []), catalog

    def reject_duplicate(*args, **kwargs):
        pytest.fail("projection must reuse the Host-owned catalog")

    monkeypatch.setattr(runtime_surface, "_captured_lifecycle_projection", reject_duplicate)
    service = _service(active_runtime, capability_binding_reader=reader)
    for _ in range(2):
        if surface == "profile":
            service.read_profile()
        else:
            service.read_advanced(surface)
    assert len(calls) == 2  # No cache across requests.


@pytest.mark.parametrize(
    "field", ["profile_id", "profile_revision", "plan_digest"],
)
def test_projection_rejects_host_catalog_from_another_snapshot(active_runtime, field):
    catalog = {**runtime_surface._captured_lifecycle_projection(), field: "wrong"}
    service = _service(
        active_runtime,
        capability_binding_reader=lambda: (_capability_snapshot(active_runtime, []), catalog),
    )
    with pytest.raises(RuntimeSurfaceError) as caught:
        service.read_profile()
    assert caught.value.code == RuntimeSurfaceErrorCode.STALE_REVISION


def test_profile_read_model_is_derived_from_verified_v4_graph(active_runtime) -> None:
    result = _service(active_runtime).read_profile()
    Draft202012Validator(_control_output_schema()).validate(result)

    assert result["runtime_surface_api_version"] == RUNTIME_SURFACE_API_VERSION
    assert result["surface"] == "profile"
    assert result["state"] == "ready"
    assert set(result) == {
        "runtime_surface_api_version",
        "surface",
        "state",
        "profile_id",
        "profile_revision",
        "plan_digest",
        "catalog_revision",
        "records",
        "data",
    }
    data = result["data"]
    records = result["records"]
    assert data["profile"]["profile_id"] == "defaults"
    assert data["base"] == active_runtime.resolved.plan["base"]
    assert data["shell"] == active_runtime.resolved.plan["shell"]
    assert data["application"]["role"] == "application"
    assert records["profile_lock"]["digest"] == active_runtime.resolved.lock["lock_digest"]
    assert records["resolved_plan"]["digest"] == active_runtime.resolved.plan["plan_digest"]
    assert records["activation_record"]["digest"] == canonical_digest(active_runtime.activation)
    assert records["authority_snapshot"] == {
        "digest": active_runtime.resolved.profile["profile_authority_snapshot_digest"],
        "source_ref": (
            "authority-snapshot-v4://defaults/"
            + active_runtime.resolved.profile["profile_authority_snapshot_digest"]
        ),
    }
    assert all(
        set(record) == {"digest", "source_ref"}
        and "://" in record["source_ref"]
        and not record["source_ref"].startswith("file:")
        for record in records.values()
    )
    assert {item["pack_id"] for item in data["pack_closure"]} == {
        item["identity"] for item in active_runtime.resolved.lock["effective_set"]
    }
    assert all(
        set(binding)
        >= {
            "binding_id",
            "source_principal_id",
            "target_contract_id",
            "edge_digest",
        }
        for binding in data["resolved_wiring"]["bindings"]
    )


def test_activation_receipt_keeps_proof_below_journal_bound(active_runtime) -> None:
    """A large presentation graph must not discard a committed activation."""

    from core_runtime.control_reconciliation_v4 import ControlReconciliationStore
    from core_runtime.profile_activation_receipt_v4 import bounded_activation_receipt

    snapshot = _service(active_runtime).read_profile()
    snapshot["data"]["pack_closure"].append({"presentation": "x" * (2 * 1024 * 1024)})
    result = RuntimeProfileChangeService._activation_projection(
        active_runtime.activation
    )
    receipt = bounded_activation_receipt(result, snapshot)
    Draft202012Validator(_control_output_schema()).validate(receipt)
    proof = receipt["authoritative_snapshot"]
    assert len(json.dumps(receipt).encode()) < 64 * 1024
    assert proof["records"] == snapshot["records"]
    assert proof["data"]["activation_record"] == active_runtime.activation
    assert "pack_closure" not in proof["data"]
    assert "profile_document" not in proof["data"]
    assert (
        proof["data"]["profile_lock"]["lock_digest"]
        == (active_runtime.resolved.lock["lock_digest"])
    )
    store = ControlReconciliationStore(
        runtime_user_data_root() / "control" / "receipt.sqlite3"
    )
    request_id = "10101010-1010-4010-8010-101010101010"
    store.begin_operation(
        request_id=request_id,
        session_id="receipt-session",
        operation_id="profile.change.activate",
        contract_id="tobkiri.host.control-presentation.v4",
        request_digest=canonical_digest({"request": "receipt"}),
    )
    status = store.finish_operation(
        request_id, session_id="receipt-session", state="succeeded", result=receipt
    )
    assert status["state"] == "succeeded"
    assert status["result"] == receipt
    assert status["result_digest"] == canonical_digest(receipt)
    store.close()


@pytest.mark.parametrize(
    "field,value",
    [
        ("activation_id", "activation:wrong-receipt"),
        ("plan_digest", "sha256:" + "0" * 64),
        ("profile_id", "other-profile"),
        ("security_epoch", 999),
        ("fencing_token", 999),
    ],
)
def test_activation_receipt_rejects_readback_mismatch(
    active_runtime, field: str, value: object
) -> None:
    """Compaction cannot join an activation to another canonical snapshot."""

    from core_runtime.profile_activation_receipt_v4 import bounded_activation_receipt

    snapshot = _service(active_runtime).read_profile()
    result = RuntimeProfileChangeService._activation_projection(
        active_runtime.activation
    )
    result[field] = value
    with pytest.raises(ValueError, match="binding changed"):
        bounded_activation_receipt(result, snapshot)


@pytest.mark.parametrize("view", ["packs", "contracts", "operations", "principals"])
def test_advanced_views_have_exact_named_payload(active_runtime, view: str) -> None:
    result = _service(active_runtime).read_advanced(view)

    assert result["surface"] == view
    assert result["state"] == "ready"
    assert isinstance(result["data"][view], list)
    assert set(result) == {
        "runtime_surface_api_version",
        "surface",
        "state",
        "profile_id",
        "profile_revision",
        "plan_digest",
        "catalog_revision",
        "records",
        "data",
    }


def test_operation_and_principal_views_are_resolved_plan_derived(active_runtime) -> None:
    service = _service(active_runtime)
    operations = service.read_advanced("operations")["data"]["operations"]
    principals = service.read_advanced("principals")["data"]["principals"]

    assert len(operations) == len(active_runtime.resolved.plan["bindings"])
    assert len(principals) == len(active_runtime.resolved.plan["bindings"])
    assert all(item["contract_revision_digest"].startswith("sha256:") for item in operations)
    assert all(item["parent_artifact_digest"].startswith("sha256:") for item in principals)
    assert all(
        set(item)
        >= {
            "owner_pack_id",
            "contribution_id",
            "invokable",
            "catalog_digest",
        }
        for item in operations
    )
    assert all(
        item["invokable"] is False for item in operations if item["domain_kind"] == "pack_vm"
    )
    verified = [item for item in operations if item["schema"].get("input_schema")]
    assert verified
    assert all(
        item["schema"]["input_schema_digest"].startswith("sha256:")
        and item["schema"]["output_schema_digest"].startswith("sha256:")
        and item["schema"]["error_schema_digest"].startswith("sha256:")
        and isinstance(item["schema"]["effect_ceiling"], list)
        and isinstance(item["schema"]["idempotency"], dict)
        for item in verified
    )


def test_operations_publish_exact_profile_declared_flow_compositions(
    active_runtime,
) -> None:
    """The Flow route gets the same canonical composition as the operations view."""

    data = _service(active_runtime).read_advanced("operations")["data"]
    flows = data["flows"]
    assert isinstance(flows, list)
    assert flows
    expected: dict[str, set[tuple[str, str, str, str]]] = {}
    for edge in active_runtime.resolved.profile["requested_edges"]:
        expected.setdefault(str(edge["caller_function_id"]), set()).add(
            (
                str(edge["caller_function_id"]),
                str(edge["target_provider_id"]),
                str(edge["contract_id"]),
                str(edge["operation_id"]),
            )
        )
    assert {
        str(flow["flow_id"]): {
            (
                str(edge["caller_function_id"]),
                str(edge["target_provider_id"]),
                str(edge["contract_id"]),
                str(edge["operation_id"]),
            )
            for edge in flow["edges"]
        }
        for flow in flows
    } == expected
    operation_edges = {
        (
            str(operation["caller_function_id"]),
            str(operation["target_provider_id"]),
            str(operation["contract_id"]),
            str(operation["operation_id"]),
        )
        for operation in data["operations"]
    }
    assert all(
        {
            (
                str(edge["caller_function_id"]),
                str(edge["target_provider_id"]),
                str(edge["contract_id"]),
                str(edge["operation_id"]),
            )
            for edge in flow["edges"]
        }.issubset(operation_edges)
        for flow in flows
    )
    assert all(flow["state"] == "ready" for flow in flows)
    assert all(
        flow["operation_ids"]
        == sorted({edge["operation_id"] for edge in flow["edges"]})
        for flow in flows
    )


@pytest.mark.contract
def test_operations_flow_ui_fixture_comes_from_the_real_surface(
    active_runtime,
) -> None:
    """Keep the frontend Flow fixture bound to the real operations producer."""

    initial = _service(active_runtime).read_advanced("operations")
    capability = _capability_snapshot(
        active_runtime,
        [
            operation for operation in initial["data"]["operations"]
            if operation["caller_function_id"] == FLOW_UI_CALLER_ID
        ],
    )
    envelope = _service(
        active_runtime,
        capability_binding_reader=lambda: (
            capability,
            runtime_surface._captured_lifecycle_projection(),
        ),
    ).read_advanced("operations")

    assert set(envelope) == {
        "runtime_surface_api_version", "surface", "state", "profile_id",
        "profile_revision", "plan_digest", "catalog_revision", "records", "data",
    }
    assert set(envelope["data"]) == {"operations", "packs", "flows"}
    fixture = json.loads(FLOW_UI_FIXTURE.read_text(encoding="utf-8"))
    normalized, real_operation, real_pack, real_edge = (
        _normalize_flow_ui_envelope(envelope, fixture)
    )
    exact_binding = next(
        binding for binding in active_runtime.resolved.plan["bindings"]
        if binding["caller_function_id"] == real_operation["caller_function_id"]
        and binding["contract_id"] == real_operation["contract_id"]
        and binding["operation_id"] == real_operation["operation_id"]
    )
    expected_contribution = canonical_digest({
        "pack_id": exact_binding["pack_id"],
        "contract_id": exact_binding["contract_id"],
        "operation_id": exact_binding["operation_id"],
        "function_principal": exact_binding["function_principal"],
    })
    assert real_operation["contribution_id"] == (
        "operation::" + expected_contribution.removeprefix("sha256:")
    )
    assert real_operation["invocation_catalog_hash"] == capability["catalog_hash"]
    assert real_operation["catalog_digest"] == envelope["catalog_revision"]
    assert real_operation["artifact_digest"] == real_pack["artifact_digest"]
    assert real_operation["invocation_owner_pack_id"] == real_pack["pack_id"]
    assert real_operation["invocation_contribution_id"]
    assert real_edge["caller_function_id"] == real_operation["caller_function_id"]
    operation = normalized["data"]["operations"][0]
    pack = normalized["data"]["packs"][0]
    edge = normalized["data"]["flows"][0]["edges"][0]
    identity_keys = (
        "caller_function_id", "target_provider_id", "contract_id", "operation_id",
    )
    assert all(operation[key] == edge[key] for key in identity_keys)
    assert operation["invokable"] is True
    assert operation["invocation_contribution_id"]
    assert operation["invocation_owner_pack_id"] == pack["pack_id"]
    assert operation["invocation_catalog_hash"] != normalized["catalog_revision"]
    assert operation["catalog_digest"] == normalized["catalog_revision"]
    assert pack["enabled"] is True and pack["approved"] is True
    assert pack["artifact_digest"] == operation["artifact_digest"]
    assert (
        f"{operation['contract_id']}::{operation['operation_id']}"
        in pack["invokable_operations"]
    )
    assert normalized == fixture


def test_resolved_plan_bindings_keep_the_profile_target_provider(
    active_runtime,
) -> None:
    expected = {
        (
            str(edge["caller_function_id"]),
            str(edge["target_provider_id"]),
            str(edge["contract_id"]),
            str(edge["operation_id"]),
        )
        for edge in active_runtime.resolved.profile["requested_edges"]
    }

    assert runtime_surface._resolved_profile_edge_keys(
        active_runtime.resolved.plan["bindings"]
    ) == expected


def test_flow_composition_is_unavailable_when_a_profile_edge_is_not_admitted(
    active_runtime,
) -> None:
    admitted = runtime_surface._resolved_profile_edge_keys(
        active_runtime.resolved.plan["bindings"]
    )
    missing = next(iter(admitted))
    flows = runtime_surface._flow_composition_projection(
        active_runtime.resolved.profile,
        admitted_edges=admitted - {missing},
    )

    assert any(
        flow["flow_id"] == missing[0] and flow["state"] == "unavailable"
        for flow in flows
    )


def test_flow_projection_keeps_same_operation_id_across_contracts() -> None:
    profile = {
        "requested_edges": [
            {
                "caller_function_id": "caller.one",
                "target_provider_id": "provider.one",
                "contract_id": "contract.one",
                "operation_id": "operation.shared",
            },
            {
                "caller_function_id": "caller.two",
                "target_provider_id": "provider.two",
                "contract_id": "contract.two",
                "operation_id": "operation.shared",
            },
        ]
    }

    flows = runtime_surface._flow_composition_projection(profile)

    assert [flow["flow_id"] for flow in flows] == ["caller.one", "caller.two"]
    assert [flow["operation_ids"] for flow in flows] == [
        ["operation.shared"],
        ["operation.shared"],
    ]
    assert [flow["state"] for flow in flows] == ["browsing", "browsing"]


def test_flow_projection_keeps_same_operation_id_on_distinct_full_edges() -> None:
    profile = {
        "requested_edges": [
            {
                "caller_function_id": "caller.one",
                "target_provider_id": "provider.one",
                "contract_id": "contract.shared",
                "operation_id": "operation.shared",
            },
            {
                "caller_function_id": "caller.two",
                "target_provider_id": "provider.two",
                "contract_id": "contract.shared",
                "operation_id": "operation.shared",
            },
        ]
    }
    admitted = {
        (
            str(edge["caller_function_id"]),
            str(edge["target_provider_id"]),
            str(edge["contract_id"]),
            str(edge["operation_id"]),
        )
        for edge in profile["requested_edges"]
    }

    flows = runtime_surface._flow_composition_projection(
        profile,
        admitted_edges=admitted,
    )

    assert [flow["operation_ids"] for flow in flows] == [
        ["operation.shared"],
        ["operation.shared"],
    ]
    assert [flow["edges"] for flow in flows] == [
        [{
            "caller_function_id": "caller.one",
            "target_provider_id": "provider.one",
            "contract_id": "contract.shared",
            "operation_id": "operation.shared",
        }],
        [{
            "caller_function_id": "caller.two",
            "target_provider_id": "provider.two",
            "contract_id": "contract.shared",
            "operation_id": "operation.shared",
        }],
    ]
    assert all(flow["state"] == "ready" for flow in flows)


def test_flow_projection_rejects_a_resolved_binding_not_declared_by_profile() -> None:
    profile = {
        "requested_edges": [
            {
                "caller_function_id": "caller.one",
                "target_provider_id": "provider.one",
                "contract_id": "contract.one",
                "operation_id": "operation.one",
            }
        ]
    }
    admitted = {
        ("caller.one", "provider.one", "contract.one", "operation.one"),
        ("caller.two", "provider.two", "contract.two", "operation.two"),
    }

    with pytest.raises(RuntimeSurfaceError) as caught:
        runtime_surface._flow_composition_projection(
            profile,
            admitted_edges=admitted,
        )
    assert caught.value.code == RuntimeSurfaceErrorCode.DIGEST_MISMATCH


@pytest.mark.parametrize(
    "bindings",
    [
        {},
        [None],
        [{"function_principal": {"function_id": "provider"}}],
        [{
            "caller_function_id": "caller",
            "function_principal": {"function_id": 1},
            "contract_id": "contract",
            "operation_id": "operation",
        }],
    ],
)
def test_flow_projection_rejects_malformed_resolved_plan_bindings(bindings) -> None:
    with pytest.raises(RuntimeSurfaceError) as caught:
        runtime_surface._resolved_profile_edge_keys(bindings)
    assert caught.value.code == RuntimeSurfaceErrorCode.DIGEST_MISMATCH


@pytest.mark.parametrize(
    "profile",
    [
        {},
        {"requested_edges": [None]},
        {"requested_edges": [{"caller_function_id": "caller"}]},
        {"requested_edges": [{
            "caller_function_id": "caller",
            "target_provider_id": "provider",
            "contract_id": "contract",
            "operation_id": 1,
        }]},
    ],
)
def test_flow_projection_rejects_malformed_profile_edge(profile) -> None:
    with pytest.raises(RuntimeSurfaceError) as caught:
        runtime_surface._flow_composition_projection(profile)
    assert caught.value.code == RuntimeSurfaceErrorCode.DIGEST_MISMATCH


def test_operations_include_only_approved_enabled_pack_evidence(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Operation owners join verified Pack evidence without reviving revoked Packs."""
    lifecycle = runtime_surface._captured_lifecycle_projection()
    enabled = [pack for pack in lifecycle["packs"] if pack["enabled"] and pack["approved"]]
    assert len(enabled) > 2
    enabled[0]["approved"] = False
    enabled[1]["enabled"] = False
    monkeypatch.setattr(
        runtime_surface, "_captured_lifecycle_projection", lambda *_args: lifecycle
    )
    service = _service(active_runtime)
    evidence = service.read_advanced("operations")["data"]["packs"]
    all_packs = service.read_advanced("packs")["data"]["packs"]
    assert evidence == [pack for pack in all_packs if pack["enabled"] and pack["approved"]]
    assert evidence
    assert not {enabled[0]["pack_id"], enabled[1]["pack_id"]} & {
        pack["pack_id"] for pack in evidence
    }
    locked = {
        item["identity"]: item["artifact_digest"]
        for item in active_runtime.resolved.lock["effective_set"]
    }
    assert all(pack["artifact_digest"] == locked[pack["pack_id"]] for pack in evidence)


def test_contract_routes_are_exact_digest_pinned_broker_bindings(active_runtime) -> None:
    result = _service(active_runtime).read_advanced("contracts")
    routes = result["data"]["routes"]
    catalog = BundledCatalog.load(_bundle_root())
    application = catalog.packs["runtime.tauri.application.default"]
    map_digest = next(
        item["digest"]
        for item in application["artifacts"]
        if item["path"] == "defaultspack/frontend_contract_map.v4.json"
    )

    # Compare every exact declaration, not a count frozen before startup
    # read routes were added. Extra or omitted targets must still fail.
    declared_map = json.loads((
        RUNTIME_ROOT / "ecosystem" / "defaultspack" / "defaultspack"
        / "frontend_contract_map.v4.json"
    ).read_text(encoding="utf-8"))
    identity_keys = ("contract_id", "operation_id", "provider_id", "function_id")
    expected = {
        (binding["method"], binding["path"], *(target[key] for key in identity_keys))
        for binding in declared_map["routes"]
        for target in binding["targets"]
    }
    actual = {
        (route["method"], route["logical_target"], *(route[key] for key in identity_keys))
        for route in routes
    }
    assert actual == expected
    assert len(routes) == len(expected)
    assert all(
        set(route)
        >= {
            "route_id",
            "method",
            "logical_target",
            "contract_id",
            "operation_id",
            "security",
            "provider_id",
            "function_id",
            "function_principal_id",
            "manifest_digest",
            "frontend_map_digest",
        }
        for route in routes
    )
    assert all(route["frontend_map_digest"] == map_digest for route in routes)
    assert all(route["security"]["broker_authority_required"] is True for route in routes)
    assert all(route["security"]["csrf_required"] is (route["method"] != "GET") for route in routes)
    serialized = json.dumps(routes)
    assert str(RUNTIME_ROOT) not in serialized
    assert "session_secret" not in serialized
    assert "cookie" not in serialized


@pytest.mark.parametrize(
    "callers, accepted",
    [(["shell", "nested"], True), (["nested"], False),
     (["shell", "shell"], False), ([], False)],
)
def test_frontend_route_requires_one_shell_edge(callers: list[str], accepted: bool) -> None:
    """Shared Provider identity does not confer another caller's authority."""
    target = SimpleNamespace(
        contract_id="contract", operation_id="read", provider_id="provider",
        function_id="function", contribution_id="read", allowed_payload_keys=(),
    )
    binding = SimpleNamespace(
        method="GET", path="/read", presentation="broker_result", targets=(target,),
    )
    operations = [
        {"contract_id": "contract", "operation_id": "read", "function_id": "function",
         "target_provider_id": "provider", "caller_function_id": caller,
         "owner_pack_id": "owner", "artifact_digest": "artifact",
         "function_principal_id": "principal"}
        for caller in callers
    ]

    def project() -> list[dict[str, object]]:
        return runtime_surface._verified_route_projection(
            (binding,), operations=operations, frontend_map_digest="map",
            shell_function_ids=frozenset({"shell"}),
        )

    if accepted:
        assert len(project()) == 1
    else:
        with pytest.raises(RuntimeSurfaceError) as denied:
            project()
        assert denied.value.code == RuntimeSurfaceErrorCode.DIGEST_MISMATCH


def test_contract_route_principal_mismatch_fails_closed(active_runtime) -> None:
    from ecosystem.defaultspack.defaultspack.frontend_contract_loader import (
        load_frontend_contract_bindings,
    )

    catalog = BundledCatalog.load(_bundle_root())
    bindings = load_frontend_contract_bindings(
        RUNTIME_ROOT
        / "ecosystem"
        / "defaultspack"
        / "defaultspack"
        / "frontend_contract_map.v4.json",
        catalog.packs["runtime.tauri.application.default"],
    )
    first = bindings[0]
    forged_target = replace(first.targets[0], provider_id="forged.provider")
    forged = (replace(first, targets=(forged_target,)), *bindings[1:])

    with pytest.raises(RuntimeSurfaceError) as denied:
        _service(
            active_runtime,
            frontend_contract_bindings=forged,
        ).read_advanced("contracts")

    assert denied.value.code == RuntimeSurfaceErrorCode.DIGEST_MISMATCH


def test_packvm_invocation_requires_fresh_matching_host_attestation(
    active_runtime,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    unattested = _service(active_runtime).read_advanced("operations")["data"]["operations"]
    packvm_rows = [item for item in unattested if item["domain_kind"] == "pack_vm"]
    assert packvm_rows
    assert all(item["invokable"] is False for item in packvm_rows)

    lifecycle = runtime_surface._captured_lifecycle_projection()
    for pack in lifecycle["packs"]:
        for operation in pack["operations"]:
            operation["invokable"] = True
    monkeypatch.setattr(
        runtime_surface,
        "_captured_lifecycle_projection",
        lambda *_args, **_kwargs: lifecycle,
    )

    attested = {
        "version": 2,
        "backend_id": "tobkiri.python-pack-v4",
        "instance": "tobkiri-packvm-v4",
        "instance_machine_id": "machine.test",
        "instance_config_hash": "sha256:" + "1" * 64,
        "instance_directory_device": 3,
        "instance_directory_inode": 4,
        "config_digest": "sha256:" + "2" * 64,
        "image_digest": "sha256:" + "3" * 64,
        "image_source": "https://images.example.test/base.img",
        "image_local_device": 5,
        "image_local_inode": 6,
        "limactl_digest": "sha256:" + "4" * 64,
        "lima_home_digest": "sha256:" + "8" * 64,
        "lima_home_device": 1,
        "lima_home_inode": 2,
        "guest_runner_digest": "sha256:" + "5" * 64,
        "host_build_digest": "sha256:" + "6" * 64,
        "ceremony_nonce_digest": "sha256:" + "7" * 64,
        "session_digest": "sha256:" + "9" * 64,
        "plan_digest": "sha256:" + "a" * 64,
        "created_unix": int(time.time()) - 1,
    }
    snapshot = {
        **attested,
        "ready": True,
        "observed_unix": int(time.time()),
        "attestation_digest": canonical_digest(attested),
    }
    ready = _service(
        active_runtime,
        packvm_readiness_reader=lambda: snapshot,
        capability_binding_reader=lambda: (
            _capability_snapshot(active_runtime, packvm_rows),
            runtime_surface._captured_lifecycle_projection(),
        ),
    ).read_advanced("operations")["data"]["operations"]
    ready_packvm = [item for item in ready if item["domain_kind"] == "pack_vm"]
    assert any(item["invokable"] is True for item in ready_packvm)

    tampered = _capability_snapshot(active_runtime, packvm_rows)
    tampered["targets"][0]["execution_kind"] = "wasm"
    tampered_rows = _service(
        active_runtime,
        capability_binding_reader=lambda: (tampered, lifecycle),
    ).read_advanced("operations")["data"]["operations"]
    assert all(
        item["invokable"] is False
        for item in tampered_rows if item["domain_kind"] == "pack_vm"
    )

    stale = {**snapshot, "observed_unix": int(time.time()) - 31}
    stale_rows = _service(
        active_runtime,
        packvm_readiness_reader=lambda: stale,
    ).read_advanced("operations")["data"]["operations"]
    assert all(
        item["invokable"] is False for item in stale_rows if item["domain_kind"] == "pack_vm"
    )

    wrong = {**snapshot, "image_digest": "sha256:" + "8" * 64}
    wrong_rows = _service(
        active_runtime,
        packvm_readiness_reader=lambda: wrong,
    ).read_advanced("operations")["data"]["operations"]
    assert all(
        item["invokable"] is False for item in wrong_rows if item["domain_kind"] == "pack_vm"
    )


def test_vz_profile_reads_do_not_run_incompatible_doctor(
    active_runtime,
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """VZ remains non-invokable without hashing its image for presentation."""

    provisioner = MacOSVZProvisioner(state_dir=tmp_path.resolve() / "packvm-vz")
    lifecycle = PackVMLifecycleV4(provisioner)
    monkeypatch.setattr(
        provisioner,
        "doctor",
        lambda: pytest.fail("ordinary profile reads must not run VZ doctor"),
    )
    reader = lifecycle.presentation_readiness_reader()
    assert reader is None

    service = _service(active_runtime, packvm_readiness_reader=reader)
    service.read_profile()
    operations = service.read_advanced("operations")["data"]["operations"]
    packvm_rows = [item for item in operations if item["domain_kind"] == "pack_vm"]
    assert packvm_rows
    assert all(item["invokable"] is False for item in packvm_rows)


def test_pack_files_are_exact_manifest_artifacts(active_runtime) -> None:
    packs = _service(active_runtime).read_advanced("packs")["data"]["packs"]
    pack = next(item for item in packs if item["pack_id"] == "tobkiri_host_pack_control")

    assert {item["path"] for item in pack["artifacts"]} == {
        "executables.v4.json",
        "runtime/catalog.py",
    }
    artifact = next(item for item in pack["artifacts"] if item["path"] == "runtime/catalog.py")
    assert artifact["entry_id"].startswith("sha256:")
    assert artifact == {
        "entry_id": artifact["entry_id"],
        "owner_pack_id": "tobkiri_host_pack_control",
        "path": "runtime/catalog.py",
        "kind": "executable",
        "artifact_digest": "sha256:0d65cfd041a191408c1cabc98191647d950e0dd24c369c0a2bccdaa07049f0c7",
    }
    executable_catalog = next(
        item for item in pack["artifacts"] if item["path"] == "executables.v4.json"
    )
    assert executable_catalog["kind"] == "sidecar"
    assert executable_catalog["artifact_digest"].startswith("sha256:")
    payload = json.dumps(_service(active_runtime).read_profile())
    assert "/Users/" not in payload
    assert "authentication" not in payload
    assert all(
        not item["path"].startswith(("/", ".."))
        for selected in packs
        for item in selected["artifacts"]
    )


def test_settings_keep_user_and_runtime_profile_scopes_separate(active_runtime) -> None:
    result = _service(
        active_runtime,
        user_settings_reader=lambda: {"locale": "ja"},
    ).read_settings()

    assert result["surface"] == "settings"
    assert result["data"]["user_settings"] == {
        "scope": "user",
        "source": "launcher_local",
        "state": "available_from_explicit_adapter",
        "mutable_via_profile_activation": False,
        "values": {"locale": "ja"},
    }
    runtime = result["data"]["runtime_profile_settings"]
    assert runtime["scope"] == "runtime_profile"
    assert runtime["mutable_via_profile_activation"] is True
    assert runtime["plan_digest"] == active_runtime.resolved.plan["plan_digest"]

    unavailable = _service(active_runtime).read_settings()["data"]["user_settings"]
    assert unavailable == {
        "scope": "user",
        "source": "launcher_local",
        "state": "unavailable_from_runtime",
        "mutable_via_profile_activation": False,
    }


def test_expected_revision_and_digest_fail_closed(active_runtime) -> None:
    service = _service(active_runtime)

    with pytest.raises(RuntimeSurfaceError) as stale:
        service.read_profile(expected_profile_revision="sha256:" + "0" * 64)
    assert stale.value.code is RuntimeSurfaceErrorCode.STALE_REVISION

    with pytest.raises(RuntimeSurfaceError) as mismatch:
        service.read_profile(expected_plan_digest="sha256:" + "0" * 64)
    assert mismatch.value.code is RuntimeSurfaceErrorCode.DIGEST_MISMATCH


def _read_predecessor(service, active_runtime):
    return service.read_profile_predecessor(
        expected_profile_revision=active_runtime.resolved.plan["profile_revision"],
        expected_plan_digest=active_runtime.resolved.plan["plan_digest"],
        user_data_root=runtime_user_data_root(),
    )


@pytest.mark.parametrize(
    ("field", "code"),
    [
        ("expected_profile_revision", RuntimeSurfaceErrorCode.STALE_REVISION),
        ("expected_plan_digest", RuntimeSurfaceErrorCode.DIGEST_MISMATCH),
    ],
)
def test_profile_predecessor_rejects_wrong_expected_identity(
    active_runtime, field, code
) -> None:
    request = {
        "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
        "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
        "user_data_root": runtime_user_data_root(),
    }
    request[field] = "sha256:" + "0" * 64
    service = RuntimeSurfaceService()
    try:
        with pytest.raises(RuntimeSurfaceError) as error:
            service.read_profile_predecessor(**request)
        assert error.value.code is code
    finally:
        service.close()


def test_profile_predecessor_rejects_snapshot_not_bound_to_host_pointer(
    active_runtime,
) -> None:
    stale = replace(
        active_runtime,
        activation={
            **active_runtime.activation,
            "activation_id": "activation:defaults-stale-predecessor",
        },
    )
    service = _service(stale)
    try:
        with pytest.raises(RuntimeSurfaceError) as error:
            _read_predecessor(service, active_runtime)
        assert error.value.code is RuntimeSurfaceErrorCode.STALE_REVISION
    finally:
        service.close()


def test_profile_predecessor_rejects_tampered_persisted_pointer(
    active_runtime,
) -> None:
    from core_runtime.active_profile_store_v4 import ActiveProfileStore

    pointer_path = ActiveProfileStore(runtime_user_data_root()).path
    pointer = json.loads(pointer_path.read_bytes())
    pointer["plan_digest"] = "sha256:" + "0" * 64
    pointer_path.write_text(json.dumps(pointer), encoding="utf-8")
    service = RuntimeSurfaceService()
    try:
        with pytest.raises(RuntimeSurfaceError) as error:
            _read_predecessor(service, active_runtime)
        assert error.value.code is RuntimeSurfaceErrorCode.API_FAILURE
    finally:
        service.close()


def test_profile_predecessor_rejects_changed_authority_epoch(active_runtime) -> None:
    with AuthorityStore(runtime_user_data_root() / "authority" / "v4.sqlite3") as authority:
        authority.advance_security_epoch("predecessor read regression")
    service = RuntimeSurfaceService()
    try:
        with pytest.raises(RuntimeSurfaceError):
            _read_predecessor(service, active_runtime)
    finally:
        service.close()


def test_profile_predecessor_rejects_another_host_root(
    active_runtime, tmp_path: Path
) -> None:
    service = _service(active_runtime)
    try:
        with pytest.raises(RuntimeSurfaceError) as error:
            service.read_profile_predecessor(
                expected_profile_revision=active_runtime.resolved.plan[
                    "profile_revision"
                ],
                expected_plan_digest=active_runtime.resolved.plan["plan_digest"],
                user_data_root=tmp_path / "another-host",
            )
        assert error.value.code is RuntimeSurfaceErrorCode.API_FAILURE
    finally:
        service.close()


def test_profile_predecessor_rechecks_pointer_before_return(active_runtime) -> None:
    from core_runtime.active_profile_store_v4 import ActiveProfileStore

    pointers = ActiveProfileStore(runtime_user_data_root())

    def republished_snapshot():
        predecessor = pointers.require(verify_snapshot=True)
        pointers.commit(predecessor, expected=predecessor)
        return active_runtime

    service = RuntimeSurfaceService(snapshot_loader=republished_snapshot)
    try:
        with pytest.raises(RuntimeSurfaceError) as error:
            _read_predecessor(service, active_runtime)
        assert error.value.code is RuntimeSurfaceErrorCode.STALE_REVISION
    finally:
        service.close()


def test_profile_predecessor_read_keeps_bounded_deadline(active_runtime) -> None:
    ticks = iter((0.0, 16.0))
    service = RuntimeSurfaceService(clock=lambda: next(ticks))
    try:
        with pytest.raises(RuntimeSurfaceError) as error:
            _read_predecessor(service, active_runtime)
        assert error.value.code is RuntimeSurfaceErrorCode.TIMEOUT
    finally:
        service.close()


def test_profile_ceremony_preserves_ui_denial_for_drifted_source(
    active_runtime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A verified predecessor can be replaced without reading old UI schemas."""
    from core_runtime import admitted_pack_read_v4
    from core_runtime.active_profile_store_v4 import ActiveProfileStore
    from core_runtime.profile_catalog_v4 import (
        bundle_lock_digest,
        profile_catalog_digest,
    )
    from tests.test_host_extension_update_v4 import _refresh

    pack_id = "rumi_provider_adapters_pack"
    source = RUNTIME_ROOT / "ecosystem" / pack_id
    drifted = tmp_path / "changed-source" / pack_id
    shutil.copytree(source, drifted, ignore=shutil.ignore_patterns("__pycache__"))
    streaming = drifted / "runtime" / "streaming.py"
    streaming.write_bytes(streaming.read_bytes() + b"\n# Source changed after capture\n")
    _refresh(drifted)
    resolve_root = admitted_pack_read_v4.resolve_pack_root
    monkeypatch.setattr(
        admitted_pack_read_v4,
        "resolve_pack_root",
        lambda selected: drifted if selected == pack_id else resolve_root(selected),
    )
    surface = RuntimeSurfaceService()
    try:
        with pytest.raises(RuntimeSurfaceError) as error:
            surface.read_profile()
        assert error.value.code is RuntimeSurfaceErrorCode.DIGEST_MISMATCH
        assert _read_predecessor(surface, active_runtime) == {
            "profile_id": "defaults",
            "activation_id": active_runtime.activation["activation_id"],
        }
        catalog = host_profile_catalog()
        definition = catalog.profiles["defaults"]
        ceremony = RuntimeProfileChangeService(surface_service=surface)
        candidate = ceremony.resolve(
            {
                "profile_id": "defaults",
                "expected_profile_revision": active_runtime.resolved.plan[
                    "profile_revision"
                ],
                "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
                "desired_pack_ids": [
                    row["pack_id"]
                    for row in definition["packs"]
                    if row.get("role") != "application"
                ],
                "profile_definition_digest": canonical_digest(definition),
                "profile_catalog_digest": profile_catalog_digest(catalog),
                "bundle_lock_digest": bundle_lock_digest(catalog),
            },
            session_id="source-drift-review",
        )
        reviewed = ceremony.review(
            {
                "candidate_id": candidate["candidate_id"],
                "candidate_digest": candidate["candidate_digest"],
            },
            session_id="source-drift-review",
        )
        approved = ceremony.approve(
            {
                "candidate_id": reviewed["candidate_id"],
                "candidate_digest": reviewed["candidate_digest"],
            },
            session_id="source-drift-review",
        )
        activated = ceremony.activate(
            {
                "approval_id": approved["approval_id"],
                "approval_digest": approved["approval_digest"],
            },
            session_id="source-drift-review",
        )
        assert activated["state"] == "active"
        assert ActiveProfileStore(runtime_user_data_root()).require().activation_id == (
            activated["activation_id"]
        )
        with pytest.raises(RuntimeSurfaceError) as still_denied:
            surface.read_profile()
        assert still_denied.value.code is RuntimeSurfaceErrorCode.DIGEST_MISMATCH
    finally:
        surface.close()


def test_catalog_artifact_mismatch_fails_closed(active_runtime) -> None:
    catalog = BundledCatalog.load(_bundle_root())
    pack_id = str(active_runtime.resolved.lock["effective_set"][0]["identity"])
    manifest = dict(catalog.packs[pack_id])
    manifest["pack"] = {
        **manifest["pack"],
        "artifact_digest": "sha256:" + "0" * 64,
    }
    mismatched = replace(catalog, packs={**catalog.packs, pack_id: manifest})
    service = RuntimeSurfaceService(
        snapshot_loader=lambda: active_runtime,
        catalog_loader=lambda: mismatched,
    )

    with pytest.raises(RuntimeSurfaceError) as error:
        service.read_profile()
    assert error.value.code is RuntimeSurfaceErrorCode.DIGEST_MISMATCH


def test_read_timeout_is_a_typed_fail_closed_error(active_runtime) -> None:
    ticks = iter((0.0, 16.0))
    service = _service(active_runtime, clock=lambda: next(ticks))

    with pytest.raises(RuntimeSurfaceError) as error:
        service.read_profile()
    assert error.value.code is RuntimeSurfaceErrorCode.TIMEOUT
    assert error.value.as_dict()["write_set"] == []


def test_default_read_deadline_covers_slow_authority_projection() -> None:
    calls = 0

    def clock() -> float:
        nonlocal calls
        calls += 1
        return 0.0 if calls == 1 else 6.0

    service = RuntimeSurfaceService(clock=clock)
    try:
        assert service._run_read(
            "read timed out",
            lambda deadline: (deadline.checkpoint(), "ready")[1],
        ) == "ready"
    finally:
        service.close()


def test_blocked_loader_times_out_and_late_snapshot_is_not_adopted(active_runtime) -> None:
    entered = threading.Event()
    release = threading.Event()
    catalog_calls: list[str] = []

    def blocked_snapshot():
        entered.set()
        release.wait()
        return active_runtime

    def load_catalog_after_recording():
        catalog_calls.append("catalog")
        return BundledCatalog.load(_bundle_root())

    service = RuntimeSurfaceService(
        snapshot_loader=blocked_snapshot,
        catalog_loader=load_catalog_after_recording,
        read_timeout_seconds=0.1,
    )
    started = time.monotonic()
    with pytest.raises(RuntimeSurfaceError) as error:
        service.read_profile()
    elapsed = time.monotonic() - started

    assert entered.is_set()
    assert elapsed < 0.75
    assert error.value.code is RuntimeSurfaceErrorCode.TIMEOUT
    release.set()
    deadline = time.monotonic() + 1.0
    while runtime_surface._read_executor_stats()["admitted"] and time.monotonic() < deadline:
        time.sleep(0.01)
    assert catalog_calls == []
    service.close()


def test_timeout_saturation_is_bounded_and_recovers(active_runtime) -> None:
    release = threading.Event()
    entered_lock = threading.Lock()
    entered = 0
    catalog = BundledCatalog.load(_bundle_root())

    def blocked_snapshot():
        nonlocal entered
        with entered_lock:
            entered += 1
        release.wait()
        return active_runtime

    service = RuntimeSurfaceService(
        snapshot_loader=blocked_snapshot,
        catalog_loader=lambda: catalog,
        read_timeout_seconds=1.0,
    )
    stats = runtime_surface._read_executor_stats()
    requests = stats["capacity"] + 8

    def read_once() -> RuntimeSurfaceErrorCode | None:
        try:
            service.read_profile()
        except RuntimeSurfaceError as error:
            return error.code
        return None

    with ThreadPoolExecutor(max_workers=requests) as executor:
        results = list(executor.map(lambda _index: read_once(), range(requests)))

    after_timeout = runtime_surface._read_executor_stats()
    runtime_workers = [
        thread
        for thread in threading.enumerate()
        if thread.name.startswith(runtime_surface._READ_WORKER_NAME_PREFIX)
    ]
    assert set(results) == {RuntimeSurfaceErrorCode.TIMEOUT}
    assert after_timeout["workers"] == stats["workers"]
    assert after_timeout["live_workers"] == stats["workers"]
    assert len(runtime_workers) == stats["workers"]
    assert entered <= stats["workers"]

    release.set()
    deadline = time.monotonic() + 2.0
    while runtime_surface._read_executor_stats()["admitted"] and time.monotonic() < deadline:
        time.sleep(0.01)
    assert runtime_surface._read_executor_stats()["admitted"] == 0
    assert service.read_settings()["state"] == "ready"
    service.close()


def test_read_fence_cancels_waiter_and_service_remains_restartable(active_runtime) -> None:
    entered = threading.Event()
    release = threading.Event()

    def blocked_snapshot():
        entered.set()
        release.wait()
        return active_runtime

    # This test isolates cancellation/reuse, not cold catalog I/O latency.
    # Keep the real catalog and unchanged read deadline, but prepare it before
    # competing fixture builds can consume that lifecycle deadline.
    catalog = BundledCatalog.load(_bundle_root())
    service = RuntimeSurfaceService(
        snapshot_loader=blocked_snapshot,
        catalog_loader=lambda: catalog,
        read_timeout_seconds=2.0,
    )
    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(service.read_profile)
        assert entered.wait(1.0)
        service.cancel_pending_reads()
        with pytest.raises(RuntimeSurfaceError) as error:
            pending.result(timeout=1.0)
    assert error.value.code is RuntimeSurfaceErrorCode.TIMEOUT

    release.set()
    deadline = time.monotonic() + 1.0
    while runtime_surface._read_executor_stats()["admitted"] and time.monotonic() < deadline:
        time.sleep(0.01)
    assert service.read_profile()["state"] == "ready"
    service.close()


def test_profile_ceremony_is_ordered_digest_bound_and_one_shot(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    read_service = _service(active_runtime)
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    activated: list[object] = []

    activation_attempts = [0]

    def activate(resolved, **_bindings):
        activation_attempts[0] += 1
        if activation_attempts[0] == 1:
            raise RuntimeError("temporary activation failure")
        activated.append(resolved)
        return active_runtime.activation

    monkeypatch.setattr(
        "core_runtime.pack_control_v4.activate_resolved_profile_pack_set",
        activate,
    )
    ceremony = RuntimeProfileChangeService(surface_service=read_service)
    revision = str(active_runtime.resolved.plan["profile_revision"])
    plan_digest = str(active_runtime.resolved.plan["plan_digest"])
    resolved = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": revision,
            "expected_plan_digest": plan_digest,
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-a",
    )
    reviewed = ceremony.review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-a",
    )
    real_commit = runtime_surface._commit_authority_profile_approval
    approval_attempts = [0]

    def commit_with_temporary_denial(
        candidate,
        *,
        session_id,
        approval_id,
        decided_at,
        user_data_root,
    ):
        approval_attempts[0] += 1
        if approval_attempts[0] == 1:
            raise RuntimeSurfaceError(
                RuntimeSurfaceErrorCode.UNAPPROVED,
                "temporary Authority denial",
            )
        return real_commit(
            candidate,
            session_id=session_id,
            approval_id=approval_id,
            decided_at=decided_at,
            user_data_root=user_data_root,
        )

    monkeypatch.setattr(
        runtime_surface,
        "_commit_authority_profile_approval",
        commit_with_temporary_denial,
    )
    approve_request = {
        "candidate_id": reviewed["candidate_id"],
        "candidate_digest": reviewed["candidate_digest"],
    }
    with pytest.raises(RuntimeSurfaceError):
        ceremony.approve(approve_request, session_id="session-a")
    approved = ceremony.approve(
        approve_request,
        session_id="session-a",
    )
    Draft202012Validator(_control_output_schema()).validate(approved)
    assert approved["approval_id"] == approved["authority_approval"]["approval_id"]
    with AuthorityStore(runtime_user_data_root() / "authority" / "v4.sqlite3") as authority:
        authority_approval = authority.get_approval(approved["authority_approval"]["approval_id"])
    assert authority_approval is not None
    assert authority_approval.decision == "approved"
    assert authority_approval.target.function_id == ("tobkiri.host.control-presentation")
    assert authority_approval.target.operation_id == "profile.change.approve"
    activation_request = {
        "approval_id": approved["approval_id"],
        "approval_digest": approved["approval_digest"],
    }
    from core_runtime.pack_control_v4 import PackControlOutcomeUnknown

    with pytest.raises(PackControlOutcomeUnknown):
        ceremony.activate(activation_request, session_id="session-a")
    result = ceremony.activate(activation_request, session_id="session-a")

    assert result["state"] == "active"
    assert activated == [active_runtime.resolved]
    replay = ceremony.activate(
        {
            "approval_id": approved["approval_id"],
            "approval_digest": approved["approval_digest"],
        },
        session_id="session-a",
    )
    assert replay == result


def test_profile_activation_rejects_wrong_credentials_without_consuming_approval(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.activate_resolved_profile_pack_set",
        lambda _resolved, **_bindings: active_runtime.activation,
    )
    ceremony = RuntimeProfileChangeService(surface_service=_service(active_runtime))
    resolved = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-a",
    )
    reviewed = ceremony.review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-a",
    )
    approved = ceremony.approve(
        {
            "candidate_id": reviewed["candidate_id"],
            "candidate_digest": reviewed["candidate_digest"],
        },
        session_id="session-a",
    )
    request = {
        "approval_id": approved["approval_id"],
        "approval_digest": approved["approval_digest"],
    }

    invalid_requests = (
        ({**request, "approval_id": "approval.profile-change.wrong"}, "session-a"),
        ({**request, "approval_digest": "sha256:" + "0" * 64}, "session-a"),
        (request, "session-b"),
    )
    for invalid_request, session_id in invalid_requests:
        with pytest.raises(RuntimeSurfaceError) as rejected:
            ceremony.activate(invalid_request, session_id=session_id)
        assert rejected.value.code is RuntimeSurfaceErrorCode.UNAPPROVED

    assert ceremony.activate(request, session_id="session-a")["state"] == "active"


def test_profile_activation_reauthenticates_immutable_authority_record(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    ceremony = RuntimeProfileChangeService(surface_service=_service(active_runtime))
    resolved = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-a",
    )
    reviewed = ceremony.review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-a",
    )
    approved = ceremony.approve(
        {
            "candidate_id": reviewed["candidate_id"],
            "candidate_digest": reviewed["candidate_digest"],
        },
        session_id="session-a",
    )
    approval_id = str(approved["approval_id"])
    with AuthorityStore(runtime_user_data_root() / "authority" / "v4.sqlite3") as authority:
        record = authority.get_approval(approval_id)
        assert record is not None
        authority.put_record(replace(record, decision="denied"), replace=True)

    with pytest.raises(RuntimeSurfaceError) as rejected:
        ceremony.activate(
            {
                "approval_id": approval_id,
                "approval_digest": approved["approval_digest"],
            },
            session_id="session-a",
        )
    assert rejected.value.code is RuntimeSurfaceErrorCode.UNAPPROVED


def test_profile_ceremony_rejects_cross_session_and_expired_review(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    now = [0.0]
    read_service = _service(active_runtime)
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    ceremony = RuntimeProfileChangeService(
        ttl_seconds=1,
        clock=lambda: now[0],
        surface_service=read_service,
    )
    resolved = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-a",
    )
    with pytest.raises(RuntimeSurfaceError) as wrong_session:
        ceremony.review(
            {
                "candidate_id": resolved["candidate_id"],
                "candidate_digest": resolved["candidate_digest"],
            },
            session_id="session-b",
        )
    assert wrong_session.value.code is RuntimeSurfaceErrorCode.DIGEST_MISMATCH
    reviewed = ceremony.review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-a",
    )
    assert reviewed["state"] == "reviewed"

    second = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-a",
    )
    now[0] = 2.0
    with pytest.raises(RuntimeSurfaceError) as expired:
        ceremony.review(
            {
                "candidate_id": second["candidate_id"],
                "candidate_digest": second["candidate_digest"],
            },
            session_id="session-a",
        )
    assert expired.value.code is RuntimeSurfaceErrorCode.TIMEOUT


def test_profile_activation_rejects_expired_durable_approval(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    now = [0.0]
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    ceremony = RuntimeProfileChangeService(
        ttl_seconds=1,
        clock=lambda: now[0],
        surface_service=_service(active_runtime),
    )
    resolved = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-expiry",
    )
    reviewed = ceremony.review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-expiry",
    )
    approved = ceremony.approve(
        {
            "candidate_id": reviewed["candidate_id"],
            "candidate_digest": reviewed["candidate_digest"],
        },
        session_id="session-expiry",
    )
    now[0] = 2.0

    with pytest.raises(RuntimeSurfaceError) as expired:
        ceremony.activate(
            {
                "approval_id": approved["approval_id"],
                "approval_digest": approved["approval_digest"],
            },
            session_id="session-expiry",
        )
    assert expired.value.code is RuntimeSurfaceErrorCode.TIMEOUT


def test_profile_activation_concurrent_retry_returns_one_durable_result(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.activate_resolved_profile_pack_set",
        lambda _resolved, **_bindings: active_runtime.activation,
    )
    ceremony = RuntimeProfileChangeService(surface_service=_service(active_runtime))
    resolved = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-a",
    )
    reviewed = ceremony.review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-a",
    )
    approved = ceremony.approve(
        {
            "candidate_id": reviewed["candidate_id"],
            "candidate_digest": reviewed["candidate_digest"],
        },
        session_id="session-a",
    )
    request = {
        "approval_id": approved["approval_id"],
        "approval_digest": approved["approval_digest"],
    }

    def activate_once() -> str:
        try:
            return str(ceremony.activate(request, session_id="session-a")["state"])
        except RuntimeSurfaceError as error:
            return error.code.value

    with ThreadPoolExecutor(max_workers=2) as executor:
        outcomes = sorted(executor.map(lambda _index: activate_once(), range(2)))

    assert outcomes == ["active", "active"]


def test_profile_ceremony_continues_across_restart_at_every_stage(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    activations: list[object] = []

    def activate(resolved, **_bindings):
        activations.append(resolved)
        return active_runtime.activation

    monkeypatch.setattr(
        "core_runtime.pack_control_v4.activate_resolved_profile_pack_set",
        activate,
    )
    surface = _service(active_runtime)
    first = RuntimeProfileChangeService(surface_service=surface)
    resolved = first.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-restart",
    )
    reviewed = RuntimeProfileChangeService(surface_service=surface).review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-restart",
    )
    approved = RuntimeProfileChangeService(surface_service=surface).approve(
        {
            "candidate_id": reviewed["candidate_id"],
            "candidate_digest": reviewed["candidate_digest"],
        },
        session_id="session-restart",
    )
    activated = RuntimeProfileChangeService(surface_service=surface).activate(
        {
            "approval_id": approved["approval_id"],
            "approval_digest": approved["approval_digest"],
        },
        session_id="session-restart",
    )
    replay = RuntimeProfileChangeService(surface_service=surface).activate(
        {
            "approval_id": approved["approval_id"],
            "approval_digest": approved["approval_digest"],
        },
        session_id="session-restart",
    )

    assert activated == replay
    assert activations == [active_runtime.resolved]


def test_profile_activation_recovers_commit_before_receipt_across_restart(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    ceremony = RuntimeProfileChangeService(surface_service=_service(active_runtime))
    resolved = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-commit-recovery",
    )
    reviewed = ceremony.review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-commit-recovery",
    )
    approved = ceremony.approve(
        {
            "candidate_id": reviewed["candidate_id"],
            "candidate_digest": reviewed["candidate_digest"],
        },
        session_id="session-commit-recovery",
    )
    request = {
        "approval_id": approved["approval_id"],
        "approval_digest": approved["approval_digest"],
    }

    def lose_activation_receipt(*_args, **_kwargs):
        raise OSError("simulated crash after activation commit")

    monkeypatch.setattr(ceremony._store, "mark_activated", lose_activation_receipt)
    from core_runtime.pack_control_v4 import PackControlOutcomeUnknown

    with pytest.raises(PackControlOutcomeUnknown):
        ceremony.activate(request, session_id="session-commit-recovery")

    committed = capture_default_profile()
    assert committed.activation["activation_id"].startswith(
        "activation:defaults-profile-change-"
    )
    restarted = RuntimeProfileChangeService()

    def retry(_index: int) -> dict[str, object]:
        return restarted.activate(request, session_id="session-commit-recovery")

    with ThreadPoolExecutor(max_workers=2) as executor:
        receipts = list(executor.map(retry, range(2)))

    assert receipts[0] == receipts[1]
    assert receipts[0]["activation_id"] == committed.activation["activation_id"]
    durable = RuntimeProfileChangeService().activate(
        request,
        session_id="session-commit-recovery",
    )
    assert durable == receipts[0]

    from core_runtime.pack_control_v4 import (
        PackControlConflict,
        activate_resolved_profile_pack_set,
    )

    tampered_lock = dict(active_runtime.resolved.lock)
    tampered_lock["plan_digest"] = "sha256:" + "0" * 64
    tampered = ResolvedDefaultProfile(
        profile=active_runtime.resolved.profile,
        lock=tampered_lock,
        plan=active_runtime.resolved.plan,
    )
    with pytest.raises(PackControlConflict):
        activate_resolved_profile_pack_set(
            tampered,
            activation_id=str(committed.activation["activation_id"]),
            expected_profile_revision=str(
                active_runtime.resolved.plan["profile_revision"]
            ),
            expected_plan_digest=str(active_runtime.resolved.plan["plan_digest"]),
            expected_activation_id=str(active_runtime.activation["activation_id"]),
        )
    with pytest.raises(ProfileResolutionDenied, match="predecessor is stale"):
        activate_resolved_profile_pack_set(
            active_runtime.resolved,
            activation_id="activation:defaults-profile-change-different",
            expected_profile_revision=str(
                active_runtime.resolved.plan["profile_revision"]
            ),
            expected_plan_digest=str(active_runtime.resolved.plan["plan_digest"]),
            expected_activation_id=str(active_runtime.activation["activation_id"]),
        )
    with AuthorityStore(runtime_user_data_root() / "authority" / "v4.sqlite3") as authority:
        authority.advance_security_epoch("test exact replay security evidence")
    with pytest.raises(ProfileResolutionDenied, match="SecurityEpoch is stale"):
        activate_resolved_profile_pack_set(
            active_runtime.resolved,
            activation_id=str(committed.activation["activation_id"]),
            expected_profile_revision=str(
                active_runtime.resolved.plan["profile_revision"]
            ),
            expected_plan_digest=str(active_runtime.resolved.plan["plan_digest"]),
            expected_activation_id=str(active_runtime.activation["activation_id"]),
        )


def test_profile_approval_response_loss_retries_exact_authority_receipt(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    surface = _service(active_runtime)
    ceremony = RuntimeProfileChangeService(surface_service=surface)
    resolved = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-response-loss",
    )
    reviewed = ceremony.review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-response-loss",
    )
    real_mark_approved = ceremony._store.mark_approved
    lost = [False]

    def lose_first_receipt(*args, **kwargs):
        if not lost[0]:
            lost[0] = True
            raise OSError("simulated response persistence loss")
        return real_mark_approved(*args, **kwargs)

    monkeypatch.setattr(ceremony._store, "mark_approved", lose_first_receipt)
    request = {
        "candidate_id": reviewed["candidate_id"],
        "candidate_digest": reviewed["candidate_digest"],
    }
    with pytest.raises(RuntimeSurfaceError) as failed_response:
        ceremony.approve(request, session_id="session-response-loss")
    assert failed_response.value.code is RuntimeSurfaceErrorCode.API_FAILURE

    retried = RuntimeProfileChangeService(surface_service=surface).approve(
        request,
        session_id="session-response-loss",
    )
    authority_path = runtime_user_data_root() / "authority" / "v4.sqlite3"
    with AuthorityStore(authority_path) as authority:
        record = authority.get_approval(retried["approval_id"])
        commits = [
            event
            for event in authority.audit_events()
            if event["event_type"] == "authority_records_committed"
            and any(
                item.get("record_id") == retried["approval_id"]
                for item in event["payload"].get("records", [])
            )
        ]
    assert record is not None
    assert record.digest == retried["approval_digest"]
    assert len(commits) == 1


def test_profile_approval_is_idempotent_across_processes(
    active_runtime, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        "core_runtime.pack_control_v4.resolve_profile_pack_set",
        lambda _pack_ids, **_bindings: active_runtime.resolved,
    )
    ceremony = RuntimeProfileChangeService(
        surface_service=RuntimeSurfaceService(
            snapshot_loader=lambda: active_runtime,
            catalog_loader=host_profile_catalog,
        )
    )
    resolved = ceremony.resolve(
        {
            "profile_id": "defaults",
            "expected_profile_revision": active_runtime.resolved.plan["profile_revision"],
            "expected_plan_digest": active_runtime.resolved.plan["plan_digest"],
            "desired_pack_ids": ["defaultspack"],
        },
        session_id="session-process-approval",
    )
    reviewed = ceremony.review(
        {
            "candidate_id": resolved["candidate_id"],
            "candidate_digest": resolved["candidate_digest"],
        },
        session_id="session-process-approval",
    )

    context = multiprocessing.get_context("spawn")
    results = context.Queue()
    processes = [
        context.Process(
            target=_approve_profile_process,
            args=(
                str(reviewed["candidate_id"]),
                str(reviewed["candidate_digest"]),
                "session-process-approval",
                results,
                str(_bundle_root()),
            ),
        )
        for _index in range(2)
    ]
    for process in processes:
        process.start()
    for process in processes:
        process.join(timeout=20)
        assert process.exitcode == 0
    outcomes = [results.get(timeout=2), results.get(timeout=2)]

    assert {item[0] for item in outcomes} == {"approved"}, outcomes
    assert len({item[1:] for item in outcomes}) == 1
    approval_id = outcomes[0][1]
    with AuthorityStore(runtime_user_data_root() / "authority" / "v4.sqlite3") as authority:
        commits = [
            event
            for event in authority.audit_events()
            if event["event_type"] == "authority_records_committed"
            and any(
                item.get("record_id") == approval_id for item in event["payload"].get("records", [])
            )
        ]
    assert len(commits) == 1
