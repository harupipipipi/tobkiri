"""Freeze the actual post-ACK ProviderRegistry.save owner in private temporary state.

No credential API, API key, real profile or network service is used. Prepared
public records come from the original prepare_save; the caller-checked opaque
ACK handle is then installed exactly as execute_configuration does.
"""
from __future__ import annotations

import argparse
from copy import deepcopy
import hashlib
import importlib
import json
from pathlib import Path
import platform
import sys
import tempfile
from typing import Any

from generate import ROOT, RUNTIME_ROOT, _NetworkFence, _capture_sources, _verify_sources_unchanged


def _json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def cases() -> list[dict[str, Any]]:
    endpoint = "https://provider.example/v1"
    state = {"version": "rumi.provider-registry.store.v1", "profile_id": "defaults",
             "revision": 4, "providers": {}, "migration": None,
             "extra": {"wide": 10**80, "float": -0.0, "unicode": "日本語 🌱"}}
    stored = {"provider_instance_id": "provider.fixture", "adapter_id": "openai-compatible",
              "endpoint": endpoint, "credential_handle": "credential:prior-opaque",
              "created_at": "2000-01-01T00:00:00Z", "record_revision": 3, "metadata": {"catalog_provider_id": "fixture"},
              "model_access": {"version": "tobkiri.connection-model-access.v1", "mode": "explicit", "model_ids": []}}
    existing = deepcopy(state)
    existing["providers"]["provider.fixture"] = stored
    rows: list[dict[str, Any]] = []

    def add(name: str, *, before: Any = None, after: Any = None,
            protocol: str = "openai-compatible", handle: str = "credential:ack-opaque",
            expected: Any = None, raw: str | None = None, eligible: bool = True,
            prepared_patch: dict[str, Any] | None = None, duplicate_prepared: bool = False,
            host_read_denied: bool = False) -> None:
        rows.append(dict(name=name, before=deepcopy(before), after=deepcopy(after), protocol=protocol,
                         handle=handle, expected=expected, raw=raw, eligible=eligible,
                         prepared_patch=prepared_patch, duplicate_prepared=duplicate_prepared,
                         host_read_denied=host_read_denied))

    add("openai-absent-create")
    add("anthropic-absent-create", protocol="anthropic")
    add("existing-empty-create", before=state, after=state)
    add("same-id-replaces-and-retains-policy-created-time", before=existing, after=existing)
    revision = deepcopy(existing)
    revision["conversations_opaque"] = [True, 10**100]
    revision["providers"]["provider.fixture"]["record_revision"] = 10**70
    add("wide-record-and-store-data", before=revision, after=revision)
    old = deepcopy(existing)
    old["providers"]["provider.fixture"]["created_at"] = 0
    add("false-created-time-uses-save-clock", before=old, after=old)
    duplicated = deepcopy(state)
    duplicated["providers"]["provider.other"] = {**stored, "provider_instance_id": "provider.other", "credential_handle": "credential:ack-opaque"}
    add("duplicate-endpoint-and-handle-across-identities-accepted", before=duplicated, after=duplicated)
    add("duplicate-prepared-json-key-last-value-wins", duplicate_prepared=True)
    raw = _json(state).replace('"revision":4', '"revision":99,"revision":4')
    add("duplicate-stored-json-revision-last-value-wins", before=state, raw=raw)
    stale = deepcopy(state)
    stale["revision"] = 5
    add("stale-after-ack", before=state, after=stale)
    coerced_revision = deepcopy(state)
    coerced_revision["revision"] = "4"
    add("stored-string-revision-fails-after-clock", before=state, after=coerced_revision)
    bad_record_revision = deepcopy(existing)
    bad_record_revision["providers"]["provider.fixture"]["record_revision"] = "invalid"
    add("invalid-record-revision-fails-after-clock", before=existing, after=bad_record_revision)

    for name, field, value in [("foreign-store-profile", "profile_id", "foreign"),
                                ("invalid-store-version", "version", "other"),
                                ("invalid-store-providers", "providers", [])]:
        invalid = deepcopy(state)
        invalid[field] = value
        add(name, before=state, after=invalid)
    invalid = deepcopy(state)
    invalid["providers"]["broken"] = []
    add("invalid-unrelated-stored-record", before=state, after=invalid)
    invalid = deepcopy(existing)
    invalid["providers"]["provider.fixture"]["model_access"] = {"mode": "all"}
    add("invalid-unrelated-policy", before=state, after=invalid)
    invalid = deepcopy(existing)
    invalid["providers"]["provider.fixture"]["endpoint"] = "http://provider.example/v1"
    add("credentialed-stored-http-endpoint", before=state, after=invalid)
    add("invalid-prepared-enabled", prepared_patch={"enabled": 1})
    add("invalid-prepared-http-endpoint", prepared_patch={"endpoint": "http://provider.example/v1"})
    add("malformed-raw-json-requires-owner", raw="{", eligible=False)
    nonfinite = deepcopy(state)
    nonfinite["extra"]["float"] = float("nan")
    add("legacy-nonfinite-document-requires-owner", before=state, after=nonfinite, eligible=False)
    add("coercible-string-expected-requires-owner", before=state, after=state, expected="4", eligible=False)
    add("foreign-metadata-domain-requires-owner", prepared_patch={"metadata": {"label": "public but outside configuration preparation"}}, eligible=False)
    add("physical-read-denied-remains-host-failure", before=state, after=state, eligible=False, host_read_denied=True)
    return rows


