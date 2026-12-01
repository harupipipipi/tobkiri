"""Finite, restart-safe capture of Host-owned Profile v4 activations."""

from __future__ import annotations

import hashlib
import json
import os
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from tobkiri_protocol.canonical import canonical_digest, strict_loads
from tobkiri_protocol.ids import validate_canonical_id
from tobkiri_protocol.secure_persistence import (
    SecureDirectory,
    SecurePersistenceError,
)

from ..active_profile_store_v4 import (
    ActiveProfilePointer,
    ActiveProfileStore,
    ActiveProfileStoreError,
)
from ..authority.v4 import AuthorityStore
from ..authority.v4_models import authority_digest
from ..env_compat import read_migrated_env
from ..hmac_key_manager import SigningKeyError
from ..profile_definition_store_v4 import (
    ProfileDefinitionStore,
    ProfileDefinitionStoreConflict,
)
from ..profile_runtime_port import require_profile_runtime
from .profile_publication import (
    ProfilePublicationJournal,
    candidate_matches,
    published_candidate,
)
from .profile_predecessor import inactive_bootstrap_predecessor
from .profile_pack_pin_recovery import (
    pack_pin_predecessor_binding,
    verified_pack_pin_successor_predecessor,
)
from .profile_registry import (
    bootstrap_review_catalog,
    require_bootstrap_pack_pin_predecessor_current,
    recover_bootstrap_definition,
    register_bootstrap_definition,
    verify_registered_bootstrap_successor,
)


class ProfileResolutionDenied(Exception):
    """Construct the configured application's canonical Profile denial.

    The concrete exception remains application-owned; this proxy exists only
    so the Host can raise a fail-closed denial without importing that class.
    """

    def __new__(cls, message: str):
        return require_profile_runtime().denied(message)


_ProfilePointerSignature = tuple[int, int, int, int]
_ProfileCaptureCacheEntry = tuple[Any, _ProfilePointerSignature]
_PROFILE_CAPTURE_SCOPE: ContextVar[dict[Path, _ProfileCaptureCacheEntry] | None] = ContextVar(
    "tobkiri_profile_capture_scope", default=None
)
_RUNTIME_USER_DATA_SCOPE: ContextVar[Path | None] = ContextVar(
    "tobkiri_runtime_user_data_scope", default=None
)


@contextmanager
def runtime_user_data_scope(root: Path) -> Iterator[None]:
    """Bind legacy Host state readers to one explicitly captured root."""
    token = _RUNTIME_USER_DATA_SCOPE.set(root.resolve())
    try:
        yield
    finally:
        _RUNTIME_USER_DATA_SCOPE.reset(token)


@contextmanager
def profile_capture_scope(*, fresh: bool = False) -> Iterator[None]:
    """Bound repeated capture reads to one explicit operation scope.

    The scope is intentionally opt-in and context-local.  It never becomes a
    process-wide cache: callers open a new scope for each operation, and
    mutation code invalidates it before recapturing state. A freshly resumed
    prepared effect must use ``fresh=True`` so it cannot inherit a snapshot
    captured before approval or from its caller operation.
    """

    existing = _PROFILE_CAPTURE_SCOPE.get()
    if existing is not None and not fresh:
        yield
        return
    token = _PROFILE_CAPTURE_SCOPE.set({})
    try:
        yield
    finally:
        _PROFILE_CAPTURE_SCOPE.reset(token)


def invalidate_profile_capture_scope() -> None:
    """Discard the current operation's cached activation snapshot."""

    cache = _PROFILE_CAPTURE_SCOPE.get()
    if cache is not None:
        cache.clear()


def _activation_pointer_signature(path: Path) -> _ProfilePointerSignature | None:
    """Return a cheap identity/version marker for the canonical active pointer."""

    try:
        stat_result = path.lstat()
    except OSError:
        return None
    if not path.is_file() or path.is_symlink():
        return None
    return (
        int(stat_result.st_dev),
        int(stat_result.st_ino),
        int(stat_result.st_size),
        int(stat_result.st_mtime_ns),
    )


def cache_active_profile(
    active: Any,
    *,
    user_data: Path | None = None,
) -> None:
    """Seed the current operation scope after an atomic Profile activation."""

    cache = _PROFILE_CAPTURE_SCOPE.get()
    if cache is None:
        return
    root = user_data or runtime_user_data_root()
    pointer_path = ActiveProfileStore(root).path
    signature = _activation_pointer_signature(pointer_path)
    if signature is not None:
        cache[pointer_path] = (active, signature)


def runtime_user_data_root(base_dir: Path | None = None) -> Path:
    """Return the configured Host state root without an authority fallback."""
    captured = _RUNTIME_USER_DATA_SCOPE.get()
    if captured is not None:
        return captured
    configured = read_migrated_env("TOBKIRI_USER_DATA", "RUMI_USER_DATA")
    if configured:
        return Path(configured).resolve()
    runtime_root = base_dir or Path(__file__).resolve().parents[2]
    return (runtime_root / "user_data").resolve()


def _development_bundle_root(runtime_root: Path) -> Path | None:
    """Return the verified generated bundle only for an explicit source launch."""

    if os.environ.get("RUMI_ENVIRONMENT") != "development":
        return None
    configured_app = os.environ.get("RUMI_APP_DIR")
    try:
        configured_root = Path(configured_app).resolve(strict=True) if configured_app else None
    except OSError:
        return None
    bundled_development_root = runtime_root / "bundled" / "dev-defaults"
    bundled_development_bundle = bundled_development_root / "v4"
    bundled_development_artifacts = bundled_development_root / "platform-artifacts"
    if (
        configured_root == runtime_root.resolve()
        and bundled_development_bundle.is_dir()
        and not bundled_development_bundle.is_symlink()
        and bundled_development_artifacts.is_dir()
        and not bundled_development_artifacts.is_symlink()
    ):
        return bundled_development_bundle
    development_root = (
        runtime_root.parent / "tobkiri_launcher" / "src-tauri" / "target" / "dev-defaults"
    )
    development_bundle = development_root / "v4"
    development_artifacts = development_root / "platform-artifacts"
    if (
        configured_root == runtime_root.resolve()
        and development_bundle.is_dir()
        and not development_bundle.is_symlink()
        and development_artifacts.is_dir()
        and not development_artifacts.is_symlink()
    ):
        return development_bundle
    return None


def _user_data_root(base_dir: Path | None = None) -> Path:
    """Normalize optional roots without breaking zero-argument adapters."""

    if base_dir is None:
        return runtime_user_data_root()
    return runtime_user_data_root(base_dir)


def _bootstrap_profile_id() -> str:
    """Return the Pack-owned bootstrap identity after Host path validation."""

    value = require_profile_runtime().bootstrap_profile_id()
    try:
        return validate_canonical_id(value, field="bootstrap_profile_id")
    except Exception as error:
        raise ProfileResolutionDenied(
            "application bootstrap Profile identity is not canonical"
        ) from error


