"""Borrow the original signed Desktop title mutation and its journal fence."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from threading import Lock
from time import monotonic
from weakref import ReferenceType, ref
from typing import TYPE_CHECKING

from tobkiri_host.errors import ProviderExecutionError

from .global_contracts.http_contract_dispatch import HTTPContractBinding

if TYPE_CHECKING:
    from tobkiri_host.broker import RequestEnvelope

PACK = "rumi_conversation_store_pack"
FUNCTION = f"{PACK}.conversation-store.manage"
CONTRACT = "tobkiri.action.conversation.manage.v1"
OPERATION = f"{PACK}.conversation-manage"


def is_conversation_title_route(binding: HTTPContractBinding) -> bool:
    """Recognize only the original signed PUT and its exact sole target."""
    if (
        binding.method != "PUT"
        or binding.path != "/api/chat/conversation"
        or binding.presentation != "conversation_record"
        or binding.application_id != "runtime.tauri.application.default"
        or len(binding.targets) != 1
    ):
        return False
    target = binding.targets[0]
    return (
        target.contribution_id == "defaults.conversations.update"
        and target.contract_id == CONTRACT
        and target.operation_id == OPERATION
        and target.function_id == target.provider_id == FUNCTION
        and target.allowed_payload_keys == frozenset({
            "conversation_id", "updates", "expected_conversation_revision",
        })
    )


class NativeConversationTitleReplacementReported(RuntimeError):
    """The joined original replacement syscall reported its own failure."""

    def __init__(self) -> None:
        super().__init__("conversation replacement reported an error")


@dataclass(frozen=True)
class ConversationTitleHTTPScope:
    """Retain one authenticated HTTP dispatch and its original mutation journal."""

    panel_session_id: str
    session: object
    runtime_instance: str
    assert_current: Callable[[], None]
    normalized_payload: Mapping[str, object]
    _lock: Lock = field(default_factory=Lock, init=False, repr=False, compare=False)
    _envelopes: list[RequestEnvelope] = field(
        default_factory=list, init=False, repr=False, compare=False,
    )

    _reported_rejections: list[
        tuple[
            RequestEnvelope, ReferenceType[NativeConversationTitleReplacementReported]
        ]
    ] = field(default_factory=list, init=False, repr=False, compare=False)

    def record_replacement_reported(
        self, envelope: RequestEnvelope,
        error: NativeConversationTitleReplacementReported,
    ) -> None:
        """Bind the exact current terminal rejection to its permitted mutation."""
        self.assert_current()
        with self._lock:
            if (
                type(error) is not NativeConversationTitleReplacementReported
                or not self._envelopes or self._envelopes[0] is not envelope
                or self._reported_rejections
                or envelope.cancellation_requested.is_set()
                or monotonic() >= envelope.deadline_monotonic
            ):
                raise PermissionError("Conversation replacement proof is unavailable")
            self._reported_rejections.append((envelope, ref(error)))

    def replacement_reported(
        self, error: BaseException, *, envelope: RequestEnvelope | None = None,
    ) -> bool:
        """Recognize only the recorded exception through exact Broker wrappers."""
        try:
            self.assert_current()
        except Exception:
            return False
        with self._lock:
            if not self._reported_rejections:
                return False
            recorded_envelope, rejection_ref = self._reported_rejections[0]
            rejection = rejection_ref()
            if (
                rejection is None
                or recorded_envelope.cancellation_requested.is_set()
                or monotonic() >= recorded_envelope.deadline_monotonic
                or (envelope is not None and recorded_envelope is not envelope)
            ):
                return False
            seen: set[int] = set()
            current: BaseException | None = error
            while current is not None and id(current) not in seen:
                if current is rejection:
                    return True
                if type(current) is not ProviderExecutionError:
                    return False
                seen.add(id(current))
                current = current.__cause__
            return False

    def mark_publication_possible(self, envelope: RequestEnvelope) -> None:
        """Arm uncertainty before offering this exact call's final permit."""
        self.assert_current()
        with self._lock:
            if self._envelopes or envelope.cancellation_requested.is_set():
                raise PermissionError("Conversation title publication is not permitted")
            self._envelopes.append(envelope)

    def publication_possible(self, envelope: RequestEnvelope) -> bool:
        """Check the same physical request across copied Broker contexts."""
        with self._lock:
            return bool(self._envelopes and self._envelopes[0] is envelope)

    def publication_was_possible(self) -> bool:
        """Keep a lost terminal response indeterminate in its original journal."""
        with self._lock:
            return bool(self._envelopes)


_scope: ContextVar[ConversationTitleHTTPScope | None] = ContextVar(
    "native_conversation_title_http_scope", default=None,
)


@contextmanager
def bind_conversation_title_http_scope(
    scope: ConversationTitleHTTPScope | None,
) -> Iterator[None]:
    """Borrow the exact route only around its existing Broker dispatch."""
    token = _scope.set(scope)
    try:
        yield
    finally:
        _scope.reset(token)


def current_conversation_title_http_scope() -> ConversationTitleHTTPScope | None:
    """Return the private title scope inherited by the Broker worker."""
    return _scope.get()


def publication_possible(envelope: RequestEnvelope) -> bool:
    """Expose only the original scope's final-permit marker to the Broker."""
    scope = current_conversation_title_http_scope()
    return scope is not None and scope.publication_possible(envelope)


def confirmed_publication_rejection(
    envelope: RequestEnvelope, error: BaseException,
) -> bool:
    """Confirm the same permitted request's exact current replacement failure."""
    scope = current_conversation_title_http_scope()
    return scope is not None and scope.replacement_reported(error, envelope=envelope)
