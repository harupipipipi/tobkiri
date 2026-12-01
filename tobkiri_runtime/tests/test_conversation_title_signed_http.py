"""Run the original signed title route with the compiled Wasm proposal."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import time
from typing import Any
import uuid

import pytest

from core_runtime import native_provider_prepare_ipc as ipc
from core_runtime.conversation_store_lock import conversation_store_lock
from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore


@pytest.mark.parametrize(
    "outcome", ["saved", "lost-reply", "reported-before-write", "reported-after-write"],
)
def test_signed_title_mutation_preserves_original_ownership_and_journal(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, outcome: str,
) -> None:
    """Exercise the original HTTP and Broker owners with a test Launcher adapter."""
    supplied = os.environ.get("TOBKIRI_TEST_CONVERSATION_TITLE_COMPONENT")
    if not supplied:
        pytest.skip("compiled Conversation title proposal was not explicitly supplied")

    from wasmtime import Config, Engine
    from wasmtime.component import Component

    from tests.test_production_frontend_contract_http import (
        _authenticate,
        _captured_production_server,
        _contract,
        _publish_native_runtime_fixture,
        _request,
    )
    from tools.quality.python_saved_conversation_compat import (
        replay_title_update_wasm as replay,
    )

    settings = Config()
    settings.consume_fuel = True
    engine = Engine(settings)
    component = Component.from_file(engine, Path(supplied).resolve(strict=True))
    limits = json.loads((replay.PACK / "pack.draft.json").read_text())["permissions"]["wasm"]
    directory = tmp_path / "user-data"
    owner = ConversationStore("defaults", user_data_root=directory)
    other = ConversationStore("other", user_data_root=directory)
    identifier = "signed-title-fixture"
    calls: list[str] = []

    def publish(borrow: ipc.NativeConversationTitleRequest) -> dict[str, Any]:
        borrow.assert_current()
        assert borrow.context.profile_id == "defaults"
        assert set(borrow.request) == {
            "conversation_id", "expected_conversation_revision", "patch",
        }
        assert set(borrow.request["patch"]) == {"title"}
        calls.append(borrow.request["conversation_id"])
        request = json.dumps(dict(borrow.request), ensure_ascii=True, allow_nan=False)
        with conversation_store_lock(owner.lock_root):
            result, observations = replay._invoke(
                engine, component, limits, owner.path.read_text(encoding="utf-8"),
                request, int(time.time() * 1000),
            )
            if not isinstance(result, str):
                assert observations == 0
                source_code = {
                    "conversation-title-revision-stale": "conversation-title-source-conflict",
                    "conversation-title-target-missing": "conversation-title-source-not-found",
                }[result[1]]
                raise ipc.NativeConversationTitleFailure(source_code)
            assert observations == 1
            proposal = json.loads(result)
            borrow.assert_current()
            borrow.mark_publication_possible()
            borrow.assert_current()
            if outcome == "reported-before-write":
                raise ipc.NativeConversationTitleReplacementReported()
            owner._write(json.loads(proposal["next_document"]))
            assert owner.path.read_bytes() == proposal["next_document"].encode()
        borrow.assert_current()
        if outcome == "reported-after-write":
            raise ipc.NativeConversationTitleReplacementReported()
        if outcome == "lost-reply":
            raise ipc.NativeConversationTitleUnconfirmed("test owner reply was lost")
        return json.loads(proposal["owner_result"])

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_conversation_title_writer", lambda: publish)

    def reject_original(*_args: Any, **_kwargs: Any) -> None:
        pytest.fail("selected signed title update reached the original Python writer")

    monkeypatch.setattr(ConversationStore, "update", reject_original)
    with contextmanager(_captured_production_server)(tmp_path, monkeypatch) as captured:
        server, _session, _authority = captured
        owner.create({"id": identifier, "title": "Before"}, expected_revision=0)
        other.create({"id": identifier, "title": "Separate Profile"}, expected_revision=0)
        other_before = other.path.read_bytes()
        cookie, csrf, origin = _authenticate(server)
        path = _contract("PUT", "/api/chat/conversation")
        request_id = str(uuid.uuid4())
        body = {
            "conversation_id": identifier,
            "expected_conversation_revision": 1,
            "updates": {"title": "引き継いだ会話 🌱"},
        }

        def put(identity: str, fields: dict[str, object]) -> tuple[int, dict]:
            status, response, _headers = _request(
                server, "PUT", path, body=fields,
                headers={"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                         "X-Tobkiri-Request-ID": identity},
            )
            return status, response

        status, response = put(request_id, body)
        if outcome == "lost-reply":
            assert status == 409 and response["data"]["state"] == "indeterminate", response
            assert response["data"]["retryable"] is False
            repeated_status, repeated = put(request_id, body)
            assert repeated_status == 409 and repeated["data"]["state"] == "indeterminate"
        elif outcome == "saved":
            assert status == 200, response
            assert response["data"]["title"] == body["updates"]["title"]
            assert response["data"]["conversation_revision"] == 2
            assert put(request_id, body) == (status, response)
            assert put(str(uuid.uuid4()), body)[0] == 503
            missing = {**body, "conversation_id": "missing-title-fixture"}
            assert put(str(uuid.uuid4()), missing)[0] == 400
        else:
            assert status == 503, response
            assert put(request_id, body) == (status, response)
        replaced = outcome != "reported-before-write"
        assert owner.snapshot()["revision"] == (2 if replaced else 1)
        assert owner.get(identifier)["title"] == (body["updates"]["title"] if replaced else "Before")
        assert other.path.read_bytes() == other_before

    expected_calls = [identifier, identifier, "missing-title-fixture"] if outcome == "saved" else [identifier]
    assert calls == expected_calls
