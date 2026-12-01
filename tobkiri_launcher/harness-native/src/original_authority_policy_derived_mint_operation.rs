//! Validate and mark the exact prepared Calculator operation and its captured route.

use super::super::text_at;
use super::{
    AUTHORIZATION_KIND, Digest, Document, INVALID, Object, OriginalAuthorityOwner, ParseScratch,
    Result, Store, as_object, denied, digest, get_object, get_text, get_value, json,
    mutable_object, numeric_cmp, object, required_text, schema, stored_value, text, valid_integer,
};
use tobkiri_canon::CanonValue;

const CONTRACT: &str = "tobkiri.service.tool.local.operation.v1";
const CALCULATOR: &str = "rumi_default_tools_pack.calculator-evaluate";

pub(super) fn check_operation(operation: &Object) -> Result<()> {
    const KEYS: [&str; 7] = [
        "prepared_snapshot",
        "context",
        "scope",
        "contract",
        "operation",
        "operation_class",
        "workspace_root",
    ];
    if operation.len() != KEYS.len() || KEYS.iter().any(|key| !operation.contains_key(*key)) {
        return Err(denied(INVALID));
    }
    let context = get_object(operation, "context")?;
    let scope = get_object(operation, "scope")?;
    let dimensions = get_object(scope, "dimensions")?;
    let request = get_text(context, "request_digest")?;
    if !schema::valid_digest(request)
        || get_text(scope, "capability")? != "operation.invoke"
        || get_text(operation, "operation")? != CALCULATOR
        || get_text(operation, "contract")? != CONTRACT
        // The release route is privileged. The original integration fixture
        // has a read-only Calculator, which must bind its own captured class.
        || !matches!(get_text(operation, "operation_class")?, "read" | "privileged")
        || get_value(dimensions, "operation")? != &singleton(CALCULATOR)
        || get_value(dimensions, "contract")? != &singleton(CONTRACT)
        || get_text(scope, "exact_request_digest")? != request
        || get_text(context, "effect_digest")? != digest(get_value(operation, "scope")?)?.as_str()
    {
        return Err(denied(INVALID));
    }
    if dimensions.contains_key("authorization_kind")
        || dimensions.contains_key("policy_derivation_id")
    {
        return Err(denied("Host settlement scope markers already present"));
    }
    Ok(())
}

pub(super) fn check_prepared(
    snapshot: &Object,
    context: &Object,
    caller: &Digest,
    target: &Digest,
    operation_class: &str,
) -> Result<()> {
    let fingerprint = get_object(snapshot, "context_fingerprint")?;
    let binding = get_object(snapshot, "binding_fingerprint")?;
    let payload = get_object(snapshot, "normalized_payload")?;
    let args = get_object(payload, "arguments")?;
    let operation = get_object(binding, "operation")?;
    if get_text(snapshot, "schema")? != "tobkiri.prepared-invocation.v1"
        || get_text(snapshot, "contract_id")? != CONTRACT
        || get_text(snapshot, "operation_id")? != CALCULATOR
        || get_text(fingerprint, "caller_principal")? != caller.as_str()
        || get_text(binding, "target_principal")? != target.as_str()
        || get_text(operation, "effect_class")? != operation_class
        || get_text(payload, "tool_id")? != "calculator"
        || get_text(payload, "tool_call_id")?.is_empty()
        || payload.len() != 3
        || args.len() != 1
        || get_text(args, "expression")?.is_empty()
        || get_value(snapshot, "contract_version")? != get_value(operation, "contract_version")?
    {
        return Err(denied(INVALID));
    }
    for field in [
        "request_id",
        "profile_id",
        "activation_id",
        "activation_digest",
        "plan_digest",
        "profile_authority_digest",
        "security_epoch",
        "fencing_token",
        "caller_session_id",
        "target_domain_id",
        "target_boot_epoch",
    ] {
        if get_value(fingerprint, field)? != get_value(context, field)? {
            return Err(denied("prepared invocation context changed"));
        }
    }
    let request = object([
        ("request_id", get_value(context, "request_id")?.clone()),
        (
            "profile_revision",
            get_value(fingerprint, "profile_revision")?.clone(),
        ),
        (
            "activation_digest",
            get_value(context, "activation_digest")?.clone(),
        ),
        ("plan_digest", get_value(context, "plan_digest")?.clone()),
        ("target", text(target.as_str())),
        ("contract_id", text(CONTRACT)),
        (
            "contract_version",
            get_value(snapshot, "contract_version")?.clone(),
        ),
        ("operation_id", text(CALCULATOR)),
        (
            "payload",
            get_value(snapshot, "normalized_payload")?.clone(),
        ),
        (
            "idempotency_key",
            get_value(snapshot, "idempotency_key")?.clone(),
        ),
    ]);
    if digest(&request)?.as_str() != get_text(snapshot, "request_digest")? {
        return Err(denied("prepared invocation request digest changed"));
    }
    Ok(())
}

