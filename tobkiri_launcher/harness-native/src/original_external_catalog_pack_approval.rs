//! Read the original optional Pack's signed approval, under the Setup owner.
use super::external_catalog_control_revision::approval_revision;
use super::*;
use crate::original_authority::io::with_existing_store_async;
use tobkiri_canon::{Digest, verify_seal_hex};

const STAGE: OriginalAuthorityStage = OriginalAuthorityStage::Source;
const MISMATCH: &str = "core_runtime.pack_control_v4.PackControlDigestMismatch";
const CONFLICT: &str = "core_runtime.pack_control_v4.PackControlConflict";
const UNAVAILABLE: &str = "core_runtime.pack_control_v4.PackControlUnavailable";
const UNAPPROVED: &str = "core_runtime.pack_control_v4.PackControlUnapproved";

pub(super) struct ApprovalBinding<'a> {
    pub(super) profile_id: &'a str,
    pub(super) pack_id: &'a str,
    pub(super) catalog_revision: &'a Digest,
    pub(super) record_digest: &'a Digest,
}

pub(super) enum ReceiptReview {
    Superseded,
    Current(CurrentReceipt),
}

pub(super) struct CurrentReceipt {
    revision: Digest,
    content_digest: Option<Digest>,
}

pub(super) fn read_approval<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    user_data: &Path,
    binding: ApprovalBinding<'_>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<ReceiptReview> {
    let _paths = op.reserve(
        STAGE,
        user_data
            .as_os_str()
            .len()
            .saturating_add(binding.profile_id.len())
            .saturating_add(binding.pack_id.len())
            .saturating_mul(8)
            .saturating_add(512),
    )?;
    let control = user_data.join("pack_control");
    let approvals = control.join("approvals").join(binding.profile_id);
    let absent = || raw(UNAPPROVED, "approval_required");
    op.check(STAGE)?;
    match fs::symlink_metadata(&approvals) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(absent()),
        Err(error) => return Err(raw_io(error, None)),
        Ok(_) => {}
    }
    let directory = Directory::capture(op, &approvals, false).map_err(unreadable)?;
    let name = format!("{}.json", binding.pack_id);
    let bytes = directory
        .read_bounded(op, &name, MAX_BYTES)
        .map_err(|error| {
            if error.class == "builtins.FileNotFoundError" {
                absent()
            } else {
                unreadable(error)
            }
        })?;
    let receipt = json::decode(&bytes, op).map_err(unreadable)?;
    if receipt.entries(receipt.root).is_none() {
        return Err(raw(MISMATCH, "approval_invalid"));
    }
    if receipt
        .get(receipt.root, "revoked")
        .is_some_and(|id| matches!(receipt.node(id), Node::Scalar(CanonValue::Bool(true))))
    {
        return Err(raw(CONFLICT, "approval_revoked"));
    }
    let key_store = Directory::capture(op, &control, false).map_err(authority_unavailable)?;
    let key = key_store
        .read_private_bounded(op, ".authority_key", 4096)
        .map_err(authority_unavailable)?;
    let invalid_key = || raw(UNAVAILABLE, "approval_authority_unavailable");
    let key_text = std::str::from_utf8(&key)
        .map_err(|_| invalid_key())?
        .trim_matches(python_whitespace);
    if key_text.chars().count() < 32 {
        return Err(invalid_key());
    }
    let signed = json::canonical_subtree(&receipt, receipt.root, Some("signature"), op, budget)?;
    charge(op, budget, signed.len())?;
    let invalid_signature = || raw(MISMATCH, "approval_signature_invalid");
    let mut signature = [0; 64];
    let Some(Node::String(signature_text)) = receipt
        .get(receipt.root, "signature")
        .map(|id| receipt.node(id))
    else {
        return Err(invalid_signature());
    };
    if signature_text.0.len() != signature.len() {
        return Err(invalid_signature());
    }
    for (byte, &point) in signature.iter_mut().zip(&signature_text.0) {
        *byte = u8::try_from(point).map_err(|_| invalid_signature())?;
    }
    let signature = std::str::from_utf8(&signature).map_err(|_| invalid_signature())?;
    verify_seal_hex(&signed, signature, key_text.as_bytes()).map_err(|_| invalid_signature())?;
    drop(key);
    drop(signed);

    // The original skips a receipt only after its signature verifies and an
    // expected binding differs. Other failures stop review in their order.
    let field_matches = |field: &str, text: &str| {
        receipt
            .get(receipt.root, field)
            .is_some_and(|id| receipt.string_is(id, text))
    };
    if ![
        ("version", "io.tobkiri.pack-approval.v4"),
        ("pack_id", binding.pack_id),
        ("owner", binding.pack_id),
        ("profile_id", binding.profile_id),
        ("workspace_id", binding.profile_id),
        ("catalog_revision", binding.catalog_revision.as_str()),
        ("artifact_digest", binding.record_digest.as_str()),
    ]
    .into_iter()
    .all(|(field, text)| field_matches(field, text))
    {
        return Ok(ReceiptReview::Superseded);
    }
    let revision = approval_revision(op, &receipt, budget)?;
    if !field_matches("approval_revision", revision.as_str()) {
        return Err(raw(MISMATCH, "approval_revision_invalid"));
    }
    Ok(ReceiptReview::Current(CurrentReceipt {
        revision,
        content_digest: receipt
            .get(receipt.root, "content_digest")
            .and_then(|node| parse_content_digest(receipt.node(node))),
    }))
}