def _bundle_root(base_dir: Path | None = None) -> Path:
    """Return the application-composed sealed Profile bundle location.

    A source-development launch may use the exact generated development
    bundle after its runtime and artifact roots have been checked.  All other
    launches use the application-composed packaged root and verify its Host
    resource binding.  Tests that need a packaged fixture replace this
    dependency in their own process.
    """

    del base_dir
    runtime = require_profile_runtime()
    runtime_root = runtime.host_resource_root()
    development_bundle = _development_bundle_root(runtime_root)
    if development_bundle is not None:
        return development_bundle
    bundle_root = runtime.bundled_profile_root()
    _verify_installed_bundle_binding(runtime_root, bundle_root)
    return bundle_root


def host_profile_catalog(
    base_dir: Path | None = None,
    *,
    bundle_root: Path | None = None,
    user_data_root: Path | None = None,
) -> Any:
    """Return artifacts plus Host-owned Profile definitions.

    ``user_data_root`` is reserved for callers that already bound the Host
    state to a canonical Authority path.  It takes precedence over the
    ambient environment so a recapture cannot mix an Authority store from one
    Host with Profile definitions from another.
    """

    runtime = require_profile_runtime()
    bundled = runtime.load_catalog(_bundle_root(base_dir) if bundle_root is None else bundle_root)
    user_data = (
        Path(user_data_root).resolve() if user_data_root is not None else _user_data_root(base_dir)
    )
    definitions = ProfileDefinitionStore(user_data)
    legacy_collection = user_data / "settings" / "startup_profiles.json"
    if not definitions.list_profiles(include_tombstones=True) and legacy_collection.is_file():
        definitions.import_legacy_collection(
            legacy_collection,
            migration_catalog=bundled,
        )
    definitions.migrate_legacy_successors(bundled)
    definitions.repair_legacy_display_names()
    definitions.migrate_retired_pack_projections()
    # Defaults is an install/bootstrap template, not a prerequisite Profile.
    # Once any live definition exists, preserve that collection exactly and
    # never inject a special execution identity into it.
    if definitions.bootstrap_state().get("state") == "empty":
        try:
            definitions.bootstrap_defaults(bundled.profiles[_bootstrap_profile_id()])
        except KeyError as error:
            raise ProfileResolutionDenied(
                "application bootstrap Profile is unavailable from its catalog"
            ) from error
        except ProfileDefinitionStoreConflict:
            if definitions.bootstrap_state().get("state") == "empty":
                raise
    profiles = {
        item.profile_id: dict(item.profile)
        for item in definitions.list_profiles()
        if _is_resolvable_profile_definition(item.profile)
    }
    # Admission supplies inventory, not selection or invocation authority.
    # Named Profiles must resolve the same verified external artifacts as the
    # bootstrap ceremony; never infer artifacts from arbitrary draft references.
    from ..external_pack_catalog_v4 import load_admitted_pack_catalog
    from ..pack_control_v4 import catalog_with_admitted_pack_closure

    with runtime_user_data_scope(user_data):
        admitted_ids = sorted(
            pack_id for pack_id, record in load_admitted_pack_catalog().items()
            if record.get("authority") == "host-signed-external-normal-v4"
        )
        if admitted_ids:
            bundled, _ = catalog_with_admitted_pack_closure(bundled, admitted_ids)
    return runtime.catalog_with_profiles(bundled, profiles)


def baseline_origin_for_verified_active_profile(active: Any, *, user_data_root: Path) -> Any | None:
    """Capture an origin for existing public baselines at the Host boundary.

    Presence never authenticates bytes or publishes a cache. The ordinary
    active capture still verifies Authority and must exactly match the supplied
    snapshot. Generic catalog and baseline resolvers never mint origins.
    """
    from ..bundled_artifact_retention_v4 import (
        BundledArtifactRetentionDenied,
        assert_retention_origin_current,
        capture_retention_origin,
    )

    root = Path(user_data_root).absolute()
    store = root / "retained-bundled-baselines-v4"
    try:
        store.lstat()
    except FileNotFoundError:
        return None
    SecureDirectory(store, create=False)
    with runtime_user_data_scope(root):
        origin = capture_retention_origin(root)
    profile, lock, plan = (
        active.resolved.profile,
        active.resolved.lock,
        active.resolved.plan,
    )
    if (
        (
            str(profile["profile_id"]),
            str(plan["profile_revision"]),
            str(active.activation["activation_id"]),
            str(plan["plan_digest"]),
            str(lock["lock_digest"]),
        )
        != origin.profile_binding
        or canonical_digest(profile) != plan["profile_revision"]
        or canonical_digest({k: v for k, v in plan.items() if k != "plan_digest"})
        != origin.plan_digest
        or canonical_digest({k: v for k, v in lock.items() if k != "lock_digest"})
        != lock["lock_digest"]
        or lock["plan_digest"] != origin.plan_digest
        or plan["bundle_digest"] != origin.bundle_digest
        or lock["bundle_digest"] != origin.bundle_digest
        or active.activation["security_epoch"] != origin.security_epoch
        or active.activation["fencing_token"] != origin.fencing_token
    ):
        raise BundledArtifactRetentionDenied(
            "baseline origin differs from the captured active Profile"
        )
    assert_retention_origin_current(origin)
    return origin


def _is_resolvable_profile_definition(profile: Mapping[str, Any]) -> bool:
    """Keep opaque legacy imports visible in the store but out of resolution."""

    return all(
        key in profile
        for key in (
            "profile_api_version",
            "profile_id",
            "mode",
            "base",
            "shell",
            "packs",
            "requested_edges",
            "authority_references",
            "profile_authority_snapshot_digest",
            "provenance",
        )
    )


