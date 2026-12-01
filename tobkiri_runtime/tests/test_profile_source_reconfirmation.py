"""Source additions use the same exact-confirmation activation transaction."""

from copy import deepcopy
from pathlib import Path
from typing import Any, Mapping

import pytest

from core_runtime.api.setup_handlers import SetupHandlersMixin
from core_runtime.authority.v4 import AuthorityStore
from core_runtime.bootstrap import profile_capture
from core_runtime.bootstrap.profile_registry import register_bootstrap_definition
from core_runtime.bootstrap.profile_source_update import (
    interrupted_source_update_predecessor,
    profile_binding_renewal_required,
)
from core_runtime.profile_definition_store_v4 import (
    ProfileDefinitionStore, ProfileDefinitionStoreConflict,
)
from core_runtime.profile_runtime_port import require_profile_runtime
from ecosystem.defaultspack.defaultspack.runtime_composition import (
    defaultspack_runtime_capture_inputs,
)
from ecosystem.defaultspack.domain.runtime_v4 import ActivationStore, ProfileResolutionDenied
from tests.test_profile_architecture_review_c import _packaged_catalog_revision, _resolve
from tobkiri_protocol.canonical import canonical_digest


def test_binding_renewal_requires_a_changed_sealed_pack_digest() -> None:
    """Unchanged selection may renew only a superseded operation artifact."""

    from types import SimpleNamespace

    previous = "sha256:" + "1" * 64
    current = "sha256:" + "2" * 64
    plan = {
        "bindings": [
            {
                "pack_id": "selected-pack",
                "artifact_digest": previous,
            }
        ]
    }

    assert profile_binding_renewal_required(
        plan,
        SimpleNamespace(
            packs={"selected-pack": {"pack": {"artifact_digest": current}}}
        ),
    )
    assert not profile_binding_renewal_required(
        plan,
        SimpleNamespace(
            packs={"selected-pack": {"pack": {"artifact_digest": previous}}}
        ),
    )
    with pytest.raises(
        ProfileDefinitionStoreConflict,
        match="cannot verify the selected Pack",
    ):
        profile_binding_renewal_required(plan, SimpleNamespace(packs={}))


