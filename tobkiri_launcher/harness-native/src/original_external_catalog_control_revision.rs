//! Exact catalog and receipt digests used by the original Pack control paths.
use super::*;
use sha2::{Digest as _, Sha256};
use tobkiri_canon::Digest;

const STAGE: OriginalAuthorityStage = OriginalAuthorityStage::Source;

pub(super) fn control_catalog_revision<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    catalog: &ExternalPackRead,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<Digest>> {
    if catalog
        .inventory
        .as_ref()
        .is_some_and(|inventory| inventory.host_extension_pending)
    {
        return Ok(None);
    }
    let bundled = &catalog._bundled._catalog;
    let Some(Node::Array(records)) = bundled
        .get(bundled.root, "packs")
        .map(|id| bundled.node(id))
    else {
        return Err(OriginalAuthorityError::unavailable());
    };
    let _funding = op.reserve(
        STAGE,
        records.len().saturating_mul(size_of::<(&[u32], usize)>()),
    )?;
    let mut ordered = Vec::new();
    ordered.try_reserve_exact(records.len()).map_err(capacity)?;
    for &record in records {
        let Some(Node::String(id)) = bundled.get(record, "pack_id").map(|id| bundled.node(id))
        else {
            return Err(OriginalAuthorityError::unavailable());
        };
        ordered.push((trim_id(id), record));
    }
    charge(
        op,
        budget,
        ordered.len().saturating_mul(64 * usize::BITS as usize),
    )?;
    ordered.sort_unstable_by(|left, right| left.0.cmp(right.0));

    let mut digest = CanonicalDigest::default();
    digest.write(op, budget, b"{\"bundled\":{")?;
    for (index, (id, record)) in ordered.into_iter().enumerate() {
        if index != 0 {
            digest.write(op, budget, b",")?;
        }
        let id = bounded_id(id).expect("validated bundled Pack identifier");
        // Only the values in the bundled record map are part of the digest.
        json::validate_strict_subtree(bundled, record, op, 2)?;
        digest.member(op, budget, id.as_str())?;
        digest.value(op, budget, bundled, record, 2)?;
    }
    digest.write(op, budget, b"},\"external_normal_packs\":{")?;
    if let (Some(registry), Some(inventory)) = (&catalog._registry, &catalog.inventory) {
        let _funding = op.reserve(
            STAGE,
            inventory
                ._entries
                .len()
                .saturating_mul(size_of::<(&Text, &Text, usize)>()),
        )?;
        let mut versions = Vec::new();
        versions
            .try_reserve_exact(inventory._entries.len())
            .map_err(capacity)?;
        for pack in inventory._entries.iter() {
            let entry = pack._root.entry;
            versions.push((
                registry_text(registry, entry, "pack_id"),
                registry_text(registry, entry, "artifact_digest"),
                entry,
            ));
        }
        charge(
            op,
            budget,
            versions.len().saturating_mul(256 * usize::BITS as usize),
        )?;
        versions.sort_unstable_by(|left, right| (left.0, left.1).cmp(&(right.0, right.1)));
        versions.dedup_by(|left, right| left.0 == right.0 && left.1 == right.1);
        for (index, group) in versions
            .chunk_by(|left, right| left.0 == right.0)
            .enumerate()
        {
            if index != 0 {
                digest.write(op, budget, b",")?;
            }
            let key = json_projection_text(group[0].0, budget)?;
            digest.member(op, budget, key.as_str().expect("validated Pack identifier"))?;
            digest.write(op, budget, b"{")?;
            for (index, (_, artifact, entry)) in group.iter().enumerate() {
                if index != 0 {
                    digest.write(op, budget, b",")?;
                }
                let key = json_projection_text(artifact, budget)?;
                digest.member(op, budget, key.as_str().expect("validated Pack digest"))?;
                digest.value(op, budget, registry, *entry, 3)?;
            }
            digest.write(op, budget, b"}")?;
        }
    }
    digest.write(op, budget, b"}}")?;
    Ok(Some(digest.finish()))
}

pub(super) fn approval_revision<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    receipt: &Document,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Digest> {
    let mut digest = CanonicalDigest::default();
    digest.write(op, budget, b"{")?;
    if let Some(nonce) = receipt.get(receipt.root, "approval_nonce")
        && !matches!(receipt.node(nonce), Node::Scalar(CanonValue::Null))
    {
        digest.member(op, budget, "approval_nonce")?;
        digest.value(op, budget, receipt, nonce, 1)?;
        digest.write(op, budget, b",")?;
    }
    for (index, key) in [
        "artifact_digest",
        "catalog_revision",
        "content_digest",
        "owner",
        "pack_id",
        "profile_id",
        "workspace_id",
    ]
    .into_iter()
    .enumerate()
    {
        if index != 0 {
            digest.write(op, budget, b",")?;
        }
        digest.member(op, budget, key)?;
        match receipt.get(receipt.root, key) {
            Some(node) => digest.value(op, budget, receipt, node, 1)?,
            None => digest.write(op, budget, b"null")?,
        }
    }
    digest.write(op, budget, b"}")?;
    Ok(digest.finish())
}

