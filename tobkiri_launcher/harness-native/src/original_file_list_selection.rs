//! Select the exact ordinary Saved-to-Workspace route for original File effects.
use super::*;

const DEFAULTS_PROFILE: &str = "defaults";

static TOOL_BROKER_CALL: Route = Route {
    pack: "rumi_tool_broker_pack",
    function: "rumi_tool_broker_pack.tool-broker.invoke",
    contract: "tobkiri.service.tool.invoke.v1",
    operation: "rumi_tool_broker_pack.tool-invoke",
    variant: "rumi_tool_broker_pack.tool-broker.invoke.python",
    execution: PYTHON_HOST,
};

static TOOL_LOCAL_EXECUTE_CALL: Route = Route {
    pack: "rumi_tool_local_executor_pack",
    function: "rumi_tool_local_executor_pack.tool-executor.local",
    contract: "tobkiri.service.tool.execute.v1",
    operation: "rumi_tool_local_executor_pack.tool-local-execute",
    variant: "rumi_tool_local_executor_pack.tool-executor.local.python",
    execution: PYTHON_HOST,
};

static CALCULATOR_CALL: Route = Route {
    pack: "rumi_default_tools_pack",
    function: "rumi_default_tools_pack.calculator",
    contract: "tobkiri.service.tool.local.operation.v1",
    operation: "rumi_default_tools_pack.calculator-evaluate",
    variant: "rumi_default_tools_pack.calculator.python",
    execution: PYTHON_HOST,
};

static CHAT_MESSAGE_TOOL: Route = Route {
    function: "rumi_default_tools_pack.chat-message-tool",
    operation: "rumi_default_tools_pack.chat-message-operation",
    variant: "rumi_default_tools_pack.chat-message-tool.python",
    ..CALCULATOR_CALL
};

static CHAT_MESSAGE_SEND: Route = Route {
    function: "rumi_default_tools_pack.chat-message-send.service",
    contract: "tobkiri.service.chat.message.send.v1",
    operation: "rumi_default_tools_pack.chat-message-send",
    variant: "rumi_default_tools_pack.chat-message-send.service.python",
    ..CALCULATOR_CALL
};

static CHAT_MESSAGE_DELIVERY: Route = Route {
    function: "rumi_turn_runtime_pack.chat-message-deliver",
    contract: "tobkiri.action.chat.message.delivery.v1",
    operation: "rumi_turn_runtime_pack.chat-message-deliver",
    variant: "rumi_turn_runtime_pack.chat-message-deliver.python",
    ..SAVED_TURN
};

static FILES_READ_CALL: Route = Route {
    pack: "rumi_default_tools_pack",
    function: "rumi_default_tools_pack.files-read",
    contract: "tobkiri.service.tool.local.operation.v1",
    operation: "rumi_default_tools_pack.files-read-operation",
    variant: "rumi_default_tools_pack.files-read.python",
    execution: PYTHON_HOST,
};

static FILE_INSPECT_CALL: Route = Route {
    pack: "rumi_file_inspect_pack",
    function: "rumi_file_inspect_pack.file-inspect.service",
    contract: "tobkiri.service.file.inspect.v1",
    operation: "rumi_file_inspect_pack.file-inspect",
    variant: "rumi_file_inspect_pack.file-inspect.service.python",
    execution: PYTHON_HOST,
};

#[derive(Clone, Copy)]
struct FileListRelease {
    artifact: &'static str,
    executable_catalog: &'static str,
    revision: &'static str,
    implementation: &'static str,
}

impl FileListRelease {
    fn matches(self, pin: &OriginalRoutePin) -> bool {
        pin.artifact_digest() == self.artifact
            && pin.executable_catalog_digest() == self.executable_catalog
            && pin.contract_revision_digest() == self.revision
            && pin.function_implementation_digest() == self.implementation
    }
}

// These exact 1.0.0 artifact and executable-catalog digests are the current
// signed defaults release. The Default Tools artifact pin also binds its
// coding_file_list manifest entry, sha256:a8ae2eee3b76859cea0a42ede6e28bdabfcbf475bf02d59d6c420dffb3f9cfa7.
const TOOL_BROKER_RELEASE: FileListRelease = FileListRelease {
    artifact: "sha256:cfa2b0db45eb875a02488292425ff4f74109adaec155e3a25f93f6b68467be69",
    executable_catalog: "sha256:4d47fff7657ea26047ee613046e57605d59df518a4b1e1fd4b68b250c9f3d19d",
    revision: "sha256:03b796925ffa3030ac9f3577a71c4283b185b12f60c7856409f6979df3ec2aad",
    implementation: "sha256:b60becc683d24e3fee2125b59ae11e7fd0b53aa694ed76d26e8f8992c06b2c29",
};

const LOCAL_EXECUTOR_RELEASE: FileListRelease = FileListRelease {
    artifact: "sha256:02d7a42e3b30d3be37fbdb0c7e4b620ddfe7f3ed407279cc0f60fdbb4685c27f",
    executable_catalog: "sha256:ff130509dc1c532ecc2bf3577be969e22b465c95cd5c301b34df03d2e56006f7",
    revision: "sha256:ed2eba5075751888f2889bcc404c72e63263c629a0d2a1aff043fade09b0c0eb",
    implementation: "sha256:164d33af011f4edc2d93e6d2396219fca545b04cdab1f2309614de1470f46631",
};

