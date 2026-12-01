"""Pure guard traversal regressions; these are not production capture proof."""

import ast
from collections.abc import Callable
from contextvars import copy_context
import importlib.util
from pathlib import Path
import sys
from threading import Thread
from types import SimpleNamespace

import pytest

from core_runtime.invocation_scope_v4 import CapturedInvocationScopeV4
from tobkiri_host.saved_tool_entry_guards import SavedToolEntryGuardRegistry

RUNTIME_ROOT = Path(__file__).resolve().parents[1]
if not (RUNTIME_ROOT / "core_runtime").is_dir():
    RUNTIME_ROOT = RUNTIME_ROOT / "work/tobkiri_runtime"
ROOT = RUNTIME_ROOT / "core_runtime"
SPEC = importlib.util.spec_from_file_location(
    "test_capture_guard_traversal_helper", ROOT / "capture_guard_traversal_v4.py"
)
helper = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = helper
SPEC.loader.exec_module(helper)


class _EmptySavedWorkspaceRegistry:
    """Unrelated pure guard operations have no registered saved workspace."""

    def capture(
        self, envelope: SimpleNamespace, parent: CapturedInvocationScopeV4 | None,
    ) -> None:
        """Match the real registry's no-binding result for this finite fixture."""
        assert (envelope.contract_id, envelope.operation_id) == (
            "test.capture.guard", "inspect",
        )
        return None


def harness():
    counts = {"capture": 0, "lease": []}
    state = {"epoch": 1, "root": 1, "provider": 1, "revoked": set()}

    def raw():
        counts["capture"] += 1
        if any(state[name] != 1 for name in ("epoch", "root", "provider")):
            raise PermissionError("capture changed")

    def capture():
        helper._check_shared_capture(raw)

    def lease(envelope, authority):
        counts["lease"].append(envelope)
        if id(envelope) in state["revoked"]:
            raise PermissionError("grant revoked")

    tree = ast.parse((ROOT / "bootstrap/production_v4.py").read_text())
    actual = next(
        node
        for node in ast.walk(tree)
        if isinstance(node, ast.FunctionDef) and node.name == "capture_invocation_scope"
    )
    namespace = {
        "Any": object,
        "assert_dispatched_invocation": lease,
        "authority_store": object(),
        "dispatch_holder": [SimpleNamespace(assert_current=capture)],
        "assert_current_capture": capture,
        "AuthorityDenied": PermissionError,
        "saved_tool_entry_guards": SavedToolEntryGuardRegistry(),
        "saved_workspace_execution_registry": _EmptySavedWorkspaceRegistry(),
        "_capture_guard_traversal": helper._capture_guard_traversal,
        "CapturedInvocationScopeV4": CapturedInvocationScopeV4,
    }
    from threading import RLock

    namespace["caller_session_bindings_lock"] = RLock()
    parent = [None]
    namespace["parent_invocation_scopes"] = SimpleNamespace(
        lookup=lambda session: parent[0]
    )
    exec(
        compile(ast.Module(body=[actual], type_ignores=[]), "actual_guard", "exec"),
        namespace,
    )

    def make(name):
        envelope = SimpleNamespace(
            contract_id="test.capture.guard",
            operation_id="inspect",
            context=SimpleNamespace(caller_session_id=name, request_id=name),
            request_digest=f"capture-guard-{name}",
        )
        scope = namespace["capture_invocation_scope"](envelope)
        parent[0] = scope
        return scope

    return counts, state, capture, make


def test_actual_scope_recursion_keeps_every_lease_and_two_capture_checks():
    counts, _, _, make = harness()
    for index in range(8):
        scope = make(str(index))
        assert scope.saved_workspace_binding is None
    scope.assert_current()
    assert len(counts["lease"]) == 8
    assert counts["capture"] == 2
    scope.assert_current()
    assert len(counts["lease"]) == 16
    assert counts["capture"] == 4


@pytest.mark.parametrize("field", ["epoch", "root", "provider"])
def test_changed_capture_during_guard_is_rejected_on_exit(field):
    counts, state, capture, _ = harness()
    with pytest.raises(PermissionError, match="capture changed"):
        with helper._capture_guard_traversal(capture):
            state[field] = 2
            capture()
    assert counts["capture"] == 2
    with pytest.raises(PermissionError, match="capture changed"):
        capture()
    assert counts["capture"] == 3


def test_individual_grant_revocation_is_never_shared_or_skipped():
    counts, state, capture, make = harness()
    scope = make("root")
    with helper._capture_guard_traversal(capture):
        scope.assert_current()
        state["revoked"].add(id(scope.envelope))
        with pytest.raises(PermissionError, match="grant revoked"):
            scope.assert_current()
    assert len(counts["lease"]) == 2


