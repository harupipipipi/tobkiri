"""Guest Path/OS adapters for the original nativeKit inspection reachpoints.

Only trusted bootstrap supplies the native port, real input bindings, host
flavor and disclosed lexical values. These wrappers confer no authority: the
native implementation must check actual owner/target/operation/phase/occurrence
and retain FDs/iterators through physical completion and invocation teardown.
No ambient filesystem fallback is provided. Actual native admission and module
preamble integration remain separate prerequisites for whole-source execution.
"""

from __future__ import annotations

import base64
import binascii
from dataclasses import dataclass
import io
from pathlib import PurePosixPath, PureWindowsPath
import re
from typing import Any, Callable, Iterator

import ordered_json_v2 as wire

from .value_graph import Scope, UnsupportedValue

_PREFIX = "io.tobkiri.native-inspection-"
_CATALOG_REQUEST = "io.tobkiri.native-catalog-request.v1"
_CATALOG_PIN_DIGEST = re.compile(r"sha256:[0-9a-f]{64}")


class _UnboundPlatformArtifacts(BaseException):
    """Stop before the first unconnected Shell tree operation."""


def _binding(value: Any) -> str:
    if type(value) is not str or not re.fullmatch(r"[A-Za-z0-9_-]{1,128}", value):
        raise UnsupportedValue("invalid issued native binding")
    return value


@dataclass(frozen=True)
class _Stat:
    st_mode: int
    st_dev: int
    st_ino: int
    st_size: int
    st_mtime_ns: int

    def __getattr__(self, name: str) -> Any:
        raise UnsupportedValue("native stat observation is not represented")


