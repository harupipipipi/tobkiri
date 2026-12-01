"""Generate independent SQLite inputs and observations for the original policy guard."""

from __future__ import annotations

import argparse
import ast
import json
import shutil
import sqlite3
import subprocess
import sys
from contextlib import closing
from dataclasses import asdict, replace
from importlib import import_module
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

from original_authority_reference import CLOCK, ORIGINAL_HEAD, write_json


FORMAT = "io.tobkiri.original-policy-derived-guard.v1"
DB = Path("authority/v4.sqlite3")
SELECTION = "action-approval-policy-selection-v1-" + "a" * 64
GRANT = "policy-derived-v1-" + "a" * 64 + "-" + "b" * 64
RECEIPT = "fixture-root-receipt"
EFFECT = "fixture-pending-effect"
REQUEST = "sha256:" + "c" * 64
KIND = "native_selected_policy_exact_v1"
FULL_SOURCES = (
    "core_runtime/authority/policy_consumed_selection.py",
    "core_runtime/authority/policy_derived_store.py",
    "core_runtime/authority/store_contracts.py",
    "core_runtime/authority/v4_models.py",
    "tobkiri_protocol/canonical.py",
    "tests/approval_policy_fixture.py",
    "tests/test_policy_exact_grant_kernel.py",
    "tobkiri_host/action_approval_policy.py",
    "tobkiri_host/committed_selection_receipt.py",
)
STORE_SOURCE = "core_runtime/authority/v4_store.py"
STORE_METHODS = {
    "_append_audit",
    "_apply_pending_effect_update",
    "_connection",
    "_decrypt",
    "_decrypt_payload",
    "_get_record",
    "_insert_record",
    "_is_revoked",
    "_validated_pending_effect_payload",
    "get_approval",
    "get_domain",
    "get_grant",
    "get_host_pending_effect",
    "get_interactive_approval_decision",
    "get_interactive_approval_request",
    "get_lease",
    "grant_usage",
    "is_revoked",
    "resolve_authenticated_session",
    "security_epoch",
}
LIFECYCLE_SOURCE = "tests/test_authority_v4_lifecycle.py"
LIFECYCLE_CLASSES = {"_Harness", "_MutableClock"}


def git(root: Path, *args: str) -> bytes:
    """Read identified Git objects in the source checkout."""
    return subprocess.check_output(["git", "-C", str(root), *args])


def class_methods(source: bytes, owner: str, methods: set[str]) -> dict[str, str]:
    """Compare complete selected methods while ignoring unrelated ones."""
    definition = next(
        node
        for node in ast.parse(source).body
        if isinstance(node, ast.ClassDef) and node.name == owner
    )
    return {
        node.name: ast.dump(node)
        for node in definition.body
        if isinstance(node, ast.FunctionDef) and node.name in methods
    }


def lifecycle_classes(source: bytes) -> dict[str, str]:
    """Extract the fixed-clock lifecycle fixture and its clock."""
    return {
        node.name: ast.dump(node)
        for node in ast.parse(source).body
        if isinstance(node, ast.ClassDef) and node.name in LIFECYCLE_CLASSES
    }


def verified_source(root: Path, allow_equivalent: bool) -> tuple[Path, str]:
    """Verify original guard source before importing or preparing any case."""
    head = git(root, "rev-parse", "HEAD").decode().strip()
    if head != ORIGINAL_HEAD and not allow_equivalent:
        raise ValueError(
            "pinned original checkout required (or use --allow-equivalent-source)"
        )
    runtime = root / "tobkiri_runtime"
    for relative in FULL_SOURCES:
        expected = git(root, "show", f"{ORIGINAL_HEAD}:tobkiri_runtime/{relative}")
        if (runtime / relative).read_bytes() != expected:
            raise ValueError(f"source differs from original: {relative}")
    for relative, owner, names in (
        (STORE_SOURCE, "AuthorityStore", STORE_METHODS),
        (
            "core_runtime/authority/policy_exact_grant.py",
            "PolicyExactGrantKernel",
            {"_root"},
        ),
    ):
        expected = git(root, "show", f"{ORIGINAL_HEAD}:tobkiri_runtime/{relative}")
        methods = class_methods(expected, owner, names)
        actual = class_methods((runtime / relative).read_bytes(), owner, names)
        if methods.keys() != names or actual != methods:
            raise ValueError(f"original {owner} methods differ")
    expected = git(root, "show", f"{ORIGINAL_HEAD}:tobkiri_runtime/{LIFECYCLE_SOURCE}")
    classes = lifecycle_classes(expected)
    if (
        classes.keys() != LIFECYCLE_CLASSES
        or lifecycle_classes((runtime / LIFECYCLE_SOURCE).read_bytes()) != classes
    ):
        raise ValueError("original lease lifecycle fixtures differ")
    return runtime, head


