"""Capture the original model-access PendingEffect's DATA-only boundary."""

from __future__ import annotations

from copy import deepcopy
import hashlib
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[3]
RUNTIME = ROOT / "tobkiri_runtime"
sys.path.insert(0, str(RUNTIME))

from core_runtime.provider_model_access_effect import model_access_execute_payload
from tobkiri_protocol.canonical import canonical_digest


def cases() -> list[tuple[str, dict, dict]]:
    """Use synthetic scopes, including normalized policy and exact digest changes."""
    request = {
        "profile_id": "defaults", "provider_instance_id": "provider.local",
        "expected_revision": 1, "model_access": {"mode": "all"},
    }
    plan = {
        "version": "tobkiri.provider-model-access.plan.v1",
        **request, "native_capability_revision": None,
        "request_digest": canonical_digest(request),
    }
    plan["plan_digest"] = canonical_digest(plan)
    result = []

    def add(name: str, *, request_change: dict | None = None,
            plan_change: dict | None = None, rehash: bool = False) -> None:
        submitted, prepared = deepcopy(request), deepcopy(plan)
        submitted.update(request_change or {})
        prepared.update(plan_change or {})
        if rehash:
            prepared["request_digest"] = canonical_digest(submitted)
            prepared["plan_digest"] = canonical_digest({
                key: value for key, value in prepared.items() if key != "plan_digest"
            })
        result.append((name, submitted, prepared))

    add("ordinary")
    add("normalized-policy", plan_change={
        "model_access": {"mode": "allow", "models": ["a"]},
    }, rehash=True)
    for revision in (0, 2**53 - 1):
        add(f"revision-{revision}", request_change={"expected_revision": revision},
            plan_change={"expected_revision": revision}, rehash=True)
    for revision in (False, True):
        add(f"request-boolean-{revision}",
            request_change={"expected_revision": revision},
            plan_change={"expected_revision": int(revision)}, rehash=True)
    for key in ("profile_id", "provider_instance_id", "expected_revision"):
        add(f"changed-{key}", request_change={key: "foreign"})
    for revision in (-1, 2**53, True, 1.0):
        add(f"invalid-plan-revision-{revision!r}",
            plan_change={"expected_revision": revision})
    add("blank-profile", plan_change={"profile_id": "\u0085\u3000"},
        request_change={"profile_id": "\u0085\u3000"}, rehash=True)
    add("wrong-version", plan_change={"version": "other"})
    add("nonmapping-policy", plan_change={"model_access": []}, rehash=True)
    add("request-extra", request_change={"approved": True})
    add("plan-extra", plan_change={"approved": True})
    add("wrong-request-digest", plan_change={"request_digest": "sha256:" + "0" * 64})
    add("wrong-plan-digest", plan_change={"plan_digest": "sha256:" + "0" * 64})
    add("capability-is-data", plan_change={
        "native_capability_revision": {"opaque": [True, 3]},
    }, rehash=True)
    add("request-float-revision", request_change={"expected_revision": 1.0})
    add("plan-float-data", plan_change={"native_capability_revision": 1.5})
    for field in request:
        submitted, prepared = deepcopy(request), deepcopy(plan)
        del submitted[field]
        result.append((f"missing-request-{field}", submitted, prepared))
    for field in plan:
        submitted, prepared = deepcopy(request), deepcopy(plan)
        del prepared[field]
        result.append((f"missing-plan-{field}", submitted, prepared))
    return result


def main() -> None:
    """Print observations and all actually imported repository source hashes."""
    observations = []
    for name, request, plan in cases():
        try:
            actual = model_access_execute_payload(request, plan)
            outcome = {"status": "ok", "value": actual}
        except ValueError as error:
            outcome = {
                "status": "error", "class": type(error).__name__, "message": str(error),
            }
        observations.append({
            "name": name, "request": request, "plan": plan, "outcome": outcome,
        })
    paths = {Path(__file__).resolve()}
    for module in tuple(sys.modules.values()):
        source = getattr(module, "__file__", None)
        if source and Path(source).resolve().is_relative_to(RUNTIME):
            paths.add(Path(source).resolve())
    sources = {
        str(path.relative_to(ROOT)): hashlib.sha256(path.read_bytes()).hexdigest()
        for path in sorted(paths)
    }
    print(json.dumps({
        "format": "tobkiri.model-access-effect.python.v1",
        "sources": sources, "cases": observations,
    }, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
