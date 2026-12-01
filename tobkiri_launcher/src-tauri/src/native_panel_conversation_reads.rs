//! Two reviewed Shell reads, using the admitted Session and original owner.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use tauri::Manager;
use tobkiri_core::{AllocationBudget, CoreBuffer, CoreValue, NativeArtifactError};
use tobkiri_harness_native::{OriginalConversationReadSelection, OriginalProfileRegistry};
use tobkiri_launcher_panel_auth::{
    AuthorizedContractRead, PanelAuthBinding, PanelHttpSession, ProfileReadError, ProfileReadReply,
};

use super::super::{
    core_session::ShellRegistryRead,
    launch_metadata::{reacquire_conversation_list_pack, reacquire_conversation_read_pack},
    ConversationReadCaller, NativeRuntimeState, VerifiedRegistryLaunch,
};
use super::{
    read_panel_capture, require_bundled_ui_owner, run_panel_capture, BundledProfileHost,
    BundledUiAsset,
};
use crate::{
    frontend_entry::FrontendReadRoute, host_contract::ExecutionProfileIdentity, AppConfig,
};

const DATA_LIMIT: usize = 1024 * 1024;
const PREFIX: &[u8] = br#"{"success":true,"data":"#;
const SUFFIX: &[u8] = br#","error":null}"#;
// The original resource operation's 30-second default includes capture,
// read, projection and final capture. The mounted Wasm call independently
// retains its selected 10-second wall limit within this deadline.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadKind {
    List,
    Get,
}

/// UI declarations select only these exact original targets; they grant no IO.
pub(super) fn supported_route(path: &str, route: &FrontendReadRoute) -> Option<ReadKind> {
    let target = &route.target;
    if !OriginalConversationReadSelection::matches_frontend_target(
        &target.contract_id,
        &target.operation_id,
        &target.provider_id,
        &target.function_id,
    ) {
        return None;
    }
    match (
        path,
        route.presentation.as_str(),
        target.contribution_id.as_str(),
    ) {
        ("/api/chat/conversations", "conversation_list", "defaults.conversations.list")
            if target.allowed_payload_keys.is_empty() =>
        {
            Some(ReadKind::List)
        }
        ("/api/chat/conversation", "conversation_record", "defaults.conversations.get")
            if target.allowed_payload_keys == ["conversation_id"] =>
        {
            Some(ReadKind::Get)
        }
        _ => None,
    }
}

fn require_scope(
    expected: &ExecutionProfileIdentity,
    catalog: &str,
    proof: &VerifiedRegistryLaunch,
    binding: &PanelAuthBinding,
) -> Result<()> {
    let captured = PanelAuthBinding::new(
        proof.identity.profile_id.clone(),
        proof.identity.profile_revision.clone(),
        proof.identity.activation_id.clone(),
        proof.identity.plan_digest.clone(),
        proof.security_epoch,
    )?;
    ensure!(
        proof.identity.matches(expected)
            && proof.catalog_revision == catalog
            && &captured == binding,
        "panel Registry capture changed"
    );
    Ok(())
}

fn payload_id(
    kind: ReadKind,
    query: &BTreeMap<String, String>,
) -> Result<Option<String>, ProfileReadError> {
    match kind {
        ReadKind::List if query.is_empty() => Ok(None),
        ReadKind::Get if query.len() == 1 => {
            let id = query
                .get("conversation_id")
                .ok_or(ProfileReadError::InvalidPayload)?;
            if id
                .trim_matches(|ch: char| {
                    ch.is_whitespace() || matches!(ch, '\u{001c}'..='\u{001f}')
                })
                .is_empty()
            {
                return Err(ProfileReadError::InvalidPayload);
            }
            Ok(Some(id.clone()))
        }
        _ => Err(ProfileReadError::InvalidPayload),
    }
}

