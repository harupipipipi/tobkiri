"""Fresh durable authority inspections retain execution and persistence fences."""

from contextlib import contextmanager
from dataclasses import FrozenInstanceError, replace
from pathlib import Path
from collections.abc import Iterator
from typing import Any
import time
import sqlite3

from core_runtime.authority.v4_store import _IdentityBoundConnection

import pytest

from core_runtime.authority.v4_models import AuthorityDenied, InvocationLease, LeaseState
from core_runtime.authority.v4_store import AuthorityStoreError
from core_runtime.invocation_scope_v4 import assert_dispatched_invocation
from tests.test_credential_broker_pack import _dispatched_envelope
from tobkiri_host.models import OpaqueAuthorityRef


@pytest.fixture
def dispatched(tmp_path: Path):
    authority, envelope = _dispatched_envelope(tmp_path)
    try:
        # Exercise every persistence, revocation and liveness regression after
        # the immutable lease definition has already been authenticated.
        authority.store.inspect_dispatch_authority(envelope.lease.token.decode())
        yield authority, envelope
    finally:
        authority.store.close()


def _targets(lease):
    return (
        ("function_principal", lease.caller.principal_id),
        ("function_principal", lease.target.principal_id),
        ("execution_domain", lease.caller_domain_id),
        ("execution_domain", lease.target_domain_id),
        ("profile", lease.profile_id),
        ("activation", lease.activation_id),
        ("grant", lease.grant_id),
        ("provider_authority", lease.provider_authority_id),
    )


