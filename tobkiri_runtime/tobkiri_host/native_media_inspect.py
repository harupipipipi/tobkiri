"""Mediate one Wasm inspection through the captured, read-only File owner."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
import json
import math
from pathlib import PurePosixPath
from threading import get_ident
from typing import Any

from core_runtime.authority.v4 import AuthorityDenied
from core_runtime.native_provider_prepare_ipc import (
    MEDIA_INSPECT_MINIMUM_MEMORY,
    MediaInspectPhase,
    NativeMediaFileStat,
)

from .native_wasm_invocation import NativeWasmInvocationBackend

MEDIA_PACK = "rumi_media_inspect_service_pack"
MEDIA_FUNCTION = "rumi_media_inspect_service_pack.media-inspect.service"
MEDIA_OPERATION = (
    "tobkiri.service.media.inspect.v1",
    "rumi_media_inspect_service_pack.media-inspect",
)
MEDIA_ARTIFACT = (
    "sha256:daaac6cbdbe53bb825227740f3e6c8f42152738529aeaa92fe2c48e70e15ca42"
)
MEDIA_IMPLEMENTATION = (
    "sha256:73d0c3316b34ace2b00abf868dbbc6ac47c67be1a694b472485637f63b22553e"
)
MEDIA_REVISION = (
    "sha256:126f3e57d7495583979089d400899841257afaff7ab899253d80bba60c6517a3"
)
FILE_PACK = "rumi_file_inspect_pack"
FILE_FUNCTION = "rumi_file_inspect_pack.file-inspect.media"
FILE_OPERATION = (
    "tobkiri.service.file.inspect.v1",
    "rumi_file_inspect_pack.file-inspect.for-media",
)
FILE_LIST_SNAPSHOTS_RELEASE = (
    "sha256:df141be48a2da38e68364ba5c85904844c4c4383d2d215f9ee6b6fc93e1b0913",
    "sha256:8fa2cb59c3a6c02ff413cc74e035901a89e7a28c74e2782dd80f75bf3fc4b3e0",
)
FILE_RAW_READ_RELEASE = (
    "sha256:619f5fe1e68a619e5161f09cd8b4a1ad64439651b12b33907d3fb4b9aeedecca",
    "sha256:2225491b983d00e3c3f5800e27a0ae364183301c21777004d70a1413b3cd5b73",
)
FILE_STAT_RELEASE = (
    "sha256:d312d9b22b037747d6f226d00dae449a86de347de1530783a625b1bb8fe6d055",
    "sha256:29d684f8fd3fc2d0c4878c928ab6889f1454d02b9905fc65f93754c871d5efbd",
)
FILE_NATIVE_WORKSPACE_RELEASE = (
    "sha256:6406c88ec1e39b8aac13cfa44b688ea30819813e5d96f41f78ee63243c62d6c0",
    "sha256:9509bd1f9a8f9c715a6c0d9d51d62c17d962f7f0becabfca0d7c702611913aaf",
)
FILE_NATIVE_WORKSPACE_RELEASES = frozenset({
    FILE_NATIVE_WORKSPACE_RELEASE,
    ("sha256:3d6503775f3929acd4c34e9f6fd82f48fef88e64b4947569311b0a5928df057c",
     "sha256:cc2d13088172213db17ea7d3227cb2e38c42a1b150af416b50a49a870a4ca9ae"),
    ("sha256:d23b280b54750b767af6b1edab30ac9079eecf33794ae0ffef9aa5415f85fab1",
     "sha256:c3f09f5d4bf2e67376b441f73395c09f699c9ea77ada81948f0ae15678807dcb"),
    ("sha256:894e693ab8dfc5d0def7bbb427563ba7075cfaab9e798fdbc791da3af0d437d1",
     "sha256:b9424474209bf4d268410d8e531b1cb28e138731c543bfda76757be11fc00ba5"),
})
FILE_RELEASES = frozenset({
    (
        "sha256:8cbdde6fcd20008c509c3b834585ebe6c82ab2e1f706902dae0facbd44ca7f15",
        "sha256:122d1cc3bb7544137f2262a05b8e49cfeea2d9e65cef4de0fe99a379eb4ba416",
    ),
    FILE_LIST_SNAPSHOTS_RELEASE,
    FILE_RAW_READ_RELEASE,
    FILE_STAT_RELEASE,
    *FILE_NATIVE_WORKSPACE_RELEASES,
})
FILE_REVISION = (
    "sha256:120000de7f447efd8b7973c23cf293a22ec144fe49d8a1eb08c9aea73d30345b"
)
WORKSPACE_PACK = "rumi_workspace_mount_pack"
WORKSPACE_FUNCTION = "rumi_workspace_mount_pack.workspace-mount.resource"
WORKSPACE_OPERATION = (
    "tobkiri.resource.workspace.v1",
    "rumi_workspace_mount_pack.workspace-resource",
)
WORKSPACE_ARTIFACT = (
    "sha256:0ba8ccb137185dabe87e63ca11296ca5d10a18885ca1e9ab1ec6ec9490d6f349"
)
WORKSPACE_IMPLEMENTATION = (
    "sha256:6a66ac3cfe3bc3395c8cc179d14938509b352c698925454a572811fa2ecbae60"
)
WORKSPACE_REVISION = (
    "sha256:71356e27c97eb72918a59d95fa91b06efaf3b759842080f5a59e91272e369b1a"
)
_PREPARATION_LIMIT = 64 * 1024
MEDIA_DOCUMENT_MAX_BYTES = 4 * 1024 * 1024
_DOCUMENT_LIMIT = 6 * MEDIA_DOCUMENT_MAX_BYTES + _PREPARATION_LIMIT
_PUBLIC_FIELDS = ("name", "path", "workspace_id", "profile_id", "encoding")
_STAT_OPERATIONS = frozenset({"image.inspect", "audio.inspect", "recording.inspect"})


@dataclass
class _MediaFileEffectScope:
    envelope: object
    thread: int
    read: Callable[[str, int], tuple[bytes, int]] | None
    stat: Callable[[str], NativeMediaFileStat] | None
    active: bool = True
    used: bool = False

    def _claim(self) -> None:
        if not self.active or self.used or get_ident() != self.thread:
            raise AuthorityDenied("native Media File effect scope is no longer usable")
        self.used = True

    def read_once(self, relative: str, limit: int) -> tuple[bytes, int]:
        if self.read is None:
            raise AuthorityDenied("native Media File read does not match the selected effect")
        self._claim()
        return self.read(relative, limit)

    def stat_once(self, relative: str) -> NativeMediaFileStat:
        if self.stat is None:
            raise AuthorityDenied("native Media File stat does not match the selected effect")
        self._claim()
        return self.stat(relative)


_MEDIA_FILE_EFFECT_SCOPE: ContextVar[_MediaFileEffectScope | None] = ContextVar(
    "native_media_file_effect_scope", default=None,
)


@contextmanager
def bind_native_media_file_effect(
    envelope: object,
    *,
    read: Callable[[str, int], tuple[bytes, int]] | None = None,
    stat: Callable[[str], NativeMediaFileStat] | None = None,
) -> Iterator[None]:
    """Bind one effect to the exact retained File invocation and owner thread."""
    if _MEDIA_FILE_EFFECT_SCOPE.get() is not None or (read is None) == (stat is None):
        raise AuthorityDenied("native Media File must bind exactly one effect")
    scope = _MediaFileEffectScope(envelope, get_ident(), read, stat)
    token = _MEDIA_FILE_EFFECT_SCOPE.set(scope)
    try:
        yield
        if not scope.used:
            raise AuthorityDenied("native Media File effect did not run")
    finally:
        scope.active = False
        _MEDIA_FILE_EFFECT_SCOPE.reset(token)


def capture_native_media_file_read(
    envelope: object,
) -> Callable[[str, int], tuple[bytes, int]] | None:
    """Return the private callback only for the original captured File envelope."""
    scope = _MEDIA_FILE_EFFECT_SCOPE.get()
    if scope is None or scope.envelope is not envelope:
        return None
    return scope.read_once


def capture_native_media_file_stat(
    envelope: object,
) -> Callable[[str], NativeMediaFileStat] | None:
    """Return the descriptor stat only for the captured File envelope."""
    scope = _MEDIA_FILE_EFFECT_SCOPE.get()
    if scope is None or scope.envelope is not envelope:
        return None
    return scope.stat_once


class NativeMediaInspectBackend(NativeWasmInvocationBackend):
    """Borrow the exact signed Media Inspect operation through Launcher Wasm."""

    backend_id = "tobkiri.native-media-inspect-v1"
    memory_reservation_bytes = MEDIA_INSPECT_MINIMUM_MEMORY


def _encode(value: Mapping[str, Any], maximum: int) -> bytes:
    encoded = json.dumps(
        value, sort_keys=True, separators=(",", ":"), ensure_ascii=False,
        allow_nan=False,
    ).encode()
    if len(encoded) > maximum:
        raise ValueError("native Media Inspect document exceeds its limit")
    return encoded


def _object(entries: list[tuple[str, Any]]) -> dict[str, Any]:
    value = dict(entries)
    if len(value) != len(entries):
        raise ValueError("native Media Inspect returned duplicate fields")
    return value


def _finite_number(token: str) -> float:
    value = float(token)
    if not math.isfinite(value):
        raise ValueError("native Media Inspect returned a non-finite number")
    return value


def _decode(text: str, maximum: int) -> dict[str, Any]:
    if len(text.encode()) > maximum:
        raise ValueError("native Media Inspect document exceeds its limit")
    value = json.loads(
        text, object_pairs_hook=_object, parse_float=_finite_number,
        parse_constant=_finite_number,
    )
    if not isinstance(value, dict):
        raise ValueError("native Media Inspect result is not an object")
    return value


def run_media_inspect(
    payload: Mapping[str, Any],
    workspace: Mapping[str, Any],
    profile_id: str,
    execute: Callable[[MediaInspectPhase, bytes], str],
    read_file: Callable[[Mapping[str, Any], Callable[[Mapping[str, Any]], bytes]], bytes],
    assert_current: Callable[[], None],
) -> dict[str, Any]:
    """Verify the prepared request and attach Host authority exactly once.

    The managed Launcher validates the workspace before each phase. Recheck
    the selection after receiving its result, before dispatching or returning.
    """
    if (
        payload.get("profile_id") != profile_id
        or payload.get("workspace_id") != workspace["workspace_id"]
        or payload.get("require_selected") is not True
        or payload.get("_workspace_binding") != workspace
    ):
        raise AuthorityDenied("native Media Inspect workspace binding changed")
    name = payload.get("name")
    raw_path = payload.get("path")
    if (
        not isinstance(name, str)
        or (name != "document.parse" and name not in _STAT_OPERATIONS)
        or not isinstance(raw_path, str)
        or "\x00" in raw_path
        or "\\" in raw_path
    ):
        raise AuthorityDenied("native Media Inspect public request is invalid")
    path = PurePosixPath(raw_path.strip())
    if not path.parts or path.is_absolute() or ".." in path.parts:
        raise AuthorityDenied("native Media Inspect path is outside its Workspace")

    public = {key: payload[key] for key in _PUBLIC_FIELDS if key in payload}
    plan = _decode(
        execute("prepare-inspection", _encode(public, _PREPARATION_LIMIT)),
        _PREPARATION_LIMIT,
    )
    assert_current()
    if set(plan) == {"result"} and name == "document.parse":
        result = plan["result"]
        if isinstance(result, dict) and result.get("success") is False:
            return result
        raise AuthorityDenied("native Media Inspect result is invalid")

    expected = {
        "name": "read" if name == "document.parse" else "stat",
        "profile_id": profile_id,
        "workspace_id": workspace["workspace_id"],
        "path": path.as_posix(),
    }
    if name == "document.parse":
        expected.update(
            max_bytes=MEDIA_DOCUMENT_MAX_BYTES,
            encoding=str(payload.get("encoding") or "utf-8"),
        )
    if plan != {"request": expected}:
        raise AuthorityDenied("native Media Inspect changed its captured File request")

    def encode_projection(file: Mapping[str, Any]) -> bytes:
        # Only these public File fields affect the legacy result. In particular,
        # this never crosses the guest boundary with a root or mount identity.
        fields = ("content", "size") if name == "document.parse" else (
            "is_file", "modified_ns", "size",
        )
        return _encode(
            {"request": public, "file": {key: file[key] for key in fields if key in file}},
            _DOCUMENT_LIMIT,
        )

    document = read_file(
        {**expected, "require_selected": True, "_workspace_binding": dict(workspace)},
        encode_projection,
    )
    result = _decode(execute("project-result", document), _DOCUMENT_LIMIT)
    assert_current()
    return result
