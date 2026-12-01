"""Observe unchanged remote planning before stripping synthetic test keys.

No Rust is invoked. The original Host validator checks every full request before
its public fields and exact digest are recorded for a read-only native consumer.
"""

from __future__ import annotations

import argparse
from copy import deepcopy
import hashlib
import importlib
import json
from pathlib import Path
import sys
import tempfile
from typing import Any

from generate import (
    ROOT, RUNTIME_ROOT, _NetworkFence, _capture_sources, _verify_sources_unchanged,
)


def cases() -> list[dict[str, Any]]:
    """Keep source reads independent, including a Registry change between them."""
    base = {
        "connection_name": "fixture", "protocol": "openai-compatible",
        "endpoint": "https://provider.example/v1", "key_value": "synthetic-test-key-A",
    }
    state = {
        "version": "rumi.provider-registry.store.v1", "profile_id": "defaults",
        "revision": 5, "providers": {}, "migration": None,
    }
    stored = {
        "provider_instance_id": "provider.fixture", "adapter_id": "openai-compatible",
        "endpoint": base["endpoint"], "credential_handle": "credential:opaque-fixture",
        "model_access": {
            "version": "tobkiri.connection-model-access.v1",
            "mode": "explicit", "model_ids": ["model-a"],
        },
        "record_revision": 2,
    }
    existing = {**state, "providers": {"provider.fixture": stored}}
    rows = []

    def add(name: str, patch: dict[str, Any] | None = None,
            documents: list[Any] | None = None) -> None:
        rows.append({
            "id": name, "request": {**base, **(patch or {})},
            "documents": deepcopy(
                documents if documents is not None else [None, None]
            ),
        })

    add("openai-minimal")
    add("same-public-different-secret", {"key_value": "synthetic-test-key-B"})
    add("anthropic", {"protocol": "anthropic"})
    add("trailing-slash", {"endpoint": base["endpoint"] + "/"})
    add("empty-port", {"endpoint": "https://provider.example:/v1"})
    add("unicode-metadata", {
        "display_name": "ローカルで準備する接続", "catalog_provider_id": "openrouter",
    })
    add("unicode-endpoint", {"endpoint": "https://例え.example/v1"})
    add("audio-scopes", {"capabilities": [
        "ai.audio.speech", "ai.stream", "ai.audio.transcribe", "ai.generate",
    ]})
    add("anthropic-scopes", {
        "protocol": "anthropic", "capabilities": ["ai.stream", "ai.generate"],
    })
    add("existing-revision", documents=[state, state])
    add("existing-policy", documents=[existing, existing])
    add("changed-route-policy", {"endpoint": "https://other.example/v1"},
        [existing, existing])
    add("stale-second-read", documents=[state, {**state, "revision": 6}])
    add("disappeared-second-read", documents=[state, None])
    add("wrong-profile", documents=[{**state, "profile_id": "foreign"}])
    add("bad-store-version", documents=[{**state, "version": "other"}])
    add("invalid-providers", documents=[{**state, "providers": []}])
    add("invalid-record", documents=[{**state, "providers": {"provider.other": []}}])
    add("bad-second-record", documents=[state, {
        **state, "providers": {"provider.other": []},
    }])
    invalid_policy = deepcopy(existing)
    invalid_policy["providers"]["provider.fixture"]["model_access"] = {"mode": "all"}
    add("invalid-existing-policy", documents=[invalid_policy])
    return rows


def main() -> None:
    """Capture source-bound outcomes with no credentials, network or owner writes."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.output.exists():
        raise ValueError("observation output already exists")
    contents, sources = _capture_sources()
    producer = Path(__file__).resolve()
    producer_bytes = producer.read_bytes()
    sys.path.insert(0, str(RUNTIME_ROOT))
    observations = []
    with _NetworkFence() as network, tempfile.TemporaryDirectory(
        prefix="provider-public-prepare-",
    ) as scratch:
        configuration = importlib.import_module(
            "ecosystem.rumi_provider_registry_pack.runtime.configuration"
        )
        original = importlib.import_module(
            "ecosystem.rumi_provider_registry_pack.runtime.registry"
        )
        canonical = importlib.import_module("tobkiri_protocol.canonical")

        class ObservedRegistry(original.ProviderRegistry):
            """Install fixture observations, then call the unchanged physical reader."""

            def __init__(self, row: dict[str, Any]) -> None:
                super().__init__("defaults", user_data_root=Path(scratch) / row["id"])
                self.documents = row["documents"]
                self.read_count = 0
                self.write_count = 0

            def _read(self) -> dict[str, Any]:
                index = self.read_count
                self.read_count += 1
                document = self.documents[index]
                if document is None:
                    self.path.unlink(missing_ok=True)
                else:
                    self.root.mkdir(parents=True, exist_ok=True)
                    self.path.write_text(json.dumps(document), encoding="utf-8")
                before = self.path.read_bytes() if self.path.exists() else None
                try:
                    return super()._read()
                finally:
                    after = self.path.read_bytes() if self.path.exists() else None
                    if before != after:
                        raise AssertionError("original read changed its fixture")

            def _write(self, state: Any) -> None:
                self.write_count += 1
                raise AssertionError("preparation attempted an owner write")

        for row in cases():
            request = row["request"]
            validated = configuration.configuration_request(request)
            public = {
                key: value for key, value in validated.items() if key != "key_value"
            }
            digest = canonical.canonical_digest(request)
            assert request["key_value"] not in json.dumps(public, ensure_ascii=False)
            owner = ObservedRegistry(row)
            try:
                result = configuration.prepare_configuration(owner, request)
                outcome = {"result_json": json.dumps(
                    result, ensure_ascii=False, separators=(",", ":"),
                )}
            except (ValueError, RuntimeError, PermissionError) as error:
                outcome = {"error": {
                    "class": type(error).__name__, "message": str(error),
                }}
            assert owner.write_count == 0
            observations.append({
                "id": row["id"], "public_request": public, "request_digest": digest,
                "documents": row["documents"], "reads": owner.read_count,
                "owner_writes": owner.write_count, **outcome,
            })
        loaded = []
        for module in tuple(sys.modules.values()):
            path = getattr(module, "__file__", None)
            if path and Path(path).resolve().is_relative_to(RUNTIME_ROOT):
                relative = Path(path).resolve().relative_to(ROOT).as_posix()
                if relative not in contents:
                    raise ValueError(f"uncaptured source import: {relative}")
                loaded.append(relative)
        assert not network.attempts
    _verify_sources_unchanged(contents)
    assert producer.read_bytes() == producer_bytes
    document = {
        "schema": "io.tobkiri.original-provider-public-prepare.v1",
        "scope": "Host-validated public proposals; no execute or adoption proof",
        "capture_commit": "4a4b95ad8c3628eba0bf29022dffdc55c53258b3",
        "interpreter": {
            "version": sys.version, "implementation": sys.implementation.name,
        },
        "producer": {"path": producer.relative_to(ROOT).as_posix(),
                     "sha256": hashlib.sha256(producer_bytes).hexdigest()},
        "sources": sources, "loaded_sources": sorted(set(loaded)),
        "network_attempts": [], "cases": observations,
    }
    args.output.write_text(json.dumps(document, ensure_ascii=True, indent=2) + "\n")
    print(json.dumps({"cases": len(observations), "sources": len(sources)}))


if __name__ == "__main__":
    main()