@pytest.mark.parametrize(
    ("resealed", "scope_changed", "reviewable"),
    [
        (False, False, False),
        (True, False, True),
        (False, True, True),
    ],
)
def test_explicit_successor_review_requires_an_actual_verified_change(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    resealed: bool,
    scope_changed: bool,
    reviewable: bool,
) -> None:
    """Explicit review accepts a sealed successor while rejecting a no-op."""

    from types import SimpleNamespace

    from core_runtime.bootstrap import profile_registry

    edge = {
        "caller_function_id": "caller",
        "target_provider_id": "provider",
        "contract_id": "contract",
        "operation_id": "operation",
        "requested_scope_template": {
            "scope": "selected",
            "semantics_digest": "sha256:" + "8" * 64,
        },
    }
    profile = {
        "profile_id": "defaults",
        "base": {"pack_id": "base"},
        "shell": {"pack_id": "shell"},
        "packs": [{"pack_id": "selected-pack"}],
        "requested_edges": [edge],
    }
    source_profile = deepcopy(profile)
    if scope_changed:
        source_profile["requested_edges"][0]["requested_scope_template"][
            "semantics_digest"
        ] = "sha256:" + "9" * 64
    previous_digest = "sha256:" + "1" * 64
    current_digest = ("sha256:" + "2" * 64) if resealed else previous_digest
    plan = {
        "profile_definition_digest": canonical_digest(profile),
        "profile_revision": "sha256:" + "3" * 64,
        "plan_digest": "sha256:" + "4" * 64,
        "bindings": [
            {
                "pack_id": "selected-pack",
                "artifact_digest": previous_digest,
            }
        ],
    }
    active = SimpleNamespace(
        resolved=SimpleNamespace(
            profile=deepcopy(profile),
            plan=plan,
            lock={"lock_digest": "sha256:" + "5" * 64},
        ),
        activation={"activation_id": "activation:verified-predecessor"},
    )
    pointer = SimpleNamespace(
        profile_id="defaults",
        profile_revision=plan["profile_revision"],
        plan_digest=plan["plan_digest"],
        lock_digest=active.resolved.lock["lock_digest"],
        activation_id=active.activation["activation_id"],
    )
    catalog = SimpleNamespace(
        profiles={"defaults": source_profile},
        packs={
            pack_id: {
                "pack": {"artifact_digest": digest},
                "requirements": {"pack_dependencies": []},
            }
            for pack_id, digest in {
                "base": "sha256:" + "6" * 64,
                "shell": "sha256:" + "7" * 64,
                "selected-pack": current_digest,
            }.items()
        },
    )

    class FakeDefinitions:
        def __init__(self, _root: Path) -> None:
            pass

        def get_profile(self, _profile_id: str) -> SimpleNamespace:
            return SimpleNamespace(profile=deepcopy(profile))

        def snapshot(self) -> dict[str, object]:
            return {"profiles": []}

    class FakeRuntime:
        @staticmethod
        def activation_store(**_kwargs: object) -> SimpleNamespace:
            return SimpleNamespace(load_active_snapshot=lambda: active)

        @staticmethod
        def catalog_with_profiles(
            selected_catalog: SimpleNamespace,
            profiles: dict[str, object],
        ) -> SimpleNamespace:
            return SimpleNamespace(
                profiles=profiles,
                packs=selected_catalog.packs,
            )

        @staticmethod
        def denied(message: str) -> ProfileResolutionDenied:
            return ProfileResolutionDenied(message)

        @staticmethod
        def is_reconfirmation_required(_error: BaseException) -> bool:
            return False

    (tmp_path / "profiles").mkdir()
    (tmp_path / "profiles" / "active.json").write_text("{}", encoding="utf-8")
    monkeypatch.setattr(profile_registry, "ProfileDefinitionStore", FakeDefinitions)
    monkeypatch.setattr(
        profile_registry,
        "ActiveProfileStore",
        lambda _root: SimpleNamespace(load=lambda **_kwargs: pointer),
    )

    if reviewable:
        reviewed, additional = profile_registry.bootstrap_review_catalog(
            runtime=FakeRuntime(),
            catalog=catalog,
            user_data=tmp_path,
            profile_id="defaults",
            include_source_additions=True,
        )
        expected = source_profile if scope_changed else profile
        assert reviewed.profiles["defaults"] == expected
        assert additional == ()
    else:
        with pytest.raises(ProfileResolutionDenied, match="requires reconfirmation"):
            profile_registry.bootstrap_review_catalog(
                runtime=FakeRuntime(),
                catalog=catalog,
                user_data=tmp_path,
                profile_id="defaults",
                include_source_additions=True,
            )