def seeded_case(store: Any, name: str, digest: Any, lease: Any = None) -> None:
    """Persist canonical snapshots through the real AuthorityStore."""
    receipt = {
        "effect_id": RECEIPT,
        "state": "committed_selection",
        "root_native_request": "fixture-native-request",
        "capture": {"context": {"security_epoch": store.security_epoch}},
    }
    entry = {
        "authorization_kind": KIND,
        "state": "settled",
        "root_receipt_id": RECEIPT,
        "root_receipt_digest": digest(receipt),
        "root_native_request": receipt["root_native_request"],
        "root_expires_at": CLOCK if name == "root-expired" else CLOCK + 60,
        "root_revocation_targets": [["grant", "fixture-root-grant"]],
        "retained_operation": {"context": {"request_digest": REQUEST}},
    }
    effect = {
        "effect_id": EFFECT,
        "expires_at": CLOCK + 60,
        "state": "approved",
        "authorization_kind": KIND,
        "policy_plan": {"selection_id": SELECTION},
        "prepared": {"request_digest": REQUEST},
        "policy_derived_grant_id": GRANT,
    }
    if name.startswith("effect-"):
        entry["pending_effect_id"] = EFFECT
    if name == "provenance-unsettled":
        entry["state"] = "prepared"
    if name == "root-request-changed":
        entry["root_native_request"] = "unrelated-request"
    if name.startswith("parent-"):
        entry["parent_lease_id"] = lease.lease_id if lease else "unavailable-parent"
    if name.startswith("review-"):
        entry["review_transport_lease_id"] = (
            lease.lease_id if lease else "unavailable-review"
        )
        entry["review_transport_request_digest"] = (
            lease.request_digest
            if lease and name != "review-request-changed"
            else "unrelated-request"
        )
        entry["review_evidence_expires_at"] = (
            CLOCK if name == "review-evidence-expired" else CLOCK + 60
        )
    if name in {"effect-claimed", "effect-claimed-settling", "effect-grant-changed"}:
        effect["state"] = "claimed"
    if name in {"effect-dispatched", "effect-succeeded", "effect-cancelled"}:
        effect["state"] = name.removeprefix("effect-")
    if name == "effect-grant-changed":
        effect["policy_derived_grant_id"] = "unrelated-grant"
    if name == "effect-request-changed":
        effect["prepared"] = {"request_digest": "unrelated-request"}
    if name == "effect-selection-changed":
        effect["policy_plan"] = {"selection_id": "unrelated-selection"}
    if name == "effect-expired":
        effect["expires_at"] = CLOCK
    if name == "effect-kind-changed":
        effect["authorization_kind"] = "unrelated-kind"
    if name == "effect-approved-settling":
        del effect["policy_derived_grant_id"]

    if name not in {"ordinary", "locator-malformed", "selection-missing"}:
        entries = {} if name == "provenance-missing" else {GRANT: entry}
        store.create_host_pending_effect(
            SELECTION,
            {
                "effect_id": SELECTION,
                "state": "selected",
                "policy_derived_grants": entries,
            },
        )
    if name != "root-missing":
        store.create_host_pending_effect(RECEIPT, receipt)
    if name.startswith("effect-") and name != "effect-missing":
        store.create_host_pending_effect(EFFECT, effect)
    if name in {"root-cancelled", "root-replaced"}:
        changed = (
            {"state": "cancelled"} if name == "root-cancelled" else {"replaced": True}
        )
        store.compare_and_swap_host_pending_effect(
            RECEIPT, expected_revision=1, payload={**receipt, **changed}
        )
    if name in {
        "root-authentication",
        "selection-authentication",
        "effect-authentication",
    }:
        identifier = {
            "root-authentication": RECEIPT,
            "selection-authentication": SELECTION,
            "effect-authentication": EFFECT,
        }[name]
        with store._connection() as connection:
            connection.execute(
                "UPDATE host_pending_effects SET payload_digest=? WHERE effect_id=?",
                ("sha256:" + "0" * 64, identifier),
            )
    if name == "root-stale-epoch":
        store.advance_security_epoch("policy guard fixture")
    if name in {"root-target-revoked", "root-global-revoked", "root-unrelated-revoked"}:
        kind = "global" if name == "root-global-revoked" else "grant"
        identifier = (
            "unrelated-grant"
            if name == "root-unrelated-revoked"
            else "fixture-root-grant"
        )
        store.revoke(
            target_kind=kind, target_id=identifier, reason="policy guard fixture"
        )
    if name in {"parent-authentication", "review-authentication"}:
        with store._connection() as connection:
            connection.execute(
                "UPDATE invocation_leases SET lease_digest=? WHERE lease_id=?",
                ("sha256:" + "0" * 64, lease.lease_id),
            )
    if name in {"parent-revoked", "review-revoked"}:
        store.revoke(
            target_kind="provider_authority",
            target_id=lease.provider_authority_id,
            reason="policy guard lease fixture",
        )
        if name == "parent-revoked":
            # Cover a dispatched historical marker alongside its revocation.
            # The contemporary revoke operation also advances the marker.
            with store._connection() as connection:
                connection.execute(
                    "UPDATE invocation_leases SET state=? WHERE lease_id=?",
                    ("dispatched", lease.lease_id),
                )


def copy_store(store: Any, database: Path, *, close: bool = True) -> None:
    """Capture committed database pages with the original key and private modes."""
    if close:
        store.close()
    with closing(sqlite3.connect(store.path)) as live:
        with closing(sqlite3.connect(database)) as copy:
            live.backup(copy)
    database.chmod(0o600)
    shutil.copy2(store.key_path, database.with_suffix(".key"))
    shutil.copy2(
        store.path.with_name(f".{store.path.name}.lifecycle.lock"),
        database.with_name(f".{database.name}.lifecycle.lock"),
    )


def genuine_selection(database: Path) -> str:
    """Capture the actual original bounded selection and exact grant lifecycle."""
    from pytest import MonkeyPatch

    from core_runtime.host_contract import bind_host_contract
    from tests.test_interactive_approval_v4 import _CONTRACT
    from tests.test_policy_exact_grant_kernel import fixture_operation

    with (
        TemporaryDirectory(dir=database.parent) as working,
        MonkeyPatch.context() as patch,
    ):
        with bind_host_contract(_CONTRACT):
            fixture, kernel, _, selection, operation = fixture_operation(
                Path(working), patch, "full"
            )
            store = fixture.harness.store
            try:
                grant = kernel.derive_exact_operation_grant(selection, operation)
                copy_store(store, database)
            finally:
                fixture.broker.close()
                store.close()
    return grant.grant_id


