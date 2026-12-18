use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as SyncMutex, OnceLock,
    },
    time::Duration,
};

use agent_client_protocol::{
    schema::{v1 as acp, ProtocolVersion},
    Agent, ByteStreams, Client, ConnectionTo, Error, Responder,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::{
    sync::{mpsc, oneshot, Mutex},
    task::JoinHandle,
};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt},
    sync::CancellationToken,
};
use xiaoo_api::{
    chat::{AgentId, ReasoningEffort},
    events::{LoopEndSummary, LoopEventSink, ToolResultEvent},
};
use xiaoo_shared::gateway::{
    controlled_delegation::ClientOperationCapabilities,
    controlled_mcp::ControlledMcpSet,
    controlled_session::{ControlledRole, ControlledSession},
    controlled_state::PortableContext,
    TurnOutcome,
};

use super::{
    delegation::{Delegation, DelegationOutcome},
    state::{
        Conversation, EncodeError, ExportRequest, History, HistoryEvent, ImportRequest,
        RESPONSES_STATE_VERSION, STATE_FORMAT, STATE_VERSION,
    },
    Config,
};
use crate::build_identity::{COMMIT, VERSION};

const PROFILE_META: &str = "org.openeuler.xiaoo/acp";
const BUILD_META: &str = "org.openeuler.xiaoo/build";
const USAGE_META: &str = "org.openeuler.xiaoo/usage";
const TURN_META: &str = "org.openeuler.xiaoo/turn";
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(
    Clone, Debug, serde::Deserialize, serde::Serialize, agent_client_protocol::JsonRpcRequest,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[request(method = "_org.openeuler.xiaoo/tools/list", response = Value)]
struct ToolsListRequest {
    session_id: acp::SessionId,
    allowed_tools: Option<Vec<String>>,
}

struct Server {
    config: Config,
    client_capabilities: OnceLock<acp::ClientCapabilities>,
    sessions: Mutex<HashMap<acp::SessionId, Arc<Session>>>,
    disconnect: CancellationToken,
}

struct Session {
    cwd: PathBuf,
    runtime: ControlledSession,
    delegation: Option<Arc<Delegation>>,
    state: Mutex<SessionState>,
    role_profile: Option<String>,
    mcp: ControlledMcpSet,
    mcp_bindings: BTreeSet<String>,
}

struct SessionState {
    profile: String,
    reasoning: ReasoningEffort,
    interaction: bool,
    history: History,
    export_blocked: bool,
    active: Option<ActivePrompt>,
    closing: bool,
}

struct ActivePrompt {
    cancel: CancellationToken,
    task: JoinHandle<()>,
    tools: Vec<String>,
}

fn invalid(message: &str) -> Error {
    Error::new(-32602, message)
}

fn profile_name<'a>(meta: Option<&'a Value>, key: &str) -> Result<Option<&'a str>, Error> {
    match meta {
        None => Ok(None),
        Some(Value::Object(options)) => options
            .get(key)
            .map(|name| {
                name.as_str()
                    .ok_or_else(|| invalid("profile must be an identifier"))
            })
            .transpose(),
        _ => Err(invalid("invalid xiaoO session options")),
    }
}

fn requested_tools(meta: Option<&Value>) -> Result<Option<Vec<String>>, Error> {
    match meta {
        None => Ok(None),
        Some(Value::Object(options)) => options
            .get("allowedTools")
            .map(|value| {
                Vec::<String>::deserialize(value).map_err(|_| invalid("invalid allowedTools"))
            })
            .transpose(),
        _ => Err(invalid("invalid xiaoO prompt options")),
    }
}

impl Server {
    fn new(config: Config) -> Self {
        Self {
            config,
            client_capabilities: OnceLock::new(),
            sessions: Mutex::new(HashMap::new()),
            disconnect: CancellationToken::new(),
        }
    }

    fn initialize(
        &self,
        request: acp::InitializeRequest,
    ) -> Result<acp::InitializeResponse, Error> {
        if self
            .client_capabilities
            .set(request.client_capabilities)
            .is_err()
        {
            return Err(Error::new(-32600, "connection is already initialized"));
        }

        let mode = if self.config.delegation.enabled() {
            "controlled-coding"
        } else {
            "controlled-text"
        };
        let capabilities = acp::AgentCapabilities::new()
            .load_session(true)
            .mcp_capabilities(acp::McpCapabilities::new().http(!self.config.mcp_servers.is_empty()))
            .session_capabilities(
                acp::SessionCapabilities::new().close(acp::SessionCloseCapabilities::new()),
            )
            .meta(meta(
                PROFILE_META,
                json!({
                "mode": mode, "version": 1, "turnToolPolicy": true,
                "userModelConfig": true,
                "elicitationForm": self.interaction_capable(),
                "roleProfiles": self.config.roles.keys().collect::<Vec<_>>(),
                    "state": {"format": STATE_FORMAT, "version": STATE_VERSION,
                        "readVersions": [STATE_VERSION, RESPONSES_STATE_VERSION],
                        "writeVersions": [STATE_VERSION, RESPONSES_STATE_VERSION]},
                }),
            ));
        Ok(acp::InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(capabilities)
            .agent_info(acp::Implementation::new("xiaoo", VERSION))
            .meta(meta(BUILD_META, json!({"commit": COMMIT}))))
    }

