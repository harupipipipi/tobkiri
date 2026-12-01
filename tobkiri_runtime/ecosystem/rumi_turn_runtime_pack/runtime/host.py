"""Captured turn contracts share durable owner state, never execution authority."""

from __future__ import annotations

from tobkiri_protocol.saved_conversation import saved_guidance_context

import re
from contextlib import nullcontext
import time
from typing import Any, Mapping

from core_runtime.host_provider_backend_v4 import (
    CapturedHostProviderV4,
    HostProviderCaptureContextV4,
    HostProviderContributionV4,
    HostProviderInvocationContextV4,
    SavedTurnSettlementPort,
)
from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
from ecosystem.rumi_turn_runtime_pack.runtime.delivery import delivery_host_factory
from ecosystem.rumi_turn_runtime_pack.runtime.progress_host import progress_operation
from ecosystem.rumi_turn_runtime_pack.runtime.input_context import execute_with_input_context
from ecosystem.rumi_turn_runtime_pack.runtime.saved import (
    validate_saved_turn_start,
    RECONCILE_CONTRACTS, SAVED_CONTRACTS, execute_saved_turn, reconcile_saved_turn,
)
from ecosystem.rumi_turn_runtime_pack.runtime.turns import TurnConflict
from tobkiri_protocol.canonical import canonical_json

_PACK = "rumi_turn_runtime_pack"
_CONTRACTS = {
    "lifecycle": ("tobkiri.action.turn.lifecycle.v1", "turn-lifecycle"),
    "resource": ("tobkiri.resource.turn.v1", "turn-resource"),
    "events": ("tobkiri.event.turn.v1", "turn-events"),
    "saved": ("tobkiri.action.turn.saved.v1", "turn-saved"),
    "reconcile": ("tobkiri.action.turn.reconcile.v1", "turn-reconcile"),
    "stop": ("tobkiri.action.turn.stop.v1", "turn-stop"),
    "guidance": ("tobkiri.action.turn.guidance.v1", "turn-guidance"),
    "progress": ("tobkiri.action.turn.progress.v1", "turn-progress"),
    "progress-resource": ("tobkiri.resource.turn.progress.v1", "turn-progress-resource"),
}
_MUTATIONS = {
    "transition": ({"status"}, {"details"}),
    "steer": ({"guidance"}, set()),
    "handoff": ({"target"}, set()),
    "consume_guidance": (set(), {"guidance_ids"}),
    "cancel_guidance": ({"guidance_id"}, set()),
}
_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,255}\Z")
_GUIDANCE_KEYS = {
    "prompt", "target_type", "target_id", "conversation_id",
    "visible", "auto_send", "metadata",
}
_STOP_REGISTRATION_WAIT_SECONDS = 3.0
_STOP_REGISTRATION_POLL_SECONDS = 0.02