const CALCULATOR_RELEASE: FileListRelease = FileListRelease {
    artifact: "sha256:c4d2abe8343951e9e1584b081d4c39bca5df9f0301e29c11f8864fdf21679863",
    executable_catalog: "sha256:544883484af3893f372e57afb07b6977eb5fc9721ae58bcc380c050ad7c7e771",
    revision: "sha256:2b254928ebb060594ad3c817b081bac74ab488a37388563ddb89907550da6914",
    implementation: "sha256:e11999254839656dccf8dcde182ed9ed329a9352518b3e3cdb359cae6f3826aa",
};

const FILES_READ_RELEASE: FileListRelease = FileListRelease {
    artifact: "sha256:c4d2abe8343951e9e1584b081d4c39bca5df9f0301e29c11f8864fdf21679863",
    executable_catalog: "sha256:544883484af3893f372e57afb07b6977eb5fc9721ae58bcc380c050ad7c7e771",
    revision: "sha256:2b254928ebb060594ad3c817b081bac74ab488a37388563ddb89907550da6914",
    implementation: "sha256:5bd7c2a6361ecedf78d18715bffbe24202a986d49e695388155e0e3dc94d973d",
};

const FILE_INSPECT_RELEASE: FileListRelease = FileListRelease {
    artifact: "sha256:3d6503775f3929acd4c34e9f6fd82f48fef88e64b4947569311b0a5928df057c",
    executable_catalog: "sha256:169879608a2087ec56d08d07964ec862a65d5d2b765363182bb0ce8ea2355902",
    revision: "sha256:120000de7f447efd8b7973c23cf293a22ec144fe49d8a1eb08c9aea73d30345b",
    implementation: "sha256:cc2d13088172213db17ea7d3227cb2e38c42a1b150af416b50a49a870a4ca9ae",
};

const FILE_READ_RELEASE: FileListRelease = FileListRelease {
    artifact: "sha256:d23b280b54750b767af6b1edab30ac9079eecf33794ae0ffef9aa5415f85fab1",
    executable_catalog: "sha256:07020e65f20e4a8031790edb6862ad3a958bcc91dcfeb6862cd35a2d2e2ff583",
    revision: FILE_INSPECT_RELEASE.revision,
    implementation: "sha256:c3f09f5d4bf2e67376b441f73395c09f699c9ea77ada81948f0ae15678807dcb",
};

const FILE_SEARCH_RELEASE: FileListRelease = FileListRelease {
    artifact: "sha256:894e693ab8dfc5d0def7bbb427563ba7075cfaab9e798fdbc791da3af0d437d1",
    executable_catalog: "sha256:f10960e90c0e2de97b2d57151f0fc3ea6f206ea5d7f019a11f3a7042794629f3",
    revision: FILE_INSPECT_RELEASE.revision,
    implementation: "sha256:b9424474209bf4d268410d8e531b1cb28e138731c543bfda76757be11fc00ba5",
};

const WORKSPACE_RELEASE: FileListRelease = FileListRelease {
    artifact: "sha256:0ba8ccb137185dabe87e63ca11296ca5d10a18885ca1e9ab1ec6ec9490d6f349",
    executable_catalog: "sha256:0eb680282fe3fdfb339c4ba0d9103931f61cc9480674db0ee053366555b340ea",
    revision: "sha256:71356e27c97eb72918a59d95fa91b06efaf3b759842080f5a59e91272e369b1a",
    implementation: "sha256:6a66ac3cfe3bc3395c8cc179d14938509b352c698925454a572811fa2ecbae60",
};

#[cfg(test)]
const FILE_LIST_RELEASES: [FileListRelease; 5] = [
    TOOL_BROKER_RELEASE,
    LOCAL_EXECUTOR_RELEASE,
    FILES_READ_RELEASE,
    FILE_INSPECT_RELEASE,
    WORKSPACE_RELEASE,
];

#[cfg(test)]
const FILE_LIST_ROUTES: [&Route; 5] = [
    &TOOL_BROKER_CALL,
    &TOOL_LOCAL_EXECUTE_CALL,
    &FILES_READ_CALL,
    &FILE_INSPECT_CALL,
    &original_media_inspect::WORKSPACE_RESOURCE_CALL,
];

/// The exact signed Saved-to-Workspace route for ordinary File operations.
pub struct OriginalFileListChoice<'a> {
    _active: &'a OriginalActiveProfile,
    pins: [OriginalRoutePin; 5],
}

impl<'a> OriginalFileListChoice<'a> {
    /// Select the ordinary list route only from the current signed defaults Profile.
    pub fn select(
        active: &'a OriginalActiveProfile,
        budget: &Arc<dyn AllocationBudget>,
    ) -> std::result::Result<Option<Self>, OriginalRouteSelectionError> {
        let Some(pins) = select_file_list_records(active.records(), budget)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            _active: active,
            pins,
        }))
    }

    /// Return the five signed grants in caller order, from Saved to Workspace.
    pub fn pins(&self) -> &[OriginalRoutePin; 5] {
        &self.pins
    }

    /// A selected release may use read only when it contains the signed read hook.
    pub fn permits_read(&self) -> bool {
        FILE_READ_RELEASE.matches(&self.pins[3]) || self.permits_search()
    }

    /// Permit search only on the exact File release with the signed search hook.
    pub fn permits_search(&self) -> bool {
        FILE_SEARCH_RELEASE.matches(&self.pins[3])
    }
}