def genuine_lease(database: Path, name: str) -> Any:
    """Issue real AuthorityKernel leases and capture their transactional state."""
    from pytest import MonkeyPatch

    from core_runtime.authority.v4_models import LeaseState, authority_digest
    from tests import test_authority_v4_lifecycle as lifecycle

    expired = name in {"parent-expired", "review-transport-expired"}
    start = CLOCK - 10 if expired else CLOCK
    with (
        TemporaryDirectory(dir=database.parent) as working,
        MonkeyPatch.context() as patch,
    ):
        clock = lifecycle._MutableClock
        patch.setattr(lifecycle, "_MutableClock", lambda: clock(start))
        harness = lifecycle._Harness(Path(working))
        with harness.store as store:
            context = harness.context()
            issued = harness.kernel.authorize(context, harness.scope)
            if name == "parent-not-dispatched":
                lease, _ = store.get_lease(issued.lease_id)
            else:
                lease = harness.kernel.dispatch(
                    issued.lease_token,
                    target_domain_id=context.target_domain_id,
                    target_boot_epoch=context.target_boot_epoch,
                    request_digest=context.request_digest,
                )
                if name.startswith("review-") and name != "review-not-committed":
                    harness.kernel.finish(
                        lease.lease_id,
                        state=LeaseState.COMMITTED,
                        outcome_digest=authority_digest({"fixture": "reviewed"}),
                    )
            if expired and lease.expires_at != CLOCK:
                raise AssertionError(
                    "lease expiry must exactly equal the observation clock"
                )
            copy_store(store, database)
    return lease


def observe(
    store: Any, grant_id: str, settling: bool, denied: type, store_error: type
) -> dict[str, str]:
    """Call the original guard in one read-only transaction."""
    with store._connection() as connection:
        connection.execute("PRAGMA query_only=ON")
        connection.execute("BEGIN")
        try:
            entry = store._check_policy_derived_guard(
                connection, grant_id, settling_effect=settling
            )
        except denied as error:
            return {"outcome": "denied", "reason": str(error)}
        except store_error as error:
            return {"outcome": "store_error", "reason": str(error)}
        return {"outcome": "ordinary" if entry is None else "allowed"}


CASES = (
    ("ordinary", "ordinary"),
    ("locator-malformed", "denied"),
    ("selection-missing", "denied"),
    ("selection-authentication", "store_error"),
    ("provenance-missing", "denied"),
    ("provenance-unsettled", "denied"),
    ("root-missing", "denied"),
    ("root-authentication", "store_error"),
    ("root-cancelled", "denied"),
    ("root-replaced", "denied"),
    ("root-request-changed", "denied"),
    ("root-expired", "denied"),
    ("root-stale-epoch", "denied"),
    ("root-target-revoked", "denied"),
    ("root-global-revoked", "denied"),
    ("root-unrelated-revoked", "allowed"),
    ("effect-approved-settling", "allowed"),
    ("effect-approved-use", "denied"),
    ("effect-claimed-settling", "denied"),
    ("effect-claimed", "allowed"),
    ("effect-dispatched", "allowed"),
    ("effect-succeeded", "allowed"),
    ("effect-cancelled", "denied"),
    ("effect-expired", "denied"),
    ("effect-kind-changed", "denied"),
    ("effect-request-changed", "denied"),
    ("effect-selection-changed", "denied"),
    ("effect-grant-changed", "denied"),
    ("effect-missing", "denied"),
    ("effect-authentication", "store_error"),
    ("parent-dispatched", "allowed"),
    ("parent-missing", "denied"),
    ("parent-not-dispatched", "denied"),
    ("parent-authentication", "store_error"),
    ("parent-expired", "denied"),
    ("parent-revoked", "denied"),
    ("review-committed", "allowed"),
    ("review-missing", "denied"),
    ("review-not-committed", "denied"),
    ("review-authentication", "store_error"),
    ("review-transport-expired", "denied"),
    ("review-evidence-expired", "denied"),
    ("review-request-changed", "denied"),
    ("review-revoked", "denied"),
    ("genuine-selection", "allowed"),
)


SETTLEMENT_CASES = (
    ("settlement-success", "committed"),
    ("settlement-stale-revision", "denied"),
    ("settlement-root-cancelled", "denied"),
    ("settlement-root-replaced", "denied"),
    ("settlement-root-authentication", "store_error"),
    ("settlement-effect-claimed", "denied"),
    ("settlement-effect-expired", "denied"),
    ("settlement-grant-digest", "denied"),
    ("settlement-immutable-duplicate", "integrity_error"),
    ("settlement-first-audit-failure", "audit_unavailable"),
    ("settlement-second-audit-failure", "audit_unavailable"),
)


def consumed_coordinates(
    command: Any, selection_id: str, receipt: dict[str, Any]
) -> dict[str, Any]:
    """Keep only trusted command coordinates needed for consumed proof validation."""
    return {
        "selection_id": selection_id,
        "receipt_id": receipt["effect_id"],
        "lease_id": receipt["committed_selection_lease"],
        "request_id": command.context.request_id,
        "request_digest": command.request_digest,
        "base_scope": dict(command.base_scope),
        "profile_revision": command.context.profile_revision,
        "capture_digest": command.redacted_metadata["policy_capture_digest"],
    }


def settlement_seed(database: Path) -> tuple[dict[str, Any], dict[str, Any]]:
    """Capture the genuine kernel's arguments and database before the CAS."""
    from pytest import MonkeyPatch

    from core_runtime.host_contract import bind_host_contract
    from tests.test_interactive_approval_v4 import _CONTRACT
    from tests.test_policy_exact_grant_kernel import fixture_operation

    class ReadyToCommit(Exception):
        """Stop at the durable boundary so each writer starts from the same data."""

    arguments = {}

    def capture(**kwargs: Any) -> None:
        arguments.update(kwargs)
        raise ReadyToCommit

    with (
        TemporaryDirectory(dir=database.parent) as working,
        MonkeyPatch.context() as patch,
        bind_host_contract(_CONTRACT),
    ):
        fixture, kernel, root, selection, operation = fixture_operation(
            Path(working), patch, "full"
        )
        store = fixture.harness.store
        try:
            coordinates = consumed_coordinates(
                fixture.command, selection, root.receipt_record()[1]
            )
            scope = replace(
                operation.scope,
                dimensions={
                    **operation.scope.dimensions,
                    "pending_effect_id": (EFFECT,),
                },
            )
            operation = replace(
                operation,
                scope=scope,
                context=replace(operation.context, effect_digest=scope.digest),
            )
            store.create_host_pending_effect(
                EFFECT,
                {
                    "effect_id": EFFECT,
                    "expires_at": fixture.command.expires_at,
                    "state": "approved",
                    "authorization_kind": KIND,
                    "policy_plan": {"selection_id": selection},
                    "prepared": {"request_digest": operation.context.request_digest},
                },
            )
            patch.setattr(store, "commit_policy_derived_grant", capture)
            try:
                kernel.derive_exact_operation_grant(selection, operation)
            except ReadyToCommit:
                copy_store(store, database)
            else:
                raise AssertionError(
                    "kernel did not reach the original settlement boundary"
                )
        finally:
            fixture.broker.close()
            store.close()
    return arguments, coordinates