pub(super) struct CanonicalDigest {
    hash: Sha256,
    bytes: usize,
    limit: usize,
}

impl Default for CanonicalDigest {
    fn default() -> Self {
        Self::with_limit(MAX_BYTES)
    }
}

impl CanonicalDigest {
    pub(super) fn with_limit(limit: usize) -> Self {
        Self {
            hash: Sha256::new(),
            bytes: 0,
            limit,
        }
    }

    pub(super) fn write<S: OriginalAuthorityOwner>(
        &mut self,
        op: &Operation<'_, S>,
        budget: &Arc<dyn AllocationBudget>,
        bytes: &[u8],
    ) -> Result<()> {
        self.bytes = self.bytes.saturating_add(bytes.len());
        if self.bytes > self.limit {
            return Err(json::strict_error("canonical JSON exceeds size limit"));
        }
        for chunk in bytes.chunks(64 * 1024) {
            charge(op, budget, chunk.len())?;
            self.hash.update(chunk);
        }
        Ok(())
    }

    fn member<S: OriginalAuthorityOwner>(
        &mut self,
        op: &Operation<'_, S>,
        budget: &Arc<dyn AllocationBudget>,
        name: &str,
    ) -> Result<()> {
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_:".contains(&byte))
        {
            return Err(OriginalAuthorityError::unavailable());
        }
        self.write(op, budget, b"\"")?;
        self.write(op, budget, name.as_bytes())?;
        self.write(op, budget, b"\":")
    }

    fn value<S: OriginalAuthorityOwner>(
        &mut self,
        op: &Operation<'_, S>,
        budget: &Arc<dyn AllocationBudget>,
        doc: &Document,
        node: usize,
        depth: usize,
    ) -> Result<()> {
        let bytes = json::canonical_subtree_at_depth(doc, node, None, depth, op, budget)?;
        self.write(op, budget, &bytes)
    }

    pub(super) fn finish(self) -> Digest {
        Digest::from_sha256(self.hash.finalize().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::original_authority::definitions::tests::{operation, with_source};
    use serde_json::{Value, json};

    #[tokio::test(flavor = "current_thread")]
    async fn control_revision_hashes_only_bundled_rows_and_all_retained_versions() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let path = source.root.join(SOURCE_CATALOG);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let bundled = json!({"pack_id":" bundled ", "dependencies":{}, "display":"保持"});
            fs::write(
                &path,
                serde_json::to_vec(&json!({
                    "catalog_api_version": SOURCE_VERSION, "pack_ids": ["bundled"],
                    "packs": [bundled], "ignored_envelope_field": 1.25,
                }))
                .unwrap(),
            )
            .unwrap();
            let input = read_inputs(&op, &source.root, &source.root, budget).unwrap();
            let mut catalog = authenticate_external(&op, input, budget).unwrap();
            let digest = |mut value: Value| {
                value.sort_all_objects();
                Digest::hash(serde_json::to_vec(&value).unwrap().as_slice())
            };
            assert_eq!(
                control_catalog_revision(&op, &catalog, budget).unwrap(),
                Some(digest(json!({
                    "bundled": {"bundled": bundled}, "external_normal_packs": {},
                })))
            );

            let first = Digest::hash(b"first");
            let second = Digest::hash(b"second");
            let first_row =
                json!({"pack_id":"qa.echo", "artifact_digest":first.as_str(), "version":1});
            let second_row =
                json!({"pack_id":"qa.echo", "artifact_digest":second.as_str(), "version":2});
            let rows = serde_json::to_vec(
                &json!({"entries":{"qa.echo": second_row, "retained":first_row}, "journal":[]}),
            )
            .unwrap();
            let registry = json::decode_strict(&rows, &op).unwrap();
            let entries = registry.get(registry.root, "entries").unwrap();
            // The retained inventory already verified both rows; its map keys
            // here are intentionally distinct from the output's revision keys.
            let row = |key: &str, artifact: &Digest| RetainedPack {
                _root: PackRoot {
                    path: source.root.clone(),
                    entry: registry.get(entries, key).unwrap(),
                    physical_identity: (0, 0),
                    _capacity: op.reserve(STAGE, 128).unwrap(),
                },
                _key: 0,
                _selected: key == "qa.echo",
                selected_normal: key == "qa.echo",
                _artifact_digest: artifact.clone(),
                _content_digest: Digest::hash(b"content"),
            };
            catalog.inventory = Some(VerifiedInventory {
                _entries: Funded {
                    value: vec![row("qa.echo", &second), row("retained", &first)],
                    _capacity: op.reserve(STAGE, 1024).unwrap(),
                },
                _revision: None,
                host_extension_pending: false,
            });
            catalog._registry = Some(registry);
            assert_eq!(
                control_catalog_revision(&op, &catalog, budget).unwrap(),
                Some(digest(json!({
                    "bundled": {"bundled": bundled},
                    "external_normal_packs": {"qa.echo": {(first.as_str()): first_row, (second.as_str()): second_row}},
                })))
            );
            catalog.inventory.as_mut().unwrap().host_extension_pending = true;
            assert_eq!(
                control_catalog_revision(&op, &catalog, budget).unwrap(),
                None
            );
        });
    }
}
