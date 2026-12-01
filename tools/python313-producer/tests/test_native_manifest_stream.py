"""Fixed manifest feed protocol and original parser parity; no native IO proof."""

from __future__ import annotations

import base64
import json
from pathlib import Path
import sys
from types import ModuleType

import pytest

PRODUCER = Path(__file__).resolve().parents[1]
ROOT = PRODUCER.parents[1]
sys.path[:0] = [str(PRODUCER), str(ROOT / "packs/local.ai-tool-bridge-ordered-python")]

import ordered_json_v2 as wire  # noqa: E402
from harness_native.dispatcher import Dispatcher, MethodRaised, OriginalRuntime, PREFIX  # noqa: E402
from harness_native.value_graph import InvalidFrame, RecordType  # noqa: E402

PAGE = 192 * 1024
SCOPE = ["1", "2", "3", "4"]


def dispatcher() -> Dispatcher:
    """Create an isolated registry admitting only original manifest exceptions."""
    errors = (
        ("json-decode-error", json.JSONDecodeError),
        ("unicode-decode-error", UnicodeDecodeError),
    )
    result = Dispatcher(
        lambda _: OriginalRuntime(
            object(),
            tuple(RecordType(kind, cls) for kind, cls in errors),
            tuple(cls for _, cls in errors),
        )
    )
    result.init(wire.dumps({"format": PREFIX + "init.v1", "scope": SCOPE}))
    return result


def feed(monkeypatch, raw, mutate=None):
    """Bind only the same fixed inspect import used by the component."""
    requests = []

    def inspect(payload):
        request = wire.loads(payload)
        assert set(request) == {"format", "scope", "offset"}
        assert request["format"] == PREFIX + "catalog-manifest-page.v1"
        assert request["scope"] == SCOPE
        assert request["offset"] == len(requests) * PAGE
        requests.append(request)
        offset = request["offset"]
        packet = {
            "format": PREFIX + "inspection-response.v1",
            "scope": SCOPE,
            "result": {
                "kind": "manifest-page",
                "offset": offset,
                "bytes": base64.b64encode(raw[offset : offset + PAGE]).decode("ascii"),
            },
        }
        if mutate is not None:
            mutate(packet)
        return wire.dumps(packet)

    module = ModuleType("wit_world.imports.bindings")
    module.inspect = inspect
    monkeypatch.setitem(sys.modules, "wit_world.imports.bindings", module)
    return requests


def parse(d, raw, stream=True, **fields):
    frame = {
        "format": PREFIX
        + ("catalog-manifest-stream.v1" if stream else "catalog-manifest-parse.v1"),
        "scope": SCOPE,
    }
    frame.update(
        {"length": len(raw)}
        if stream
        else {"bytes": base64.b64encode(raw).decode("ascii")}
    )
    frame.update(fields)
    return d.describe_value(wire.dumps(frame))


def actual(d, packet):
    registry = d._current().registry
    return registry.borrow(registry.reference(wire.loads(packet)["root"]))


def test_signed_manifest_sized_feed_has_nineteen_bounded_pages(monkeypatch):
    raw = b" " * 3_637_176 + b"{}"
    requests = feed(monkeypatch, raw)
    d = dispatcher()
    packet = parse(d, raw)
    assert actual(d, packet) == {}
    assert len(requests) == 19
    root = wire.loads(packet)["root"]
    view = wire.loads(
        d.describe_value(
            wire.dumps(
                {
                    "format": PREFIX + "bootstrap-call-describe.v1",
                    "scope": SCOPE,
                    "root": root,
                }
            )
        )
    )
    assert view["origin"] == "manifest-returned"


