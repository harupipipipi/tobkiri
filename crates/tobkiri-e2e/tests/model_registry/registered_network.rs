//! Authenticated streaming uses the saved route at each invocation.

#[path = "registered_network/structured_flow.rs"]
mod structured_flow;
#[path = "registered_network/structured_store.rs"]
mod structured_store;
#[cfg(unix)]
#[path = "registered_network/title_update.rs"]
mod title_update;

use super::*;
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener},
    path::Path,
    thread,
    time::{Duration, Instant},
};
use support::registry::{PROVIDER_COMMIT, PROVIDER_CONFIGURATION};
use tobkiri_canon::ids::ProfileId;
#[cfg(unix)]
use tobkiri_core::{
    CoreValue, LegacyConversationReadCandidate, LegacyConversationRecheck,
    NativeArtifactInspection, PreparedLegacyConversationRecheck,
};
#[cfg(unix)]
use tobkiri_store::LegacyRegistryDirectory;

#[cfg(unix)]
fn original_conversation_store_directory() -> LegacyRegistryDirectory {
    LegacyRegistryDirectory::parse("rumi_conversation_store_pack").unwrap()
}
use tobkiri_core::{ProfileStartBinding, RuntimeOwner, UiAttachment};
#[cfg(unix)]
use tobkiri_manifest::VerifiedPack;
use tobkiri_manifest::{
    PackManifest, PortDeclaration, Ports, RuntimeConfig, RuntimeSpec, ShapeDefinition, ShapeKind,
    UiDefinition,
};

const LLM: &str = "local.harness-chat.llm-provider@1.0";
const STRUCTURED_LLM: &str = "local.harness-chat.llm-provider@2.0";
const USER_INPUT: &str = "local.harness-chat.user-input@1.0";
const TURN_FLOW: &str = "local.harness-chat.turn-flow@1.0";
const ASSISTANT_OUTPUT: &str = "local.harness-chat.assistant-output@2.0";
const MODEL_RESPONSE: &str = "local.harness-chat.model-response@2.0";
const CHAT_STORE: &str = "local.harness-chat.conversation-store@1.0";
const STRUCTURED_CHAT_STORE: &str = "local.harness-chat.conversation-store@2.0";
const CHAT_MESSAGE_DATA: &str = "local.harness-chat.messages@1.0";
const TYPED_TOOL: &str = "local.acceptance-typed-tool.transform@1.0";
const MODEL_ROUTE: &str = "local.model-registry.routing@1.0";
const PROVIDER_ROUTE: &str = "local.provider-registry.routing@1.0";
const SAVED_PACK: &str = "local.saved-conversation";
const SAVED_MODEL: &str = "local.saved-conversation.model@1.0";
const SAVED_DATA: &str = "local.saved-conversation.data@1.0";
const CONVERSATION_FIXTURE: &str = include_str!("../../fixtures/saved-conversation-owner.json");
const UI: &str = "local.harness-chat";
const CHAT_WIT: &str = "wit/harness-chat.wit";
const STRUCTURED_CHAT_WIT: &str = "wit/harness-chat-v2.wit";
const SINGLE_PORT: &[u8] = br#"{"cardinality":"one","streams":{},"callbacks":{}}"#;

enum RegisteredChat {
    Legacy,
    Structured,
    StructuredFlow,
}

fn ports(shape: &str) -> Result<PortDeclaration> {
    let value = tobkiri_canon::ids::ShapeRef::parse(shape)?;
    Ok(PortDeclaration {
        shape: value.name,
        version: value.version,
        optional: false,
    })
}

fn manifest(id: &str, runtime: RuntimeSpec, wall_ms: u64) -> Result<PackManifest> {
    let mut permissions = registry::store_permissions();
    permissions.wasm.wall_ms = wall_ms;
    permissions.loops.max_wall_ms = wall_ms;
    Ok(PackManifest {
        format: "tobkiri.pack/1".into(),
        id: id.parse()?,
        version: "0.1.0".into(),
        publisher_key: None,
        runtime,
        shapes: vec![],
        ports: Ports::default(),
        inputs: vec![],
        flows: vec![],
        overlays: vec![],
        stores: vec![],
        permissions,
        ui: None,
        files: vec![],
    })
}

fn wasm(config: Option<&str>) -> RuntimeSpec {
    RuntimeSpec::Wasm {
        component: "component.wasm".into(),
        toolchain: "rust/1.94.0".into(),
        core_modules: BTreeMap::new(),
        config: config.map(|path| RuntimeConfig {
            path: path.into(),
            shape: None,
        }),
    }
}

fn define_shape(
    manifest: &mut PackManifest,
    reference: &str,
    kind: ShapeKind,
    wit: &str,
) -> Result<()> {
    let port = ports(reference)?;
    manifest.shapes.push(ShapeDefinition {
        name: port.shape,
        version: port.version,
        kind,
        wit: wit.into(),
    });
    Ok(())
}

fn streaming_packs(
    root: &Path,
    origins: &[String],
    wall_ms: u64,
    chat: &RegisteredChat,
) -> Result<[RegistryPack; 2]> {
    let structured = !matches!(chat, RegisteredChat::Legacy);
    let (artifact_var, provider_wit, ui_port) = if structured {
        (
            "TOBKIRI_TEST_REGISTERED_OPENAI_STRUCTURED_COMPONENT",
            "packs/local.openai-compat-provider/structured-wit/pack.wit",
            STRUCTURED_LLM,
        )
    } else {
        (
            "TOBKIRI_TEST_REGISTERED_OPENAI_COMPONENT",
            "packs/local.openai-compat-provider/wit/pack.wit",
            LLM,
        )
    };
    let artifact = std::env::var_os(artifact_var).with_context(|| {
        format!("set {artifact_var} to the source-built registered OpenAI component")
    })?;
    let repository = support::repo();
    let chat_wit = fs::read(repository.join("packs/shapes/harness-chat.wit"))?;
    let structured_wit = structured
        .then(|| fs::read(repository.join("packs/shapes/harness-chat-v2/harness-chat.wit")))
        .transpose()?;
    let core = fs::read(repository.join("crates/tobkiri-wit/wit/core/core.wit"))?;
    let mut ui = manifest(UI, RuntimeSpec::Data, wall_ms)?;
    let mut ui_files = BTreeMap::from([
        ("wit/deps/core.wit".into(), core.clone()),
        (
            "wit/llm-provider.shape.json".into(),
            br#"{"cardinality":"one","streams":{"chat":"chat-event"},"callbacks":{}}"#.to_vec(),
        ),
        (
            "ui/index.html".into(),
            b"<!doctype html><title>Registered chat acceptance</title>".to_vec(),
        ),
    ]);
    let mut provides = Vec::new();
    for (shape, path, wit) in [
        (LLM, CHAT_WIT, Some(&chat_wit)),
        (STRUCTURED_LLM, STRUCTURED_CHAT_WIT, structured_wit.as_ref()),
    ] {
        if let Some(wit) = wit {
            define_shape(&mut ui, shape, ShapeKind::Port, path)?;
            ui_files.insert(path.into(), wit.clone());
            provides.push(ports(shape)?);
        }
    }
    let ui_port = if matches!(chat, RegisteredChat::StructuredFlow) {
        define_shape(&mut ui, USER_INPUT, ShapeKind::Port, CHAT_WIT)?;
        define_shape(&mut ui, TURN_FLOW, ShapeKind::Flow, CHAT_WIT)?;
        define_shape(&mut ui, CHAT_MESSAGE_DATA, ShapeKind::Data, CHAT_WIT)?;
        define_shape(&mut ui, CHAT_STORE, ShapeKind::Port, CHAT_WIT)?;
        define_shape(
            &mut ui,
            STRUCTURED_CHAT_STORE,
            ShapeKind::Port,
            STRUCTURED_CHAT_WIT,
        )?;
        define_shape(
            &mut ui,
            MODEL_RESPONSE,
            ShapeKind::Port,
            STRUCTURED_CHAT_WIT,
        )?;
        define_shape(
            &mut ui,
            ASSISTANT_OUTPUT,
            ShapeKind::Port,
            STRUCTURED_CHAT_WIT,
        )?;
        ui.permissions.storage.private = false;
        let flow = "flows/turn.flow.json";
        ui.flows.push(flow.into());
        ui_files.extend([
            (
                flow.into(),
                include_bytes!("../../fixtures/harness-structured-tool.flow.json").to_vec(),
            ),
            (
                "wit/user-input.shape.json".into(),
                fs::read(repository.join("packs/local.harness-chat/wit/user-input.shape.json"))?,
            ),
            ("wit/turn-flow.shape.json".into(), SINGLE_PORT.to_vec()),
            ("wit/messages.shape.json".into(), SINGLE_PORT.to_vec()),
            (
                "wit/conversation-store.shape.json".into(),
                fs::read(
                    repository.join("packs/shapes/harness-chat-v2/conversation-store.shape.json"),
                )?,
            ),
            (
                "wit/model-response.shape.json".into(),
                fs::read(
                    repository.join("packs/shapes/harness-chat-v2/model-response.shape.json"),
                )?,
            ),
            (
                "wit/assistant-output.shape.json".into(),
                SINGLE_PORT.to_vec(),
            ),
        ]);
        for target in [
            STRUCTURED_LLM,
            ASSISTANT_OUTPUT,
            MODEL_RESPONSE,
            STRUCTURED_CHAT_STORE,
            TYPED_TOOL,
            SAVED_MODEL,
        ] {
            ui.ports.consumes.push(ports(target)?);
            ui.permissions.ports.insert(target.into());
        }
        USER_INPUT
    } else {
        ui_port
    };
    ui.ports.consumes.push(ports(ui_port)?);
    ui.permissions.ports.insert(ui_port.into());
    ui.ui = Some(UiDefinition {
        entry: "ui/index.html".into(),
        ports_used: vec![ui_port.parse()?],
    });
    let ui = registry::materialize(root, ui, ui_files)?;
    let mut openai = manifest(
        "local.openai-compat-provider",
        wasm(Some("config.json")),
        wall_ms,
    )?;
    openai.ports.provides = provides;
    openai.ports.consumes = vec![ports(MODEL_ROUTE)?, ports(PROVIDER_ROUTE)?];
    openai
        .permissions
        .ports
        .extend([MODEL_ROUTE.into(), PROVIDER_ROUTE.into()]);
    openai
        .permissions
        .network
        .origins
        .extend(origins.iter().cloned());
    let mut provider_files = BTreeMap::from([
        ("component.wasm".into(), fs::read(artifact)?),
        (
            "config.json".into(),
            serde_json::to_vec(&json!({"registered_models":true,"timeout_ms":20000}))?,
        ),
        (
            "wit/pack.wit".into(),
            fs::read(repository.join(provider_wit))?,
        ),
        ("wit/deps/harness-chat.wit".into(), chat_wit),
        ("wit/deps/core.wit".into(), core),
        (
            "wit/deps/core-v1-2.wit".into(),
            fs::read(repository.join("crates/tobkiri-wit/wit/core-v1-2/core.wit"))?,
        ),
        (
            "wit/deps/model-registry.wit".into(),
            fs::read(repository.join("packs/local.model-registry-rust/wit/pack.wit"))?,
        ),
        (
            "wit/deps/provider-registry.wit".into(),
            fs::read(repository.join("packs/local.provider-registry-rust/wit/pack.wit"))?,
        ),
    ]);
    if let Some(wit) = structured_wit {
        provider_files.insert("wit/deps/harness-chat-v2.wit".into(), wit);
    }
    let openai = registry::materialize(root, openai, provider_files)?;
    Ok([ui, openai])
}