def modify_settlement_seed(store: Any, name: str, arguments: dict[str, Any]) -> None:
    """Apply one independent race, corruption, or storage failure to a case."""
    grant = arguments["grant"]
    selection_id = arguments["selection_id"]
    entry = arguments["payload"]["policy_derived_grants"][grant.grant_id]
    if name == "settlement-stale-revision":
        revision, original = store.get_host_pending_effect(selection_id)
        store.compare_and_swap_host_pending_effect(
            selection_id,
            expected_revision=revision,
            payload={**original, "competing_update": True},
        )
    if name in {"settlement-root-cancelled", "settlement-root-replaced"}:
        receipt_id = entry["root_receipt_id"]
        revision, receipt = store.get_host_pending_effect(receipt_id)
        change = (
            {"state": "cancelled"}
            if name == "settlement-root-cancelled"
            else {"replacement": True}
        )
        store.compare_and_swap_host_pending_effect(
            receipt_id, expected_revision=revision, payload={**receipt, **change}
        )
    if name == "settlement-root-authentication":
        with store._connection() as connection:
            connection.execute(
                "UPDATE host_pending_effects SET payload_digest=? WHERE effect_id=?",
                ("sha256:" + "0" * 64, entry["root_receipt_id"]),
            )
    if name in {"settlement-effect-claimed", "settlement-effect-expired"}:
        revision, effect = store.get_host_pending_effect(EFFECT)
        if name == "settlement-effect-claimed":
            effect["state"] = "claimed"
        else:
            effect["expires_at"] = CLOCK
        store.compare_and_swap_host_pending_effect(
            EFFECT, expected_revision=revision, payload=effect
        )
    if name == "settlement-grant-digest":
        entry["grant_digest"] = "sha256:" + "0" * 64
    if name == "settlement-immutable-duplicate":
        store.put_record(grant)
    if name in {"settlement-first-audit-failure", "settlement-second-audit-failure"}:
        first = name == "settlement-first-audit-failure"
        timing = "BEFORE" if first else "AFTER"
        event_type = "pending_effect" if first else "policy_derived_authority"
        # FAIL after the second INSERT leaves both audit rows in the open
        # transaction. Rollback must remove them together with the CAS and grant.
        with store._connection() as connection:
            connection.execute(
                f"CREATE TRIGGER fixture_audit_failure {timing} INSERT ON authority_audit "
                f"WHEN NEW.event_type = '{event_type}' "
                "BEGIN SELECT RAISE(FAIL, 'fixture audit failure'); END"
            )


def settlement_state(
    database: Path, selection_id: str, grant_id: str
) -> dict[str, Any]:
    """Independently authenticate and read the actual committed SQLite effects."""
    from cryptography.fernet import Fernet

    from core_runtime.authority.v4_models import authority_digest

    cipher = Fernet(database.with_suffix(".key").read_bytes().strip())

    def decrypt(row: sqlite3.Row, field: str) -> dict[str, Any]:
        value = json.loads(cipher.decrypt(row["encrypted_payload"]))
        if authority_digest(value) != row[field]:
            raise AssertionError(f"settlement observer: mismatched {field}")
        return value

    with closing(
        sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)
    ) as connection:
        connection.row_factory = sqlite3.Row
        selection = connection.execute(
            "SELECT revision,state,payload_digest,encrypted_payload FROM host_pending_effects "
            "WHERE effect_id=?",
            (selection_id,),
        ).fetchone()
        payload = decrypt(selection, "payload_digest")
        if (
            selection["state"] != payload["state"]
            or payload["effect_id"] != selection_id
        ):
            raise AssertionError("settlement observer: mismatched selection identity")
        grant = connection.execute(
            "SELECT record_digest,encrypted_payload FROM authority_records "
            "WHERE record_type='grant' AND record_id=?",
            (grant_id,),
        ).fetchone()
        grant_payload = decrypt(grant, "record_digest") if grant is not None else None
        if grant_payload is not None and grant_payload["grant_id"] != grant_id:
            raise AssertionError("settlement observer: mismatched grant identity")
        usage = connection.execute(
            "SELECT reserved_uses,committed_uses FROM grant_usage WHERE grant_id=?",
            (grant_id,),
        ).fetchone()
        previous = "sha256:" + "0" * 64
        events = []
        for row in connection.execute(
            "SELECT * FROM authority_audit ORDER BY sequence"
        ):
            event = {
                name: row[name]
                for name in ("event_id", "event_type", "event_state", "created_at")
            }
            event["previous_digest"] = previous
            event["payload"] = json.loads(cipher.decrypt(row["encrypted_payload"]))
            if (
                row["previous_digest"] != previous
                or authority_digest(event) != row["event_digest"]
            ):
                raise AssertionError("settlement observer: mismatched audit hash chain")
            previous = row["event_digest"]
            events.append(
                {
                    "type": event["event_type"],
                    "state": event["event_state"],
                    "payload": event["payload"],
                }
            )
    return {
        "selection": [selection["revision"], payload],
        "grant": grant_payload,
        "grant_usage": list(usage) if usage is not None else None,
        "audit": {"count": len(events), "tail": events[-2:]},
    }


