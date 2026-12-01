"""Conversation action hooks preserve captured scope and owner revisions."""

from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from ecosystem.rumi_conversation_store_pack.runtime.manage_host import (
    CONTRACT_ID,
    FUNCTION_ID,
    OPERATION_ID,
    ConversationManageHostFactoryV4,
)
from ecosystem.rumi_conversation_store_pack.runtime.store import (
    ConversationConflict,
    ConversationStore,
)


def context(root: Path) -> Any:
    """Construct one exact action binding without runtime registration."""
    return SimpleNamespace(
        profile_id="defaults",
        user_data_root=root,
        provider_bindings=(
            SimpleNamespace(
                function=SimpleNamespace(function_id=FUNCTION_ID, implementation_digest="impl"),
                operation=SimpleNamespace(
                    contract_id=CONTRACT_ID, operation_id=OPERATION_ID, contract_version="1.0.0"
                ),
                principal_ref=SimpleNamespace(value="principal"),
                artifact=SimpleNamespace(digest="artifact"),
            ),
        ),
        domain_ids={(CONTRACT_ID, OPERATION_ID, "principal"): "domain"},
    )


def create_payload() -> dict[str, Any]:
    """Return a mutation targeting the empty store's explicit revision."""
    return {
        "profile_id": "defaults",
        "operation": "create",
        "conversation": {"id": "one", "title": "First"},
        "expected_revision": 0,
    }


def test_action_round_trip_and_stale_replay(tmp_path: Path) -> None:
    invoke = ConversationManageHostFactoryV4().capture(context(tmp_path)).contributions[0].invoke
    assert list(tmp_path.iterdir()) == []
    assert invoke(OPERATION_ID, create_payload(), None)["action"] == "created"
    store = ConversationStore("defaults", user_data_root=tmp_path)
    before = store.snapshot()
    with pytest.raises(ConversationConflict):
        invoke(OPERATION_ID, create_payload(), None)
    assert store.snapshot() == before
    result = invoke(
        OPERATION_ID,
        {
            "profile_id": "defaults",
            "operation": "update",
            "conversation_id": "one",
            "patch": {"title": "Changed"},
            "expected_conversation_revision": 1,
        },
        None,
    )
    assert result["conversation"]["title"] == "Changed"
    assert ConversationStore("other", user_data_root=tmp_path).snapshot()["conversations"] == []
    invoke(
        OPERATION_ID,
        {
            "profile_id": "defaults",
            "operation": "delete",
            "conversation_id": "one",
            "expected_conversation_revision": 2,
        },
        None,
    )
    assert store.snapshot()["conversations"] == []


@pytest.mark.parametrize(
    "patch",
    [
        {"profile_id": "other"},
        {"approved": True},
        {"root": "/tmp"},
        {"operation": "migration.apply"},
        {"expected_revision": True},
        {"expected_revision": "0"},
        {"expected_revision": -1},
        {"conversation": []},
    ],
)
def test_invalid_actions_do_not_create_state(tmp_path: Path, patch: dict[str, Any]) -> None:
    invoke = ConversationManageHostFactoryV4().capture(context(tmp_path)).contributions[0].invoke
    with pytest.raises((ValueError, PermissionError)):
        invoke(OPERATION_ID, create_payload() | patch, None)
    assert list(tmp_path.iterdir()) == []


@pytest.mark.parametrize(
    "field", ["domain_ids", "profile_id", "user_data_root", "provider_bindings"]
)
def test_capture_rejects_incomplete_scope(tmp_path: Path, field: str) -> None:
    captured = context(tmp_path)
    setattr(
        captured,
        field,
        {} if field == "domain_ids" else () if field == "provider_bindings" else None,
    )
    with pytest.raises(PermissionError):
        ConversationManageHostFactoryV4().capture(captured)
    assert list(tmp_path.iterdir()) == []


@pytest.mark.parametrize("title", [None, True, 1.0, ["会話", {"count": 2**70}]])
def test_title_update_borrows_checked_payload_before_original_store(
    tmp_path: Path, title: Any,
) -> None:
    invoke = ConversationManageHostFactoryV4().capture(context(tmp_path)).contributions[0].invoke
    payload = {
        "profile_id": "defaults", "operation": "update", "conversation_id": "one",
        "patch": {"title": title}, "expected_conversation_revision": 2**70,
    }
    calls: list[Any] = []
    result = {"action": "updated", "conversation": {}, "store_revision": 1}

    def native(value: Any) -> Any:
        calls.append(value)
        return result

    assert invoke(
        OPERATION_ID, payload, SimpleNamespace(update_conversation_title=native),
    ) is result
    assert calls == [payload]
    assert calls[0] is payload
    assert list(tmp_path.iterdir()) == []


def test_title_decline_retains_original_store_and_revision(tmp_path: Path) -> None:
    invoke = ConversationManageHostFactoryV4().capture(context(tmp_path)).contributions[0].invoke
    invoke(OPERATION_ID, create_payload(), None)
    calls: list[Any] = []

    def decline(value: Any) -> None:
        calls.append(value)
        return None

    payload = {
        "profile_id": "defaults", "operation": "update", "conversation_id": "one",
        "patch": {"title": "Changed"}, "expected_conversation_revision": 1,
    }
    result = invoke(
        OPERATION_ID, payload, SimpleNamespace(update_conversation_title=decline),
    )
    assert calls == [payload]
    assert result["conversation"]["title"] == "Changed"
    assert result["conversation"]["conversation_revision"] == 2
    assert ConversationStore("defaults", user_data_root=tmp_path).snapshot()["revision"] == 2


def test_native_title_failure_never_calls_original_store(tmp_path: Path) -> None:
    invoke = ConversationManageHostFactoryV4().capture(context(tmp_path)).contributions[0].invoke

    def failed(_value: Any) -> None:
        raise RuntimeError("synthetic unconfirmed publication")

    payload = {
        "profile_id": "defaults", "operation": "update", "conversation_id": "one",
        "patch": {"title": "Changed"}, "expected_conversation_revision": 1,
    }
    with pytest.raises(RuntimeError, match="unconfirmed"):
        invoke(OPERATION_ID, payload, SimpleNamespace(update_conversation_title=failed))
    assert list(tmp_path.iterdir()) == []


def test_other_patches_and_invalid_revisions_keep_original_validation(tmp_path: Path) -> None:
    invoke = ConversationManageHostFactoryV4().capture(context(tmp_path)).contributions[0].invoke
    invoke(OPERATION_ID, create_payload(), None)
    invocation = SimpleNamespace(
        update_conversation_title=lambda _: pytest.fail("not a native title-only update"),
    )
    payload = {
        "profile_id": "defaults", "operation": "update", "conversation_id": "one",
        "patch": {"title": "Changed", "is_starred": True},
        "expected_conversation_revision": 1,
    }
    assert invoke(OPERATION_ID, payload, invocation)["conversation"]["is_starred"] is True
    with pytest.raises(ValueError):
        invoke(OPERATION_ID, payload | {"expected_conversation_revision": True}, invocation)