def test_warm_inspection_reuses_only_authenticated_immutable_definition(
    dispatched: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    authority, envelope = dispatched
    store = authority.store
    token = envelope.lease.token.decode()
    store._definition_cache.clear()
    decrypts, digests, guards, crypto_checks = [], [], [], []
    decrypt = store._decrypt_payload
    digest = InvocationLease.digest.fget
    guard = store._check_policy_derived_guard
    check_crypto = store._assert_crypto_material

    def counted_decrypt(*args: Any) -> dict[str, Any]:
        decrypts.append(True)
        return decrypt(*args)

    def counted_digest(lease: InvocationLease) -> str:
        digests.append(True)
        assert digest is not None
        return digest(lease)

    def counted_guard(*args: Any) -> Any:
        guards.append(True)
        return guard(*args)

    def counted_crypto() -> None:
        crypto_checks.append(True)
        check_crypto()

    monkeypatch.setattr(store, "_decrypt_payload", counted_decrypt)
    monkeypatch.setattr(InvocationLease, "digest", property(counted_digest))
    monkeypatch.setattr(store, "_check_policy_derived_guard", counted_guard)
    monkeypatch.setattr(store, "_assert_crypto_material", counted_crypto)
    first = store.inspect_dispatch_authority(token)[0]
    second = store.inspect_dispatch_authority(token)[0]
    assert first is second
    assert len(decrypts) == len(digests) == 1
    assert len(guards) == 2
    # Token authentication, definition access, and return each retain the key
    # identity check, including when the definition is already warm.
    assert len(crypto_checks) == 6
    with pytest.raises(FrozenInstanceError):
        first.request_id = "mutated"
    with pytest.raises(FrozenInstanceError):
        first.caller.function_id = "mutated"
    with pytest.raises(TypeError):
        first.authorized_scope.dimensions["path"] = ("/mutated",)
    with pytest.raises(TypeError):
        first.authorized_scope.quotas["max_bytes"] = 999999
    assert isinstance(first.call_chain, tuple)


def test_warm_lease_with_new_ciphertext_is_reauthenticated(
    dispatched: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    authority, envelope = dispatched
    store = authority.store
    token = envelope.lease.token.decode()
    original = store.inspect_dispatch_authority(token)[0]
    with store._lock, store._connection() as current:
        current.execute(
            "UPDATE invocation_leases SET encrypted_payload=? WHERE lease_id=?",
            (store._encrypt(original.to_dict()), original.lease_id),
        )
    calls = []
    decrypt = store._decrypt_payload

    def counted(*args: Any) -> dict[str, Any]:
        calls.append(True)
        return decrypt(*args)

    monkeypatch.setattr(store, "_decrypt_payload", counted)
    updated = store.inspect_dispatch_authority(token)[0]
    assert updated == original and updated is not original
    assert len(calls) == 1


def test_warm_lease_definition_mutation_is_visible_and_old_token_denied(
    dispatched: Any,
) -> None:
    authority, envelope = dispatched
    store = authority.store
    token = envelope.lease.token.decode()
    original = store.inspect_dispatch_authority(token)[0]
    updated = replace(original, request_id="changed-request")
    with store._lock, store._connection() as current:
        current.execute(
            "UPDATE invocation_leases SET encrypted_payload=?, lease_digest=?"
            " WHERE lease_id=?",
            (store._encrypt(updated.to_dict()), updated.digest, updated.lease_id),
        )
    with pytest.raises(AuthorityDenied, match="digest does not match"):
        store.inspect_dispatch_authority(token)
    actual = store.inspect_dispatch_authority(store._encode_lease_token(updated))[0]
    assert actual == updated and actual is not original
    with store._lock, store._connection() as current:
        current.execute(
            "DELETE FROM invocation_leases WHERE lease_id=?", (updated.lease_id,)
        )
    with pytest.raises(AuthorityDenied, match="unknown"):
        store.inspect_dispatch_authority(store._encode_lease_token(updated))


def test_definition_cache_rejects_lease_with_mutable_legacy_scope(
    dispatched: Any,
) -> None:
    authority, envelope = dispatched
    store = authority.store
    original = store.inspect_dispatch_authority(envelope.lease.token.decode())[0]
    updated = replace(
        original, authorized_scope=replace(original.authorized_scope, opaque=[])
    )
    store._definition_cache.clear()
    key = ("invocation_lease", updated.lease_id, updated.digest, b"ciphertext")
    store._definition_cache.put(key, updated)
    assert store._definition_cache.get(key) is None
    assert not store._definition_cache._entries


def test_warm_lease_still_checks_policy_derived_guard(
    dispatched: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    authority, envelope = dispatched

    def denied(*args: Any) -> None:
        raise AuthorityDenied("policy root was cancelled, replaced or expired")

    monkeypatch.setattr(authority.store, "_check_policy_derived_guard", denied)
    with pytest.raises(AuthorityDenied, match="policy root"):
        authority.store.inspect_dispatch_authority(envelope.lease.token.decode())


def test_each_guard_opens_one_fresh_connection_for_all_durable_checks(
    dispatched: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Every guard reads the lease, epoch and targets on a fresh connection."""
    authority, envelope = dispatched
    store = authority.store
    lease = store.inspect_lease_token(envelope.lease.token.decode())[0]
    original_connection = store._connection
    original_execute = _IdentityBoundConnection.execute
    opened, checked = [], []

    @contextmanager
    def connection() -> Iterator[_IdentityBoundConnection]:
        with original_connection() as current:
            opened.append(current)
            yield current

    def execute(
        current: _IdentityBoundConnection,
        statement: str,
        parameters: tuple[Any, ...] = (),
    ) -> sqlite3.Cursor:
        checked.append((current, statement, parameters))
        return original_execute(current, statement, parameters)

    monkeypatch.setattr(store, "_connection", connection)
    monkeypatch.setattr(_IdentityBoundConnection, "execute", execute)
    assert_dispatched_invocation(envelope, store)
    assert_dispatched_invocation(envelope, store)
    assert len(opened) == 2 and opened[0] is not opened[1]
    expected = tuple(value for pair in _targets(lease) for value in pair)
    for current in opened:
        queries = [entry for entry in checked if entry[0] is current]
        assert len(queries) == 2
        assert "FROM invocation_leases" in queries[0][1]
        _, statement, parameters = queries[1]
        assert "FROM authority_meta WHERE key='security_epoch'" in statement
        assert "FROM revocations WHERE target_kind='global'" in statement
        assert statement.count("target_kind=? AND target_id=?") == 8
        assert parameters == expected


@pytest.mark.parametrize(
    "place,field,value",
    [
        ("context", "caller_principal", OpaqueAuthorityRef("foreign")),
        ("envelope", "target_principal", OpaqueAuthorityRef("foreign")),
        ("envelope", "operation_id", "foreign"),
        ("context", "profile_id", "foreign"),
        ("context", "activation_id", "foreign"),
        ("context", "activation_digest", "sha256:" + "a" * 64),
        ("context", "plan_digest", "sha256:" + "b" * 64),
        ("context", "profile_authority_digest", "sha256:" + "c" * 64),
        ("context", "fencing_token", 99),
        ("context", "caller_domain_id", "foreign"),
        ("context", "caller_boot_epoch", 99),
        ("context", "security_epoch", 99),
        ("context", "target_domain_id", "foreign"),
        ("context", "target_boot_epoch", 99),
        ("context", "request_id", "foreign"),
        ("envelope", "request_digest", "sha256:" + "d" * 64),
    ],
)
def test_all_existing_envelope_identity_comparisons_still_deny(dispatched, place, field, value):
    authority, envelope = dispatched
    changed = (
        replace(envelope, **{field: value})
        if place == "envelope"
        else replace(envelope, context=replace(envelope.context, **{field: value}))
    )
    with pytest.raises(PermissionError):
        assert_dispatched_invocation(changed, authority.store)


@pytest.mark.parametrize("index", range(9))
def test_fresh_second_guard_observes_each_exact_revocation_and_global(dispatched, index):
    authority, envelope = dispatched
    store = authority.store
    token = envelope.lease.token.decode()
    lease, _, _, revoked = store.inspect_dispatch_authority(token)
    assert revoked is False
    assert_dispatched_invocation(envelope, store)
    kind, identity = _targets(lease)[index] if index < 8 else ("global", "all")
    store.revoke(target_kind=kind, target_id=identity, reason="fixture revocation")
    assert store.inspect_dispatch_authority(token)[3] is True
    with pytest.raises(PermissionError):
        assert_dispatched_invocation(envelope, store)


def test_unrelated_revocation_does_not_deny_authenticated_lease(dispatched):
    authority, envelope = dispatched
    authority.store.revoke(target_kind="function_principal", target_id="other", reason="other")
    assert_dispatched_invocation(envelope, authority.store)


def test_fresh_second_guard_observes_epoch_advance(dispatched):
    authority, envelope = dispatched
    assert_dispatched_invocation(envelope, authority.store)
    authority.store.advance_security_epoch("fixture epoch")
    assert authority.store.inspect_dispatch_authority(envelope.lease.token.decode())[2] == 2
    with pytest.raises(PermissionError):
        assert_dispatched_invocation(envelope, authority.store)


@pytest.mark.parametrize("during", ["cancel", "deadline"])
def test_cancel_or_deadline_crossing_during_inspection_denies(dispatched, monkeypatch, during):
    authority, envelope = dispatched
    if during == "deadline":
        envelope = replace(envelope, deadline_monotonic=time.monotonic() + 10)
    original = authority.store.inspect_dispatch_authority

    def inspect(token):
        result = original(token)
        if during == "cancel":
            envelope.cancellation_requested.set()
        else:
            monkeypatch.setattr(
                "core_runtime.invocation_scope_v4.time.monotonic",
                lambda: envelope.deadline_monotonic + 1,
            )
        return result

    monkeypatch.setattr(authority.store, "inspect_dispatch_authority", inspect)
    with pytest.raises(PermissionError):
        assert_dispatched_invocation(envelope, authority.store)


@pytest.mark.parametrize(
    "tamper", ["malformed", "mac", "unknown", "token_digest", "stored_digest", "ciphertext"]
)
def test_token_and_durable_authentication_fail_closed(dispatched, tamper):
    authority, envelope = dispatched
    store = authority.store
    token = envelope.lease.token.decode()
    lease = store.inspect_lease_token(token)[0]
    if tamper == "malformed":
        token = "malformed"
    elif tamper == "mac":
        token = ("A" if token[0] != "A" else "B") + token[1:]
    elif tamper == "unknown":
        token = store._encode_lease_token(replace(lease, lease_id="unknown"))
    elif tamper == "token_digest":
        token = store._encode_lease_token(replace(lease, request_id="different"))
    else:
        field = "lease_digest" if tamper == "stored_digest" else "encrypted_payload"
        with store._lock, store._connection() as current:
            current.execute(
                f"UPDATE invocation_leases SET {field}=? WHERE lease_id=?",
                ("tampered" if tamper == "stored_digest" else b"tampered", lease.lease_id),
            )
    with pytest.raises((AuthorityDenied, AuthorityStoreError)):
        store.inspect_dispatch_authority(token)


def test_wall_clock_expiry_semantics_remain_identical_to_existing_inspection(dispatched):
    authority, envelope = dispatched
    token = envelope.lease.token.decode()
    authority.clock.value += 100000
    expected = authority.store.inspect_lease_token(token)
    actual = authority.store.inspect_dispatch_authority(token)
    assert actual[:2] == expected
    assert actual[1] is LeaseState.DISPATCHED


@pytest.mark.parametrize("target", ["path", "key_path", "_guard_path"])
def test_guard_api_rejects_replaced_persistence_identity(dispatched, target):
    authority, envelope = dispatched
    store = authority.store
    path = getattr(store, target)
    moved = path.with_name(path.name + ".original")
    path.rename(moved)
    path.write_bytes(moved.read_bytes())
    path.chmod(0o600)
    try:
        with pytest.raises(AuthorityStoreError):
            store.inspect_dispatch_authority(envelope.lease.token.decode())
    finally:
        path.unlink()
        moved.rename(path)


def test_guard_api_rejects_closed_process_owned_store(dispatched):
    authority, envelope = dispatched
    authority.store.close()
    with pytest.raises(AuthorityStoreError):
        authority.store.inspect_dispatch_authority(envelope.lease.token.decode())


def test_finished_durable_lease_still_denies_execution(dispatched):
    from tobkiri_protocol.canonical import canonical_digest

    authority, envelope = dispatched
    store = authority.store
    lease = store.inspect_lease_token(envelope.lease.token.decode())[0]
    store.finish_lease(
        lease.lease_id,
        state=LeaseState.COMMITTED,
        outcome_digest=canonical_digest({"fixture": "done"}),
    )
    assert (
        store.inspect_dispatch_authority(envelope.lease.token.decode())[1] is LeaseState.COMMITTED
    )
    with pytest.raises(PermissionError):
        assert_dispatched_invocation(envelope, store)


@pytest.mark.parametrize("epoch", [None, "0"])
def test_missing_or_nonpositive_epoch_fails_closed(dispatched, epoch):
    authority, envelope = dispatched
    with authority.store._lock, authority.store._connection() as current:
        if epoch is None:
            current.execute("DELETE FROM authority_meta WHERE key='security_epoch'")
        else:
            current.execute(
                "UPDATE authority_meta SET value=? WHERE key='security_epoch'", (epoch,)
            )
    with pytest.raises(AuthorityStoreError, match="security epoch"):
        authority.store.inspect_dispatch_authority(envelope.lease.token.decode())


def test_guard_api_rejects_broad_database_permissions(dispatched):
    authority, envelope = dispatched
    path = authority.store.path
    old_mode = path.stat().st_mode & 0o777
    path.chmod(0o666)
    try:
        with pytest.raises(AuthorityStoreError):
            authority.store.inspect_dispatch_authority(envelope.lease.token.decode())
    finally:
        path.chmod(old_mode)


@pytest.mark.parametrize("suffix", ["-wal", "-shm"])
def test_guard_api_rejects_unsafe_sidecar_permissions(dispatched, suffix):
    authority, envelope = dispatched
    path = authority.store.path.with_name(authority.store.path.name + suffix)
    assert not path.exists()
    path.write_bytes(b"unsafe fixture")
    path.chmod(0o666)
    try:
        with pytest.raises(AuthorityStoreError):
            authority.store.inspect_dispatch_authority(envelope.lease.token.decode())
    finally:
        path.unlink(missing_ok=True)


def test_guard_api_rejects_inherited_process_fence(dispatched, monkeypatch):
    authority, envelope = dispatched
    with monkeypatch.context() as changed:
        changed.setattr(authority.store, "_fork_fenced", True)
        with pytest.raises(AuthorityStoreError):
            authority.store.inspect_dispatch_authority(envelope.lease.token.decode())


def test_guard_api_preserves_bounded_lifecycle_lock_contention(dispatched, monkeypatch):
    import os

    fcntl = pytest.importorskip("fcntl")
    authority, envelope = dispatched
    monkeypatch.setattr(authority.store, "_guard_acquire_timeout_seconds", 0.1)
    descriptor = os.open(authority.store._guard_path, os.O_RDWR)
    try:
        fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with pytest.raises(AuthorityStoreError, match="lifecycle lock deadline"):
            authority.store.inspect_dispatch_authority(envelope.lease.token.decode())
    finally:
        fcntl.flock(descriptor, fcntl.LOCK_UN)
        os.close(descriptor)


@pytest.mark.parametrize(
    "kind,attribute",
    [
        ("pack_artifact", "target"),
        ("publisher", "target_publisher_lineage"),
        ("host_extension", "host_extension_id"),
    ],
)
def test_additional_revocations_still_fence_through_durable_lease_state(
    dispatched, kind, attribute
):
    authority, envelope = dispatched
    store = authority.store
    lease = store.inspect_lease_token(envelope.lease.token.decode())[0]
    value = (
        lease.target.parent_artifact_digest
        if kind == "pack_artifact"
        else getattr(lease, attribute)
    )
    store.revoke(target_kind=kind, target_id=value, reason="fixture durable fence")
    assert store.inspect_dispatch_authority(envelope.lease.token.decode())[1] is LeaseState.REVOKED
    with pytest.raises(PermissionError):
        assert_dispatched_invocation(envelope, store)


def test_crypto_key_replacement_during_read_fails_before_return(
    dispatched: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    authority, envelope = dispatched
    store = authority.store
    original = _IdentityBoundConnection.execute
    path = store.key_path
    moved = path.with_name(path.name + ".original")
    replaced = False

    def execute(
        current: _IdentityBoundConnection,
        statement: str,
        parameters: tuple[Any, ...] = (),
    ) -> sqlite3.Cursor:
        nonlocal replaced
        if "FROM revocations" in statement and not replaced:
            path.rename(moved)
            path.write_bytes(moved.read_bytes())
            path.chmod(0o600)
            replaced = True
        return original(current, statement, parameters)

    monkeypatch.setattr(_IdentityBoundConnection, "execute", execute)
    try:
        with pytest.raises(AuthorityStoreError):
            store.inspect_dispatch_authority(envelope.lease.token.decode())
        assert replaced
    finally:
        if replaced:
            path.unlink()
            moved.rename(path)


@pytest.mark.parametrize(
    "kind,identity",
    [
        ("profile", ""),
        ("profile", "x' OR 1=1 --"),
        ("function_principal", "CASE-DIFFERENT"),
    ],
)
def test_batch_keeps_empty_quoted_and_unrelated_ids_scoped(
    dispatched: Any, kind: str, identity: str
) -> None:
    """Unrelated data, including SQL-looking strings, cannot match other pairs."""
    authority, envelope = dispatched
    authority.store.revoke(target_kind=kind, target_id=identity, reason="scoped")
    assert (
        authority.store.inspect_dispatch_authority(envelope.lease.token.decode())[3]
        is False
    )


def test_batch_keeps_exact_id_bound_to_its_kind(dispatched: Any) -> None:
    """A matching principal ID under another kind is not a revocation match."""
    authority, envelope = dispatched
    store = authority.store
    lease = store.inspect_lease_token(envelope.lease.token.decode())[0]
    assert lease.caller.principal_id != lease.profile_id
    store.revoke(
        target_kind="profile",
        target_id=lease.caller.principal_id,
        reason="cross-kind",
    )
    assert (
        store.inspect_dispatch_authority(envelope.lease.token.decode())[3] is False
    )


@pytest.mark.parametrize("kind", ["execution_domain", "global"])
def test_duplicate_targets_remain_exact_and_global_empty_id_matches(
    dispatched: Any, kind: str
) -> None:
    """Typed same-domain leases preserve duplicate pairs and global semantics."""
    authority, envelope = dispatched
    store = authority.store
    lease = store.inspect_lease_token(envelope.lease.token.decode())[0]
    changed = replace(lease, target_domain_id=lease.caller_domain_id)
    with store._lock, store._connection() as current:
        current.execute(
            "UPDATE invocation_leases SET encrypted_payload=?, lease_digest=?"
            " WHERE lease_id=?",
            (store._encrypt(changed.to_dict()), changed.digest, changed.lease_id),
        )
    token = store._encode_lease_token(changed)
    assert store.inspect_dispatch_authority(token)[3] is False
    store.revoke(
        target_kind=kind,
        target_id=changed.caller_domain_id if kind == "execution_domain" else "",
        reason="duplicate-or-global",
    )
    assert store.inspect_dispatch_authority(token)[3] is True


def test_batch_sql_failure_does_not_return_authority(
    dispatched: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Original SQLite errors are wrapped and the fresh connection is released."""
    authority, envelope = dispatched
    original = _IdentityBoundConnection.execute

    def execute(
        current: _IdentityBoundConnection,
        statement: str,
        parameters: tuple[Any, ...] = (),
    ) -> sqlite3.Cursor:
        if "FROM revocations" in statement:
            raise sqlite3.OperationalError("injected read failure")
        return original(current, statement, parameters)

    with monkeypatch.context() as changed:
        changed.setattr(_IdentityBoundConnection, "execute", execute)
        with pytest.raises(
            AuthorityStoreError, match="dispatch authority inspection failed"
        ):
            authority.store.inspect_dispatch_authority(envelope.lease.token.decode())
    assert_dispatched_invocation(envelope, authority.store)