fn parse_content_digest(node: &Node) -> Option<Digest> {
    let Node::String(text) = node else {
        return None;
    };
    let mut bytes = [0; 71];
    if text.0.len() != bytes.len() {
        return None;
    }
    for (byte, &point) in bytes.iter_mut().zip(&text.0) {
        *byte = u8::try_from(point).ok()?;
    }
    Digest::parse(std::str::from_utf8(&bytes).ok()?).ok()
}

impl CurrentReceipt {
    pub(super) async fn verify_current<S: OriginalAuthorityOwner>(
        self,
        op: &Operation<'_, S>,
        user_data: &Path,
        content: impl FnOnce() -> Result<Digest>,
    ) -> Result<()> {
        let revoked = with_existing_store_async(op, user_data, async |store| {
            let database = store.connection(STAGE)?;
            let rows = database.query(
                "SELECT 1 FROM revocations WHERE (target_kind='approval' AND target_id=?) OR target_kind='global' LIMIT 1",
                [self.revision.as_str()],
            );
            database.complete(rows.map(|rows| !rows.rows.is_empty()))
        }).await.map_err(authority_unavailable)?;
        if revoked {
            return Err(raw(CONFLICT, "approval_revoked"));
        }
        let current = content()?;
        if self.content_digest.as_ref() != Some(&current) {
            return Err(raw(MISMATCH, "hash_mismatch"));
        }
        Ok(())
    }
}

fn unreadable(error: OriginalAuthorityError) -> OriginalAuthorityError {
    wrap("approval_unreadable", error)
}

fn authority_unavailable(error: OriginalAuthorityError) -> OriginalAuthorityError {
    wrap("approval_authority_unavailable", error)
}

