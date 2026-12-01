"""Finite saved-turn callbacks behind authenticated transport and captured Broker.

The supervisor owns signature, binding digest, nonce and continuation ordering.
These callbacks own input scope and dispatch selection, never guest authority.
Route readiness is not a credential/network probe or a promise of AI success.
"""

from __future__ import annotations

from contextvars import ContextVar
from contextlib import AbstractContextManager, contextmanager
from dataclasses import replace
from tobkiri_host.saved_workspace_context import (
    WORKSPACE_TARGET, SavedWorkspaceExecutionBinding,
    SavedWorkspaceExecutionRegistry, SavedWorkspacePins, resolve_saved_workspace,
    workspace_resolution, recheck_saved_workspace,
)

import json
import math
import re
import secrets
from threading import Event, Lock
import time
from typing import TYPE_CHECKING, Any, Callable, Iterator, Mapping, Sequence

from tobkiri_host.saved_turn_plan import TARGETS, TOOL, SavedToolFrame
from tobkiri_protocol.canonical import canonical_digest, canonical_json, strict_loads
from tobkiri_protocol.saved_conversation import (
    MAX_SAVED_INPUT_BYTES,
    owned_context_resolution,
    saved_user_text,
    validate_saved_conversation_context,
    validate_saved_conversation_input,
)

from tobkiri_protocol.saved_tools import MAX_SAVED_TOOL_HOPS, saved_tool_messages, saved_tool_logs
from tobkiri_protocol.turn_progress_v1 import (
    AI_STREAM, ACTION, ACTION_OPERATION, RESOURCE, RESOURCE_OPERATION,
    TTL_SECONDS, payload_digest,
)
from tobkiri_protocol.saved_messages import SavedMessageContextError, build_saved_model_messages
from tobkiri_protocol.saved_context import (
    PROMPT_TARGET,
    resolved_saved_prompt,
    saved_prompt_digest,
    saved_prompt_reference,
)
from tobkiri_protocol.conversation_lifecycle import (
    active_task_gap_context,
    saved_terminal_finish_reason,
)
from tobkiri_protocol.saved_task_context import saved_task_context_messages
from tobkiri_protocol.saved_conversation import saved_chat_reference_messages
from tobkiri_protocol.conversation_context import (
    context_link, resolve_request_context, resolved_thinking_level,
    validate_context_binding,
)
from tobkiri_host.models import RequestContext

from ..authority.v4 import AuthorityDenied
from ..native_provider_prepare_ipc import (
    LinkedConversationMode,
    NativeConversationGetRequest,
    NativeConversationLinkedParent,
    NativeProviderRegistryRequiresLegacyRead,
    is_native_linked_conversation_identifier,
)
from .profile_context_workflow import WORKFLOW_TARGET, selected_timing_context

if TYPE_CHECKING:
    from tobkiri_host.native_saved_orchestration import SavedMessagesBuilder

_WORKSPACE_PIN: ContextVar[SavedWorkspacePins | None] = ContextVar(
    "saved_workspace_pin", default=None,
)


class _LinkedParentRead:
    """Share one optional child/parent hint with copied Broker contexts."""

    def __init__(
        self, outer: object, child_id: str, parent_id: str, *,
        nonce: str | None = None, rechecking: bool = False,
    ) -> None:
        self._outer = outer
        self._context = getattr(outer, "context", None)
        self._profile_id = getattr(self._context, "profile_id", None)
        self._outer_session_id = getattr(self._context, "caller_session_id", None)
        self._deadline = getattr(outer, "deadline_monotonic", None)
        self._cancelled = getattr(outer, "cancellation_requested", None)
        self._parent_id = parent_id
        self._nonce = nonce if nonce is not None else secrets.token_hex(16)
        self._parent_mode: LinkedConversationMode = "recheck-parent" if rechecking else "reuse"
        child_mode: LinkedConversationMode
        if rechecking:
            child_mode = "recheck-child"
        elif nonce is not None:
            child_mode = "retain-for-recheck"
        else:
            child_mode = "retain"
        self._pending_id = child_id
        self._next: NativeConversationLinkedParent | None = (
            NativeConversationLinkedParent(child_mode, self._nonce)
        )
        self._dispatch_session: str | None = None
        self._retained = False
        self._closed = False
        self._lock = Lock()

    def _active(self) -> bool:
        return (
            not self._closed
            and isinstance(self._outer_session_id, str)
            and bool(self._outer_session_id)
            and isinstance(self._deadline, float)
            and self._deadline > time.monotonic()
            and isinstance(self._cancelled, Event)
            and not self._cancelled.is_set()
            and getattr(self._outer, "context", None) is self._context
            and getattr(self._context, "profile_id", None) == self._profile_id
            and getattr(self._context, "caller_session_id", None) == self._outer_session_id
        )

    def bind_dispatch(
        self, outer: object, conversation_id: object, session_id: str,
    ) -> None:
        with self._lock:
            if (
                outer is self._outer
                and self._active()
                and self._next is not None
                and self._dispatch_session is None
                and conversation_id == self._pending_id
            ):
                self._dispatch_session = session_id

    def _take(
        self, outer: object, context: RequestContext, conversation_id: str,
    ) -> NativeConversationLinkedParent | None:
        with self._lock:
            if (
                outer is not self._outer
                or not self._active()
                or context.profile_id != self._profile_id
                or context.caller_session_id != self._dispatch_session
                or self._next is None
                or conversation_id != self._pending_id
            ):
                return None
            marker = self._next
            self._next = None
            return marker

    def _assert_current(self) -> None:
        with self._lock:
            if not self._active():
                raise AuthorityDenied("saved linked Conversation GET is no longer active")

    def read(
        self,
        outer: object,
        borrow: NativeConversationGetRequest,
        reader: Callable[[NativeConversationGetRequest], Mapping[str, Any]],
    ) -> Mapping[str, Any]:
        """Use a hint only in its bound native Provider exchange."""
        linked = (
            self._take(outer, borrow.context, borrow.conversation_id)
            if borrow.caller == "saved-orchestration" else None
        )
        if linked is None:
            return reader(borrow)

        def guard() -> None:
            borrow.assert_current()
            self._assert_current()

        try:
            result = reader(replace(borrow, linked_parent=linked, assert_current=guard))
        except NativeProviderRegistryRequiresLegacyRead:
            if linked.mode not in ("retain", "retain-for-recheck"):
                raise
            # A retain-specific miss can retry the original native GET once.
            guard()
            return reader(borrow)
        if linked.mode in ("retain", "retain-for-recheck", "recheck-child"):
            with self._lock:
                self._retained = self._active()
        return result

    def arm_parent(self, child: Mapping[str, Any]) -> None:
        with self._lock:
            self._next = None
            self._dispatch_session = None
            if not self._retained or not self._active():
                return
            self._retained = False
            try:
                link = context_link(child)
            except ValueError:
                return  # The ordinary resolution below reports the invalid link.
            if link is not None and link["parent_conversation_id"] == self._parent_id:
                self._pending_id = self._parent_id
                self._next = NativeConversationLinkedParent(self._parent_mode, self._nonce)

    def close(self) -> None:
        with self._lock:
            self._closed = True
            self._next = None
            self._dispatch_session = None


