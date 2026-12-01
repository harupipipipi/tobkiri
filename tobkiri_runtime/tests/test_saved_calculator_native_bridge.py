"""Exercise the saved Calculator Broker with a simulated native writing peer."""

from dataclasses import replace
import json
from pathlib import Path
from typing import Any, Callable, Literal

import pytest

from core_runtime.authority.policy_exact_grant import RetainedExactOperation
from core_runtime.authority.v4 import AuthorityDenied, AuthorityScope, FunctionPrincipal
from core_runtime.authority.v4_models import InvocationContext
from core_runtime.native_provider_prepare_ipc import (
    NativeSavedCalculatorRequest,
    NativeSavedCalculatorResult,
    _saved_calculator_input,
)
from tests import test_saved_tool_policy_broker as original
from tobkiri_host.broker import RequestBroker
from tobkiri_host.models import EffectClass
from tobkiri_host.policy_exact_authority_adapter import PolicyExactAuthorityV4Adapter


@pytest.mark.parametrize("publication", ["current", "wrong-receipt", "runtime-changed"])
def test_saved_calculator_native_grant_only_dispatches_after_durable_receipt(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    publication: Literal["current", "wrong-receipt", "runtime-changed"],
) -> None:
    operation_id = "rumi_default_tools_pack.calculator-evaluate"
    original_artifact = original.ask_fixture.make_artifact
    original_init = original.mode_module.SavedToolApprovalExecution.__init__
    original_dispatch = RequestBroker.invoke_prepared
    calls: list[str] = []
    dispatches: list[str] = []

    def artifact(principal: FunctionPrincipal, contract: str, *, consent: bool = False) -> Any:
        pack = original_artifact(principal, contract, consent=consent)
        if principal.operation_id != operation_id:
            return pack
        function = pack.functions[0]
        operation = replace(function.operations[0], effect_class=EffectClass.PRIVILEGED)
        return replace(pack, functions=(replace(function, operations=(operation,)),))

    peers: list[tuple[Any, Any]] = []
    runtime: list[tuple[str, Callable[[], None]]] = [("a" * 32, lambda: None)]

    def init(
        self: original.mode_module.SavedToolApprovalExecution, **kwargs: Any,
    ) -> None:
        authority = kwargs["authority"]
        kernel = authority._kernel
        peers.append((kwargs["broker"], kernel.store))

        def write(request: NativeSavedCalculatorRequest) -> NativeSavedCalculatorResult:
            request.assert_current()
            received = json.loads(_saved_calculator_input(request))
            assert set(received) == {
                "approval_capture_digest", "approval_request_digest", "approval_request_id",
                "approval_scope", "operation", "selection_id",
            }
            calls.append(received["selection_id"])
            approval = kernel.store.get_interactive_approval_request(
                received["approval_request_id"]
            )
            assert approval is not None
            assert received["approval_scope"] == approval.base_scope.to_dict()
            assert received["approval_request_digest"] == approval.request_digest
            assert (
                received["approval_capture_digest"]
                == approval.redacted_metadata["policy_capture_digest"]
            )
            retained = received["operation"]
            assert retained["operation"] == operation_id
            assert retained["operation_class"] == "privileged"
            context = dict(retained["context"])
            context["target"] = FunctionPrincipal.from_dict(context["target"])
            context["call_chain"] = tuple(context["call_chain"])
            value = RetainedExactOperation(
                retained["prepared_snapshot"],
                InvocationContext(**context),
                AuthorityScope.from_dict(retained["scope"]),
                retained["contract"],
                retained["operation"],
                retained["operation_class"],
                retained["workspace_root"],
                request.assert_current,
            )
            # The original consumer checks the actual persisted record. This
            # test peer stands in only for the native Authority transaction.
            grant = kernel.derive_exact_operation_grant(received["selection_id"], value)
            root, _ = kernel._root(received["selection_id"])
            digest = root.retained_operation(grant.grant_id).digest
            if publication == "runtime-changed":
                runtime[0] = ("b" * 32, lambda: None)
            return NativeSavedCalculatorResult(
                grant_id=grant.grant_id,
                operation_capture_digest=(
                    "sha256:" + "f" * 64 if publication == "wrong-receipt" else digest
                ),
                scope=grant.scope.to_dict(),
            )

        kwargs.update(
            native_provider_runtime=lambda: runtime[0],
            native_saved_calculator_settler=write,
        )
        original_init(self, **kwargs)

    def dispatch(self: RequestBroker, snapshot: Any, *args: Any, **kwargs: Any) -> Any:
        if snapshot.operation_id == operation_id:
            dispatches.append(snapshot.request_digest)
        return original_dispatch(self, snapshot, *args, **kwargs)

    def legacy(_self: PolicyExactAuthorityV4Adapter, **_kwargs: Any) -> Any:
        pytest.fail("the selected native Calculator must never mint in the legacy adapter")

    monkeypatch.setattr(original.ask_fixture, "make_artifact", artifact)
    monkeypatch.setattr(original.mode_module.SavedToolApprovalExecution, "__init__", init)
    monkeypatch.setattr(PolicyExactAuthorityV4Adapter, "settle_policy_derived_operation", legacy)
    monkeypatch.setattr(RequestBroker, "invoke_prepared", dispatch)

    try:
        if publication == "current":
            original.test_real_selected_policy_nested_tool(
                tmp_path, monkeypatch, "calculator", "full", "approve"
            )
        else:
            error = AuthorityDenied if publication == "wrong-receipt" else PermissionError
            with pytest.raises(error, match="receipt changed|Launcher changed"):
                original.test_real_selected_policy_nested_tool(
                    tmp_path, monkeypatch, "calculator", "full", "approve"
                )
        assert len(calls) == 1
        assert len(dispatches) == int(publication == "current")
    finally:
        if peers:
            broker, store = peers[0]
            broker.close()
            store.close()