class PathBridge:
    """Invocation-local port supplied by trusted nativeKit bootstrap only.

    The port uses the existing funded fixed import, not a new account/budget.
    The native side owns binding admission and validates each full expression;
    parent/child derivation alone never enlarges an allowed target set. The
    optional cwd binding is a live operation target, never an inventory-time
    cwd snapshot. Module anchors must be actual fixed resource bindings.
    """

    def __init__(
        self, scope: Scope, flavor: str, inspect: Callable[[str], str], *,
        os_flags: dict[str, int], cwd_binding: str | None = None,
        decode_error: Callable[[Any], BaseException] | None = None,
    ) -> None:
        if (type(scope) is not Scope or type(flavor) is not str
                or flavor not in {"posix", "windows"}):
            raise UnsupportedValue("unsupported native Path context")
        if (type(os_flags) is not dict or "O_RDONLY" not in os_flags
                or set(os_flags) - {"O_RDONLY", "O_NOFOLLOW"}
                or any(type(v) is not int for v in os_flags.values())):
            raise UnsupportedValue("unsupported native OS flags")
        self.scope = scope
        self._pure = PurePosixPath if flavor == "posix" else PureWindowsPath
        self._inspect = inspect
        self._decode_error = decode_error
        self._cwd = None if cwd_binding is None else _binding(cwd_binding)
        self.os = NativeOS(self, dict(os_flags))
        # This is only the active original call's codec context. The native
        # fixed REVIEW caller selects/adopts the real controller independently;
        # changing this guest field cannot enable any native operation.
        self._catalog_root: NativePath | None = None
        self._catalog_snapshot_root: NativePath | None = None
        self._catalog_snapshot_result: Any = None
        self._resolving_catalog = False
        self._verified_catalog_rows: Iterator | None = None
        self._resolver_artifact_root: NativePath | None = None
        self._resolver_resolved_root: NativePath | None = None
        self._resolver_shell_leaf: NativePath | None = None
        self._resolver_digest_started = False
        self._resolver_file: NativePath | None = None
        self._resolver_directory: NativePath | None = None
        self._resolver_entrypoint: NativePath | None = None
        self._resolver_entrypoint_closed = False
        self._resolver_header_closed = False
        self._resolver_verified_artifact: NativePath | None = None
        self._resolver_source_anchor: NativePath | None = None
        self._resolver_catalog_root: NativePath | None = None
        self._resolver_setup_projections = False

    def _load_catalog(self, target: Callable, root: NativePath) -> Any:
        if (self._catalog_root is not None or self._resolving_catalog
                or root._bridge is not self):
            raise UnsupportedValue("nested or foreign catalog call")
        row = self._catalog_request(root._target(), "root", [])
        if row.get("kind") == "snapshot-root":
            if set(row) != {"kind", "binding", "value"} or row["binding"] != root._binding:
                raise UnsupportedValue("invalid native catalog snapshot root")
            selected = self.bind(row["binding"], row["value"])
            if not selected.is_absolute():
                raise UnsupportedValue("invalid native catalog snapshot root")
            self._catalog_snapshot_root = selected
        else:
            selected = self._value(row, "path", catalog=True)
        self._catalog_root = selected
        try:
            result = target(selected)
            if self._catalog_snapshot_root is not None and (
                self._catalog_snapshot_result is None
                or result is not self._catalog_snapshot_result
            ):
                raise UnsupportedValue("native catalog snapshot was not materialized")
            return result
        finally:
            self._catalog_root = None
            self._catalog_snapshot_root = None
            self._catalog_snapshot_result = None

    def _with_verified_catalog_rows(self, rows, target):
        if (self._verified_catalog_rows is not None or self._catalog_root is not None
                or self._resolving_catalog):
            raise UnsupportedValue("nested verified Pack catalog call")
        self._verified_catalog_rows = iter(rows)
        try:
            result = target()
            if next(self._verified_catalog_rows, None) is not None:
                raise UnsupportedValue("original catalog did not consume every verified Pack")
            return result
        finally:
            self._verified_catalog_rows = None

    def _take_verified_executable(self, pack_id, manifest, *, retained_bundled_origin=None):
        rows = self._verified_catalog_rows
        if rows is None or retained_bundled_origin is not None:
            raise UnsupportedValue("verified Pack read is outside recovery")
        row = next(rows, None)
        if row is None or type(pack_id) is not str or row[0] != pack_id or row[1] is not manifest:
            raise UnsupportedValue("verified Pack read order or manifest differs")
        return row[2]

    def _catalog_request(self, target: dict, operation: str, args: list) -> dict:
        return self._request(target, operation, args,
                             format_id=_CATALOG_REQUEST)

    def _resolve_catalog(
        self, target: Callable, root: NativePath, artifact_root: NativePath | None,
        *args: Any, _setup_projections: bool = False, **kwargs: Any,
    ) -> Any:
        if (root._bridge is not self or root._binding is None
                or (artifact_root is not None and (
                    type(artifact_root) is not NativePath or artifact_root._bridge is not self))
                or type(_setup_projections) is not bool
                or (_setup_projections and root._steps != ())
                or self._catalog_root is not None or self._resolving_catalog):
            raise UnsupportedValue("nested or foreign resolver catalog call")
        self._resolving_catalog = True
        self._resolver_artifact_root = artifact_root
        self._resolver_catalog_root = root
        self._resolver_setup_projections = _setup_projections
        try:
            return target(*args, **kwargs)
        finally:
            self._resolver_source_anchor = None
            self._resolver_verified_artifact = None
            self._resolver_entrypoint = None
            self._resolver_entrypoint_closed = False
            self._resolver_header_closed = False
            self._resolver_digest_started = False
            self._resolver_file = None
            self._resolver_directory = None
            self._resolver_shell_leaf = None
            self._resolver_resolved_root = None
            self._resolver_artifact_root = None
            self._resolver_catalog_root = None
            self._resolver_setup_projections = False
            self._resolving_catalog = False

    def _resolve_setup_projection_rows(
        self, selections: Any, artifact_pins: Any,
    ) -> list[dict[str, Any]]:
        """Request the registered candidate's projection rows from native review."""
        root = self._resolver_catalog_root
        if (not self._resolving_catalog or not self._resolver_setup_projections
                or type(root) is not NativePath or root._bridge is not self
                or root._binding is None or root._steps != ()):
            raise UnsupportedValue("Setup projection inspection is outside its fixed call")
        target = root._target()
        if target != {"binding": root._binding, "steps": []}:
            raise UnsupportedValue("Setup projection catalog root is not exact")
        response = self._catalog_request(target, "resolve-setup-projections", [])
        if response == {"kind": "setup-projections-error"}:
            raise UnsupportedValue("Setup projection resolution is unavailable")
        if (type(response) is not dict or set(response) != {"kind", "rows"}
                or response["kind"] != "setup-projections"
                or type(response["rows"]) is not list):
            raise UnsupportedValue("invalid Setup projection result")
        rows = response["rows"]
        self._check_setup_projection_rows(selections, artifact_pins, rows)
        return rows

    @staticmethod
    def _check_setup_projection_rows(
        selections: Any, artifact_pins: Any, rows: list[Any],
    ) -> None:
        """Bind native rows to the original resolver inputs and selected pins."""
        if type(selections) is not list or type(artifact_pins) is not dict:
            raise UnsupportedValue("Setup projection inputs are not represented")
        expected: dict[str, dict[str, Any]] = {}
        resolved_sources: dict[str, dict[str, Any]] = {}
        invalid_success = False
        for selection in selections:
            if type(selection) is not dict:
                raise UnsupportedValue("Setup projection selection is not represented")
            projection_id = selection.get("projection_id") or ""
            kind = selection.get("kind") or ""
            artifact_root = selection.get("artifact_root")
            if (type(projection_id) is not str or not projection_id
                    or type(kind) is not str or type(artifact_root) is not str
                    or projection_id in expected):
                raise UnsupportedValue("Setup projection identity is not normalized")
            identity: dict[str, Any] = {
                "projection_id": projection_id,
                "kind": kind,
                "artifact_root": artifact_root,
            }
            pack_id = selection.get("source_pack_id")
            if pack_id is not None:
                if type(pack_id) is not str:
                    raise UnsupportedValue("Setup projection Pack identity is not represented")
                identity["source_pack_id"] = pack_id
                pin = artifact_pins.get(pack_id)
                if (type(pin) is not str
                        or _CATALOG_PIN_DIGEST.fullmatch(pin) is None):
                    identity["source_artifact_digest"] = None
                else:
                    identity["source_artifact_digest"] = pin
            elif "source_artifact_digest" in selection:
                invalid_success = True
            legacy_id = selection.get("source_legacy_pack_id")
            if legacy_id is not None:
                if type(legacy_id) is not str:
                    raise UnsupportedValue("Setup projection legacy identity is not represented")
                identity["source_legacy_pack_id"] = legacy_id
                if pack_id is not None:
                    invalid_success = True
            expected[projection_id] = identity
            if selection.get("content_digest") is not None:
                resolved_sources[projection_id] = selection

        if invalid_success:
            raise UnsupportedValue("Setup projection origins are not normalized")
        if len(rows) != len(expected):
            raise UnsupportedValue("Setup projection result differs from its selections")
        previous = ""
        for row in rows:
            if type(row) is not dict:
                raise UnsupportedValue("Setup projection row is not represented")
            projection_id = row.get("projection_id")
            if (type(projection_id) is not str or projection_id not in expected
                    or projection_id <= previous):
                raise UnsupportedValue("Setup projection rows are not normalized")
            previous = projection_id
            identity = expected[projection_id]
            if any(row.get(key) != value for key, value in identity.items()):
                raise UnsupportedValue("Setup projection identity or Pack pin differs")
            if (projection_id in resolved_sources
                    and row != resolved_sources[projection_id]):
                raise UnsupportedValue("resolved Setup projection differs from its source")
            allowed = {
                "projection_id", "kind", "artifact_root", "content_digest", "file_count",
                "source_pack_id", "source_artifact_digest", "source_legacy_pack_id",
            }
            if (set(row) - allowed
                    or not {"projection_id", "kind", "artifact_root", "content_digest",
                            "file_count"}.issubset(row)
                    or type(row["content_digest"]) is not str
                    or _CATALOG_PIN_DIGEST.fullmatch(row["content_digest"]) is None
                    or type(row["file_count"]) is not int or row["file_count"] <= 0):
                raise UnsupportedValue("Setup projection row fields are not represented")
            for key in ("source_pack_id", "source_artifact_digest", "source_legacy_pack_id"):
                if (key in identity) != (key in row):
                    raise UnsupportedValue("Setup projection origin differs from its selection")

    def _shell_tree_path(self, path: NativePath) -> bool:
        leaf = self._resolver_shell_leaf
        return (self._resolving_catalog and leaf is not None
                and path._bridge is self and path._binding == leaf._binding
                and path._steps[:len(leaf._steps)] == leaf._steps
                and all(step[0] == "join" for step in path._steps[len(leaf._steps):]))

    def bind(self, binding: str, lexical: str) -> NativePath:
        """Wrap an already admitted native target and its exact disclosed value."""
        if type(lexical) is not str:
            raise UnsupportedValue("native path value is not represented")
        return NativePath(self, self._pure(lexical), _binding(binding), ())

    def path(self, value: str | NativePath = ".") -> NativePath:
        """Construct lexical DATA without stat/resolve/cwd or target admission."""
        if type(value) is NativePath:
            if value._bridge is not self:
                raise UnsupportedValue("foreign native Path context")
            return NativePath(self, value._pure, value._binding, value._steps)
        if type(value) is not str:
            raise UnsupportedValue("Path constructor input is not represented")
        return NativePath(self, self._pure(value), None, ())

    def module_path(
        self, original_file: str, anchor: NativePath,
    ) -> type:
        """Bind one pinned module's __file__ before its top-level execution.

        Original functions/classes remain unchanged. The native anchor and its
        fixed module/resource role must be admitted independently; matching a
        guest string here never supplies authority to an ordinary Pack.
        """
        if (type(original_file) is not str or type(anchor) is not NativePath
                or anchor._bridge is not self or anchor._binding is None):
            raise UnsupportedValue("invalid native module anchor")

        bridge = self

        class PathType(type):
            def __call__(cls, value: str | NativePath = ".") -> NativePath:
                if type(value) is str and value == original_file:
                    return bridge.path(anchor)
                return bridge.path(value)

            def __instancecheck__(cls, value: Any) -> bool:
                # Original delegated verification uses isinstance(value, Path).
                # This is only a concrete wrapper type check, never authority,
                # liveness or __class__ supplied by the object being inspected.
                return type(value) is NativePath

        class Path(metaclass=PathType):
            """Fixed module-local constructor/type facade, not an IO grant."""

        return Path

    def _request(self, target: dict[str, Any], operation: str, args: list,
                 *, format_id: str | None = None) -> dict:
        # Do not catch native resource/cancellation/panic failures. Only the
        # explicitly returned closed domain DATA channel may be decoded below.
        response = self._inspect(wire.dumps({
            "format": format_id or (
                _CATALOG_REQUEST if self._catalog_root is not None or self._resolving_catalog
                else _PREFIX + "request.v1"
            ),
            "scope": self.scope.wire(),
            "target": target, "operation": operation, "args": args,
        }))
        try:
            frame = wire.loads(response)
        except wire.OrderedJSONError:
            raise UnsupportedValue("invalid native inspection response") from None
        if (type(frame) is not dict
                or frame.get("format") != _PREFIX + "response.v1"
                or frame.get("scope") != self.scope.wire()):
            raise UnsupportedValue("invalid or foreign native inspection response")
        if set(frame) == {"format", "scope", "error"}:
            raise self._catalog_error(frame["error"])
        if (set(frame) != {"format", "scope", "result"}
                or type(frame["result"]) is not dict):
            raise UnsupportedValue("invalid native inspection result")
        return frame["result"]

    def _catalog_error(self, row: Any) -> Exception:
        if self._decode_error is None:
            raise UnsupportedValue("native error disclosure is not connected")
        error = self._decode_error(row)
        if (not isinstance(error, Exception)
                or isinstance(error, (MemoryError, RecursionError))):
            raise UnsupportedValue("native execution failures cannot be domain DATA")
        return error

    def _value(self, row: dict, kind: str, *, catalog: bool = False) -> Any:
        if row.get("kind") != kind:
            raise UnsupportedValue("native result kind does not match operation")
        if kind == "path":
            if set(row) not in ({"kind", "binding", "value"},
                                {"kind", "binding", "value", "steps"}):
                raise UnsupportedValue("invalid native path result")
            if "steps" in row and not (catalog or self._catalog_root is not None):
                raise UnsupportedValue("catalog path DATA outside its fixed call")
            result = self.bind(row["binding"], row["value"])
            if "steps" in row:
                steps = row["steps"]
                if (type(steps) is not list or any(type(s) is not list or
                        len(s) != 2 or any(type(v) is not str for v in s)
                        for s in steps)):
                    raise UnsupportedValue("invalid catalog path DATA")
                result._steps = tuple(tuple(s) for s in steps)
            return result
        if kind == "unit":
            if set(row) != {"kind"}:
                raise UnsupportedValue("invalid native unit result")
            return None
        if kind == "stat":
            fields = tuple(_Stat.__dataclass_fields__)
            if (set(row) != {"kind", *fields}
                    or any(type(row[name]) is not int for name in fields)):
                raise UnsupportedValue("invalid native stat observation")
            return _Stat(*(row[name] for name in fields))
        if set(row) != {"kind", "value"}:
            raise UnsupportedValue("invalid native scalar result")
        if kind == "int" and type(row["value"]) is int:
            return row["value"]
        if kind == "bool" and type(row["value"]) is bool:
            return row["value"]
        if kind == "bytes" and type(row["value"]) is str:
            try:
                return base64.b64decode(row["value"], validate=True)
            except (ValueError, binascii.Error):
                raise UnsupportedValue("invalid native byte result") from None
        raise UnsupportedValue("native result value is not represented")


