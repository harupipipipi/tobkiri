"""Single-request provider registry process entrypoint."""

from __future__ import annotations

from contextlib import nullcontext
import json
import math
import sys
from typing import Any, Mapping

from core_runtime.host_provider_backend_v4 import (
    CapturedHostProviderV4,
    HostProviderCaptureContextV4,
    HostProviderContributionV4,
    HostProviderInvocationContextV4,
)
from ecosystem.rumi_provider_registry_pack.runtime.service import (
    ProviderRegistryService,
)
from ecosystem.rumi_provider_registry_pack.runtime.configuration import (
    CREDENTIAL_CONTRACT,
    EXECUTE_OPERATION,
    PREPARE_OPERATION,
    execute_configuration,
    prepare_configuration,
)
from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry


class ProviderRegistryHostFactoryV4:
    """Capture Profile-bound registry operations for authenticated Host dispatch."""

    def __init__(
        self, *, readonly: bool = True, configuration_phase: str | None = None,
    ) -> None:
        if configuration_phase not in {None, "prepare", "execute"}:
            raise ValueError("provider configuration phase is invalid")
        if configuration_phase is not None:
            readonly = False
        self.readonly = readonly
        self.function_id = (
            "rumi_provider_registry_pack.provider-registry."
            + ("resource" if readonly else "manage")
        )
        self.contract_id = (
            "tobkiri.resource.ai.provider.registry.v1" if readonly
            else "tobkiri.action.ai.provider.registry.manage.v1"
        )
        base_operation = (
            "rumi_provider_registry_pack.provider-registry-"
            + ("resource" if readonly else "manage")
        )
        self.operations = (
            frozenset({base_operation, base_operation + ".generate", base_operation + ".stream"})
            if readonly else frozenset({base_operation})
        )
        if configuration_phase is not None:
            self.function_id = "rumi_provider_registry_pack.provider-configure." + configuration_phase
            self.operations = frozenset({
                PREPARE_OPERATION if configuration_phase == "prepare" else EXECUTE_OPERATION,
            })

    def capture(
        self,
        context: HostProviderCaptureContextV4,
    ) -> CapturedHostProviderV4:
        """Bind the redacted registry service to exact resolved operations."""
        if (
            context.user_data_root is None
            or not context.profile_id
            or not context.provider_bindings
            or any(
            binding.function.function_id != self.function_id
            or binding.operation.contract_id != self.contract_id
            or binding.operation.operation_id not in self.operations
            for binding in context.provider_bindings
            )
        ):
            raise PermissionError("provider registry bindings are incomplete")
        service = ProviderRegistryService(user_data_root=context.user_data_root)
        credential_consumer = ""
        if EXECUTE_OPERATION in self.operations:
            # Bind the credential to the selected typed AI Provider contracts,
            # never to a client-supplied or hard-coded foreign Pack identity.
            owners = {
                contract: {
                    item.artifact.pack_id for item in context.catalog_bindings
                    if item.operation.contract_id == contract
                }
                for contract in (
                    "tobkiri.service.ai.provider.generate.v1",
                    "tobkiri.service.ai.provider.stream.v1",
                )
            }
            if any(len(items) != 1 for items in owners.values()):
                raise PermissionError("AI Provider credential owner is unavailable")
            selected = set.union(*owners.values())
            if len(selected) != 1:
                raise PermissionError("AI Provider credential owner is ambiguous")
            credential_consumer = next(iter(selected))

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if (
                operation_id not in self.operations
                or payload.get("profile_id", context.profile_id) != context.profile_id
            ):
                raise PermissionError("provider registry request binding is invalid")
            if not self.readonly and operation_id in {PREPARE_OPERATION, EXECUTE_OPERATION}:
                registry = ProviderRegistry(
                    context.profile_id, user_data_root=context.user_data_root,
                )
                if operation_id == PREPARE_OPERATION:
                    return prepare_configuration(
                        registry, payload, budget_port=getattr(context, "generation_budget_port", None),
                    )
                client = invocation.contract_client(
                    allowed_contract_ids=frozenset({CREDENTIAL_CONTRACT}),
                    consumer_pack_id="rumi_provider_registry_pack",
                    include_credentials=False,
                )
                borrow_publication = context.borrow_provider_configuration_publication
                publication_scope = (
                    borrow_publication(invocation)
                    if borrow_publication is not None else nullcontext(None)
                )
                with publication_scope as publication:
                    return execute_configuration(
                        registry, client, payload, consumer_pack_id=credential_consumer,
                        budget_port=getattr(context, "generation_budget_port", None),
                        publication_port=publication,
                    )
            if self.readonly:
                if set(payload) - {"profile_id"}:
                    raise PermissionError("provider registry read payload is invalid")
                snapshot = service.invoke("list", {"profile_id": context.profile_id})
                if operation_id == (
                    "rumi_provider_registry_pack.provider-registry-resource"
                ):
                    return _provider_connection_snapshot(snapshot)
                return snapshot
            action = payload.get("operation")
            if action == "save":
                fields = {"operation", "profile_id", "record", "expected_revision"}
                record = payload.get("record")
                if not isinstance(record, Mapping):
                    raise ValueError("provider registry record is required")
                if set(record) - {
                    "provider_instance_id", "adapter_id", "display_name",
                    "credential_handle", "endpoint", "enabled", "data_residency",
                    "metadata", "model_access",
                }:
                    raise PermissionError("provider registry record fields are invalid")
            elif action == "model_access.save":
                fields = {
                    "operation", "profile_id", "provider_instance_id",
                    "expected_revision", "model_access",
                }
                if not isinstance(payload.get("model_access"), Mapping):
                    raise ValueError("model access policy is required")
            elif action == "delete":
                fields = {
                    "operation", "profile_id", "provider_instance_id", "expected_revision",
                }
            else:
                raise PermissionError("provider registry mutation is not permitted")
            revision = payload.get("expected_revision")
            if (
                set(payload) - fields
                or type(revision) is not int
                or revision < 0
            ):
                raise PermissionError("provider registry mutation payload is invalid")
            return service.invoke(action, {**payload, "profile_id": context.profile_id})

        contributions = []
        for binding in context.provider_bindings:
            key = (
                binding.operation.contract_id,
                binding.operation.operation_id,
                binding.principal_ref.value,
            )
            domain_id = context.domain_ids.get(key)
            if domain_id is None:
                raise PermissionError("provider registry domain binding is unavailable")
            contributions.append(
                HostProviderContributionV4(
                    contract_id=binding.operation.contract_id,
                    contract_version=binding.operation.contract_version,
                    operation_id=binding.operation.operation_id,
                    principal_id=binding.principal_ref.value,
                    artifact_digest=binding.artifact.digest,
                    implementation_digest=binding.function.implementation_digest,
                    domain_id=domain_id,
                    invoke=invoke,
                )
            )
        return CapturedHostProviderV4(tuple(contributions), lambda: None)