def capture() -> dict[str, Any]:
    contents, sources = _capture_sources()
    sys.path.insert(0, str(RUNTIME_ROOT))
    original = importlib.import_module("ecosystem.rumi_provider_registry_pack.runtime.registry")
    outcomes = []
    with _NetworkFence() as network, tempfile.TemporaryDirectory(prefix="provider-remote-publication-") as scratch:
        for row in cases():
            owner = original.ProviderRegistry("defaults", user_data_root=Path(scratch) / row["name"])
            owner.root.mkdir(parents=True, exist_ok=True)
            if row["before"] is not None:
                owner.path.write_text(_json(row["before"]), encoding="utf-8")
            revision = row["before"]["revision"] if row["before"] is not None else 0
            raw_record = {"provider_instance_id": "provider.fixture", "adapter_id": row["protocol"],
                          "endpoint": "https://provider.example/v1", "credential_handle": None,
                          "display_name": "接続 🌱", "metadata": {"catalog_provider_id": "fixture"}}
            prepared = owner.prepare_save(raw_record, expected_revision=revision)
            prepared.update(row["prepared_patch"] or {})
            prepared_json = _json(prepared)
            if row["duplicate_prepared"]:
                prepared_json = prepared_json.replace('"display_name":', '"display_name":"first","display_name":')
                prepared = json.loads(prepared_json)
            expected = revision if row["expected"] is None else row["expected"]
            document = row["raw"] if row["raw"] is not None else (_json(row["after"]) if row["after"] is not None else None)
            if document is None:
                owner.path.unlink(missing_ok=True)
            else:
                owner.path.write_text(document, encoding="utf-8")
            before_bytes = owner.path.read_bytes() if owner.path.exists() else None
            clocks: list[str] = []
            reads = writes = 0
            read, write, now = owner._read, owner._write, original._now

            def observed_read():
                nonlocal reads
                reads += 1
                return read()

            def observed_write(state):
                nonlocal writes
                writes += 1
                return write(state)

            def clock():
                clocks.append("2026-12-01T12:34:56Z")
                return clocks[-1]

            owner._read, owner._write, original._now = observed_read, observed_write, clock
            if row["host_read_denied"]:
                owner.path.chmod(0)
            record = {**prepared, "credential_handle": row["handle"]}
            outcome: dict[str, Any]
            try:
                result = owner.save(record, expected_revision=expected)
                outcome = {"status": "ok", "owner_result": _json(result),
                           "document": owner.path.read_text(encoding="utf-8")}
            except Exception as error:
                outcome = {"status": "error", "class": type(error).__name__,
                           "message": str(error).replace(scratch, "<private-fixture>"),
                           "args": list(error.args)}
            finally:
                original._now = now
                if owner.path.exists():
                    owner.path.chmod(0o600)
            after_bytes = owner.path.read_bytes() if owner.path.exists() else None
            if outcome["status"] == "error":
                assert before_bytes == after_bytes, row["name"]
            if row["host_read_denied"]:
                assert outcome["status"] == "error" and outcome["class"] == "PermissionError"
            outcomes.append({"id": row["name"], "profile": "defaults", "prepared_record": prepared_json,
                             "credential_handle": row["handle"], "expected_revision": _json(expected),
                             "document": document, "native_eligible": row["eligible"],
                             "host_read_failure": row["host_read_denied"], "reads": reads,
                             "writes": writes, "clock": clocks, "outcome": outcome})
        assert network.attempts == []
    _verify_sources_unchanged(contents)
    return {"format": "tobkiri.provider-remote-publication.python.v1", "capture_commit": "f3b7619e68ef6fcd5f0d71056f74bdbf11a88f63",
            "python_version": platform.python_version(), "sources": sources,
            "producer": {"path": Path(__file__).resolve().relative_to(ROOT).as_posix(), "sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest()},
            "scope": "post-checked-ACK Registry.save only; no credential creation, publication, compensation or approval equivalence",
            "network_attempts": [], "cases": outcomes}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    assert not args.output.exists(), "frozen output must be a new path"
    data = capture()
    args.output.write_text(json.dumps(data, ensure_ascii=True, indent=2) + "\n")
    print(json.dumps({"cases": len(data["cases"]), "sources": len(data["sources"]),
                      "sha256": hashlib.sha256(args.output.read_bytes()).hexdigest()}))


if __name__ == "__main__":
    main()