def generate_settlements(output: Path) -> list[dict[str, Any]]:
    """Run the original writer over an independent copy of each native input."""
    from core_runtime.authority.v4_models import AuthorityDenied, canonical_json
    from core_runtime.authority.v4_store import (
        AuditUnavailable,
        AuthorityStore,
        AuthorityStoreError,
    )

    observations = []
    with TemporaryDirectory(dir=output) as working:
        seed = Path(working) / DB
        seed.parent.mkdir(mode=0o700)
        template, coordinates = settlement_seed(seed)
        candidate_template = canonical_json(template["payload"])
        for name, expected in SETTLEMENT_CASES:
            arguments = {**template, "payload": json.loads(candidate_template)}
            parent = output / name
            parent.mkdir(mode=0o700)
            database = parent / DB
            shutil.copytree(seed.parent, database.parent)
            with AuthorityStore(database, clock=lambda: CLOCK) as store:
                modify_settlement_seed(store, name, arguments)
            grant = arguments["grant"]
            grant_id = grant.grant_id
            selection_id = arguments["selection_id"]
            grant_path = parent / "grant.json"
            selection_path = parent / "selection.json"
            grant_path.write_bytes(canonical_json(grant.to_dict()))
            selection_path.write_bytes(canonical_json(arguments["payload"]))

            before = settlement_state(database, selection_id, grant_id)
            with TemporaryDirectory(dir=output) as reference:
                actual = Path(reference) / DB
                shutil.copytree(database.parent, actual.parent)
                result = {"outcome": "committed"}
                with AuthorityStore(actual, clock=lambda: CLOCK) as store:
                    try:
                        store.commit_policy_derived_grant(**arguments)
                    except AuthorityDenied as error:
                        result = {"outcome": "denied", "reason": str(error)}
                    except AuditUnavailable as error:
                        result = {"outcome": "audit_unavailable", "reason": str(error)}
                    except AuthorityStoreError as error:
                        result = {"outcome": "store_error", "reason": str(error)}
                    except sqlite3.IntegrityError as error:
                        result = {"outcome": "integrity_error", "reason": str(error)}
                after = settlement_state(actual, selection_id, grant_id)
            if result["outcome"] != expected:
                raise AssertionError(f"{name}: unexpected original settlement {result}")
            if expected == "committed":
                # Decoding the canonical input also projects tuples to arrays.
                candidate = json.loads(selection_path.read_bytes())
                if (
                    after["selection"]
                    != [arguments["expected_revision"] + 1, candidate]
                    or after["grant"] != json.loads(grant_path.read_bytes())
                    or after["grant_usage"] != [0, 0]
                    or after["audit"]["count"] != before["audit"]["count"] + 2
                    or [item["type"] for item in after["audit"]["tail"]]
                    != ["pending_effect", "policy_derived_authority"]
                ):
                    raise AssertionError(
                        "original settlement did not commit all expected rows"
                    )
            elif before != after:
                raise AssertionError(
                    f"{name}: original settlement left partial effects"
                )
            observations.append(
                {
                    "name": name,
                    "root": name,
                    "grant_id": grant_id,
                    "selection_id": selection_id,
                    "expected_revision": arguments["expected_revision"],
                    "grant_json": f"{name}/{grant_path.name}",
                    "selection_json": f"{name}/{selection_path.name}",
                    "expected_consumed": {**coordinates, "clock": CLOCK},
                    **result,
                    "before": before,
                    "after": after,
                }
            )
    return observations


CONSUMED_CASES = {
    "consumed-full": "allowed",
    "consumed-selection-missing": "denied",
    "consumed-receipt-missing": "denied",
    "consumed-receipt-cancelled": "denied",
    "consumed-receipt-mode-changed": "denied",
    "consumed-request-missing": "denied",
    "consumed-request-authentication": "store_error",
    "consumed-decision-missing": "denied",
    "consumed-decision-snapshot-changed": "denied",
    "consumed-approval-missing": "denied",
    "consumed-approval-actor-changed": "denied",
    "consumed-grant-missing": "denied",
    "consumed-grant-expiry-changed": "denied",
    "consumed-lease-missing": "denied",
    "consumed-lease-state": "denied",
    "consumed-lease-capture-changed": "denied",
    "consumed-usage-missing": "store_error",
    "consumed-usage-reserved": "denied",
    "consumed-expired": "denied",
    "consumed-epoch": "denied",
    "consumed-grant-revoked": "denied",
    "consumed-global-revoked": "denied",
    "consumed-caller-session-inactive": "denied",
    "consumed-session-channel-changed": "denied",
    "consumed-owner-changed": "denied",
    "consumed-target-missing": "denied",
    "consumed-target-fence-changed": "denied",
    "consumed-command-digest": "denied",
    "consumed-command-scope": "denied",
    "consumed-command-profile-revision": "denied",
}