fn structured_flow_packs(root: &Path, wall_ms: u64) -> Result<[RegistryPack; 3]> {
    let repository = support::repo();
    let core_wit = fs::read(repository.join("crates/tobkiri-wit/wit/core/core.wit"))?;
    let component_files = |variable, wit| -> Result<BTreeMap<String, Vec<u8>>> {
        let component = std::env::var_os(variable)
            .with_context(|| format!("set {variable} to the source-built component"))?;
        Ok(BTreeMap::from([
            ("component.wasm".into(), fs::read(component)?),
            ("wit/pack.wit".into(), fs::read(repository.join(wit))?),
            ("wit/deps/core.wit".into(), core_wit.clone()),
        ]))
    };

    let mut helper = manifest("local.harness-turn", wasm(None), wall_ms)?;
    helper.permissions.storage.private = false;
    helper.ports.provides = vec![ports(MODEL_RESPONSE)?, ports(ASSISTANT_OUTPUT)?];
    let mut helper_files = component_files(
        "TOBKIRI_TEST_HARNESS_TURN_COMPONENT",
        "packs/local.harness-turn/wit/pack.wit",
    )?;
    helper_files.extend([(
        "wit/deps/harness-chat-v2.wit".into(),
        fs::read(repository.join("packs/shapes/harness-chat-v2/harness-chat.wit"))?,
    )]);
    let helper = registry::materialize(root, helper, helper_files)?;

    let mut terminal = manifest("local.terminal-input", wasm(Some("config.json")), wall_ms)?;
    terminal.permissions.storage.private = false;
    terminal.ports.provides.push(ports(USER_INPUT)?);
    terminal.ports.consumes.push(ports(TURN_FLOW)?);
    terminal.permissions.ports.insert(TURN_FLOW.into());
    terminal
        .permissions
        .host_io
        .insert("terminal-read-line".into());
    let mut terminal_files = component_files(
        "TOBKIRI_TEST_STRUCTURED_TERMINAL_INPUT_COMPONENT",
        "packs/local.terminal-input/wit/pack.wit",
    )?;
    terminal_files.extend([
        (
            "config.json".into(),
            fs::read(repository.join("packs/local.terminal-input/config.json"))?,
        ),
        (
            "wit/deps/shape.wit".into(),
            fs::read(repository.join("packs/shapes/harness-chat.wit"))?,
        ),
    ]);
    let terminal = registry::materialize(root, terminal, terminal_files)?;

    let mut tool = manifest("local.acceptance-typed-tool", wasm(None), wall_ms)?;
    tool.permissions.storage.private = false;
    tool.permissions.audit_append = true;
    define_shape(&mut tool, TYPED_TOOL, ShapeKind::Port, "wit/pack.wit")?;
    tool.ports.provides.push(ports(TYPED_TOOL)?);
    let mut tool_files = component_files(
        "TOBKIRI_TEST_STRUCTURED_TYPED_TOOL_COMPONENT",
        "crates/test-guests/typed-tool/wit/typed-tool.wit",
    )?;
    tool_files.insert("wit/transform.shape.json".into(), SINGLE_PORT.to_vec());
    let tool = registry::materialize(root, tool, tool_files)?;

    Ok([helper, terminal, tool])
}

fn api(listener: &TcpListener, sse: &str) -> Result<(String, Value)> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => return Err(error.into()),
        }
    };
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(&mut socket);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut request_line = line.split_whitespace();
    ensure!(request_line.next() == Some("POST"));
    let path = request_line
        .next()
        .context("missing request URI")?
        .to_owned();
    let mut length = None;
    loop {
        line.clear();
        ensure!(reader.read_line(&mut line)? != 0, "unexpected header EOF");
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>()?);
            }
            ensure!(
                !name.eq_ignore_ascii_case("authorization"),
                "keyless route sent authorization"
            );
        }
    }
    let length = length.context("missing content length")?;
    ensure!(length <= 64 * 1024);
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let request = serde_json::from_slice(&body)?;
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    )?;
    socket.flush()?;
    Ok((path, request))
}

async fn registered_core(
    root: &Path,
    origins: &[String],
    wall_ms: u64,
    structured: bool,
) -> Result<(Core, ProfileStartBinding)> {
    let chat = if structured {
        RegisteredChat::Structured
    } else {
        RegisteredChat::Legacy
    };
    registered_fixture_core(root, origins, wall_ms, chat).await
}

async fn structured_flow_core(
    root: &Path,
    origins: &[String],
    wall_ms: u64,
) -> Result<(Core, ProfileStartBinding)> {
    registered_fixture_core(root, origins, wall_ms, RegisteredChat::StructuredFlow).await
}

async fn registered_fixture_core(
    root: &Path,
    origins: &[String],
    wall_ms: u64,
    chat: RegisteredChat,
) -> Result<(Core, ProfileStartBinding)> {
    let [model, provider] = packs()?;
    let [ui, openai] = streaming_packs(root, origins, wall_ms, &chat)?;
    let saved = registry::pack(SAVED_PACK)?;
    let owner = saved.pin.clone();
    let mut staged = vec![model, provider, ui, openai, saved];
    let structured_flow = matches!(chat, RegisteredChat::StructuredFlow);
    if structured_flow {
        staged.extend(structured_flow_packs(root, wall_ms)?);
        staged.push(structured_store::stage_conversation_store(
            root, wall_ms, true,
        )?);
    }
    let mut utility_views = vec![
        SETTINGS,
        PROVIDER_CONFIGURATION,
        PROVIDER_COMMIT,
        SAVED_MODEL,
    ];
    if structured_flow {
        utility_views.extend([CHAT_STORE, STRUCTURED_CHAT_STORE]);
    }
    let mut profile = registry::profile("prof_registered_conversation", &staged, &utility_views)?;
    profile.startup.ui = Some(UI.parse()?);
    profile
        .ceiling
        .network
        .origins
        .extend(origins.iter().cloned());
    profile.ceiling.wasm.wall_ms = wall_ms;
    profile.ceiling.loops.max_wall_ms = wall_ms;
    profile.ceiling.audit_append = structured_flow;
    if structured_flow {
        profile.ceiling.host_io.insert("terminal-read-line".into());
    }
    let user = profile
        .user_permissions
        .as_mut()
        .context("missing User permissions")?;
    user.wasm.wall_ms = wall_ms;
    user.loops.max_wall_ms = wall_ms;
    let host = Arc::new(Host::default());
    *host.ui_enabled.lock().unwrap() = true;
    host.utility_ports.lock().unwrap().extend([
        (SETTINGS.into(), "list-models".into()),
        (SETTINGS.into(), "save-model".into()),
        (PROVIDER_CONFIGURATION.into(), "prepare-local".into()),
        (PROVIDER_COMMIT.into(), "execute-local".into()),
        (SAVED_MODEL.into(), "select".into()),
    ]);
    if structured_flow {
        host.utility_ports.lock().unwrap().extend([
            (CHAT_STORE.into(), "load".into()),
            (STRUCTURED_CHAT_STORE.into(), "load".into()),
        ]);
    }
    host.approve_literal_user(&profile)?;
    let data = root.join("data");
    let runtime_owner = RuntimeOwner::open(&data)?;
    let core = Core::from_runtime_owner(runtime_owner, host)?;
    let id = profile.id.clone();
    let head = core.save_profile(profile, None).await?;
    let start = core.profile_start_binding(&id, &head)?;
    let stores = TieredStore::open(&DataRoot::open(data)?, &id)?;
    // The file is the output of the original Python ConversationStore; the
    // test import keeps its bytes and does not manufacture a current model.
    stores.register(
        &owner.id,
        "saved-conversation",
        StoreTier::Private,
        SAVED_DATA,
    )?;
    let seed = canon(&json!({"document":CONVERSATION_FIXTURE}))?;
    stores.apply_seed(&owner.id, "saved-conversation", &owner.sha256, &seed)?;
    Ok((core, start))
}

