//! Materialize only the projections in the verified registered Setup definition.
use super::super::recovery_authority::{Queue, resolve_setup_projections};
use super::*;

pub(super) struct Prepared {
    admitted: CoreValue,
    user_data: Funded<PathBuf>,
    observation: Option<Result<CoreValue>>,
}

impl CatalogIo {
    /// Bind the resolved operation to the Host's candidate and accepted Pack roots.
    pub(crate) fn bind_setup_projections(
        &mut self,
        admitted: &CoreValue,
        user_data: &Path,
    ) -> Result<()> {
        let Some(PackResolveSource::Registered(candidate)) = &self.pack_resolve_source else {
            return Err(OriginalAuthorityError::unavailable());
        };
        let projections = field(candidate, "content_projections")?;
        if self.pack_resolve != PackResolve::CheckSymlink
            || self.setup_projections.is_some()
            || array(&projections)?.is_empty()
        {
            return Err(OriginalAuthorityError::unavailable());
        }
        admitted
            .array()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let bytes = user_data.as_os_str().len();
        let capacity = self
            .invocation
            .reserve(CapacityKind::VfsBuffer, bytes as u64)
            .map_err(|_| graph_capacity())?;
        let mut path = PathBuf::new();
        path.try_reserve_exact(bytes)
            .map_err(|_| graph_capacity())?;
        path.push(user_data);
        self.setup_projections = Some(Prepared {
            admitted: admitted.share(),
            user_data: Funded {
                value: path,
                _capacity: capacity,
            },
            observation: None,
        });
        Ok(())
    }

    /// Release the one-shot observation after the same original resolve call.
    pub(crate) fn take_setup_projection_observation(&mut self) -> Option<Result<CoreValue>> {
        self.setup_projections
            .take()
            .and_then(|state| state.observation)
    }

    pub(super) fn inspect_setup_projections<S: crate::BootstrapReviewOwner>(
        &mut self,
        op: &Operation<'_, S>,
        scope: &CoreValue,
        budget: &Arc<dyn AllocationBudget>,
    ) -> anyhow::Result<CoreBuffer> {
        self.require_recovery_catalog(op)?;
        if !self.pack_resolve_shell_artifact_completed() || self.shell_file.is_some() {
            return Err(OriginalAuthorityError::unavailable().into());
        }
        let Some(PackResolveSource::Registered(candidate)) = &self.pack_resolve_source else {
            return Err(OriginalAuthorityError::unavailable().into());
        };
        let Some(mut prepared) = self
            .setup_projections
            .take_if(|state| state.observation.is_none())
        else {
            return Err(OriginalAuthorityError::unavailable().into());
        };
        let selections = field(candidate, "content_projections")?;
        let cleanup_before = op.cleanup.receipt();
        let result: Result<CoreValue> = (|| {
            let base = field(candidate, "base")?;
            let base_id = field(&base, "pack_id")?;
            let dependencies = self.projection_base_dependencies(text(&base_id)?)?;
            let selected = selected_pins(
                op,
                budget,
                candidate,
                &prepared.admitted,
                &dependencies,
                |id| self.review_pack_digest(id),
                |id| self.review_pack_dependencies(id),
            )?;
            resolve_setup_projections(
                op,
                budget,
                &selections,
                &selected,
                &self.source,
                &prepared.user_data,
            )
        })();
        op.check(OriginalAuthorityStage::Source)?;
        let cleanup_unchanged = op.cleanup.receipt().unchanged_since(cleanup_before);
        let mut output = inspection_result(scope, budget)?;
        let observation = match result {
            Ok(_) if !cleanup_unchanged => {
                return Err(OriginalAuthorityError::unsupported(
                    OriginalAuthorityStage::Close,
                    "Setup projection inspection cleanup is uncertain",
                )
                .into());
            }
            Ok(rows) => {
                output.append(b"{\"kind\":\"setup-projections\",\"rows\":")?;
                output.append(rows.encode_guest(budget)?.as_bytes())?;
                output.append(b"}}")?;
                Ok(rows)
            }
            Err(error) if is_domain_error(&error) && cleanup_unchanged => {
                // The typed error stays in native custody through the resolve.
                output.append(b"{\"kind\":\"setup-projections-error\"}}")?;
                Err(error)
            }
            Err(error) => return Err(error.into()),
        };
        prepared.observation = Some(observation);
        self.setup_projections = Some(prepared);
        Ok(output.finish()?)
    }
}

fn is_domain_error(error: &OriginalAuthorityError) -> bool {
    matches!(
        error.class,
        "builtins.ValueError"
            | "builtins.FileNotFoundError"
            | "builtins.UnicodeDecodeError"
            | "json.decoder.JSONDecodeError"
            | "core_runtime.pack_boundary.PackBoundaryError"
            | "core_runtime.external_pack_catalog_v4.ExternalPackCatalogDenied"
            | "core_runtime.profile_content_projection.ProfileContentProjectionError"
            | "tobkiri_protocol.errors.CanonicalizationError"
            | "tobkiri_protocol.errors.SchemaValidationError"
    ) && error.stage != OriginalAuthorityStage::Close
        && !matches!(
            error.cause.as_ref(),
            Some(
                OriginalAuthorityCause::Capacity
                    | OriginalAuthorityCause::Cancelled
                    | OriginalAuthorityCause::Deadline
            )
        )
}