/// Preserve the guest's optional display proof as opaque JSON, including numbers.
fn http_body(output: &[u8], budget: &Arc<dyn AllocationBudget>) -> Result<CoreBuffer> {
    let output = CoreValue::parse_guest(output, budget)?;
    ensure!(
        output.object().is_some_and(|fields| fields.len() == 2),
        "Conversation display reply contains unsupported fields"
    );
    for field in ["owner_result", "presentation"] {
        let value = output
            .get_key(field)
            .context("Conversation display proof is unavailable")?;
        let raw = value
            .as_str()
            .context("Conversation display proof is invalid")?;
        ensure!(
            raw.len() <= DATA_LIMIT && raw.starts_with('{') && raw.ends_with('}'),
            "Conversation display proof exceeds its supported shape"
        );
        let parsed: &serde_json::value::RawValue = serde_json::from_str(raw)?;
        ensure!(
            parsed.get().starts_with('{'),
            "Conversation display data is not an object"
        );
    }
    let presentation = output.get_key("presentation").unwrap();
    let data = presentation.as_str().unwrap();
    let mut body = CoreBuffer::builder(budget, DATA_LIMIT + PREFIX.len() + SUFFIX.len());
    body.append(PREFIX)?;
    body.append(data.as_bytes())?;
    body.append(SUFFIX)?;
    Ok(body.finish()?)
}

fn owner_error(error: anyhow::Error) -> ProfileReadError {
    if let Some(NativeArtifactError::ConversationRegistry(source)) =
        error.downcast_ref::<NativeArtifactError>()
    {
        if source.downcast_ref::<std::str::Utf8Error>().is_some() {
            // The original owner's UnicodeDecodeError is a ValueError.
            return ProfileReadError::InvalidRequest;
        }
    }
    // A guest's arbitrary message or an unrelated Host error cannot mint this.
    if let Some(NativeArtifactError::ConversationRegistryRejected(rejection)) =
        error.downcast_ref::<NativeArtifactError>()
    {
        if matches!(rejection.code(), "invalid" | "not-found") {
            return ProfileReadError::InvalidRequest;
        }
    }
    ProfileReadError::Unavailable
}