    fn require_initialize(&self) -> Result<(), Error> {
        if self.client_capabilities.get().is_some() {
            Ok(())
        } else {
            Err(Error::new(-32600, "initialize the connection first"))
        }
    }

    async fn session(&self, id: &acp::SessionId) -> Result<Arc<Session>, Error> {
        self.require_initialize()?;
        self.sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| invalid("unknown session"))
    }

    fn mcp_bindings(&self, servers: &[acp::McpServer]) -> Result<BTreeSet<String>, Error> {
        if self.config.mcp_servers.is_empty() && !servers.is_empty() {
            return Err(invalid("the controlled profile requires empty mcpServers"));
        }
        let mut names = BTreeSet::new();
        for server in servers {
            let acp::McpServer::Http(server) = server else {
                return Err(invalid(
                    "the controlled profile only supports Streamable HTTP MCP",
                ));
            };
            if !server.headers.is_empty()
                || server.meta.as_ref().is_some_and(|meta| !meta.is_empty())
            {
                return Err(invalid("client MCP headers and metadata are unsupported"));
            }
            let allowed = self
                .config
                .mcp_servers
                .get(&server.name)
                .is_some_and(|profile| profile.accepts_url(&server.url));
            if !allowed || !names.insert(server.name.clone()) {
                return Err(invalid("MCP server is unapproved or duplicated"));
            }
        }
        Ok(names)
    }

    fn interaction_capable(&self) -> bool {
        self.config.delegation.enabled()
            && self.config.delegation.allow_interaction
            && self
                .client_capabilities
                .get()
                .and_then(|caps| caps.elicitation.as_ref())
                .is_some_and(|caps| caps.form.is_some())
    }

    fn options(
        &self,
        profile: &str,
        reasoning: ReasoningEffort,
        interaction: bool,
    ) -> Vec<acp::SessionConfigOption> {
        let values = self
            .config
            .models
            .keys()
            .map(|id| acp::SessionConfigSelectOption::new(id.clone(), id.clone()))
            .collect::<Vec<_>>();
        let mut options =
            vec![
                acp::SessionConfigOption::select("model", "Model", profile.to_string(), values)
                    .category(acp::SessionConfigOptionCategory::Model),
            ];
        let efforts = self.config.models[profile]
            .reasoning_options()
            .iter()
            .map(|effort| acp::SessionConfigSelectOption::new(effort.as_str(), effort.as_str()))
            .collect::<Vec<_>>();
        options.push(
            acp::SessionConfigOption::select("reasoning", "Reasoning", reasoning.as_str(), efforts)
                .category(acp::SessionConfigOptionCategory::ThoughtLevel),
        );
        if self.interaction_capable() {
            let values = vec![
                acp::SessionConfigSelectOption::new("unattended", "Unattended"),
                acp::SessionConfigSelectOption::new("interactive", "Interactive"),
            ];
            options.push(acp::SessionConfigOption::select(
                "interaction",
                "Interaction",
                if interaction {
                    "interactive"
                } else {
                    "unattended"
                },
                values,
            ));
        }
        options
    }

    async fn new_session(
        &self,
        request: acp::NewSessionRequest,
        connection: ConnectionTo<Client>,
    ) -> Result<acp::NewSessionResponse, Error> {
        self.require_initialize()?;
        if let Some(reason) = &self.config.model_error {
            return Err(Error::new(-32000, reason));
        }
        let cwd = validate_workspace(&request.cwd, &request.additional_directories)?;
        let mcp = self.mcp_bindings(&request.mcp_servers)?;

        let selected = request
            .meta
            .as_ref()
            .and_then(|meta| meta.get(PROFILE_META));
        let profile = profile_name(selected, "modelProfile")?.unwrap_or(&self.config.default_model);
        let role = profile_name(selected, "roleProfile")?;
        self.create_session(
            cwd,
            profile,
            role,
            mcp,
            PortableContext::default(),
            History::new(self.config.limits),
            None,
            connection,
        )
        .await
    }

    async fn import_session(
        &self,
        request: ImportRequest,
        connection: ConnectionTo<Client>,
    ) -> Result<acp::NewSessionResponse, Error> {
        self.require_initialize()?;
        if let Some(reason) = &self.config.model_error {
            return Err(Error::new(-32000, reason));
        }
        let cwd = validate_workspace(&request.cwd, &[])?;
        let state = Conversation::decode(&request.state)
            .map_err(|_| invalid("invalid or unsupported portable state"))?;
        let saved_profile = self
            .config
            .models
            .get(&state.model_profile)
            .ok_or_else(|| invalid("unknown saved model profile"))?;
        let profile = request
            .model_profile
            .as_deref()
            .unwrap_or(&state.model_profile);
        if profile != state.model_profile {
            self.config.model(saved_profile).remember_credential().await;
        }
        let context = PortableContext {
            messages: state.messages,
            plan: state.plan,
            responses: state.responses,
        };
        context
            .validate()
            .map_err(|_| invalid("invalid portable context"))?;
        let history = History::import(state.history, self.config.limits)
            .map_err(|_| invalid("invalid portable history"))?;
        let mcp = self.mcp_bindings(&request.mcp_servers)?;
        self.create_session(
            cwd,
            profile,
            request.role_profile.as_deref(),
            mcp,
            context,
            history,
            Some(&request.state),
            connection,
        )
        .await
    }

    async fn create_session(
        &self,
        cwd: PathBuf,
        profile: &str,
        role_profile: Option<&str>,
        mcp_bindings: BTreeSet<String>,
        context: PortableContext,
        history: History,
        imported: Option<&Value>,
        connection: ConnectionTo<Client>,
    ) -> Result<acp::NewSessionResponse, Error> {
        let configured = self
            .config
            .models
            .get(profile)
            .ok_or_else(|| invalid("unknown model profile"))?;
        let model = self.config.model(configured);
        model
            .validate_token_budget()
            .map_err(|error| invalid(&format!("model profile {profile:?}: {error}")))?;
        let role_profile = role_profile.or(self.config.default_role.as_deref());
        let role = match role_profile {
            Some(id) => self
                .config
                .roles
                .get(id)
                .cloned()
                .ok_or_else(|| invalid("unknown role profile"))?,
            None => ControlledRole::default(),
        };
        let id = uuid::Uuid::new_v4().to_string();
        let session_id = acp::SessionId::new(id.clone());
        if !mcp_bindings.is_empty() {
            for profile in self.config.models.values() {
                self.config.model(profile).remember_credential().await;
            }
        }
        let mcp = ControlledMcpSet::connect(
            &self.config.mcp_servers,
            &mcp_bindings,
            self.config.limits.retry_count,
        )
        .await
        .map_err(|_| Error::new(-32000, "approved MCP servers could not be initialized"))?;
        let (runtime, delegation) = if self.config.delegation.enabled() {
            let client = self
                .client_capabilities
                .get()
                .expect("connection initialized");
            let capabilities = ClientOperationCapabilities {
                read: client.fs.read_text_file,
                write: client.fs.write_text_file && self.config.delegation.exclusive_writer,
                terminal: client.terminal,
            };
            let delegation = Arc::new(Delegation::new(
                connection,
                session_id.clone(),
                &self.config.delegation,
            ));
            (
                ControlledSession::open_delegated(
                    id,
                    cwd.clone(),
                    model,
                    self.config.limits,
                    self.config.delegation,
                    capabilities,
                    delegation.clone(),
                    &mcp,
                    role,
                    context,
                )
                .await,
                Some(delegation),
            )
        } else {
            (
                ControlledSession::open(id, cwd.clone(), model, self.config.limits, role, context)
                    .await,
                None,
            )
        };
        if imported.is_some_and(|state| {
            ControlledSession::contains_configured_credential(state, &history.logical_messages())
        }) {
            if let Ok(runtime) = runtime {
                let _ = runtime.close().await;
            }
            let _ = mcp.close().await;
            return Err(invalid("portable state contains a configured credential"));
        }
        let runtime = match runtime {
            Ok(runtime) => runtime,
            Err(_) => {
                let _ = mcp.close().await;
                return Err(Error::new(
                    -32000,
                    "session model or runtime could not be initialized",
                ));
            }
        };
        let id = session_id;
        self.sessions.lock().await.insert(
            id.clone(),
            Arc::new(Session {
                cwd,
                runtime,
                delegation,
                role_profile: role_profile.map(str::to_owned),
                mcp,
                mcp_bindings,
                state: Mutex::new(SessionState {
                    profile: profile.to_owned(),
                    reasoning: configured.default_reasoning,
                    interaction: false,
                    history,
                    export_blocked: false,
                    active: None,
                    closing: false,
                }),
            }),
        );
        Ok(
            acp::NewSessionResponse::new(id).config_options(self.options(
                profile,
                configured.default_reasoning,
                false,
            )),
        )
    }

    async fn export_session(&self, request: ExportRequest) -> Result<Value, Error> {
        let session = self.session(&request.session_id).await?;
        let state = session.state.lock().await;
        require_idle(&state)?;
        if session
            .delegation
            .as_ref()
            .is_some_and(|delegation| delegation.is_uncertain())
        {
            return Err(Error::new(-32000, "operation_result_unknown"));
        }
        if state.export_blocked {
            return Err(Error::new(
                -32000,
                "workspace changed during an incomplete prompt",
            ));
        }
        let context = session
            .runtime
            .portable_context()
            .await
            .map_err(|_| Error::new(-32000, "conversation cannot be exported"))?;
        let raw =
            Conversation::encode(&state.profile, context, &state.history).map_err(|error| {
                let message = match error {
                    EncodeError::IncompleteHistory => {
                        "conversation history has unfinished tool calls"
                    }
                    EncodeError::Serialization => "conversation cannot be exported",
                    EncodeError::SizeLimit => "conversation exceeds portable state limits",
                };
                Error::new(-32000, message)
            })?;
        if ControlledSession::contains_configured_credential(
            &raw,
            &state.history.logical_messages(),
        ) {
            return Err(Error::new(
                -32000,
                "conversation contains a configured credential",
            ));
        }
        Ok(json!({"state": raw}))
    }

    async fn load_session(
        &self,
        request: acp::LoadSessionRequest,
        connection: ConnectionTo<Client>,
    ) -> Result<acp::LoadSessionResponse, Error> {
        let cwd = validate_workspace(&request.cwd, &request.additional_directories)?;
        let mcp = self.mcp_bindings(&request.mcp_servers)?;
        let session = self.session(&request.session_id).await?;
        let state = session.state.lock().await;
        require_idle(&state)?;
        if cwd != session.cwd {
            return Err(invalid("cwd must match the session logical root"));
        }
        if mcp != session.mcp_bindings {
            return Err(invalid("MCP servers must match the session binding"));
        }
        let history = state
            .history
            .as_json()
            .map_err(|_| Error::new(-32000, "history replay could not be encoded"))?;
        if ControlledSession::contains_configured_credential(
            &history,
            &state.history.logical_messages(),
        ) {
            return Err(Error::new(
                -32000,
                "history contains a configured credential",
            ));
        }
        for update in state.history.updates() {
            connection
                .send_notification(acp::SessionNotification::new(
                    request.session_id.clone(),
                    update,
                ))
                .map_err(|_| Error::new(-32000, "history replay could not be delivered"))?;
        }
        Ok(acp::LoadSessionResponse::new().config_options(self.options(
            &state.profile,
            state.reasoning,
            state.interaction,
        )))
    }

    async fn set_config_option(
        &self,
        request: acp::SetSessionConfigOptionRequest,
    ) -> Result<acp::SetSessionConfigOptionResponse, Error> {
        let session = self.session(&request.session_id).await?;
        let mut state = session.state.lock().await;
        require_idle(&state)?;
        let value = request
            .value
            .as_value_id()
            .ok_or_else(|| invalid("config option requires a selection identifier"))?;
        let value = value.to_string();
        match request.config_id.to_string().as_str() {
            "interaction" => {
                if !self.interaction_capable() {
                    return Err(invalid("interactive elicitation is not authorized"));
                }
                state.interaction = match value.as_str() {
                    "unattended" => false,
                    "interactive" => true,
                    _ => return Err(invalid("unknown interaction mode")),
                };
            }
            "reasoning" => {
                let effort = value
                    .parse::<ReasoningEffort>()
                    .map_err(|_| invalid("unknown reasoning option"))?;
                if !self.config.models[&state.profile]
                    .reasoning_options()
                    .contains(&effort)
                {
                    return Err(invalid("reasoning option is unavailable for this model"));
                }
                state.reasoning = effort;
            }
            "model" => {
                let configured = self
                    .config
                    .models
                    .get(&value)
                    .ok_or_else(|| invalid("unknown model profile"))?;
                let model = self.config.model(configured);
                model
                    .validate_token_budget()
                    .map_err(|error| invalid(&format!("model profile {value:?}: {error}")))?;
                session
                    .runtime
                    .select_model(model)
                    .await
                    .map_err(|_| Error::new(-32000, "session model could not be initialized"))?;
                if state.profile != value {
                    state.reasoning = configured.default_reasoning;
                }
                state.profile = value;
            }
            _ => return Err(invalid("unknown session option")),
        }
        Ok(acp::SetSessionConfigOptionResponse::new(self.options(
            &state.profile,
            state.reasoning,
            state.interaction,
        )))
    }

    async fn prompt(
        &self,
        request: acp::PromptRequest,
        responder: Responder<acp::PromptResponse>,
        connection: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let session = match self.session(&request.session_id).await {
            Ok(session) => session,
            Err(error) => return responder.respond_with_error(error),
        };
        let text = match prompt_text(request.prompt) {
            Ok(text) => text,
            Err(error) => return responder.respond_with_error(error),
        };
        let mut state = session.state.lock().await;
        if let Err(error) = require_idle(&state) {
            return responder.respond_with_error(error);
        }
        let selected = request
            .meta
            .as_ref()
            .and_then(|meta| meta.get(PROFILE_META));
        let tools = match requested_tools(selected).and_then(|tools| {
            session
                .runtime
                .turn_tool_names(tools.as_deref(), state.interaction)
                .map_err(|_| invalid("requested tool is outside the session allowlist"))
        }) {
            Ok(tools) => tools,
            Err(error) => return responder.respond_with_error(error),
        };
        if session
            .delegation
            .as_ref()
            .is_some_and(|delegation| delegation.is_uncertain())
        {
            return responder.respond_with_error(Error::new(-32000, "operation_result_unknown"));
        }
        let mut history = state.history.clone();
        if history
            .push(HistoryEvent::User { text: text.clone() })
            .is_err()
        {
            return responder
                .respond_with_error(Error::new(-32000, "session history limit reached"));
        }
        let boundary = match session.runtime.boundary().await {
            Ok(boundary) => boundary,
            Err(_) => return responder.respond_with_error(Error::internal_error()),
        };
        let cancel = self.disconnect.child_token();
        let task_session = Arc::clone(&session);
        let task_cancel = cancel.clone();
        let settings = PromptSettings {
            tools: tools.clone(),
            interaction: state.interaction,
            profile: state.profile.clone(),
            reasoning: state.reasoning,
        };
        let task = tokio::spawn(async move {
            let turn_meta = settings.metadata();
            let mut capture = PromptCapture {
                history,
                changed_workspace: false,
                permission_rejected: false,
            };
            let mut result = run_prompt(
                &task_session,
                text,
                settings,
                task_cancel,
                &request.session_id,
                &connection,
                &mut capture,
            )
            .await;
            let mut state = task_session.state.lock().await;
            if result.as_ref().is_ok_and(|response| {
                response.stop_reason != acp::StopReason::Cancelled || capture.permission_rejected
            }) {
                state.history = capture.history;
            } else {
                state.export_blocked |= capture.changed_workspace;
                if task_session.runtime.rollback(boundary).await.is_err() {
                    state.export_blocked = true;
                    result = Err(Error::new(-32000, "prompt state could not be rolled back")
                        .data(json!({"turn": turn_meta})));
                }
            }
            // Serialize terminal response and idle admission for this session.
            let _ = responder.respond_with_result(result);
            state.active = None;
        });
        state.active = Some(ActivePrompt {
            cancel,
            task,
            tools,
        });
        Ok(())
    }

    async fn tools_list(&self, request: ToolsListRequest) -> Result<Value, Error> {
        let session = self.session(&request.session_id).await?;
        let state = session.state.lock().await;
        let names = match &state.active {
            Some(active) if request.allowed_tools.is_none() => active.tools.clone(),
            _ => {
                require_idle(&state)?;
                session
                    .runtime
                    .turn_tool_names(request.allowed_tools.as_deref(), state.interaction)
                    .map_err(|_| invalid("requested tool is outside the session allowlist"))?
            }
        };
        let mut sources = BTreeSet::new();
        let tools = names
            .into_iter()
            .map(|name| {
                let source = session.mcp.source(&name).unwrap_or("builtin");
                sources.insert(source);
                json!({"name": name, "source": source})
            })
            .collect::<Vec<_>>();
        Ok(json!({"tools": tools, "roleProfile": session.role_profile,
            "maxTurns": session.runtime.max_turns(), "discoverySources": sources}))
    }

    async fn cancel(&self, id: &acp::SessionId) -> Result<(), Error> {
        let session = self.session(id).await?;
        if let Some(active) = &session.state.lock().await.active {
            active.cancel.cancel();
        }
        Ok(())
    }

    async fn close(
        self: &Arc<Self>,
        id: &acp::SessionId,
    ) -> Result<acp::CloseSessionResponse, Error> {
        let session = self.session(id).await?;
        let active = {
            let mut state = session.state.lock().await;
            if state.closing {
                return Err(Error::new(-32000, "session is closing"));
            }
            state.closing = true;
            state.active.take()
        };
        if let Some(active) = &active {
            active.cancel.cancel();
        }

        let server = Arc::clone(self);
        let id = id.clone();
        // The cleanup task owns the closing session until both the prompt and
        // runtime close have settled, even if the request's deadline expires.
        let cleanup = tokio::spawn(async move {
            if let Some(active) = active {
                let _ = active.task.await;
            }
            match session.runtime.close().await {
                Ok(()) => {
                    let released = session.mcp.close().await;
                    server.sessions.lock().await.remove(&id);
                    released.map_err(|_| {
                        Error::new(-32000, "MCP session release could not be confirmed")
                    })?;
                    Ok(acp::CloseSessionResponse::new())
                }
                Err(_) => {
                    session.state.lock().await.closing = false;
                    Err(Error::new(-32000, "session close failed"))
                }
            }
        });
        match tokio::time::timeout(CLOSE_TIMEOUT, cleanup).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(Error::new(-32000, "session cleanup failed")),
            Err(_) => Err(Error::new(
                -32000,
                "session close timed out; cleanup continues",
            )),
        }
    }
}