def _verify_installed_bundle_binding(runtime_root: Path, bundle_root: Path) -> None:
    """Bind a packaged Profile bundle to the launcher's resource manifest."""

    artifact_root = bundle_root.parent / "platform-artifacts"
    if not artifact_root.exists():
        # A source checkout contains no executable Profile artifact and will
        # fail closed during resolution.  It is not a production override.
        return
    manifest_path = runtime_root / "runtime-resource-manifest.v1.json"
    if manifest_path.is_symlink() or not manifest_path.is_file():
        raise ProfileResolutionDenied("packaged runtime resource manifest is unavailable")
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise ProfileResolutionDenied("packaged runtime resource manifest is invalid") from exc
    if manifest.get("schema") != "io.tobkiri.runtime-resource-manifest.v1":
        raise ProfileResolutionDenied("packaged runtime resource manifest is unsupported")
    entries = manifest.get("entries")
    if not isinstance(entries, list):
        raise ProfileResolutionDenied("packaged runtime resource inventory is invalid")
    expected: dict[str, tuple[int, str]] = {}
    for entry in entries:
        if not isinstance(entry, dict):
            raise ProfileResolutionDenied("packaged runtime resource entry is invalid")
        path = entry.get("path")
        size = entry.get("size")
        digest = entry.get("sha256")
        if (
            not isinstance(path, str)
            or Path(path).is_absolute()
            or ".." in Path(path).parts
            or not isinstance(size, int)
            or isinstance(size, bool)
            or size < 0
            or not isinstance(digest, str)
            or len(digest) != 64
            or any(character not in "0123456789abcdef" for character in digest)
            or path in expected
        ):
            raise ProfileResolutionDenied("packaged runtime resource entry is unsafe")
        expected[path] = (size, digest)
    roots = (bundle_root, artifact_root)
    prefixes = tuple(root.relative_to(runtime_root).as_posix() + "/" for root in roots)
    actual_paths: set[str] = set()
    for root in roots:
        if root.is_symlink() or not root.is_dir():
            raise ProfileResolutionDenied("packaged Profile resource root is unsafe")
        for current, directories, filenames in os.walk(root, followlinks=False):
            current_path = Path(current)
            children = tuple(directories) + tuple(filenames)
            if current_path.is_symlink() or any(
                (current_path / child).is_symlink() for child in children
            ):
                raise ProfileResolutionDenied("packaged Profile resource contains a symlink")
            for filename in filenames:
                path = current_path / filename
                if not path.is_file():
                    raise ProfileResolutionDenied(
                        "packaged Profile resource contains a non-file entry"
                    )
                relative = path.relative_to(runtime_root).as_posix()
                actual_paths.add(relative)
                binding = expected.get(relative)
                if binding is None:
                    raise ProfileResolutionDenied(
                        f"packaged Profile resource is unlisted: {relative}"
                    )
                payload = path.read_bytes()
                if binding != (len(payload), hashlib.sha256(payload).hexdigest()):
                    raise ProfileResolutionDenied(
                        f"packaged Profile resource is not launcher-bound: {relative}"
                    )
    expected_paths = {
        path for path in expected if any(path.startswith(prefix) for prefix in prefixes)
    }
    if actual_paths != expected_paths:
        raise ProfileResolutionDenied("packaged Profile resource inventory is incomplete")


def _edge_key(edge: Mapping[str, Any]) -> str:
    return "|".join(
        str(edge[field])
        for field in (
            "caller_function_id",
            "target_provider_id",
            "contract_id",
            "operation_id",
        )
    )


def _authority_reference(edge: Mapping[str, Any], snapshot_digest: str) -> str:
    digest = canonical_digest(
        {
            "schema": "io.tobkiri.profile-authority-edge.v1",
            "edge": _edge_key(edge),
            "profile_authority_snapshot_digest": snapshot_digest,
        }
    )
    return f"authority-ref:{digest.removeprefix('sha256:')}"


def _authority_snapshot_digest(store: AuthorityStore, bundle_lock_digest: str) -> str:
    epoch = store.security_epoch_record
    return canonical_digest(
        {
            "schema": "io.tobkiri.profile-authority-snapshot.v1",
            "security_epoch": epoch.value,
            "security_epoch_reason_digest": epoch.reason_digest,
            "bundle_lock_digest": bundle_lock_digest,
            "grant_import": "none",
        }
    )


def _genesis_authority_snapshot_digest(bundle_lock_digest: str) -> str:
    """Return the read-only snapshot a new Authority store will initialize."""

    return canonical_digest(
        {
            "schema": "io.tobkiri.profile-authority-snapshot.v1",
            "security_epoch": 1,
            "security_epoch_reason_digest": authority_digest({"reason": "genesis"}),
            "bundle_lock_digest": bundle_lock_digest,
            "grant_import": "none",
        }
    )


def _bootstrap_review_candidate(
    *, base_dir: Path | None = None, include_source_additions: bool = False
) -> tuple[Any, tuple[str, ...]]:
    """Return the exact bootstrap candidate without dropping active Pack selections."""
    _recover_bootstrap_publication(base_dir=base_dir)
    runtime = require_profile_runtime()
    user_data = _user_data_root(base_dir)
    with runtime_user_data_scope(user_data):
        return bootstrap_review_catalog(
            runtime=runtime,
            catalog=runtime.load_catalog(_bundle_root(base_dir)),
            user_data=user_data,
            profile_id=_bootstrap_profile_id(),
            include_source_additions=include_source_additions,
        )


def _resolve_bootstrap_candidate(
    *,
    base_dir: Path | None = None,
    review_candidate: tuple[Any, tuple[str, ...]] | None = None,
) -> tuple[Any, dict[str, Any]]:
    """Resolve the finite Pack-selected bootstrap candidate without writing."""

    user_data = _user_data_root(base_dir)
    bundle_root = _bundle_root(base_dir)
    runtime = require_profile_runtime()
    catalog, additional_pack_ids = (
        _bootstrap_review_candidate(base_dir=base_dir)
        if review_candidate is None
        else review_candidate
    )
    bundle_lock_digest = (
        "sha256:" + hashlib.sha256((bundle_root / "bundle.lock.json").read_bytes()).hexdigest()
    )
    authority_path = user_data / "authority" / "v4.sqlite3"
    if authority_path.is_file():
        with AuthorityStore(authority_path) as authority:
            security_epoch = authority.security_epoch
            snapshot_digest = _authority_snapshot_digest(authority, bundle_lock_digest)
    elif authority_path.exists():
        raise ProfileResolutionDenied("Authority store path is not a regular file")
    else:
        security_epoch = 1
        snapshot_digest = _genesis_authority_snapshot_digest(bundle_lock_digest)
    profile_id = _bootstrap_profile_id()
    source_profile = catalog.profiles.get(profile_id)
    if source_profile is None:
        raise ProfileResolutionDenied("bundled setup Profile is missing")
    authority_bindings = {
        _edge_key(edge): _authority_reference(edge, snapshot_digest)
        for edge in source_profile["requested_edges"]
    }
    for edge in runtime.dynamic_profile_edges(catalog, profile_id, additional_pack_ids):
        authority_bindings[_edge_key(edge)] = _authority_reference(edge, snapshot_digest)
    verified_artifacts = {
        str(manifest["pack"]["artifact_digest"]) for manifest in catalog.packs.values()
    }
    resolved = runtime.resolve_profile(
        catalog,
        profile_id,
        approved_artifact_digests=verified_artifacts,
        authority_snapshot_digest=snapshot_digest,
        authority_bindings=authority_bindings,
        security_epoch=security_epoch,
        additional_pack_ids=additional_pack_ids,
    )
    if additional_pack_ids:
        from ..pack_control_v4 import verify_reconfirmed_pack_approvals

        with runtime_user_data_scope(user_data):
            verify_reconfirmed_pack_approvals(resolved, catalog)
    pin_predecessor = _bootstrap_pack_pin_predecessor_binding(
        user_data=user_data,
        runtime=runtime,
        catalog=catalog,
        profile_id=profile_id,
    )
    definition_predecessor = inactive_bootstrap_predecessor(
        user_data=user_data, source=source_profile
    )
    confirmation_args = dict(
        resolved=resolved,
        profile_id=profile_id,
        authority_snapshot_digest=snapshot_digest,
        security_epoch=security_epoch,
        definition_predecessor=definition_predecessor,
    )
    if pin_predecessor is not None:
        confirmation_args["pack_pin_predecessor"] = pin_predecessor
    return resolved, dict(runtime.bootstrap_confirmation(**confirmation_args))