def modify_consumed_seed(
    store: Any, name: str, coordinates: dict[str, Any], command: Any
) -> Any:
    """Change one committed input or trusted command field before the check."""
    from core_runtime.authority.v4_models import authority_digest

    request_id = coordinates["request_id"]
    lease_id = coordinates["lease_id"]
    request = store.get_interactive_approval_request(request_id)
    decision = store.get_interactive_approval_decision(request_id)
    if name == "consumed-epoch":
        store.advance_security_epoch("consumed selection fixture")
    if name in {"consumed-grant-revoked", "consumed-global-revoked"}:
        store.revoke(
            target_kind="global" if name == "consumed-global-revoked" else "grant",
            target_id=decision.grant_id,
            reason="consumed selection fixture",
        )
    if name in {"consumed-receipt-cancelled", "consumed-receipt-mode-changed"}:
        receipt_id = coordinates["receipt_id"]
        revision, receipt = store.get_host_pending_effect(receipt_id)
        field, value = (
            ("state", "cancelled")
            if name == "consumed-receipt-cancelled"
            else ("mode", "agent")
        )
        store.compare_and_swap_host_pending_effect(
            receipt_id, expected_revision=revision, payload={**receipt, field: value}
        )
    if name == "consumed-command-digest":
        other_digest = "sha256:" + "c" * 64
        return replace(
            command,
            request_digest=other_digest,
            base_scope={**command.base_scope, "exact_request_digest": other_digest},
        )
    if name == "consumed-command-scope":
        return replace(
            command,
            base_scope={
                **command.base_scope,
                "quotas": {**command.base_scope["quotas"], "fixture_limit": 1},
            },
        )
    if name == "consumed-command-profile-revision":
        return replace(
            command,
            context=replace(command.context, profile_revision="sha256:" + "d" * 64),
        )

    records = {
        "request": ("interactive_approval_request", request_id),
        "decision": ("interactive_approval_decision", request_id),
        "approval": ("approval", decision.approval_id),
        "grant": ("grant", decision.grant_id),
        "target": ("execution_domain", request.target_domain_id),
    }
    missing = name.removeprefix("consumed-").removesuffix("-missing")
    changed = {
        "consumed-decision-snapshot-changed": (
            "decision",
            {"request_snapshot_digest": "sha256:" + "e" * 64},
        ),
        "consumed-approval-actor-changed": (
            "approval",
            {"actor_id": "another-fixture-actor"},
        ),
        "consumed-grant-expiry-changed": (
            "grant",
            {"expires_at": request.expires_at + 1},
        ),
        "consumed-target-fence-changed": (
            "target",
            {"fencing_token": request.fencing_token + 1},
        ),
    }
    with store._connection() as connection:

        def change_record(kind: str, fields: dict[str, Any]) -> str:
            identity = records[kind]
            row = connection.execute(
                "SELECT encrypted_payload FROM authority_records"
                " WHERE record_type=? AND record_id=?",
                identity,
            ).fetchone()
            document = {**store._decrypt(row["encrypted_payload"]), **fields}
            digest = authority_digest(document)
            connection.execute(
                "UPDATE authority_records SET record_digest=?,encrypted_payload=?"
                " WHERE record_type=? AND record_id=?",
                (digest, store._encrypt(document), *identity),
            )
            return digest

        if missing in records:
            connection.execute(
                "DELETE FROM authority_records WHERE record_type=? AND record_id=?",
                records[missing],
            )
        if name in changed:
            change_record(*changed[name])
        if name == "consumed-owner-changed":
            digest = change_record(
                "request", {"presentation_owner_principal_id": "sha256:" + "f" * 64}
            )
            change_record("decision", {"request_snapshot_digest": digest})
            change_record("approval", {"snapshot_digest": digest})
        if name == "consumed-request-authentication":
            connection.execute(
                "UPDATE authority_records SET record_digest=?"
                " WHERE record_type=? AND record_id=?",
                ("sha256:" + "0" * 64, *records["request"]),
            )
        if name in {"consumed-selection-missing", "consumed-receipt-missing"}:
            identifier = coordinates[f"{missing}_id"]
            connection.execute(
                "DELETE FROM host_pending_effects WHERE effect_id=?", (identifier,)
            )
        if name == "consumed-lease-missing":
            connection.execute(
                "DELETE FROM invocation_leases WHERE lease_id=?", (lease_id,)
            )
        if name == "consumed-lease-state":
            connection.execute(
                "UPDATE invocation_leases SET state='dispatched' WHERE lease_id=?",
                (lease_id,),
            )
        if name == "consumed-lease-capture-changed":
            lease, _ = store.get_lease(lease_id)
            payload = {**lease.to_dict(), "plan_digest": "sha256:" + "e" * 64}
            connection.execute(
                "UPDATE invocation_leases SET lease_digest=?,encrypted_payload=? WHERE lease_id=?",
                (authority_digest(payload), store._encrypt(payload), lease_id),
            )
        if name == "consumed-usage-missing":
            connection.execute(
                "DELETE FROM grant_usage WHERE grant_id=?", (decision.grant_id,)
            )
        if name == "consumed-usage-reserved":
            connection.execute(
                "UPDATE grant_usage SET reserved_uses=1 WHERE grant_id=?",
                (decision.grant_id,),
            )
        if name == "consumed-caller-session-inactive":
            connection.execute(
                "UPDATE execution_sessions SET active=0 WHERE session_id=?",
                (request.caller_session_id,),
            )
        if name == "consumed-session-channel-changed":
            connection.execute(
                "UPDATE execution_sessions SET channel_digest=? WHERE session_id=?",
                ("sha256:" + "f" * 64, request.caller_session_id),
            )
    return command


def generate_consumed(output: Path) -> list[dict[str, Any]]:
    """Use the original kernel's Full root path with genuine native receipt proofs."""
    from pytest import MonkeyPatch

    from core_runtime.authority.policy_consumed_selection import (
        assert_consumed_native_policy_selection,
    )
    from core_runtime.authority.v4_models import AuthorityDenied
    from core_runtime.authority.v4_store import AuthorityStore, AuthorityStoreError
    from core_runtime.host_contract import bind_host_contract
    from tests.test_interactive_approval_v4 import _CONTRACT
    from tests.test_policy_exact_grant_kernel import fixture_operation

    def outcome(operation: Any) -> dict[str, str]:
        try:
            operation()
        except AuthorityDenied as error:
            return {"outcome": "denied", "reason": str(error)}
        except AuthorityStoreError as error:
            return {"outcome": "store_error", "reason": str(error)}
        return {"outcome": "allowed"}

    observations = []
    with (
        TemporaryDirectory(dir=output) as working,
        MonkeyPatch.context() as patch,
        bind_host_contract(_CONTRACT),
    ):
        working = Path(working)
        fixture, kernel, root, selection_id, _ = fixture_operation(
            working, patch, "full"
        )
        store = fixture.harness.store
        command = fixture.command
        receipt = root.receipt_record()[1]
        coordinates = consumed_coordinates(command, selection_id, receipt)
        try:
            seed = working / DB
            seed.parent.mkdir(mode=0o700)
            copy_store(store, seed)
            for name, expected in CONSUMED_CASES.items():
                clock = command.expires_at if name == "consumed-expired" else CLOCK
                parent = output / name
                parent.mkdir(mode=0o700)
                database = parent / DB
                shutil.copytree(seed.parent, database.parent)
                with (
                    AuthorityStore(database, clock=lambda: clock) as independent,
                    MonkeyPatch.context() as binding,
                ):
                    candidate = modify_consumed_seed(
                        independent, name, coordinates, command
                    )
                    binding.setattr(root, "command", candidate)
                    binding.setattr(kernel, "store", independent)
                    binding.setattr(fixture.receipt, "store", independent)
                    binding.setattr(fixture.harness.clock, "value", clock)
                    result = outcome(lambda: kernel._root(selection_id))
                    proof = outcome(
                        lambda: assert_consumed_native_policy_selection(
                            independent,
                            candidate,
                            coordinates["lease_id"],
                            lambda: clock,
                        )
                    )
                if result["outcome"] != expected:
                    raise AssertionError(
                        f"{name}: unexpected original consumed result {result}"
                    )
                observation = {
                    "name": name,
                    "root": name,
                    **consumed_coordinates(candidate, selection_id, receipt),
                    "clock": clock,
                    **result,
                }
                if proof != result:
                    observation["consumed_outcome"] = proof["outcome"]
                    if "reason" in proof:
                        observation["consumed_reason"] = proof["reason"]
                observations.append(observation)
        finally:
            fixture.broker.close()
            store.close()
    return observations