class TurnHostFactoryV4:
    """Bind one exact turn function to a captured Profile and data root."""

    def __init__(self, kind: str) -> None:
        """Select only a statically declared owner contract."""
        self.contract_id, operation = _CONTRACTS[kind]
        self.kind = kind
        self.function_id = f"{_PACK}.turn-runtime.{kind}"
        self.operation_id = f"{_PACK}.{operation}"
        self.saved_turn_settlement_v1 = kind in {"saved", "reconcile"}
        self.cancellation_group = "saved-turn" if kind in {"saved", "stop"} else None
        self.cancellation_role = {"saved": "execute", "stop": "stop"}.get(kind)

    def capture(self, context: HostProviderCaptureContextV4) -> CapturedHostProviderV4:
        """Capture immutable routing identity without creating durable files."""
        if (
            context.user_data_root is None
            or not context.profile_id
            or len(context.provider_bindings) != 1
        ):
            raise PermissionError("turn capture is incomplete")
        binding = context.provider_bindings[0]
        operation = binding.operation
        if (
            binding.function.function_id != self.function_id
            or operation.contract_id != self.contract_id
            or operation.operation_id != self.operation_id
            or operation.contract_version != "1.0.0"
        ):
            raise PermissionError("turn capture binding is invalid")
        domain_id = context.domain_ids.get(
            (self.contract_id, self.operation_id, binding.principal_ref.value)
        )
        if not domain_id:
            raise PermissionError("turn capture domain is unavailable")
        store = DurableTurnRuntime(context.profile_id, user_data_root=context.user_data_root)

        def borrow_settlement(
            invocation: HostProviderInvocationContextV4,
        ) -> SavedTurnSettlementPort | None:
            borrow = getattr(context, "borrow_saved_turn_settlement", None)
            return borrow(invocation) if borrow is not None else None

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if self.kind == "guidance":
                invocation.assert_current()
                values = {
                    key: value
                    for key, value in payload.items()
                    if key != "_session_id"
                }
                if (
                    operation_id != self.operation_id
                    or set(values)
                    != {
                        "profile_id", "turn_id", "expected_revision",
                        "guidance_id", "guidance",
                    }
                    or values.get("profile_id") != store.profile_id
                ):
                    raise PermissionError("guidance request does not match capture")
                turn_id = values.get("turn_id")
                revision = values.get("expected_revision")
                guidance_id = values.get("guidance_id")
                guidance = values.get("guidance")
                if (
                    not isinstance(turn_id, str)
                    or _ID.fullmatch(turn_id) is None
                    or type(revision) is not int
                    or revision < 1
                    or not isinstance(guidance_id, str)
                    or _ID.fullmatch(guidance_id) is None
                    or not isinstance(guidance, Mapping)
                    or set(guidance) - {"chat_references", "tool_selection", "action_approval_mode"} != _GUIDANCE_KEYS
                ):
                    raise ValueError("guidance request is invalid")
                prompt = guidance.get("prompt")
                conversation_id = guidance.get("conversation_id")
                try:
                    guidance_size = len(canonical_json(dict(guidance)))
                except (TypeError, ValueError) as error:
                    raise ValueError("guidance request is invalid") from error
                if (
                    not isinstance(prompt, str)
                    or not prompt.strip()
                    or len(prompt.encode("utf-8")) > 20 * 1024
                    or guidance.get("target_type") != "conversation"
                    or not isinstance(conversation_id, str)
                    or _ID.fullmatch(conversation_id) is None
                    or guidance.get("target_id") != conversation_id
                    or type(guidance.get("visible")) is not bool
                    or type(guidance.get("auto_send")) is not bool
                    or not isinstance(guidance.get("metadata"), Mapping)
                    or guidance_size > 32 * 1024
                ):
                    raise ValueError("guidance request is invalid")
                guidance = {
                    **dict(guidance),
                    **saved_guidance_context(guidance, profile_id=context.profile_id),
                }
                current = store.get(turn_id)
                if current is None or current.get("conversation_id") != conversation_id:
                    raise PermissionError("guidance turn does not match conversation")
                recovered = store.recover_guidance(
                    turn_id, guidance_id, dict(guidance),
                )
                if recovered is not None:
                    invocation.assert_current()
                    return recovered
                mutation_turn_id = turn_id
                mutation_revision = revision
                if current.get("status") == "completed":
                    active_child = store.active_guidance_followup(turn_id)
                    if active_child is None or current.get("revision") != revision:
                        raise TurnConflict("guidance turn is no longer active")
                    active = store.get(active_child)
                    if active is None or active.get("conversation_id") != conversation_id:
                        raise PermissionError("guidance child does not match conversation")
                    mutation_turn_id = active_child
                    mutation_revision = active["revision"]
                invocation.assert_current()
                return store.mutate(
                    "steer",
                    mutation_turn_id,
                    expected_revision=mutation_revision,
                    guidance_id=guidance_id,
                    guidance=dict(guidance),
                )
            if self.kind in {"progress", "progress-resource"}:
                if operation_id != self.operation_id:
                    raise PermissionError("progress operation does not match capture")
                return progress_operation(
                    context, store, resource=self.kind == "progress-resource",
                    payload=payload, invocation=invocation,
                )
            if self.kind == "stop":
                values = {key: value for key, value in payload.items() if key != "_session_id"}
                if operation_id != self.operation_id or set(values) != {"turn_id"}:
                    raise PermissionError("stop requires only an existing turn ID")
                requested_turn_id = _identifier(values["turn_id"])
                registered = _await_saved_stop_registration(
                    store,
                    requested_turn_id,
                    invocation,
                )
                if registered is None:
                    raise KeyError("turn is unknown")
                if registered.get("status") == "queued":
                    # A queued saved turn has no authenticated execution scope
                    # to cancel yet.  Never persist an intent which its later
                    # claim could miss.
                    raise TurnConflict("saved turn is not execution-ready")
                if (
                    registered.get("status") == "running"
                    and invocation.cancellation.active_for(requested_turn_id)
                    and not invocation.cancellation.can_request(requested_turn_id)
                ):
                    raise PermissionError(
                        "operation cancellation handle is unavailable"
                    )
                borrow_stop = getattr(context, "borrow_saved_turn_cancellation", None)
                native_stop = borrow_stop(invocation) if borrow_stop is not None else None
                stop_active_child: str | None = None
                for _attempt in range(3):
                    invocation.assert_current()
                    stop_active_child = store.active_guidance_followup(requested_turn_id)
                    if (
                        stop_active_child is not None
                        and not invocation.cancellation.can_request(stop_active_child)
                    ):
                        raise PermissionError(
                            "operation cancellation handle is unavailable"
                        )
                    try:
                        native_guidance = (
                            native_stop.prepare_guidance(stop_active_child)
                            if native_stop is not None else None
                        )
                        prepared = (
                            native_guidance.prepared
                            if native_guidance is not None
                            else store.prepare_guidance_stop(
                                requested_turn_id,
                                expected_active_turn_id=stop_active_child,
                            ) is not None
                        )
                    except TurnConflict:
                        continue
                    break
                else:
                    raise TurnConflict("guidance stop target changed")
                if prepared and stop_active_child is None:
                    invocation.assert_current()
                    return {
                        "status": "cancellation_requested",
                        "turn_id": requested_turn_id,
                        "stopped": False,
                    }
                turn_id = stop_active_child or requested_turn_id
                try:
                    observation = invocation.cancellation.request(turn_id)
                except PermissionError:
                    if invocation.cancellation.active_for(turn_id):
                        # Another owner still executes this turn; this session
                        # may neither signal it nor record intent against it.
                        raise
                    observation = None
                invocation.assert_current()
                if stop_active_child is None:
                    if native_stop is None or native_stop.cancel(None) is None:
                        store.request_saved_cancellation(turn_id)
                if observation is None:
                    # The tracked execution is already gone (for example a
                    # durable turn parked in waiting after its owner lost the
                    # outcome). The stop intent is still recorded so a later
                    # reconcile can surface it; only a live handle can prove
                    # the nested drain required for the cancelled terminal.
                    return {
                        "status": "cancellation_requested",
                        "turn_id": requested_turn_id,
                        "stopped": False,
                    }
                deadline = getattr(
                    getattr(invocation, "envelope", None), "deadline_monotonic", None
                )
                verified_drained = (
                    isinstance(deadline, (int, float))
                    and not isinstance(deadline, bool)
                    and observation.wait_for_verified_drain(float(deadline))
                )
                if verified_drained:
                    invocation.assert_current()
                    if stop_active_child is None and native_stop is not None:
                        confirmed = native_stop.cancel(observation)
                    elif native_guidance is not None and native_guidance.confirm_child is not None:
                        confirmed = native_guidance.confirm_child(observation)
                    else:
                        confirmed = None
                    if confirmed is None:
                        confirmed = store.confirm_saved_cancellation(turn_id)
                    if confirmed.get("status") != "cancelled":
                        raise RuntimeError("saved cancellation terminal is unconfirmed")
                    return {
                        "status": "stopped_confirmed",
                        "turn_id": requested_turn_id,
                        "stopped": True,
                    }
                # An unavailable observation, stale capture, timeout, lost
                # backend cancellation, or live child Future remains only a
                # request.  No Provider/guest detail reaches the contract.
                return {
                    "status": "cancellation_requested",
                    "turn_id": requested_turn_id,
                    "stopped": False,
                }
            if self.kind == "reconcile":
                values = {key: value for key, value in payload.items() if key != "_session_id"}
                if operation_id != self.operation_id or set(values) != {"turn_id"}:
                    raise PermissionError("reconciliation requires only an existing turn ID")
                return reconcile_saved_turn(
                    store, _identifier(values["turn_id"]),
                    client=invocation.contract_client(
                        allowed_contract_ids=RECONCILE_CONTRACTS,
                        consumer_pack_id=_PACK, include_credentials=False,
                    ),
                    guard=invocation.assert_current,
                    borrow_settlement=lambda: borrow_settlement(invocation),
                )
            if self.kind == "saved":
                if operation_id != self.operation_id:
                    raise PermissionError("saved operation does not match capture")
                client = invocation.contract_client(
                    allowed_contract_ids=SAVED_CONTRACTS,
                    consumer_pack_id=_PACK,
                    include_credentials=False,
                )
                values = {
                    key: value for key, value in payload.items() if key != "_session_id"
                }
                borrow = getattr(context, "borrow_saved_context", None)
                with (borrow(invocation) if borrow is not None else nullcontext(None)) as resolver:
                    validate_saved_turn_start(
                        store, values, client=client, guard=invocation.assert_current,
                        context_resolver=resolver, context_owner=invocation,
                    )
                    return execute_with_input_context(
                        values,
                        client=client, guard=invocation.assert_current,
                        recover_input=store.saved_input,
                        bind_input=store.bind_saved_input,
                        execute=lambda initial: execute_saved_turn(
                            store, initial, client=client,
                            guard=invocation.assert_current,
                            track_execution=invocation.cancellation.track,
                            context_resolver=resolver, context_owner=invocation,
                            borrow_settlement=lambda: borrow_settlement(invocation),
                        ),
                    )
            if operation_id != self.operation_id or payload.get("profile_id") != store.profile_id:
                raise PermissionError("turn request does not match capture")
            action = payload.get("operation")
            if not isinstance(action, str):
                raise ValueError("turn operation is required")
            values = {
                key: value
                for key, value in payload.items()
                if key not in {"profile_id", "operation", "_session_id"}
            }
            if self.kind != "lifecycle":
                if self.kind == "resource" and action == "delivery_state":
                    _fields(values, {"conversation_id"})
                    conversation_id = _identifier(values["conversation_id"])
                    reader = invocation.contract_client(
                        allowed_contract_ids=frozenset({"tobkiri.resource.conversation.v1"}),
                        consumer_pack_id=_PACK, include_credentials=False,
                    )
                    response = reader.invoke("tobkiri.resource.conversation.v1", "rumi_conversation_store_pack.conversation-resource", {
                        "profile_id": store.profile_id, "operation": "get", "conversation_id": conversation_id,
                    })
                    conversation = response.get("conversation") if isinstance(response, Mapping) else None
                    if not isinstance(conversation, Mapping) or conversation.get("id") != conversation_id or type(conversation.get("conversation_revision")) is not int:
                        raise PermissionError("delivery conversation state is unavailable")
                    invocation.assert_current()
                    return store.delivery_state(conversation_id, conversation_revision=conversation["conversation_revision"])
                if action == "get":
                    required = {"turn_id", "conversation_id"} if self.kind == "events" else {"turn_id"}
                    _fields(values, required)
                    record = store.get(_identifier(values["turn_id"]))
                    if record is None:
                        raise KeyError("turn is unavailable")
                    if (
                        self.kind == "events"
                        and record.get("conversation_id")
                        != _identifier(values["conversation_id"])
                    ):
                        raise PermissionError("turn does not belong to conversation")
                    return record
                if action == "list":
                    _fields(values, set(), {"limit", "conversation_id"})
                    conversation_id = values.get("conversation_id")
                    if "conversation_id" in values:
                        conversation_id = _identifier(conversation_id)
                    return {
                        "turns": store.list(
                            limit=values.get("limit", 100), conversation_id=conversation_id
                        )
                    }
                raise PermissionError("turn read operation is not permitted")
            if action == "begin_saved":
                return store.begin_saved(values)
            if action == "claim_saved":
                return store.claim_saved(values)
            if action == "begin":
                _fields(
                    values, {"turn_id", "request_id", "conversation_id", "conversation_revision"},
                    {"input_digest"},
                )
                return store.begin(values)
            if action not in _MUTATIONS:
                raise PermissionError("turn mutation is not permitted")
            required, optional = _MUTATIONS[action]
            _fields(values, required | {"turn_id", "expected_revision"}, optional)
            turn_id = _identifier(values.pop("turn_id"))
            revision = values.pop("expected_revision")
            for field in ("guidance", "target", "details"):
                if field in values and not isinstance(values[field], Mapping):
                    raise ValueError("turn mutation requires an object")
            for field in ("status", "guidance_id"):
                if field in values:
                    values[field] = _identifier(values[field])
            if "guidance_ids" in values:
                ids = values["guidance_ids"]
                if not isinstance(ids, list) or len(ids) > 200:
                    raise ValueError("turn guidance IDs must be a bounded list")
                values["guidance_ids"] = [_identifier(value) for value in ids]
            return store.mutate(
                action, turn_id, expected_revision=revision,
                reject_saved_transition=True, **values,
            )

        return CapturedHostProviderV4(
            (
                HostProviderContributionV4(
                    contract_id=self.contract_id,
                    contract_version=operation.contract_version,
                    operation_id=self.operation_id,
                    principal_id=binding.principal_ref.value,
                    artifact_digest=binding.artifact.digest,
                    implementation_digest=binding.function.implementation_digest,
                    domain_id=domain_id,
                    invoke=invoke,
                ),
            ),
            lambda: None,
        )