/// The exact ordinary saved-tool route and its interactive approval-policy anchor.
pub struct OriginalSavedToolPolicyChoice<'a> {
    _active: &'a OriginalActiveProfile,
    route: SavedToolPolicyPins,
}

struct SavedToolPolicyPins {
    ordinary: [OriginalRoutePin; 5],
    side_chat: Option<[OriginalRoutePin; 2]>,
    calculator: Option<OriginalRoutePin>,
    incoming: Option<[OriginalRoutePin; 5]>,
}

impl<'a> OriginalSavedToolPolicyChoice<'a> {
    /// Select the signed ordinary Saved Turn tool-policy route.
    ///
    /// The optional Calculator pin is present only for its exact signed release.
    /// This records route identity; approval and effect checks remain required.
    pub fn select(
        active: &'a OriginalActiveProfile,
        budget: &Arc<dyn AllocationBudget>,
    ) -> std::result::Result<Option<Self>, OriginalRouteSelectionError> {
        let Some(route) = select_saved_tool_policy_records(active.records(), budget)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            _active: active,
            route,
        }))
    }

    /// Return the required chain in caller order, ending at the policy anchor.
    pub fn pins(&self) -> &[OriginalRoutePin; 5] {
        &self.route.ordinary
    }

    /// Return the signed Shell-to-Side-Chat and Side-Chat-to-Turn prefix.
    pub fn side_chat(&self) -> Option<&[OriginalRoutePin; 2]> {
        self.route.side_chat.as_ref()
    }

    /// Return the active Profile supplying the signed saved-tool choice.
    pub(crate) fn active(&self) -> &'a OriginalActiveProfile {
        self._active
    }

    /// Return the exact signed Local Executor-to-Calculator pin when available.
    pub fn calculator(&self) -> Option<&OriginalRoutePin> {
        self.route.calculator.as_ref()
    }

    /// Select the ordinary Local Executor's original delivery chain to the recipient Saved Turn.
    ///
    /// The send pin is interactive-only. This never represents an approved send or recipient.
    pub fn incoming_calculator(&self) -> Option<&[OriginalRoutePin; 5]> {
        self.route.incoming.as_ref()
    }
}