class NativePath:
    """Path DATA plus a retained native base and unevaluated lexical derivation."""

    def __init__(self, bridge: PathBridge, pure: Any, binding: str | None,
                 steps: tuple[tuple[str, str], ...]) -> None:
        self._bridge, self._pure = bridge, pure
        self._binding, self._steps = binding, steps

    def _derive(self, pure: Any, op: str, arg: str = "") -> NativePath:
        return NativePath(self._bridge, pure, self._binding, self._steps + ((op, arg),))

    def _target(self) -> dict:
        if self._binding is None:
            raise UnsupportedValue("unbound lexical Path has no native IO target")
        return {"binding": self._binding, "steps": [list(s) for s in self._steps]}

    def _effect(self, operation: str, kind: str, args: list | None = None) -> Any:
        return self._bridge._value(
            self._bridge._request(self._target(), operation, args or []), kind
        )

    @property
    def parts(self) -> tuple[str, ...]:
        return self._pure.parts

    @property
    def name(self) -> str:
        return self._pure.name

    @property
    def suffix(self) -> str:
        return self._pure.suffix

    @property
    def suffixes(self) -> list[str]:
        return self._pure.suffixes

    def with_name(self, name: str) -> NativePath:
        # Let the pinned guest PurePath validate and compute lexical DATA.
        # Keep the original binding; a sibling is not a new native grant.
        return self._derive(self._pure.with_name(name), "with-name", name)

    def with_suffix(self, suffix: str) -> NativePath:
        return self._derive(self._pure.with_suffix(suffix), "with-suffix", suffix)

    @property
    def parent(self) -> NativePath:
        return self._derive(self._pure.parent, "parent")

    @property
    def parents(self) -> tuple[NativePath, ...]:
        values = []
        current = self
        for _ in self._pure.parents:
            current = current.parent
            values.append(current)
        return tuple(values)

    def __truediv__(self, value: str | NativePath) -> NativePath:
        raw = str(value._pure) if type(value) is NativePath else value
        if type(raw) is not str:
            return NotImplemented
        # Preserve native PurePath drive/root behavior, including Windows
        # drive-relative and rooted joins; admission remains native at effect.
        return self._derive(self._pure / raw, "join", raw)

    def __str__(self) -> str:
        return str(self._pure)

    def __fspath__(self) -> str:
        bridge = self._bridge
        if ((self is bridge._resolver_file and bridge._shell_tree_path(self))
                or self is bridge._resolver_entrypoint):
            raise _UnboundPlatformArtifacts
        return str(self._pure)

    def __eq__(self, other: Any) -> Any:
        value = other._pure if type(other) is NativePath else other
        return self._pure.__eq__(value)

    def __lt__(self, other: Any) -> Any:
        value = other._pure if type(other) is NativePath else other
        return self._pure.__lt__(value)

    def __le__(self, other: Any) -> Any:
        value = other._pure if type(other) is NativePath else other
        return self._pure.__le__(value)

    def __gt__(self, other: Any) -> Any:
        value = other._pure if type(other) is NativePath else other
        return self._pure.__gt__(value)

    def __ge__(self, other: Any) -> Any:
        value = other._pure if type(other) is NativePath else other
        return self._pure.__ge__(value)

    def __hash__(self) -> int:
        return hash(self._pure)

    def is_absolute(self) -> bool:
        return self._pure.is_absolute()

    def as_posix(self) -> str:
        return self._pure.as_posix()

    def relative_to(self, other: NativePath) -> NativePath:
        value = other._pure if type(other) is NativePath else other
        return self._bridge.path(str(self._pure.relative_to(value)))

    def absolute(self) -> NativePath:
        if self._pure.is_absolute():
            return self
        if self._binding is not None:
            return self._effect("absolute", "path")
        if self._bridge._cwd is None:
            raise UnsupportedValue("live native cwd binding is not connected")
        return self._bridge._value(self._bridge._request(
            {"binding": self._bridge._cwd, "steps": []},
            "absolute", [str(self._pure)],
        ), "path")

    def resolve(self, strict: bool = False) -> NativePath:
        bridge = self._bridge
        anchor = bridge._resolver_source_anchor
        if (anchor is not None and strict is False and not self._steps
                and self._binding == anchor._binding and self._pure == anchor._pure):
            result = bridge._request(self._target(), "resolve", [False],
                                     format_id=_PREFIX + "request.v1")
            return bridge._value(result, "path")
        if bridge._resolver_digest_started:
            root = bridge._resolver_resolved_root
            if (strict is not True or root is None or self._binding != root._binding
                    or self._steps[:len(root._steps)] != root._steps
                    or len(self._steps) != len(root._steps) + 1
                    or self._steps[-1][0] != "join"):
                raise _UnboundPlatformArtifacts
            if bridge._resolver_entrypoint is None:
                bridge._resolver_entrypoint = self
            elif self is not bridge._resolver_shell_leaf:
                raise _UnboundPlatformArtifacts
            row = bridge._catalog_request(self._target(), "resolve", [True])
            if row.get("binding") != self._binding or row.get("steps") != [list(s) for s in self._steps]:
                raise UnsupportedValue("invalid resolved Shell path")
            return bridge._value(row, "path", catalog=True)
        if strict is True and self is self._bridge._resolver_artifact_root:
            bridge = self._bridge
            row = bridge._catalog_request(self._target(), "resolve", [True])
            if (row.get("binding") != self._binding
                    or row.get("steps") != [["shell-resolved-root", ""]]):
                raise UnsupportedValue("invalid resolved Shell root")
            resolved = bridge._value(row, "path", catalog=True)
            bridge._resolver_resolved_root = resolved
            return resolved
        return self._effect("resolve", "path", [strict])

    def is_symlink(self) -> bool:
        result = self._effect("is-symlink", "bool")
        bridge = self._bridge
        root = bridge._resolver_resolved_root
        if (root is not None and bridge._resolver_shell_leaf is None
                and self._binding == root._binding):
            prefix = root._steps
            tail = self._steps[len(prefix):]
            if (self._steps[:len(prefix)] == prefix
                    and len(tail) == 1 and tail[0][0] == "join"):
                bridge._resolver_shell_leaf = self
        return result

    def is_file(self) -> bool:
        result = self._effect("is-file", "bool")
        bridge = self._bridge
        if bridge._shell_tree_path(self):
            if self is bridge._resolver_shell_leaf:
                bridge._resolver_digest_started = True
            bridge._resolver_file = self if result else None
        return result

    def is_dir(self) -> bool:
        result = self._effect("is-dir", "bool")
        bridge = self._bridge
        if bridge._shell_tree_path(self):
            bridge._resolver_directory = self if result else None
        return result

    def read_bytes(self) -> bytes:
        return self._effect("read-bytes", "bytes")

    def _catalog_read(self, operation: str, index: int) -> dict:
        bridge = self._bridge
        if bridge._catalog_root is None:
            raise UnsupportedValue("catalog read outside its fixed call")
        return bridge._catalog_request(self._target(), operation, [index])

    def _read_catalog_entry(self, index: int) -> tuple[str, bytes | str]:
        row = self._catalog_read("read-entry", index)
        kind = row.get("kind")
        if kind == "bytes":
            return kind, self._bridge._value(row, "bytes")
        if set(row) != {"kind", "value"} or type(row["value"]) is not str:
            raise UnsupportedValue("invalid native catalog entry result")
        value = row["value"]
        if kind == "document" or (
            kind == "catalog-path-rejection" and value in {"escape", "symlink", "null-byte"}
        ):
            return kind, value
        raise UnsupportedValue("invalid native catalog entry result")

    def _read_catalog_pin_digest(self, index: int) -> str:
        row = self._catalog_read("read-pin-digest", index)
        if (
            set(row) != {"kind", "value"}
            or row["kind"] != "catalog-pin-digest"
            or type(row["value"]) is not str
            or _CATALOG_PIN_DIGEST.fullmatch(row["value"]) is None
        ):
            raise UnsupportedValue("invalid native catalog pin digest result")
        return row["value"]

    def _catalog_snapshot(self, operation: str, args: list) -> dict:
        bridge = self._bridge
        if (
            self is not bridge._catalog_snapshot_root
            or self is not bridge._catalog_root
            or bridge._catalog_snapshot_result is not None
            or operation not in {
                "snapshot-open",
                "snapshot-byte-rows",
                "snapshot-close",
                "snapshot-invalid-document-bytes",
            }
        ):
            raise UnsupportedValue("catalog snapshot outside its fixed call")
        return bridge._catalog_request(self._target(), operation, args)

    def _finish_catalog_snapshot(self, count: int, value: Any) -> None:
        self._bridge._value(self._catalog_snapshot("snapshot-close", [count]), "unit")
        self._bridge._catalog_snapshot_result = value

    def lstat(self) -> _Stat:
        return self._effect("lstat", "stat")

    def _iterator(self, operation: str, args: list) -> Iterator[NativePath]:
        row = self._bridge._request(self._target(), operation, args)
        if set(row) != {"kind", "binding"} or row["kind"] != "iterator":
            raise UnsupportedValue("invalid native iterator result")
        target = {"binding": _binding(row["binding"]), "steps": []}

        return self._iterate(target)

    def _iterate(self, target: dict) -> Iterator[NativePath]:
        try:
            while True:
                row = self._bridge._request(target, "iterator-next", [])
                if row == {"kind": "end"}:
                    return
                yield self._bridge._value(row, "path")
        finally:
            self._bridge._value(self._bridge._request(
                target, "iterator-close", [],
            ), "unit")

    def iterdir(self) -> Iterator[NativePath]:
        bridge = self._bridge
        if self is bridge._resolver_directory and bridge._shell_tree_path(self):
            row = bridge._catalog_request(self._target(), "iterdir", [])
            names = row.get("value")
            if (set(row) != {"kind", "value"} or row["kind"] != "shell-directory"
                    or type(names) is not list or any(
                        type(name) is not str or name in {"", ".", ".."}
                        or "/" in name or "\0" in name for name in names)):
                raise UnsupportedValue("invalid selected Shell directory result")
            return (self / name for name in names)
        # Pinned Python 3.13 Path.iterdir obtains its scandir entries at the
        # method call, before returning its generator. NativeKit must finish
        # that original enumeration here, not defer it to iterator-next.
        return self._iterator("iterdir", [])

    def glob(self, pattern: str) -> Iterator[NativePath]:
        # No eager enumeration: the original consumer drives this generator.
        yield from self._iterator("glob", [pattern])

    def rglob(self, pattern: str) -> Iterator[NativePath]:
        # Generator creation does no inspection. Native iteration starts at the
        # first next(), stays in original order, and closes on completion/error.
        yield from self._iterator("rglob", [pattern])