def test_exception_and_later_outer_call_cannot_reuse_capture():
    counts, _, capture, _ = harness()
    with pytest.raises(ValueError):
        with helper._capture_guard_traversal(capture):
            raise ValueError("guard failed")
    with helper._capture_guard_traversal(capture):
        capture()
    assert counts["capture"] == 3


def test_context_copied_during_traversal_is_invalid_after_exit():
    counts, state, capture, _ = harness()
    with helper._capture_guard_traversal(capture):
        copied = copy_context()
    state["epoch"] = 2
    with pytest.raises(PermissionError, match="capture changed"):
        copied.run(capture)
    assert counts["capture"] == 3


def test_other_thread_never_reuses_live_traversal():
    counts, _, capture, _ = harness()
    with helper._capture_guard_traversal(capture):
        copied = copy_context()
        thread = Thread(target=lambda: copied.run(capture))
        thread.start()
        thread.join()
    assert counts["capture"] == 3


def test_different_physical_capture_guard_remains_checked():
    counts, _, capture, _ = harness()
    other = []
    with helper._capture_guard_traversal(capture):
        helper._check_shared_capture(lambda: other.append(True))
    assert counts["capture"] == 2
    assert other == [True, True]


def ordinary_ancestry_host(
    scope: CapturedInvocationScopeV4, capture: Callable[[], None],
) -> tuple[SimpleNamespace, tuple[CapturedInvocationScopeV4, ...], list[float]]:
    """Use the actual private methods with the existing pure recursion fixture."""
    tree = ast.parse((ROOT / "bootstrap/production_v4.py").read_text())
    host = next(
        node for node in ast.walk(tree)
        if isinstance(node, ast.ClassDef) and node.name == "_HostInvocation"
    )
    names = {"assert_current", "_assert_saved_tool_ancestry_current"}
    methods = [node for node in host.body if isinstance(node, ast.FunctionDef) and node.name in names]
    assert {node.name for node in methods} == names
    clock = [10.0]
    from threading import Event

    scope.envelope.cancellation_requested = Event()
    scope.envelope.deadline_monotonic = 70.0
    namespace = {
        "CapturedInvocationScopeV4": CapturedInvocationScopeV4,
        "_capture_guard_traversal": helper._capture_guard_traversal,
        "assert_current_capture": capture,
        "dispatch_holder": [SimpleNamespace(assert_current=capture)],
        "time": SimpleNamespace(monotonic=lambda: clock[0]),
        "AuthorityDenied": PermissionError,
    }
    exec(compile(ast.Module(body=methods, type_ignores=[]), "actual_host_guard", "exec"), namespace)
    invocation = SimpleNamespace(_scope=scope, _envelope=scope.envelope)
    invocation.assert_current = namespace["assert_current"].__get__(invocation)
    invocation._assert_saved_tool_ancestry_current = namespace[
        "_assert_saved_tool_ancestry_current"
    ].__get__(invocation)
    retained = []
    parent = scope.parent
    while parent is not None:
        retained.append(parent)
        parent = parent.parent
    return invocation, tuple(retained), clock


def test_ordinary_ancestry_reads_each_original_lease_each_time() -> None:
    counts, _, capture, make = harness()
    for index in range(8):
        scope = make(str(index))
    invocation, retained, _ = ordinary_ancestry_host(scope, capture)
    # The original ordinary selector checks each recursively guarded prefix.
    for ancestor in retained:
        ancestor.assert_current()
    assert len(counts["lease"]) == 28
    assert counts["capture"] == 14
    counts["lease"].clear()
    counts["capture"] = 0
    expected = [item.envelope for item in (scope, *retained)]
    invocation._assert_saved_tool_ancestry_current(retained)
    assert counts["lease"] == expected
    assert counts["capture"] == 2
    invocation._assert_saved_tool_ancestry_current(retained)
    assert counts["lease"] == expected + expected
    assert counts["capture"] == 4


def test_ordinary_ancestry_rejects_reordered_replaced_or_missing_scopes() -> None:
    from dataclasses import replace

    counts, _, capture, make = harness()
    for index in range(4):
        scope = make(str(index))
    invocation, retained, _ = ordinary_ancestry_host(scope, capture)
    for invalid in (
        (), (replace(retained[0]), *retained[1:]),
        (retained[0], replace(retained[1]), retained[2]),
        (retained[0], retained[2], retained[1]), retained[:-1],
        (*retained, retained[-1]),
    ):
        with pytest.raises(PermissionError, match="retained root scope"):
            invocation._assert_saved_tool_ancestry_current(invalid)
    assert counts["lease"] == []
    assert counts["capture"] == 0