fn selected_pins<'catalog, S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    budget: &Arc<dyn AllocationBudget>,
    candidate: &CoreValue,
    admitted: &CoreValue,
    base_dependencies: &CoreValue,
    pin: impl Fn(&str) -> Result<Option<&'catalog str>>,
    dependencies: impl Fn(&str) -> Result<&'catalog CoreValue>,
) -> Result<CoreValue> {
    let mut queue = Queue::new(op)?;
    for role in ["base", "shell"] {
        queue.push(field(&field(candidate, role)?, "pack_id")?, budget)?;
    }
    let declared = field(candidate, "packs")?;
    for entry in array(&declared)?.iter() {
        queue.push(field(&entry, "pack_id")?, budget)?;
    }
    for entry in array(base_dependencies)?.iter() {
        let id = field(&entry, "pack_id")?;
        let expected = field(&entry, "artifact_digest")?;
        if pin(text(&id)?)? != Some(text(&expected)?) {
            return Err(OriginalAuthorityError::unavailable());
        }
        queue.push(id, budget)?;
    }
    for id in array(admitted)?.iter() {
        queue.push(id, budget)?;
    }
    let mut effective =
        CoreValue::array_builder_incremental(budget, MAX_BYTES).map_err(|_| graph_capacity())?;
    let mut position = 0;
    while position < queue.ids().len() {
        op.check(OriginalAuthorityStage::Source)?;
        let id = queue.ids()[position].share();
        position += 1;
        let name = text(&id)?;
        let digest = pin(name)?.ok_or_else(OriginalAuthorityError::unavailable)?;
        let digest = CoreValue::string(digest, budget).map_err(|_| graph_capacity())?;
        let entry = CoreValue::object_shared(
            [
                Ok(("identity", id.share())),
                Ok(("artifact_digest", digest)),
            ]
            .into_iter(),
            budget,
        )
        .map_err(|_| graph_capacity())?;
        effective.push(entry).map_err(|_| graph_capacity())?;
        for dependency in array(dependencies(name)?)?.iter() {
            queue.push(dependency, budget)?;
        }
    }
    effective.finish().map_err(|_| graph_capacity())
}

fn field(value: &CoreValue, name: &str) -> Result<CoreValue> {
    value
        .get_key(name)
        .ok_or_else(OriginalAuthorityError::unavailable)
}

fn array(value: &CoreValue) -> Result<tobkiri_canon::CoreArray<'_>> {
    value
        .array()
        .ok_or_else(OriginalAuthorityError::unavailable)
}

fn text(value: &CoreValue) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(OriginalAuthorityError::unavailable)
}

fn graph_capacity() -> OriginalAuthorityError {
    OriginalAuthorityError::capacity(OriginalAuthorityStage::Source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::original_authority::definitions::tests::{operation, with_source};

    #[test]
    fn local_projection_read_allows_only_an_unchanged_known_outer_descriptor() {
        use crate::original_authority::OriginalAuthorityCloseReceipt;

        let outer_publication_lock = OriginalAuthorityCloseReceipt {
            open_files: 1,
            open_connections: 0,
            uncertain: false,
        };
        assert!(outer_publication_lock.unchanged_since(outer_publication_lock));
        assert!(
            !OriginalAuthorityCloseReceipt {
                open_files: 2,
                ..outer_publication_lock
            }
            .unchanged_since(outer_publication_lock)
        );
        assert!(
            !OriginalAuthorityCloseReceipt {
                uncertain: true,
                ..outer_publication_lock
            }
            .unchanged_since(outer_publication_lock)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn registered_projection_pins_are_limited_to_the_candidate_pack_closure() {
        with_source(|owner, publication, cancellation, budget| {
            let op = operation(publication, owner, cancellation);
            let parse = |bytes: &[u8]| CoreValue::parse_guest(bytes, budget).unwrap();
            let candidate = parse(
                br#"{"base":{"pack_id":"base"},"shell":{"pack_id":"shell"},
                                      "packs":[{"pack_id":"declared"}]}"#,
            );
            let admitted = parse(br#"["optional"]"#);
            let base_dependencies = parse(br#"[{"pack_id":"base-extra","artifact_digest":"b"}]"#);
            let shell_dependencies = parse(br#"["shell-child"]"#);
            let optional_dependencies = parse(br#"["optional-child","optional"]"#);
            let empty = parse(br#"[]"#);
            let result = selected_pins(
                &op,
                budget,
                &candidate,
                &admitted,
                &base_dependencies,
                |id| {
                    Ok(Some(match id {
                        "base-extra" => "b",
                        "unselected" => "outside",
                        _ => "current",
                    }))
                },
                |id| {
                    Ok(match id {
                        "shell" => &shell_dependencies,
                        "optional" => &optional_dependencies,
                        _ => &empty,
                    })
                },
            )
            .unwrap();
            let ids: Vec<_> = result
                .array()
                .unwrap()
                .iter()
                .map(|row| {
                    row.get_key("identity")
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect();
            assert_eq!(
                ids,
                [
                    "base",
                    "shell",
                    "declared",
                    "base-extra",
                    "optional",
                    "shell-child",
                    "optional-child"
                ]
            );
            let mismatched = parse(br#"[{"pack_id":"base-extra","artifact_digest":"old"}]"#);
            assert!(
                selected_pins(
                    &op,
                    budget,
                    &candidate,
                    &admitted,
                    &mismatched,
                    |_| Ok(Some("current")),
                    |_| Ok(&empty),
                )
                .is_err()
            );
            assert!(publication.receipt().verified());
        });
    }
}