def _bootstrap_pack_pin_predecessor_binding(
    *, user_data: Path, runtime: Any, catalog: Any, profile_id: str
) -> dict[str, Any] | None:
    """Bind a pin-only setup review to its exact active and registry parents."""

    if not user_data.exists() and not user_data.is_symlink():
        return None
    definitions = ProfileDefinitionStore(user_data)
    registry_snapshot = definitions.snapshot()
    registered = definitions.get_profile(profile_id)
    pointer = ActiveProfileStore(user_data).load(verify_snapshot=True)
    source = catalog.profiles.get(profile_id)
    if (
        registered is None
        or registered.tombstone
        or pointer is None
        or pointer.profile_id != profile_id
        or not isinstance(source, Mapping)
        or canonical_digest(source) != registered.profile_revision
    ):
        return None
    workspace = user_data / "workspaces" / profile_id
    try:
        with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
            active = runtime.activation_store(
                root=workspace / "activation",
                workspace=workspace,
                profile_id=profile_id,
                authority=authority,
                catalog=catalog,
            ).load_active_snapshot()
        active_definition_digest = active.resolved.plan["profile_definition_digest"]
        active_identity: Any = (
            active.resolved.plan["profile_revision"],
            active.activation["activation_id"],
            active.resolved.plan["plan_digest"],
            active.resolved.lock["lock_digest"],
        )
    except Exception as error:
        if not runtime.is_reconfirmation_required(error):
            raise
        active_definition_digest = getattr(
            error, "verified_profile_definition_digest", None
        )
        active_identity = getattr(error, "verified_activation_identity", None)
    if active_identity != (
        pointer.profile_revision,
        pointer.activation_id,
        pointer.plan_digest,
        pointer.lock_digest,
    ):
        raise ProfileDefinitionStoreConflict(
            "Pack pin review does not match the verified active pointer"
        )
    if active_definition_digest == registered.profile_revision:
        return None
    try:
        verified_pack_pin_successor_predecessor(
            registry_snapshot,
            registered.profile,
            active_definition_digest,
            catalog,
        )
        return pack_pin_predecessor_binding(
            pointer=pointer,
            active_definition_digest=active_definition_digest,
            registry_snapshot=registry_snapshot,
            registered=registered,
        )
    except ProfileDefinitionStoreConflict:
        return None


def _resolve_profile_candidate(
    profile_id: str,
    *,
    base_dir: Path | None = None,
) -> tuple[Any, dict[str, Any]]:
    """Resolve one registry Profile through the bootstrap authority ceremony."""

    user_data = _user_data_root(base_dir)
    catalog = host_profile_catalog(base_dir)
    source_profile = catalog.profiles.get(profile_id)
    if source_profile is None:
        raise ProfileResolutionDenied("Profile is unavailable from the Host registry")
    from ..pack_control_v4 import catalog_with_admitted_pack_closure

    catalog, _ = catalog_with_admitted_pack_closure(
        catalog,
        [str(row["pack_id"]) for row in source_profile["packs"]],
        artifact_pins={
            str(row["pack_id"]): str(row["artifact_digest"])
            for row in source_profile["packs"] if row.get("artifact_digest") is not None
        },
    )
    bundle_root = Path(catalog.root)
    bundle_lock_path = bundle_root / "bundle.lock.json"
    if bundle_lock_path.is_symlink() or not bundle_lock_path.is_file():
        raise ProfileResolutionDenied("Profile bundle lock is unavailable")
    bundle_lock_digest = "sha256:" + hashlib.sha256(bundle_lock_path.read_bytes()).hexdigest()
    authority_path = user_data / "authority" / "v4.sqlite3"
    if authority_path.is_file():
        with AuthorityStore(authority_path) as authority:
            security_epoch = authority.security_epoch
            snapshot_digest = _authority_snapshot_digest(authority, bundle_lock_digest)
    elif authority_path.exists():
        raise ProfileResolutionDenied("Authority store path is not a regular file")
    else:
        security_epoch = 1
        snapshot_digest = _genesis_authority_snapshot_digest(bundle_lock_digest)
    authority_bindings = {
        _edge_key(edge): _authority_reference(edge, snapshot_digest)
        for edge in source_profile.get("requested_edges", [])
    }
    verified_artifacts = {
        str(manifest["pack"]["artifact_digest"]) for manifest in catalog.packs.values()
    }
    resolved = require_profile_runtime().resolve_profile(
        catalog,
        profile_id,
        approved_artifact_digests=verified_artifacts,
        authority_snapshot_digest=snapshot_digest,
        authority_bindings=authority_bindings,
        security_epoch=security_epoch,
    )
    return resolved, dict(
        require_profile_runtime().profile_confirmation(
            resolved=resolved,
            profile_id=profile_id,
            authority_snapshot_digest=snapshot_digest,
            security_epoch=security_epoch,
        )
    )


def _ensure_profile_workspace(user_data: Path, profile_id: str) -> Path:
    """Create the non-authoritative, Profile-scoped workspace layout."""

    workspace = user_data / "workspaces" / profile_id
    if workspace.is_symlink():
        raise ProfileResolutionDenied("Profile workspace must not be symlinked")
    workspace.mkdir(mode=0o700, parents=True, exist_ok=True)
    for name in (
        "activation",
        "state",
        "packs",
        "conversation",
        "settings",
        "credentials",
        "handoff",
        "audit",
        "artifacts",
        "snapshots",
    ):
        directory = workspace / name
        if directory.is_symlink() or directory.exists() and not directory.is_dir():
            raise ProfileResolutionDenied("Profile workspace contains an unsafe state directory")
        directory.mkdir(mode=0o700, exist_ok=True)
    return workspace


def prepare_bootstrap_profile_confirmation(*, base_dir: Path | None = None) -> dict[str, Any]:
    """Finish committed publication recovery, then review an exact candidate."""

    _recover_bootstrap_publication(base_dir=base_dir, discard_superseded=True)
    _resolved, confirmation = _resolve_bootstrap_candidate(base_dir=base_dir)
    return confirmation