_LINKED_PARENT_READ: ContextVar[_LinkedParentRead | None] = ContextVar(
    "saved_linked_parent_read", default=None,
)


def _new_linked_parent_read(
    outer: object, request: Mapping[str, Any], *,
    nonce: str | None, rechecking: bool,
) -> _LinkedParentRead | None:
    child_id = request["conversation_id"]
    if not is_native_linked_conversation_identifier(child_id):
        return None
    try:
        binding = validate_context_binding(request.get("context_binding"))
    except ValueError:
        return None
    parent_id = binding["parent_conversation_id"]
    if (
        binding["profile_id"]
        != getattr(getattr(outer, "context", None), "profile_id", None)
        or parent_id == child_id
    ):
        return None
    return _LinkedParentRead(outer, child_id, parent_id, nonce=nonce, rechecking=rechecking)


@contextmanager
def _linked_parent_scope(
    outer: object, request: Mapping[str, Any], *, enabled: bool,
    nonce: str | None = None, rechecking: bool = False,
) -> Iterator[_LinkedParentRead | None]:
    scope = (
        _new_linked_parent_read(outer, request, nonce=nonce, rechecking=rechecking)
        if enabled else None
    )
    # Mask an enclosing read during a separate nested _conversation call.
    if scope is None and _LINKED_PARENT_READ.get() is None:
        yield None
        return
    token = _LINKED_PARENT_READ.set(scope)
    try:
        yield scope
    finally:
        if scope is not None:
            scope.close()
        _LINKED_PARENT_READ.reset(token)


Target = tuple[str, str]


def project_saved_ai_result(value: Mapping[str, Any]) -> dict[str, Any]:
    """Cross the strict guest ABI with reply data, not floating-point telemetry."""
    return {
        "status": value.get("status"),
        "output": value.get("output"),
        "tool_intents": value.get("tool_intents", []),
        "finish_reason": saved_terminal_finish_reason(value),
    }


READINESS: Target = (
    "tobkiri.resource.ai.route.quote.v1",
    "rumi_ai_gateway_pack.ai-gateway.route-quote",
)
STRATEGY: Target = (
    "tobkiri.service.ai.strategy.dispatch.v1",
    "rumi_ai_strategy_runtime_pack.ai-strategy.dispatch",
)
STRATEGY_CATALOG: Target = (
    "tobkiri.resource.ai.strategy.catalog.v1",
    "rumi_ai_strategy_runtime_pack.ai-strategy.catalog",
)
REQUIRED_TARGETS = (*dict.fromkeys(TARGETS), READINESS)
DEFINITION: Target = (
    "tobkiri.resource.tool.definition.v1",
    "rumi_tool_registry_pack.tool-definition-resource",
)
TOOL_TARGETS = (DEFINITION, TOOL)
ALLOWED_TARGETS = (
    *REQUIRED_TARGETS,
    STRATEGY,
    STRATEGY_CATALOG,
    *TOOL_TARGETS,
    PROMPT_TARGET, WORKSPACE_TARGET,
    ("tobkiri.resource.project.state.v1", "tobkiri_ui_settings_pack.projects-read"),
    AI_STREAM, (ACTION, ACTION_OPERATION), (RESOURCE, RESOURCE_OPERATION),
    WORKFLOW_TARGET,
)
Dispatch = Callable[[object, Target, Mapping[str, Any]], Mapping[str, Any]]
RequireTargets = Callable[[object, tuple[Target, ...]], None]


def _required_targets(request: Mapping[str, Any]) -> tuple[Target, ...]:
    """Return only the direct or strategy execution edge selected by owner state."""

    strategy_selected = request.get("strategy_reference") is not None
    ai_target = STRATEGY if strategy_selected else TARGETS[2]
    preflight_target = STRATEGY_CATALOG if strategy_selected else READINESS
    return (
        *dict.fromkeys(
            (TARGETS[0], TARGETS[1], ai_target, TARGETS[3], preflight_target)
        ),
    )


_WALL_MONOTONIC_OFFSET = time.time() - time.monotonic()
_STRATEGY_MAXIMUM_COST_MICROUSD = 1_000_000
# The existing saved Guest's read-result value bound, not a history allowance.
_MAX_SAVED_READ_BYTES = 512 * 1024


def _strategy_maximum_cost(request: Mapping[str, Any]) -> int:
    """Apply the immutable Host ceiling and an optional lower user limit."""

    requested = request.get(
        "strategy_maximum_cost_microusd",
        _STRATEGY_MAXIMUM_COST_MICROUSD,
    )
    if type(requested) is not int or requested <= 0:
        raise AuthorityDenied("saved bridge strategy cost limit is invalid")
    return min(requested, _STRATEGY_MAXIMUM_COST_MICROUSD)


def _strategy_deadline(outer: object) -> int:
    """Project the immutable Host deadline to bounded Unix milliseconds."""

    value = getattr(outer, "deadline_monotonic", None)
    if (
        isinstance(value, bool)
        or not isinstance(value, (int, float))
        or not math.isfinite(value)
        or value <= time.monotonic()
    ):
        raise AuthorityDenied("saved bridge strategy deadline is unavailable")
    # Floor instead of rounding so the Pack-visible fence can never outlive
    # the Host-owned monotonic deadline. Integer milliseconds also remain in
    # the strict canonical JSON subset used at the PackVM boundary.
    return math.floor((float(value) + _WALL_MONOTONIC_OFFSET) * 1000)


def _strategy_idempotency_key(
    request: Mapping[str, Any],
    conversation: Mapping[str, Any],
    trace: Sequence[Mapping[str, Any]],
    *,
    request_id: str,
) -> str:
    """Bind one billable strategy step to immutable owner state and tool trace."""

    generation_step = canonical_digest(
        {
            "turn_id": request["turn_id"],
            "conversation_revision": conversation.get("conversation_revision"),
            "current_node_id": conversation.get("current_node_id"),
            "tool_trace": list(trace),
        }
    ).removeprefix("sha256:")[:32]
    return f"{request_id}:strategy:{generation_step}"


def _request(outer: object) -> dict[str, Any]:
    payload = getattr(outer, "payload", None)
    if not isinstance(payload, Mapping):
        raise AuthorityDenied("saved bridge initial input is missing")
    return validate_saved_conversation_input(payload)["request"]


