//! The original catalog documents and Pack pins used to select a Shell variant.
use super::*;
use tobkiri_canon::AllocationError;

#[cfg(test)]
#[path = "original_recovery_shell_selection_tests.rs"]
mod recovery_tests;
#[cfg(test)]
mod owned_pin_tests {
    use super::*;
    use crate::original_authority::definitions::tests::{operation, with_source};

    #[tokio::test(flavor = "current_thread")]
    async fn native_pin_matches_guest_projection_and_dependency_order() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let digest = Digest::hash(b"Pack artifact");
            for (kind, requirements, expected_ids) in [
                ("shell", "", None),
                (
                    "normal_sandbox",
                    r#", "requirements": {"pack_dependencies": {}}"#,
                    Some("[]"),
                ),
                (
                    "host_extension",
                    r#", "requirements": {"pack_dependencies": {"\ud800\udc00":"1","z":"2","\u0800":"3","é":"4","a":"5"}}"#,
                    Some(r#"["a","z","é","ࠀ","𐀀"]"#),
                ),
                (
                    "other",
                    r#", "requirements": {"pack_dependencies": []}"#,
                    None,
                ),
            ] {
                let raw = format!(
                    r#"{{"pack":{{"id":"example.pack","kind":"{kind}","artifact_digest":"{digest}"}}{requirements}}}"#,
                );
                let document = json::decode_read_only_strict(raw.as_bytes(), &op, budget).unwrap();
                for enabled in [false, true] {
                    let native = project_owned_pack_pin(&op, &document, enabled, budget)
                        .unwrap()
                        .unwrap();
                    let guest = pack_pin(raw.as_bytes(), enabled, budget).unwrap().unwrap();
                    assert_eq!(native.id.as_str(), guest.id.as_str());
                    assert_eq!(native.digest, guest.digest);
                    assert!(native.kind == guest.kind);
                    let encode =
                        |ids: Option<CoreValue>| ids.map(|ids| ids.encode_guest(budget).unwrap());
                    let native = encode(native.dependencies);
                    let guest = encode(guest.dependencies);
                    let native_bytes = native.as_ref().map(CoreBuffer::as_bytes);
                    assert_eq!(native_bytes, guest.as_ref().map(CoreBuffer::as_bytes));
                    assert_eq!(
                        native_bytes,
                        expected_ids.filter(|_| enabled).map(str::as_bytes)
                    );
                }
            }
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_pin_matches_absent_guest_projection() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let digest = Digest::hash(b"Pack artifact");
            for raw in [
                r#"{}"#.to_owned(),
                format!(r#"{{"pack":{{"id":42,"artifact_digest":"{digest}"}}}}"#),
                r#"{"pack":{"id":"example.pack","artifact_digest":"invalid"}}"#.to_owned(),
            ] {
                let document = json::decode_read_only_strict(raw.as_bytes(), &op, budget).unwrap();
                assert!(
                    project_owned_pack_pin(&op, &document, true, budget)
                        .unwrap()
                        .is_none()
                );
                assert!(pack_pin(raw.as_bytes(), true, budget).unwrap().is_none());
            }
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Profile,
    Shell,
    Base,
}

struct Entry {
    kind: Kind,
    bytes: Funded<Zeroizing<Vec<u8>>>,
}

pub(super) struct ShellInputs(Funded<Vec<Entry>>);

#[derive(Default)]
pub(super) struct PackPins {
    pins: Option<Funded<Vec<Option<PackPin>>>>,
    retain_dependencies: bool,
    registered: Option<Funded<Vec<PackPin>>>,
}

impl PackPins {
    pub(super) fn with_dependencies() -> Self {
        Self {
            retain_dependencies: true,
            ..Self::default()
        }
    }
}

/// Pack identity and dependency keys retained for later resolution.
pub(super) struct PackPin {
    id: CoreValue,
    digest: Digest,
    kind: PackPinKind,
    dependencies: Option<CoreValue>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PackPinKind {
    Shell,
    Provider,
    Other,
}

impl PackPinKind {
    fn classify(is: impl Fn(&str) -> bool) -> Self {
        if is("shell") {
            Self::Shell
        } else if is("normal_sandbox") || is("host_extension") {
            Self::Provider
        } else {
            Self::Other
        }
    }
}

pub(super) struct SelectedShell {
    pub(super) artifact: CoreValue,
    pub(super) entrypoint: Option<CoreValue>,
    pub(super) macos: bool,
}

/// Recovery identity selection from the physically retained Shell definition.
/// The variant and path share the allocation owner of that parsed definition.
pub(super) struct RecoveryShellVariant {
    committed_shell: CoreValue,
    definition: CoreValue,
    variant: CoreValue,
    relative: CoreValue,
}

impl RecoveryShellVariant {
    pub(super) fn relative(&self) -> &str {
        self.relative.as_str().expect("checked Shell artifact path")
    }

    pub(super) fn variant(&self) -> &CoreValue {
        &self.variant
    }
}

pub(super) const MAX_NAME: usize = 255;

pub(super) fn single_leaf(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.contains(['/', '\0'])
}

impl CatalogIo {
    pub(super) fn retain_pack_pin<S: crate::BootstrapReviewOwner>(
        &mut self,
        op: &Operation<'_, S>,
        bytes: &[u8],
    ) -> Result<()> {
        self.retain_pack_pin_with(op, |dependencies, budget| {
            pack_pin(bytes, dependencies, budget)
        })
    }

    /// Capture a compact pin from the already validated native Pack document.
    pub(super) fn prepare_owned_pack_pin<S: crate::BootstrapReviewOwner>(
        &self,
        op: &Operation<'_, S>,
        document: &Document,
    ) -> Result<Option<PackPin>> {
        let Some(pins) = &self.recovery_pack_pins else {
            return Ok(None);
        };
        project_owned_pack_pin(op, document, pins.retain_dependencies, &self.budget)
    }

    /// Keep a prepared pin at the native loader's current Pack occurrence.
    pub(super) fn retain_owned_pack_pin<S: crate::BootstrapReviewOwner>(
        &mut self,
        op: &Operation<'_, S>,
        pin: Option<PackPin>,
    ) -> Result<()> {
        self.retain_pack_pin_with(op, |_, _| Ok(pin))
    }

    fn retain_pack_pin_with<S: crate::BootstrapReviewOwner>(
        &mut self,
        op: &Operation<'_, S>,
        capture: impl FnOnce(bool, &Arc<dyn AllocationBudget>) -> Result<Option<PackPin>>,
    ) -> Result<()> {
        let Some(pins) = self.recovery_pack_pins.as_ref() else {
            return Ok(());
        };
        let (lock, entries) = self.entries()?;
        let entry = *entries
            .get(self.entry)
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        if !pack_entry(lock, entry) {
            return Ok(());
        }
        let allocation = if pins.pins.is_none() {
            charge_work(&self.budget, (entries.len() as u64).saturating_mul(16))?;
            let count = entries.iter().filter(|&&id| pack_entry(lock, id)).count();
            Some(funded_entries(op, count)?)
        } else {
            None
        };
        let pin = capture(pins.retain_dependencies, &self.budget)?;
        let pins = &mut self
            .recovery_pack_pins
            .as_mut()
            .expect("retained Pack pins")
            .pins;
        if let Some(allocation) = allocation {
            *pins = Some(allocation);
        }
        push_entry(pins.as_mut().expect("funded Pack pins"), pin)
    }

    pub(super) fn retain_shell_input<S: crate::BootstrapReviewOwner>(
        &mut self,
        op: &Operation<'_, S>,
        bytes: Funded<Zeroizing<Vec<u8>>>,
    ) -> Result<()> {
        let (lock, entries) = self.entries()?;
        let entry = *entries
            .get(self.entry)
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let retain_base = self.retain_resolved_review_inputs;
        let Some(kind) = shell_input_kind(lock, entry, retain_base) else {
            return Ok(());
        };
        if self.shell_inputs.is_none() {
            charge_work(&self.budget, (entries.len() as u64).saturating_mul(16))?;
            let maximum = entries
                .iter()
                .filter(|&&entry| shell_input_kind(lock, entry, retain_base).is_some())
                .count();
            self.shell_inputs = Some(ShellInputs(funded_entries(op, maximum)?));
        }
        let inputs = &mut self.shell_inputs.as_mut().expect("retained Shell inputs").0;
        push_entry(inputs, Entry { kind, bytes })
    }

    pub(super) fn projection_base_dependencies(&self, base_id: &str) -> Result<CoreValue> {
        let inputs = self
            .shell_inputs
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let definition = inputs
            .find(Kind::Base, "pack_id", base_id, &self.budget)?
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        field(&definition, "dependencies")
    }

    pub(super) fn selected_shell(&self) -> anyhow::Result<SelectedShell> {
        let inputs = self
            .shell_inputs
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let request = match &self.pack_resolve_source {
            Some(PackResolveSource::Bundled(profile_id)) => {
                let profile = inputs
                    .find(Kind::Profile, "profile_id", profile_id, &self.budget)?
                    .ok_or_else(OriginalAuthorityError::unavailable)?;
                field(&profile, "shell")?
            }
            Some(PackResolveSource::Registered(candidate)) => candidate
                .get_key("shell")
                .filter(|shell| shell.object().is_some())
                .ok_or_else(OriginalAuthorityError::unavailable)?,
            Some(PackResolveSource::Recovery(Some(request))) => request.share(),
            _ => return Err(OriginalAuthorityError::unavailable().into()),
        };
        let provider = field(&request, "provider_id")?;
        let shell = inputs
            .find(
                Kind::Shell,
                "provider_id",
                provider
                    .as_str()
                    .ok_or_else(OriginalAuthorityError::unavailable)?,
                &self.budget,
            )?
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        if !text_is(&shell, "availability", "verified")
            || !same_text(&shell, &request, "pack_id")
            || !same_text(&shell, &request, "contract_id")
        {
            return Err(OriginalAuthorityError::unavailable().into());
        }
        let launch = field(&shell, "launch")?;
        let variants = field(&launch, "variants")?;
        let variants = variants
            .array()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let mut selected = variants.iter().filter(|variant| {
            same_text(variant, &request, "platform") && same_text(variant, &request, "architecture")
        });
        let variant = selected
            .next()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        if selected.next().is_some() {
            return Err(OriginalAuthorityError::unavailable().into());
        }
        let name = field(&variant, "relative_path")?;
        let name = name
            .as_str()
            .filter(|name| single_leaf(name))
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        // Retain only the two selected names from the authenticated catalog.
        // The root selection still handles a missing entrypoint as before;
        // the later physical resolve requires an admitted value.
        let entrypoint = variant.get_key("entrypoint");
        let entrypoint = entrypoint
            .as_ref()
            .and_then(CoreValue::as_str)
            .filter(|entry| entrypoint_path(entry))
            .map(|entry| CoreValue::string(entry, &self.budget))
            .transpose()?;
        Ok(SelectedShell {
            artifact: CoreValue::string(name, &self.budget)?,
            entrypoint,
            macos: text_is(&variant, "platform", "macos"),
        })
    }

    /// Match the original identity-only predicate before inspecting the tree.
    pub(super) fn recovery_identity_variant<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        profile: &CoreValue,
    ) -> Result<RecoveryShellVariant> {
        let committed_shell = self.recovery_profile_shell(op, profile)?;
        let definition = self.recovery_shell_definition(&committed_shell)?;
        let unavailable = || shell_denied("active Profile Shell artifact is unavailable");
        let variants = field(&field(&definition, "launch")?, "variants")?;
        let variants = variants
            .array()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        charge_work(&self.budget, (variants.len() as u64).saturating_mul(128))?;
        let mut matching = variants.iter().filter(|variant| {
            same_text(variant, &committed_shell, "platform")
                && same_text(variant, &committed_shell, "architecture")
                && text_matches(
                    variant,
                    "entrypoint_digest",
                    &committed_shell,
                    "executable_artifact_digest",
                )
        });
        let variant = matching.next().ok_or_else(unavailable)?;
        if matching.next().is_some() || self.artifact_root.is_none() {
            return Err(unavailable());
        }
        let relative = field(&variant, "relative_path")?;
        let path = relative.as_str().ok_or_else(unavailable)?;
        charge_work(&self.budget, (path.len() as u64).saturating_mul(2))?;
        if path.contains('\0')
            || Path::new(path).is_absolute()
            || Path::new(path)
                .components()
                .any(|part| part == Component::ParentDir)
        {
            return Err(unavailable());
        }
        Ok(RecoveryShellVariant {
            committed_shell,
            definition,
            variant,
            relative,
        })
    }

    /// Classify the binding before reading any files, as in active snapshot recovery.
    pub(super) fn active_artifact_variant<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        profile: &CoreValue,
        profile_id: &str,
        profiles: &CoreValue,
        admitted_closure: Option<&CoreValue>,
    ) -> Result<(CoreValue, ActiveArtifactVerification)> {
        self.select_active_variant(op, profile, admitted_closure, || {
            registered_shell(profiles, profile_id, &self.budget)
        })
    }

    pub(super) fn initial_active_variant<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        profile: &CoreValue,
        profile_id: &str,
        source_profile: &CoreValue,
    ) -> Result<(CoreValue, ActiveArtifactVerification)> {
        self.select_active_variant(op, profile, None, || {
            Ok(initial_source_shell(source_profile, profile_id))
        })
    }