def _fields(
    values: Mapping[str, Any], required: set[str], optional: set[str] | None = None
) -> None:
    if not required <= set(values) or set(values) - required - (optional or set()):
        raise PermissionError("turn operation fields are invalid")


def _await_saved_stop_registration(
    store: DurableTurnRuntime,
    turn_id: str,
    invocation: HostProviderInvocationContextV4,
) -> Mapping[str, Any] | None:
    """Wait briefly for one exact saved turn and its live cancellation handle."""

    started = time.monotonic()
    deadline = started + _STOP_REGISTRATION_WAIT_SECONDS
    envelope_deadline = getattr(
        getattr(invocation, "envelope", None), "deadline_monotonic", None
    )
    if isinstance(envelope_deadline, (int, float)) and not isinstance(
        envelope_deadline, bool
    ):
        deadline = min(deadline, float(envelope_deadline))
    record: Mapping[str, Any] | None = None
    while True:
        invocation.assert_current()
        record = store.get(turn_id)
        if record is not None:
            status = record.get("status")
            if status not in {"queued", "running"}:
                return record
            if (
                status == "running"
                and invocation.cancellation.active_for(turn_id)
            ):
                return record
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return record
        time.sleep(min(_STOP_REGISTRATION_POLL_SECONDS, remaining))


def _identifier(value: Any) -> str:
    if not isinstance(value, str) or not value or len(value) > 256 or value.strip() != value:
        raise ValueError("turn identifier is required")
    return value


HOST_PROVIDER_FACTORY = {
    f"{_PACK}.turn-runtime.{kind}": TurnHostFactoryV4(kind) for kind in _CONTRACTS
}


# Delivery is a distinct single-operation Host function, not a lifecycle alias.
HOST_PROVIDER_FACTORY["rumi_turn_runtime_pack.chat-message-deliver"] = delivery_host_factory()