async fn select_saved_model(
    session: &Session,
    conversation: &str,
    revision: u64,
) -> Result<String> {
    let selected = call(
        session,
        SAVED_MODEL,
        "select",
        json!({
            "conversation-id":conversation, "conversation-revision":revision,
        }),
    )
    .await?;
    Ok(selected
        .as_str()
        .context("conversation owner returned no model")?
        .to_owned())
}

#[cfg(unix)]
struct LiveConversationFixture<'a> {
    core: &'a Arc<Core>,
    root: &'a Path,
    data: PathBuf,
    pin: tobkiri_profile::PackPin,
    profile: &'a ProfileId,
}

#[cfg(unix)]
enum OriginalConversationLookup {
    Conversation,
    List,
    SavedReceipt,
}

#[cfg(unix)]
impl<'a> LiveConversationFixture<'a> {
    async fn import(core: &'a Arc<Core>, root: &'a Path, profile: &'a ProfileId) -> Result<Self> {
        let data = root.join("original-conversation-data");
        let store = DataRoot::open(&data)?;
        let fixture = Self {
            core,
            root,
            data,
            pin: registry::pack(SAVED_PACK)?.pin,
            profile,
        };
        let missing = fixture
            .get("one")
            .await
            .expect_err("physically absent conversation");
        ensure!(matches!(missing.downcast_ref::<NativeArtifactError>(),
                Some(NativeArtifactError::ConversationRegistryRejected(error))
                    if error.code() == "not-found"));
        ensure!(!fixture.data.join("packs").exists());
        store.write_atomic(fixture.relative_path(), CONVERSATION_FIXTURE.as_bytes())?;
        Ok(fixture)
    }

    fn relative_path(&self) -> String {
        format!(
            "packs/rumi_conversation_store_pack/profiles/{}/conversations.json",
            self.profile,
        )
    }

    async fn get(&self, id: &str) -> Result<Value> {
        let wire = self
            .lookup(id, OriginalConversationLookup::Conversation)
            .await?;
        Ok(serde_json::from_str(&wire)?)
    }

    fn archive(&self) -> Result<(fs::File, u64)> {
        let path = self
            .pin
            .source
            .strip_prefix("file:")
            .context("staged Conversation archive")?;
        let file = fs::File::open(path)?;
        let length = file.metadata()?.len();
        Ok((file, length))
    }

    fn inspection(&self) -> Result<(NativeArtifactInspection<Source>, VerifiedPack)> {
        let inspection = self
            .core
            .inspect_declared_artifacts(Source::new(self.root))?;
        let (mut archive, length) = self.archive()?;
        let pack = inspection.verify_pack_archive(&mut archive, length)?;
        ensure!(pack.hash == self.pin.sha256);
        Ok((inspection, pack))
    }

    fn result_text(result: &CoreValue, key: &str) -> Result<String> {
        let wire = result
            .get_key(key)
            .context("missing Conversation owner result")?;
        Ok(wire
            .as_str()
            .context("Conversation owner result was not text")?
            .to_owned())
    }

    async fn lookup(&self, id: &str, lookup: OriginalConversationLookup) -> Result<String> {
        let (mut inspection, pack) = self.inspection()?;
        let outcome: Result<CoreValue> = async {
            let profile_id = self.profile.as_str();
            let result = match lookup {
                OriginalConversationLookup::Conversation => {
                    tobkiri_wasm::verify_legacy_conversation_read_declaration(&pack)?;
                    inspection
                        .get_legacy_conversation(
                            &pack,
                            &self.data,
                            profile_id,
                            original_conversation_store_directory(),
                            id,
                        )
                        .await?
                }
                OriginalConversationLookup::List => {
                    tobkiri_wasm::verify_legacy_conversation_list_declaration(&pack)?;
                    inspection
                        .list_legacy_conversations(
                            &pack,
                            &self.data,
                            profile_id,
                            original_conversation_store_directory(),
                        )
                        .await?
                }
                OriginalConversationLookup::SavedReceipt => {
                    tobkiri_wasm::verify_legacy_conversation_receipt_declaration(&pack)?;
                    inspection
                        .get_legacy_saved_receipt(
                            &pack,
                            &self.data,
                            profile_id,
                            original_conversation_store_directory(),
                            id,
                        )
                        .await?
                }
            };
            Ok(result)
        }
        .await;
        inspection.finish().await?;
        Self::result_text(&outcome?, "owner_result")
    }

    async fn prepare_parent_read(
        &self,
    ) -> Result<(Value, String, LegacyConversationReadCandidate)> {
        let (mut inspection, pack) = self.inspection()?;
        let outcome: Result<_> = async {
            tobkiri_wasm::verify_legacy_conversation_linked_context_declaration(&pack)?;
            Ok(inspection
                .prepare_legacy_linked_conversation_read(
                    &pack,
                    &self.data,
                    self.profile.as_str(),
                    original_conversation_store_directory(),
                    "child",
                )
                .await?)
        }
        .await;
        inspection.finish().await?;
        let (result, candidate) = outcome?;
        Ok((
            serde_json::from_str(&Self::result_text(&result, "owner_result")?)?,
            Self::result_text(&result, "parent_read")?,
            candidate.context("missing linked parent read candidate")?,
        ))
    }

    async fn get_with_candidate(
        &self,
        id: &str,
        candidate: LegacyConversationReadCandidate,
    ) -> Result<(String, bool)> {
        let (mut inspection, pack) = self.inspection()?;
        let outcome: Result<_> = async {
            tobkiri_wasm::verify_legacy_conversation_read_declaration(&pack)?;
            Ok(inspection
                .get_legacy_conversation_with_candidate(
                    &pack,
                    &self.data,
                    self.profile.as_str(),
                    original_conversation_store_directory(),
                    id,
                    candidate,
                )
                .await?)
        }
        .await;
        inspection.finish().await?;
        let (result, reused) = outcome?;
        Ok((Self::result_text(&result, "owner_result")?, reused))
    }

    async fn prepare_recheck(&self) -> Result<PreparedLegacyConversationRecheck> {
        let (mut inspection, pack) = self.inspection()?;
        let result = inspection
            .prepare_legacy_linked_conversation_recheck(
                &pack,
                &self.data,
                self.profile.as_str(),
                original_conversation_store_directory(),
                "child",
            )
            .await;
        inspection.finish().await?;
        result?
            .1
            .context("missing child and parent read candidates")
    }

    async fn confirm_parent(
        &self,
        prepared: PreparedLegacyConversationRecheck,
    ) -> Result<(String, Option<LegacyConversationRecheck>)> {
        let (mut inspection, pack) = self.inspection()?;
        let result = inspection
            .confirm_legacy_linked_conversation_parent(
                &pack,
                &self.data,
                self.profile.as_str(),
                original_conversation_store_directory(),
                "parent",
                prepared,
            )
            .await;
        inspection.finish().await?;
        let (reply, candidates) = result?;
        Ok((Self::result_text(&reply, "owner_result")?, candidates))
    }