class _Descriptor:
    def __init__(self, bridge: PathBridge, binding: str, *,
                 shell_steps: tuple[tuple[str, str], ...] | None = None,
                 entrypoint: bool = False, header: bool = False) -> None:
        self.bridge, self.binding, self.closed = bridge, binding, False
        self.shell_steps = shell_steps
        self.entrypoint = entrypoint
        self.header = header


class NativeOS:
    """Module-local OS observations; exact reads, no coalescing or EOF caching."""

    def __init__(self, bridge: PathBridge, flags: dict[str, int]) -> None:
        self._bridge, self._flags = bridge, flags

    def __getattr__(self, name: str) -> int:
        if name in self._flags:
            return self._flags[name]
        if name == "O_NOFOLLOW":
            raise AttributeError(name)
        raise UnsupportedValue("native OS observation is not represented")

    def fspath(self, path: NativePath) -> NativePath:
        if (type(path) is NativePath and
                ((path is self._bridge._resolver_file and self._bridge._shell_tree_path(path))
                 or path is self._bridge._resolver_entrypoint)):
            return path
        raise UnsupportedValue("native fspath input is not represented")

    def open(self, path: NativePath, flags: int) -> _Descriptor:
        if type(path) is not NativePath or path._bridge is not self._bridge:
            raise UnsupportedValue("native open requires its actual Path context")
        header = self._bridge._resolver_entrypoint_closed and path is self._bridge._resolver_entrypoint
        if self._bridge._resolver_entrypoint_closed and (not header or self._bridge._resolver_header_closed):
            raise _UnboundPlatformArtifacts
        row = self._bridge._request(path._target(), "open", [flags])
        if set(row) != {"kind", "binding"} or row["kind"] != "fd":
            raise UnsupportedValue("invalid native descriptor result")
        binding = _binding(row["binding"])
        shell_file = (path is self._bridge._resolver_file
                      and self._bridge._shell_tree_path(path))
        entrypoint = path is self._bridge._resolver_entrypoint
        if (shell_file or entrypoint) and binding != path._binding:
            raise UnsupportedValue("invalid selected Shell descriptor binding")
        return _Descriptor(self._bridge, binding,
                           shell_steps=path._steps if shell_file or entrypoint else None,
                           entrypoint=entrypoint, header=header)

    def _call(self, fd: _Descriptor, operation: str, kind: str,
              args: list | None = None) -> Any:
        if (type(fd) is not _Descriptor or fd.bridge is not self._bridge or fd.closed):
            raise UnsupportedValue("closed or foreign native descriptor")
        return self._bridge._value(self._bridge._request(
            {"binding": fd.binding, "steps": ([["shell-header-file" if fd.header else "shell-entrypoint-file" if fd.entrypoint else "shell-file", ""], *map(list, fd.shell_steps)]
                                             if fd.shell_steps is not None else [])},
            operation, args or [],
        ), kind)

    def fstat(self, fd: _Descriptor) -> _Stat:
        return self._call(fd, "fstat", "stat")

    def read(self, fd: _Descriptor, size: int) -> bytes:
        return self._call(fd, "read", "bytes", [size])

    def lseek(self, fd: _Descriptor, offset: int, whence: int) -> int:
        return self._call(fd, "seek", "int", [offset, whence])

    def fdopen(self, fd: _Descriptor, mode: str) -> io.BufferedReader:
        if (type(fd) is not _Descriptor or fd.bridge is not self._bridge
                or fd.closed or fd.shell_steps is None or mode != "rb"):
            raise UnsupportedValue("native fdopen input is not represented")
        raw = _ShellRawReader(self, fd)
        try:
            return raw if fd.header else io.BufferedReader(raw)
        except BaseException:
            raw.close()
            raise

    def close(self, fd: _Descriptor) -> None:
        try:
            self._call(fd, "close", "unit")
        finally:
            if type(fd) is _Descriptor and fd.bridge is self._bridge:
                fd.closed = True
                if fd.header:
                    self._bridge._resolver_header_closed = True
                elif fd.entrypoint:
                    self._bridge._resolver_entrypoint_closed = True


class _ShellRawReader(io.RawIOBase):
    """Buffered reader over the admitted descriptor, with no OS fallback."""

    def __init__(self, native_os: NativeOS, fd: _Descriptor) -> None:
        super().__init__()
        self._os, self._fd = native_os, fd

    def readable(self) -> bool:
        return True

    def seekable(self) -> bool:
        return True

    def fileno(self) -> _Descriptor:
        return self._fd

    def readinto(self, buffer: Any) -> int:
        data = self._os.read(self._fd, len(buffer))
        if len(data) > len(buffer):
            raise UnsupportedValue("native read exceeds requested size")
        buffer[:len(data)] = data
        return len(data)

    def seek(self, offset: int, whence: int = 0) -> int:
        return self._os.lseek(self._fd, offset, whence)

    def close(self) -> None:
        if not self.closed:
            try:
                self._os.close(self._fd)
            finally:
                super().close()