pub(super) fn apply_markers(operation: &mut Object, id: &str) -> Result<()> {
    let scope = operation.get_mut("scope").ok_or_else(|| denied(INVALID))?;
    let dimensions = mutable_object(scope)?
        .get_mut("dimensions")
        .ok_or_else(|| denied(INVALID))?;
    let dimensions = mutable_object(dimensions)?;
    dimensions.insert("authorization_kind".into(), singleton(AUTHORIZATION_KIND));
    dimensions.insert("policy_derivation_id".into(), singleton(id));
    let effect_digest = digest(scope)?;
    let context = operation
        .get_mut("context")
        .ok_or_else(|| denied(INVALID))?;
    mutable_object(context)?.insert("effect_digest".into(), text(effect_digest.as_str()));
    Ok(())
}

pub(super) fn operation_digest(operation: &Object) -> Result<Digest> {
    let mut binding = Object::new();
    for (native, original) in [
        ("snapshot", "prepared_snapshot"),
        ("context", "context"),
        ("scope", "scope"),
        ("contract", "contract"),
        ("operation", "operation"),
        ("class", "operation_class"),
        ("workspace", "workspace_root"),
    ] {
        binding.insert(native.into(), get_value(operation, original)?.clone());
    }
    digest(&CanonValue::Obj(binding))
}

pub(super) struct RouteMatch<'a> {
    pub(super) caller: &'a Digest,
    pub(super) target: &'a Digest,
    pub(super) caller_lineage: &'a CanonValue,
    pub(super) ceiling: &'a Object,
}

pub(super) fn check_captured_route<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    scratch: &ParseScratch<'_>,
    selection: &Document,
    capture: usize,
    operation: &Object,
    route: RouteMatch<'_>,
) -> Result<()> {
    let boundary = selection
        .get(capture, "delegation_boundary")
        .ok_or_else(|| denied("native policy capture malformed"))?;
    let routes = selection
        .get(boundary, "routes")
        .ok_or_else(|| denied("native policy capture malformed"))?;
    let json::Node::Array(routes) = selection.node(routes) else {
        return Err(denied("native policy capture malformed"));
    };
    let context = get_object(operation, "context")?;
    let target = get_object(context, "target")?;
    let fields = [
        ("contract", get_value(operation, "contract")?),
        ("operation", get_value(operation, "operation")?),
        ("operation_class", get_value(operation, "operation_class")?),
        ("ancestor_chain", get_value(context, "call_chain")?),
        (
            "artifact_digest",
            get_value(target, "parent_artifact_digest")?,
        ),
        (
            "implementation_digest",
            get_value(target, "function_implementation_digest")?,
        ),
    ];
    let mut matched = false;
    for &node in routes {
        if !text_at(selection, node, &["caller_principal_id"])
            .is_some_and(|value| value.is(route.caller.as_str()))
            || !text_at(selection, node, &["target_principal_id"])
                .is_some_and(|value| value.is(route.target.as_str()))
        {
            continue;
        }
        let mut same = true;
        for (field, expected) in fields {
            same &= &stored_value(store, scratch, selection, node, field)? == expected;
        }
        if !same {
            continue;
        }
        let ceiling = stored_value(store, scratch, selection, node, "ceiling")?;
        if !scope_subset(route.ceiling, as_object(&ceiling)?)? {
            continue;
        }
        if matched {
            return Err(denied("derived operation has no exact native ceiling"));
        }
        let lineage = match text_at(selection, node, &["caller_publisher_lineage"]) {
            Some(value) if !value.0.is_empty() => value,
            _ => required_text(selection, capture, "caller_lineage")?,
        };
        if !matches!(route.caller_lineage, CanonValue::Str(expected) if lineage.is(expected)) {
            return Err(denied("native finite caller publisher lineage changed"));
        }
        matched = true;
    }
    if !matched {
        return Err(denied("derived operation has no exact native ceiling"));
    }
    Ok(())
}

pub(super) fn scope_subset(request: &Object, ceiling: &Object) -> Result<bool> {
    if get_value(request, "capability")? != get_value(ceiling, "capability")?
        || get_value(request, "semantics_digest")? != get_value(ceiling, "semantics_digest")?
        || (get_value(ceiling, "exact_request_digest")? != &CanonValue::Null
            && get_value(request, "exact_request_digest")?
                != get_value(ceiling, "exact_request_digest")?)
        || get_value(ceiling, "opaque")? != get_value(request, "opaque")?
    {
        return Ok(false);
    }
    let request_dims = get_object(request, "dimensions")?;
    let wildcard = singleton("*");
    for (name, limit) in get_object(ceiling, "dimensions")? {
        let CanonValue::Arr(allowed) = limit else {
            return Err(denied(INVALID));
        };
        if limit != &wildcard
            && !matches!(request_dims.get(name), Some(CanonValue::Arr(values))
                if values.iter().all(|value| allowed.contains(value)))
        {
            return Ok(false);
        }
    }
    let request_quotas = get_object(request, "quotas")?;
    for (name, limit) in get_object(ceiling, "quotas")? {
        if !valid_integer(limit)
            || !request_quotas
                .get(name)
                .is_some_and(|value| valid_integer(value) && !numeric_cmp(value, limit).is_gt())
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn singleton(value: &str) -> CanonValue {
    CanonValue::Arr(vec![text(value)])
}