def _provider_connection_snapshot(
    snapshot: Mapping[str, Any],
) -> dict[str, Any]:
    """Project UI-safe Provider identities and conservative readiness facts."""
    revision = snapshot.get("revision")
    providers = snapshot.get("providers")
    if type(revision) is not int or revision < 0 or not isinstance(providers, list):
        raise ValueError("provider registry snapshot is invalid")
    projected: list[dict[str, Any]] = []
    for item in providers:
        if not isinstance(item, Mapping):
            raise ValueError("provider registry record is invalid")
        provider_instance_id = item.get("provider_instance_id")
        display_name = item.get("display_name")
        enabled = item.get("enabled")
        credential_handle = item.get("credential_handle")
        adapter_id = item.get("adapter_id")
        evidence = item.get("health_evidence")
        evidence = evidence if isinstance(evidence, Mapping) else {}
        health_verified = evidence.get("verified") is True
        reachability = evidence.get("status")
        if not health_verified or reachability not in {
            "available", "unavailable",
        }:
            reachability = "unknown"
        observed_at = evidence.get("observed_at") if health_verified else None
        if (
            type(observed_at) not in (float, int)
            or not 0 <= observed_at <= 2**53 - 1
            or not math.isfinite(observed_at)
        ):
            observed_at = None
        else:
            # Pack v4 canonical values do not permit floats. Preserve an epoch
            # second conservatively before Broker serialization, not after it.
            observed_at = math.floor(observed_at)
        if (
            not isinstance(provider_instance_id, str)
            or not provider_instance_id
            or not isinstance(display_name, str)
            or not display_name
            or not isinstance(enabled, bool)
        ):
            raise ValueError("provider registry record is invalid")
        projected.append({
            "provider_instance_id": provider_instance_id,
            "display_name": display_name,
            "enabled": enabled,
            "credential_status": (
                "not_required"
                if adapter_id == "local-openai-compatible"
                and credential_handle is None
                else "configured"
                if isinstance(credential_handle, str) and credential_handle
                else "missing"
            ),
            "health_status": "verified" if health_verified else "unverified",
            "reachability": reachability,
            "observed_at": observed_at,
        })
        if isinstance(adapter_id, str) and adapter_id.strip():
            projected[-1]["adapter_id"] = adapter_id
        metadata = item.get("metadata")
        catalog_provider_id = (
            metadata.get("catalog_provider_id")
            if isinstance(metadata, Mapping) else None
        )
        if isinstance(catalog_provider_id, str) and catalog_provider_id:
            projected[-1]["catalog_provider_id"] = catalog_provider_id
    return {"revision": revision, "providers": projected}


HOST_PROVIDER_FACTORY = {
    factory.function_id: factory
    for factory in (
        ProviderRegistryHostFactoryV4(),
        ProviderRegistryHostFactoryV4(readonly=False),
        ProviderRegistryHostFactoryV4(configuration_phase="prepare"),
        ProviderRegistryHostFactoryV4(configuration_phase="execute"),
    )
}


def main() -> int:
    """Return a redacted, path-free result envelope."""
    try:
        request = json.loads(sys.stdin.read())
        if not isinstance(request, dict) or not isinstance(
            request.get("payload"), dict
        ):
            raise ValueError("request is invalid")
        value = ProviderRegistryService().invoke(
            str(request.get("operation") or ""), request["payload"]
        )
        response = {"status": "ok", "value": value}
        code = 0
    except PermissionError:
        response = {
            "status": "denied",
            "error_code": "denied",
            "diagnostics": ["provider registry request denied"],
        }
        code = 3
    except KeyError:
        response = {
            "status": "unavailable",
            "error_code": "unknown",
            "diagnostics": ["provider registry item is unknown"],
        }
        code = 2
    except Exception as exc:
        response = {
            "status": "unavailable",
            "error_code": type(exc).__name__,
            "diagnostics": [type(exc).__name__],
        }
        code = 2
    sys.stdout.write(json.dumps(response, ensure_ascii=False))
    return code


if __name__ == "__main__":
    raise SystemExit(main())
