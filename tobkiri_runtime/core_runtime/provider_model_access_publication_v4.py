"""Keep Model Access publication and its terminal evidence on one Host call."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from threading import Lock, get_ident
from typing import Any
from weakref import WeakKeyDictionary, WeakValueDictionary

from tobkiri_host.broker import RequestEnvelope
from tobkiri_protocol.canonical import canonical_digest

from .host_provider_backend_v4 import (
    HostPublicationUnconfirmed,
    ProviderModelAccessPublication,
)
from .native_provider_prepare_ipc import (
    NativeProviderModelAccessPublicationFailure,
    NativeProviderModelAccessPublicationRequest,
    NativeProviderModelAccessPublicationUnconfirmed,
    NativeProviderModelAccessPublicationUnsupported,
    NativeProviderModelAccessReplacementReported,
)


class ModelAccessPublicationCustody:
    """Retain the original execute's final permit and joined failure proof."""

    def __init__(
        self,
        transport: Callable[
            [NativeProviderModelAccessPublicationRequest], Mapping[str, Any]
        ],
    ) -> None:
        self._transport = transport
        self._lock = Lock()
        self._attempted: WeakValueDictionary[int, RequestEnvelope] = (
            WeakValueDictionary()
        )
        self._permitted: WeakValueDictionary[int, RequestEnvelope] = (
            WeakValueDictionary()
        )
        self._reported: WeakKeyDictionary[
            NativeProviderModelAccessReplacementReported,
            tuple[RequestEnvelope, Callable[[], None]],
        ] = WeakKeyDictionary()

    def publication_possible(self, envelope: RequestEnvelope) -> bool:
        """Check the final permit marker for the same physical request."""
        with self._lock:
            return self._permitted.get(id(envelope)) is envelope

    def confirmed_replacement_rejection(
        self,
        envelope: RequestEnvelope,
        error: BaseException,
    ) -> bool:
        """Check a joined native failure during the Broker's settlement."""
        if type(error) is not NativeProviderModelAccessReplacementReported:
            return False
        with self._lock:
            proof = self._reported.get(error)
        if proof is None or proof[0] is not envelope:
            return False
        try:
            proof[1]()
        except Exception:
            return False
        return self.publication_possible(envelope)

    @contextmanager
    def borrow(
        self,
        envelope: RequestEnvelope,
        runtime_instance: str,
        assert_current: Callable[[], None],
    ) -> Iterator[ProviderModelAccessPublication]:
        """Lend this signed execute one use of its approved policy CAS."""
        thread = get_ident()
        active = True

        def guard() -> None:
            if not active or get_ident() != thread:
                raise PermissionError("native Model Access publication scope changed")
            assert_current()

        def mark_publication() -> None:
            guard()
            with self._lock:
                if self._permitted.get(id(envelope)) is not None:
                    raise PermissionError(
                        "native Model Access permit was already offered"
                    )
                self._permitted[id(envelope)] = envelope

        def publish(
            provider: str,
            policy: Mapping[str, Any],
            expected_revision: int,
        ) -> Mapping[str, Any] | None:
            guard()
            plan = envelope.payload.get("plan")
            approved_policy = (
                plan.get("model_access") if isinstance(plan, Mapping) else None
            )
            if (
                not isinstance(plan, Mapping)
                or provider != plan.get("provider_instance_id")
                or type(expected_revision) is not int
                or type(plan.get("expected_revision")) is not int
                or expected_revision != plan.get("expected_revision")
                or not isinstance(policy, Mapping)
                or not isinstance(approved_policy, Mapping)
                or canonical_digest(dict(policy))
                != canonical_digest(dict(approved_policy))
            ):
                raise PermissionError(
                    "native Model Access publication DATA binding changed"
                )
            with self._lock:
                if self._attempted.get(id(envelope)) is not None:
                    raise PermissionError(
                        "native Model Access publication cannot be retried"
                    )
                self._attempted[id(envelope)] = envelope
            try:
                result = self._transport(
                    NativeProviderModelAccessPublicationRequest(
                        context=envelope.context,
                        runtime_instance=runtime_instance,
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=guard,
                        provider_instance_id=provider,
                        policy=policy,
                        expected_revision=expected_revision,
                        mark_publication_possible=mark_publication,
                    )
                )
            except NativeProviderModelAccessPublicationUnsupported:
                guard()
                if self.publication_possible(envelope):
                    raise HostPublicationUnconfirmed(
                        "Model Access publication is unconfirmed"
                    ) from None
                return None
            except NativeProviderModelAccessReplacementReported as error:
                guard()
                if type(
                    error
                ) is not NativeProviderModelAccessReplacementReported or not (
                    self.publication_possible(envelope)
                ):
                    raise HostPublicationUnconfirmed(
                        "Model Access publication is unconfirmed"
                    ) from None
                with self._lock:
                    # The Broker may settle after the worker closes guard().
                    # Retain the live invocation check for this exact exception.
                    self._reported[error] = (envelope, assert_current)
                raise
            except NativeProviderModelAccessPublicationFailure as error:
                guard()
                if error.code == "provider-model-access-publication-source-value-error":
                    raise ValueError(
                        "Model Access publication rejected the policy"
                    ) from None
                if error.code == "provider-model-access-publication-source-key-error":
                    raise KeyError("provider connection is unavailable") from None
                if error.code == "provider-model-access-publication-source-conflict":
                    from ecosystem.rumi_provider_registry_pack.runtime.registry import (
                        ProviderRegistryConflict,
                    )

                    raise ProviderRegistryConflict(
                        "provider registry revision changed"
                    ) from None
                raise OSError("Model Access publication failed") from None
            except NativeProviderModelAccessPublicationUnconfirmed:
                raise HostPublicationUnconfirmed(
                    "Model Access publication is unconfirmed"
                ) from None
            guard()
            if not self.publication_possible(envelope) or type(result) is not dict:
                raise HostPublicationUnconfirmed(
                    "Model Access publication is unconfirmed"
                )
            return result

        try:
            yield publish
        finally:
            active = False
