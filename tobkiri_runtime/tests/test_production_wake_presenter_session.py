"""Exercise native presenter journals and scheduled Calendar saved Turns.

The Calendar regression uses the real wake delivery, signed HTTP entrypoints
and Wasm Host backend, with doubles for Launcher IPC and inference.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from core_runtime.authority.v4 import AuthorityDenied, AuthorityStore
from core_runtime.bootstrap import production_v4
from core_runtime.bootstrap.profile_capture import (
    capture_default_profile,
    prepare_default_profile_confirmation,
)
from core_runtime.panel_auth import PanelAuthBinding, PanelAuthManager
from ecosystem.defaultspack.defaultspack.runtime_composition import (
    defaultspack_activation_snapshot_loader,
)
from ecosystem.defaultspack.domain.runtime_surface_v4 import (
    create_runtime_surface_services,
)
from tests.conformance_support.packaged_profile import packaged_profile_bundle_root
from tests.test_captured_wake_v4 import _Adapter
from tobkiri_protocol.canonical import canonical_digest


def test_actual_production_wake_context_registers_two_presenter_journals(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Use the original producer closure, owner binding and real auth manager."""
    user_data = tmp_path / "user-data"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    monkeypatch.setenv("RUMI_USER_DATA", str(user_data))
    active = capture_default_profile(
        confirmation=prepare_default_profile_confirmation()
    )
    observed: list[dict[str, Any]] = []
    original = production_v4.bind_production_wake_v4

    def bind(**arguments: Any) -> Any:
        # Retain the actual closure passed by production. The original binder,
        # recurring authority logic and durable registration are not replaced.
        driver = original(**arguments, adapter_factory=_Adapter)
        observed.append({**arguments, "driver": driver})
        return driver

    monkeypatch.setattr(production_v4, "bind_production_wake_v4", bind)
    store = AuthorityStore(user_data / "authority" / "v4.sqlite3")
    session = production_v4.capture_production_dispatch(
        active,
        bundle_root=packaged_profile_bundle_root(),
        ecosystem_root=Path(__file__).resolve().parents[1] / "ecosystem",
        authority_store=store,
        activation_snapshot_loader=defaultspack_activation_snapshot_loader,
        runtime_surface_factory=create_runtime_surface_services,
    )
    try:
        assert len(observed) == 1
        captured = observed[0]
        scope = captured["context_scope"]
        declaration = captured["declaration"]
        owner = captured["owner_principal_id"]
        state_key = captured["state_path"].stem
        manager = PanelAuthManager(bootstrap_secret="unit-only-bootstrap")
        contexts: list[Any] = []
        journals: list[str] = []
        for number, occurrence in enumerate(("occurrence-one", "occurrence-two")):
            with scope(occurrence) as context:
                contexts.append(context)
                assert context.caller_principal.value == owner
                suffix = (
                    f".{owner.removeprefix('sha256:')[:24]}"
                    f".{active.activation['fencing_token']}"
                )
                assert context.caller_session_id.endswith(suffix)
                journal = context.caller_session_id[: -len(suffix)]
                journals.append(journal)
                expected_digest = canonical_digest(
                    {"registration": state_key, "occurrence": occurrence}
                ).removeprefix("sha256:")
                current = session.context_for(
                    declaration.contract_id, declaration.operation_id, journal
                )
                assert current.caller_principal == context.caller_principal
                assert current.caller_domain_id == context.caller_domain_id
                assert current.target_domain_id == context.target_domain_id
                assert current.caller_session_id == context.caller_session_id
                binding = PanelAuthBinding(
                    profile_id=context.profile_id,
                    profile_revision=context.profile_revision,
                    activation_id=context.activation_id,
                    plan_digest=context.plan_digest,
                    security_epoch=context.security_epoch,
                )
                request_id = f"wake-presenter-request-{number}"
                manager.record_approval_presenter_grant(request_id, journal, binding)
                code = manager.issue_login_code(
                    binding, presenter_request_id=request_id
                )
                exchanged = manager.exchange_code(
                    code["code"], binding, presenter_request_id=request_id
                )
                assert exchanged is not None
                verified = manager.verify_session(exchanged["session_id"], binding)
                assert verified is not None
                assert verified["session_id"] == journal
                assert verified["request_scope"] == request_id
                assert journal == "wake-" + expected_digest
            # The clock caller mapping is released by the original finally.
            # This route has no captured Shell edge to fall back to afterward.
            with pytest.raises(AuthorityDenied, match="captured Shell caller edge"):
                session.context_for(
                    declaration.contract_id, declaration.operation_id, journal
                )
        assert journals[0] != journals[1]
        assert contexts[0].caller_domain_id != contexts[1].caller_domain_id
        assert contexts[0].target_domain_id == contexts[1].target_domain_id
        assert contexts[0].request_id != contexts[1].request_id
        assert contexts[0].caller_principal == contexts[1].caller_principal
        assert captured["driver"]._registration.registration_id.startswith("wake.")
        assert captured["driver"]._adapter.leases == {}

        with pytest.raises(RuntimeError, match="unit body failure"):
            with scope("exception-cleanup") as context:
                journal = context.caller_session_id.rsplit(".", 2)[0]
                raise RuntimeError("unit body failure")
        with pytest.raises(AuthorityDenied, match="captured Shell caller edge"):
            session.context_for(
                declaration.contract_id, declaration.operation_id, journal
            )
    finally:
        session.close()


def test_original_dot_wake_journal_is_still_rejected() -> None:
    """Producer compatibility is fixed without relaxing PanelAuth validation."""
    manager = PanelAuthManager(bootstrap_secret="unit-only-bootstrap")
    binding = PanelAuthBinding("profile", "revision", "activation", "plan", 1)
    with pytest.raises(ValueError, match="approval presenter grant is invalid"):
        manager.record_approval_presenter_grant(
            "wake-presenter-request", "wake." + "a" * 64, binding
        )


