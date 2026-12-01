"""Keep signed conversation read projections separate from Broker owner data."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from threading import Lock
from typing import Literal

from .global_contracts.http_contract_dispatch import HTTPContractBinding
from .native_provider_prepare_ipc import _same_json_value

ConversationRead = Literal["list", "get"]


def conversation_presentation_route(binding: HTTPContractBinding) -> ConversationRead | None:
    """Recognize the captured Shell's exact conversation-list or detail read."""
    if (
        binding.application_id != "runtime.tauri.application.default"
        or binding.method != "GET"
        or len(binding.targets) != 1
    ):
        return None
    match binding.path, binding.presentation:
        case "/api/chat/conversations", "conversation_list":
            operation, payload_keys = "list", frozenset()
        case "/api/chat/conversation", "conversation_record":
            operation, payload_keys = "get", frozenset({"conversation_id"})
        case _:
            return None
    target = binding.targets[0]
    if (
        target.contribution_id == f"defaults.conversations.{operation}"
        and target.contract_id == "tobkiri.resource.conversation.v1"
        and target.operation_id == "rumi_conversation_store_pack.conversation-resource"
        and target.provider_id == target.function_id
        == "rumi_conversation_store_pack.conversation-store.resource"
        and target.allowed_payload_keys == payload_keys
    ):
        return operation
    return None


class ConversationReadHTTPScope:
    """A single authenticated read dispatch's optional native presentation."""

    def __init__(
        self, operation: ConversationRead, assert_current: Callable[[], None],
    ) -> None:
        self.operation = operation
        self._assert_current = assert_current
        self._lock = Lock()
        self._projection: tuple[Mapping[str, object], Mapping[str, object]] | None = None

    def receive(
        self, owner: Mapping[str, object], presentation: Mapping[str, object],
    ) -> None:
        """Keep the presentation paired with the exact data returned to Broker."""
        self._assert_current()
        with self._lock:
            if self._projection is not None:
                raise PermissionError("Conversation read has multiple projections")
            self._projection = owner, presentation

    def for_successful_result(
        self, result: Mapping[str, object],
    ) -> Mapping[str, object] | None:
        """Use the paired projection only after Broker has accepted its owner data."""
        with self._lock:
            projection = self._projection
        if projection is None:
            return None
        self._assert_current()
        owner, presentation = projection
        if not _same_json_value(dict(result), dict(owner)):
            raise PermissionError("Conversation read Broker result changed")
        return presentation


_scope: ContextVar[ConversationReadHTTPScope | None] = ContextVar(
    "native_conversation_read_http_scope", default=None,
)


@contextmanager
def bind_conversation_read_http_scope(
    scope: ConversationReadHTTPScope | None,
) -> Iterator[None]:
    """Bind this request's private projection slot through Broker dispatch."""
    token = _scope.set(scope)
    try:
        yield
    finally:
        _scope.reset(token)


def current_conversation_read_http_scope(
    operation: ConversationRead,
) -> ConversationReadHTTPScope | None:
    """Borrow the matching HTTP slot from its authorized owner read."""
    scope = _scope.get()
    return scope if scope is not None and scope.operation == operation else None