def verify_calculator_source(root: Path, runtime: Path) -> None:
    """Verify the actual Full Calculator producer against the pinned sources."""
    for relative in (
        "tests/test_saved_tool_policy_broker.py",
        "tobkiri_host/saved_tool_policy_execution.py",
    ):
        pinned = git(root, "show", f"{ORIGINAL_HEAD}:tobkiri_runtime/{relative}")
        if (runtime / relative).read_bytes() != pinned:
            raise ValueError(f"original Calculator producer differs: {relative}")
    for relative, owner, names in (
        (
            "core_runtime/authority/policy_exact_grant.py",
            "PolicyExactGrantKernel",
            {"derive_exact_operation_grant"},
        ),
        (
            "tobkiri_host/policy_exact_authority_adapter.py",
            "PolicyExactAuthorityV4Adapter",
            {"_policy_operation", "settle_policy_derived_operation"},
        ),
    ):
        pinned = git(root, "show", f"{ORIGINAL_HEAD}:tobkiri_runtime/{relative}")
        methods = class_methods(pinned, owner, names)
        if (
            methods.keys() != names
            or class_methods((runtime / relative).read_bytes(), owner, names) != methods
        ):
            raise ValueError(f"original Calculator {owner} methods differ")


def generate_calculator(output: Path) -> list[dict[str, Any]]:
    """Capture original Calculator inputs immediately before and after derivation."""
    from pytest import MonkeyPatch

    from core_runtime.authority.policy_exact_grant import PolicyExactGrantKernel
    from core_runtime.authority.v4_models import AuthorityDenied, canonical_json
    from tests import test_saved_tool_consent_broker as consent_fixture
    from tests.test_saved_tool_policy_broker import (
        test_real_selected_policy_nested_tool,
    )
    from tobkiri_host.models import EffectClass
    from tobkiri_host.saved_tool_policy_execution import SavedToolApprovalExecution

    original_derive = PolicyExactGrantKernel.derive_exact_operation_grant
    original_gate = SavedToolApprovalExecution.__call__
    original_artifact = consent_fixture.make_artifact
    observations = []

    def save_input(
        name: str,
        kernel: Any,
        coordinates: dict[str, Any],
        operation: Any,
        provider_id: str,
    ) -> dict[str, Any]:
        parent = output / name
        parent.mkdir(mode=0o700)
        database = parent / DB
        database.parent.mkdir(mode=0o700)
        copy_store(kernel.store, database, close=False)
        revision, _ = kernel.store.get_host_pending_effect(coordinates["selection_id"])
        pre_marker = {
            "prepared_snapshot": dict(operation.prepared_snapshot),
            "context": asdict(operation.context),
            "scope": operation.scope.to_dict(),
            "contract": operation.contract,
            "operation": operation.operation,
            "operation_class": operation.operation_class,
            "workspace_root": operation.workspace_root,
        }
        path = parent / "operation.json"
        path.write_bytes(canonical_json(pre_marker))
        clock = kernel._clock()
        return {
            "name": name,
            "root": name,
            "clock": clock,
            "expected_consumed": {**coordinates, "clock": clock},
            "operation_json": f"{name}/{path.name}",
            "pre_marker_digest": operation.digest,
            "provider_authority_id": provider_id,
            "expected_revision": revision,
        }

    for name, expression, effect_class in (
        ("calculator-full", "2+3", EffectClass.READ),
        ("calculator-full-alternate", "10 - 5", EffectClass.READ),
        ("calculator-full-privileged", "2+3", EffectClass.PRIVILEGED),
    ):
        with (
            TemporaryDirectory(dir=output) as working,
            MonkeyPatch.context() as patch,
        ):

            def make_artifact(
                principal: Any, contract: str, *, consent: bool = False
            ) -> Any:
                artifact = original_artifact(principal, contract, consent=consent)
                if (
                    principal.operation_id
                    != "rumi_default_tools_pack.calculator-evaluate"
                ):
                    return artifact
                function = artifact.functions[0]
                operation = replace(function.operations[0], effect_class=effect_class)
                return replace(
                    artifact, functions=(replace(function, operations=(operation,)),)
                )

            def gate(
                instance: Any, invocation: Any, execution: Any, payload: Any
            ) -> Any:
                if payload["tool_id"] == "calculator":
                    payload = {**payload, "arguments": {"expression": expression}}
                return original_gate(instance, invocation, execution, payload)

            def derive(kernel: Any, selection_id: str, operation: Any) -> Any:
                root, mode = kernel._root(selection_id)
                if (
                    mode != "full"
                    or not operation.operation.endswith(".calculator-evaluate")
                    or operation.operation_class != effect_class.value
                ):
                    raise AssertionError(
                        "original saved-tool fixture did not reach Full Calculator"
                    )
                coordinates = consumed_coordinates(
                    root.command, selection_id, root.receipt_record()[1]
                )
                _, _, provider, _ = kernel._validate_operation(root, operation)
                case = save_input(
                    name, kernel, coordinates, operation, provider.record_id
                )
                grant = original_derive(kernel, selection_id, operation)
                next_revision, next_selection = kernel.store.get_host_pending_effect(
                    selection_id
                )
                if next_revision != case["expected_revision"] + 1:
                    raise AssertionError(
                        "original Calculator did not advance its selection"
                    )
                if kernel.store.get_grant(grant.grant_id) != grant:
                    raise AssertionError(
                        "original Calculator did not persist the derived grant"
                    )
                entry = next_selection["policy_derived_grants"][grant.grant_id]
                grant_path = output / name / "grant.json"
                selection_path = output / name / "selection.json"
                grant_path.write_bytes(canonical_json(grant.to_dict()))
                selection_path.write_bytes(canonical_json(next_selection))
                observations.append(
                    {
                        **case,
                        "outcome": "committed",
                        "grant_id": grant.grant_id,
                        "grant_digest": grant.digest,
                        "grant_json": f"{name}/{grant_path.name}",
                        "selection_json": f"{name}/{selection_path.name}",
                        "operation_capture_digest": entry["operation_capture_digest"],
                    }
                )
                if name == "calculator-full":
                    replay = save_input(
                        "calculator-full-replay",
                        kernel,
                        coordinates,
                        operation,
                        provider.record_id,
                    )
                    try:
                        original_derive(kernel, selection_id, operation)
                    except AuthorityDenied as error:
                        if str(error) != "exact policy settlement replayed":
                            raise
                        observations.append(
                            {
                                **replay,
                                "outcome": "denied",
                                "reason": str(error),
                                "grant_id": grant.grant_id,
                            }
                        )
                    else:
                        raise AssertionError(
                            "original Calculator replay was unexpectedly allowed"
                        )
                return grant

            if effect_class is EffectClass.PRIVILEGED:
                patch.setattr(consent_fixture, "make_artifact", make_artifact)
            patch.setattr(SavedToolApprovalExecution, "__call__", gate)
            patch.setattr(
                PolicyExactGrantKernel, "derive_exact_operation_grant", derive
            )
            test_real_selected_policy_nested_tool(
                Path(working), patch, "calculator", "full", "approve"
            )
    return observations