@pytest.mark.parametrize("change", ["epoch", "root", "provider", "revoked", "cancel", "deadline"])
def test_ordinary_ancestry_keeps_original_live_denials(change: str) -> None:
    counts, state, capture, make = harness()
    for index in range(4):
        scope = make(str(index))
    invocation, retained, clock = ordinary_ancestry_host(scope, capture)
    invocation._assert_saved_tool_ancestry_current(retained)
    assert len(counts["lease"]) == 4
    if change in ("epoch", "root", "provider"):
        state[change] = 2
    elif change == "revoked":
        state["revoked"].add(id(retained[-1].envelope))
    elif change == "cancel":
        scope.envelope.cancellation_requested.set()
    else:
        clock[0] = scope.envelope.deadline_monotonic
    with pytest.raises(PermissionError):
        invocation._assert_saved_tool_ancestry_current(retained)


def saved_owner_harness():
    """Retain the real ordinary owner/selector over the pure live guards."""
    from tobkiri_host.saved_tool_context import SAVED_TOOL_CAPTURE_FIELDS
    from tobkiri_host.saved_tool_request_scope import GUEST, SAVED

    counts, state, capture, make = harness()
    routes = (
        SAVED, GUEST,
        ("tobkiri.service.tool.invoke.v1", "rumi_tool_broker_pack.tool-invoke"),
        ("tobkiri.service.tool.execute.v1", "rumi_tool_local_executor_pack.tool-local-execute"),
    )
    scopes = [make(str(index)) for index in range(len(routes))]
    for scope, route in zip(scopes, routes, strict=True):
        scope.envelope.contract_id, scope.envelope.operation_id = route
        for field in SAVED_TOOL_CAPTURE_FIELDS:
            setattr(scope.envelope.context, field, "same-capture")
    root = scopes[0].envelope.context
    root.caller_principal = SimpleNamespace(value="root-owner")
    invocation, retained, clock = ordinary_ancestry_host(scopes[-1], capture)
    invocation.envelope = scopes[-1].envelope
    invocation.parent_invocation = retained[0]
    invocation.presentation_owner_principal_id = root.caller_principal.value
    invocation.presentation_owner_session_id = root.caller_session_id
    return counts, state, scopes, invocation, clock


def test_owner_selection_inspects_each_lease_once_per_synchronous_call() -> None:
    from tobkiri_host.saved_tool_context import saved_tool_owner_and_request_scope

    counts, _, scopes, invocation, _ = saved_owner_harness()
    expected = [scope.envelope for scope in reversed(scopes)]
    for index in (1, 2):
        owner, saved = saved_tool_owner_and_request_scope(invocation)
        assert owner is scopes[0].envelope.context
        assert saved is scopes[1]
        assert counts["lease"] == expected * index
        assert counts["capture"] == 2 * index


@pytest.mark.parametrize("change", ["epoch", "root", "provider", "revoked", "cancel", "deadline"])
def test_owner_selection_never_reuses_previous_live_authority(change: str) -> None:
    from tobkiri_host.saved_tool_context import saved_tool_owner_and_request_scope

    _, state, scopes, invocation, clock = saved_owner_harness()
    saved_tool_owner_and_request_scope(invocation)
    if change in ("epoch", "root", "provider"):
        state[change] = 2
    elif change == "revoked":
        state["revoked"].add(id(scopes[0].envelope))
    elif change == "cancel":
        invocation.envelope.cancellation_requested.set()
    else:
        clock[0] = invocation.envelope.deadline_monotonic
    with pytest.raises(PermissionError):
        saved_tool_owner_and_request_scope(invocation)


def test_owner_compatibility_path_still_checks_the_leaf() -> None:
    from tobkiri_host.saved_tool_context import saved_tool_owner_and_request_scope

    _, _, _, invocation, _ = saved_owner_harness()
    del invocation._assert_saved_tool_ancestry_current
    invocation.envelope.cancellation_requested.set()
    with pytest.raises(PermissionError, match="no longer active"):
        saved_tool_owner_and_request_scope(invocation)


@pytest.mark.parametrize("field", ["plan_digest", "profile_id"])
def test_owner_selection_rejects_parent_capture_substitution(field: str) -> None:
    from tobkiri_host.saved_tool_context import saved_tool_owner_and_request_scope

    _, _, scopes, invocation, _ = saved_owner_harness()
    setattr(scopes[1].envelope.context, field, "different-capture")
    with pytest.raises(PermissionError, match="capture changed"):
        saved_tool_owner_and_request_scope(invocation)
