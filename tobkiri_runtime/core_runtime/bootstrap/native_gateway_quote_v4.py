"""Route one admitted Gateway quote through its bounded result projector."""

from __future__ import annotations

from typing import Any, Callable, Mapping

from core_runtime.global_contract_dispatch import (
    GlobalContractClient,
    GlobalContractUnavailable,
)
from ecosystem.rumi_ai_gateway_pack.runtime import gateway, route_quote

_IDENTITY_FIELDS = (
    "model_id",
    "provider_instance_id",
    "catalog_provider_instance_id",
    "catalog_revision",
    "pricing_revision",
)


def project_gateway_quote(
    client: GlobalContractClient,
    payload: Mapping[str, Any],
    project: Callable[[Mapping[str, Any]], Mapping[str, Any] | None],
) -> Mapping[str, Any]:
    """Keep the original read-only resolution and exact Provider availability check."""
    route_quote._validate_quote_input(payload)
    profile, reference = route_quote._quote_model_reference(payload)
    if not (profile or reference):
        raise ValueError("AI route quote requires a model reference")
    readonly = GlobalContractClient(
        session=route_quote._ReadOnlyDispatch(client.session),
        allowed_contract_ids=client.allowed_contract_ids & route_quote._CONTRACTS,
        consumer_pack_id=client.consumer_pack_id,
        host_gateway_policy=client.host_gateway_policy,
    )
    if payload.get("delivery_mode", "buffered") == "incremental":
        role = "quote-stream"
        resolve = gateway.create_stream_operation(readonly)
        contract = gateway.STREAM_PROVIDER_CONTRACT
        operation = gateway.STREAM_PROVIDER_OPERATION
    else:
        role = "quote-generate"
        resolve = gateway.create_generate_operation(readonly)
        contract = gateway.GENERATE_PROVIDER_CONTRACT
        operation = gateway.GENERATE_PROVIDER_OPERATION
    resolved = resolve("resolve", {
        "messages": [dict(message) for message in payload["messages"]],
        **({"model_profile_id": profile} if profile else {"model_reference": reference}),
        **(
            {"requirements": dict(payload["requirements"])}
            if isinstance(payload.get("requirements"), Mapping) else {}
        ),
    })
    matches = [
        item for item in readonly.providers(contract)
        if item.get("provider_instance_id") == resolved.get("provider_instance_id")
        and item.get("operation_id") == operation
    ]
    if len(matches) != 1:
        raise GlobalContractUnavailable(
            "AI route quote selected provider operation is unavailable"
        )

    identity = {key: resolved[key] for key in _IDENTITY_FIELDS}
    if any(
        not isinstance(value, str)
        or len(value) > 512
        or (not value and key != "catalog_provider_instance_id")
        for key, value in identity.items()
    ):
        raise ValueError("AI route quote resolution is invalid")
    pricing = resolved.get("pricing")
    if not isinstance(pricing, Mapping):
        raise ValueError("AI route quote pricing is invalid")
    projected = project({
        "role": role,
        "value": {
            **identity,
            "pricing": {key: pricing.get(key) for key in ("input", "output", "currency")},
        },
    })
    if projected is None:
        # Reuse this turn's one resolved route when an older guest declines.
        binding = {
            **identity,
            "pricing": {
                "input": route_quote._quote_rate(pricing.get("input")),
                "output": route_quote._quote_rate(pricing.get("output")),
                "currency": route_quote._quote_currency(pricing.get("currency")),
                "unit": "usd_per_token",
            },
        }
        projected = {**binding, "route_binding": binding}
    return {"ready": True, **projected}