def generate(
    root: Path,
    output: Path,
    allow_equivalent: bool,
    include_settlement: bool = False,
    include_consumed: bool = False,
    include_calculator: bool = False,
) -> None:
    """Generate private fixtures and a bounded manifest of original observations."""
    runtime, head = verified_source(root, allow_equivalent)
    sys.path.insert(0, str(runtime))
    from core_runtime.authority import policy_derived_store, v4_store
    from core_runtime.authority.v4_models import AuthorityDenied, authority_digest

    if Path(policy_derived_store.__file__).resolve() != (
        runtime / "core_runtime/authority/policy_derived_store.py"
    ):
        raise ValueError("original policy guard module was substituted")
    if Path(v4_store.__file__).resolve() != runtime / STORE_SOURCE:
        raise ValueError("original authority store module was substituted")
    fixture_config = import_module("tests.conftest")
    if Path(fixture_config.__file__).resolve() != runtime / "tests/conftest.py":
        raise ValueError("original lifecycle fixture configuration was substituted")
    output.mkdir(mode=0o700, parents=True)
    cases = []
    for name, expected in CASES:
        parent = output / name
        parent.mkdir(mode=0o700)
        database = parent / DB
        database.parent.mkdir(mode=0o700)
        grant_id = {
            "ordinary": "ordinary-grant",
            "locator-malformed": "policy-derived-v1-" + "A" * 64 + "-" + "b" * 64,
        }.get(name, GRANT)
        settling = name.endswith("-settling")
        lease = None
        if name == "genuine-selection":
            grant_id = genuine_selection(database)
        elif name.startswith(("parent-", "review-")) and not name.endswith("-missing"):
            lease = genuine_lease(database, name)
        with v4_store.AuthorityStore(database, clock=lambda: CLOCK) as store:
            if name != "genuine-selection":
                seeded_case(store, name, authority_digest, lease)
            result = observe(
                store, grant_id, settling, AuthorityDenied, v4_store.AuthorityStoreError
            )
        if result["outcome"] != expected:
            raise AssertionError(f"{name}: unexpected original observation {result}")
        cases.append(
            {
                "name": name,
                "root": name,
                "grant_id": grant_id,
                "settling": settling,
                **result,
            }
        )
    manifest = {
        "format": FORMAT,
        "original_head": ORIGINAL_HEAD,
        "executed_head": head,
        "python": sys.version.split()[0],
        "clock": CLOCK,
        "cases": cases,
    }
    if include_settlement:
        manifest["settlements"] = generate_settlements(output)
    if include_consumed:
        manifest["consumed"] = generate_consumed(output)
    if include_calculator:
        verify_calculator_source(root, runtime)
        manifest["calculator"] = generate_calculator(output)
    write_json(output / "manifest.json", manifest, compact=True)


def main() -> None:
    """Parse the source and private fixture destination."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original-root", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument(
        "--allow-equivalent-source",
        action="store_true",
        help="allow a later checkout when the guard and checked dependencies match the pin",
    )
    parser.add_argument(
        "--include-settlement",
        action="store_true",
        help="also capture atomic selection, grant and audit writes",
    )
    parser.add_argument(
        "--include-consumed",
        action="store_true",
        help="also capture original consumed Full selection proofs",
    )
    parser.add_argument(
        "--include-calculator",
        action="store_true",
        help="also capture original Full Calculator grant derivation and replay",
    )
    args = parser.parse_args()
    generate(
        args.original_root.resolve(strict=True),
        args.output.resolve(),
        args.allow_equivalent_source,
        args.include_settlement,
        args.include_consumed,
        args.include_calculator,
    )


if __name__ == "__main__":
    main()