def _require_resolved_context(conversation: Mapping[str, Any]) -> None:
    """Reject owned context that the text-only saved path cannot resolve."""
    try:
        validate_saved_conversation_context(
            conversation, workspace_resolution=workspace_resolution(conversation),
        )
    except ValueError as error:
        raise AuthorityDenied(str(error)) from error


def _contains_inline_images(messages: Sequence[Mapping[str, Any]]) -> bool:
    """Return whether owner-built messages retain saved inline image blocks."""
    return any(
        isinstance(message.get("content"), list)
        and any(
            isinstance(block, Mapping) and block.get("type") == "image_url"
            for block in message["content"]
        )
        for message in messages
    )


def _messages(
    conversation: Mapping[str, Any],
    *,
    flatten_text_blocks: bool = False,
    system_prompt: Mapping[str, str] | None = None,
    timing_context: tuple[bool, Mapping[str, Any] | None] = (False, None),
    pending_user_content: Any = None,
    build_native: SavedMessagesBuilder | None = None,
) -> list[dict[str, Any]]:
    """Retain the legacy bridge error contract around pure message assembly."""
    if (
        build_native is not None
        and not flatten_text_blocks
        and pending_user_content is None
        and workspace_resolution(conversation) is None
        and owned_context_resolution(conversation) is None
    ):
        # The Wasm assembler derives timing from this owned snapshot. The
        # selected Workflow was checked against a fresh snapshot, so its
        # result must also match the snapshot actually sent to the assembler.
        try:
            timing_matches = (
                not timing_context[0]
                or timing_context[1] == active_task_gap_context(conversation)
            )
        except (OSError, OverflowError, ValueError):
            timing_matches = False
        if timing_matches:
            messages = build_native(conversation, system_prompt)
            if messages is not None:
                return messages
    try:
        return build_saved_model_messages(
            conversation, flatten_text_blocks=flatten_text_blocks,
            system_prompt=system_prompt,
            workspace_resolution=workspace_resolution(conversation),
            timing_context=timing_context,
            pending_user_content=pending_user_content,
        )
    except SavedMessageContextError as error:
        raise AuthorityDenied(str(error)) from error


def _saved_read_projection(conversation: Mapping[str, Any]) -> dict[str, Any]:
    """Return only guest state needed to detect duplicate saved appends."""
    messages = conversation.get("messages")
    if not isinstance(messages, list):
        raise AuthorityDenied("saved bridge owner history is invalid")
    identifiers: list[dict[str, str]] = []
    seen: set[str] = set()
    for message in messages:
        identifier = message.get("id") if isinstance(message, Mapping) else None
        if not isinstance(identifier, str) or not identifier or identifier in seen:
            raise AuthorityDenied("saved bridge owner message identity is invalid")
        seen.add(identifier)
        identifiers.append({"id": identifier})
    return {
        "id": conversation.get("id"),
        "conversation_revision": conversation.get("conversation_revision"),
        "model_reference": conversation.get("model_reference"),
        "current_node_id": conversation.get("current_node_id"),
        "agent_id": conversation.get("agent_id"),
        "system_prompt_id": conversation.get("system_prompt_id"),
        "messages": identifiers,
    }


def _saved_message_id(request: Mapping[str, Any], role: str) -> str:
    """Use the existing Guest/append identity, including its canonical encoding."""
    identity = [request["conversation_id"], request["turn_id"], role]
    return "message:" + canonical_digest(identity).removeprefix("sha256:")


def _check_saved_read_value(value: Mapping[str, Any]) -> None:
    """Check the entire value encoded by the saved Guest's read resume step."""
    if len(canonical_json(dict(value))) > _MAX_SAVED_READ_BYTES:
        raise AuthorityDenied("saved bridge owner read exceeds continuation budget")


def _generation_arguments(
    outer: object, request: Mapping[str, Any], conversation: Mapping[str, Any],
    *, messages: list[dict[str, Any]], selected: Mapping[str, Any],
    prompt: Mapping[str, str] | None, trace: Sequence[Mapping[str, Any]] = (),
) -> dict[str, Any]:
    """Apply the same static model-input fields at admission and execution."""
    requirements: dict[str, Any] = {"request_surface": "conversation.saved"}
    if _contains_inline_images(messages):
        requirements["modalities"] = ["image", "text"]
    arguments: dict[str, Any] = {
        "model_reference": conversation.get("model_reference"),
        "requirements": requirements,
        "messages": messages,
    }
    thinking_level = resolved_thinking_level(conversation, request)
    if thinking_level is not None:
        arguments["parameters"] = {"thinking_level": thinking_level}
    if selected["tools"]:
        if _requires_tool_calling(request):
            requirements["tool_calling"] = True
        parameters = dict(arguments.get("parameters") or {})
        parameters["tool_choice"] = (
            "required" if request["tool_selection"].get("must_use") and not trace
            else "auto"
        )
        arguments.update({"tools": selected["tools"], "parameters": parameters})
    if request.get("strategy_reference") is not None:
        request_id = str(getattr(getattr(outer, "context", None), "request_id", ""))
        if not request_id:
            raise AuthorityDenied("saved bridge strategy request identity is unavailable")
        arguments.update({
            "request_id": request_id,
            "idempotency_key": _strategy_idempotency_key(
                request, conversation, trace, request_id=request_id,
            ),
            "deadline": _strategy_deadline(outer),
            "maximum_cost_microusd": _strategy_maximum_cost(request),
        })
        if prompt is not None:
            arguments["system_prompt_digest"] = saved_prompt_digest(prompt)
    if len(canonical_json(arguments)) > MAX_SAVED_INPUT_BYTES:
        raise AuthorityDenied("saved bridge AI input exceeds budget")
    return arguments


def _requires_tool_calling(request: Mapping[str, Any]) -> bool:
    """Return whether the tool selection is a hard routing requirement.

    An ``auto`` selection without ``must_use`` only offers tools to the
    model; it must not exclude a saved profile whose tool capability is
    unverified (connection-bound profiles resolve through a catalog
    descriptor without capability evidence). An explicit ``manual``
    selection or ``must_use`` stays fail-closed.
    """
    selection = request.get("tool_selection")
    if not isinstance(selection, Mapping):
        return False
    return bool(selection.get("must_use")) or selection.get("mode") == "manual"