def prepare_bootstrap_profile_review(
    *, base_dir: Path | None = None, include_source_additions: bool = False
) -> tuple[Any, dict[str, Any]]:
    """Bind the displayed Pack selection and confirmation to one captured candidate."""
    _recover_bootstrap_publication(base_dir=base_dir, discard_superseded=True)
    candidate = _bootstrap_review_candidate(
        base_dir=base_dir, include_source_additions=include_source_additions
    )
    resolved, confirmation = _resolve_bootstrap_candidate(
        base_dir=base_dir, review_candidate=candidate
    )
    catalog = candidate[0]
    preview_catalog = require_profile_runtime().catalog_with_profiles(
        catalog, {**catalog.profiles, resolved.profile["profile_id"]: resolved.profile}
    )
    return preview_catalog, confirmation


def prepare_default_profile_confirmation(*, base_dir: Path | None = None) -> dict[str, Any]:
    """Compatibility alias for the application bootstrap confirmation."""

    return prepare_bootstrap_profile_confirmation(base_dir=base_dir)


def prepare_profile_confirmation(
    profile_id: str,
    *,
    base_dir: Path | None = None,
) -> dict[str, Any]:
    """Return a read-only confirmation for any live Named Profile."""

    _resolved, confirmation = _resolve_profile_candidate(
        profile_id,
        base_dir=base_dir,
    )
    return confirmation


def capture_profile(
    profile_id: str,
    *,
    base_dir: Path | None = None,
    confirmation: Mapping[str, Any] | None = None,
) -> Any:
    """Capture or activate any Named Profile through the canonical v4 ceremony.

    The Profile workspace owns only that Profile's activation history and
    state.  The committed active selection is always the Host-global pointer,
    so changing from one Profile to another never writes selection state into
    the previous Profile workspace.
    """

    try:
        safe_profile_id = validate_canonical_id(profile_id, field="profile_id")
    except Exception as error:
        raise ProfileResolutionDenied("Profile ID is not canonical") from error
    user_data = _user_data_root(base_dir)
    from ..development_host_handover_guard import require_completed_handover

    require_completed_handover(user_data)
    workspace = user_data / "workspaces" / safe_profile_id
    state_root = workspace / "activation"
    active_pointer = state_root / "active.json"
    if workspace.is_symlink() or state_root.is_symlink() or active_pointer.is_symlink():
        raise ProfileResolutionDenied("Profile activation state must not be symlinked")

    pointers = ActiveProfileStore(user_data)
    current = pointers.load(verify_snapshot=True)
    target_exists = active_pointer.is_file()
    if active_pointer.exists() and not target_exists:
        raise ProfileResolutionDenied("Profile activation pointer is not a regular file")

    if target_exists and confirmation is None and current is not None:
        if current.profile_id != safe_profile_id:
            raise ProfileResolutionDenied("explicit Profile activation confirmation is required")
        _ensure_profile_workspace(user_data, safe_profile_id)
        catalog = host_profile_catalog(base_dir)
        with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
            active = (
                require_profile_runtime()
                .activation_store(
                    root=state_root,
                    workspace=workspace,
                    profile_id=safe_profile_id,
                    authority=authority,
                    catalog=catalog,
                )
                .load_active_snapshot()
            )
        _publish_host_active_pointer(
            active,
            user_data=user_data,
            replace_existing=False,
        )
        cache_active_profile(active, user_data=user_data)
        return active

    if confirmation is None:
        raise ProfileResolutionDenied("explicit Profile activation confirmation is required")
    resolved, expected_confirmation = _resolve_profile_candidate(
        safe_profile_id,
        base_dir=base_dir,
    )
    if dict(confirmation) != expected_confirmation:
        raise ProfileResolutionDenied("Profile activation confirmation is stale or tampered")
    workspace = _ensure_profile_workspace(user_data, safe_profile_id)
    with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
        store = require_profile_runtime().activation_store(
            root=state_root,
            workspace=workspace,
            profile_id=safe_profile_id,
            authority=authority,
            catalog=host_profile_catalog(base_dir),
        )
        store.recover()
        predecessor = store.load_active_snapshot() if target_exists else None
        activation_id = (
            f"activation:{safe_profile_id}-"
            + resolved.plan["plan_digest"].removeprefix("sha256:")[:16]
        )
        created_at = datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")
        predecessor_bindings = (
            {}
            if predecessor is None
            else {
                "expected_predecessor_profile_revision": str(
                    predecessor.resolved.plan["profile_revision"]
                ),
                "expected_predecessor_plan_digest": str(predecessor.resolved.plan["plan_digest"]),
                "expected_predecessor_activation_id": str(predecessor.activation["activation_id"]),
            }
        )
        store.activate(
            resolved,
            activation_id=activation_id,
            created_at=created_at,
            **predecessor_bindings,
        )
        active = store.load_active_snapshot()
    _publish_host_active_pointer(
        active,
        user_data=user_data,
        replace_existing=True,
    )
    cache_active_profile(active, user_data=user_data)
    return active


def active_bootstrap_profile_exists(*, base_dir: Path | None = None) -> bool:
    """Return whether the Pack-selected bootstrap activation exists."""

    user_data = _user_data_root(base_dir)
    profile_id = _bootstrap_profile_id()
    pointer = user_data / "workspaces" / profile_id / "activation" / "active.json"
    return pointer.is_file()


def active_default_profile_exists(*, base_dir: Path | None = None) -> bool:
    """Compatibility alias for the bootstrap activation existence check."""

    return active_bootstrap_profile_exists(base_dir=base_dir)


def active_profile_exists(*, base_dir: Path | None = None) -> bool:
    """Return whether the Host-global Profile selection physically exists."""

    user_data = _user_data_root(base_dir)
    return ActiveProfileStore(user_data).path.is_file()


