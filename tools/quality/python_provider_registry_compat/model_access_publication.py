"""Freeze the original locked Model Access save using synthetic private state.

This observes ProviderRegistry.set_model_access only. The original caller still
owns execute-time preparation, plan comparison, approval and publication custody.
Ordinary inputs use the original policy normalizer as after-plan DATA; explicit
negative cases exercise the save primitive's rejection order. No credential API,
secret material, real Profile or network service is used.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib
import json
import platform
import sys
import tempfile
from collections.abc import Mapping
from copy import deepcopy
from pathlib import Path
from typing import Any

from generate import (
    ROOT,
    RUNTIME_ROOT,
    _capture_sources,
    _NetworkFence,
    _verify_sources_unchanged,
)

CAPTURE_COMMIT = "4114651dbc97983696eafa40189e5462771ff4ca"
TIMESTAMP = "2026-12-01T12:34:56Z"
VERSION = "tobkiri.connection-model-access.v1"
CAPABILITY = "openrouter.official-filters.2026-10-07.v1"


def _json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def cases() -> list[dict[str, Any]]:
    """Keep raw documents separate from the original already-prepared policy."""
    stored = {
        "provider_instance_id": "provider.fixture",
        "adapter_id": "openai-compatible",
        "endpoint": "https://provider.example/v1",
        "credential_handle": "credential:synthetic-opaque-fixture",
        "created_at": "2000-01-01T00:00:00Z",
        "updated_at": "2001-01-01T00:00:00Z",
        "record_revision": 3,
        "metadata": {"catalog_provider_id": "fixture"},
        "model_access": {"version": VERSION, "mode": "explicit", "model_ids": []},
    }
    state = {
        "version": "rumi.provider-registry.store.v1",
        "profile_id": "defaults",
        "revision": 4,
        "providers": {"provider.fixture": stored},
        "migration": None,
    }
    policy = {
        "version": VERSION,
        "mode": "explicit",
        "model_ids": ["vendor/b", "vendor/a", "vendor/b"],
    }
    rows: list[dict[str, Any]] = []

    def add(
        name: str,
        *,
        document: Any = state,
        raw: str | None = None,
        submitted: Any = policy,
        expected: Any = 4,
        identifier: str = "provider.fixture",
        eligible: bool = True,
        normalize: bool = True,
        error: str | None = None,
        clock: int = 1,
    ) -> None:
        rows.append(
            dict(
                id=name,
                document=deepcopy(document),
                raw=raw,
                submitted=deepcopy(submitted),
                expected=expected,
                identifier=identifier,
                eligible=eligible,
                normalize=normalize,
                error=error,
                clock=clock,
            )
        )

    add("ordinary-explicit-normalized-after-plan")
    add(
        "all-models-normalized-after-plan",
        submitted={"version": VERSION, "mode": "all"},
    )
    add("same-policy-still-writes", submitted=stored["model_access"])
    local = deepcopy(state)
    local["providers"]["provider.fixture"].update(
        endpoint="http://127.0.0.1:8080/v1",
        credential_handle=None,
    )
    add("local-connection-preserves-keyless-route", document=local)
    official = deepcopy(state)
    official["providers"]["provider.fixture"].update(
        endpoint="https://openrouter.ai/api/v1",
        metadata={"catalog_provider_id": "openrouter"},
    )
    native = {
        "version": VERSION,
        "mode": "all",
        "native_filters": {
            "revision": CAPABILITY,
            "routing": {"max_price": {"prompt": "1.000000", "completion": 0}},
        },
    }
    add(
        "official-openrouter-normalized-capability-policy",
        document=official,
        submitted=native,
    )
    add(
        "foreign-endpoint-rejects-native-policy",
        submitted=native,
        normalize=False,
        error="ValueError",
        clock=0,
    )
    for name, revision in (("boolean", True), ("float", 1.0)):
        altered = deepcopy(state)
        altered["revision"] = revision
        add(f"raw-{name}-store-revision", document=altered, expected=1)
    wide = deepcopy(state)
    wide["extra"] = {"wide": 10**100, "negative_zero": -0.0, "unicode": "日本語 🌱"}
    wide["providers"]["provider.fixture"]["record_revision"] = 10**80
    add("wide-untouched-data-and-record-revision", document=wide)
    add(
        "duplicate-store-revision-last-value-wins",
        raw=_json(state).replace('"revision":4', '"revision":99,"revision":4'),
    )
    add(
        "stale-before-target-and-policy",
        expected=3,
        submitted={"invalid": True},
        normalize=False,
        error="ProviderRegistryConflict",
        clock=0,
    )
    add(
        "absent-document-missing-target",
        document=None,
        expected=0,
        error="KeyError",
        clock=0,
    )
    missing = deepcopy(state)
    missing["providers"] = {}
    add(
        "missing-target-before-invalid-policy",
        document=missing,
        submitted={"invalid": True},
        normalize=False,
        error="KeyError",
        clock=0,
    )
    add(
        "invalid-policy-at-current-revision",
        submitted={"version": "future", "mode": "all"},
        normalize=False,
        error="ValueError",
        clock=0,
    )
    invalid = deepcopy(state)
    invalid["providers"]["unrelated"] = []
    add(
        "invalid-unrelated-record-before-cas",
        document=invalid,
        expected=3,
        error="ValueError",
        clock=0,
    )
    invalid = deepcopy(state)
    invalid["profile_id"] = "foreign"
    add("foreign-document-profile", document=invalid, error="ValueError", clock=0)
    mismatch = deepcopy(state)
    mismatch["providers"] = {"other-key": stored}
    add(
        "record-id-does-not-repair-dictionary-key",
        document=mismatch,
        error="KeyError",
        clock=0,
    )
    malformed = deepcopy(state)
    malformed["providers"]["provider.fixture"]["record_revision"] = "invalid"
    add("malformed-record-revision-after-clock", document=malformed, error="ValueError")
    string_revision = deepcopy(state)
    string_revision["revision"] = "4"
    add(
        "string-store-revision-after-clock", document=string_revision, error="TypeError"
    )
    add(
        "corrupted-json-requires-owner-before-clock",
        raw="{",
        eligible=False,
        error="JSONDecodeError",
        clock=0,
    )
    nonfinite = deepcopy(state)
    nonfinite["extra"] = {"legacy_nonfinite": float("nan")}
    add(
        "nonfinite-document-requires-original-owner", document=nonfinite, eligible=False
    )
    nonfinite_policy = deepcopy(native)
    nonfinite_policy["native_filters"]["routing"]["max_price"]["prompt"] = float("nan")
    add(
        "nonfinite-policy-rejection-before-clock",
        document=official,
        submitted=nonfinite_policy,
        normalize=False,
        eligible=False,
        error="ValueError",
        clock=0,
    )
    return rows


def capture() -> dict[str, Any]:
    """Observe exact source results, physical owner writes and clock ordering."""
    contents, sources = _capture_sources()
    sys.path.insert(0, str(RUNTIME_ROOT))
    original = importlib.import_module(
        "ecosystem.rumi_provider_registry_pack.runtime.registry"
    )
    outcomes = []
    with _NetworkFence() as network, tempfile.TemporaryDirectory(
        prefix="provider-model-access-"
    ) as scratch:
        for row in cases():
            owner = original.ProviderRegistry(
                "defaults", user_data_root=Path(scratch) / row["id"]
            )
            owner.root.mkdir(parents=True, exist_ok=True)
            policy = row["submitted"]
            if row["normalize"]:
                # The original execute caller passes this normalized plan policy.
                # This step neither reads the owner nor observes its clock.
                connection = row["document"]
                connection = (
                    connection["providers"].get("provider.fixture")
                    if isinstance(connection, dict)
                    else None
                )
                policy = original.normalize_model_access(
                    policy, connection=connection or {}
                )
            document = (
                row["raw"]
                if row["raw"] is not None
                else (_json(row["document"]) if row["document"] is not None else None)
            )
            if document is not None:
                owner.path.write_text(document, encoding="utf-8")
            before = owner.path.read_bytes() if owner.path.exists() else None
            reads = writes = 0
            clocks: list[str] = []
            read, write, now = owner._read, owner._write, original._now

            def observed_read() -> dict[str, Any]:
                nonlocal reads
                reads += 1
                return read()

            def observed_write(state: Mapping[str, Any]) -> None:
                nonlocal writes
                writes += 1
                return write(state)

            def clock() -> str:
                clocks.append(TIMESTAMP)
                return clocks[-1]

            owner._read, owner._write, original._now = (
                observed_read,
                observed_write,
                clock,
            )
            try:
                result = owner.set_model_access(
                    row["identifier"],
                    policy,
                    expected_revision=row["expected"],
                )
                outcome = {
                    "status": "ok",
                    "owner_result": _json(result),
                    "document": owner.path.read_text(encoding="utf-8"),
                }
            except Exception as error:
                outcome = {
                    "status": "error",
                    "class": type(error).__name__,
                    "message": str(error),
                    "args": list(error.args),
                }
            finally:
                original._now = now
            after = owner.path.read_bytes() if owner.path.exists() else None
            assert reads == 1 and len(clocks) == row["clock"], row["id"]
            if row["error"] is None:
                assert outcome["status"] == "ok" and writes == 1, row["id"]
            else:
                assert (
                    outcome["status"] == "error" and outcome["class"] == row["error"]
                ), row["id"]
                assert writes == 0 and before == after, row["id"]
            outcomes.append(
                {
                    "id": row["id"],
                    "profile": "defaults",
                    "provider_instance_id": row["identifier"],
                    "policy": _json(policy),
                    "expected_revision": _json(row["expected"]),
                    "document": document,
                    "native_eligible": row["eligible"],
                    "reads": reads,
                    "writes": writes,
                    "clock": clocks,
                    "outcome": outcome,
                }
            )
        assert network.attempts == []
    _verify_sources_unchanged(contents)
    producer = Path(__file__).resolve()
    return {
        "format": "tobkiri.provider-model-access-publication.python.v1",
        "capture_commit": CAPTURE_COMMIT,
        "python_version": platform.python_version(),
        "sources": sources,
        "producer": {
            "path": producer.relative_to(ROOT).as_posix(),
            "sha256": hashlib.sha256(producer.read_bytes()).hexdigest(),
        },
        "scope": (
            "Registry.set_model_access only after original execute validation; "
            "no approval, credential, physical publication custody or complete "
            "execute equivalence"
        ),
        "network_attempts": [],
        "cases": outcomes,
    }


def main() -> None:
    """Capture new frozen evidence or verify its deterministic source replay."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument(
        "--check",
        action="store_true",
        help="Recapture and compare exact frozen evidence without writing",
    )
    args = parser.parse_args()
    if args.output.exists() and not args.check:
        raise ValueError("frozen output must be a new path")
    encoded = (json.dumps(capture(), ensure_ascii=True, indent=2) + "\n").encode(
        "utf-8"
    )
    if args.check:
        if args.output.read_bytes() != encoded:
            raise ValueError("frozen Model Access publication evidence differs")
    else:
        args.output.write_bytes(encoded)
    data = json.loads(encoded)
    print(
        json.dumps(
            {
                "cases": len(data["cases"]),
                "sources": len(data["sources"]),
                "sha256": hashlib.sha256(encoded).hexdigest(),
                "checked": args.check,
            }
        )
    )


if __name__ == "__main__":
    main()
