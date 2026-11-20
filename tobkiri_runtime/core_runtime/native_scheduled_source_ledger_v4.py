"""Use the Launcher owner for Calendar source and receipt persistence."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

from .native_provider_prepare_ipc import ScheduledSourceLedgerOperation

class NativeScheduledSourceLedger:
    """Expose the existing Calendar adapter's storage methods on the managed port."""

    def __init__(
        self,
        call: Callable[[ScheduledSourceLedgerOperation, Mapping[str, Any]], dict[str, Any]],
    ) -> None:
        self._call = call

    def admit(self, key: str, envelope: Mapping[str, Any]) -> Mapping[str, Any] | None:
        return self._call("admit", {"key": key, "envelope": dict(envelope)})["value"]

    def recover_source(self, key: str, turn_id: str) -> Mapping[str, Any] | None:
        return self._call("recover-source", {"key": key, "turn_id": turn_id})["value"]

    def bind_source(self, key: str, source: Mapping[str, Any]) -> Mapping[str, Any]:
        return self._call("bind-source", {"key": key, "source": dict(source)})["value"]

    def has_source(self, key: str) -> bool:
        return self._call("has-source", {"key": key})["value"]

    def bind_destination(self, key: str, intent: Mapping[str, Any], target: str) -> str:
        return self._call("bind-destination", {
            "key": key, "intent": dict(intent), "target": target,
        })["value"]

    def finish(self, key: str, receipt: Mapping[str, Any]) -> Mapping[str, Any]:
        return self._call("finish", {"key": key, "receipt": dict(receipt)})["value"]