def repair_legacy_active_profile_pointer(*, base_dir: Path | None = None) -> Any | None:
    """Validate legacy selection without manufacturing execution authority.

    The v1 ``profiles/active_profile.json`` marker contains only a legacy ID;
    it cannot authorize execution or supply a Profile revision, ProfileLock,
    ResolvedPlan, approval, activation, fence, or SecurityEpoch.  A matching
    imported Named Profile is kept visible, but no Host-global execution
    pointer is published until that same Profile identity completes the normal
    activation ceremony. In particular, a legacy Profile is never silently
    replaced with the Pack-selected bootstrap Profile identity.
    """

    user_data = _user_data_root(base_dir)
    pointers = ActiveProfileStore(user_data)
    if pointers.path.is_file():
        pointers.require(verify_snapshot=True)
        return None

    try:
        profiles_directory = SecureDirectory(user_data / "profiles", create=True)
        if not profiles_directory.exists("active_profile.json"):
            return None
        legacy_pointer = strict_loads(
            profiles_directory.read_bytes_bounded(
                "active_profile.json",
                max_bytes=16 * 1024,
            )
        )
    except (OSError, SecurePersistenceError, ValueError) as error:
        raise ProfileResolutionDenied(
            "legacy active Profile marker is unsafe or unreadable"
        ) from error
    if (
        not isinstance(legacy_pointer, Mapping)
        or set(legacy_pointer) != {"version", "active_profile_id"}
        or legacy_pointer.get("version") != 1
    ):
        raise ProfileResolutionDenied("legacy active Profile marker is invalid")
    legacy_id_value = legacy_pointer.get("active_profile_id")
    if not isinstance(legacy_id_value, str):
        raise ProfileResolutionDenied("legacy active Profile marker identity is invalid")
    try:
        legacy_id = validate_canonical_id(
            legacy_id_value,
            field="active_profile_id",
        )
    except Exception as error:
        raise ProfileResolutionDenied("legacy active Profile marker identity is invalid") from error

    definitions = ProfileDefinitionStore(user_data)
    legacy_state = definitions.legacy_state()
    source_document = legacy_state.get("source_document")
    if (
        legacy_state.get("active_profile_id") != legacy_id
        or not isinstance(source_document, Mapping)
        or source_document.get("active_profile_id") != legacy_id
    ):
        raise ProfileResolutionDenied(
            "legacy active Profile marker does not match the imported registry"
        )
    selected = definitions.get_profile(legacy_id)
    if selected is None:
        raise ProfileResolutionDenied("legacy active Profile is unavailable")
    return None


def activation_audit_receipt(active: Any, *, base_dir: Path | None = None) -> dict[str, Any]:
    """Return the committed Authority reservation bound to an activation."""

    user_data = _user_data_root(base_dir)
    with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
        reservation = authority.active_activation_reservation(
            str(active.activation["activation_id"])
        )
    if reservation is None or (
        reservation.get("state") != "active"
        or reservation.get("plan_digest") != active.activation["plan_digest"]
        or reservation.get("fencing_token") != active.activation["fencing_token"]
    ):
        raise ProfileResolutionDenied("activation audit commit is unavailable")
    return {
        "reservation_id": str(reservation["reservation_id"]),
        "state": "committed",
        "activation_id": str(reservation["activation_id"]),
        "fencing_token": int(reservation["fencing_token"]),
    }


def capture_active_profile(*, base_dir: Path | None = None) -> Any:
    """Capture the exact Host-selected Profile without a bootstrap fallback."""

    from ..development_host_handover_guard import require_completed_handover

    require_completed_handover(_user_data_root(base_dir))
    _recover_bootstrap_publication(base_dir=base_dir)
    user_data = _user_data_root(base_dir)
    pointers = ActiveProfileStore(user_data)
    cache = _PROFILE_CAPTURE_SCOPE.get()
    if cache is not None:
        signature = _activation_pointer_signature(pointers.path)
        cached = cache.get(pointers.path)
        if cached is not None and signature == cached[1]:
            return cached[0]
    try:
        pointer = pointers.require(verify_snapshot=True)
    except ActiveProfileStoreError:
        # Compatibility migration only: an existing pre-registry bootstrap
        # activation is promoted once. Absence of both pointers remains
        # fail-closed and never creates application state here.
        has_legacy_bootstrap = (
            active_bootstrap_profile_exists()
            if base_dir is None
            else active_bootstrap_profile_exists(base_dir=base_dir)
        )
        if pointers.path.is_file() or not has_legacy_bootstrap:
            raise
        if base_dir is None:
            capture_bootstrap_profile()
        else:
            capture_bootstrap_profile(base_dir=base_dir)
        pointer = pointers.require(verify_snapshot=True)
    workspace = user_data / "workspaces" / pointer.profile_id
    if workspace.is_symlink() or not workspace.is_dir():
        raise ProfileResolutionDenied("active Profile workspace is unavailable")
    catalog = host_profile_catalog(base_dir)
    if pointer.profile_id == _bootstrap_profile_id() and pointer.profile_id not in catalog.profiles:
        runtime = require_profile_runtime()
        recover_bootstrap_definition(
            user_data=user_data,
            pointer=pointer,
            runtime=runtime,
            catalog=runtime.load_catalog(_bundle_root(base_dir)),
        )
        catalog = host_profile_catalog(base_dir)
    with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
        store = require_profile_runtime().activation_store(
            root=workspace / "activation",
            workspace=workspace,
            profile_id=pointer.profile_id,
            authority=authority,
            catalog=catalog,
        )
        try:
            active = store.load_active_snapshot()
        except Exception as error:
            runtime = require_profile_runtime()
            registered = catalog.profiles.get(pointer.profile_id)
            if (
                runtime.is_resolution_denied(error)
                and pointer.profile_id == _bootstrap_profile_id()
                and isinstance(registered, Mapping)
            ):
                verify_registered_bootstrap_successor(
                    runtime=runtime,
                    catalog=runtime.load_catalog(_bundle_root(base_dir)),
                    registered=registered,
                    pointer=pointer,
                    workspace=workspace,
                    authority=authority,
                )
            raise
    identity = (
        str(active.resolved.plan["profile_revision"]),
        str(active.activation["activation_id"]),
        str(active.resolved.plan["plan_digest"]),
        str(active.resolved.lock["lock_digest"]),
    )
    if identity != (
        pointer.profile_revision,
        pointer.activation_id,
        pointer.plan_digest,
        pointer.lock_digest,
    ):
        raise ProfileResolutionDenied("Host active pointer does not match the Profile activation")
    cache_active_profile(active, user_data=user_data)
    return active


def _publish_host_active_pointer(
    active: Any,
    *,
    user_data: Path,
    replace_existing: bool,
) -> None:
    """Publish one verified workspace activation through the Host-global CAS."""

    activation_id = str(active.activation["activation_id"])
    profile_id = str(active.resolved.profile["profile_id"])
    relative = (
        Path("workspaces")
        / profile_id
        / "activation"
        / "activations"
        / f"{activation_id.removeprefix('activation:')}.json"
    )
    try:
        snapshot = strict_loads((user_data / relative).read_bytes())
    except (OSError, ValueError) as error:
        raise ProfileResolutionDenied(
            "active Profile activation envelope is unavailable"
        ) from error
    if not isinstance(snapshot, Mapping):
        raise ProfileResolutionDenied("active Profile activation envelope is invalid")
    pointers = ActiveProfileStore(user_data)
    journal = ProfilePublicationJournal(user_data)
    if journal.exists():
        with journal.locked():
            intent = journal.read()
            if intent is None or not candidate_matches(active, intent["candidate"]):
                raise ProfileResolutionDenied("Profile publication candidate changed")
            expected = (
                ActiveProfilePointer.from_mapping(intent["predecessor"])
                if intent["predecessor"] is not None else None
            )
            current = pointers.load(verify_snapshot=True)
            if published_candidate(current, intent):
                journal.clear()
                return
            if current != expected:
                raise ProfileResolutionDenied("Profile publication predecessor is stale")
            pointers.commit_activation(
                active.activation, activation_snapshot=snapshot,
                activation_snapshot_path=relative.as_posix(), expected=expected,
                catalog_revision=str(active.resolved.plan["catalog_revision"]),
            )
            journal.clear()
            return
    current = pointers.load(verify_snapshot=True)
    if current is not None and not replace_existing:
        return
    pointers.commit_activation(
        active.activation,
        activation_snapshot=snapshot,
        activation_snapshot_path=relative.as_posix(),
        expected=current,
        catalog_revision=str(active.resolved.plan.get("catalog_revision") or "") or None,
    )