fn validate_workspace(cwd: &Path, extra: &[PathBuf]) -> Result<PathBuf, Error> {
    if !extra.is_empty() {
        return Err(invalid("additional roots are unsupported"));
    }
    ControlledSession::normalize_workspace_root(cwd)
        .map_err(|_| invalid("cwd must be a valid absolute UTF-8 path"))
}

fn require_idle(state: &SessionState) -> Result<(), Error> {
    if state.closing || state.active.is_some() {
        Err(Error::new(-32000, "session is busy"))
    } else {
        Ok(())
    }
}

fn meta(key: &str, value: Value) -> acp::Meta {
    Map::from_iter([(key.to_string(), value)])
}

fn prompt_text(blocks: Vec<acp::ContentBlock>) -> Result<String, Error> {
    let text = blocks
        .into_iter()
        .map(|block| match block {
            acp::ContentBlock::Text(block) => Ok(block.text),
            acp::ContentBlock::ResourceLink(link) => Ok(format!("{} ({})", link.name, link.uri)),
            _ => Err(invalid("the text profile supports text and resource links")),
        })
        .collect::<Result<Vec<_>, _>>()?
        .join("\n\n");
    if text.trim().is_empty() {
        return Err(invalid("prompt must contain content"));
    }
    Ok(text)
}