    pub(super) fn bundled_active_variant<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        profile: &CoreValue,
        profile_id: &str,
    ) -> Result<(CoreValue, ActiveArtifactVerification)> {
        self.select_active_variant(op, profile, None, || self.bundled_source_shell(profile_id))
    }

    fn bundled_source_shell(&self, profile_id: &str) -> Result<Option<CoreValue>> {
        Ok(self
            .bundled_source_profile(profile_id)?
            .and_then(|source| initial_source_shell(&source, profile_id)))
    }

    /// Return the full Profile from the completed, invocation-bound review catalog.
    pub(in crate::original_authority::io::publication) fn bundled_review_profile<
        S: OriginalAuthorityOwner,
    >(
        &self,
        op: &Operation<'_, S>,
        profile_id: &str,
    ) -> Result<CoreValue> {
        self.require_recovery_catalog(op)?;
        self.bundled_source_profile(profile_id)?
            .ok_or_else(|| raw("builtins.KeyError", format!("'{profile_id}'")))
    }

    /// Reuse the source selected by the finished Setup resolver occurrence.
    pub(in crate::original_authority::io::publication) fn resolved_review_profile<
        S: OriginalAuthorityOwner,
    >(
        &self,
        op: &Operation<'_, S>,
        profile_id: &str,
    ) -> Result<CoreValue> {
        self.require_recovery_catalog(op)?;
        if !self.retain_resolved_review_inputs
            || !self.pack_resolve_shell_artifact_completed()
            || self.shell_file.is_some()
        {
            return Err(OriginalAuthorityError::unavailable());
        }
        match &self.pack_resolve_source {
            Some(PackResolveSource::Bundled(id)) if id == profile_id => self
                .bundled_source_profile(profile_id)?
                .ok_or_else(OriginalAuthorityError::unavailable),
            Some(PackResolveSource::Registered(candidate))
                if text_is(candidate, "profile_id", profile_id) =>
            {
                Ok(candidate.share())
            }
            _ => Err(OriginalAuthorityError::unavailable()),
        }
    }

    fn bundled_source_profile(&self, profile_id: &str) -> Result<Option<CoreValue>> {
        let Some(inputs) = self.shell_inputs.as_ref() else {
            return Ok(None);
        };
        inputs.find(Kind::Profile, "profile_id", profile_id, &self.budget)
    }

    fn select_active_variant<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        profile: &CoreValue,
        admitted_closure: Option<&CoreValue>,
        source_shell: impl FnOnce() -> Result<Option<CoreValue>>,
    ) -> Result<(CoreValue, ActiveArtifactVerification)> {
        let shell = self.recovery_profile_shell(op, profile)?;
        let definition = self.recovery_shell_definition(&shell)?;
        if !text_is(&definition, "availability", "verified") {
            return Err(shell_denied(
                "active Profile Shell definition is unavailable",
            ));
        }
        let variants = field(&field(&definition, "launch")?, "variants")?;
        let variants = variants
            .array()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let platform_matches = |variant: &CoreValue| {
            same_text(variant, &shell, "platform") && same_text(variant, &shell, "architecture")
        };
        charge_work(&self.budget, (variants.len() as u64).saturating_mul(128))?;
        let exact = unique_variant(variants.iter().filter(|variant| {
            platform_matches(variant)
                && text_matches(
                    variant,
                    "entrypoint_digest",
                    &shell,
                    "executable_artifact_digest",
                )
        }));
        let unavailable = || shell_denied("active Profile Shell artifact is unavailable");
        let registered = source_shell()?.ok_or_else(unavailable)?;
        if ![
            "provider_id",
            "pack_id",
            "contract_id",
            "platform",
            "architecture",
        ]
        .into_iter()
        .all(|key| same_text(&shell, &registered, key))
        {
            return Err(unavailable());
        }
        let pack = field(&shell, "pack_id")?;
        let pack = pack.as_str().ok_or_else(unavailable)?;
        let current_revision = same_text(&shell, &definition, "definition_revision");
        if let Some(variant) = exact
            && same_text(&shell, &registered, "executable_artifact_digest")
            && current_revision
            && self.recovery_pack_digest_matches(
                pack,
                field(&shell, "artifact_digest")?
                    .as_str()
                    .ok_or_else(unavailable)?,
                admitted_closure,
            )?
        {
            return if self.artifact_root.is_some() {
                Ok((variant, ActiveArtifactVerification::Current))
            } else {
                Err(unavailable())
            };
        }
        if self.artifact_root.is_none()
            || current_revision
            || !["provider_id", "pack_id", "contract_id"]
                .into_iter()
                .all(|key| same_text(&definition, &shell, key))
        {
            return Err(unavailable());
        }
        charge_work(&self.budget, (variants.len() as u64).saturating_mul(128))?;
        let successor =
            unique_variant(variants.iter().filter(platform_matches)).ok_or_else(unavailable)?;
        // Only a bundled Shell can satisfy this check: the verified external
        // closure permits normal_sandbox and application Pack manifests.
        if !self
            .bundled_pack_pin(pack)?
            .is_some_and(|pin| pin.kind == PackPinKind::Shell)
            || !same_text(&registered, &successor, "artifact_digest")
            || !text_matches(
                &registered,
                "executable_artifact_digest",
                &successor,
                "entrypoint_digest",
            )
            || !same_text(&registered, &definition, "definition_revision")
            || !same_text(&definition, &successor, "artifact_digest")
        {
            return Err(unavailable());
        }
        Ok((
            successor,
            ActiveArtifactVerification::SuccessorNeedsReconfirmation,
        ))
    }

    fn recovery_profile_shell<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        profile: &CoreValue,
    ) -> Result<CoreValue> {
        self.require_recovery_catalog(op)?;
        profile
            .get_key("shell")
            .filter(|shell| shell.object().is_some())
            .ok_or_else(|| shell_denied("active Profile Shell binding is unavailable"))
    }

    pub(in crate::original_authority::io::publication) fn require_recovery_catalog<
        S: OriginalAuthorityOwner,
    >(
        &self,
        op: &Operation<'_, S>,
    ) -> Result<()> {
        op.check(OriginalAuthorityStage::Source)?;
        if !self.completed()
            || self.binding.is_none()
            || !self.invocation.same_invocation(op.invocation)
            || !self.cancellation.same_node(op.cancellation)
            || !Arc::ptr_eq(&self.cleanup, &op.cleanup)
        {
            return Err(OriginalAuthorityError::unavailable());
        }
        Ok(())
    }

    fn recovery_shell_definition(&self, committed_shell: &CoreValue) -> Result<CoreValue> {
        let unavailable = || shell_denied("active Profile Shell definition is unavailable");
        let provider = committed_shell
            .get_key("provider_id")
            .ok_or_else(unavailable)?;
        let provider = provider.as_str().ok_or_else(unavailable)?;
        self.shell_inputs
            .as_ref()
            .ok_or_else(unavailable)?
            .find(Kind::Shell, "provider_id", provider, &self.budget)?
            .ok_or_else(unavailable)
    }

    /// Require the original full binding against the profiles and verified
    /// external closure actually supplied to the replacement catalog call.
    pub(super) fn verify_recovery_shell_binding<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        selected: &RecoveryShellVariant,
        profile_id: &str,
        profiles: &CoreValue,
        admitted_closure: Option<&CoreValue>,
    ) -> Result<()> {
        self.verify_current_shell_binding(op, selected, admitted_closure, || {
            registered_shell(profiles, profile_id, &self.budget)
        })
    }

    /// The independent publication loader supplies both the source Profile
    /// and the bundled Pack pin for the selected Shell.
    pub(super) fn verify_initial_shell_binding<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        selected: &RecoveryShellVariant,
        profile_id: &str,
        source_profile: &CoreValue,
    ) -> Result<()> {
        self.verify_current_shell_binding(op, selected, None, || {
            Ok(initial_source_shell(source_profile, profile_id))
        })
    }

    pub(super) fn verify_bundled_shell_binding<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        selected: &RecoveryShellVariant,
        profile_id: &str,
    ) -> Result<()> {
        self.verify_current_shell_binding(op, selected, None, || {
            self.bundled_source_shell(profile_id)
        })
    }

    fn verify_current_shell_binding<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        selected: &RecoveryShellVariant,
        admitted_closure: Option<&CoreValue>,
        source_shell: impl FnOnce() -> Result<Option<CoreValue>>,
    ) -> Result<()> {
        op.check(OriginalAuthorityStage::Source)?;
        if !text_is(&selected.definition, "availability", "verified") {
            return Err(shell_denied(
                "active Profile Shell definition is unavailable",
            ));
        }
        let unavailable = || shell_denied("active Profile Shell artifact is unavailable");
        let source_shell = source_shell()?.ok_or_else(unavailable)?;
        let shell = &selected.committed_shell;
        if ![
            "provider_id",
            "pack_id",
            "contract_id",
            "platform",
            "architecture",
            "executable_artifact_digest",
        ]
        .into_iter()
        .all(|key| same_text(shell, &source_shell, key))
            || !same_text(shell, &selected.definition, "definition_revision")
        {
            return Err(unavailable());
        }
        let pack = field(shell, "pack_id")?;
        let digest = shell.get_key("artifact_digest").ok_or_else(unavailable)?;
        if !self.recovery_pack_digest_matches(
            pack.as_str().ok_or_else(unavailable)?,
            digest.as_str().ok_or_else(unavailable)?,
            admitted_closure,
        )? {
            return Err(unavailable());
        }
        Ok(())
    }

    fn recovery_pack_digest_matches(
        &self,
        id: &str,
        digest: &str,
        admitted_closure: Option<&CoreValue>,
    ) -> Result<bool> {
        if let Some(pin) = self.bundled_pack_pin(id)? {
            return Ok(pin.digest.as_str() == digest);
        }
        let Some(admitted_closure) = admitted_closure else {
            return Ok(false);
        };
        let Some(row) = matching_row(admitted_closure, id, &self.budget)? else {
            return Ok(false);
        };
        let header = row
            .get_index(1)
            .and_then(|manifest| manifest.get_key("pack"))
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        Ok(text_is(&header, "id", id)
            && (text_is(&header, "kind", "normal_sandbox")
                || text_is(&header, "kind", "application"))
            && text_is(&header, "artifact_digest", digest))
    }

    /// Look up a retained manifest pin after the caller verifies loader completion.
    pub(crate) fn bundled_review_pack_digest(&self, id: &str) -> Result<Option<&str>> {
        Ok(self.bundled_pack_pin(id)?.map(|pin| pin.digest.as_str()))
    }

    /// Keep the changed Pack metadata after the registered catalog accepts the verified rows.
    pub(in crate::original_authority::io::publication) fn record_registered_review_packs<
        S: OriginalAuthorityOwner,
    >(
        &mut self,
        op: &Operation<'_, S>,
        rows: &CoreValue,
    ) -> Result<()> {
        self.require_recovery_catalog(op)?;
        if !self.retain_resolved_review_inputs {
            return Err(OriginalAuthorityError::unavailable());
        }
        let pins = self
            .recovery_pack_pins
            .as_mut()
            .filter(|pins| pins.retain_dependencies)
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let rows = rows
            .array()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        if rows.is_empty() {
            return Ok(());
        }

        let previous = pins.registered.as_deref().map(Vec::as_slice).unwrap_or(&[]);
        let count = previous
            .len()
            .checked_add(rows.len())
            .ok_or_else(source_capacity)?;
        let mut updated = funded_entries(op, count)?;
        for row in rows.iter() {
            op.check(OriginalAuthorityStage::Source)?;
            let pin = registered_pack_pin(&row, &self.budget)?;
            if registered_pin(
                &updated,
                pin.id.as_str().expect("checked Pack ID"),
                &self.budget,
            )?
            .is_some()
            {
                return Err(OriginalAuthorityError::unavailable());
            }
            updated.push(pin);
        }
        let changed = updated.len();
        for pin in previous {
            op.check(OriginalAuthorityStage::Source)?;
            let id = pin.id.as_str().expect("checked Pack ID");
            if registered_pin(&updated[..changed], id, &self.budget)?.is_none() {
                updated.push(PackPin {
                    id: pin.id.share(),
                    digest: pin.digest.clone(),
                    kind: pin.kind,
                    dependencies: pin.dependencies.as_ref().map(CoreValue::share),
                });
            }
        }
        pins.registered = Some(updated);
        Ok(())
    }

    /// Look up the effective Pack pin after the caller verifies catalog custody.
    pub(in crate::original_authority::io::publication) fn review_pack_digest(
        &self,
        id: &str,
    ) -> Result<Option<&str>> {
        if let Some(pin) = self.registered_review_pack_pin(id)? {
            return Ok(Some(pin.digest.as_str()));
        }
        self.bundled_review_pack_digest(id)
    }

    pub(in crate::original_authority::io::publication) fn bundled_review_provider_pin_matches(
        &self,
        id: &str,
        digest: &str,
    ) -> Result<bool> {
        let pin = match self.registered_review_pack_pin(id)? {
            Some(pin) => Some(pin),
            None => self.bundled_pack_pin(id)?,
        };
        Ok(pin
            .is_some_and(|pin| pin.kind == PackPinKind::Provider && pin.digest.as_str() == digest))
    }

    /// Read the effective dependency keys after the caller verifies catalog custody.
    pub(in crate::original_authority::io::publication) fn review_pack_dependencies(
        &self,
        id: &str,
    ) -> Result<&CoreValue> {
        if let Some(pin) = self.registered_review_pack_pin(id)? {
            return pin
                .dependencies
                .as_ref()
                .ok_or_else(OriginalAuthorityError::unavailable);
        }
        self.bundled_review_dependencies(id)
    }

    /// Read the dependency keys after the caller verifies this catalog's custody.
    pub(in crate::original_authority::io::publication) fn bundled_review_dependencies(
        &self,
        id: &str,
    ) -> Result<&CoreValue> {
        self.bundled_pack_pin(id)?
            .and_then(|pin| pin.dependencies.as_ref())
            .ok_or_else(OriginalAuthorityError::unavailable)
    }

    fn bundled_pack_pin(&self, id: &str) -> Result<Option<&PackPin>> {
        let pins = &self
            .recovery_pack_pins
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?
            .pins;
        if let Some(pins) = pins {
            charge_work(
                &self.budget,
                (pins.len() as u64).saturating_mul(id.len() as u64 + 1),
            )?;
            for pin in pins.iter() {
                let pin = pin
                    .as_ref()
                    .ok_or_else(OriginalAuthorityError::unavailable)?;
                if pin.id.as_str() == Some(id) {
                    return Ok(Some(pin));
                }
            }
        }
        Ok(None)
    }

    fn registered_review_pack_pin(&self, id: &str) -> Result<Option<&PackPin>> {
        let Some(pins) = self
            .recovery_pack_pins
            .as_ref()
            .and_then(|pins| pins.registered.as_ref())
        else {
            return Ok(None);
        };
        registered_pin(pins, id, &self.budget)
    }
}