    async fn recheck_child(
        &self,
        confirmed: LegacyConversationRecheck,
    ) -> Result<(String, Option<LegacyConversationReadCandidate>)> {
        let (mut inspection, pack) = self.inspection()?;
        let result = inspection
            .recheck_legacy_linked_conversation_child(
                &pack,
                &self.data,
                self.profile.as_str(),
                original_conversation_store_directory(),
                "child",
                confirmed,
            )
            .await;
        inspection.finish().await?;
        let (reply, parent) = result?;
        Ok((Self::result_text(&reply, "owner_result")?, parent))
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the staged Conversation Registry Pack archive"]
async fn original_saved_linked_context_reads_the_physical_owner() -> Result<()> {
    let root = physical_temp()?;
    let profile = ProfileId::parse("defaults")?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let live = LiveConversationFixture::import(&core, root.path(), &profile).await?;
    let owner = DataRoot::open(&live.data)?;
    let relative = live.relative_path();
    let file = live.data.join(&relative);
    let mut document = json!({
        "version": "rumi.conversation-store.v1", "profile_id": "defaults", "revision": 7,
        "conversations": {
            "child": {
                "id": "child", "conversation_revision": 1, "parent_conversation_id": "parent",
                "context_link": {
                    "version": "tobkiri.conversation-context-link.v1",
                    "parent_conversation_id": "parent", "slot": "side-chat",
                    "created_from_parent_revision": 1,
                },
                "messages": [{"id": "child-message", "opaque": 9_007_199_254_740_993u64}],
            },
            "parent": {
                "id": "parent", "conversation_revision": 7, "model_reference": "m-local",
                "metadata": {"thinking_level": "low", "unrelated": "private"},
                "messages": [{"id": "parent-message"}],
            },
        },
    });
    for (model, revision) in [("m-local", 7), ("m-updated", 8)] {
        let parent = &mut document["conversations"]["parent"];
        parent["model_reference"] = json!(model);
        parent["conversation_revision"] = json!(revision);
        let bytes = serde_json::to_vec(&document)?;
        owner.write_atomic(&relative, &bytes)?;
        let (result, parent_read, candidate) = live.prepare_parent_read().await?;
        ensure!(result["conversation"] == live.get("child").await?["conversation"]);
        ensure!(
            parent_read
                == live
                    .lookup("parent", OriginalConversationLookup::Conversation)
                    .await?
        );
        let (actual, reused) = live.get_with_candidate("parent", candidate).await?;
        ensure!(reused, "the unchanged owner should reuse the parent read");
        ensure!(actual == parent_read);
        ensure!(
            result["parent_context"]
                == json!({
                    "id": "parent", "conversation_revision": revision, "model_reference": model,
                    "system_prompt_id": null, "agent_id": null, "conversation_kind": null,
                    "group_id": null, "tags": null, "metadata": {"thinking_level": "low"},
                })
        );
        ensure!(fs::read(&file)? == bytes);
    }

    let child_get = live
        .lookup("child", OriginalConversationLookup::Conversation)
        .await?;
    let parent_get = live
        .lookup("parent", OriginalConversationLookup::Conversation)
        .await?;
    let (actual, confirmed) = live.confirm_parent(live.prepare_recheck().await?).await?;
    ensure!(actual == parent_get);
    let confirmed = confirmed.context("same owner bytes should confirm the pair")?;
    let (child, parent) = live.recheck_child(confirmed).await?;
    ensure!(child == child_get);
    let parent = parent.context("exact child should retain parent DATA")?;
    let (parent, reused) = live.get_with_candidate("parent", parent).await?;
    ensure!(reused && parent == parent_get);

    let prepared_before_change = live.prepare_recheck().await?;
    let (_, confirmed) = live.confirm_parent(live.prepare_recheck().await?).await?;
    let confirmed = confirmed.context("first parent GET should confirm the pair")?;
    let (child, retained_parent) = live.recheck_child(confirmed).await?;
    ensure!(child == child_get);
    let retained_parent = retained_parent.context("recheck should retain parent DATA")?;
    let (_, confirmed_before_change) = live.confirm_parent(live.prepare_recheck().await?).await?;
    let confirmed_before_change =
        confirmed_before_change.context("first parent GET should confirm the pair")?;

    let (_, parent_read, candidate) = live.prepare_parent_read().await?;
    // Change the bytes in place without changing the file length or declared revisions.
    document["conversations"]["parent"]["model_reference"] = json!("m-current");
    let bytes = serde_json::to_vec(&document)?;
    ensure!(fs::metadata(&file)?.len() == bytes.len() as u64);
    fs::write(&file, &bytes)?;
    let (parent, reused) = live.get_with_candidate("parent", retained_parent).await?;
    ensure!(!reused && parent != parent_get);
    let (fresh, discarded_pair) = live.confirm_parent(prepared_before_change).await?;
    ensure!(fresh == parent && discarded_pair.is_none());
    let (child, discarded_parent) = live.recheck_child(confirmed_before_change).await?;
    ensure!(child == child_get && discarded_parent.is_none());

    let (actual, reused) = live.get_with_candidate("parent", candidate).await?;
    ensure!(!reused, "changed owner bytes require a fresh read");
    ensure!(actual != parent_read);
    ensure!(
        actual
            == live
                .lookup("parent", OriginalConversationLookup::Conversation)
                .await?
    );
    let actual: Value = serde_json::from_str(&actual)?;
    ensure!(actual["conversation"]["conversation_revision"] == 8);
    ensure!(actual["conversation"]["model_reference"] == "m-current");

    let (_, _, candidate) = live.prepare_parent_read().await?;
    let (actual, reused) = live.get_with_candidate("child", candidate).await?;
    ensure!(!reused, "the candidate only applies to the parent ID");
    ensure!(
        actual
            == live
                .lookup("child", OriginalConversationLookup::Conversation)
                .await?
    );

    let (_, _, candidate) = live.prepare_parent_read().await?;
    let original = file.with_file_name("conversations-original.json");
    fs::rename(&file, &original)?;
    std::os::unix::fs::symlink(&original, &file)?;
    let error = live
        .get_with_candidate("parent", candidate)
        .await
        .expect_err("a symlink must fail the owner file check");
    ensure!(
        matches!(
            error.downcast_ref::<NativeArtifactError>(),
            Some(NativeArtifactError::Core(CoreError::Store(
                tobkiri_store::StoreError::Denied(_)
            )))
        ),
        "expected a file fence denial, got {error:#}"
    );
    ensure!(fs::symlink_metadata(&file)?.is_symlink());
    ensure!(fs::read(&original)? == bytes);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the staged Conversation Registry Pack archive"]
async fn original_saved_list_matches_python_without_writing_the_physical_owner() -> Result<()> {
    const DOCUMENT: &str = include_str!(
        "../../../../packs/local.saved-conversation-rust/fixtures/legacy-list-document.json"
    );
    const PYTHON_REPLY: &str = include_str!(
        "../../../../packs/local.saved-conversation-rust/fixtures/legacy-list-owner-result.json"
    );
    let root = physical_temp()?;
    let data = root.path().join("owner");
    let store = DataRoot::open(&data)?;
    let profile = ProfileId::parse("profile-1")?;
    let host = Arc::new(Host::default());
    let archives = [registry::pack(SAVED_PACK)?];
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        host.clone(),
    )?);
    let fixture = LiveConversationFixture {
        core: &core,
        root: root.path(),
        data,
        pin: archives[0].pin.clone(),
        profile: &profile,
    };
    let list = || fixture.lookup("", OriginalConversationLookup::List);
    ensure!(
        list().await?
            == concat!(
                r#"{"version":"rumi.conversation-store.v1","profile_id":"profile-1","#,
                r#""revision":0,"conversations":[],"migration":null}"#
            )
    );
    ensure!(!fixture.data.join("packs").exists());

    let relative = fixture.relative_path();
    store.write_atomic(&relative, DOCUMENT.as_bytes())?;
    ensure!(list().await? == PYTHON_REPLY.trim_end());
    ensure!(fs::read(fixture.data.join(&relative))? == DOCUMENT.as_bytes());

    const UI_LIST: &str = "local.saved-conversation.legacy-source-list-presentation@1.0";
    let session = start_registry_read_ui(&core, &host, root.path(), &archives, UI_LIST).await?;
    let ui = session.ui_attachments()?.remove(0);
    ensure!(!session.declares_ui_port(
        &ui.session,
        ui.generation.unwrap(),
        &"local.saved-conversation.legacy-source-read@1.0".parse()?,
    )?);
    let result = within_session(&session, "receipt-bound native Conversation read", async {
        let visible = r#"{"version":"rumi.conversation-store.v1","profile_id":"profile-1","revision":18446744073709551618,"conversations":{"a":{"id":"a","title":"保存済み","metadata":{"score":-0.0}}}}"#;
        for (document, has_presentation) in [(DOCUMENT, false), (visible, true)] {
            store.write_atomic(&relative, document.as_bytes())?;
            let (mut inspection, pack) = fixture.inspection()?;
            let expected = inspection.present_legacy_conversation_list(
                &pack, &fixture.data, profile.as_str(), original_conversation_store_directory(),
            ).await;
            inspection.finish().await?;
            let expected = expected?;
            let (mut inspection, _) = fixture.inspection()?;
            let read = inspection.read_legacy_conversation_document(
                &fixture.data, profile.as_str(), original_conversation_store_directory(),
            ).await;
            inspection.finish().await?;
            let read = read?;
            let args = canon(&json!({
                "source-profile": profile.as_str(), "document": read.text()?
            }))?;
            let output = registry_read_from_ui(
                &session, UI_LIST, "list", &args, &archives[0].pin.sha256,
            ).await?;
            let owner = LiveConversationFixture::result_text(&expected, "owner_result")?;
            ensure!(output["owner_result"] == owner);
            ensure!(owner.contains("18446744073709551618"));
            let dto = expected.get_key("presentation");
            ensure!(dto.is_some() == has_presentation);
            if let Some(dto) = dto {
                ensure!(output["presentation"].as_str() == dto.as_str());
            } else {
                ensure!(output.get("presentation").is_none());
            }
            ensure!(fs::read(fixture.data.join(&relative))? == document.as_bytes());
        }
        Ok::<_, anyhow::Error>(())
    }).await;
    session.close().await?;
    result
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the staged Conversation Registry Pack archive"]
async fn original_saved_get_preserves_python_reply_and_errors_through_shell_ui() -> Result<()> {
    const DOCUMENT: &str = include_str!(
        "../../../../packs/local.saved-conversation-rust/fixtures/legacy-get-document.json"
    );
    const PYTHON_REPLY: &str = include_str!(
        "../../../../packs/local.saved-conversation-rust/fixtures/legacy-get-owner-result.json"
    );
    const PYTHON_PRESENTATION: &str = include_str!(
        "../../../../packs/local.saved-conversation-rust/fixtures/legacy-get-presentation-oracle.json"
    );
    const UI_GET: &str = "local.saved-conversation.legacy-source-read@1.0";
    const ID: &str = "C.1_x-y:z";
    let root = physical_temp()?;
    let data = root.path().join("owner");
    let store = DataRoot::open(&data)?;
    let profile = ProfileId::parse("profile-1")?;
    let host = Arc::new(Host::default());
    let archives = [registry::pack(SAVED_PACK)?];
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        host.clone(),
    )?);
    let fixture = LiveConversationFixture {
        core: &core,
        root: root.path(),
        data,
        pin: archives[0].pin.clone(),
        profile: &profile,
    };
    let session = start_registry_read_ui(&core, &host, root.path(), &archives, UI_GET).await?;
    let relative = fixture.relative_path();
    let result = within_session(&session, "receipt-bound single Conversation read", async {
        let read = async |source_profile: &str, id: &str| -> Result<Value> {
            let (mut inspection, _) = fixture.inspection()?;
            let snapshot = inspection.read_legacy_conversation_document(
                &fixture.data, profile.as_str(), original_conversation_store_directory(),
            ).await;
            inspection.finish().await?;
            let snapshot = snapshot?;
            let args = canon(&json!({
                "source-profile": source_profile, "conversation-id": id, "document": snapshot.text()?
            }))?;
            Ok(registry_read_from_ui(&session, UI_GET, "get", &args, &archives[0].pin.sha256).await?)
        };
        let code = |error: &anyhow::Error| {
            let Some(CoreError::Step(error)) = error.downcast_ref::<CoreError>() else {
                return None;
            };
            tobkiri_wasm::LegacyRegistryError::from_session_reply(error).map(|error| error.code())
        };

        let missing_file = read(profile.as_str(), ID).await.expect_err("no saved file");
        ensure!(code(&missing_file) == Some("not-found"));
        ensure!(!fixture.data.join("packs").exists());

        store.write_atomic(&relative, DOCUMENT.as_bytes())?;
        let attachment = session.ui_attachments()?.remove(0);
        let cancel = tobkiri_launcher_core_host::CancellationToken::new();
        cancel.cancel();
        let args = canon(&json!({
            "source-profile": profile.as_str(), "conversation-id": ID, "document": DOCUMENT
        }))?;
        let cancelled = session
            .ui_invoke_value_for_pack_with_cancel(
                tobkiri_core::UiInvokeRequest {
                    session: &attachment.session,
                    host_session: &attachment.host_session,
                    generation: attachment.generation.context("bound Conversation UI")?,
                    receiver: &attachment.receiver,
                    shape: UI_GET.parse()?,
                    op: "get".parse()?,
                    args: &args,
                },
                &archives[0].pin.sha256,
                Instant::now() + Duration::from_secs(10),
                cancel,
            )
            .await;
        ensure!(matches!(cancelled, Err(CoreError::Step(ref error)) if error.code == "cancelled"),
            "{cancelled:?}");

        let actual = read(profile.as_str(), ID).await?;
        ensure!(actual["owner_result"].as_str() == Some(PYTHON_REPLY.trim_end()));
        ensure!(fixture.lookup(ID, OriginalConversationLookup::Conversation).await? == PYTHON_REPLY.trim_end());
        ensure!(PYTHON_REPLY.contains("92233720368547758081234567890"));
        for (source, id, expected) in [
            (profile.as_str(), "missing", "not-found"),
            (profile.as_str(), "../invalid", "invalid"),
            // A valid source Profile with inconsistent stored data is the
            // original owner's ValueError; a malformed source Profile stays denied.
            ("foreign-profile", ID, "invalid"),
            ("../foreign", ID, "denied"),
        ] {
            let error = read(source, id).await.expect_err("invalid conversation request");
            ensure!(code(&error) == Some(expected),
                "source={source:?}, id={id:?}, expected={expected}: {error:#}");
        }
        ensure!(fs::read(fixture.data.join(&relative))? == DOCUMENT.as_bytes());

        let oracle: Value = serde_json::from_str(PYTHON_PRESENTATION)?;
        let document = oracle["document"].as_str().context("presentation fixture")?;
        store.write_atomic(&relative, document.as_bytes())?;
        let actual = read(profile.as_str(), "selected").await?;
        ensure!(actual["owner_result"] == oracle["owner_result"]);
        ensure!(actual["presentation"] == oracle["presentation"]);
        ensure!(fs::read(fixture.data.join(&relative))? == document.as_bytes());
        Ok::<_, anyhow::Error>(())
    }).await;
    session.close().await?;
    result
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the staged Conversation Registry Pack archive"]
async fn original_saved_receipt_reads_physical_store_without_writes() -> Result<()> {
    const DOCUMENT: &str = include_str!(
        "../../../../packs/local.saved-conversation-rust/fixtures/legacy-receipt-document.json"
    );
    const PYTHON_REPLY: &str = include_str!(
        "../../../../packs/local.saved-conversation-rust/fixtures/legacy-receipt-owner-result.json"
    );
    let root = physical_temp()?;
    let data = root.path().join("owner");
    let store = DataRoot::open(&data)?;
    let mut original: Value = serde_json::from_str(DOCUMENT)?;
    let profile = original["profile_id"]
        .as_str()
        .context("original Profile")?;
    let profile = ProfileId::parse(profile)?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let fixture = LiveConversationFixture {
        core: &core,
        root: root.path(),
        data,
        pin: registry::pack(SAVED_PACK)?.pin,
        profile: &profile,
    };
    let receipt = |id| fixture.lookup(id, OriginalConversationLookup::SavedReceipt);
    ensure!(receipt("Turn.1_x-y:z").await? == r#"{"receipt":null}"#);
    ensure!(!fixture.data.join("packs").exists());
    let relative = fixture.relative_path();
    store.write_atomic(&relative, DOCUMENT.as_bytes())?;
    ensure!(receipt(" Turn.1_x-y:z ").await? == PYTHON_REPLY.trim_end());
    ensure!(receipt("empty").await? == r#"{"receipt":{}}"#);
    ensure!(receipt("array").await? == r#"{"receipt":null}"#);
    let file = fixture.data.join(&relative);
    ensure!(fs::read(&file)? == DOCUMENT.as_bytes());
    ensure!(!file.with_file_name("conversations.lock").exists());

    original["saved_receipts"] = Value::Null;
    store.write_atomic(&relative, &serde_json::to_vec(&original)?)?;
    let error = receipt("!")
        .await
        .expect_err("malformed inventory needs legacy handling");
    ensure!(matches!(error.downcast_ref::<NativeArtifactError>(),
            Some(NativeArtifactError::ConversationRegistryRejected(error))
                if error.code() == "unavailable"));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the staged Conversation Registry Pack archive"]
async fn original_saved_confirmation_publishes_physical_store() -> Result<()> {
    use std::{cell::Cell, os::unix::fs::MetadataExt};

    const ORACLE: &str = include_str!(
        "../../../../packs/local.saved-conversation-rust/fixtures/legacy-confirmation-oracle.json"
    );
    let sample: Value = serde_json::from_str(ORACLE)?;
    let root = physical_temp()?;
    let data = root.path().join("owner");
    let disk = DataRoot::open(&data)?;
    let profile = ProfileId::parse("defaults")?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let fixture = LiveConversationFixture {
        core: &core,
        root: root.path(),
        data,
        pin: registry::pack(SAVED_PACK)?.pin,
        profile: &profile,
    };
    let document = sample["document"].as_str().context("old owner document")?;
    let expected = sample["promotion"]
        .as_str()
        .context("published owner document")?;
    let terminal = sample["turn"].to_string();
    let path = fixture.data.join(fixture.relative_path());
    let lock = path.parent().unwrap().join("locks/conversations.lock");
    disk.write_atomic(fixture.relative_path(), document.as_bytes())?;
    let original_inode = fs::metadata(&path)?.ino();
    for (deny, wrote) in [(true, true), (false, true), (false, false)] {
        let mut inspection = core.inspect_declared_artifacts(Source::new(root.path()))?;
        let (mut archive, length) = fixture.archive()?;
        let pack = inspection.verify_pack_archive(&mut archive, length)?;
        ensure!(pack.hash == fixture.pin.sha256);
        tobkiri_wasm::verify_legacy_conversation_confirmation_declaration(&pack)?;
        let mut owner = inspection.legacy_conversation_store(
            &fixture.data,
            profile.as_str(),
            original_conversation_store_directory(),
        )?;
        let prior = owner
            .observe_locked(inspection.allocation_budget()?, || Ok(()))?
            .context("locked Conversation document")?;
        ensure!(lock.is_file());
        if deny {
            let mut other = core.inspect_declared_artifacts(Source::new(root.path()))?;
            ensure!(matches!(
                other
                    .stage_legacy_conversation_confirmation(&pack, &owner, &terminal)
                    .await,
                Err(NativeArtifactError::Denied)
            ));
            other.finish().await?;
        }
        let staged = inspection
            .stage_legacy_conversation_confirmation(&pack, &owner, &terminal)
            .await?;
        let wire = staged
            .get_key("owner_result")
            .context("Conversation confirmation reply")?;
        let wire = wire
            .as_str()
            .context("Conversation confirmation reply is not text")?;
        ensure!(serde_json::from_str::<Value>(wire)? == sample["reply"]);
        let next = staged
            .get_key("next_document")
            .context("replacement decision")?;
        let next = next.as_str();
        ensure!(next == wrote.then_some(expected));
        ensure!(fs::read(&path)? == prior.as_bytes());
        inspection.finish().await?;
        if let Some(next) = next {
            let checks = Cell::new(0);
            let publication = owner.publish(next.as_bytes(), || {
                checks.set(checks.get() + 1);
                if deny && checks.get() == 2 {
                    return Err(NativeArtifactError::Denied);
                }
                Ok(())
            });
            ensure!(checks.get() == 2);
            if deny {
                ensure!(matches!(publication, Err(NativeArtifactError::Denied)));
                ensure!(fs::read(&path)? == document.as_bytes());
                ensure!(fs::metadata(&path)?.ino() == original_inode);
            } else {
                publication?;
                ensure!(fs::read(&path)? == expected.as_bytes());
                ensure!(fs::metadata(&path)?.ino() != original_inode);
            }
        } else {
            let committed_inode = fs::metadata(&path)?.ino();
            drop(owner);
            ensure!(fs::read(&path)? == expected.as_bytes());
            ensure!(fs::metadata(&path)?.ino() == committed_inode);
        }
        ensure!(!lock.exists());
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the staged Conversation Registry Pack archive"]
async fn original_saved_append_updates_the_physical_store_and_receipt() -> Result<()> {
    use std::cell::Cell;
    use tobkiri_canon::{Variant, digest, parse};

    const ORACLE: &str = include_str!(
        "../../../../packs/local.saved-conversation-rust/fixtures/legacy-append-oracle.json"
    );
    let oracle: Value = serde_json::from_str(ORACLE)?;
    let root = physical_temp()?;
    let data = root.path().join("owner");
    let disk = DataRoot::open(&data)?;
    let profile = ProfileId::parse("defaults")?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let fixture = LiveConversationFixture {
        core: &core,
        root: root.path(),
        data,
        pin: registry::pack(SAVED_PACK)?.pin,
        profile: &profile,
    };
    let path = fixture.data.join(fixture.relative_path());
    let lock = path
        .parent()
        .context("physical owner parent")?
        .join("locks/conversations.lock");
    let original = oracle["document"].as_str().context("old owner document")?;
    disk.write_atomic(fixture.relative_path(), original.as_bytes())?;

    for (role, deny, replay) in [
        ("user", true, false),
        ("user", false, false),
        ("assistant", false, false),
        ("assistant", false, true),
    ] {
        let case = &oracle[role];
        let request = &case["request"];
        let conversation = request["conversation_id"]
            .as_str()
            .context("oracle conversation")?;
        let turn_id = request["saved_input"]["request"]["turn_id"]
            .as_str()
            .context("oracle turn")?;
        let mut inspection = core.inspect_declared_artifacts(Source::new(root.path()))?;
        let (mut archive, size) = fixture.archive()?;
        let pack = inspection.verify_pack_archive(&mut archive, size)?;
        ensure!(pack.hash == fixture.pin.sha256);
        tobkiri_wasm::verify_legacy_conversation_append_declaration(&pack)?;
        let mut owner = inspection.legacy_conversation_store(
            &fixture.data,
            profile.as_str(),
            original_conversation_store_directory(),
        )?;
        let prior = owner
            .observe_locked(inspection.allocation_budget()?, || Ok(()))?
            .context("locked Conversation file")?;
        ensure!(lock.is_file());
        let staged = inspection
            .stage_legacy_conversation_append(&pack, &owner, &request.to_string())
            .await;
        inspection.finish().await?;
        if replay {
            let error = staged.expect_err("append replay must conflict");
            ensure!(
                matches!(error, NativeArtifactError::ConversationRegistryRejected(ref error)
                if error.code() == "conflict")
            );
            let on_disk: Value = serde_json::from_slice(&fs::read(&path)?)?;
            ensure!(on_disk["saved_receipts"][turn_id]["result_reference"].is_object());
            ensure!(fs::read(&path)? == prior.as_bytes());
            drop(owner);
            ensure!(!lock.exists());
            continue;
        }
        let staged = staged?;
        let wire = staged.get_key("owner_result").context("owner result")?;
        let wire: Value = serde_json::from_str(wire.as_str().context("owner result text")?)?;
        let next = staged
            .get_key("next_document")
            .context("replacement decision")?;
        let next = next.as_str().context("replacement text")?;
        let replacement: Value = serde_json::from_str(next)?;
        let mut message = wire["message"].clone();
        ensure!(message["created_at"].as_i64().context("created clock")? > 0);
        ensure!(message["created_at"] == message["updated_at"]);
        message["created_at"] = case["owner_result"]["message"]["created_at"].clone();
        message["updated_at"] = case["owner_result"]["message"]["updated_at"].clone();
        ensure!(message == case["owner_result"]["message"]);
        ensure!(wire["action"] == "message_appended");
        ensure!(wire["conversation_revision"] == case["owner_result"]["conversation_revision"]);
        let record = &replacement["conversations"][conversation];
        ensure!(
            record["messages"].as_array().and_then(|items| items.last()) == Some(&wire["message"])
        );
        let receipt = &replacement["saved_receipts"][turn_id];
        if role == "user" {
            ensure!(*receipt == case["receipt"]);
            ensure!(
                record["lifecycle"]["active_user_received_at_ms"]
                    .as_i64()
                    .is_some()
            );
        } else {
            let reference = &receipt["result_reference"];
            let canonical_outcome = json!({
                "status":"ok", "turn_id":turn_id, "conversation_id":conversation,
                "conversation_revision":wire["conversation_revision"],
                "user_message_id":receipt["user_message_id"], "message":wire["message"],
            });
            let value = parse(&serde_json::to_vec(&canonical_outcome)?, Variant::StrictV1)?;
            ensure!(reference["outcome_digest"] == digest(&value, Variant::StrictV1)?.as_str());
            ensure!(record["lifecycle"]["completion_candidate"]["receipt"] == *receipt);
            ensure!(
                record["lifecycle"]["completion_candidate"]["completed_at_ms"]
                    .as_i64()
                    .is_some()
            );
        }
        let checkpoints = Cell::new(0);
        let written = owner.publish(next.as_bytes(), || {
            checkpoints.set(checkpoints.get() + 1);
            if deny && checkpoints.get() == 2 {
                return Err(NativeArtifactError::Denied);
            }
            Ok(())
        });
        ensure!(checkpoints.get() == 2 && !lock.exists());
        if deny {
            ensure!(matches!(written, Err(NativeArtifactError::Denied)));
            ensure!(fs::read(&path)? == prior.as_bytes());
        } else {
            written?;
            ensure!(fs::read(&path)? == next.as_bytes());
        }
    }
    let data: Value = serde_json::from_slice(&fs::read(&path)?)?;
    let turn = oracle["user"]["request"]["saved_input"]["request"]["turn_id"]
        .as_str()
        .context("oracle turn")?;
    ensure!(data["saved_receipts"][turn]["result_reference"].is_object());

    let stale = &oracle["linked"];
    let prior = stale["stale_parent_document"]
        .as_str()
        .context("changed parent document")?;
    let request = stale["stale_parent"]["request"].to_string();
    disk.write_atomic(fixture.relative_path(), prior.as_bytes())?;
    let mut inspection = core.inspect_declared_artifacts(Source::new(root.path()))?;
    let (mut archive, size) = fixture.archive()?;
    let pack = inspection.verify_pack_archive(&mut archive, size)?;
    ensure!(pack.hash == fixture.pin.sha256);
    let mut owner = inspection.legacy_conversation_store(
        &fixture.data,
        profile.as_str(),
        original_conversation_store_directory(),
    )?;
    owner
        .observe_locked(inspection.allocation_budget()?, || Ok(()))?
        .context("locked changed parent document")?;
    let rejected = inspection
        .stage_legacy_conversation_append(&pack, &owner, &request)
        .await;
    ensure!(
        matches!(rejected, Err(NativeArtifactError::ConversationRegistryRejected(ref error))
        if error.code() == "invalid")
    );
    inspection.finish().await?;
    drop(owner);
    ensure!(fs::read(path)? == prior.as_bytes() && !lock.exists());
    Ok(())
}

fn admitted_ui(session: &Session) -> Result<UiAttachment> {
    session.bind_ui_generation(7)?;
    let [ui] = session
        .ui_attachments()?
        .try_into()
        .ok()
        .context("expected one admitted chat UI")?;
    Ok(ui)
}

async fn save_connection(
    session: &Session,
    profile: &ProfileId,
    name: &str,
    display_name: &str,
    origin: &str,
    revision: u64,
) -> Result<u64> {
    let request = json!({
        "connection-name":name,
        "endpoint":format!("{origin}/v1"),
        "display-name":display_name,
        "catalog-provider-id":null,
        "capabilities":null
    });
    let plan = call(
        session,
        PROVIDER_CONFIGURATION,
        "prepare-local",
        json!({"request":request}),
    )
    .await?;
    ensure!(plan["profile_id"] == profile.as_str() && plan["expected_revision"] == revision);
    let digest = tobkiri_canon::digest(&canon(&plan)?, tobkiri_canon::Variant::StrictV1)?;
    let connection = call(
        session,
        PROVIDER_COMMIT,
        "execute-local",
        json!({"request":request,"plan-digest":digest.to_string()}),
    )
    .await?;
    ensure!(
        connection
            == json!({
                "configured":true, "provider_instance_id":format!("provider.{name}")
            })
    );
    // save_model independently checks this revision against the Provider Registry.
    Ok(revision + 1)
}

async fn stream(
    session: &Session,
    ui: &UiAttachment,
    reference: &str,
    message: &str,
) -> Result<Vec<Value>> {
    let prompt = json!({
        "model":reference, "max-tokens":512, "messages":[{"role":"user","content":message}]
    });
    stream_prompt(session, ui, LLM, prompt).await
}

async fn stream_prompt(
    session: &Session,
    ui: &UiAttachment,
    shape: &str,
    prompt: Value,
) -> Result<Vec<Value>> {
    let reference = prompt["model"].as_str().context("prompt model")?.to_owned();
    let arguments = canon(&json!({"prompt":prompt}))?;
    let opened = within_session(
        session,
        "open registered stream",
        session.ui_invoke_received(
            &ui.session,
            &ui.host_session,
            ui.generation.context("missing UI generation")?,
            &ui.receiver,
            shape.parse()?,
            "chat".parse()?,
            &arguments,
        ),
    )
    .await
    .with_context(|| format!("open registered stream for {reference}"))?;
    let opened: Value = serde_json::from_slice(opened.as_bytes())?;
    ensure!(opened["kind"] == "stream");
    let handle = opened["handle"].as_u64().context("stream handle")?;
    let mut output = Vec::new();
    loop {
        let chunk = within_session(
            session,
            "pull registered stream",
            session.ui_stream_pull_buffer(&ui.session, handle, 8),
        )
        .await
        .with_context(|| format!("pull registered stream for {reference}"))?;
        let batch: Vec<Value> = serde_json::from_slice(chunk.as_bytes())?;
        if batch.is_empty() {
            break;
        }
        output.extend(batch);
    }
    Ok(output)
}

#[tokio::test]
#[ignore = "requires a source-built OpenAI component and staged Registry Pack archives"]
async fn two_saved_models_route_actual_sse_requests() -> Result<()> {
    let listeners = [
        TcpListener::bind("127.0.0.1:0")?,
        TcpListener::bind("127.0.0.1:0")?,
    ];
    let origins = listeners
        .iter()
        .map(|listener| Ok(format!("http://{}", listener.local_addr()?)))
        .collect::<Result<Vec<_>>>()?;
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"local reply\"}}]}\n\n",
        "data: [DONE]\n\n"
    );
    let servers = listeners.map(|listener| thread::spawn(move || api(&listener, sse)));
    let root = physical_temp()?;
    let (core, start) = registered_core(root.path(), &origins, 10_000, false).await?;
    let profile = &start.profile_id;
    let core = Arc::new(core);
    #[cfg(unix)]
    let live = LiveConversationFixture::import(&core, root.path(), profile).await?;
    #[cfg(unix)]
    let original: Value = serde_json::from_str(CONVERSATION_FIXTURE)?;
    let session = core.start_bound(&start).await?;
    let checked = async {
        for (origin, (route, cap, revision)) in
            origins.iter().zip([("one", 128, 0), ("two", 256, 1)])
        {
            let provider_revision =
                save_connection(&session, profile, route, route, origin, revision).await?;
            let model = json!({
                "model_profile_id": format!("registered-{route}"),
                "model_id": format!("llama/{route}"),
                "provider_instance_id": format!("provider.{route}"),
                "display_name": route,
                "expected_revision": revision,
                "provider_registry_revision": provider_revision,
                "max_output_tokens": cap
            });
            save_model(&session, &model).await?;
        }
        let ui = admitted_ui(&session)?;
        ensure!(
            stream(&session, &ui, "unregistered", "Hello")
                .await
                .is_err(),
            "unregistered model sent a request"
        );
        let stale = select_saved_model(&session, "one", 1)
            .await
            .expect_err("stale model selection");
        rejected(&stale, "conflict")?;
        ensure!(call(&session, SAVED_MODEL, "select", json!({
            "conversation-id":"one", "conversation-revision":2, "model-reference":"registered-two",
        })).await.is_err(), "a request supplied its own model reference");
        for conversation in ["one", "two"] {
            let reference = select_saved_model(&session, conversation, 2).await?;
            #[cfg(unix)]
            let reference = {
                let actual = live.get(conversation).await?;
                let owner = &actual["conversation"];
                ensure!(*owner == original["conversations"][conversation]);
                let stored = owner["model_reference"]
                    .as_str()
                    .context("live selected model")?;
                ensure!(stored == reference);
                stored.to_owned()
            };
            let events = stream(&session, &ui, &reference, "Hello").await?;
            ensure!(
                events
                    .iter()
                    .any(|row| row["kind"] == "delta" && row["text"] == "local reply")
            );
            ensure!(events.iter().any(|row| row["kind"] == "done"));
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let closed = session.close().await;
    checked?;
    closed?;
    #[cfg(unix)]
    ensure!(fs::read(live.data.join(live.relative_path()))? == CONVERSATION_FIXTURE.as_bytes());
    for (server, (route, cap)) in servers.into_iter().zip([("one", 128), ("two", 256)]) {
        let (path, request) = server
            .join()
            .map_err(|_| anyhow::anyhow!("loopback server failed"))??;
        ensure!(path == "/v1/chat/completions");
        ensure!(request["model"] == format!("llama/{route}"));
        ensure!(request["max_tokens"] == cap);
        ensure!(request["messages"] == json!([{"role":"user","content":"Hello"}]));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires a source-built structured OpenAI component and staged Registry Pack archives"]
async fn structured_provider_round_trips_two_model_requests() -> Result<()> {
    const CALL_ID: &str = "call_clock_01";
    const RESULT: &str = "12:00 UTC";
    const QUESTION: &str = "What time is it in UTC?";
    const CAP: u32 = 128;

    let first_sse = concat!(
        r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"Need ","content":"Let me ","tool_calls":[{"index":0,"function":{"arguments":"{\"zone\":"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"delta":{"reasoning_content":"the current time.","content":"check.","tool_calls":[{"index":0,"id":"call_clock_01","type":"function","function":{"name":"clock","arguments":"\"UTC\""}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        "\n\n",
        r#"data: {"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":4}}}"#,
        "\n\ndata: [DONE]\n\n",
    );
    let second_sse = concat!(
        r#"data: {"choices":[{"index":0,"delta":{"content":"It is noon "}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"delta":{"content":"in UTC."},"finish_reason":"stop"}]}"#,
        "\n\n",
        r#"data: {"choices":[],"usage":{"prompt_tokens":34,"completion_tokens":5}}"#,
        "\n\ndata: [DONE]\n\n",
    );
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let origin = format!("http://{}", listener.local_addr()?);
    let root = physical_temp()?;
    let (core, start) =
        registered_core(root.path(), std::slice::from_ref(&origin), 10_000, true).await?;
    let session = core.start_bound(&start).await?;
    let server = thread::spawn(move || -> Result<_> {
        Ok([api(&listener, first_sse)?, api(&listener, second_sse)?])
    });

    let parameters = json!({
        "type":"object", "properties":{"zone":{"type":"string"}}, "required":["zone"]
    });
    let checked = async {
        let provider_revision =
            save_connection(&session, &start.profile_id, "one", "Local clock", &origin, 0).await?;
        save_model(
            &session,
            &json!({
                "model_profile_id":"registered-one", "model_id":"llama/one",
                "provider_instance_id":"provider.one", "display_name":"Local clock",
                "expected_revision":0, "provider_registry_revision":provider_revision,
                "max_output_tokens":CAP,
            }),
        )
        .await?;
        let reference = select_saved_model(&session, "one", 2).await?;
        ensure!(reference == "registered-one");
        let ui = admitted_ui(&session)?;
        let mut prompt = json!({
            "model":reference, "max-tokens":512,
            "tools":[{"name":"clock","description":"Read the local time","parameters":parameters}],
            "messages":[{"role":"user","parts":[{"tag":"text","val":QUESTION}],"response":null}],
        });
        let first = stream_prompt(&session, &ui, STRUCTURED_LLM, prompt.clone()).await?;
        assert_eq!(first, [
            json!({"tag":"reasoning-delta","val":"Need "}),
            json!({"tag":"text-delta","val":"Let me "}),
            json!({"tag":"tool-delta","val":{"index":0,"id":null,"name":null,"arguments":"{\"zone\":"}}),
            json!({"tag":"reasoning-delta","val":"the current time."}),
            json!({"tag":"text-delta","val":"check."}),
            json!({"tag":"tool-delta","val":{"index":0,"id":CALL_ID,"name":"clock","arguments":"\"UTC\""}}),
            json!({"tag":"tool-delta","val":{"index":0,"id":null,"name":null,"arguments":"}"}}),
            json!({"tag":"usage","val":{"prompt-tokens":20,"completion-tokens":7,"cached-tokens":4}}),
            json!({"tag":"finish","val":{"tag":"tool-calls"}}),
        ]);
        let tool_parts = [&first[2]["val"], &first[5]["val"], &first[6]["val"]];
        let arguments = tool_parts
            .iter()
            .filter_map(|part| part["arguments"].as_str())
            .collect::<String>();
        let arguments: Value = serde_json::from_str(&arguments)?;
        let call_id = &tool_parts[1]["id"];
        let messages = prompt["messages"].as_array_mut().context("prompt messages")?;
        messages.push(json!({
            "role":"assistant", "parts":[
                {"tag":"reasoning","val":format!("{}{}", first[0]["val"].as_str().unwrap(), first[3]["val"].as_str().unwrap())},
                {"tag":"text","val":format!("{}{}", first[1]["val"].as_str().unwrap(), first[4]["val"].as_str().unwrap())},
                {"tag":"tool-call","val":{"id":call_id,"name":tool_parts[1]["name"],"arguments":arguments}},
            ],
            "response":{"finish":first[8]["val"],"usage":first[7]["val"]},
        }));
        // Inject a deterministic result at the provider boundary.
        messages.push(json!({
            "role":"tool", "parts":[{"tag":"tool-result","val":{
                "call-id":call_id,"content":RESULT,"is-error":false,
            }}], "response":null,
        }));
        let second = stream_prompt(&session, &ui, STRUCTURED_LLM, prompt).await?;
        assert_eq!(second, [
            json!({"tag":"text-delta","val":"It is noon "}),
            json!({"tag":"text-delta","val":"in UTC."}),
            json!({"tag":"usage","val":{"prompt-tokens":34,"completion-tokens":5,"cached-tokens":null}}),
            json!({"tag":"finish","val":{"tag":"stop"}}),
        ]);
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let closed = session.close().await;
    checked?;
    closed?;

    let [(first_path, first), (second_path, second)] = server
        .join()
        .map_err(|_| anyhow::anyhow!("structured loopback server failed"))??;
    assert_eq!(first_path, "/v1/chat/completions");
    assert_eq!(second_path, first_path);
    let mut expected = json!({
        "model":"llama/one", "messages":[{"role":"user","content":QUESTION}],
        "tools":[{"type":"function","function":{
            "name":"clock", "description":"Read the local time", "parameters":parameters,
        }}],
        "stream":true, "stream_options":{"include_usage":true},
        "max_tokens":CAP, "temperature":0.0,
    });
    assert_eq!(first, expected);
    let messages = expected["messages"]
        .as_array_mut()
        .context("expected messages")?;
    messages.push(json!({
        "role":"assistant", "content":"Let me check.", "reasoning_content":"Need the current time.",
        "tool_calls":[{"id":CALL_ID,"type":"function","function":{"name":"clock","arguments":"{\"zone\":\"UTC\"}"}}],
    }));
    messages.push(json!({"role":"tool","tool_call_id":CALL_ID,"content":RESULT}));
    assert_eq!(second, expected);
    Ok(())
}

#[tokio::test]
#[ignore = "requires source-built Wasm Packs and TOBKIRI_TEST_REGISTERED_LLAMA_ORIGIN"]
async fn real_1b_saved_model_streams_through_admitted_ui() -> Result<()> {
    const MODEL: &str = "gemma3-1b-local";
    const SELECTION: &str = "saved-gemma";
    const PROVIDER_NAME: &str = "gemma-loopback";
    const PROVIDER: &str = "provider.gemma-loopback";
    // Keep this CPU-only probe within the provider fixture's 20-second budget.
    const CAP: u32 = 6;
    let origin = std::env::var("TOBKIRI_TEST_REGISTERED_LLAMA_ORIGIN")
        .context("set TOBKIRI_TEST_REGISTERED_LLAMA_ORIGIN to the keyless llama.cpp origin")?;
    let address: SocketAddrV4 = origin
        .strip_prefix("http://")
        .context("llama.cpp requires an HTTP loopback origin")?
        .parse()
        .context("llama.cpp origin must use a literal IPv4 address and port")?;
    ensure!(
        *address.ip() == Ipv4Addr::LOCALHOST
            && address.port() >= 1024
            && origin == format!("http://{address}"),
        "llama.cpp requires a canonical http://127.0.0.1 origin with an unprivileged port"
    );
    let root = physical_temp()?;
    let (core, start) =
        registered_core(root.path(), std::slice::from_ref(&origin), 30_000, false).await?;
    let core = Arc::new(core);
    #[cfg(unix)]
    let live = LiveConversationFixture::import(&core, root.path(), &start.profile_id).await?;
    let expected = json!({
        "profiles": [{
            "profile_id": SELECTION,
            "display_name": "Gemma 3 1B",
            "model_id": MODEL,
            "provider_id": PROVIDER,
            "route_configured": true,
            "max_output_tokens": CAP
        }],
        "count": 1,
        "registry_revision": 1
    });
    let session = core.start_bound(&start).await?;
    let saved = async {
        let provider_revision = save_connection(
            &session,
            &start.profile_id,
            PROVIDER_NAME,
            "Local llama.cpp",
            &origin,
            0,
        )
        .await?;
        let model = json!({
            "model_profile_id": SELECTION,
            "model_id": MODEL,
            "provider_instance_id": PROVIDER,
            "display_name": "Gemma 3 1B",
            "expected_revision": 0,
            "provider_registry_revision": provider_revision,
            "max_output_tokens": CAP
        });
        ensure!(
            save_model(&session, &model).await? == expected,
            "saved model differs from the selected route"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let closed = session.close().await;
    saved?;
    closed?;
    drop(session);

    let session = core.start_bound(&start).await?;
    let streamed = async {
        ensure!(
            list(&session).await? == expected,
            "saved model did not survive Session restart"
        );
        let reference = select_saved_model(&session, "gemma", 2).await?;
        ensure!(reference == SELECTION);
        #[cfg(unix)]
        let reference = {
            let result = live.get("gemma").await?;
            let record = &result["conversation"];
            ensure!(record["conversation_revision"] == 2);
            let original = record["model_reference"]
                .as_str()
                .context("live Gemma model")?;
            ensure!(original == reference);
            original.to_owned()
        };
        let ui = admitted_ui(&session)?;
        stream(&session, &ui, &reference, "Name a color.").await
    }
    .await;
    let closed = session.close().await;
    let events = streamed?;
    closed?;

    let (done, deltas) = events
        .split_last()
        .context("registered stream returned no events")?;
    ensure!(
        done["kind"] == "done",
        "registered stream ended without completion"
    );
    let mut text = String::new();
    let mut delta_count = 0;
    for event in deltas {
        match event["kind"].as_str() {
            Some("delta") => {
                let delta = event["text"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .context("registered stream returned an empty text delta")?;
                text.push_str(delta);
                delta_count += 1;
            }
            Some("usage") => {}
            _ => anyhow::bail!("unexpected registered stream event kind: {}", event["kind"]),
        }
    }
    ensure!(
        !text.trim().is_empty(),
        "registered model returned no visible text"
    );
    ensure!(
        done["text"] == text,
        "completion text differs from the streamed deltas"
    );
    println!(
        "registered real-1b receipt: selection={SELECTION} model={MODEL} plan_digest={} registry_revision=1 streamed_deltas={delta_count} done=true",
        session.plan_digest()
    );
    Ok(())
}