@pytest.mark.parametrize(
    "raw",
    [
        b'{\r\n"x": 1, "x": 2, "s": "\\ud800"\r}',
        b" " * (PAGE - 2) + '"é"'.encode(),
        b" " * (PAGE - 1) + b"\r\n{}",
        b'{"x": [true, null, 1.5]}',
    ],
)
def test_stream_and_small_frame_share_original_parser(monkeypatch, raw):
    feed(monkeypatch, raw)
    small, stream = dispatcher(), dispatcher()
    assert actual(small, parse(small, raw, False)) == actual(stream, parse(stream, raw))


@pytest.mark.parametrize(
    "raw",
    [
        b"",
        b"\xef\xbb\xbf{}",
        "{}".encode("utf-16"),
        b'{\r\n"x": }',
        b'"\xff"',
        b" " * (PAGE - 1) + b'"\xc3x"',
    ],
)
def test_original_decode_and_json_errors_are_retained(monkeypatch, raw):
    feed(monkeypatch, raw)
    errors = []
    for stream in (False, True):
        d = dispatcher()
        with pytest.raises(MethodRaised) as caught:
            parse(d, raw, stream)
        error = actual(d, caught.value.details)
        errors.append(error)
    assert type(errors[0]) is type(errors[1])
    assert errors[0].args == errors[1].args
    if isinstance(errors[0], json.JSONDecodeError):
        assert (errors[0].doc, errors[0].pos) == (errors[1].doc, errors[1].pos)


@pytest.mark.parametrize(
    "fields",
    [
        {"length": -1},
        {"length": True},
        {"length": 32 * 1024 * 1024 + 1},
        {"length": "2"},
        {"scope": ["9", "2", "3", "4"]},
        {"extra": 0},
    ],
)
def test_invalid_descriptor_refuses_before_any_import(monkeypatch, fields):
    requests = feed(monkeypatch, b"{}")
    with pytest.raises(InvalidFrame):
        parse(dispatcher(), b"{}", **fields)
    assert requests == []


@pytest.mark.parametrize(
    "mutate",
    [
        lambda p: p.update(extra=1),
        lambda p: p.update(scope=["9", "2", "3", "4"]),
        lambda p: p.update(format="foreign"),
        lambda p: p["result"].update(offset=1),
        lambda p: p["result"].update(offset=False),
        lambda p: p["result"].update(kind="bytes"),
        lambda p: p["result"].update(extra=1),
        lambda p: p["result"].update(bytes="!!!!"),
        lambda p: p["result"].update(bytes="eA=="),
        lambda p: p["result"].update(bytes=""),
        lambda p: p["result"].update(bytes="eHh4"),
    ],
)
def test_malformed_page_is_never_parsed_as_original_data(monkeypatch, mutate):
    requests = feed(monkeypatch, b"{}", mutate)
    with pytest.raises(InvalidFrame):
        parse(dispatcher(), b"{}")
    assert len(requests) == 1


def test_native_import_failure_is_not_reclassified(monkeypatch):
    feed(monkeypatch, b"{}")
    module = sys.modules["wit_world.imports.bindings"]
    failure = RuntimeError("synthetic native resource trap")

    def fail(_):
        raise failure

    module.inspect = fail
    with pytest.raises(RuntimeError) as caught:
        parse(dispatcher(), b"{}")
    assert caught.value is failure


def test_second_page_offset_failure_does_not_reach_original_parser(monkeypatch):
    raw = b" " * PAGE + b"{}"
    requests = feed(monkeypatch, raw)
    original = sys.modules["wit_world.imports.bindings"].inspect

    def wrong_second(payload):
        packet = wire.loads(original(payload))
        if len(requests) == 2:
            packet["result"]["offset"] = 0
        return wire.dumps(packet)

    sys.modules["wit_world.imports.bindings"].inspect = wrong_second
    d = dispatcher()

    def forbidden(*args, **kwargs):
        raise AssertionError("incomplete manifest reached original parser")

    monkeypatch.setattr(d, "_apply_original", forbidden)
    with pytest.raises(InvalidFrame):
        parse(d, raw)
    assert len(requests) == 2