enum QueuedUpdate {
    Notification(acp::SessionUpdate),
    Flush(oneshot::Sender<()>),
}

#[derive(Clone)]
pub(crate) struct TurnUpdates {
    sender: mpsc::UnboundedSender<QueuedUpdate>,
    cancel: CancellationToken,
    delivery_failed: Arc<AtomicBool>,
}

impl TurnUpdates {
    fn fail(&self) {
        self.delivery_failed.store(true, Ordering::Release);
        self.cancel.cancel();
    }

    pub fn emit(&self, update: acp::SessionUpdate) -> Result<(), ()> {
        // Loop event sinks and tool completion callbacks are synchronous.
        self.sender
            .send(QueuedUpdate::Notification(update))
            .map_err(|_| self.fail())
    }

    pub async fn flush(&self) -> Result<(), ()> {
        let (flushed, done) = oneshot::channel();
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(()),
            result = async {
                self.sender.send(QueuedUpdate::Flush(flushed)).map_err(|_| ())?;
                done.await.map_err(|_| ())
            } => result,
        }
    }
}

struct TurnOutput {
    updates: TurnUpdates,
    runtime_cancel: CancellationToken,
    rejected: Arc<AtomicBool>,
    text: SyncMutex<String>,
    reasoning: SyncMutex<String>,
}