pub(super) async fn read(
    host: &BundledProfileHost,
    read: AuthorizedContractRead<'_>,
    session: &PanelHttpSession,
) -> Result<ProfileReadReply, ProfileReadError> {
    let selector = read.selector();
    let route = host
        .frontend_reads
        .as_ref()
        .and_then(|routes| routes.get(&selector.method, &selector.namespace, &selector.path))
        .ok_or(ProfileReadError::Unavailable)?;
    let kind = supported_route(&selector.path, route).ok_or(ProfileReadError::Unavailable)?;
    let binding = read.binding();
    if binding.contract_id != route.target.contract_id
        || binding.operation_id != route.target.operation_id
        || binding.allowed_keys != route.target.allowed_payload_keys
        || !binding.path_parameters.is_empty()
    {
        return Err(ProfileReadError::Stale);
    }
    let id = payload_id(kind, &selector.query)?;
    let proof = host
        .registry_source
        .clone()
        .ok_or(ProfileReadError::Unavailable)?;
    require_scope(&host.expected, &host.catalog, &proof, session.binding())
        .map_err(|_| ProfileReadError::Stale)?;
    let runtime = host
        .app
        .try_state::<NativeRuntimeState>()
        .ok_or(ProfileReadError::Unavailable)?
        .inner()
        .clone();
    let registry_read = || {
        id.as_deref()
            .map_or(ShellRegistryRead::ConversationList, |id| {
                ShellRegistryRead::Conversation { id }
            })
    };
    let presentation = runtime
        .core_registry_presentation(&proof, registry_read())
        .map_err(owner_error)?
        .ok_or(ProfileReadError::Unavailable)?;
    if !host.belongs_to(&presentation) {
        return Err(ProfileReadError::Stale);
    }
    let root = host
        .app
        .try_state::<AppConfig>()
        .ok_or(ProfileReadError::Unavailable)?
        .user_data_dir
        .clone();
    let authenticated = session.binding().clone();
    let expected_map = host.frontend_reads.clone();
    let expected = host.expected.clone();
    let catalog = host.catalog.clone();
    let owner = runtime.clone();
    let active_presentation = presentation.clone();
    let deadline = Instant::now() + READ_TIMEOUT;
    let outcome = run_panel_capture(
        &host.app,
        &host.expected,
        &host.catalog,
        deadline,
        async move |inspection, active, current, context| {
            ensure!(
                current == authenticated
                    && proof.identity.matches(&expected)
                    && proof.catalog_revision == catalog
                    && proof.security_epoch == current.security_epoch(),
                "panel conversation capture changed"
            );
            let check = || {
                context.check()?;
                ensure!(
                    owner.core_presentation_is_current(&active_presentation),
                    "panel Session retired"
                );
                Ok(())
            };
            check()?;
            inspection.with_source(|source| {
                require_bundled_ui_owner(&active, source.authority())?;
                ensure!(
                    source.authority().launch.frontend_reads == expected_map,
                    "panel Contract map changed"
                );
                Ok::<_, anyhow::Error>(())
            })??;
            let pack = match kind {
                ReadKind::List => {
                    reacquire_conversation_list_pack(inspection, &proof, true, check)?
                }
                ReadKind::Get => reacquire_conversation_read_pack(
                    inspection,
                    &proof,
                    ConversationReadCaller::Shell,
                    check,
                )?,
            };
            check()?;
            let document = inspection
                .read_legacy_conversation_document(
                    &root,
                    &expected.profile_id,
                    OriginalProfileRegistry::Conversation.directory(),
                )
                .await?;
            check()?;
            let read = id
                .as_deref()
                .map_or(ShellRegistryRead::ConversationList, |id| {
                    ShellRegistryRead::Conversation { id }
                });
            let mounted = active_presentation
                .mounted_ui()
                .context("panel Session is unavailable")?;
            let output = mounted
                .read_registry(
                    read,
                    context.invocation,
                    &pack.hash,
                    &expected.profile_id,
                    document.text()?,
                    deadline,
                    context.cancellation,
                )
                .await?;
            check()?;
            http_body(output.as_bytes(), inspection.allocation_budget()?)
        },
    )
    .await;
    let current = read_panel_capture(&host.app, &host.expected, &host.catalog, deadline)
        .await
        .map_err(|_| ProfileReadError::Stale)?;
    if &current != session.binding()
        || !host.belongs_to(&presentation)
        || !runtime.core_presentation_is_current(&presentation)
    {
        return Err(ProfileReadError::Stale);
    }
    let body = outcome.map_err(owner_error)?;
    Ok(ProfileReadReply::json_owner(BundledUiAsset(body)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend_entry::VerifiedFrontendReads;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tobkiri_core::{AllocationError, AllocationRequest};

    #[derive(Default)]
    struct Budget(AtomicU64);
    impl AllocationBudget for Budget {
        fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
            self.0.fetch_add(request.bytes, Ordering::SeqCst);
            Ok(())
        }
        fn release(&self, bytes: u64) {
            self.0.fetch_sub(bytes, Ordering::SeqCst);
        }
    }

    fn map() -> serde_json::Value {
        serde_json::from_str(include_str!("../../../tobkiri_runtime/ecosystem/defaultspack/defaultspack/frontend_contract_map.v4.json")).unwrap()
    }

    #[test]
    fn panel_conversation_reads_select_only_the_two_reviewed_singleton_targets() {
        let map = map();
        let reads = VerifiedFrontendReads::resolve(&map, "defaultspack").unwrap();
        let selected: Vec<_> = map["routes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| {
                let path = row["path"].as_str()?;
                let route = reads.get(row["method"].as_str()?, "defaultspack", path)?;
                supported_route(path, route).map(|kind| (path, kind))
            })
            .collect();
        assert_eq!(
            selected,
            [
                ("/api/chat/conversations", ReadKind::List),
                ("/api/chat/conversation", ReadKind::Get)
            ]
        );
        let path = "/api/chat/conversations";
        let original = reads.get("GET", "defaultspack", path).unwrap();
        assert!(reads.get("GET", "other", path).is_none());
        assert!(reads.get("POST", "defaultspack", path).is_none());
        for field in 0..7 {
            let mut changed = original.clone();
            match field {
                0 => changed.presentation.push_str(".changed"),
                1 => changed.target.contribution_id.push_str(".changed"),
                2 => changed.target.contract_id.push_str(".changed"),
                3 => changed.target.operation_id.push_str(".changed"),
                4 => changed.target.provider_id.push_str(".changed"),
                5 => changed.target.function_id.push_str(".changed"),
                _ => changed.target.allowed_payload_keys.push("approved".into()),
            }
            assert!(supported_route(path, &changed).is_none());
        }
        let mut multiple = map.clone();
        let row = multiple["routes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["path"] == path)
            .unwrap();
        let target = row["targets"][0].clone();
        row["targets"].as_array_mut().unwrap().push(target);
        assert!(VerifiedFrontendReads::resolve(&multiple, "defaultspack")
            .unwrap()
            .get("GET", "defaultspack", path)
            .is_none());
    }

    #[test]
    fn panel_conversation_payload_matches_original_normalization_without_rewriting_ids() {
        assert_eq!(payload_id(ReadKind::List, &BTreeMap::new()), Ok(None));
        assert_eq!(
            payload_id(ReadKind::Get, &BTreeMap::new()),
            Err(ProfileReadError::InvalidPayload)
        );
        for id in ["", " \t\n", "\u{001c}\u{001f}", "\u{0085}"] {
            assert_eq!(
                payload_id(
                    ReadKind::Get,
                    &BTreeMap::from([("conversation_id".into(), id.into())])
                ),
                Err(ProfileReadError::InvalidPayload)
            );
        }
        let query = BTreeMap::from([("conversation_id".into(), " original:id ".into())]);
        assert_eq!(
            payload_id(ReadKind::Get, &query),
            Ok(Some(" original:id ".into()))
        );
        assert_eq!(
            payload_id(ReadKind::List, &query),
            Err(ProfileReadError::InvalidPayload)
        );
        let mut extra = query;
        extra.insert("approved".into(), "true".into());
        assert_eq!(
            payload_id(ReadKind::Get, &extra),
            Err(ProfileReadError::InvalidPayload)
        );
    }

    #[test]
    fn panel_conversation_scope_binds_identity_catalog_and_capture_epoch() {
        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision".into(),
            activation_id: "activation:a".into(),
            plan_digest: "plan".into(),
        };
        let mut proof =
            VerifiedRegistryLaunch::test_conversation_list_proof(identity.clone(), "catalog");
        proof.security_epoch = 7;
        let binding = PanelAuthBinding::new(
            identity.profile_id.clone(),
            identity.profile_revision.clone(),
            identity.activation_id.clone(),
            identity.plan_digest.clone(),
            7,
        )
        .unwrap();
        assert!(require_scope(&identity, "catalog", &proof, &binding).is_ok());
        assert!(require_scope(&identity, "other", &proof, &binding).is_err());
        for field in 0..5 {
            let mut changed = proof.clone();
            match field {
                0 => changed.identity.profile_id.push('x'),
                1 => changed.identity.profile_revision.push('x'),
                2 => changed.identity.activation_id.push('x'),
                3 => changed.identity.plan_digest.push('x'),
                _ => changed.security_epoch += 1,
            }
            assert!(require_scope(&identity, "catalog", &changed, &binding).is_err());
        }
    }

    #[test]
    fn panel_conversation_host_cannot_adopt_a_replacement_with_the_same_profile_identity() {
        // Identity equality deliberately holds across a physical Shell restart.
        // These are data scopes, never fabricated grants or Session authority.
        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision".into(),
            activation_id: "activation:a".into(),
            plan_digest: "plan".into(),
        };
        let original = Arc::new(identity.clone());
        let replacement = Arc::new(identity);
        assert_eq!(original, replacement);
        let capture = Arc::downgrade(&original);
        assert!(super::super::same_presentation(&capture, original.as_ref()));
        assert!(!super::super::same_presentation(
            &capture,
            replacement.as_ref()
        ));
        drop(original);
        assert!(capture.upgrade().is_none());
        assert!(!super::super::same_presentation(
            &capture,
            replacement.as_ref()
        ));
    }

    #[test]
    fn panel_conversation_http_envelope_preserves_prepaid_opaque_presentation() {
        let tracked = Arc::new(Budget::default());
        let budget: Arc<dyn AllocationBudget> = tracked.clone();
        let data = r#"{"number":9007199254740993,"wide":1.0000000000000001,"negative_zero":-0.0}"#;
        let wire =
            serde_json::to_vec(&serde_json::json!({"owner_result":"{}","presentation":data}))
                .unwrap();
        let body = http_body(&wire, &budget).unwrap();
        assert_eq!(
            body.as_bytes(),
            format!(r#"{{"success":true,"data":{data},"error":null}}"#).as_bytes()
        );
        assert!(tracked.0.load(Ordering::SeqCst) > 0);
        drop(body);
        assert_eq!(tracked.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn panel_conversation_requires_the_guest_display_proof_without_legacy_retry() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(Budget::default());
        for wire in [
            br#"{"owner_result":"{}"}"#.as_slice(),
            br#"{"presentation":"{}"}"#,
            br#"{"owner_result":"{}","presentation":{}}"#,
            br#"{"owner_result":"{}","presentation":"[]"}"#,
            br#"{"owner_result":"{}","presentation":"{invalid}"}"#,
            br#"{"owner_result":"{}","presentation":"{}","extra":"{}"}"#,
            br#"{"owner_result":"{}","presentation":"{},\"extra\":true,\"data\":{}"}"#,
        ] {
            assert!(http_body(wire, &budget).is_err());
        }
        for text in [
            "invalid",
            "not-found",
            "provider failure: invalid",
            "conversation store is invalid",
        ] {
            assert_eq!(
                owner_error(anyhow::anyhow!(text.to_owned())),
                ProfileReadError::Unavailable
            );
        }
        let invalid = vec![0xff];
        let utf8 = std::str::from_utf8(&invalid).unwrap_err();
        assert_eq!(
            owner_error(NativeArtifactError::ConversationRegistry(Box::new(utf8)).into()),
            ProfileReadError::InvalidRequest
        );
        assert_eq!(
            owner_error(
                NativeArtifactError::ConversationRegistry(Box::new(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied
                )))
                .into()
            ),
            ProfileReadError::Unavailable
        );
    }

    #[test]
    fn panel_conversation_read_deadline_includes_all_capture_work() {
        let manifest: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tobkiri_runtime/ecosystem/rumi_conversation_store_pack/executables.v4.json"
        ))
        .unwrap();
        fn resource_timeout(value: &serde_json::Value) -> Option<u64> {
            if value
                .get("operation_id")
                .and_then(serde_json::Value::as_str)
                == Some("rumi_conversation_store_pack.conversation-resource")
            {
                return value["timeout_default_ms"].as_u64();
            }
            match value {
                serde_json::Value::Object(fields) => fields.values().find_map(resource_timeout),
                serde_json::Value::Array(values) => values.iter().find_map(resource_timeout),
                _ => None,
            }
        }
        assert_eq!(
            READ_TIMEOUT.as_millis(),
            resource_timeout(&manifest).unwrap() as u128
        );
        assert!(READ_TIMEOUT < crate::preparation_budget::TIMEOUT);
    }
}