@pytest.mark.parametrize(
    "mode", ("automatic", "manual", "incoming-automatic", "incoming-manual"),
)
def test_native_calendar_saved_turn_preserves_input_and_claim_on_lost_reply(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, mode: str,
) -> None:
    """Exercise fresh dispatch and recovery through the signed Calendar entrypoints."""
    import base64
    import json
    import sqlite3
    import sys
    import threading
    import uuid
    from collections.abc import Callable, Mapping
    from contextlib import contextmanager
    from functools import partial

    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.ui_operator import sign_ui_operator
    from core_runtime.authority.v4 import (
        DomainBoundary, InvocationLease, LeaseState, interactive_confirmation_digest,
    )
    from core_runtime.bootstrap.saved_bridge import READINESS
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_default_tools_pack.domain.tool import calculator
    from ecosystem.rumi_job_action_broker_pack.runtime.broker import JobActionBroker
    from ecosystem.rumi_schedule_store_pack.runtime.store import ScheduleStore
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
    from ecosystem.rumi_turn_runtime_pack.runtime.scheduled_job import (
        ScheduledSourceLedger,
    )
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime import (
        saved_conversation,
    )
    from tests.test_production_frontend_contract_http import (
        SAVED_TURN_HTTP_TIMEOUT_SECONDS,
        _SavedPackVmBackend,
        _authenticate,
        _captured_production_server,
        _contract,
        _publish_native_runtime_fixture,
        _request,
    )
    from tobkiri_host import saved_tool_consent
    from tobkiri_host.authority_approval_window import AuthorityApprovalWindowController
    from tobkiri_host.backends import BackendRegistry
    from tobkiri_host.broker import RequestEnvelope
    from tobkiri_host.effects import ProviderOutcome
    from tobkiri_host.models import ExecutionKind
    from tobkiri_host.native_saved_orchestration import NativeSavedOrchestrationBackend
    from tobkiri_host.ports import (
        AuthorityApprovalWindowOpenCommand, InteractiveApprovalDecisionCommand,
    )
    from tobkiri_host.runtime import V4DispatchSession

    incoming = mode.startswith("incoming-")
    mode = mode.removeprefix("incoming-")
    source_role = "calendar-manual" if mode == "manual" else "calendar"
    source_id = "manual-calendar-sender" if mode == "manual" else "calendar-sender"
    recipient_id = "recipient"
    seed_text = "Keep Calculator available in this conversation."
    source_text = "Send the recipient a calculation request."
    delivery_text = "Calculate 6*7."
    send_operation = "rumi_default_tools_pack.chat-message-send"
    send_call_id = "send-recipient"
    delivery_trace: list[str] = []
    send_approval_ids: list[str] = []
    ordinary_guests: dict[str, RequestEnvelope] = {}
    calendar_claims: dict[str, RequestEnvelope] = {}

    data = tmp_path / "user-data"
    owner = DurableTurnRuntime("defaults", user_data_root=data)
    original_bind_wake = production_v4.bind_production_wake_v4
    original_load_factory = production_v4._load_verified_host_provider_factory
    original_bind_input = DurableTurnRuntime.bind_saved_input
    original_recover_input = DurableTurnRuntime.saved_input
    original_release = DurableTurnRuntime.release_calendar_preparation
    original_invoke = V4DispatchSession.invoke
    manifest = canonical_digest({"manifest": "fixture-calendar-saved-orchestration"})
    launcher = ipc._Launcher(b"/fixture/launcher.sock", 2, "darwin:2:1:000000")
    packvm = _SavedPackVmBackend()
    original_packvm_invoke = packvm.invoke
    wakes = []
    observed = {}
    errors = []
    borrows = []
    legacy = []
    legacy_start = []
    starts = []
    lifecycle_calls = []
    releases = []
    continuation = []
    native_steps: dict[str, list[str | None]] = {}
    native_requests: list[ipc.NativeSavedOrchestrationRequest] = []
    native_envelopes: dict[str, RequestEnvelope] = {}
    native_identities: dict[str, tuple[str, str, str]] = {}
    ai_calls = []
    calculator_roles = (
        {"manual-complete": "calendar-manual"} if mode == "manual" else
        {"complete": "calendar", "ambiguous": "calendar-status"}
    )
    if incoming:
        calculator_roles = {recipient_id: f"incoming-{source_role}"}
    calculator_trace: dict[str, list[str]] = {target: [] for target in calculator_roles}
    calculator_commands: dict[str, AuthorityApprovalWindowOpenCommand] = {}
    calculator_validation: list[ipc.NativeSavedCalculatorValidationRequest] = []
    calculator_evaluation: list[ipc.NativeSavedCalculatorEvaluationRequest] = []
    calculator_approval_ids: dict[str, str] = {}
    calculator_messages = {target: f"Calculate 6*7 for {target}" for target in calculator_roles}
    if incoming:
        calculator_messages[recipient_id] = delivery_text
    calculator_text = "Calculated: 6*7 = 42"
    calculator_payload = {
        "tool_id": "calculator", "tool_call_id": "calc-1",
        "arguments": {"expression": "6*7"},
    }
    expired_callbacks = []
    expired_publications = []
    native_ledger_calls = []
    native_broker_calls: list[tuple[str, str]] = []
    terminal_broker_key: str | None = None
    broker_observations: dict[str, bytes] = {}
    broker_status_queries: list[str] = []
    legacy_broker_settlements: list[str] = []
    pinned_broker_owners: list[type] = []
    recovered_broker_keys: dict[str, str] = {}
    in_turn_start = False
    in_saved_step = False

    def bind_wake(**arguments: Any) -> Any:
        driver = original_bind_wake(**arguments, adapter_factory=_Adapter)
        wakes.append(driver)
        return driver

    def calculator_destination() -> str:
        return observed["saved_complete"].payload["request"]["conversation_id"]

    def invoke(
        session: V4DispatchSession,
        contract: str,
        operation: str,
        payload: dict[str, Any],
        **kwargs: Any,
    ) -> Any:
        target = (contract, operation)
        if target == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if target == saved_conversation.TARGETS[2]:
            ai_calls.append(payload)
            messages = payload["messages"]
            destination = calculator_destination()
            if incoming:
                user_text = next(
                    message["content"] for message in reversed(messages)
                    if message["role"] == "user"
                )
                if user_text == seed_text:
                    assert any(
                        item["function"]["name"] == "calculator" for item in payload["tools"]
                    )
                    return {"status": "ok", "output": "Ready", "finish_reason": "stop"}
                if user_text == source_text:
                    assert any(
                        item["function"]["name"] == "chat_send_message"
                        for item in payload["tools"]
                    )
                    if messages[-1]["role"] == "tool":
                        assert "completed" in messages[-1]["content"]
                        delivery_trace.append("source-result")
                        return {"status": "ok", "output": "Delivered", "finish_reason": "stop"}
                    delivery_trace.append("source-intent")
                    return {
                        "status": "ok", "output": "", "tool_intents": [{
                            "operation": "chat_send_message", "intent_id": send_call_id,
                            "arguments": {
                                "target_kind": "chat", "target_id": recipient_id,
                                "content": delivery_text,
                            },
                        }],
                    }
                assert user_text == delivery_text
                assert destination == recipient_id
                assert delivery_trace == ["source-intent", "source-approved"]
            if destination in calculator_roles:
                assert any(
                    message["role"] == "user"
                    and message["content"] == calculator_messages[destination]
                    for message in messages
                )
                assert any(
                    item["function"]["name"] == "calculator" for item in payload["tools"]
                )
                trace = calculator_trace[destination]
                last = messages[-1]
                if last["role"] == "user":
                    trace.append("intent")
                    return {
                        "status": "ok", "output": "", "tool_intents": [{
                            "operation": "calculator", "intent_id": "calc-1",
                            "arguments": calculator_payload["arguments"],
                        }],
                    }
                assert last["role"] == "tool" and calculator_text in last["content"]
                trace.append("model-result")
            return {
                "status": "ok",
                "output": calculator_text if incoming else "Calendar fixture",
                "finish_reason": "stop",
            }
        return original_invoke(session, contract, operation, payload, **kwargs)

    def validate_calculator(request: ipc.NativeSavedCalculatorValidationRequest) -> None:
        calculator_validation.append(request)
        destination = calculator_destination()
        assert request.caller == calculator_roles[destination]
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.input == calculator_payload["arguments"]
        assert calculator_trace[destination] == ["intent"]
        request.assert_current()
        calculator_trace[destination].append("validate")

    def evaluate_calculator(
        request: ipc.NativeSavedCalculatorEvaluationRequest,
    ) -> dict[str, object]:
        calculator_evaluation.append(request)
        destination = calculator_destination()
        assert request.caller == calculator_roles[destination]
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.input == calculator_payload
        assert calculator_trace[destination] == ["intent", "validate", "approved"]
        decision = authority.get_interactive_approval_decision(
            calculator_approval_ids[destination],
        )
        assert decision is not None and decision.grant_id is not None
        assert authority.grant_usage(decision.grant_id) == (0, 1)
        envelope = observed["rumi_default_tools_pack.calculator-evaluate"]
        assert request.context is envelope.context
        lease, state = authority.inspect_lease_token(envelope.lease.token.decode("ascii"))
        assert state is LeaseState.DISPATCHED
        assert lease.caller.function_id == (
            "rumi_tool_local_executor_pack.tool-executor.local"
        )
        request.assert_current()
        calculator_trace[destination].append("evaluate")
        return {"result": calculator_text, "is_error": False, "widget": None}

    open_window = AuthorityApprovalWindowController.open_authority_approval_window

    def observe_approval_window(
        controller: AuthorityApprovalWindowController,
        command: AuthorityApprovalWindowOpenCommand,
    ) -> Mapping[str, Any]:
        assert command.request_id not in calculator_commands
        calculator_commands[command.request_id] = command
        if not incoming or calculator_destination() == recipient_id:
            assert calculator_trace[calculator_destination()] == ["intent", "validate"]
        return open_window(controller, command)

    def approve_calculator(request_id: str) -> Mapping[str, Any]:
        destination = calculator_destination()
        pending = authority.get_interactive_approval_request(request_id)
        assert pending is not None
        sending = pending.target.operation_id == send_operation
        if sending:
            assert incoming and destination == source_id and not send_approval_ids
            assert delivery_trace == ["source-intent"]
            assert pending.typed_confirmation_digest is not None
        else:
            assert pending.target.operation_id == "host_consent.admit"
            assert destination not in calculator_approval_ids
            assert calculator_trace[destination] == ["intent", "validate"]
            if incoming:
                assert len(send_approval_ids) == 1 and send_approval_ids[0] != request_id
        assert authority.interactive_approval_state(request_id) == "pending"
        assert authority.get_interactive_approval_decision(request_id) is None
        confirmation = ""
        if pending.typed_confirmation_digest is not None:
            confirmation = pending.redacted_metadata["confirmation_phrase"]
            assert interactive_confirmation_digest(confirmation) == (
                pending.typed_confirmation_digest
            )
        approved = session.authority_control.approve_interactive_approval(
            InteractiveApprovalDecisionCommand(
                context=calculator_commands[request_id].context,
                request_id=request_id,
                actor_id="test-calendar-user",
                confirmation_text=confirmation,
                ui_operator=sign_ui_operator(
                    request_id, nonce=str(uuid.uuid4()), decision="approve",
                    request_snapshot_digest=pending.digest.removeprefix("sha256:"),
                    typed_confirmation_digest=(
                        pending.typed_confirmation_digest.removeprefix("sha256:")
                        if pending.typed_confirmation_digest is not None else None
                    ),
                ),
            )
        )
        assert approved.state == "approved"
        if sending:
            send_approval_ids.append(request_id)
            delivery_trace.append("source-approved")
        else:
            calculator_approval_ids[destination] = request_id
            calculator_trace[destination].append("approved")
        return {"opened": True}

    def packvm_invoke(envelope: RequestEnvelope) -> ProviderOutcome:
        accepted = envelope.payload["request"]
        turn_id = accepted["turn_id"]
        target = accepted["conversation_id"]
        if not turn_id.startswith("calendar:"):
            return original_packvm_invoke(envelope)
        assert target == "legacy-claim", target
        assert owner.get(turn_id)["status"] == "running"
        continuation.append(target)
        return ProviderOutcome({
            "status": "error",
            "error": {
                "code": "AI_COMPLETION_UNAVAILABLE",
                "message": "Saved conversation did not complete.",
            },
            "turn_id": turn_id,
            "conversation_id": target,
            **{
                f"{role}_message_id": "message:" + canonical_digest(
                    [target, turn_id, role],
                ).removeprefix("sha256:")
                for role in ("user", "assistant")
            },
            "user_persistence": "not_written",
            "assistant_persistence": "not_written",
            "reconciliation_required": False,
        })

    def evaluate_step(
        captured: ipc._Launcher,
        request: ipc.NativeSavedOrchestrationRequest,
        *,
        operation: str,
    ) -> dict[str, Any]:
        assert captured is launcher
        assert operation == "saved_orchestration"
        request.assert_current()
        assert request.runtime_instance == server._native_provider_prepare_instance
        state = request.input.get("state")
        step_request = request.input["request"] if state is None else state["request"]
        target, turn_id = step_request["conversation_id"], step_request["turn_id"]
        role = native_roles[target]
        assert request.caller == role
        envelope = native_envelopes[target]
        accepted = envelope.payload["request"]
        if state is None:
            assert request.input == {"request": accepted}
        assert request.context is envelope.context
        assert request.deadline_monotonic == envelope.deadline_monotonic
        domain = authority.get_domain(envelope.target_domain.value)
        assert domain is not None and domain.boundary is DomainBoundary.WASM_COMPONENT
        adapter = observed["rumi_turn_runtime_pack.chat-saved-job-adapter"]
        broker = observed["rumi_job_action_broker_pack.job-action-broker"]
        scheduler = observed["rumi_scheduler_runtime_pack.scheduler-control"]
        recovering = role == "calendar-status"
        manual = role == "calendar-manual"
        assert adapter.payload["operation"] == broker.payload["operation"] == (
            "status" if recovering else "dispatch"
        )
        assert scheduler.payload["operation"] == ("trigger" if manual else "tick")
        chain = (envelope, adapter, broker, scheduler)
        if manual:
            calendar = observed["rumi_schedule_store_pack.calendar-manage"]
            assert calendar.payload["operation"] == "trigger"
            assert calendar.payload["schedule_id"] == target
            chain = (*chain, calendar)
        assert envelope.cancellation_requested is adapter.cancellation_requested
        assert broker.cancellation_requested is scheduler.cancellation_requested
        assert (adapter.cancellation_requested is broker.cancellation_requested) == (
            recovering
        )
        assert adapter.payload["idempotency_key"] == broker.payload["idempotency_key"]
        key = adapter.payload["idempotency_key"]
        owner_source = ScheduledSourceLedger(data, "defaults").recover_source(key, turn_id)
        assert owner_source is not None
        assert request.calendar_source == ipc.NativeCalendarSourceBinding(
            key, turn_id, canonical_digest(owner_source),
        )
        assert turn_id == "calendar:" + canonical_digest(
            ["defaults", target, adapter.payload["idempotency_key"]],
        ).removeprefix("sha256:")
        claim = calendar_claims[target]
        assert claim.payload["operation"] == "claim_saved"
        assert claim.payload["request"] == accepted
        assert starts[-1] == (target, "claim", role)
        assert owner.get(turn_id)["status"] == "running"
        assert owner.get(turn_id)["input_digest"] == canonical_digest(
            {"request": accepted},
        )
        signed_chain = assert_signed_chain(chain, manual=manual)
        lease = signed_chain[0]
        assert lease.caller.function_id == "rumi_turn_runtime_pack.chat-saved-job-adapter"
        assert lease.caller.principal_id == adapter.target_principal.value
        assert lease.target.function_id == "tobkiri_conversation_orchestration_pack.saved"
        assert lease.target_domain_id == envelope.target_domain.value
        provider = authority.get_provider_authority(lease.provider_authority_id)
        assert provider is not None and provider.digest == lease.provider_authority_digest
        assert provider.provider == lease.target
        assert provider.execution_domain_id == lease.target_domain_id
        identity = (
            domain.domain_id, envelope.context.target_backend_digest, provider.record_id,
        )
        assert native_identities.setdefault(role, identity) == identity
        native_steps.setdefault(target, []).append(
            None if state is None else state["stage"],
        )
        native_requests.append(request)
        return saved_conversation.tobkiri_packvm_invoke(
            "saved_complete", dict(request.input),
        )

    def launcher_step(
        captured: ipc._Launcher,
        request: ipc.NativeSavedOrchestrationRequest,
        *,
        operation: str,
    ) -> dict[str, Any]:
        nonlocal in_saved_step
        assert not in_saved_step
        assert native_ledger_calls[-1] == (request.caller, "recover-source")
        in_saved_step = True
        try:
            return evaluate_step(captured, request, operation=operation)
        finally:
            in_saved_step = False

    def release(
        store: DurableTurnRuntime, **kwargs: Any,
    ) -> dict[str, Any]:
        releases.append(kwargs["turn_id"])
        return original_release(store, **kwargs)

    def begin_legacy(
        store: DurableTurnRuntime, payload: dict[str, Any],
    ) -> dict[str, Any]:
        legacy_start.append((payload["request"]["conversation_id"], "begin"))
        return DurableTurnRuntime.begin_saved(store, payload)

    def claim_legacy(
        store: DurableTurnRuntime, payload: dict[str, Any],
    ) -> dict[str, Any]:
        legacy_start.append((payload["request"]["conversation_id"], "claim"))
        return DurableTurnRuntime.claim_saved(store, payload)

    def bind_legacy(
        store: DurableTurnRuntime, source: dict[str, Any], accepted: dict[str, Any],
    ) -> dict[str, Any]:
        legacy.append(source["request"]["conversation_id"])
        return original_bind_input(store, source, accepted)

    def load_factory(
        pack_root: Path, function_id: str, bindings: tuple[Any, ...],
    ) -> tuple[Any, str]:
        factory, backend_id = original_load_factory(pack_root, function_id, bindings)
        if function_id == "rumi_turn_runtime_pack.chat-saved-job-adapter":
            store = sys.modules[type(factory).__module__].DurableTurnRuntime
            monkeypatch.setattr(store, "bind_saved_input", bind_legacy)
            monkeypatch.setattr(store, "release_calendar_preparation", release)
        if function_id == "rumi_turn_runtime_pack.turn-runtime.lifecycle":
            store = sys.modules[type(factory).__module__].DurableTurnRuntime
            monkeypatch.setattr(store, "begin_saved", begin_legacy)
            monkeypatch.setattr(store, "claim_saved", claim_legacy)
        if function_id == "rumi_job_action_broker_pack.job-action.broker":
            module = sys.modules[type(factory).__module__]
            broker = module.JobActionBroker
            assert broker.__module__ == module.__name__
            assert broker is not JobActionBroker
            pinned_broker_owners.append(broker)
        return factory, backend_id

    def assert_signed_chain(
        chain: tuple[RequestEnvelope, ...], *, manual: bool,
    ) -> tuple[InvocationLease, ...]:
        assert all(
            current.context.caller_principal == parent.target_principal
            for current, parent in zip(chain[:-1], chain[1:], strict=True)
        )
        deadline_order = [item.deadline_monotonic for item in chain]
        assert deadline_order == sorted(deadline_order)
        reservations = {item.resource_reservation_id for item in chain}
        assert len(reservations) == len(chain) and None not in reservations
        assert len({item.lease.token for item in chain}) == len(chain)
        leases = tuple(
            authority.inspect_lease_token(item.lease.token.decode("ascii"))
            for item in chain
        )
        assert all(state is LeaseState.DISPATCHED for _, state in leases)
        root_lease = leases[-1][0]
        assert root_lease.caller.principal_id == chain[-1].context.caller_principal.value
        assert root_lease.caller.function_id == (
            "shell.tauri.default" if manual
            else "rumi_scheduler_runtime_pack.scheduler.clock"
        )
        return tuple(lease for lease, _ in leases)

    def assert_borrow(
        request: ipc.NativeSavedInputRequest | ipc.NativeSavedTurnStartRequest,
        caller: str,
    ) -> tuple[RequestEnvelope, RequestEnvelope]:
        request.assert_current()
        child, adapter, broker, scheduler = (
            observed[name] for name in (
                "rumi_turn_runtime_pack.turn-lifecycle",
                "rumi_turn_runtime_pack.chat-saved-job-adapter",
                "rumi_job_action_broker_pack.job-action-broker",
                "rumi_scheduler_runtime_pack.scheduler-control",
            )
        )
        chain = (child, adapter, broker, scheduler)
        schedule_id = adapter.payload["schedule_id"]
        manual = schedule_id.startswith("manual-")
        recovering = adapter.payload["operation"] == "status"
        expected_caller = (
            "calendar-status" if recovering else
            "calendar-manual" if manual else "calendar"
        )
        assert request.caller == caller == expected_caller
        if manual:
            calendar = observed["rumi_schedule_store_pack.calendar-manage"]
            chain = (*chain, calendar)
            for invocation in (scheduler, calendar):
                assert invocation.payload["operation"] == "trigger"
                assert invocation.payload["profile_id"] == "defaults"
                assert invocation.payload["schedule_id"] == schedule_id
        else:
            assert scheduler.payload == {"operation": "tick", "limit": 20}
        key = f"{schedule_id}:{adapter.payload['lease_id']}"
        assert broker.payload["idempotency_key"] == key
        assert adapter.payload["idempotency_key"] == key
        if recovering:
            assert not manual
            assert broker.payload["operation"] == "status"
            assert "schedule_id" not in broker.payload
            assert all(
                item.cancellation_requested is scheduler.cancellation_requested
                for item in chain
            )
            assert adapter.payload["lease_id"] == schedules.get(schedule_id)["lease_id"]
        else:
            assert broker.payload["operation"] == "dispatch"
            assert broker.payload["schedule_id"] == schedule_id
            assert broker.payload["lease_id"] == adapter.payload["lease_id"]
            assert adapter.idempotency_key == key
        assert request.context is child.context
        expired_callbacks.append(request.assert_current)
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == child.deadline_monotonic
        assert_signed_chain(chain, manual=manual)
        return child, adapter

    def write(
        request: ipc.NativeSavedInputRequest, *, caller: str,
    ) -> dict[str, Any]:
        child, adapter = assert_borrow(request, caller)
        key = adapter.payload["idempotency_key"]
        lean = request.source
        turn_id = lean["request"]["turn_id"]
        destination = lean["request"]["conversation_id"]
        borrows.append((destination, child.payload["operation"], caller))
        assert turn_id == "calendar:" + canonical_digest(
            ["defaults", adapter.payload["schedule_id"], key]
        ).removeprefix("sha256:")
        if request.accepted is None:
            assert request.mark_publication_possible is None
            assert "request" not in child.payload
            if destination == "status-no-source":
                raise OSError("fixture lost restore before the source was bound")
            return {"accepted": original_recover_input(owner, lean)}
        assert request.mark_publication_possible is not None
        assert canonical_digest(child.payload["request"]) == canonical_digest(
            request.accepted["request"],
        )
        pinned = ScheduledSourceLedger(data, "defaults").recover_source(key, turn_id)
        assert pinned == lean
        reservation = owner.recover_calendar_preparation(
            turn_id=turn_id, occurrence_key=key, source=adapter.payload["payload"],
        )
        assert reservation["status"] == "bound"
        assert reservation["payload"] == lean
        if destination in {"legacy", "claim-unconfirmed"}:
            # The unconfirmed claim is the only possible native write for its job.
            raise NativeProviderRegistryRequiresLegacyRead()
        if destination == "winner":
            # Simulate an independent capture winning before this bind's readback.
            winner = {"request": {**request.accepted["request"], "task_context": {
                "version": "tobkiri.saved-task-context.v1",
                "source_id": "winner-context",
                "conversation_id": destination,
                "recipient_id": f"conversation:{destination}",
                "input_id": turn_id,
                "source_revision": 1,
                "generation": 1,
                "items": [{"id": "note", "kind": "goal", "body": "Calendar winner"}],
            }}}
            return {"accepted": original_bind_input(owner, lean, winner)}
        request.mark_publication_possible()
        if destination == "status-before-bind" and caller == "calendar":
            raise OSError("fixture lost the bind reply before committing input")
        result = original_bind_input(owner, lean, request.accepted)
        if destination == "ambiguous":
            raise OSError("fixture lost the native reply after commit")
        return {"accepted": result}

    def write_start(
        request: ipc.NativeSavedTurnStartRequest, *, caller: str,
    ) -> dict[str, Any]:
        child, adapter = assert_borrow(request, caller)
        expired_publications.append(request.mark_publication_possible)
        target = request.conversation_id
        starts.append((target, request.action, caller))
        assert child.payload["operation"] == f"{request.action}_saved"
        accepted = {"request": child.payload["request"]}
        assert request.turn_id == accepted["request"]["turn_id"]
        assert (
            request.conversation_revision == accepted["request"]["conversation_revision"]
        )
        key = adapter.payload["idempotency_key"]
        assert request.calendar_source_key == key
        assert native_ledger_calls[-1] == (caller, "recover-source")
        source = ScheduledSourceLedger(data, "defaults").recover_source(
            key, request.turn_id,
        )
        assert source is not None
        assert original_recover_input(owner, source) == accepted
        assert request.source_digest == canonical_digest(source)
        assert request.input_digest == canonical_digest(accepted)
        assert (request.source_digest != request.input_digest) == (target == "winner")
        with sqlite3.connect(owner.path) as connection:
            identities = connection.execute(
                "SELECT source_digest, accepted_digest FROM saved_inputs WHERE id=?",
                (request.turn_id,),
            ).fetchone()
        assert identities == (request.source_digest, request.input_digest)
        assert owner.get(request.turn_id)["status"] == "queued"
        if request.action == "begin":
            if target == "legacy":
                raise NativeProviderRegistryRequiresLegacyRead()
            # Calendar preparation already owns the accepted queued record.
            return {"claimed": False, "turn": owner.get(request.turn_id)}
        if target == "legacy-claim":
            raise NativeProviderRegistryRequiresLegacyRead()
        if target == "claim-lost":
            # An independent executor already won before this writer could publish.
            assert owner.claim_saved(accepted)["claimed"]
            result = owner.claim_saved(accepted)
            assert not result["claimed"]
            return result
        request.mark_publication_possible()
        if target == "claim-unconfirmed":
            raise OSError("fixture lost the claim reply before commit")
        result = owner.claim_saved(accepted)
        assert result["claimed"]
        if target == "claim-committed":
            raise OSError("fixture lost the claim reply after commit")
        return result

    def serve_start(
        request: ipc.NativeSavedTurnStartRequest, *, caller: str,
    ) -> dict[str, Any]:
        nonlocal in_turn_start
        assert not in_turn_start
        in_turn_start = True
        try:
            return write_start(request, caller=caller)
        finally:
            in_turn_start = False

    SavedStep = Callable[[ipc.NativeSavedOrchestrationRequest], Mapping[str, Any]]

    def capture_step(capture: Callable[[], SavedStep | None]) -> SavedStep | None:
        # Publish the mock socket only while capturing the Calendar endpoint.
        with monkeypatch.context() as socket_capture:
            socket_capture.setattr(ipc, "_capture_launcher", lambda: launcher)
            return capture()

    _publish_native_runtime_fixture(monkeypatch)
    def ledger_exchange(request: ipc.NativeScheduledSourceLedgerRequest, *, caller: str):
        assert not (in_turn_start or in_saved_step), "the Launcher is serving another request"
        request.assert_current()
        assert request.caller == caller
        assert request.context.profile_id == "defaults"
        native_ledger_calls.append((caller, request.operation))
        # Exercise the same durable owner file that the actual Rust job opens.
        ledger = ScheduledSourceLedger(data, request.context.profile_id)
        operation = getattr(ledger, request.operation.replace("-", "_"))
        return {"value": operation(**request.input)}

    monkeypatch.setattr(
        ipc, "capture_launcher_scheduled_source_ledger",
        lambda caller: partial(ledger_exchange, caller=caller),
    )

    def broker_status_exchange(
        request: ipc.NativeJobDispatchStatusRequest,
    ) -> bytes | ipc.NativeJobDispatchStatusFinal | None:
        assert not (in_turn_start or in_saved_step)
        request.assert_current()
        broker = observed["rumi_job_action_broker_pack.job-action-broker"]
        scheduler = observed["rumi_scheduler_runtime_pack.scheduler-control"]
        key = request.input["key"]
        assert broker.payload == {
            "operation": "status", "profile_id": "defaults", "idempotency_key": key,
        }
        assert scheduler.payload == {"operation": "tick", "limit": 20}
        assert request.context is broker.context
        assert request.context.profile_id == "defaults"
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == broker.deadline_monotonic
        assert broker.cancellation_requested is scheduler.cancellation_requested
        assert_signed_chain((broker, scheduler), manual=False)
        assert len(pinned_broker_owners) == 1
        native_broker_calls.append((key, request.operation))
        expired_callbacks.append(request.assert_current)
        row = jobs._read()["entries"].get(key)
        if request.operation == "read":
            assert request.mark_publication_possible is None
            assert request.input == {"key": key}
            if row is None:
                return None
            occurrence = row["dispatch_envelope"]
            assert key == f"{occurrence['schedule_id']}:{occurrence['lease_id']}"
            assert schedules.get(occurrence["schedule_id"])["lease_id"] == (
                occurrence["lease_id"]
            )
            encoded = json.dumps(row, ensure_ascii=False).encode("utf-8")
            if key == terminal_broker_key:
                assert row["status"] == "completed"
                return ipc.NativeJobDispatchStatusFinal(encoded)
            assert key not in broker_observations
            broker_observations[key] = encoded
            return encoded
        assert request.operation == "settle"
        assert set(request.input) == {"key", "observed", "status", "result"}
        encoded = base64.b64decode(request.input["observed"], validate=True)
        assert encoded == broker_observations[key]
        entry = json.loads(encoded)
        assert entry == row
        assert broker_status_queries.count(key) == 1
        entry["status"] = request.input["status"]
        entry["result"] = json.loads(
            base64.b64decode(request.input["result"], validate=True),
        )
        request.assert_current()
        if entry["dispatch_envelope"]["schedule_id"] == "status-before-bind":
            # The retained codec can decline after the one real adapter query.
            # Production must settle that result through its original owner.
            legacy_broker_settlements.append(key)
            raise ipc.NativeJobDispatchStatusLegacyCodec()
        assert request.mark_publication_possible is not None
        request.mark_publication_possible()
        settled = JobActionBroker._finish(jobs, key, entry)
        request.assert_current()
        return json.dumps(settled, ensure_ascii=False).encode("utf-8")

    monkeypatch.setattr(
        ipc, "capture_launcher_job_dispatch_status", lambda: broker_status_exchange,
    )
    monkeypatch.delenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION", raising=False)
    monkeypatch.delenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MANIFEST", raising=False)
    for suffix, capture in (
        ("", "capture_launcher_calendar_saved_orchestration_step"),
        ("_MANUAL", "capture_launcher_manual_calendar_saved_orchestration_step"),
        ("_STATUS", "capture_launcher_calendar_status_saved_orchestration_step"),
    ):
        monkeypatch.setenv(
            f"TOBKIRI_NATIVE_CALENDAR{suffix}_SAVED_ORCHESTRATION_MANIFEST", manifest,
        )
        monkeypatch.setattr(ipc, capture, partial(capture_step, getattr(ipc, capture)))
    monkeypatch.setattr(ipc, "_invoke", launcher_step)
    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    monkeypatch.setattr(packvm, "invoke", packvm_invoke)
    monkeypatch.setattr(
        ipc, "capture_launcher_calendar_turn_start_writer",
        lambda: partial(serve_start, caller="calendar"),
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_manual_calendar_turn_start_writer",
        lambda: partial(serve_start, caller="calendar-manual"),
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_calendar_status_turn_start_writer",
        lambda: partial(serve_start, caller="calendar-status"),
    )
    monkeypatch.setattr(production_v4, "bind_production_wake_v4", bind_wake)
    monkeypatch.setattr(
        production_v4, "_load_verified_host_provider_factory", load_factory,
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_input_writer",
        lambda caller="saved-turn": (
            partial(write, caller=caller)
            if caller in {"calendar", "calendar-manual", "calendar-status"} else None
        ),
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_calendar_calculator",
        lambda caller="calendar": caller in calculator_roles.values(),
    )
    if incoming:
        monkeypatch.setattr(
            ipc, "capture_launcher_incoming_calendar_calculator",
            lambda caller="calendar": caller == source_role,
        )
        monkeypatch.setattr(
            ipc, "capture_launcher_incoming_ordinary_calculator", lambda: False,
        )

        def ordinary_step(request: ipc.NativeSavedOrchestrationRequest) -> Mapping[str, Any]:
            request.assert_current()
            assert request.caller == "saved-turn" and request.calendar_source is None
            return saved_conversation.tobkiri_packvm_invoke(
                "saved_complete", dict(request.input),
            )

        monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION", "1")
        monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MANIFEST", manifest)
        monkeypatch.setattr(
            ipc, "capture_launcher_saved_orchestration_step", lambda: ordinary_step,
        )
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_calculator_wasm",
        lambda: ("sha256:" + "c" * 64, evaluate_calculator, validate_calculator),
    )
    monkeypatch.setattr(
        AuthorityApprovalWindowController, "open_authority_approval_window",
        observe_approval_window,
    )

    def reject_python_calculator(_expression: str) -> None:
        pytest.fail("Calendar Calculator validation used Python")

    monkeypatch.setattr(saved_tool_consent, "calculate", reject_python_calculator)
    if incoming:
        monkeypatch.setattr(calculator, "calculate", reject_python_calculator)
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((packvm,)),
        authority_approval_window_open=approve_calculator,
    ) as (server, session, authority):
        original_dispatch = session.broker._dispatch

        def dispatch(backend: Any, envelope: Any, *args: Any, **kwargs: Any) -> Any:
            observed[envelope.operation_id] = envelope
            if (
                envelope.operation_id == "rumi_turn_runtime_pack.chat-saved-job-adapter"
                and envelope.payload["operation"] == "status"
            ):
                broker_status_queries.append(envelope.payload["idempotency_key"])
            if envelope.operation_id == "rumi_turn_runtime_pack.turn-lifecycle":
                lifecycle_calls.append(envelope.payload["operation"])
                if envelope.payload["operation"] == "claim_saved":
                    request = envelope.payload["request"]
                    if request["turn_id"].startswith("calendar:"):
                        calendar_claims[request["conversation_id"]] = envelope
            if envelope.operation_id == "saved_complete":
                request = envelope.payload["request"]
                target = request["conversation_id"]
                if isinstance(backend, NativeSavedOrchestrationBackend):
                    assert backend.status.execution_kind is ExecutionKind.WASM
                    assert (
                        backend.status.backend_digest
                        == envelope.context.target_backend_digest
                    )
                    if incoming and target == recipient_id:
                        turn_id = request["turn_id"]
                        assert turn_id not in ordinary_guests
                        ordinary_guests[turn_id] = envelope
                    else:
                        assert target not in native_envelopes
                        native_envelopes[target] = envelope
                else:
                    assert backend is packvm
            try:
                result = original_dispatch(backend, envelope, *args, **kwargs)
                if (
                    envelope.operation_id == "rumi_turn_runtime_pack.turn-lifecycle"
                    and envelope.payload["operation"] == "claim_saved"
                    and envelope.payload["request"]["conversation_id"] in {
                        "claim-broker-ack", "manual-claim-broker-ack",
                    }
                ):
                    raise OSError("fixture lost the committed nested Broker acknowledgement")
                return result
            except Exception as error:
                errors.append((envelope.operation_id, str(error.__cause__ or error)))
                raise

        monkeypatch.setattr(session.broker, "_dispatch", dispatch)
        assert len(wakes) == 1
        conversations = ConversationStore("defaults", user_data_root=data)
        schedules = ScheduleStore("defaults", root=data)
        jobs = JobActionBroker(None, "defaults", root=data, canonical=True)

        def set_lease_expiry(schedule_id: str, expires_at_ms: int) -> None:
            # Only advance the fixture's finite lease; keep the signed owner state
            # and its exact occurrence ID for the real Scheduler recovery call.
            snapshot = schedules._read()
            snapshot["schedules"][schedule_id]["lease_expires_at_ms"] = expires_at_ms
            schedules._write(snapshot)

        def turn_ids() -> list[str]:
            with sqlite3.connect(owner.path) as connection:
                rows = connection.execute("SELECT id FROM turns ORDER BY id")
                return [row[0] for row in rows]

        def calculator_observations() -> tuple[Any, ...]:
            return (
                len(ai_calls), len(calculator_validation), len(calculator_evaluation),
                tuple(calculator_commands), dict(calculator_approval_ids),
                {target: tuple(trace) for target, trace in calculator_trace.items()},
            )

        if incoming:
            native_roles = {source_id: source_role}
            for conversation_id in (source_id, recipient_id):
                conversations.create(
                    {"id": conversation_id, "model_reference": "model-profile-1"},
                    expected_revision=conversations.snapshot()["revision"],
                )
            cookie, csrf, origin = _authenticate(server)
            headers = {
                "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            }
            selection = {
                "mode": "manual", "include": ["calculator"], "scope": "conversation",
            }
            status, seeded, _ = _request(
                server, "POST", _contract("POST", "/api/chat/turn"),
                body={"request": {
                    "turn_id": "seed", "conversation_id": recipient_id,
                    "conversation_revision": 1, "content": seed_text,
                    "tool_selection": selection,
                }},
                headers=headers, timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            assert status == 200 and seeded["data"]["status"] == "completed", seeded
            assert owner.delivery_target_settings(recipient_id) == {"tool_selection": selection}
            schedules.apply("create", {
                "schedule_id": source_id, "name": source_id, "action_id": "chat.saved",
                "payload": {
                    "profile_id": "defaults", "conversation_id": source_id,
                    "message": source_text, "action_approval_mode": "ask",
                    "tool_selection": {"mode": "manual", "include": ["chat_send_message"]},
                },
                "next_run_at_ms": schedules.clock() + 86400000 if mode == "manual" else 1,
                "interval_ms": 0, "max_attempts": 1,
                "expected_revision": schedules.snapshot()["revision"],
            })
            if mode == "automatic":
                wakes[0].arm(86400000)
                outcome = wakes[0]._invoke(source_id, lambda: None, threading.Event())
            else:
                headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
                path = _contract("POST", f"/api/agent/schedules/{source_id}/trigger")

                def trigger() -> tuple[int, dict[str, Any]]:
                    status, response, _ = _request(
                        server, "POST", path, body={}, headers=headers, timeout_seconds=300,
                    )
                    return status, response

                status, response = trigger()
                assert status == 200 and response["success"], (response, errors)
                assert response["data"]["status"] == "ok", (response, errors)
                outcome = response["data"]["data"]
            assert outcome["count"] == 1, (outcome, errors, delivery_trace)
            assert delivery_trace[:2] == ["source-intent", "source-approved"]
            assert calculator_trace[recipient_id] == [
                "intent", "validate", "approved", "evaluate", "model-result",
            ]
            assert set(calculator_commands) == {
                *send_approval_ids, calculator_approval_ids[recipient_id],
            }
            assert len(calculator_commands) == 2
            assert len(calculator_validation) == len(calculator_evaluation) == 1
            root_operation = (
                "rumi_schedule_store_pack.calendar-manage" if mode == "manual"
                else "rumi_scheduler_runtime_pack.scheduler-control"
            )
            root = observed[root_operation].context
            assert all(
                approval.presentation_owner_principal_id == root.caller_principal.value
                and approval.presentation_owner_session_id == root.caller_session_id
                for approval in calculator_commands.values()
            )
            source = native_envelopes[source_id]
            source_turn = source.payload["request"]["turn_id"]
            delivery_id = "message-delivery:" + canonical_digest(
                ["defaults", source_turn, send_call_id, recipient_id],
            ).removeprefix("sha256:")
            recipient_turn = "delivery:" + canonical_digest(
                ["defaults", delivery_id, recipient_id],
            ).removeprefix("sha256:")
            assert set(ordinary_guests) == {"seed", recipient_turn}
            recipient = ordinary_guests[recipient_turn]
            assert recipient.lease.token != source.lease.token
            assert recipient.cancellation_requested is not source.cancellation_requested
            assert recipient.payload["request"]["tool_selection"] == selection
            assert owner.get(recipient_turn)["status"] == "completed"
            def recipient_history() -> list[tuple[str, str]]:
                return [
                    (item["role"], item["content"])
                    for item in conversations.get(recipient_id)["messages"]
                ]

            expected_history = [
                ("user", seed_text), ("assistant", "Ready"),
                ("user", delivery_text), ("assistant", calculator_text),
            ]
            assert recipient_history() == expected_history
            receipt = conversations.saved_receipt(recipient_turn)
            assert receipt is not None
            for request in (*calculator_validation, *calculator_evaluation):
                with pytest.raises((AuthorityDenied, PermissionError)):
                    request.assert_current()
            before_retry = (
                *calculator_observations(), tuple(delivery_trace),
                tuple(send_approval_ids), turn_ids(),
            )
            if mode == "automatic":
                retry = wakes[0]._invoke("retry-completed", lambda: None, threading.Event())
                assert retry["count"] == 0
            else:
                assert trigger() == (status, response)
            assert before_retry == (
                *calculator_observations(), tuple(delivery_trace),
                tuple(send_approval_ids), turn_ids(),
            )
            assert recipient_history() == expected_history
            assert conversations.saved_receipt(recipient_turn) == receipt
            assert outcome["dispatched"][0]["result"]["status"] == "completed", (
                outcome, errors, delivery_trace, calculator_trace,
            )
            assert delivery_trace == ["source-intent", "source-approved", "source-result"]
            assert owner.get(source_turn)["status"] == "completed"
            return

        def assert_native_completion(destination: str, turn: Mapping[str, Any]) -> None:
            assert turn["status"] == "completed", (turn, errors)
            assert sum(event["name"] == "turn.running" for event in turn["events"]) == 1
            messages = conversations.get(destination)["messages"]
            assert [(msg["role"], msg["content"]) for msg in messages] == [
                ("user", calculator_messages.get(destination, "Hi")),
                ("assistant", "Calendar fixture"),
            ]
            receipt = conversations.saved_receipt(turn["id"])
            assert receipt["result_reference"] == turn["result_reference"]

        manual = mode == "manual"
        recovery_inputs = {
            "ambiguous": ["recover_saved_input"],
            "status-before-bind": ["recover_saved_input", "bind_saved_input"],
        } if not manual else {}
        if manual:
            cookie, csrf, origin = _authenticate(server)
            fresh_native = ("manual-complete",)
            continued = ()
            unknown_after_claim = ("manual-claim-broker-ack",)
            destinations = (*fresh_native, *unknown_after_claim)
            skipped_start = ()
        else:
            wakes[0].arm(86400000)
            fresh_native = ("complete", "legacy", "winner")
            continued = ("legacy-claim",)
            unknown_after_claim = ("claim-committed", "claim-broker-ack", "claim-lost")
            destinations = (
                *fresh_native, *continued, *recovery_inputs, "status-no-source",
                "claim-unconfirmed",
                *unknown_after_claim,
            )
            skipped_start = (*recovery_inputs, "status-no-source")
        dispatch_role = "calendar-manual" if manual else "calendar"
        native_roles = dict.fromkeys(fresh_native, dispatch_role)
        native_roles.update(dict.fromkeys(recovery_inputs, "calendar-status"))
        for destination in destinations:
            conversations.create(
                {"id": destination, "model_reference": "model-profile-1"},
                expected_revision=conversations.snapshot()["revision"],
            )
            intent = {
                "profile_id": "defaults", "conversation_id": destination, "message": "Hi",
            }
            if destination in calculator_roles:
                intent.update(
                    message=calculator_messages[destination],
                    tool_selection={"mode": "manual", "include": ["calculator"]},
                    action_approval_mode="ask",
                )
            schedules.apply("create", {
                "schedule_id": destination,
                "name": destination,
                "action_id": "chat.saved",
                "payload": intent,
                "next_run_at_ms": schedules.clock() + 86400000 if manual else 1,
                "interval_ms": 0,
                "max_attempts": 1,
                "expected_revision": schedules.snapshot()["revision"],
            })
            previous_calls = len(lifecycle_calls)
            previous_borrows = len(borrows)
            if manual:
                if destination in fresh_native:
                    # The shipped client sends a concrete schedule path and empty body.
                    path = f"/api/agent/schedules/{destination}/trigger"
                    body = {}
                else:
                    path = "/api/agent/schedules/{schedule_id}/trigger"
                    body = {"schedule_id": destination}
                request_headers = {
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                }

                def trigger() -> tuple[int, dict[str, Any]]:
                    status, response, _ = _request(
                        server, "POST", _contract("POST", path),
                        body=body, headers=request_headers,
                        # The signed Calendar Manage operation permits 300 seconds.
                        # Its HTTP fixture also includes the pre-dispatch capture.
                        timeout_seconds=300,
                    )
                    return status, response

                status, response = trigger()
                assert status == 200 and response["success"], (response, errors)
                calls_before_retry = list(lifecycle_calls)
                calculator_before_retry = calculator_observations()
                assert trigger() == (status, response)
                assert lifecycle_calls == calls_before_retry
                assert calculator_observations() == calculator_before_retry
                if destination in unknown_after_claim:
                    active_lease = schedules.get(destination)
                    assert active_lease["status"] == "running"
                    set_lease_expiry(destination, 1)
                    request_headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
                    control = "rumi_scheduler_runtime_pack.scheduler-control"
                    prior_control = observed[control]
                    conflict_status, conflict = trigger()
                    assert conflict_status >= 400 and not conflict["success"], conflict
                    assert observed[control] is not prior_control
                    assert observed[control].payload["operation"] == "trigger"
                    assert lifecycle_calls == calls_before_retry
                    assert schedules.get(destination)["lease_id"] == (
                        active_lease["lease_id"]
                    )
                    set_lease_expiry(destination, active_lease["lease_expires_at_ms"])
                facade = response["data"]
                assert facade["status"] == "ok", facade
                result = facade["data"]
                assert result["triggered"]["id"] == destination
                assert result["count"] == 1
            else:
                # Invoke the binding's original callback as a delivered wake.
                result = wakes[0]._invoke(destination, lambda: None, threading.Event())
            input_calls = (
                ["recover_saved_input"] if destination == "status-no-source"
                else ["recover_saved_input", "bind_saved_input"]
            )
            expected_calls = list(input_calls)
            if destination not in skipped_start:
                expected_calls += ["begin_saved", "claim_saved"]
            assert lifecycle_calls[previous_calls:] == expected_calls, (result, errors)
            assert borrows[previous_borrows:] == [
                (destination, operation, dispatch_role) for operation in input_calls
            ], (result, errors)
            job = result["dispatched"][0]["result"]
            adapter = observed["rumi_turn_runtime_pack.chat-saved-job-adapter"]
            key = adapter.payload["idempotency_key"]
            turn_id = "calendar:" + canonical_digest(
                ["defaults", destination, key],
            ).removeprefix("sha256:")
            source = ScheduledSourceLedger(data, "defaults").recover_source(key, turn_id)
            turn = owner.get(turn_id)
            if destination == "status-no-source":
                assert source is None
                assert turn["status"] == "cancelled"
            else:
                assert source is not None
                accepted = original_recover_input(owner, source)
                if destination == "status-before-bind":
                    assert accepted is None
                    assert turn["input_digest"] == canonical_digest(source)
                else:
                    assert accepted is not None
                    assert ("task_context" in accepted["request"]) == (
                        destination == "winner"
                    )
                    assert turn["input_digest"] == canonical_digest(accepted)
            claimed_events = [
                event for event in turn["events"] if event["name"] == "turn.running"
            ]
            if destination in fresh_native:
                assert job["status"] == "completed", (job, errors, calculator_trace)
                assert_native_completion(destination, turn)
            else:
                assert job["status"] == "reconciliation_required", (job, errors)
                assert conversations.get(destination)["messages"] == []
            if destination in continued:
                assert turn["status"] == "failed", (job, errors, continuation)
                assert turn["events"][-1]["details"]["error_code"] == (
                    "AI_COMPLETION_UNAVAILABLE"
                )
                assert len(claimed_events) == 1
            elif destination not in (*fresh_native, "status-no-source"):
                possibly_claimed = destination in unknown_after_claim
                assert turn["status"] == ("running" if possibly_claimed else "queued")
                assert len(claimed_events) == int(possibly_claimed)
                assert owner.recover_calendar_preparation(
                    turn_id=turn_id, occurrence_key=key, source=intent,
                )["status"] == ("started" if possibly_claimed else "bound")
            if not manual and destination in {
                *recovery_inputs, "status-no-source", "claim-unconfirmed",
            }:
                if destination in calculator_roles:
                    assert calculator_trace[destination] == []
                    assert destination not in calculator_approval_ids
                active_lease = schedules.get(destination)
                assert active_lease["status"] == "running"
                baseline_jobs = jobs._read()
                original_entry = baseline_jobs["entries"][key]
                assert original_entry["status"] == "reconciliation_required"
                if destination == "claim-unconfirmed":
                    # Simulate an old retained record without an adapter binding.
                    missing_binding = jobs._read()
                    del missing_binding["entries"][key]["provider_binding"]
                    jobs._write(missing_binding)
                previous_calls = len(lifecycle_calls)
                previous_borrows = len(borrows)
                previous_starts = len(starts)
                previous_broker_calls = len(native_broker_calls)
                previous_status_queries = len(broker_status_queries)
                recovered_broker_keys[destination] = key
                previous_turns = turn_ids()
                previous_native = tuple(native_envelopes)
                adapter_operation = "rumi_turn_runtime_pack.chat-saved-job-adapter"
                previous_adapter = observed[adapter_operation]
                set_lease_expiry(destination, 1)
                try:
                    recovered = wakes[0]._invoke(
                        f"recover-{destination}", lambda: None, threading.Event(),
                    )
                finally:
                    if destination not in recovery_inputs:
                        set_lease_expiry(destination, active_lease["lease_expires_at_ms"])
                    if destination == "claim-unconfirmed":
                        jobs._write(baseline_jobs)
                retained_entries = jobs._read()["entries"]
                assert set(retained_entries) == set(baseline_jobs["entries"])
                assert {
                    retained_key: entry for retained_key, entry in retained_entries.items()
                    if retained_key != key
                } == {
                    retained_key: entry
                    for retained_key, entry in baseline_jobs["entries"].items()
                    if retained_key != key
                }
                expected_broker_operations = (
                    ("read",) if destination == "claim-unconfirmed"
                    else ("read", "settle")
                )
                assert native_broker_calls[previous_broker_calls:] == [
                    (key, operation) for operation in expected_broker_operations
                ], (recovered, errors)
                assert broker_status_queries[previous_status_queries:] == (
                    [] if destination == "claim-unconfirmed" else [key]
                )
                assert turn_ids() == previous_turns
                if destination in recovery_inputs:
                    inputs = recovery_inputs[destination]
                    assert lifecycle_calls[previous_calls:] == [
                        *inputs, "begin_saved", "claim_saved",
                    ], (recovered, errors)
                    assert borrows[previous_borrows:] == [
                        (destination, operation, "calendar-status")
                        for operation in inputs
                    ]
                    assert starts[previous_starts:] == [
                        (destination, action, "calendar-status")
                        for action in ("begin", "claim")
                    ]
                    assert ScheduledSourceLedger(data, "defaults").recover_source(
                        key, turn_id,
                    ) == source
                    recovered_turn = owner.get(turn_id)
                    assert_native_completion(destination, recovered_turn)
                    assert recovered["count"] == 1 and recovered["pending"] == [], (
                        recovered, errors,
                    )
                    resumed = recovered["dispatched"][0]
                    assert resumed["schedule_id"] == destination and resumed["recovered"]
                    schedule = schedules.get(destination)
                    assert schedule == resumed["schedule"]
                    assert schedule["status"] == "completed"
                    assert schedule["execution_count"] == 1
                    assert [item["lease_id"] for item in schedule["history"]] == [
                        active_lease["lease_id"],
                    ]
                    assert retained_entries[key]["status"] == "completed"
                    assert tuple(native_envelopes) == (*previous_native, destination)
                    if destination in calculator_roles:
                        calculator_before_retry = calculator_observations()
                        receipt = conversations.saved_receipt(turn_id)
                        repeated = wakes[0]._invoke(
                            f"retry-completed-{destination}", lambda: None, threading.Event(),
                        )
                        assert all(
                            item["schedule_id"] != destination
                            for item in (*repeated["dispatched"], *repeated["pending"])
                        )
                        assert calculator_observations() == calculator_before_retry
                        assert conversations.saved_receipt(turn_id) == receipt
                        assert schedules.get(destination) == schedule
                else:
                    assert recovered["count"] == 0
                    assert len(recovered["pending"]) == 1
                    pending = recovered["pending"][0]
                    assert pending["schedule_id"] == destination
                    assert pending["result"]["idempotency_key"] == key
                    assert pending["result"]["status"] == "reconciliation_required"
                    assert schedules.get(destination)["lease_id"] == (
                        active_lease["lease_id"]
                    )
                    assert tuple(native_envelopes) == previous_native
                    assert owner.get(turn_id) == turn
                    assert lifecycle_calls[previous_calls:] == []
                    assert borrows[previous_borrows:] == []
                    assert starts[previous_starts:] == []
                    if destination == "claim-unconfirmed":
                        assert pending["result"]["reason"] == (
                            "retained_job_provider_unavailable"
                        )
                        assert observed[adapter_operation] is previous_adapter
                    else:
                        no_source = observed[adapter_operation]
                        assert no_source is not previous_adapter
                        assert no_source.payload["operation"] == "status"
            if not manual and schedules.get(destination)["status"] == "running":
                # Keep this fixture occurrence pending across later, unrelated ticks.
                # Recovery above expires exactly the lease under test. Real time spent
                # verifying signed fixtures must not expire earlier cases as well.
                set_lease_expiry(destination, schedules.clock() + 86400000)
        assert legacy == ([] if manual else ["legacy", "claim-unconfirmed"])
        # The legacy claim calls the idempotent begin internally.
        assert legacy_start == ([] if manual else [
            ("legacy", "begin"),
            ("legacy-claim", "claim"),
            ("legacy-claim", "begin"),
        ])
        assert starts == [
            (
                target, action,
                "calendar-status" if target in recovery_inputs else dispatch_role,
            )
            for target in destinations
            if target not in skipped_start or target in recovery_inputs
            for action in ("begin", "claim")
        ]
        assert len(releases) == (0 if manual else 1)
        ledger_roles = {"calendar-manual"} if manual else {"calendar", "calendar-status"}
        assert {caller for caller, _ in native_ledger_calls} == ledger_roles
        assert all((caller, "admit") in native_ledger_calls for caller in ledger_roles)
        assert all((caller, "finish") in native_ledger_calls for caller in ledger_roles)
        assert continuation == list(continued)
        assert native_broker_calls == [
            (key, operation)
            for destination, key in recovered_broker_keys.items()
            for operation in (
                ("read",) if destination == "claim-unconfirmed"
                else ("read", "settle")
            )
        ]
        assert set(broker_observations) == set(recovered_broker_keys.values())
        assert broker_status_queries == [
            key for destination, key in recovered_broker_keys.items()
            if destination != "claim-unconfirmed"
        ]
        assert legacy_broker_settlements == (
            [] if manual else [recovered_broker_keys["status-before-bind"]]
        )
        assert list(native_envelopes) == list(native_roles)
        assert set(native_identities) == set(native_roles.values())
        assert all(
            len(set(values)) == len(native_identities)
            for values in zip(*native_identities.values(), strict=True)
        )
        assert native_steps == {
            target: (
                [None, "read", "user", "ai", "tool", "ai", "assistant"]
                if target in calculator_roles else [None, "read", "user", "ai", "assistant"]
            )
            for target in native_roles
        }
        for envelope in native_envelopes.values():
            lease, lease_state = authority.inspect_lease_token(
                envelope.lease.token.decode("ascii"),
            )
            assert lease_state is LeaseState.COMMITTED
            assert lease.caller.function_id == (
                "rumi_turn_runtime_pack.chat-saved-job-adapter"
            )
        additional_model_turns = len(calculator_roles)
        assert len(ai_calls) == len(native_roles) + additional_model_turns
        assert all(trace == [
            "intent", "validate", "approved", "evaluate", "model-result",
        ] for trace in calculator_trace.values())
        assert len(calculator_commands) == len(calculator_approval_ids) == (
            additional_model_turns
        )
        expected_callers = list(calculator_roles.values())
        assert [request.caller for request in calculator_validation] == expected_callers
        assert [request.caller for request in calculator_evaluation] == expected_callers
        for calculator_request in (*calculator_validation, *calculator_evaluation):
            with pytest.raises(AuthorityDenied, match="parent changed"):
                calculator_request.assert_current()
        for request in native_requests:
            with pytest.raises(ValueError, match="saved guest request is cancelled"):
                request.assert_current()

        # Calendar's marker alone must leave ordinary saved turns on PackVM.
        if not manual:
            # The Broker may already have committed the result before the
            # scheduler reconciles the expired occurrence.
            terminal_destination = "claim-unconfirmed"
            terminal_broker_key = recovered_broker_keys[terminal_destination]
            persisted = jobs._read()
            completed = persisted["entries"][terminal_broker_key]
            completed["status"] = "completed"
            completed["result"] = {"status": "completed", "output": "already saved"}
            completed.pop("provider_binding", None)
            jobs._write(persisted)
            ledger_before = jobs.path.read_bytes()
            set_lease_expiry(terminal_destination, 1)
            broker_calls_before = len(native_broker_calls)
            status_queries_before = list(broker_status_queries)
            turns_before = turn_ids()

            def forbid_broker_status(*args: Any, **kwargs: Any) -> None:
                pytest.fail("a verified terminal row must bypass Python Broker status")

            with monkeypatch.context() as closed_status:
                closed_status.setattr(pinned_broker_owners[0], "_status", forbid_broker_status)
                terminal = wakes[0]._invoke(
                    "recover-terminal", lambda: None, threading.Event(),
                )
            assert terminal["count"] == 1 and terminal["pending"] == []
            resumed = terminal["dispatched"][0]
            recovered_schedule = schedules.get(terminal_destination)
            assert resumed == {
                "schedule_id": terminal_destination,
                "schedule": recovered_schedule,
                "recovered": True,
            }
            assert recovered_schedule["status"] == "completed"
            assert native_broker_calls[broker_calls_before:] == [(terminal_broker_key, "read")]
            assert broker_status_queries == status_queries_before
            assert jobs.path.read_bytes() == ledger_before
            assert turn_ids() == turns_before

            conversations.create(
                {"id": "ordinary", "model_reference": "model-profile-1"},
                expected_revision=conversations.snapshot()["revision"],
            )
            cookie, csrf, origin = _authenticate(server)
            status, response, _ = _request(
                server, "POST", _contract("POST", "/api/chat/turn"),
                body={"request": {
                    "turn_id": "ordinary-turn", "conversation_id": "ordinary",
                    "conversation_revision": 1, "content": "Ordinary fixture",
                }},
                headers={"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                         "X-Tobkiri-Request-ID": str(uuid.uuid4())},
                timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            assert status == 200 and response["data"]["status"] == "completed", (
                response, errors,
            )
            assert list(native_envelopes) == list(native_roles)
            assert len(ai_calls) == len(native_roles) + additional_model_turns + 1
        for guard in (*expired_callbacks, *expired_publications):
            with pytest.raises(PermissionError):
                guard()