@pytest.mark.parametrize("unpinned_scope", [False, True])
@pytest.mark.parametrize("same_catalog", [False, True])
@pytest.mark.parametrize("interrupted", [False, True])
def test_source_additions_require_their_own_confirmation_and_survive_restart(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, unpinned_scope: bool,
    same_catalog: bool, interrupted: bool,
) -> None:
    predecessor_catalog = _packaged_catalog_revision(tmp_path / "predecessor", b"before")
    successor_catalog = (
        predecessor_catalog if same_catalog
        else _packaged_catalog_revision(tmp_path / "successor", b"after")
    )
    runtime = require_profile_runtime()
    previous_definition = deepcopy(predecessor_catalog.profiles["defaults"])
    previous_definition["display_name"] = "My retained Defaults"
    if unpinned_scope:
        for edge in previous_definition["requested_edges"]:
            edge["requested_scope_template"].pop("semantics_digest", None)
    added_packs = {
        "tobkiri_ui_settings_pack", "rumi_conversation_store_pack",
        "rumi_turn_runtime_pack",
        # Its required conversation-write dependency did not exist in the
        # predecessor either; introduce the dependent Pack in the same review.
        "tobkiri_conversation_orchestration_pack",
    }
    # The predecessor must be a valid selection: a retained consumer cannot
    # require a contract whose only provider is one of the source additions.
    # Derive removal from the public manifest, retaining all resolver checks.
    selected_ids = {
        row["pack_id"] for row in previous_definition["packs"]
        if row.get("selected", True)
    } | {
        previous_definition["base"]["pack_id"],
        previous_definition["shell"]["pack_id"],
    }
    while True:
        retained = selected_ids - added_packs
        contracts = {
            contract["contract_id"]
            for pack_id in retained
            for contract in predecessor_catalog.packs[pack_id]["contracts"]
        }
        dependents = {
            pack_id for pack_id in retained
            if any(
                required not in retained
                for required in predecessor_catalog.packs[pack_id]["requirements"][
                    "pack_dependencies"
                ]
            ) or any(
                not dependency.get("optional", False)
                and dependency["contract_id"] not in contracts
                for dependency in predecessor_catalog.packs[pack_id]["requirements"][
                    "contract_dependencies"
                ]
            )
        }
        if not dependents:
            break
        added_packs.update(dependents)
    assert previous_definition["base"]["pack_id"] not in added_packs
    assert previous_definition["shell"]["pack_id"] not in added_packs
    previous_definition["packs"] = [
        row for row in previous_definition["packs"] if row["pack_id"] not in added_packs
    ]
    retained_pack = next(
        row for row in previous_definition["packs"] if row["role"] == "provider"
    )
    retained_pack_id = retained_pack["pack_id"]
    retained_pin = predecessor_catalog.packs[retained_pack_id]["pack"][
        "artifact_digest"
    ]
    assert (
        successor_catalog.packs[retained_pack_id]["pack"]["artifact_digest"]
        == retained_pin
    )
    assert next(
        row for row in successor_catalog.profiles["defaults"]["packs"]
        if row["pack_id"] == retained_pack_id
    )["artifact_digest"] is None
    retained_pack["artifact_digest"] = retained_pin
    added_operations = {
        "command.catalog.read",
        "rumi_model_registry_pack.model-profile-resource",
        "tobkiri_ui_settings_pack.catalog-read",
        "tobkiri_ui_settings_pack.settings-read",
        "rumi_conversation_store_pack.conversation-resource",
        "tobkiri_ui_settings_pack.preferences-write",
        "rumi_conversation_store_pack.conversation-manage",
        "rumi_model_registry_pack.model-profile-manage",
    }
    added_functions = {
        function["id"]
        for pack_id in added_packs
        for function in predecessor_catalog.packs[pack_id]["functions"]
    }
    previous_definition["requested_edges"] = [
        edge
        for edge in previous_definition["requested_edges"]
        if edge["operation_id"] not in added_operations
        and edge["caller_function_id"] not in added_functions
        and edge["target_provider_id"] not in added_functions
    ]
    predecessor_catalog = runtime.catalog_with_profiles(
        predecessor_catalog, {**predecessor_catalog.profiles, "defaults": previous_definition}
    )
    user_data = tmp_path / "user-data"
    workspace = user_data / "workspaces" / "defaults"
    workspace.mkdir(parents=True)
    with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
        store = ActivationStore(
            workspace / "activation",
            workspace,
            profile_id="defaults",
            authority=authority,
            catalog=predecessor_catalog,
        )
        store.activate(
            _resolve(predecessor_catalog),
            activation_id="activation:source-update-before",
            created_at="2026-09-08T00:00:00Z",
        )
        previous = store.load_active_snapshot()
    register_bootstrap_definition(user_data, previous_definition)
    profile_capture._publish_host_active_pointer(
        previous, user_data=user_data, replace_existing=False
    )
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    # Seed a legitimately approved optional Pack on the verified predecessor.
    # Source additions must carry it only after checking its current receipt.
    from core_runtime.pack_control_v4 import (
        PACK_CONTROL_CONTRACT,
        capture_pack_control_session,
    )
    from ecosystem.defaultspack.domain.runtime_surface_v4 import (
        create_runtime_surface_services,
    )

    optional_pack_id = "rumi_model_evals_pack"
    monkeypatch.setattr(
        profile_capture, "_bundle_root", lambda _base=None: predecessor_catalog.root
    )
    pack_control = capture_pack_control_session(
        bundle_root=predecessor_catalog.root,
        runtime_surface_factory=create_runtime_surface_services,
    )

    def invoke_pack_control(
        operation: str, payload: dict[str, str] | None = None,
    ) -> Mapping[str, Any]:
        return pack_control.invoke(
            PACK_CONTROL_CONTRACT,
            operation,
            {**(payload or {}), "_session_id": "source-additions-test"},
        )

    assert invoke_pack_control(
        "pack.install", {"pack_id": optional_pack_id}
    )["installed"]
    approval_candidate = invoke_pack_control(
        "approval.candidate", {"pack_id": optional_pack_id}
    )
    assert invoke_pack_control(
        "approval.approve",
        {
            "pack_id": optional_pack_id,
            "candidate_id": approval_candidate["candidate_id"],
        },
    )["approved"]
    assert invoke_pack_control(
        "pack.enable", {"pack_id": optional_pack_id}
    )["enabled"]
    previous = profile_capture.capture_active_profile()
    previous_activation_id = previous.activation["activation_id"]
    assert optional_pack_id in {
        row["pack_id"] for row in previous.resolved.profile["packs"]
    }
    approval_path = (
        user_data / "pack_control" / "approvals" / "defaults"
        / f"{optional_pack_id}.json"
    )
    assert approval_path.is_file()

    monkeypatch.setattr(
        profile_capture, "_bundle_root", lambda _base=None: successor_catalog.root
    )
    before = ProfileDefinitionStore(user_data).snapshot()
    pointer_path = workspace / "activation" / "active.json"
    pointer_before = pointer_path.read_bytes()

    import core_runtime.pack_control_v4 as pack_control_module

    verified_candidates: list[set[str]] = []
    verification_pointer_snapshots: list[bytes] = []
    original_verify = pack_control_module.verify_reconfirmed_pack_approvals

    def record_verified_candidate(resolved: Any, catalog: Any) -> None:
        original_verify(resolved, catalog)
        verified_candidates.append(
            {row["pack_id"] for row in resolved.profile["packs"]}
        )
        verification_pointer_snapshots.append(pointer_path.read_bytes())

    monkeypatch.setattr(
        pack_control_module,
        "verify_reconfirmed_pack_approvals",
        record_verified_candidate,
    )

    unchanged, old_confirmation = profile_capture.prepare_bootstrap_profile_review()
    proposed, confirmation = profile_capture.prepare_bootstrap_profile_review(
        include_source_additions=True
    )
    assert verified_candidates
    assert optional_pack_id in verified_candidates[-1]
    retained, _ = profile_capture._bootstrap_review_candidate()
    assert not added_packs & {
        row["pack_id"] for row in retained.profiles["defaults"]["packs"]
    }
    assert {row["pack_id"] for row in unchanged.profiles["defaults"]["packs"]} == {
        row["pack_id"] for row in previous.resolved.profile["packs"]
    }
    assert added_packs <= {row["pack_id"] for row in proposed.profiles["defaults"]["packs"]}
    assert proposed.profiles["defaults"]["display_name"] == "My retained Defaults"
    assert next(
        row for row in proposed.profiles["defaults"]["packs"]
        if row["pack_id"] == retained_pack_id
    )["artifact_digest"] == retained_pin
    if unpinned_scope and not same_catalog:
        assert all(
            "semantics_digest" in edge["requested_scope_template"]
            for edge in unchanged.profiles["defaults"]["requested_edges"]
        )
    assert confirmation != old_confirmation
    handler = SetupHandlersMixin()
    handler.path = "/api/setup/packs?include_source_additions=true"
    checks_before_listing = len(verified_candidates)
    listing = handler._setup_list_packs()
    assert listing["state"] == "review_required"
    assert len(verified_candidates) > checks_before_listing
    assert optional_pack_id in verified_candidates[-1]
    review = listing["recommended_default_profile"]
    assert review["confirmation"] == confirmation
    assert added_packs <= set(review["pack_ids"])
    assert optional_pack_id in set(review["pack_ids"])
    assert ProfileDefinitionStore(user_data).snapshot() == before
    assert pointer_path.read_bytes() == pointer_before
    with pytest.raises(ProfileResolutionDenied, match="explicit confirmation"):
        profile_capture.capture_bootstrap_profile(include_source_additions=True)
    with pytest.raises(ProfileResolutionDenied, match="stale or tampered"):
        profile_capture.capture_bootstrap_profile(
            include_source_additions=True, confirmation=old_confirmation
        )
    assert ProfileDefinitionStore(user_data).snapshot() == before
    assert pointer_path.read_bytes() == pointer_before

    if interrupted:
        method = "activate" if same_catalog else "reconcile_active"

        def fail_before_activation(*args, **kwargs):
            raise OSError("activation commit interrupted")

        with monkeypatch.context() as failure:
            failure.setattr(ActivationStore, method, fail_before_activation)
            with pytest.raises(OSError, match="commit interrupted"):
                profile_capture.capture_bootstrap_profile(
                    include_source_additions=True, confirmation=confirmation,
                )
        assert pointer_path.read_bytes() == pointer_before
        registered_after_failure = ProfileDefinitionStore(user_data).snapshot()
        assert registered_after_failure != before
        _, confirmation = profile_capture.prepare_bootstrap_profile_review(
            include_source_additions=True,
        )
        assert ProfileDefinitionStore(user_data).snapshot() == registered_after_failure
        assert pointer_path.read_bytes() == pointer_before
        with pytest.raises(ProfileResolutionDenied, match="explicit confirmation"):
            profile_capture.capture_bootstrap_profile(include_source_additions=True)

    checks_before_activation = len(verified_candidates)
    active = profile_capture.capture_bootstrap_profile(
        include_source_additions=True, confirmation=confirmation
    )
    assert added_packs <= {row["pack_id"] for row in active.resolved.profile["packs"]}
    assert len(verified_candidates) > checks_before_activation
    assert optional_pack_id in verified_candidates[-1]
    assert verification_pointer_snapshots[-1] == pointer_before
    assert active.activation["activation_id"] != previous_activation_id
    assert pointer_path.read_bytes() != pointer_before
    assert ProfileDefinitionStore(user_data).snapshot() != before
    assert approval_path.is_file()
    monkeypatch.setattr(
        pack_control_module,
        "verify_reconfirmed_pack_approvals",
        original_verify,
    )
    # The update must restore the signed application's actual HTTP contract
    # coverage, not merely add rows to the selected-Pack inventory.
    inputs = defaultspack_runtime_capture_inputs(
        active, bundle_root=successor_catalog.root,
    )
    assert any(
        binding.path == "/api/chat/turn" and binding.method == "POST"
        for binding in inputs.contract_bindings
    )
    assert profile_capture.capture_bootstrap_profile() == active
    with pytest.raises(ProfileResolutionDenied, match="requires reconfirmation"):
        profile_capture.capture_bootstrap_profile(
            include_source_additions=True, confirmation=confirmation
        )
    assert (
        ProfileDefinitionStore(user_data).get_profile("defaults").display_name
        == "My retained Defaults"
    )
    registered_profile = ProfileDefinitionStore(user_data).get_profile("defaults")
    assert next(
        row for row in registered_profile.profile["packs"]
        if row["pack_id"] == retained_pack_id
    )["artifact_digest"] == retained_pin