class SavedBridgeCallbacks:
    """Bind the four guest stages to finite Host-owned dispatch callbacks."""

    def __init__(
        self,
        dispatch: Dispatch,
        require_targets: RequireTargets,
        stream_available: Callable[[object, Mapping[str, Any], Mapping[str, Any]], bool] | None = None,
        workspace_execution_registry: SavedWorkspaceExecutionRegistry | None = None,
        selected_workspace: Callable[[], Mapping[str, Any]] | None = None,
        borrow_saved_context: Callable[[object], AbstractContextManager[Any]] | None = None,
        linked_parent_reads: bool = False,
        linked_parent_rechecks: bool = False,
    ) -> None:
        self._dispatch = dispatch
        self._require_targets = require_targets
        self._stream_available = stream_available
        self._workspace_execution_registry = workspace_execution_registry
        self._selected_workspace = selected_workspace
        self._borrow_saved_context = borrow_saved_context
        self._linked_parent_reads = linked_parent_reads
        self._linked_parent_rechecks = linked_parent_rechecks

    def _stream_ready(
        self, outer: object, request: Mapping[str, Any], conversation: Mapping[str, Any],
    ) -> bool:
        """Resolve an exact stream route before selecting its first signed intent."""
        if self._stream_available is None:
            return False
        try:
            if not self._stream_available(outer, request, conversation):
                return False
            prompt = self._system_prompt(outer, conversation)
            requirements: dict[str, Any] = {}
            if _contains_inline_images([
                {"role": "user", "content": request["content"]}
            ]):
                requirements["modalities"] = ["image", "text"]
            outcome = self._dispatch(outer, READINESS, {
                "model_profile_id": conversation["model_reference"],
                "messages": [
                    *_messages(conversation, flatten_text_blocks=True, system_prompt=prompt),
                    {"role": "user", "content": saved_user_text(request["content"])},
                    *saved_task_context_messages(request),
                    *saved_chat_reference_messages(request),
                ],
                "requirements": requirements, "delivery_mode": "incremental",
            })
            value = outcome.get("value")
            return outcome.get("status") == "ok" and isinstance(value, Mapping) and value.get("ready") is True
        except (AuthorityDenied, ValueError, RuntimeError):
            return False

    def _conversation(
        self, outer: object, request: Mapping[str, Any], *,
        effect_snapshot: Mapping[str, Any] | None = None,
        linked_nonce: str | None = None,
        rechecking: bool = False,
    ) -> Mapping[str, Any]:
        with _linked_parent_scope(
            outer, request, enabled=self._linked_parent_reads,
            nonce=linked_nonce, rechecking=rechecking,
        ) as scope:
            conversation = self._read_conversation(outer, request["conversation_id"])
            try:
                if scope is not None:
                    scope.arm_parent(conversation)
                conversation = resolve_request_context(
                    conversation, request,
                    getattr(getattr(outer, "context", None), "profile_id", ""),
                    lambda parent_id: self._read_conversation(outer, parent_id),
                )
            except ValueError as error:
                raise AuthorityDenied(str(error)) from error
        try:
            if self._borrow_saved_context is not None:
                # The fixed private composition borrows already selected owner
                # code for this operation. Only detached DATA leaves the block.
                with self._borrow_saved_context(outer) as resolver:
                    if resolver is not None:
                        try:
                            conversation = (resolver.resolve(outer, conversation) if effect_snapshot is None
                                            else resolver.retain_effect(outer, conversation, effect_snapshot))
                        except PermissionError as error:
                            raise AuthorityDenied(str(error)) from error
            def read_binding(payload: Mapping[str, Any]) -> Mapping[str, Any]:
                self._require_targets(outer, (WORKSPACE_TARGET,))
                outcome = self._dispatch(
                    outer, WORKSPACE_TARGET,
                    {key: value for key, value in payload.items()
                     if key != "profile_id"},
                )
                value = outcome.get("value")
                if outcome.get("status") != "ok" or not isinstance(value, Mapping):
                    raise AuthorityDenied("saved workspace owner is unavailable")
                return value

            conversation = resolve_saved_workspace(
                conversation,
                profile_id=getattr(getattr(outer, "context", None), "profile_id", ""),
                read_binding=read_binding,
                guard=lambda: self._require_targets(outer, (WORKSPACE_TARGET,)),
            )
            resolution = workspace_resolution(conversation)
            pin = _WORKSPACE_PIN.get()
            if resolution is not None and type(pin) is not SavedWorkspacePins:
                raise AuthorityDenied("saved workspace requires retained Host exchange")
            if type(pin) is SavedWorkspacePins:
                pin.accept(resolution)
            return conversation
        except ValueError as error:
            raise AuthorityDenied(str(error)) from error

    def _read_conversation(self, outer: object, conversation_id: str) -> Mapping[str, Any]:
        outcome = self._dispatch(
            outer,
            TARGETS[0],
            {
                "operation": "get",
                "conversation_id": conversation_id,
            },
        )
        value = outcome.get("value")
        conversation = value.get("conversation") if isinstance(value, Mapping) else None
        if (
            outcome.get("status") != "ok"
            or not isinstance(conversation, Mapping)
            or conversation.get("id") != conversation_id
        ):
            raise AuthorityDenied("saved bridge conversation is unavailable")
        return conversation

    def _recheck_linked_context(
        self, outer: object, request: Mapping[str, Any], conversation: Mapping[str, Any],
        *, linked_nonce: str | None = None,
    ) -> Mapping[str, Any]:
        """Adopt the last owner snapshot immediately before effect admission."""
        if (context_link(conversation) is None
                and workspace_resolution(conversation) is None
                and owned_context_resolution(conversation) is None):
            return conversation
        fresh = self._conversation(
            outer, request, linked_nonce=linked_nonce, rechecking=linked_nonce is not None,
        )
        try:
            recheck_saved_workspace(conversation, fresh)
        except ValueError as error:
            raise AuthorityDenied(str(error)) from error
        if any(
            fresh.get(field) != conversation.get(field)
            for field in ("conversation_revision", "current_node_id")
        ):
            raise AuthorityDenied("saved bridge linked conversation changed before effect")
        return fresh

    def _tools(self, outer: object, request: Mapping[str, Any]) -> Mapping[str, Any]:
        if request.get("tool_selection", {}).get("mode", "none") == "none":
            return {"tools": [], "definitions": {}}
        self._require_targets(outer, TOOL_TARGETS)
        outcome = self._dispatch(
            outer,
            DEFINITION,
            {
                "operation": "select",
                "selection": request["tool_selection"],
            },
        )
        value = outcome.get("value")
        if (
            outcome.get("status") != "ok"
            or not isinstance(value, Mapping)
            or set(value) != {"tools", "definitions"}
            or not isinstance(value["tools"], list)
            or not isinstance(value["definitions"], dict)
            or len(value["tools"]) != len(value["definitions"])
            or len(canonical_json(dict(value))) > 512 * 1024
        ):
            raise AuthorityDenied("saved bridge tool selection is unavailable")
        names = []
        for tool in value["tools"]:
            function = tool.get("function") if isinstance(tool, dict) else None
            if (
                not isinstance(function, dict)
                or tool.get("type") != "function"
                or not isinstance(function.get("name"), str)
                or not isinstance(function.get("parameters"), dict)
            ):
                raise AuthorityDenied("saved bridge selected tool schema is invalid")
            name = function["name"]
            digest = value["definitions"].get(name)
            if (
                name in names
                or not isinstance(digest, str)
                or not re.fullmatch(r"[0-9a-f]{64}", digest)
            ):
                raise AuthorityDenied("saved bridge selected tool identity is invalid")
            names.append(name)
        return value

    def _system_prompt(
        self,
        outer: object,
        conversation: Mapping[str, Any],
    ) -> dict[str, str] | None:
        """Read the explicit prompt through the current captured owner edge."""
        try:
            prompt_id = saved_prompt_reference(conversation)
            if prompt_id is None:
                return None
            self._require_targets(outer, (PROMPT_TARGET,))
            outcome = self._dispatch(
                outer,
                PROMPT_TARGET,
                {
                    "operation": "get",
                    "prompt_id": prompt_id,
                },
            )
            value = outcome.get("value")
            profile_id = getattr(getattr(outer, "context", None), "profile_id", None)
            if (
                outcome.get("status") != "ok"
                or not isinstance(value, Mapping)
                or not isinstance(profile_id, str)
                or not profile_id
            ):
                raise ValueError("saved conversation prompt is unavailable")
            return resolved_saved_prompt(value, prompt_id=prompt_id, profile_id=profile_id)
        except ValueError as error:
            raise AuthorityDenied(str(error)) from error

    def preflight(self, outer: object) -> None:
        """Check fresh context without persisting or granting an execution scope."""
        token = _WORKSPACE_PIN.set(SavedWorkspacePins())
        try:
            self._preflight(outer)
        finally:
            _WORKSPACE_PIN.reset(token)

    def _check_history_capacity(
        self, conversation: Mapping[str, Any], request: Mapping[str, Any],
        prompt: Mapping[str, str] | None, *, append_user: bool,
    ) -> bool:
        """Check actual read encoding before each known append on this snapshot.

        A repeated turn is left to the existing Guest reconciliation path; its
        user and assistant must not be appended or counted a second time. New
        appends increment the owner revision once each under the existing CAS.
        These detached ID projections are capacity calculations, never owner
        facts or execution context for a hypothetical conversation revision.
        """
        projection = _saved_read_projection(conversation)
        revision = projection["conversation_revision"]
        if type(revision) is not int or revision < 1:
            raise AuthorityDenied("saved bridge conversation revision is invalid")
        value: dict[str, Any] = {"conversation": projection}
        if self._stream_available is not None:
            # This is the largest actual selector the read callback can add.
            value["delivery_mode"] = (
                "incremental" if request.get("strategy_reference") is None else "buffered"
            )
        if saved_prompt_reference(conversation) is not None:
            # A read admission or later assistant append need not reorder/repeat
            # prompt-owner reads to size this fixed-format ASCII digest field.
            value["system_prompt_digest"] = (
                saved_prompt_digest(prompt) if prompt is not None else "sha256:" + "0" * 64
            )
        _check_saved_read_value(value)
        identifiers = {item["id"] for item in projection["messages"]}
        user_id = _saved_message_id(request, "user")
        assistant_id = _saved_message_id(request, "assistant")
        if append_user and identifiers.intersection((user_id, assistant_id)):
            return True
        for identifier in ((user_id, assistant_id) if append_user else (assistant_id,)):
            if identifier in identifiers:
                continue
            revision += 1
            projection = {
                **projection,
                "conversation_revision": revision,
                "current_node_id": identifier,
                "messages": [*projection["messages"], {"id": identifier}],
            }
            _check_saved_read_value({**value, "conversation": projection})
        return False

    def _preflight(self, outer: object) -> None:
        """Check every captured target and owned context before any user append."""
        request = _request(outer)
        self._require_targets(outer, _required_targets(request))
        tools = self._tools(outer, request)
        conversation = self._conversation(outer, request)
        prompt = self._system_prompt(outer, conversation)
        if self._check_history_capacity(conversation, request, prompt, append_user=True):
            # The Guest's first read reports TURN_RECONCILIATION_REQUIRED for
            # either ID anywhere in the graph, including an unselected branch.
            return
        revision = conversation.get("conversation_revision")
        if type(revision) is not int or revision != request["conversation_revision"]:
            raise AuthorityDenied("saved bridge conversation revision changed")
        model = conversation.get("model_reference")
        if not isinstance(model, str) or not model.strip():
            raise AuthorityDenied("saved bridge owned model is unavailable")
        owner_messages = [
            *_messages(conversation, system_prompt=prompt,
                       pending_user_content=request["content"]),
            *saved_task_context_messages(request),
            *saved_chat_reference_messages(request),
        ]
        _generation_arguments(
            outer, request, conversation, messages=owner_messages, selected=tools, prompt=prompt,
        )
        strategy_reference = request.get("strategy_reference")
        if strategy_reference is not None:
            outcome = self._dispatch(outer, STRATEGY_CATALOG, {})
            value = outcome.get("value")
            strategies = value.get("strategies") if isinstance(value, Mapping) else None
            matches = (
                [
                    item
                    for item in strategies
                    if isinstance(item, Mapping)
                    and item.get("strategy_reference") == strategy_reference
                ]
                if isinstance(strategies, list)
                else []
            )
            if outcome.get("status") != "ok" or len(matches) != 1:
                raise AuthorityDenied(
                    "saved bridge selected AI strategy is unavailable"
                )
            conversation = self._recheck_linked_context(outer, request, conversation)
            return
        requires_image_input = _contains_inline_images(owner_messages)
        requirements: dict[str, Any] = {}
        if requires_image_input:
            requirements["modalities"] = ["image", "text"]
        if tools["tools"] and _requires_tool_calling(request):
            requirements["tool_calling"] = True
        payload: dict[str, Any] = {
            "model_profile_id": model,
            "messages": [
                *_messages(conversation, flatten_text_blocks=True, system_prompt=prompt,
                           pending_user_content=request["content"]),
                *saved_task_context_messages(request),
                *saved_chat_reference_messages(request),
            ],
            **({"requirements": requirements} if requirements else {}),
        }
        if len(canonical_json(payload)) > MAX_SAVED_INPUT_BYTES:
            raise AuthorityDenied("saved bridge readiness input exceeds budget")
        # A plain linked preflight assembles a read-only quote from one owner
        # snapshot. Re-read when another owner supplied context or a prompt.
        # The later read, append and AI stages resolve their own live context.
        if (prompt is not None
                or workspace_resolution(conversation) is not None
                or owned_context_resolution(conversation) is not None):
            self._recheck_linked_context(outer, request, conversation)
        outcome = self._dispatch(outer, READINESS, payload)
        value = outcome.get("value")
        if (
            outcome.get("status") != "ok"
            or not isinstance(value, Mapping)
            or value.get("ready") is not True
        ):
            # The bridge result only ever carries a bounded Host-owned code;
            # surface it so a terminal preflight rejection can report the
            # diagnostic instead of an undifferentiated denial.
            error = outcome.get("error")
            code = error.get("code") if isinstance(error, Mapping) else None
            raise AuthorityDenied(
                "saved bridge AI route is unavailable",
                code=code
                if type(code) is str and re.fullmatch(r"[A-Za-z0-9_]{1,64}", code)
                else "authority_denied",
            )

    def __call__(
        self, outer: object, frame: Mapping[str, Any] | SavedToolFrame,
        *, build_messages: SavedMessagesBuilder | None = None,
    ) -> Mapping[str, Any]:
        """Use only the retained Host exchange's private workspace pin owner."""
        owner = (frame.workspace_context_owner
                 if type(frame) is SavedToolFrame else None)
        token = _WORKSPACE_PIN.set(owner)
        try:
            return self._execute_frame(outer, frame, build_messages=build_messages)
        finally:
            _WORKSPACE_PIN.reset(token)

    def _execute_frame(
        self, outer: object, frame: Mapping[str, Any] | SavedToolFrame,
        *, build_messages: SavedMessagesBuilder | None = None,
    ) -> Mapping[str, Any]:
        """Dispatch authenticated continuation scope through captured targets."""
        request = _request(outer)
        enabled = request.get("tool_selection", {}).get("mode", "none") != "none"
        trace: list[dict[str, Any]] = []
        owner_revision: int | None = None
        owner_current_node_id: str | None = None
        ai_mode = "buffered"
        workspace_execution: SavedWorkspaceExecutionBinding | None = None
        workspace_owner: SavedWorkspacePins | None = None
        saved_request_id: str | None = None
        saved_request_digest: str | None = None
        if isinstance(frame, SavedToolFrame):
            owner_revision = frame.expected_conversation_revision
            owner_current_node_id = frame.expected_current_node_id
            ai_mode = frame.ai_mode
            workspace_owner = frame.workspace_context_owner
            saved_request_id = frame.saved_request_id
            saved_request_digest = frame.saved_request_digest
            stage = frame.stage
            if enabled:
                if frame.initial_digest != canonical_digest({"request": request}):
                    raise AuthorityDenied("saved bridge requires Host-checked tool scope")
                # Tool-stage scope may contain assistant calls awaiting their results.
                trace = strict_loads(
                    frame.tool_messages, max_bytes=40 * 1024, max_depth=12
                )
                if stage != "tool":
                    trace = saved_tool_messages(trace)
            frame = frame.frame
        elif enabled:
            raise AuthorityDenied("saved bridge requires Host-checked tool scope")
        else:
            hop = frame.get("hop")
            if type(hop) is not int or not 0 <= hop < len(TARGETS):
                raise AuthorityDenied("saved bridge frame identity is invalid")
            stage = ("read", "user", "ai", "assistant")[hop]
        hop = frame.get("hop")
        if (
            frame.get("kind") != "tobkiri.packvm.continuation.request.v2"
            or type(frame.get("version")) is not int
            or frame["version"] != 2
            or frame.get("request_id")
            != getattr(getattr(outer, "context", None), "request_id", None)
            or type(hop) is not int
            or not 0 <= hop < (MAX_SAVED_TOOL_HOPS if enabled else len(TARGETS))
        ):
            raise AuthorityDenied("saved bridge frame identity is invalid")
        target = {
            "read": TARGETS[0],
            "user": TARGETS[1],
            "ai": STRATEGY
            if request.get("strategy_reference") is not None
            else AI_STREAM if ai_mode == "incremental" else TARGETS[2],
            "assistant": TARGETS[3],
            "tool": TOOL,
        }.get(stage)
        if target is None or frame.get("target") != {
            "contract_id": target[0],
            "operation_id": target[1],
        }:
            raise AuthorityDenied("saved bridge stage target is invalid")
        self._require_targets(outer, _required_targets(request))
        payload = frame.get("payload")
        if (
            not isinstance(payload, Mapping)
            or len(canonical_json(dict(payload))) > MAX_SAVED_INPUT_BYTES
        ):
            raise AuthorityDenied("saved bridge payload is invalid")
        if stage == "read":
            if dict(payload) != {"operation": "get", "conversation_id": request["conversation_id"]}:
                raise AuthorityDenied("saved bridge conversation read is out of scope")
            conversation = self._conversation(outer, request)
            reconcile = self._check_history_capacity(conversation, request, None, append_user=True)
            value: dict[str, Any] = {
                "conversation": _saved_read_projection(conversation)
            }
            # The route selection is an authenticated Host outcome; it never
            # comes from Guest input or redirects an already sealed AI intent.
            if (
                self._stream_available is not None
                and not reconcile
                and request.get("strategy_reference") is None
                and self._stream_ready(outer, request, conversation)
            ):
                value["delivery_mode"] = "incremental"
            elif self._stream_available is not None:
                value["delivery_mode"] = "buffered"
            prompt = self._system_prompt(outer, conversation)
            if prompt is not None:
                value["system_prompt_digest"] = saved_prompt_digest(prompt)
            _check_saved_read_value(value)
            return {"status": "ok", "value": value}
        elif stage in {"user", "assistant"}:
            self._check_append(
                request, payload, 1 if stage == "user" else 3, trace if stage == "assistant" else []
            )
            if stage == "assistant":
                # This is the final owner read before the append. The owner
                # revalidates the child revision and linked parent under its
                # write lock, so no earlier snapshot is needed in this stage.
                conversation = self._conversation(outer, request)
                self._require_acknowledged_branch(
                    conversation, owner_revision, owner_current_node_id,
                )
                self._check_history_capacity(conversation, request, None, append_user=False)
                return self._dispatch(outer, target, payload)
            selected = self._tools(outer, request)
            conversation = self._conversation(outer, request)
            _require_resolved_context(conversation)
            prompt = self._system_prompt(outer, conversation)
            if payload.get("system_prompt_digest") != saved_prompt_digest(prompt):
                raise AuthorityDenied("saved bridge system prompt changed before append")
            if (
                payload["expected_conversation_revision"] != request["conversation_revision"]
                or conversation.get("conversation_revision") != request["conversation_revision"]
                or payload["message"]["parent_id"] != conversation.get("current_node_id")
            ):
                raise AuthorityDenied("saved bridge selected branch changed")
            payload = {
                key: value for key, value in payload.items() if key != "system_prompt_digest"
            }
        elif stage == "ai":
            strategy_reference = request.get("strategy_reference")
            linked_nonce = (
                secrets.token_hex(16)
                if self._linked_parent_rechecks
                and request.get("context_binding") is not None
                and request.get("tool_selection", {}).get("mode", "none") == "none"
                and strategy_reference is None
                and owner_revision is not None and owner_current_node_id is not None
                else None
            )
            conversation = self._conversation(outer, request, linked_nonce=linked_nonce)
            self._require_acknowledged_branch(
                conversation, owner_revision, owner_current_node_id
            )
            prompt = self._system_prompt(outer, conversation)
            provider_payload = payload
            if strategy_reference is not None:
                if (
                    set(payload) != {
                        "strategy_reference",
                        "request",
                    }
                    or payload.get("strategy_reference") != strategy_reference
                    or not isinstance(payload.get("request"), Mapping)
                ):
                    raise AuthorityDenied(
                        "saved bridge strategy input differs from the owner"
                    )
                provider_payload = payload["request"]
            expected_fields = {"model_reference", "requirements"}
            if prompt is not None:
                expected_fields.add("system_prompt_digest")
            expected_requirements: dict[str, Any] = {
                "request_surface": "conversation.saved"
            }
            if (
                set(provider_payload) != expected_fields
                or provider_payload.get("system_prompt_digest")
                != saved_prompt_digest(prompt)
                or provider_payload["model_reference"]
                != conversation.get("model_reference")
                or provider_payload["requirements"] != expected_requirements
            ):
                raise AuthorityDenied("saved bridge AI input differs from the owner")
            selected = self._tools(outer, request)
            self._check_history_capacity(conversation, request, prompt, append_user=False)
            timing_context = selected_timing_context(
                outer, conversation, dispatch=self._dispatch,
                read_owner=lambda: self._read_conversation(outer, conversation["id"]),
            )
            arguments = _generation_arguments(
                outer, request, conversation,
                messages=[
                    *_messages(
                        conversation, system_prompt=prompt,
                        timing_context=timing_context,
                        build_native=build_messages,
                    ),
                    *saved_task_context_messages(request),
                    *saved_chat_reference_messages(request),
                    *trace,
                ],
                selected=selected, prompt=prompt, trace=trace,
            )
            dispatch_arguments = (
                {
                    "strategy_reference": strategy_reference,
                    "request": arguments,
                }
                if strategy_reference is not None
                else arguments
            )
            if linked_nonce is not None and (
                prompt is not None or timing_context[0]
                or workspace_resolution(conversation) is not None
                or owned_context_resolution(conversation) is not None
            ):
                linked_nonce = None
            conversation = self._recheck_linked_context(
                outer, request, conversation, linked_nonce=linked_nonce,
            )
            if target == AI_STREAM:
                outer_context = getattr(outer, "context", None)
                arguments["request_id"] = str(getattr(outer_context, "request_id", ""))
                arguments["deadline"] = min(
                    int(time.time()) + TTL_SECONDS,
                    int(_strategy_deadline(outer) / 1000),
                )
                progress = self._dispatch(outer, (ACTION, ACTION_OPERATION), {
                    "phase": "begin", "turn_id": request["turn_id"],
                    "conversation_id": request["conversation_id"],
                    "conversation_revision": owner_revision,
                    "parent_id": owner_current_node_id,
                    "input_digest": canonical_digest({"request": request}),
                    "request_id": arguments["request_id"],
                    "ai_input_digest": payload_digest(arguments),
                })
                progress_value = progress.get("value")
                if (
                    progress.get("status") != "ok"
                    or not isinstance(progress_value, Mapping)
                    or not isinstance(progress_value.get("progress_id"), str)
                ):
                    raise AuthorityDenied("saved live progress reservation failed")
                arguments["progress_id"] = progress_value["progress_id"]
            # Live-progress identity is known only at this reached stage. Keep
            # the existing input limit after adding those actual delivery fields.
            if len(canonical_json(arguments)) > MAX_SAVED_INPUT_BYTES:
                raise AuthorityDenied("saved bridge AI input exceeds budget")
            outcome = self._dispatch(outer, target, dispatch_arguments)
            additions: dict[str, Any] = {}
            if (
                outcome.get("status") == "ok"
                and isinstance(outcome.get("value"), Mapping)
            ):
                if enabled:
                    additions["tool_definitions"] = selected["definitions"]
            if additions:
                return {
                    **outcome,
                    "value": {**outcome["value"], **additions},
                }
            return outcome
        else:
            if not enabled or set(payload) != {
                "tool_id",
                "tool_call_id",
                "arguments",
                "expected_definition_hash",
            }:
                raise AuthorityDenied("saved bridge tool invocation is out of scope")
            conversation = self._conversation(outer, request)
            self._require_acknowledged_branch(
                conversation, owner_revision, owner_current_node_id
            )
            self._require_targets(outer, TOOL_TARGETS)
            tool_id = payload.get("tool_id")
            resolution = workspace_resolution(conversation)
            if resolution is not None:
                selected_reader = self._selected_workspace
                if (
                    self._workspace_execution_registry is None
                    or not callable(selected_reader)
                    or resolution is None
                    or type(workspace_owner) is not SavedWorkspacePins
                    or not isinstance(saved_request_id, str)
                    or not isinstance(saved_request_digest, str)
                ):
                    raise AuthorityDenied("saved coding workspace proof is unavailable")
                selected = selected_reader()
                root = selected.get("canonical_root")
                if (
                    selected.get("workspace_id") != resolution.workspace_id
                    or selected.get("access") != "read_only"
                    or selected.get("mount_revision") != resolution.mount_revision
                    or selected.get("root_st_dev") != resolution.root_st_dev
                    or selected.get("root_st_ino") != resolution.root_st_ino
                    or not isinstance(root, str)
                    or not root
                ):
                    raise AuthorityDenied("saved coding selected workspace changed")

                def read_acknowledged_owner() -> Mapping[str, Any]:
                    pin_token = _WORKSPACE_PIN.set(workspace_owner)
                    try:
                        fresh = self._conversation(outer, request, effect_snapshot=conversation)
                        self._require_acknowledged_branch(
                            fresh, owner_revision, owner_current_node_id
                        )
                        return fresh
                    finally:
                        _WORKSPACE_PIN.reset(pin_token)

                def assert_request_live() -> None:
                    cancellation = getattr(outer, "cancellation_requested", None)
                    is_set = getattr(cancellation, "is_set", None)
                    deadline = getattr(outer, "deadline_monotonic", None)
                    if (
                        not callable(is_set)
                        or is_set()
                        or not isinstance(deadline, (int, float))
                        or isinstance(deadline, bool)
                        or not math.isfinite(deadline)
                        or time.monotonic() >= deadline
                    ):
                        raise AuthorityDenied(
                            "saved workspace request is cancelled or expired"
                        )

                workspace_execution = SavedWorkspaceExecutionBinding(
                    saved_request_id=saved_request_id,
                    saved_request_digest=saved_request_digest,
                    resolution=resolution,
                    canonical_root=root,
                    selected_workspace=selected_reader,
                    read_owner=read_acknowledged_owner,
                    owner_context=canonical_json(
                        {
                            "conversation_kind": conversation.get("conversation_kind"),
                            "metadata_mode": (conversation.get("metadata") or {}).get(
                                "mode"
                            ),
                        }
                    ),
                    assert_live=assert_request_live,
                )
            elif isinstance(tool_id, str) and tool_id.startswith("coding_"):
                raise AuthorityDenied("saved coding workspace proof is unavailable")
            if ai_mode == "incremental":
                try:
                    progress = self._dispatch(
                        outer,
                        (ACTION, ACTION_OPERATION),
                        {
                            "phase": "begin",
                            "turn_id": request["turn_id"],
                            "conversation_id": request["conversation_id"],
                            "conversation_revision": owner_revision,
                            "parent_id": owner_current_node_id,
                            "input_digest": canonical_digest({"request": request}),
                            "request_id": str(
                                getattr(getattr(outer, "context", None), "request_id", "")
                            ),
                            "ai_input_digest": payload_digest(payload),
                        },
                    )
                    progress_value = progress.get("value")
                    if progress.get("status") == "ok" and isinstance(progress_value, Mapping):
                        identity = progress_value.get("progress_id")
                        if isinstance(identity, str):
                            payload = {**payload, "progress_id": identity}
                except Exception:
                    # Provisional display failure cannot prevent or retry the effect.
                    pass
        if stage == "user":
            if prompt is not None:
                # The prompt owner was consulted after reading the conversation.
                conversation = self._recheck_linked_context(outer, request, conversation)
            # Check capacity on this stage's owner snapshot. The append owner
            # verifies the child revision and linked parent under its lock.
            if self._check_history_capacity(conversation, request, prompt, append_user=True):
                raise AuthorityDenied("saved bridge turn requires reconciliation")
            _generation_arguments(
                outer, request, conversation,
                messages=[
                    *_messages(conversation, system_prompt=prompt,
                               pending_user_content=request["content"]),
                    *saved_task_context_messages(request),
                    *saved_chat_reference_messages(request),
                ],
                selected=selected, prompt=prompt,
            )
        else:
            self._recheck_linked_context(outer, request, conversation)
        if stage == "tool" and workspace_execution is not None:
            assert self._workspace_execution_registry is not None
            with self._workspace_execution_registry.register(workspace_execution):
                return self._dispatch(outer, target, payload)
        return self._dispatch(outer, target, payload)

    @staticmethod
    def _require_acknowledged_branch(
        conversation: Mapping[str, Any],
        revision: int | None,
        current_node_id: str | None,
    ) -> None:
        """Fence provider and tool effects to the Host-acknowledged user node."""
        if revision is None and current_node_id is None:
            # Direct unit callbacks do not model the Host's local wrapper. The
            # production supervisor always supplies one through SavedHostExchange.
            return
        if (
            type(revision) is not int
            or revision < 1
            or not isinstance(current_node_id, str)
            or not current_node_id
            or conversation.get("conversation_revision") != revision
            or conversation.get("current_node_id") != current_node_id
        ):
            raise AuthorityDenied(
                "saved bridge acknowledged branch changed before execution"
            )

    @staticmethod
    def _check_append(
        request: Mapping[str, Any],
        payload: Mapping[str, Any],
        hop: int,
        trace: list[dict[str, Any]] | None = None,
    ) -> None:
        message = payload.get("message")
        role = "user" if hop == 1 else "assistant"
        trace = trace or []
        metadata = {"turn_id": request["turn_id"]}
        if "resolved_chat_references" in request:
            metadata["chat_references"] = request["resolved_chat_references"]["references"]
        if "action_approval_mode" in request:
            metadata["action_approval_mode"] = request["action_approval_mode"]
        fields = {"id", "role", "content", "parent_id", "metadata", "status"}
        if role == "assistant":
            fields.add("finish_reason")
        append_fields = {
            "operation",
            "conversation_id",
            "expected_conversation_revision",
            "message",
        }
        if "system_prompt_digest" in payload:
            digest = payload["system_prompt_digest"]
            if (
                hop != 1
                or not isinstance(digest, str)
                or re.fullmatch(r"sha256:[0-9a-f]{64}", digest) is None
            ):
                raise AuthorityDenied("saved bridge system prompt binding is invalid")
            append_fields.add("system_prompt_digest")
        if trace:
            metadata["saved_tool_messages"] = trace
            fields.add("tool_logs")

        if (
            set(payload) != append_fields
            or payload["operation"] != "append"
            or payload["conversation_id"] != request["conversation_id"]
            or not isinstance(message, Mapping)
            or set(message) != fields
            or message["id"] != _saved_message_id(request, role)
            or message["role"] != role
            or canonical_json(message["metadata"]) != canonical_json(metadata)
            or canonical_json(message.get("tool_logs", []))
            != canonical_json(saved_tool_logs(trace))
            or message["status"] != "complete"
            or (role == "assistant" and message.get("finish_reason") not in {
                None, "stop", "waiting_user", "waiting_approval", "cancelled",
                "error", "running",
            })
            or (hop == 1 and message["content"] != request["content"])
            or (hop == 3 and message["parent_id"] != _saved_message_id(request, "user"))
        ):
            raise AuthorityDenied("saved bridge append is out of scope")


def project_saved_tool_result(value: Mapping[str, Any]) -> dict[str, Any]:
    """Carry normalized tool content as text without loosening the guest JSON ABI."""
    if (
        value.get("status") not in {"success", "error"}
        or type(value.get("is_error")) is not bool
        or value["is_error"] != (value["status"] == "error")
    ):
        raise ValueError("saved tool result is not normalized")
    content = json.dumps(
        {key: value.get(key) for key in ("status", "result", "error")},
        ensure_ascii=False,
        sort_keys=True,
        separators=(",", ":"),
        allow_nan=False,
    )
    if len(content.encode()) > 16 * 1024:
        raise ValueError("saved tool result exceeds its bound")
    return {
        "tool_id": value.get("tool_id"),
        "tool_call_id": value.get("tool_call_id"),
        "content": content,
    }