fn wrap(message: &'static str, error: OriginalAuthorityError) -> OriginalAuthorityError {
    if error.stage == OriginalAuthorityStage::Close
        || matches!(
            error.cause.as_ref(),
            Some(
                OriginalAuthorityCause::Capacity
                    | OriginalAuthorityCause::Cancelled
                    | OriginalAuthorityCause::Deadline
            )
        )
    {
        return error;
    }
    caused(raw(UNAVAILABLE, message), error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::original_authority::definitions::tests::{
        operation, with_setup_source, with_source,
    };
    use crate::original_authority::io::with_registered_store_async;
    use hmac::{Hmac, Mac};
    use serde_json::{Value, json};
    use std::os::unix::fs::PermissionsExt;

    const KEY: &str = "synthetic-receipt-test-key-not-for-production";

    fn sign(receipt: &mut Value) -> Vec<u8> {
        receipt.as_object_mut().unwrap().remove("signature");
        receipt.sort_all_objects();
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(KEY.as_bytes()).unwrap();
        mac.update(&serde_json::to_vec(receipt).unwrap());
        let signature = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        receipt["signature"] = json!(signature);
        serde_json::to_vec(receipt).unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn optional_receipt_only_skips_a_verified_binding_mismatch() {
        with_source(|source, review, cancellation, budget| {
            let op = operation(review, source, cancellation);
            let catalog = Digest::hash(b"catalog");
            let record = Digest::hash(b"record");
            let read = || {
                read_approval(
                    &op,
                    &source.root,
                    ApprovalBinding {
                        profile_id: "defaults",
                        pack_id: "optional",
                        catalog_revision: &catalog,
                        record_digest: &record,
                    },
                    budget,
                )
            };
            let control = source.root.join("pack_control");
            let approvals = control.join("approvals/defaults");
            assert_eq!(read().err().unwrap().message, "approval_required");
            assert!(!control.exists());
            fs::create_dir_all(&approvals).unwrap();
            let receipt_path = approvals.join("optional.json");
            let key = control.join(".authority_key");
            fs::write(&receipt_path, br#"{"revoked":true}"#).unwrap();
            assert_eq!(read().err().unwrap().message, "approval_revoked");
            fs::write(&receipt_path, br#"{"revoked":1}"#).unwrap();
            assert_eq!(
                read().err().unwrap().message,
                "approval_authority_unavailable"
            );
            assert!(!key.exists());

            fs::write(&key, format!(" \n{KEY}\r\n")).unwrap();
            fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                read().err().unwrap().message,
                "approval_authority_unavailable"
            );
            fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();

            let mut stale = json!({"catalog_revision":"previous", "extension":"保持"});
            fs::write(&receipt_path, sign(&mut stale)).unwrap();
            assert!(matches!(read().unwrap(), ReceiptReview::Superseded));
            stale["extension"] = json!("modified");
            fs::write(&receipt_path, serde_json::to_vec(&stale).unwrap()).unwrap();
            assert_eq!(read().err().unwrap().message, "approval_signature_invalid");
            assert!(!source.root.join("authority").exists());
            assert!(review.receipt().verified());
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn current_optional_receipt_uses_original_revision_and_read_only_revocation() {
        with_setup_source(|source, review, cancellation, budget| {
            use recovery_workspace::ready_test;

            let op = operation(review, source, cancellation);
            let catalog = Digest::hash(b"catalog");
            let record = Digest::hash(b"record");
            let content = Digest::hash(b"content");
            let control = source.root.join("pack_control");
            let approvals = control.join("approvals/defaults");
            fs::create_dir_all(&approvals).unwrap();
            let key = control.join(".authority_key");
            fs::write(&key, KEY).unwrap();
            fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
            let receipt_path = approvals.join("optional.json");
            let mut payload = json!({
                "artifact_digest": record.as_str(), "catalog_revision": catalog.as_str(),
                "content_digest": content.as_str(), "owner": "optional", "pack_id": "optional",
                "profile_id": "defaults", "workspace_id": "defaults"
            });
            payload.sort_all_objects();
            let revision = Digest::hash(serde_json::to_vec(&payload).unwrap().as_slice());
            payload["version"] = json!("io.tobkiri.pack-approval.v4");
            payload["captured_profile_revision"] = json!("unused-for-approval");
            payload["approval_nonce"] = Value::Null;
            payload["approval_revision"] = json!("wrong");
            fs::write(&receipt_path, sign(&mut payload)).unwrap();
            let read = || {
                read_approval(
                    &op,
                    &source.root,
                    ApprovalBinding {
                        profile_id: "defaults",
                        pack_id: "optional",
                        catalog_revision: &catalog,
                        record_digest: &record,
                    },
                    budget,
                )
            };
            assert_eq!(read().err().unwrap().message, "approval_revision_invalid");
            payload["approval_revision"] = json!(revision.as_str());
            let exact_bytes = sign(&mut payload);
            fs::write(&receipt_path, &exact_bytes).unwrap();
            let retained = || {
                let ReceiptReview::Current(receipt) = read().unwrap() else {
                    panic!("current receipt")
                };
                receipt
            };
            let current =
                || ready_test(retained().verify_current(&op, &source.root, || Ok(content.clone())));
            assert_eq!(
                current().unwrap_err().message,
                "approval_authority_unavailable"
            );
            assert!(!source.root.join("authority").exists());

            let insert = |kind: &str, target: &str| {
                ready_test(with_registered_store_async(
                    &op,
                    &source.root,
                    async |store| {
                        let database = store.connection(STAGE)?;
                        let result = database.execute(
                            "INSERT INTO revocations VALUES (?, ?, ?, 1, 'fixture', 0)",
                            [target, kind, target],
                        );
                        database.complete(result.map(drop))
                    },
                ))
                .unwrap()
            };
            insert("approval", "unrelated");
            let authority_inventory = || {
                let mut entries = fs::read_dir(source.root.join("authority"))
                    .unwrap()
                    .map(|entry| {
                        let entry = entry.unwrap();
                        let bytes = fs::read(entry.path()).unwrap();
                        (entry.file_name(), Digest::hash(&bytes))
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));
                entries
            };
            let before = authority_inventory();
            assert!(current().is_ok());
            assert_eq!(
                ready_test(retained().verify_current(&op, &source.root, || {
                    Ok(Digest::hash(b"content changed since the install check"))
                }))
                .unwrap_err()
                .message,
                "hash_mismatch"
            );
            assert_eq!(authority_inventory(), before);
            insert("approval", revision.as_str());
            assert_eq!(
                ready_test(retained().verify_current(&op, &source.root, || {
                    panic!("revoked approval must not reread Pack contents")
                }))
                .unwrap_err()
                .message,
                "approval_revoked"
            );
            insert("global", "global-fixture");
            let different_receipt = CurrentReceipt {
                revision: Digest::hash(b"different fixture revision"),
                content_digest: None,
            };
            assert_eq!(
                ready_test(
                    different_receipt.verify_current(&op, &source.root, || Ok(content.clone()))
                )
                .unwrap_err()
                .message,
                "approval_revoked"
            );
            assert_eq!(fs::read(&receipt_path).unwrap(), exact_bytes);
            assert!(review.receipt().verified());
        });
    }
}