fn initial_source_shell(source: &CoreValue, profile_id: &str) -> Option<CoreValue> {
    source
        .get_key("shell")
        .filter(|shell| text_is(source, "profile_id", profile_id) && shell.object().is_some())
}

fn unique_variant(mut matching: impl Iterator<Item = CoreValue>) -> Option<CoreValue> {
    let first = matching.next()?;
    matching.next().is_none().then_some(first)
}

pub(super) fn registered_shell(
    profiles: &CoreValue,
    profile_id: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<CoreValue>> {
    Ok(registered_profile(profiles, profile_id, budget)?
        .and_then(|profile| profile.get_key("shell"))
        .filter(|shell| shell.object().is_some()))
}

pub(super) fn registered_profile(
    profiles: &CoreValue,
    profile_id: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<CoreValue>> {
    Ok(matching_row(profiles, profile_id, budget)?.and_then(|row| row.get_index(1)))
}

fn funded_entries<S: OriginalAuthorityOwner, T>(
    op: &Operation<'_, S>,
    count: usize,
) -> Result<Funded<Vec<T>>> {
    let allocation = count
        .checked_mul(std::mem::size_of::<T>())
        .ok_or_else(source_capacity)?;
    let capacity = op.reserve(OriginalAuthorityStage::Source, allocation)?;
    let mut value = Vec::new();
    value
        .try_reserve_exact(count)
        .map_err(|_| source_capacity())?;
    if value.capacity() != count {
        return Err(source_capacity());
    }
    Ok(Funded {
        value,
        _capacity: capacity,
    })
}

fn push_entry<T>(entries: &mut Funded<Vec<T>>, entry: T) -> Result<()> {
    if entries.len() == entries.capacity() {
        return Err(source_capacity());
    }
    entries.push(entry);
    Ok(())
}

fn pack_entry(lock: &Document, entry: usize) -> bool {
    lock.get(entry, "kind")
        .is_some_and(|kind| lock.string_is(kind, "pack"))
}

fn pack_pin(
    bytes: &[u8],
    retain_dependencies: bool,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<PackPin>> {
    let manifest = match CoreValue::parse_guest(bytes, budget) {
        Ok(manifest) => manifest,
        // Leave invalid bytes to the actual loader's validation. A missing
        // capture also prevents adopting an external Pack on this basis.
        Err(AllocationError::Invalid | AllocationError::Depth) => return Ok(None),
        Err(_) => return Err(source_capacity()),
    };
    project_pack_pin(&manifest, retain_dependencies, budget)
}

fn project_pack_pin(
    manifest: &CoreValue,
    retain_dependencies: bool,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<PackPin>> {
    let pin = (|| {
        let header = manifest.get_key("pack")?;
        let id = header.get_key("id")?;
        let digest = header.get_key("artifact_digest")?;
        let digest = Digest::parse(digest.as_str()?).ok()?;
        let kind = header.get_key("kind");
        let kind = kind.as_ref().and_then(CoreValue::as_str);
        let kind = PackPinKind::classify(|expected| kind == Some(expected));
        Some((id, digest, kind))
    })();
    let Some((id, digest, kind)) = pin else {
        return Ok(None);
    };
    let Some(id) = id.as_str() else {
        return Ok(None);
    };
    // Copy only consumed fields. Sharing a field would retain the entire
    // manifest's graph through the recovery continuation.
    let id = CoreValue::string(id, budget).map_err(|_| source_capacity())?;
    let dependencies = retain_dependencies
        .then(|| pack_dependency_ids(manifest, budget))
        .transpose()?
        .flatten();
    Ok(Some(PackPin {
        id,
        digest,
        kind,
        dependencies,
    }))
}

fn project_owned_pack_pin<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    document: &Document,
    retain_dependencies: bool,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<PackPin>> {
    let pin = (|| {
        let header = document.get(document.root, "pack")?;
        let Node::String(id) = document.node(document.get(header, "id")?) else {
            return None;
        };
        let digest = native_bundle_lock::parse_digest(
            document.node(document.get(header, "artifact_digest")?),
        )?;
        let kind = document.get(header, "kind");
        let kind = PackPinKind::classify(|expected| {
            kind.is_some_and(|kind| document.string_is(kind, expected))
        });
        Some((id, digest, kind))
    })();
    let Some((id, digest, kind)) = pin else {
        return Ok(None);
    };
    let id = copy_pack_pin_text(id, budget)?;
    let dependencies = if retain_dependencies {
        let entries = document
            .get(document.root, "requirements")
            .and_then(|requirements| document.get(requirements, "pack_dependencies"))
            .and_then(|dependencies| document.entries(dependencies));
        entries
            .map(|entries| owned_pack_dependency_ids(op, entries, budget))
            .transpose()?
    } else {
        None
    };
    Ok(Some(PackPin {
        id,
        digest,
        kind,
        dependencies,
    }))
}

fn owned_pack_dependency_ids<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    entries: &[(Text, usize)],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreValue> {
    charge_work(budget, entries.len() as u64)?;
    let max_width = entries
        .iter()
        .map(|(key, _)| key.0.len())
        .max()
        .unwrap_or(0);
    let sort_work = entries
        .len()
        .saturating_mul(max_width.saturating_add(1))
        .saturating_mul(usize::BITS as usize);
    charge_work(budget, sort_work as u64)?;
    let mut order = funded_entries::<_, &Text>(op, entries.len())?;
    order.value.extend(entries.iter().map(|(key, _)| key));
    // Strict Unicode scalar order matches CoreObject's UTF-8 key order.
    order.value.sort_unstable();
    let capacity = |_| source_capacity();
    let mut ids = CoreValue::array_builder(budget, entries.len()).map_err(capacity)?;
    for key in order.iter() {
        ids.push(copy_pack_pin_text(key, budget)?)
            .map_err(capacity)?;
    }
    ids.finish().map_err(capacity)
}

fn copy_pack_pin_text(text: &Text, budget: &Arc<dyn AllocationBudget>) -> Result<CoreValue> {
    charge_work(budget, (text.0.len() as u64).saturating_mul(2))?;
    let chars = || {
        text.0
            .iter()
            .map(|&point| char::from_u32(point).expect("strict Pack string"))
    };
    let capacity = |_| source_capacity();
    let utf8 = CoreBuffer::write_exact(chars().map(char::len_utf8).sum(), budget, |bytes| {
        let mut offset = 0;
        for character in chars() {
            let end = offset + character.len_utf8();
            character.encode_utf8(&mut bytes[offset..end]);
            offset = end;
        }
        Ok(())
    })
    .map_err(capacity)?;
    CoreValue::string_from_utf8(&utf8, budget).map_err(capacity)
}

fn registered_pack_pin(row: &CoreValue, budget: &Arc<dyn AllocationBudget>) -> Result<PackPin> {
    let invalid = OriginalAuthorityError::unavailable;
    if row.array().is_none_or(|row| row.len() != 3)
        || row
            .get_index(2)
            .is_none_or(|value| value.object().is_none())
    {
        return Err(invalid());
    }
    let id = row.get_index(0).ok_or_else(invalid)?;
    let manifest = row.get_index(1).ok_or_else(invalid)?;
    let pin = project_pack_pin(&manifest, true, budget)?.ok_or_else(invalid)?;
    if pin.id.as_str() != id.as_str() || pin.dependencies.is_none() {
        return Err(invalid());
    }
    Ok(pin)
}

fn registered_pin<'a>(
    pins: &'a [PackPin],
    id: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<&'a PackPin>> {
    charge_work(
        budget,
        (pins.len() as u64).saturating_mul(id.len() as u64 + 1),
    )?;
    Ok(pins.iter().find(|pin| pin.id.as_str() == Some(id)))
}

fn pack_dependency_ids(
    manifest: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<CoreValue>> {
    let Some(dependencies) = manifest
        .get_key("requirements")
        .and_then(|requirements| requirements.get_key("pack_dependencies"))
    else {
        return Ok(None);
    };
    let Some(dependencies) = dependencies.object() else {
        return Ok(None);
    };
    let capacity = |_| source_capacity();
    let mut ids = CoreValue::array_builder(budget, dependencies.len()).map_err(capacity)?;
    for (id, _) in dependencies.iter() {
        ids.push(CoreValue::string(id, budget).map_err(capacity)?)
            .map_err(capacity)?;
    }
    Ok(Some(ids.finish().map_err(capacity)?))
}

fn matching_row(
    rows: &CoreValue,
    id: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<CoreValue>> {
    let rows = rows
        .array()
        .ok_or_else(OriginalAuthorityError::unavailable)?;
    charge_work(
        budget,
        (rows.len() as u64).saturating_mul(id.len() as u64 + 1),
    )?;
    let mut matching = rows
        .iter()
        .filter(|row| row.get_index(0).is_some_and(|key| key.as_str() == Some(id)));
    let first = matching.next();
    if matching.next().is_some() {
        return Err(OriginalAuthorityError::unavailable());
    }
    Ok(first)
}

fn shell_denied(message: &'static str) -> OriginalAuthorityError {
    raw(recovery_workspace::APP_DENIED, message)
}

fn source_capacity() -> OriginalAuthorityError {
    OriginalAuthorityError::capacity(OriginalAuthorityStage::Source)
}

fn entrypoint_path(name: &str) -> bool {
    name.len() < libc::PATH_MAX as usize && name.split('/').all(single_leaf)
}

fn shell_input_kind(lock: &Document, entry: usize, retain_base: bool) -> Option<Kind> {
    let kind = lock.get(entry, "kind")?;
    if lock.string_is(kind, "profile") {
        Some(Kind::Profile)
    } else if lock.string_is(kind, "shell") {
        Some(Kind::Shell)
    } else if retain_base && lock.string_is(kind, "base") {
        Some(Kind::Base)
    } else {
        None
    }
}

impl ShellInputs {
    fn find(
        &self,
        kind: Kind,
        key: &str,
        expected: &str,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<CoreValue>> {
        let mut result = None;
        for entry in self.0.iter().filter(|entry| entry.kind == kind) {
            // Read only the already funded bytes handed to the actual
            // successful catalog loader, never an extra disk read. The Pack
            // still performs its own validation and selection in its order.
            let document = CoreValue::parse_guest(&entry.bytes.value, budget)
                .map_err(|_| source_capacity())?;
            if text_is(&document, key, expected) && result.replace(document).is_some() {
                return Err(OriginalAuthorityError::unavailable());
            }
        }
        Ok(result)
    }
}

fn field(value: &CoreValue, key: &str) -> Result<CoreValue> {
    value
        .get_key(key)
        .ok_or_else(OriginalAuthorityError::unavailable)
}

fn text_is(value: &CoreValue, key: &str, text: &str) -> bool {
    value
        .get_key(key)
        .is_some_and(|value| value.as_str() == Some(text))
}

fn same_text(value: &CoreValue, other: &CoreValue, key: &str) -> bool {
    text_matches(value, key, other, key)
}

fn text_matches(value: &CoreValue, key: &str, other: &CoreValue, other_key: &str) -> bool {
    other
        .get_key(other_key)
        .is_some_and(|other| other.as_str().is_some_and(|text| text_is(value, key, text)))
}
