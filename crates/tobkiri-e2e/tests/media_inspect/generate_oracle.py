"""Freeze public Media Inspect behavior and its exact File Inspect requests."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "tobkiri_runtime"))
from ecosystem.rumi_media_inspect_service_pack.runtime import (  # noqa: E402
    inspect as source,
)


def _json(value: Any) -> str:
    return json.dumps(
        value,
        ensure_ascii=False,
        allow_nan=False,
        separators=(",", ":"),
        sort_keys=True,
    )


def _request(name: str, path: Any, **fields: Any) -> dict[str, Any]:
    return {"name": name, "path": path, "workspace_id": "workspace", **fields}


class _InterceptFileRequest(Exception):
    """Keep the oracle's planning phase free of file reads."""


class _FileFixture:
    def __init__(self, *, reply: Any = None, intercept: bool = False) -> None:
        self.reply = reply
        self.intercept = intercept
        self.calls: list[dict[str, Any]] = []

    def invoke(
        self, contract_id: str, operation_id: str, payload: dict[str, Any],
    ) -> Any:
        assert contract_id == source.FILE_INSPECT
        assert operation_id == source.FILE_INSPECT_FOR_MEDIA
        assert not self.calls
        self.calls.append(payload)
        if self.intercept:
            raise _InterceptFileRequest()
        return self.reply


def _prepare(payload: dict[str, Any]) -> str | None:
    client = _FileFixture(intercept=True)
    try:
        result = source.MediaInspectService(client).invoke(payload["name"], payload)
    except _InterceptFileRequest:
        return _json({"request": client.calls[0]})
    except (ValueError, PermissionError, TypeError):
        assert not client.calls
        return None
    assert not client.calls
    return _json({"result": result})


def _project(request: dict[str, Any], reply: Any) -> str | None:
    client = _FileFixture(reply=reply)
    try:
        result = source.MediaInspectService(client).invoke(request["name"], request)
        assert len(client.calls) == 1
        return _json(result)
    except (ValueError, PermissionError, FileNotFoundError, TypeError, OverflowError):
        return None


def main() -> None:
    """Write hand-selected vectors using the original Python service."""
    cases = []
    for name, payload in (
        ("text-defaults", _request("document.parse", "readme.md")),
        ("case-and-dot-normalization", _request(
            "document.parse", " \x1c./notes//./仕様.JSON\u3000",
            workspace_id="  選択中\u2003",
            profile_id="my-profile",
            encoding="utf-16",
        )),
        ("file-request-encoding-and-profile-coercion", _request(
            "document.parse", "input.txt", workspace_id=7, profile_id=29, encoding=True,
        )),
        ("unsupported-document-does-not-require-workspace", {
            "name": "document.parse", "path": "a.pdf",
        }),
        ("hidden-name-has-no-suffix", _request("document.parse", ".json")),
        ("trailing-dot-has-no-suffix", _request("document.parse", "a.json.")),
        ("image-stat", _request("image.inspect", "media/絵.SvG")),
        ("audio-stat", _request("audio.inspect", "clip.FLAC")),
        ("recording-stat", _request("recording.inspect", "recording.mkv")),
        ("dotted-directory", _request("image.inspect", "archive.png/frame.jpg")),
        ("bad-recording-suffix", _request("recording.inspect", "frame.png")),
        ("unknown-operation", _request("image.read", "image.png")),
        ("escape-parent", _request("document.parse", "a/../../secret.txt")),
        ("absolute", _request("image.inspect", "//fixture/a.png")),
        ("empty-path", _request("document.parse", " . ")),
        ("empty-workspace", _request("document.parse", "file.txt",
                                     workspace_id="\u3000")),
    ):
        cases.append({
            "name": name, "operation": "prepare-inspection", "input": _json(payload),
            "expected": _prepare(payload),
        })

    for name, request, reply in (
        ("document-text", _request("document.parse", "memo.txt"), {
            "content": "先頭\r\n\x01\n", "size": 11, "path": "ignored",
        }),
        ("missing-content-and-size", _request("document.parse", "memo.txt"), {}),
        ("json-large-integer-and-float", _request("document.parse", "memo.json"), {
            "content": (
                '{"value":9007199254740993,"scores":[-0.0,1e-07],"label":"🌙"}'
            ),
            "size": 70,
        }),
        (
            "json-last-duplicate-and-nested-values",
            _request("document.parse", "memo.json"),
            {"content": '{"yes":[false,{"d":3}],"yes":9,"not-there":null}', "size": "51"},
        ),
        ("top-level-json-null", _request("document.parse", "memo.json"), {
            "content": "null", "size": 4,
        }),
        ("invalid-json-file", _request("document.parse", "memo.json"),
         {"content": "["}),
        ("non-object-file-reply", _request("document.parse", "memo.txt"), []),
        ("image-exact-nanoseconds", _request("image.inspect", "photo.png"), {
            "is_file": True, "size": 5, "modified_ns": 1_798_557_845_123_456_789,
        }),
        ("audio-before-epoch", _request("audio.inspect", "zero.aac"), {
            "is_file": True, "size": "5", "modified_ns": -1_798_557_845_123_456_789,
        }),
        ("recording-missing-size-defaults-to-zero",
         _request("recording.inspect", "archive.webm"), {"is_file": True}),
        ("directory-is-not-media", _request("image.inspect", "folder.png"), {
            "is_file": False, "is_dir": True,
        }),
        ("file-flag-is-an-exact-boolean", _request("image.inspect", "photo.png"), {
            "is_file": 1, "size": 5,
        }),
    ):
        cases.append({
            "name": name, "operation": "project-result",
            "input": _json({"request": request, "file": reply}),
            "expected": _project(request, reply),
        })

    # File Inspect may return a full four-MiB document. Don't store it in Git.
    count = source._MAX_TEXT_BYTES
    request = _request("document.parse", "full.txt")
    output = _project(request, {"content": "x" * count, "size": count})
    assert output is not None
    cases.append({
        "name": "full-four-mib-document", "operation": "project-result",
        "document_bytes": count,
        "expected_sha256": hashlib.sha256(output.encode()).hexdigest(),
    })
    print(json.dumps({
        "format": "tobkiri.media-inspect-python-oracle/1",
        "source_sha256": hashlib.sha256(Path(source.__file__).read_bytes()).hexdigest(),
        "cases": cases,
    }, indent=2, ensure_ascii=False, sort_keys=True))


if __name__ == "__main__":
    main()