def _recover_bootstrap_publication(
    *, base_dir: Path | None = None,
    confirmation: Mapping[str, Any] | None = None,
    discard_superseded: bool = False,
) -> Any | None:
    """Complete only a journaled, confirmed and still-authorized publication."""
    user_data = _user_data_root(base_dir)
    journal = ProfilePublicationJournal(user_data)
    if not journal.exists():
        return None
    try:
        with journal.locked():
            intent = journal.read()
            if intent is None:
                return None
            expected = (
                ActiveProfilePointer.from_mapping(intent["predecessor"])
                if intent["predecessor"] is not None else None
            )
            pointers = ActiveProfileStore(user_data)
            current = pointers.load(verify_snapshot=True)
            if current != expected and not published_candidate(current, intent):
                # A different selection wins, including an ABA generation change.
                # This old confirmation must never be retried against that head.
                if confirmation is not None:
                    raise ProfileResolutionDenied("Profile publication predecessor is stale")
                if discard_superseded:
                    journal.clear()
                return None
            candidate = intent["candidate"]
            profile_id = candidate["profile_id"]
            if profile_id != _bootstrap_profile_id():
                raise ProfileResolutionDenied("Profile publication identity changed")
            workspace = user_data / "workspaces" / profile_id
            runtime = require_profile_runtime()
            catalog = host_profile_catalog(base_dir)
            with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
                if not workspace.exists():
                    if authority.active_activation_reservation(candidate["activation_id"]) is not None:
                        raise ProfileResolutionDenied("Profile publication workspace is unavailable")
                    journal.clear()
                    return None
                store = runtime.activation_store(
                    root=workspace / "activation", workspace=workspace,
                    profile_id=profile_id, authority=authority, catalog=catalog,
                )
                store.recover()
                receipt = authority.active_activation_reservation(candidate["activation_id"])
                if receipt is None:
                    # Nothing committed: the existing activation journal aborts
                    # unfinished work. A fresh exact confirmation is still required.
                    if published_candidate(current, intent):
                        raise ProfileResolutionDenied("Profile publication authority is unavailable")
                    journal.clear()
                    return None
                active = store.load_active_snapshot()
                if not candidate_matches(active, candidate):
                    raise ProfileResolutionDenied("Profile publication candidate changed")
                registered = catalog.profiles.get(profile_id)
                if (
                    registered is None
                    or canonical_digest(registered) != candidate["profile_definition_digest"]
                ):
                    raise ProfileResolutionDenied("Profile publication definition changed")
                if (
                    confirmation is not None
                    and canonical_digest(dict(confirmation)) != intent["confirmation_digest"]
                ):
                    raise ProfileResolutionDenied("Profile publication confirmation changed")
                _publish_host_active_pointer(active, user_data=user_data, replace_existing=True)
                return active
    except (ValueError, OSError, SecurePersistenceError, ActiveProfileStoreError, SigningKeyError) as error:
        raise ProfileResolutionDenied("Profile publication recovery failed closed") from error


def capture_bootstrap_profile(
    *, base_dir: Path | None = None,
    confirmation: Mapping[str, Any] | None = None,
    include_source_additions: bool = False,
) -> Any:
    """Serialize confirmed activation and finish interrupted exact publications."""
    from ..development_host_handover_guard import require_completed_handover

    require_completed_handover(_user_data_root(base_dir))
    # Invalid source-update requests remain read-only, including an absent Host
    # state root. Acquiring the publication lock would otherwise create it.
    if include_source_additions:
        if confirmation is None:
            raise ProfileResolutionDenied("source update requires explicit confirmation")
        active_pointer = (
            _user_data_root(base_dir) / "workspaces" / _bootstrap_profile_id()
            / "activation" / "active.json"
        )
        if not active_pointer.is_file():
            raise ProfileResolutionDenied("source update requires an active Profile")
    journal = ProfilePublicationJournal(_user_data_root(base_dir))
    if confirmation is None:
        recovered = _recover_bootstrap_publication(base_dir=base_dir)
        if recovered is not None and not include_source_additions:
            return recovered
        return _capture_bootstrap_profile(
            base_dir=base_dir, confirmation=None,
            include_source_additions=include_source_additions,
        )
    with journal.locked():
        recovered = _recover_bootstrap_publication(
            base_dir=base_dir, confirmation=confirmation,
        )
        if recovered is not None:
            return recovered
        return _capture_bootstrap_profile(
            base_dir=base_dir, confirmation=confirmation,
            include_source_additions=include_source_additions,
        )