@pytest.mark.parametrize("change", [
    "unrelated_edit", "wrong_parent", "tampered_predecessor", "stale_current",
    "tombstone", "wrong_profile",
])
def test_interrupted_update_recovery_rejects_unrelated_registry_changes(change: str) -> None:
    """Historical ancestry alone cannot authorize an arbitrary registered edit."""
    previous = {
        "profile_id": "defaults", "base": {"pack_id": "base"},
        "shell": {"pack_id": "shell"}, "packs": [{"pack_id": "old"}],
        "requested_edges": [],
    }
    source = deepcopy(previous)
    source["packs"].append({"pack_id": "new"})
    registered = deepcopy(source)
    if change == "unrelated_edit":
        registered["display_name"] = "Unrelated edit"
    prior_digest = canonical_digest(previous)
    current_digest = canonical_digest(registered)
    entry = {
        "profile_id": "defaults", "tombstone": False,
        "current_revision": current_digest,
        "revisions": [
            {"profile_revision": prior_digest, "profile": previous},
            {"profile_revision": current_digest, "profile": registered,
             "parent_revision": prior_digest},
        ],
    }
    if change == "wrong_parent":
        entry["revisions"][1]["parent_revision"] = "different"
    elif change == "tampered_predecessor":
        entry["revisions"][0]["profile"]["display_name"] = "Changed history"
    elif change == "stale_current":
        entry["current_revision"] = "different"
    elif change == "tombstone":
        entry["tombstone"] = True
    elif change == "wrong_profile":
        entry["profile_id"] = "another-profile"
    with pytest.raises(ProfileDefinitionStoreConflict, match="verified interrupted"):
        interrupted_source_update_predecessor(
            {"profiles": [entry]}, registered, prior_digest, source,
            successor_required=False,
        )


def test_source_update_cannot_create_an_unconfirmed_initial_profile(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    user_data = tmp_path / "absent-user-data"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    with pytest.raises(ProfileResolutionDenied, match="requires an active Profile"):
        profile_capture.capture_bootstrap_profile(
            include_source_additions=True, confirmation={}
        )
    assert not user_data.exists()