fn select_file_list_records(
    active: (&CoreValue, &CoreValue, &CoreValue),
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<[OriginalRoutePin; 5]>> {
    if !is_text(active.0, "profile_id", DEFAULTS_PROFILE) {
        return Ok(None);
    }
    let Some(records) = selected_desktop_shell_records(active, budget)? else {
        return Ok(None);
    };
    let Some([broker, local_executor]) =
        select_tool_broker_executor(&records, SAVED_ORCHESTRATION_CALLER)?
    else {
        return Ok(None);
    };
    let Some(files_read) = records.select_route(local_executor.function_id(), &FILES_READ_CALL)?
    else {
        return Ok(None);
    };
    let Some(file_inspect) = records.select_route(files_read.function_id(), &FILE_INSPECT_CALL)?
    else {
        return Ok(None);
    };
    let Some(workspace) = records.select_route(
        file_inspect.function_id(),
        &original_media_inspect::WORKSPACE_RESOURCE_CALL,
    )?
    else {
        return Ok(None);
    };

    if !FILES_READ_RELEASE.matches(&files_read)
        || ![FILE_INSPECT_RELEASE, FILE_READ_RELEASE, FILE_SEARCH_RELEASE]
            .iter()
            .any(|release| release.matches(&file_inspect))
        || !WORKSPACE_RELEASE.matches(&workspace)
    {
        return Ok(None);
    }
    let pins = [broker, local_executor, files_read, file_inspect, workspace];
    Ok(Some(pins))
}

fn select_saved_tool_policy_records(
    active: (&CoreValue, &CoreValue, &CoreValue),
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<SavedToolPolicyPins>> {
    if !is_text(active.0, "profile_id", DEFAULTS_PROFILE) {
        return Ok(None);
    }
    let Some(records) = selected_desktop_shell_records(active, budget)? else {
        return Ok(None);
    };
    let Some([turn, orchestration]) = select_ordinary_saved_chain(&records, &SAVED_ORCHESTRATION)?
    else {
        return Ok(None);
    };
    let Some([broker, local_executor]) =
        select_tool_broker_executor(&records, orchestration.function_id())?
    else {
        return Ok(None);
    };
    let Some(policy_anchor) = records.select_reviewer_policy_anchor()? else {
        return Ok(None);
    };
    if policy_anchor.caller_function_id() != local_executor.function_id() {
        return Ok(None);
    }

    let calculator = records
        .select_route(local_executor.function_id(), &CALCULATOR_CALL)?
        .filter(|pin| CALCULATOR_RELEASE.matches(pin));
    let side_chat = match select_turn_entry(&records, true, &SAVED_TURN)? {
        Some((Some(side), side_turn)) => Some([side, side_turn]),
        _ => None,
    };
    let incoming = if calculator.is_some() {
        select_incoming_calculator_route(&records)?
    } else {
        None
    };
    Ok(Some(SavedToolPolicyPins {
        ordinary: [turn, orchestration, broker, local_executor, policy_anchor],
        side_chat,
        calculator,
        incoming,
    }))
}

fn select_incoming_calculator_route(
    records: &Records<'_>,
) -> Result<Option<[OriginalRoutePin; 5]>> {
    let Some(tool) = records.select_route(TOOL_LOCAL_EXECUTE_CALL.function, &CHAT_MESSAGE_TOOL)?
    else {
        return Ok(None);
    };
    let Some(effect) = records.select_route(tool.function_id(), &COORDINATOR)? else {
        return Ok(None);
    };
    let Some(send) = records.select_interactive_route(effect.function_id(), &CHAT_MESSAGE_SEND)?
    else {
        return Ok(None);
    };
    let Some(delivery) = records.select_route(send.function_id(), &CHAT_MESSAGE_DELIVERY)? else {
        return Ok(None);
    };
    let Some(recipient) = records.select_route(delivery.function_id(), &SAVED_TURN)? else {
        return Ok(None);
    };
    Ok(Some([tool, effect, send, delivery, recipient]))
}

fn select_tool_broker_executor(
    records: &Records<'_>,
    caller: &str,
) -> Result<Option<[OriginalRoutePin; 2]>> {
    let Some(broker) = records.select_route(caller, &TOOL_BROKER_CALL)? else {
        return Ok(None);
    };
    if !TOOL_BROKER_RELEASE.matches(&broker) {
        return Ok(None);
    }
    let Some(local_executor) =
        records.select_route(broker.function_id(), &TOOL_LOCAL_EXECUTE_CALL)?
    else {
        return Ok(None);
    };
    if !LOCAL_EXECUTOR_RELEASE.matches(&local_executor) {
        return Ok(None);
    }
    Ok(Some([broker, local_executor]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tobkiri_canon::AllocationError;

    struct TestBudget;

    impl AllocationBudget for TestBudget {
        fn reserve(&self, _: AllocationRequest) -> std::result::Result<(), AllocationError> {
            Ok(())
        }

        fn release(&self, _: u64) {}
    }

    #[test]
    fn tool_broker_release_matches_the_shipped_profile_and_executable_catalog() {
        let profile: Value = serde_json::from_str(include_str!(
            "../../../tobkiri_runtime/ecosystem/defaultspack/v4/defaults.profile.lock.v5.json"
        ))
        .unwrap();
        let catalog: Value = serde_json::from_str(include_str!(
            "../../../tobkiri_runtime/ecosystem/defaultspack/v4/packs/rumi_tool_broker_pack.executables.v4.json"
        ))
        .unwrap();
        let pin = profile["variant_pins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pin| pin["variant_id"] == TOOL_BROKER_CALL.variant)
            .unwrap();
        let variant = catalog["variants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|variant| variant["variant_id"] == TOOL_BROKER_CALL.variant)
            .unwrap();
        let operation = variant["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|operation| operation["operation_id"] == TOOL_BROKER_CALL.operation)
            .unwrap();
        assert_eq!(pin["artifact_digest"], TOOL_BROKER_RELEASE.artifact);
        assert_eq!(
            pin["executable_catalog_digest"],
            TOOL_BROKER_RELEASE.executable_catalog
        );
        assert_eq!(
            catalog["materialization_catalog_digest"],
            TOOL_BROKER_RELEASE.executable_catalog
        );
        assert_eq!(operation["revision_digest"], TOOL_BROKER_RELEASE.revision);
        assert_eq!(
            variant["implementation_digest"],
            TOOL_BROKER_RELEASE.implementation
        );
    }

    fn file_list_fixture() -> Value {
        file_list_fixture_with_release(FILE_INSPECT_RELEASE)
    }

    fn file_list_fixture_with_release(file_release: FileListRelease) -> Value {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        const SHELL: &str = "shell.tauri.default";
        let shell = json!({
            "contract_id": "app.shell.v1",
            "provider_id": SHELL,
            "pack_id": SHELL,
            "artifact_digest": Digest::hash(b"shell artifact").as_str(),
            "executable_artifact_digest": Digest::hash(b"shell executable").as_str(),
            "definition_revision": Digest::hash(b"shell revision").as_str(),
            "architecture": "arm64",
            "platform": "macos"
        });
        let mut plan_shell = shell.clone();
        plan_shell["definition_digest"] = json!(Digest::hash(b"shell definition").as_str());
        let mut fixture = json!({
            "profile": {
                "profile_id": DEFAULTS_PROFILE,
                "shell": shell,
                "packs": [],
                "requested_edges": [],
                "authority_references": [],
                "profile_authority_snapshot_digest":
                    "sha256:0df912a62eed85abe0cadd3f18e5e419d2b011f7be059759fe71537879bdb276"
            },
            "lock": {"shell": shell, "variant_pins": []},
            "plan": {"shell": plan_shell, "bindings": []}
        });

        let mut releases = FILE_LIST_RELEASES;
        releases[3] = file_release;
        for (index, route) in FILE_LIST_ROUTES.into_iter().enumerate() {
            let caller = if index == 0 {
                SAVED_ORCHESTRATION_CALLER
            } else {
                FILE_LIST_ROUTES[index - 1].function
            };
            add_fixture_grant(
                &mut fixture,
                caller,
                route,
                releases[index],
                "profile_grant",
                &budget,
            );
        }
        fixture
    }

    fn add_fixture_grant(
        fixture: &mut Value,
        caller: &str,
        route: &Route,
        release: FileListRelease,
        authority_mode: &str,
        budget: &Arc<dyn AllocationBudget>,
    ) {
        let snapshot = fixture["profile"]["profile_authority_snapshot_digest"]
            .as_str()
            .unwrap();
        let reference = authority_reference(caller, route, snapshot, budget).unwrap();
        let scope = json!({
            "capability": "operation.invoke",
            "semantics_digest": release.revision,
            "dimensions": {
                "operation": [route.operation],
                "contract": [route.contract]
            },
            "quotas": {},
            "opaque": false,
            "exact_request_digest": null
        });
        let scope_digest = CoreValue::parse_guest(&serde_json::to_vec(&scope).unwrap(), budget)
            .unwrap()
            .digest_guest(budget)
            .unwrap();
        let authority_reference = format!("authority-ref:{}", reference.hex());
        let pin = json!({
            "pack_id": route.pack,
            "variant_id": route.variant,
            "artifact_digest": release.artifact,
            "executable_catalog_digest": release.executable_catalog,
            "platform": PLATFORM,
            "architecture": ARCHITECTURE,
            "runtime_abi": RUNTIME_ABI,
            "backend": route.execution.backend,
            "execution_kind": route.execution.kind,
            "domain_kind": route.execution.domain
        });
        let mut binding = pin.clone();
        binding["caller_function_id"] = json!(caller);
        binding["contract_id"] = json!(route.contract);
        binding["operation_id"] = json!(route.operation);
        binding["authority_mode"] = json!(authority_mode);
        binding["authority_reference"] = json!(authority_reference.clone());
        binding["requested_scope_digest"] = json!(scope_digest.as_str());
        binding["adapter_digests"] = json!([]);
        binding["function_principal"] = json!({
            "function_id": route.function,
            "operation_id": route.operation,
            "parent_artifact_digest": release.artifact,
            "contract_revision_digest": release.revision,
            "function_implementation_digest": release.implementation
        });

        let packs = fixture["profile"]["packs"].as_array_mut().unwrap();
        if !packs.iter().any(|pack| pack["pack_id"] == route.pack) {
            packs.push(json!({
                "pack_id": route.pack,
                "role": "provider",
                "artifact_digest": release.artifact
            }));
        }
        fixture["profile"]["authority_references"]
            .as_array_mut()
            .unwrap()
            .push(json!(authority_reference));
        fixture["profile"]["requested_edges"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "caller_function_id": caller,
                "target_provider_id": route.function,
                "contract_id": route.contract,
                "operation_id": route.operation,
                "authority_mode": authority_mode,
                "authority_reference": authority_reference.clone(),
                "requested_scope_template": scope
            }));
        let pins = fixture["lock"]["variant_pins"].as_array_mut().unwrap();
        if !pins.contains(&pin) {
            pins.push(pin);
        }
        fixture["plan"]["bindings"]
            .as_array_mut()
            .unwrap()
            .push(binding);
    }

    fn select(fixture: &Value) -> Result<Option<[OriginalRoutePin; 5]>> {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let [profile, lock, plan] = ["profile", "lock", "plan"].map(|field| {
            CoreValue::parse_guest(&serde_json::to_vec(&fixture[field]).unwrap(), &budget).unwrap()
        });
        select_file_list_records((&profile, &lock, &plan), &budget)
    }

    fn saved_tool_policy_fixture(include_calculator: bool) -> Value {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let mut fixture = file_list_fixture();
        add_fixture_grant(
            &mut fixture,
            TURN_SHELL_CALLER,
            &SAVED_TURN,
            TOOL_BROKER_RELEASE,
            "profile_grant",
            &budget,
        );
        add_fixture_grant(
            &mut fixture,
            SAVED_TURN_CALLER,
            &SAVED_ORCHESTRATION,
            TOOL_BROKER_RELEASE,
            "profile_grant",
            &budget,
        );
        add_fixture_grant(
            &mut fixture,
            REVIEWER_POLICY_CALLER,
            &REVIEWER_POLICY_ANCHOR,
            TOOL_BROKER_RELEASE,
            "interactive_only",
            &budget,
        );
        if include_calculator {
            add_fixture_grant(
                &mut fixture,
                TOOL_LOCAL_EXECUTE_CALL.function,
                &CALCULATOR_CALL,
                CALCULATOR_RELEASE,
                "profile_grant",
                &budget,
            );
        }
        fixture
    }

    fn select_saved_tool_policy(fixture: &Value) -> Result<Option<SavedToolPolicyPins>> {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let [profile, lock, plan] = ["profile", "lock", "plan"].map(|field| {
            CoreValue::parse_guest(&serde_json::to_vec(&fixture[field]).unwrap(), &budget).unwrap()
        });
        select_saved_tool_policy_records((&profile, &lock, &plan), &budget)
    }

    fn remove_route_grant(fixture: &mut Value, caller: &str, route: &Route) {
        fixture["profile"]["requested_edges"]
            .as_array_mut()
            .unwrap()
            .retain(|edge| {
                edge["caller_function_id"] != caller || edge["operation_id"] != route.operation
            });
        fixture["plan"]["bindings"]
            .as_array_mut()
            .unwrap()
            .retain(|binding| {
                binding["caller_function_id"] != caller
                    || binding["operation_id"] != route.operation
            });
    }

    fn remove_grant(fixture: &mut Value, index: usize) {
        let route = FILE_LIST_ROUTES[index];
        let caller = if index == 0 {
            SAVED_ORCHESTRATION_CALLER
        } else {
            FILE_LIST_ROUTES[index - 1].function
        };
        fixture["profile"]["requested_edges"]
            .as_array_mut()
            .unwrap()
            .retain(|edge| {
                edge["caller_function_id"] != caller || edge["operation_id"] != route.operation
            });
        fixture["plan"]["bindings"]
            .as_array_mut()
            .unwrap()
            .retain(|binding| {
                binding["caller_function_id"] != caller
                    || binding["operation_id"] != route.operation
            });
    }

    #[test]
    fn selects_only_the_exact_signed_defaults_route_in_caller_order() {
        let fixture = file_list_fixture();
        let pins = select(&fixture).unwrap().unwrap();
        assert_eq!(
            pins.iter()
                .map(|pin| (pin.caller_function_id().to_owned(), pin.function_id()))
                .collect::<Vec<_>>(),
            vec![
                (
                    SAVED_ORCHESTRATION_CALLER.to_owned(),
                    TOOL_BROKER_CALL.function,
                ),
                (
                    TOOL_BROKER_CALL.function.to_owned(),
                    TOOL_LOCAL_EXECUTE_CALL.function,
                ),
                (
                    TOOL_LOCAL_EXECUTE_CALL.function.to_owned(),
                    FILES_READ_CALL.function,
                ),
                (
                    FILES_READ_CALL.function.to_owned(),
                    FILE_INSPECT_CALL.function,
                ),
                (
                    FILE_INSPECT_CALL.function.to_owned(),
                    original_media_inspect::WORKSPACE_RESOURCE_CALL.function,
                ),
            ]
        );
        for (pin, release) in pins.iter().zip(FILE_LIST_RELEASES) {
            assert_eq!(pin.artifact_digest(), release.artifact);
            assert_eq!(pin.executable_catalog_digest(), release.executable_catalog);
            assert_eq!(pin.contract_revision_digest(), release.revision);
            assert_eq!(pin.function_implementation_digest(), release.implementation);
            assert_eq!(pin.backend(), "tobkiri.python-host-v4");
            assert_eq!(pin.execution_kind(), "host_extension");
            assert_eq!(pin.domain_kind(), "dedicated_process");
        }
    }

    #[test]
    fn admits_each_file_effect_only_for_its_complete_signed_release() {
        let legacy = select(&file_list_fixture()).unwrap().unwrap();
        assert!(!FILE_READ_RELEASE.matches(&legacy[3]));
        assert!(!FILE_SEARCH_RELEASE.matches(&legacy[3]));
        let reading = select(&file_list_fixture_with_release(FILE_READ_RELEASE))
            .unwrap()
            .unwrap();
        assert!(FILE_READ_RELEASE.matches(&reading[3]));
        assert!(!FILE_SEARCH_RELEASE.matches(&reading[3]));
        let searching = select(&file_list_fixture_with_release(FILE_SEARCH_RELEASE))
            .unwrap()
            .unwrap();
        assert!(FILE_SEARCH_RELEASE.matches(&searching[3]));

        let mixed = FileListRelease {
            executable_catalog: FILE_INSPECT_RELEASE.executable_catalog,
            ..FILE_READ_RELEASE
        };
        assert!(
            select(&file_list_fixture_with_release(mixed))
                .unwrap()
                .is_none()
        );
        let mixed = FileListRelease {
            executable_catalog: FILE_READ_RELEASE.executable_catalog,
            ..FILE_SEARCH_RELEASE
        };
        assert!(
            select(&file_list_fixture_with_release(mixed))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_each_missing_hop_and_a_non_defaults_profile() {
        for index in 0..FILE_LIST_ROUTES.len() {
            let mut fixture = file_list_fixture();
            remove_grant(&mut fixture, index);
            assert!(select(&fixture).unwrap().is_none(), "route index {index}");
        }

        let mut other_profile = file_list_fixture();
        other_profile["profile"]["profile_id"] = json!("another-profile");
        assert!(select(&other_profile).unwrap().is_none());
    }

    #[test]
    fn selects_the_ordinary_saved_tool_chain_and_exact_optional_calculator() {
        let fixture = saved_tool_policy_fixture(true);
        let SavedToolPolicyPins {
            ordinary: pins,
            calculator,
            side_chat,
            incoming,
        } = select_saved_tool_policy(&fixture).unwrap().unwrap();
        assert!(side_chat.is_none());
        assert!(incoming.is_none());
        assert_eq!(
            pins.iter()
                .map(|pin| (pin.caller_function_id().to_owned(), pin.function_id()))
                .collect::<Vec<_>>(),
            vec![
                (TURN_SHELL_CALLER.to_owned(), SAVED_TURN.function),
                (SAVED_TURN_CALLER.to_owned(), SAVED_ORCHESTRATION.function),
                (
                    SAVED_ORCHESTRATION_CALLER.to_owned(),
                    TOOL_BROKER_CALL.function,
                ),
                (
                    TOOL_BROKER_CALL.function.to_owned(),
                    TOOL_LOCAL_EXECUTE_CALL.function,
                ),
                (
                    TOOL_LOCAL_EXECUTE_CALL.function.to_owned(),
                    REVIEWER_POLICY_ANCHOR.function,
                ),
            ]
        );
        assert!(TOOL_BROKER_RELEASE.matches(&pins[2]));
        assert!(LOCAL_EXECUTOR_RELEASE.matches(&pins[3]));
        assert_eq!(pins[4].operation_id(), REVIEWER_POLICY_ANCHOR.operation);
        let calculator = calculator.unwrap();
        assert_eq!(
            calculator.caller_function_id(),
            TOOL_LOCAL_EXECUTE_CALL.function
        );
        assert_eq!(calculator.operation_id(), CALCULATOR_CALL.operation);
        assert!(CALCULATOR_RELEASE.matches(&calculator));

        let selection = select_saved_tool_policy(&saved_tool_policy_fixture(false))
            .unwrap()
            .unwrap();
        assert!(selection.calculator.is_none());
    }

    #[test]
    fn side_chat_calculator_requires_both_signed_entry_grants() {
        let mut fixture = saved_tool_policy_fixture(true);
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for (caller, target) in [
            (TURN_SHELL_CALLER, &SIDE_CHAT_TURN),
            (SIDE_CHAT_TURN.function, &SAVED_TURN),
        ] {
            add_fixture_grant(
                &mut fixture,
                caller,
                target,
                TOOL_BROKER_RELEASE,
                "profile_grant",
                &budget,
            );
        }
        let selection = select_saved_tool_policy(&fixture).unwrap().unwrap();
        let [side_chat, turn] = selection.side_chat.unwrap();
        assert_eq!(side_chat.caller_function_id(), TURN_SHELL_CALLER);
        assert_eq!(side_chat.operation_id(), SIDE_CHAT_TURN.operation);
        assert_eq!(turn.caller_function_id(), side_chat.function_id());
        assert_eq!(turn.operation_id(), SAVED_TURN.operation);
        assert_eq!(
            selection.ordinary[1].caller_function_id(),
            turn.function_id()
        );
        assert!(CALCULATOR_RELEASE.matches(&selection.calculator.unwrap()));

        for (caller, target) in [
            (TURN_SHELL_CALLER, &SIDE_CHAT_TURN),
            (SIDE_CHAT_TURN.function, &SAVED_TURN),
        ] {
            let mut missing = fixture.clone();
            remove_route_grant(&mut missing, caller, target);
            let selection = select_saved_tool_policy(&missing).unwrap().unwrap();
            assert!(selection.side_chat.is_none());
            assert!(selection.calculator.is_some());
        }
        remove_route_grant(&mut fixture, TURN_SHELL_CALLER, &SAVED_TURN);
        assert!(select_saved_tool_policy(&fixture).unwrap().is_none());
    }

    #[test]
    fn incoming_calculator_requires_its_own_approved_delivery_route() {
        let mut fixture = saved_tool_policy_fixture(true);
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let routes = [
            (
                TOOL_LOCAL_EXECUTE_CALL.function,
                &CHAT_MESSAGE_TOOL,
                CALCULATOR_RELEASE,
            ),
            (CHAT_MESSAGE_TOOL.function, &COORDINATOR, TOOL_BROKER_RELEASE),
            (COORDINATOR.function, &CHAT_MESSAGE_SEND, CALCULATOR_RELEASE),
            (
                CHAT_MESSAGE_SEND.function,
                &CHAT_MESSAGE_DELIVERY,
                TOOL_BROKER_RELEASE,
            ),
            (CHAT_MESSAGE_DELIVERY.function, &SAVED_TURN, TOOL_BROKER_RELEASE),
        ];
        for (caller, route, release) in routes {
            let mode = if route.operation == CHAT_MESSAGE_SEND.operation {
                "interactive_only"
            } else {
                "profile_grant"
            };
            add_fixture_grant(&mut fixture, caller, route, release, mode, &budget);
        }
        let selection = select_saved_tool_policy(&fixture).unwrap().unwrap();
        for (pin, (caller, route, _)) in selection.incoming.unwrap().iter().zip(routes) {
            assert_eq!(pin.caller_function_id(), caller);
            assert_eq!(pin.operation_id(), route.operation);
        }
        for (caller, route, _) in routes {
            let mut missing = fixture.clone();
            remove_route_grant(&mut missing, caller, route);
            let selection = select_saved_tool_policy(&missing).unwrap().unwrap();
            assert!(selection.incoming.is_none(), "missing {}", route.operation);
            assert!(selection.calculator.is_some());
        }

        for (document, key) in [("profile", "requested_edges"), ("plan", "bindings")] {
            let send = fixture[document][key]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|row| row["operation_id"] == CHAT_MESSAGE_SEND.operation)
                .unwrap();
            send["authority_mode"] = json!("profile_grant");
        }
        let selection = select_saved_tool_policy(&fixture).unwrap().unwrap();
        assert!(selection.incoming.is_none());
        assert!(selection.calculator.is_some());
    }

    #[test]
    fn rejects_missing_saved_tool_hops_and_noninteractive_policy_anchor() {
        let required_hops = [
            (TURN_SHELL_CALLER, &SAVED_TURN),
            (SAVED_TURN_CALLER, &SAVED_ORCHESTRATION),
            (SAVED_ORCHESTRATION_CALLER, &TOOL_BROKER_CALL),
            (TOOL_BROKER_CALL.function, &TOOL_LOCAL_EXECUTE_CALL),
            (REVIEWER_POLICY_CALLER, &REVIEWER_POLICY_ANCHOR),
        ];
        for (caller, route) in required_hops {
            let mut fixture = saved_tool_policy_fixture(false);
            remove_route_grant(&mut fixture, caller, route);
            assert!(
                select_saved_tool_policy(&fixture).unwrap().is_none(),
                "missing {} from {caller}",
                route.operation
            );
        }

        let mut profile_grant_anchor = saved_tool_policy_fixture(false);
        for edge in profile_grant_anchor["profile"]["requested_edges"]
            .as_array_mut()
            .unwrap()
        {
            if edge["operation_id"] == REVIEWER_POLICY_ANCHOR.operation {
                edge["authority_mode"] = json!("profile_grant");
            }
        }
        for binding in profile_grant_anchor["plan"]["bindings"]
            .as_array_mut()
            .unwrap()
        {
            if binding["operation_id"] == REVIEWER_POLICY_ANCHOR.operation {
                binding["authority_mode"] = json!("profile_grant");
            }
        }
        assert!(
            select_saved_tool_policy(&profile_grant_anchor)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn declines_an_unsupported_calculator_without_losing_the_signed_anchor() {
        let mut fixture = saved_tool_policy_fixture(true);
        for binding in fixture["plan"]["bindings"].as_array_mut().unwrap() {
            if binding["operation_id"] == CALCULATOR_CALL.operation {
                binding["function_principal"]["function_implementation_digest"] =
                    json!(Digest::hash(b"unsupported Calculator implementation").as_str());
            }
        }
        let selection = select_saved_tool_policy(&fixture).unwrap().unwrap();
        assert_eq!(
            selection.ordinary[4].operation_id(),
            REVIEWER_POLICY_ANCHOR.operation
        );
        assert!(selection.calculator.is_none());
    }

    #[test]
    fn rejects_release_and_route_mutations() {
        let mut wrong_file_release = file_list_fixture();
        let file_inspect = FILE_LIST_ROUTES[3];
        let wrong_file_digest = {
            let binding = wrong_file_release["plan"]["bindings"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|binding| binding["operation_id"] == file_inspect.operation)
                .unwrap();
            binding["artifact_digest"] =
                json!(Digest::hash(b"wrong File Inspect release").as_str());
            binding["function_principal"]["parent_artifact_digest"] =
                binding["artifact_digest"].clone();
            binding["artifact_digest"].clone()
        };
        let file_pack = wrong_file_release["profile"]["packs"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|pack| pack["pack_id"] == file_inspect.pack)
            .unwrap();
        file_pack["artifact_digest"] = wrong_file_digest.clone();
        let variant = wrong_file_release["lock"]["variant_pins"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|pin| pin["variant_id"] == file_inspect.variant)
            .unwrap();
        variant["artifact_digest"] = wrong_file_digest;
        assert!(select(&wrong_file_release).unwrap().is_none());

        let mut wrong_files_read_entry = file_list_fixture();
        let files_read = FILE_LIST_ROUTES[2];
        let wrong_catalog_digest = {
            let binding = wrong_files_read_entry["plan"]["bindings"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|binding| binding["operation_id"] == files_read.operation)
                .unwrap();
            binding["executable_catalog_digest"] =
                json!(Digest::hash(b"wrong Default Tools executable catalog").as_str());
            binding["executable_catalog_digest"].clone()
        };
        let variant = wrong_files_read_entry["lock"]["variant_pins"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|pin| pin["variant_id"] == files_read.variant)
            .unwrap();
        variant["executable_catalog_digest"] = wrong_catalog_digest;
        assert!(select(&wrong_files_read_entry).unwrap().is_none());

        let mut wrong_revision = file_list_fixture();
        let files_read = FILE_LIST_ROUTES[2];
        let wrong_revision_digest = Digest::hash(b"wrong files-read contract revision");
        for edge in wrong_revision["profile"]["requested_edges"]
            .as_array_mut()
            .unwrap()
        {
            if edge["operation_id"] == files_read.operation {
                edge["requested_scope_template"]["semantics_digest"] =
                    json!(wrong_revision_digest.as_str());
            }
        }
        let changed_scope = wrong_revision["profile"]["requested_edges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|edge| edge["operation_id"] == files_read.operation)
            .unwrap()["requested_scope_template"]
            .clone();
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let changed_scope_digest =
            CoreValue::parse_guest(&serde_json::to_vec(&changed_scope).unwrap(), &budget)
                .unwrap()
                .digest_guest(&budget)
                .unwrap();
        let binding = wrong_revision["plan"]["bindings"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|binding| binding["operation_id"] == files_read.operation)
            .unwrap();
        binding["function_principal"]["contract_revision_digest"] =
            json!(wrong_revision_digest.as_str());
        binding["requested_scope_digest"] = json!(changed_scope_digest.as_str());
        assert!(select(&wrong_revision).unwrap().is_none());

        let mut wrong_implementation = file_list_fixture();
        let binding = wrong_implementation["plan"]["bindings"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|binding| binding["operation_id"] == files_read.operation)
            .unwrap();
        binding["function_principal"]["function_implementation_digest"] =
            json!(Digest::hash(b"wrong files-read implementation").as_str());
        assert!(select(&wrong_implementation).unwrap().is_none());

        let mut media_route = file_list_fixture();
        let file_inspect = FILE_LIST_ROUTES[3];
        for edge in media_route["profile"]["requested_edges"]
            .as_array_mut()
            .unwrap()
        {
            if edge["operation_id"] == file_inspect.operation {
                edge["target_provider_id"] =
                    json!(original_media_inspect::FILE_INSPECT_MEDIA_CALL.function);
            }
        }
        for binding in media_route["plan"]["bindings"].as_array_mut().unwrap() {
            if binding["operation_id"] == file_inspect.operation {
                binding["function_principal"]["function_id"] =
                    json!(original_media_inspect::FILE_INSPECT_MEDIA_CALL.function);
            }
        }
        assert!(select(&media_route).unwrap().is_none());
    }
}
