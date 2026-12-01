"""Borrow one admitted Saved File effect for the exact Host invocation."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from threading import get_ident
from typing import Any

from core_runtime.authority.v4 import AuthorityDenied

NativeFileList = Callable[[str, bool], Mapping[str, Any]]
NativeFileRead = Callable[[str, int], tuple[bytes, int]]
NativeFileSearch = Callable[[str, str], Mapping[str, Any]]


@dataclass
class _SavedFileScope:
    envelope: object
    owner: int
    list_files: NativeFileList | None
    read_file: NativeFileRead | None
    search_files: NativeFileSearch | None
    active: bool = True
    used: bool = False

    def _claim(self) -> None:
        if not self.active or self.used or get_ident() != self.owner:
            raise AuthorityDenied("native Saved File effect scope is no longer usable")
        self.used = True

    def list_once(self, directory: str, recursive: bool) -> Mapping[str, Any]:
        if self.list_files is None:
            raise AuthorityDenied("native Saved File list is outside the admitted effect")
        self._claim()
        return self.list_files(directory, recursive)

    def read_once(self, relative: str, limit: int) -> tuple[bytes, int]:
        if self.read_file is None:
            raise AuthorityDenied("native Saved File read is outside the admitted effect")
        self._claim()
        return self.read_file(relative, limit)

    def search_once(self, directory: str, pattern: str) -> Mapping[str, Any]:
        if self.search_files is None:
            raise AuthorityDenied("native Saved File search is outside the admitted effect")
        self._claim()
        return self.search_files(directory, pattern)


_active_file: ContextVar[_SavedFileScope | None] = ContextVar(
    "native_saved_file_effect_scope", default=None,
)


@contextmanager
def bind_native_saved_file(
    envelope: object,
    *,
    list_files: NativeFileList | None = None,
    read_file: NativeFileRead | None = None,
    search_files: NativeFileSearch | None = None,
) -> Iterator[None]:
    """Bind exactly one effect to the retained File dispatch and current thread."""
    if _active_file.get() is not None or sum(
        callback is not None for callback in (list_files, read_file, search_files)
    ) != 1:
        raise AuthorityDenied("native Saved File must bind exactly one effect")
    scope = _SavedFileScope(envelope, get_ident(), list_files, read_file, search_files)
    token = _active_file.set(scope)
    try:
        yield
        if not scope.used:
            raise AuthorityDenied("native Saved File effect did not run")
    finally:
        scope.active = False
        _active_file.reset(token)


def capture_native_file_list(envelope: object) -> NativeFileList | None:
    """Return the private callback only to the original File contribution."""
    scope = _active_file.get()
    if scope is None or scope.envelope is not envelope or scope.list_files is None:
        return None
    return scope.list_once


def capture_native_file_read(envelope: object) -> NativeFileRead | None:
    """Return the private read callback only to the original File contribution."""
    scope = _active_file.get()
    if scope is None or scope.envelope is not envelope or scope.read_file is None:
        return None
    return scope.read_once


def capture_native_file_search(envelope: object) -> NativeFileSearch | None:
    """Return the private search callback only to the original File contribution."""
    scope = _active_file.get()
    if scope is None or scope.envelope is not envelope or scope.search_files is None:
        return None
    return scope.search_once