def _capture_bootstrap_profile(
    *,
    base_dir: Path | None = None,
    confirmation: Mapping[str, Any] | None = None,
    include_source_additions: bool = False,
) -> Any:
    """Load or create the Pack-selected verified bootstrap activation.

    Creation is one finite transaction: verify the locked bundle, capture the
    Authority Kernel epoch, resolve the application-selected Profile, and
    atomically activate it. Restart only reloads the digest-bound envelope.
    """
    if include_source_additions and confirmation is None:
        raise ProfileResolutionDenied("source update requires explicit confirmation")
    user_data = _user_data_root(base_dir)
    publication_predecessor = ActiveProfileStore(user_data).load(verify_snapshot=True)
    runtime = require_profile_runtime()
    profile_id = _bootstrap_profile_id()
    state_root = user_data / "workspaces" / profile_id / "activation"
    active_pointer = state_root / "active.json"
    if state_root.is_symlink() or active_pointer.is_symlink():
        raise ProfileResolutionDenied("bootstrap activation state must not be symlinked")
    if include_source_additions and not active_pointer.is_file():
        raise ProfileResolutionDenied("source update requires an active Profile")
    cache = _PROFILE_CAPTURE_SCOPE.get()
    if confirmation is None and cache is not None:
        signature = _activation_pointer_signature(active_pointer)
        cached = cache.get(user_data)
        if cached is not None:
            if signature == cached[1]:
                return cached[0]
            cache.pop(user_data, None)
    if active_pointer.is_file():
        workspace = user_data / "workspaces" / profile_id
        candidate = _bootstrap_review_candidate(
            base_dir=base_dir, include_source_additions=include_source_additions
        )
        catalog = candidate[0]
        resolved_reconciliation: Any | None = None
        if confirmation is not None:
            resolved_reconciliation, expected_confirmation = _resolve_bootstrap_candidate(
                base_dir=base_dir, review_candidate=candidate
            )
            if dict(confirmation) != expected_confirmation:
                raise ProfileResolutionDenied(
                    "bootstrap activation confirmation is stale or tampered"
                )
            pin_predecessor = expected_confirmation.get("pack_pin_predecessor")
            if pin_predecessor is not None:
                require_bootstrap_pack_pin_predecessor_current(
                    user_data=user_data,
                    catalog=catalog,
                    binding=pin_predecessor,
                )
            host_profile_catalog(base_dir)
        with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
            store = runtime.activation_store(
                root=state_root,
                workspace=workspace,
                profile_id=profile_id,
                authority=authority,
                catalog=catalog,
            )
            if resolved_reconciliation is not None:
                if confirmation is None:
                    raise ProfileResolutionDenied(
                        "bootstrap activation confirmation is required"
                    )
                predecessor = None
                try:
                    predecessor = store.load_active_snapshot()
                except Exception as error:
                    if not runtime.is_reconfirmation_required(error):
                        raise
                    predecessor_digest = getattr(error, "verified_profile_definition_digest", None)
                else:
                    if (
                        not include_source_additions
                        or predecessor.resolved.plan["plan_digest"]
                        == resolved_reconciliation.plan["plan_digest"]
                    ):
                        raise ProfileResolutionDenied("activation confirmation was replayed")
                    predecessor_digest = predecessor.resolved.plan["profile_definition_digest"]
                activation_id = (
                    f"activation:{profile_id}-reconcile-"
                    + resolved_reconciliation.plan["plan_digest"].removeprefix("sha256:")[:16]
                )
                ProfilePublicationJournal(user_data).begin(
                    predecessor=publication_predecessor, resolved=resolved_reconciliation,
                    activation_id=activation_id, confirmation=confirmation,
                )
                register_bootstrap_definition(
                    user_data,
                    catalog.profiles[profile_id],
                    approved_predecessor_digest=predecessor_digest,
                    approved_pack_pin_predecessor=pin_predecessor,
                    admitted_catalog=catalog if pin_predecessor is not None else None,
                )
                created_at = datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")
                if predecessor is None:
                    store.reconcile_active(
                        resolved_reconciliation,
                        activation_id=activation_id,
                        created_at=created_at,
                    )
                else:
                    store.activate(
                        resolved_reconciliation,
                        activation_id=activation_id,
                        created_at=created_at,
                        expected_predecessor_profile_revision=predecessor.resolved.plan["profile_revision"],
                        expected_predecessor_plan_digest=predecessor.resolved.plan["plan_digest"],
                        expected_predecessor_activation_id=predecessor.activation["activation_id"],
                    )
            active = store.load_active_snapshot()
            _publish_host_active_pointer(
                active,
                user_data=user_data,
                replace_existing=confirmation is not None,
            )
            if confirmation is None and cache is not None:
                signature = _activation_pointer_signature(active_pointer)
                if signature is not None:
                    cache[user_data] = (active, signature)
            return active
    if active_pointer.exists():
        raise ProfileResolutionDenied("active activation pointer is not a regular file")
    if confirmation is None:
        raise ProfileResolutionDenied("explicit bootstrap activation confirmation is required")

    resolved, expected_confirmation = _resolve_bootstrap_candidate(base_dir=base_dir)
    if dict(confirmation) != expected_confirmation:
        raise ProfileResolutionDenied("bootstrap activation confirmation is stale or tampered")
    # Materialize legacy collections before adding the explicitly chosen template.
    host_profile_catalog(base_dir)
    bundle_root = _bundle_root(base_dir)
    catalog = runtime.load_catalog(bundle_root)
    source = catalog.profiles[profile_id]
    bundle_digest = (
        "sha256:"
        + hashlib.sha256(
            (bundle_root / "bundle.lock.json").read_bytes()
        ).hexdigest()
    )
    if (
        canonical_digest(source) != resolved.plan["profile_definition_digest"]
        or bundle_digest != resolved.lock["bundle_digest"]
    ):
        raise ProfileResolutionDenied("bootstrap target changed after confirmation")
    activation_id = (
        f"activation:{profile_id}-" + resolved.plan["plan_digest"].removeprefix("sha256:")[:16]
    )
    ProfilePublicationJournal(user_data).begin(
        predecessor=publication_predecessor, resolved=resolved,
        activation_id=activation_id, confirmation=confirmation,
    )
    definition_predecessor = expected_confirmation.get(
        "definition_predecessor"
    )
    if definition_predecessor is None:
        register_bootstrap_definition(user_data, source)
    workspace = user_data / "workspaces" / profile_id
    workspace.mkdir(parents=True, exist_ok=True)
    with AuthorityStore(user_data / "authority" / "v4.sqlite3") as authority:
        store = runtime.activation_store(
            root=state_root,
            workspace=workspace,
            profile_id=profile_id,
            authority=authority,
            catalog=catalog,
        )
        store.recover()
        if definition_predecessor is not None:
            with store.inactive_definition_registration():
                register_bootstrap_definition(
                    user_data, source,
                    approved_predecessor_digest=definition_predecessor[
                        "definition_digest"
                    ],
                    approved_inactive_predecessor=definition_predecessor,
                )
        activation_id = (
            f"activation:{profile_id}-" + resolved.plan["plan_digest"].removeprefix("sha256:")[:16]
        )
        created_at = datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")
        store.activate(
            resolved,
            activation_id=activation_id,
            created_at=created_at,
        )
        active = store.load_active_snapshot()
        _publish_host_active_pointer(
            active,
            user_data=user_data,
            replace_existing=True,
        )
        if cache is not None:
            signature = _activation_pointer_signature(active_pointer)
            if signature is not None:
                cache[user_data] = (active, signature)
        return active


def capture_default_profile(
    *,
    base_dir: Path | None = None,
    confirmation: Mapping[str, Any] | None = None,
) -> Any:
    """Compatibility alias for the Pack-selected bootstrap activation."""

    return capture_bootstrap_profile(
        base_dir=base_dir,
        confirmation=confirmation,
    )


__all__ = [
    "activation_audit_receipt",
    "active_bootstrap_profile_exists",
    "active_profile_exists",
    "active_default_profile_exists",
    "cache_active_profile",
    "capture_active_profile",
    "capture_profile",
    "capture_bootstrap_profile",
    "capture_default_profile",
    "host_profile_catalog",
    "invalidate_profile_capture_scope",
    "prepare_bootstrap_profile_confirmation",
    "prepare_default_profile_confirmation",
    "prepare_profile_confirmation",
    "profile_capture_scope",
    "repair_legacy_active_profile_pointer",
    "runtime_user_data_root",
]