impl TurnOutput {
    fn has_current_output(&self) -> bool {
        [&self.text, &self.reasoning].iter().any(|buffer| {
            !buffer
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        })
    }

    fn emit_snapshot(
        &self,
        previous: &SyncMutex<String>,
        current: &str,
        update: fn(acp::ContentChunk) -> acp::SessionUpdate,
    ) {
        let mut previous = previous.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(delta) = current.strip_prefix(previous.as_str()) {
            if !delta.is_empty() {
                let _ = self
                    .updates
                    .emit(update(acp::ContentChunk::new(delta.into())));
                previous.push_str(delta);
            }
        } else {
            // ACP updates append text. A changed prefix cannot be sent.
            self.updates.fail();
        }
    }
}

impl LoopEventSink for TurnOutput {
    fn on_turn_start(&self, _: &AgentId, _: u32) {
        for buffer in [&self.text, &self.reasoning] {
            buffer
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clear();
        }
    }

    fn on_assistant_message(&self, _: &AgentId, text: &str) {
        self.emit_snapshot(&self.text, text, acp::SessionUpdate::AgentMessageChunk);
    }

    fn on_assistant_reasoning(&self, _: &AgentId, reasoning: &str) {
        self.emit_snapshot(
            &self.reasoning,
            reasoning,
            acp::SessionUpdate::AgentThoughtChunk,
        );
    }

