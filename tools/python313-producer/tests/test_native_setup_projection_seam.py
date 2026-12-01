"""Registered Setup projection requests stay bound to the admitted catalog."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

PRODUCER = Path(__file__).resolve().parents[1]
REPOSITORY = PRODUCER.parents[1]
sys.path.insert(0, str(PRODUCER))
sys.path.insert(0, str(REPOSITORY / "packs/local.ai-tool-bridge-ordered-python"))

import ordered_json_v2 as wire  # noqa: E402
from harness_native.native_path import PathBridge  # noqa: E402
from harness_native.value_graph import Scope, UnsupportedValue  # noqa: E402


def _reply(request: dict, result: dict) -> str:
    return wire.dumps({
        "format": "io.tobkiri.native-inspection-response.v1",
        "scope": request["scope"],
        "result": result,
    })


def test_registered_setup_projection_request_uses_exact_root_and_selected_pins() -> None:
    scope = Scope(1, 2, 3, 4)
    pin = "sha256:" + "a" * 64
    digest = "sha256:" + "b" * 64
    selections = [
        {
            "projection_id": "example.pack-content",
            "kind": "profile_content",
            "artifact_root": "content",
            "source_pack_id": "example.echo",
            "source_artifact_digest": None,
        },
        {
            "projection_id": "example.neutral-content",
            "kind": "ui_projection",
            "artifact_root": "profile_projections/example.neutral",
        },
    ]
    rows = [
        {
            "projection_id": "example.neutral-content",
            "kind": "ui_projection",
            "artifact_root": "profile_projections/example.neutral",
            "content_digest": digest,
            "file_count": 1,
        },
        {
            "projection_id": "example.pack-content",
            "kind": "profile_content",
            "artifact_root": "content",
            "content_digest": digest,
            "file_count": 1,
            "source_pack_id": "example.echo",
            "source_artifact_digest": pin,
        },
    ]
    requests = []

    def inspect(payload: str) -> str:
        request = wire.loads(payload)
        requests.append(request)
        return _reply(request, {"kind": "setup-projections", "rows": rows})

    bridge = PathBridge(
        scope,
        "posix",
        inspect,
        os_flags={"O_RDONLY": 0},
    )
    root = bridge.bind("catalog-root", "/catalog")
    resolved = bridge._resolve_catalog(
        lambda: bridge._resolve_setup_projection_rows(
            selections, {"example.echo": pin},
        ),
        root,
        None,
        _setup_projections=True,
    )

    assert resolved == rows
    assert requests == [{
        "format": "io.tobkiri.native-catalog-request.v1",
        "scope": scope.wire(),
        "target": {"binding": "catalog-root", "steps": []},
        "operation": "resolve-setup-projections",
        "args": [],
    }]
    assert bridge._resolver_setup_projections is False
    assert bridge._resolver_catalog_root is None


def test_setup_projection_rows_reject_a_pack_pin_that_differs_from_the_resolver() -> None:
    selections = [{
        "projection_id": "example.pack-content",
        "kind": "profile_content",
        "artifact_root": "content",
        "source_pack_id": "example.echo",
    }]
    rows = [{
        "projection_id": "example.pack-content",
        "kind": "profile_content",
        "artifact_root": "content",
        "content_digest": "sha256:" + "b" * 64,
        "file_count": 1,
        "source_pack_id": "example.echo",
        "source_artifact_digest": "sha256:" + "c" * 64,
    }]

    with pytest.raises(UnsupportedValue, match="Pack pin differs"):
        PathBridge._check_setup_projection_rows(
            selections, {"example.echo": "sha256:" + "a" * 64}, rows,
        )


def test_setup_projection_rows_reject_drift_from_an_already_resolved_selection() -> None:
    source = {
        "projection_id": "example.neutral-content",
        "kind": "ui_projection",
        "artifact_root": "profile_projections/example.neutral",
        "content_digest": "sha256:" + "b" * 64,
        "file_count": 1,
    }
    row = {**source, "content_digest": "sha256:" + "c" * 64}

    with pytest.raises(UnsupportedValue, match="differs from its source"):
        PathBridge._check_setup_projection_rows([source], {}, [row])


def test_setup_projection_error_uses_the_fixed_guest_fallback() -> None:
    scope = Scope(1, 2, 3, 4)

    def inspect(payload: str) -> str:
        request = wire.loads(payload)
        return _reply(request, {"kind": "setup-projections-error"})

    bridge = PathBridge(
        scope,
        "posix",
        inspect,
        os_flags={"O_RDONLY": 0},
    )
    root = bridge.bind("catalog-root", "/catalog")

    with pytest.raises(UnsupportedValue, match="Setup projection resolution is unavailable"):
        bridge._resolve_catalog(
            lambda: bridge._resolve_setup_projection_rows([], {}),
            root,
            None,
            _setup_projections=True,
        )