    fn on_tool_result(&self, _: &AgentId, _: &ToolResultEvent) {
        // The batch finished. The loop records these results before observing cancellation.
        if self.rejected.load(Ordering::Acquire) {
            self.runtime_cancel.cancel();
        }
    }
    fn on_loop_end(&self, _: &AgentId, _: &LoopEndSummary) {}
}

struct PromptCapture {
    history: History,
    changed_workspace: bool,
    permission_rejected: bool,
}

struct PromptSettings {
    tools: Vec<String>,
    interaction: bool,
    profile: String,
    reasoning: ReasoningEffort,
}

impl PromptSettings {
    fn metadata(&self) -> Value {
        json!({"modelProfile": self.profile, "reasoning": self.reasoning})
    }
}

async fn run_prompt(
    session: &Arc<Session>,
    text: String,
    settings: PromptSettings,
    cancel: CancellationToken,
    id: &acp::SessionId,
    connection: &ConnectionTo<Client>,
    capture: &mut PromptCapture,
) -> Result<acp::PromptResponse, Error> {
    let (sender, receiver) = mpsc::unbounded_channel();
    let updates = TurnUpdates {
        sender,
        cancel: cancel.clone(),
        delivery_failed: Arc::new(AtomicBool::new(false)),
    };
    let runtime_cancel = cancel.child_token();
    let rejected = Arc::new(AtomicBool::new(false));
    let output = Arc::new(TurnOutput {
        updates: updates.clone(),
        runtime_cancel: runtime_cancel.clone(),
        rejected: rejected.clone(),
        text: SyncMutex::default(),
        reasoning: SyncMutex::default(),
    });
    let turn_meta = settings.metadata();
    if let Some(delegation) = &session.delegation {
        delegation.start(
            runtime_cancel.clone(),
            updates.clone(),
            settings.interaction,
            rejected.clone(),
        );
    }
    let task_session = Arc::clone(session);
    let task_output = output.clone();
    let turn = tokio::spawn(async move {
        task_session
            .runtime
            .prompt(
                text,
                settings.tools,
                settings.reasoning,
                task_output,
                runtime_cancel,
            )
            .await
    });

    let mut history_error = None;
    let mut text_bytes = 0;
    let mut reasoning_bytes = 0;
    let mut emit = |queued| match queued {
        QueuedUpdate::Notification(update) => {
            if history_error.is_some() || updates.delivery_failed.load(Ordering::Acquire) {
                return;
            }
            let mut delivered = (0, 0);
            if let Some(event) = HistoryEvent::capture(&update) {
                delivered = match &event {
                    HistoryEvent::Assistant { text } => (text.len(), 0),
                    HistoryEvent::Thought { text } => (0, text.len()),
                    _ => (0, 0),
                };
                if let Err(error) = capture.history.push(event) {
                    history_error = Some(error);
                    cancel.cancel();
                    return;
                }
            }
            if connection
                .send_notification(acp::SessionNotification::new(id.clone(), update))
                .is_err()
            {
                updates.fail();
            } else {
                text_bytes += delivered.0;
                reasoning_bytes += delivered.1;
            }
        }
        QueuedUpdate::Flush(flushed) => {
            let _ = flushed.send(());
        }
    };
    let (turn, (outcome, changed_workspace)) =
        drain_prompt_updates(receiver, &mut emit, turn, session.delegation.as_deref()).await;
    capture.changed_workspace = changed_workspace;

    let error_data = || match turn.as_ref() {
        Ok((_, usage)) => {
            let mut data = json!({"usage": usage, "turn": turn_meta});
            if let Some(mut failure) = usage.model_failure.clone() {
                if failure.request_id.as_ref().is_some_and(|id| {
                    ControlledSession::contains_configured_credential(&json!(id), &[])
                }) {
                    failure.request_id = None;
                }
                data["modelError"] = json!(failure);
            }
            data
        }
        Err(_) => json!({"turn": turn_meta}),
    };
    let delivery_interrupted = || {
        Error::new(
            -32000,
            format!(
                "prompt delivery interrupted after publishing {text_bytes} text bytes and {reasoning_bytes} reasoning bytes"
            ),
        )
        .data(error_data())
    };
    let delegation_error = match outcome {
        DelegationOutcome::Settled => None,
        DelegationOutcome::InteractionRequired => Some("interaction_required"),
        DelegationOutcome::Uncertain => Some("operation_result_unknown"),
    };
    if let Some(message) = delegation_error {
        return Err(Error::new(-32000, message).data(error_data()));
    }
    if let Some(error) = history_error {
        return Err(Error::new(-32000, error.to_string()).data(error_data()));
    }
    if updates.delivery_failed.load(Ordering::Acquire) {
        return Err(delivery_interrupted());
    }
    let (result, usage) = turn.as_ref().map_err(|_| {
        if output.has_current_output() && (text_bytes != 0 || reasoning_bytes != 0) {
            delivery_interrupted()
        } else {
            Error::internal_error().data(error_data())
        }
    })?;
    let reason = match result {
        Ok(TurnOutcome::Complete) => acp::StopReason::EndTurn,
        Ok(TurnOutcome::MaxTurnsReached) => acp::StopReason::MaxTurnRequests,
        Ok(TurnOutcome::BudgetExhausted) => acp::StopReason::MaxTokens,
        Ok(TurnOutcome::Cancelled) => acp::StopReason::Cancelled,
        Err(_) if cancel.is_cancelled() => acp::StopReason::Cancelled,
        Err(error) => {
            if let Some(reason) = error.compression_failure() {
                return Err(Error::new(-32000, reason).data(error_data()));
            }
            if output.has_current_output() && (text_bytes != 0 || reasoning_bytes != 0) {
                return Err(delivery_interrupted());
            }
            return Err(Error::new(-32000, "prompt failed").data(error_data()));
        }
    };
    capture.permission_rejected = matches!(result, Ok(TurnOutcome::Cancelled))
        && rejected.load(Ordering::Acquire)
        && !cancel.is_cancelled();
    if reason != acp::StopReason::Cancelled || capture.permission_rejected {
        capture
            .history
            .ensure_complete()
            .map_err(|error| Error::new(-32000, error.to_string()).data(error_data()))?;
    }
    let mut metadata = meta(
        USAGE_META,
        serde_json::to_value(usage).map_err(|_| Error::internal_error())?,
    );
    metadata.insert(TURN_META.into(), turn_meta);
    Ok(acp::PromptResponse::new(reason).meta(metadata))
}

async fn drain_prompt_updates<T>(
    mut receiver: mpsc::UnboundedReceiver<QueuedUpdate>,
    mut emit: impl FnMut(QueuedUpdate),
    producer: impl Future<Output = T>,
    delegation: Option<&Delegation>,
) -> (T, (DelegationOutcome, bool)) {
    let finish = async {
        let result = producer.await;
        // The prompt owner must settle callbacks even if the producer panicked.
        let settled = match delegation {
            Some(delegation) => delegation.settle().await,
            None => (DelegationOutcome::Settled, false),
        };
        (result, settled)
    };
    tokio::pin!(finish);
    let result = loop {
        tokio::select! {
            result = &mut finish => break result,
            Some(update) = receiver.recv() => emit(update),
        }
    };
    while let Ok(update) = receiver.try_recv() {
        emit(update);
    }
    result
}

pub async fn serve(config: Config) -> anyhow::Result<()> {
    let server = Arc::new(Server::new(config));
    let init = Arc::clone(&server);
    let new = Arc::clone(&server);
    let select = Arc::clone(&server);
    let prompt = Arc::clone(&server);
    let cancel = Arc::clone(&server);
    let close = Arc::clone(&server);
    let tools_list = Arc::clone(&server);
    let export = Arc::clone(&server);
    let import = Arc::clone(&server);
    let load = Arc::clone(&server);
    let agent = Agent
        .builder()
        .name("xiaoo")
        .on_receive_request(
            async move |request: acp::InitializeRequest,
                        responder: Responder<acp::InitializeResponse>,
                        _| { responder.respond_with_result(init.initialize(request)) },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::NewSessionRequest,
                        responder: Responder<acp::NewSessionResponse>,
                        connection| {
                responder.respond_with_result(new.new_session(request, connection).await)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::SetSessionConfigOptionRequest,
                        responder: Responder<acp::SetSessionConfigOptionResponse>,
                        _| {
                responder.respond_with_result(select.set_config_option(request).await)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::PromptRequest,
                        responder: Responder<acp::PromptResponse>,
                        connection| {
                prompt.prompt(request, responder, connection).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ToolsListRequest, responder: Responder<Value>, _| {
                responder.respond_with_result(tools_list.tools_list(request).await)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ExportRequest, responder: Responder<Value>, _| {
                responder.respond_with_result(export.export_session(request).await)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ImportRequest,
                        responder: Responder<acp::NewSessionResponse>,
                        connection| {
                responder.respond_with_result(import.import_session(request, connection).await)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::LoadSessionRequest,
                        responder: Responder<acp::LoadSessionResponse>,
                        connection| {
                responder.respond_with_result(load.load_session(request, connection).await)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |request: acp::CancelNotification, _| {
                cancel.cancel(&request.session_id).await
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: acp::CloseSessionRequest,
                        responder: Responder<acp::CloseSessionResponse>,
                        _| {
                responder.respond_with_result(close.close(&request.session_id).await)
            },
            agent_client_protocol::on_receive_request!(),
        );
    let streams = ByteStreams::new(
        tokio::io::stdout().compat_write(),
        tokio::io::stdin().compat(),
    );
    let result = agent.connect_to(streams).await;
    server.disconnect.cancel();
    let sessions = server
        .sessions
        .lock()
        .await
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    let mut closing = tokio::task::JoinSet::new();
    for id in sessions {
        let server = server.clone();
        closing.spawn(async move { server.close(&id).await });
    }
    while closing.join_next().await.is_some() {}
    result.map_err(|_| anyhow::anyhow!("ACP transport failed"))
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/acp/server_updates_test.rs"]
mod tests;
