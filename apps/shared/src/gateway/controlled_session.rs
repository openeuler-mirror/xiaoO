use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agent_contracts::backend::capability::{
    exec::{ExecRequest, ExecResult, OperationExec},
    export::{ExportFileRequest, OperationExport},
    filesystem::{
        OperationFileSystem, ReadBytesRequest, TempPathRequest, WriteBytesOutcome,
        WriteBytesRequest,
    },
    path::{OperationPathResolver, ResolvePathRequest},
    search::{GlobRequest, GlobResult, GrepRequest, GrepResult, OperationSearch},
};
use agent_contracts::backend::{
    BackendId, BackendInstance, BackendInstanceId, BackendLifecycleState, BackendPath,
    BackendProviderKind, OperationBackend, OperationBackendCapabilities, OperationError, PathStat,
    SharedExportedFileHandle,
};
use agent_contracts::tool::ToolRegistry;
use agent_contracts::{LlmProvider, LoopEventSink, ProviderCapabilities};
use agent_types::context::{FeatureFlags, TokenBudgetConfig};
use agent_types::hook::{HookerDefaultMode, HookerRegistryConfig};
use agent_types::{LlmError, LlmRequest, LlmResponse, ReasoningEffort, StopReason, StreamChunk};
use async_trait::async_trait;
use hook::{framework::HookerRegistryBuilderImpl, HookerRegistryBuilder};
use llm_client::{
    LlmProviderWrapper, ModelFailure, RequestHeadersConfig, ResponsesContinuation, ResponsesState,
};
use operation_backend::ClientBackend;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tool::{
    checkpoint_todos, restore_checkpoint_todos, BuiltinToolSource, CheckpointTodoItem,
    EmptyToolRegistry,
};
use xiaoo_api::{
    chat::AgentId,
    runtime::{LoopStateSnapshot, RuntimeState},
};

use crate::backend::{BackendError, BackendManager};

use super::controlled_delegation::{
    registry, restrict, ClientOperationCapabilities, ControlledToolClient,
};
use super::controlled_limits::{ControlledLimits, DelegationConfig, Permission};
pub use super::controlled_limits::{ControlledModelProfile, ControlledRole};
use super::controlled_mcp::ControlledMcpSet;
use super::controlled_state::{
    decode_plan, encode_plan, PortableBlock, PortableContext, PortableTodo,
};
use super::llm_assembly::{build_controlled_llm_provider, LlmAssemblyInput, UserModelInput};
use super::{
    CoreBackedSessionService, GatewayEntryContext, InMemorySessionStore, ResolvedSessionRuntime,
    SessionControlPlane, SessionOpenRequest, SessionRecord, SessionRuntimeBindings,
    SessionRuntimeBuildInput, SessionRuntimeDescriptor, SessionRuntimeResolveError,
    SessionRuntimeResolver, SessionService, SessionStore, TurnOutcome,
};

#[derive(Clone, Default)]
pub struct SessionCredentials(Arc<Mutex<HashMap<String, bool>>>);

impl SessionCredentials {
    pub(super) fn protect(&self, value: &str) {
        if value.trim().is_empty() {
            return;
        }
        let mut keys = self.0.lock().unwrap_or_else(|e| e.into_inner());
        keys.insert(value.to_owned(), true);
        // Tool output may itself contain JSON encoded inside a string.
        let json = serde_json::to_string(value).expect("string serialization");
        let escaped = &json[1..json.len() - 1];
        if escaped != value {
            keys.insert(escaped.to_owned(), true);
        }
    }

    fn model_key(&self, key: &str, profile: &ControlledModelProfile) {
        if matches!(key, "ollama" | "local" | "test") && profile.is_local_endpoint() {
            // A remote profile or protected header sharing this value takes precedence.
            let mut keys = self.0.lock().unwrap_or_else(|e| e.into_inner());
            keys.entry(key.to_owned()).or_insert(false);
        } else {
            self.protect(key);
        }
    }

    pub fn contains(&self, data: &Value) -> bool {
        value_contains_credential(data, &self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn redact_plan(&self, entries: &mut [PortableTodo]) -> bool {
        let mut changed = false;
        for todo in entries {
            changed |= self.redact(&mut todo.content);
            if let Some(id) = &mut todo.id {
                changed |= self.redact(id);
            }
        }
        changed
    }

    // Preserve byte offsets so replay can split the sanitized text at the original chunk boundaries.
    pub fn redact(&self, text: &mut String) -> bool {
        let known = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mask = (b'*'..=b'~')
            .find(|b| known.keys().all(|key| !key.as_bytes().contains(b)))
            .unwrap_or(b'*');
        let mut masked = None;
        for (key, strict) in known.iter() {
            for start in credential_matches(text, key, *strict) {
                let bytes = masked.get_or_insert_with(|| text.as_bytes().to_vec());
                bytes[start..start + key.len()].fill(mask);
            }
        }
        let Some(bytes) = masked else { return false };
        *text = String::from_utf8(bytes).expect("only whole UTF-8 matches are masked");
        true
    }

    fn redact_input(&self, input: &mut Value) -> anyhow::Result<bool> {
        let mut changed = false;
        match input {
            Value::String(text) => changed = self.redact(text),
            Value::Array(items) => {
                for item in items {
                    changed |= self.redact_input(item)?;
                }
            }
            Value::Object(fields) => {
                for (mut key, mut value) in std::mem::take(fields) {
                    changed |= self.redact(&mut key);
                    changed |= self.redact_input(&mut value)?;
                    anyhow::ensure!(
                        fields.insert(key, value).is_none(),
                        "duplicate tool input key after redaction"
                    );
                }
            }
            scalar if self.contains(scalar) => {
                *scalar = Value::String("*".repeat(scalar.to_string().len()));
                changed = true;
            }
            _ => (),
        }
        Ok(changed)
    }
}

impl ControlledModelProfile {
    fn is_local_endpoint(&self) -> bool {
        let base = self
            .api_base
            .as_deref()
            .or_else(|| llm_client::resolve_provider_profile(&self.provider)?.default_base_url);
        let Some(url) = base.and_then(|base| reqwest::Url::parse(base.trim()).ok()) else {
            return false;
        };
        match (url.scheme(), url.host_str()) {
            ("unix", None) => url.path().starts_with('/'),
            ("http" | "https", Some(host)) => {
                host == "localhost"
                    || host == "[::1]"
                    || host
                        .parse::<std::net::Ipv4Addr>()
                        .is_ok_and(|ip| ip.is_loopback())
            }
            _ => false,
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        match (&self.api_key_env, &self.api_key_file) {
            (Some(name), None) if !name.is_empty() && !name.contains(['=', '\0']) => (),
            (None, Some(path)) if path.is_absolute() => (),
            _ => anyhow::bail!(
                "profile requires one credential environment variable or absolute file reference"
            ),
        }
        self.validate_settings()
    }

    fn validate_settings(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.provider.trim().is_empty() && !self.model.trim().is_empty(),
            "profile provider and model are required"
        );
        self.validate_limits()?;
        let options = self.reasoning_options();
        anyhow::ensure!(
            options.contains(&self.default_reasoning)
                && options.iter().enumerate().all(|(index, effort)| {
                    !options[..index].contains(effort)
                        && llm_client::supports_reasoning_option(
                            &self.provider,
                            &self.model,
                            *effort,
                        )
                }),
            "invalid model reasoning options"
        );
        Ok(())
    }

    pub fn reasoning_options(&self) -> &[ReasoningEffort] {
        self.reasoning_efforts
            .as_deref()
            .unwrap_or(&[ReasoningEffort::Default])
    }

    async fn read_credential(&self) -> anyhow::Result<String> {
        self.validate()?;
        let key = match (&self.api_key_env, &self.api_key_file) {
            (Some(name), None) => std::env::var(name).ok(),
            (None, Some(path)) => tokio::fs::read_to_string(path).await.ok(),
            _ => None,
        }
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .ok_or_else(|| anyhow::anyhow!("model credential unavailable"))?;
        Ok(key)
    }

    async fn resolve(
        &self,
        usage: Arc<Mutex<TurnUsage>>,
        limits: ControlledLimits,
        credentials: &SessionCredentials,
    ) -> anyhow::Result<ResolvedModel> {
        self.validate_token_budget()?;
        let mut input = self.assembly_input(Default::default());
        let key = self.read_credential().await?;
        credentials.model_key(&key, self);
        input.api_key = Some(key);
        let (provider, _) = build_controlled_llm_provider(input).await?;
        self.validate_provider_limits(&provider)?;
        Ok(self.wrap_provider(&provider, usage, limits, None))
    }

    fn wrap_provider(
        &self,
        provider: &LlmProviderWrapper,
        usage: Arc<Mutex<TurnUsage>>,
        limits: ControlledLimits,
        settings: Option<&UserModelSettings>,
    ) -> ResolvedModel {
        let responses = provider.responses_state();
        let metered = Arc::new(MeteredProvider {
            inner: provider.inner(),
            usage: usage.clone(),
        });
        let policy = limits.request_policy(self);
        let provider = if settings.is_some() {
            provider
                .clone()
                .with_inner(metered)
                .with_default_request_transport(policy)
        } else {
            LlmProviderWrapper::new(metered, None, None).with_request_policy(policy)
        };
        ResolvedModel {
            name: self.model.clone(),
            settings: settings.cloned().unwrap_or_else(|| UserModelSettings {
                token_budget: self.token_budget(),
                compact: Default::default(),
                kvcache_enabled: false,
                kvcache_debug_enabled: false,
            }),
            provider: Arc::new(provider.with_failure_observer(Arc::new(move |failure| {
                usage
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .model_failure = failure;
            }))),
            responses,
        }
    }

    pub fn user_input(&self, headers: RequestHeadersConfig) -> Result<UserModelInput, String> {
        self.validate_limits()
            .map_err(|_| "invalid user model config")?;
        UserModelInput::prepare(self.assembly_input(headers))
    }

    fn assembly_input(&self, request_headers: RequestHeadersConfig) -> LlmAssemblyInput {
        LlmAssemblyInput {
            provider: self.provider.clone(),
            model: self.model.clone(),
            api_base: self.api_base.clone(),
            api_key: None,
            api_key_env: self.api_key_env.clone(),
            request_headers,
            context_window_override: Some(self.context_window()),
            agent_id: None,
        }
    }
}

#[derive(Clone)]
pub struct UserModelSettings {
    pub token_budget: TokenBudgetConfig,
    pub compact: compact::CompactOverrides,
    pub kvcache_enabled: bool,
    pub kvcache_debug_enabled: bool,
}

pub struct ControlledModel<'a>(
    pub &'a ControlledModelProfile,
    pub Option<(&'a UserModelInput, &'a UserModelSettings)>,
    pub SessionCredentials,
);

impl<'a> From<&'a ControlledModelProfile> for ControlledModel<'a> {
    fn from(profile: &'a ControlledModelProfile) -> Self {
        Self(profile, None, SessionCredentials::default())
    }
}

impl ControlledModel<'_> {
    pub fn validate_token_budget(&self) -> anyhow::Result<()> {
        if self.1.is_none() {
            self.0.validate_token_budget()?;
        }
        Ok(())
    }

    pub async fn remember_credential(&self) {
        if let Some((input, _)) = self.1 {
            if let Some(key) = input.0.api_key() {
                self.2.model_key(key, self.0);
            }
            for value in input.0.protected_headers() {
                self.2.protect(value);
            }
        } else if let Ok(key) = self.0.read_credential().await {
            self.2.model_key(&key, self.0);
        }
    }

    async fn resolve(
        self,
        usage: Arc<Mutex<TurnUsage>>,
        limits: ControlledLimits,
    ) -> anyhow::Result<ResolvedModel> {
        let Self(profile, input, ref credentials) = self;
        match input {
            Some((input, settings)) => {
                self.remember_credential().await;
                let provider = input.create(profile.model.clone())?;
                profile.validate_provider_limits(&provider)?;
                Ok(profile.wrap_provider(&provider, usage, limits, Some(settings)))
            }
            None => profile.resolve(usage, limits, credentials).await,
        }
    }
}

struct ResolvedModel {
    settings: UserModelSettings,
    name: String,
    provider: Arc<LlmProviderWrapper>,
    responses: Option<ResponsesState>,
}

impl ResolvedModel {
    fn restore_responses(&self, continuation: Option<ResponsesContinuation>) -> anyhow::Result<()> {
        match &self.responses {
            Some(state) => state.restore(continuation)?,
            None => anyhow::ensure!(continuation.is_none(), "Responses model profile required"),
        }
        Ok(())
    }
}

#[derive(Default)]
struct TurnUsage {
    input: usize,
    output: usize,
    reported: bool,
    incomplete: bool,
    model_failure: Option<ModelFailure>,
}

impl TurnUsage {
    fn report(&self, interrupted: bool) -> ControlledTurnUsage {
        let status = match (self.reported, self.incomplete || interrupted) {
            (false, _) => "unavailable",
            (true, true) => "partial",
            (true, false) => "complete",
        };
        ControlledTurnUsage {
            version: 1,
            input_tokens: self.reported.then_some(self.input),
            output_tokens: self.reported.then_some(self.output),
            status,
            model_failure: interrupted.then(|| self.model_failure.clone()).flatten(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlledTurnUsage {
    version: u8,
    input_tokens: Option<usize>,
    output_tokens: Option<usize>,
    status: &'static str,
    #[serde(skip)]
    pub model_failure: Option<ModelFailure>,
}

struct MeteredProvider {
    inner: Arc<dyn LlmProvider>,
    usage: Arc<Mutex<TurnUsage>>,
}

struct UsageAttempt<'a> {
    usage: &'a Mutex<TurnUsage>,
    finished: bool,
}

impl UsageAttempt<'_> {
    fn finish(mut self, result: &Result<LlmResponse, LlmError>) {
        self.finished = true;
        // A 429 HTTP response rejects the request before the provider generates
        // output. A rate limit reported inside a stream may follow generation.
        if matches!(
            result,
            Err(LlmError::RateLimited {
                response_status: Some(429),
                ..
            })
        ) {
            return;
        }
        let mut meter = self.usage.lock().unwrap_or_else(|error| error.into_inner());
        if let Ok(response) = result {
            let usage = &response.message.usage;
            // A positive total alone cannot be attributed to either direction.
            // Explicit zeroes can be counted; default zeroes mean usage is missing.
            let has_breakdown = usage.prompt_tokens != 0 || usage.completion_tokens != 0;
            let reported_zero = usage.explicitly_reported && usage.total_tokens == 0;
            if has_breakdown || reported_zero {
                meter.reported = true;
                meter.input = meter.input.saturating_add(usage.prompt_tokens);
                meter.output = meter.output.saturating_add(usage.completion_tokens);
                return;
            }
        }
        meter.incomplete = true;
    }
}

impl Drop for UsageAttempt<'_> {
    fn drop(&mut self) {
        // A request deadline can drop the future before the provider reports usage.
        if !self.finished {
            self.usage
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .incomplete = true;
        }
    }
}

impl MeteredProvider {
    fn attempt(&self) -> UsageAttempt<'_> {
        UsageAttempt {
            usage: &self.usage,
            finished: false,
        }
    }
}

#[async_trait]
impl LlmProvider for MeteredProvider {
    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        let attempt = self.attempt();
        let result = self.inner.complete(request).await;
        attempt.finish(&result);
        check_tool_names(request, result)
    }

    async fn complete_stream(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        let attempt = self.attempt();
        let result = self.inner.complete_stream(request, on_chunk).await;
        attempt.finish(&result);
        check_tool_names(request, result)
    }

    async fn complete_stream_discarding_deltas(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        let attempt = self.attempt();
        let result = self
            .inner
            .complete_stream_discarding_deltas(request, on_chunk)
            .await;
        attempt.finish(&result);
        check_tool_names(request, result)
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }
}

fn check_tool_names(
    request: &LlmRequest,
    result: Result<LlmResponse, LlmError>,
) -> Result<LlmResponse, LlmError> {
    let response = result?;
    if matches!(response.message.stop_reason, StopReason::MaxTokens) {
        return Ok(response);
    }
    if request.tools.is_empty() && !response.message.tool_calls.is_empty() {
        return Err(LlmError::ParseError(
            "model returned tools when tools were disabled".into(),
        ));
    }
    if response
        .message
        .tool_calls
        .iter()
        .any(|call| call.tool_name.len() > 128)
    {
        return Err(LlmError::ParseError(
            "model tool name exceeds 128 bytes".into(),
        ));
    }
    Ok(response)
}

impl ControlledRole {
    pub fn validate(&self) -> anyhow::Result<()> {
        self.validate_limits()?;
        anyhow::ensure!(
            self.system_prompt
                .as_ref()
                .is_none_or(|prompt| !prompt.trim().is_empty()),
            "role system prompt must be nonempty"
        );
        Ok(())
    }
}

struct ControlledResolver {
    model: RwLock<ResolvedModel>,
    cwd: PathBuf,
    tools: Arc<dyn ToolRegistry>,
    turn_tools: Mutex<Option<Arc<dyn ToolRegistry>>>,
    role: ControlledRole,
}

struct TurnToolsGuard<'a> {
    slot: &'a Mutex<Option<Arc<dyn ToolRegistry>>>,
}

impl Drop for TurnToolsGuard<'_> {
    fn drop(&mut self) {
        *self.slot.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

impl ControlledResolver {
    fn restrict_turn_tools(&self, tools: Vec<String>) -> TurnToolsGuard<'_> {
        let tools = restrict(self.tools.clone(), Some(&tools.into_iter().collect()));
        *self
            .turn_tools
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(tools);
        TurnToolsGuard {
            slot: &self.turn_tools,
        }
    }
}

fn no_hooks() -> HookerRegistryConfig {
    HookerRegistryConfig {
        default: HookerDefaultMode::None,
        ..Default::default()
    }
}

#[async_trait]
impl SessionRuntimeResolver for ControlledResolver {
    async fn resolve(
        &self,
        _request: &SessionRuntimeBuildInput,
        _existing: Option<&SessionRecord>,
    ) -> Result<ResolvedSessionRuntime, SessionRuntimeResolveError> {
        let model = self.model.read().await;
        let tools = self
            .turn_tools
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .unwrap_or_else(|| self.tools.clone());
        let has_tools = tools.spec_count() != 0;
        Ok(ResolvedSessionRuntime {
            descriptor: SessionRuntimeDescriptor {
                agent_id: AgentId("main".to_string()),
                model: model.name.clone(),
                llm: None,
                system_prompt: self.role.system_prompt.clone().unwrap_or_else(|| if has_tools {
                    "You are xiaoO. Use the available client tools to help the user in their workspace."
                } else {
                    "You are xiaoO in a text conversation. Respond to the user directly."
                }.to_string()),
                feature_flags: FeatureFlags {
                    tool_execution: has_tools,
                    skill_matching: false,
                    skill_discovery: false,
                    kvcache_enabled: model.settings.kvcache_enabled,
                    kvcache_debug_enabled: model.settings.kvcache_debug_enabled,
                    ..Default::default()
                },
                token_budget: model.settings.token_budget.clone(),
                workspace_root: self.cwd.clone(),
                max_turns: Some(self.role.turn_limit()),
                subagent_roles: Default::default(),
            },
            entry_kind: None,
            llm_provider: model.provider.clone(),
            tool_registry: Some(tools),
            skill_registry: None,
            bindings: SessionRuntimeBindings {
                compact: Some(model.settings.compact.clone()),
                ..Default::default()
            },
            compression_pipeline: None,
            trace: serde_json::json!({"storage_backend": "noop"}),
            hooker: no_hooks(),
            operation_backend: None,
            backend_workspace_root: self.cwd.clone(),
            e2b_bootstrap: None,
            bootstrap_binding: None,
            e2b_finalized: false,
        })
    }
}

pub struct ControlledSession {
    pub credentials: SessionCredentials,
    entry: SessionOpenRequest,
    resolver: Arc<ControlledResolver>,
    service: Arc<CoreBackedSessionService>,
    store: Arc<InMemorySessionStore>,
    usage: Arc<Mutex<TurnUsage>>,
    builtin_tools: Option<BuiltinToolSource>,
    limits: ControlledLimits,
}

pub struct ControlledTurnBoundary {
    loop_state: Option<LoopStateSnapshot>,
    plan: Vec<CheckpointTodoItem>,
    responses: Option<ResponsesContinuation>,
}

impl ControlledSession {
    pub fn normalize_workspace_root(cwd: &Path) -> Result<PathBuf, OperationError> {
        ClientBackend::normalize_workspace_root(cwd)
    }

    pub async fn open<'a>(
        session_id: String,
        cwd: PathBuf,
        profile: impl Into<ControlledModel<'a>>,
        limits: ControlledLimits,
        role: ControlledRole,
        initial: PortableContext,
    ) -> anyhow::Result<Self> {
        let cwd = Self::normalize_workspace_root(&cwd)?;
        let root = BackendPath::from_raw(cwd.to_str().expect("normalized UTF-8 path"));
        let backend = Arc::new(TextOnlyBackend {
            session_id: session_id.clone(),
            root,
        });
        Self::open_bound(
            session_id,
            cwd,
            profile,
            limits,
            backend,
            Arc::new(EmptyToolRegistry::new()),
            role,
            initial,
        )
        .await
    }

    pub async fn open_delegated(
        session_id: String,
        cwd: PathBuf,
        profile: ControlledModel<'_>,
        limits: ControlledLimits,
        delegation: DelegationConfig,
        capabilities: ClientOperationCapabilities,
        client: Arc<dyn ControlledToolClient>,
        mcp: &ControlledMcpSet,
        role: ControlledRole,
        initial: PortableContext,
    ) -> anyhow::Result<Self> {
        let backend = Arc::new(
            ClientBackend::new(session_id.clone(), &cwd, capabilities, client.clone())?
                .with_operation_timeout(delegation.operation_timeout()),
        );
        let cwd = PathBuf::from(backend.paths().workspace_root().native());
        let builtins = BuiltinToolSource::new(Default::default())
            .with_client_timeouts(delegation.bash_timeout_ms, delegation.grep_timeout_ms);
        let mut session = Self::open_bound(
            session_id,
            cwd,
            profile,
            limits,
            backend,
            registry(
                &builtins,
                capabilities,
                client,
                mcp,
                matches!(delegation.permission, Permission::Ask),
            )?,
            role,
            initial,
        )
        .await?;
        session.builtin_tools = Some(builtins);
        Ok(session)
    }

    async fn open_bound<'a>(
        session_id: String,
        cwd: PathBuf,
        profile: impl Into<ControlledModel<'a>>,
        limits: ControlledLimits,
        backend: Arc<dyn OperationBackend>,
        tools: Arc<dyn ToolRegistry>,
        role: ControlledRole,
        initial: PortableContext,
    ) -> anyhow::Result<Self> {
        let backend_manager = Arc::new(BackendManager::new_controlled());
        Self::bind_backend(&backend_manager, &session_id, backend).await?;
        Self::open_with_backend_manager(
            session_id,
            cwd,
            profile,
            limits,
            backend_manager,
            Arc::new(InMemorySessionStore::default()),
            tools,
            role,
            initial,
        )
        .await
    }

    async fn bind_backend(
        backend_manager: &BackendManager,
        session_id: &str,
        backend: Arc<dyn OperationBackend>,
    ) -> Result<(), BackendError> {
        let now = agent_types::current_time_ms();
        let instance = BackendInstance {
            backend_id: BackendId(session_id.to_owned()),
            provider: BackendProviderKind("acp".to_string()),
            instance_id: BackendInstanceId(session_id.to_owned()),
            session_id: session_id.to_owned(),
            state: BackendLifecycleState::Active,
            workspace_root: backend.paths().workspace_root().clone(),
            endpoint: None,
            snapshot: None,
            capabilities: Default::default(),
            resources: Default::default(),
            metadata: serde_json::Value::Null,
            created_at_ms: now,
            updated_at_ms: now,
        };
        backend_manager.bind_controlled(instance, backend).await
    }

    async fn open_with_backend_manager<'a>(
        session_id: String,
        cwd: PathBuf,
        profile: impl Into<ControlledModel<'a>>,
        limits: ControlledLimits,
        backend_manager: Arc<BackendManager>,
        store: Arc<InMemorySessionStore>,
        tools: Arc<dyn ToolRegistry>,
        role: ControlledRole,
        initial: PortableContext,
    ) -> anyhow::Result<Self> {
        let result = Self::assemble(
            session_id.clone(),
            cwd,
            profile.into(),
            limits,
            backend_manager.clone(),
            store.clone(),
            tools,
            role,
            initial,
        )
        .await;
        if result.is_err() {
            store.delete(&session_id).await;
            let _ = backend_manager.release_session(&session_id).await;
        }
        result
    }

    async fn assemble(
        session_id: String,
        cwd: PathBuf,
        profile: ControlledModel<'_>,
        limits: ControlledLimits,
        backend_manager: Arc<BackendManager>,
        store: Arc<InMemorySessionStore>,
        tools: Arc<dyn ToolRegistry>,
        role: ControlledRole,
        initial: PortableContext,
    ) -> anyhow::Result<Self> {
        initial.validate()?;
        role.validate()?;
        let usage = Arc::new(Mutex::new(TurnUsage::default()));
        let credentials = profile.2.clone();
        let model = profile.resolve(usage.clone(), limits).await?;
        model.restore_responses(initial.responses)?;
        let resolver = Arc::new(ControlledResolver {
            model: RwLock::new(model),
            cwd: cwd.clone(),
            tools: restrict(tools, role.tools.as_ref()),
            turn_tools: Mutex::new(None),
            role,
        });
        let entry = SessionOpenRequest {
            session_id: session_id.clone(),
            conversation_id: session_id.clone(),
            sender_id: "acp".to_string(),
            entry: GatewayEntryContext::default(),
            channel: None,
            channel_instance_id: None,
            llm: None,
            workspace: Some(cwd.clone()),
            skills: None,
            client_id: Some("stdio".to_string()),
            client_pid: None,
            client_hostname: None,
        };
        let plan = decode_plan(initial.plan)?;
        let mut loop_state = RuntimeState::new(session_id.clone()).to_snapshot();
        loop_state.messages = Arc::new(initial.messages.into_iter().map(Into::into).collect());

        let hooks = no_hooks();
        let chain_depth = hooks.max_prompt_chain_depth;
        let hookers = HookerRegistryBuilderImpl::new()
            .with_config(hooks)
            .build()?;
        let service = Arc::new(CoreBackedSessionService::new(
            store.clone(),
            resolver.clone(),
            Arc::from(hookers),
            backend_manager,
            chain_depth,
            None,
        ));
        service
            .open_controlled_session(entry.clone(), Some(loop_state))
            .await?;
        if !plan.is_empty() {
            restore_checkpoint_todos(&session_id, plan);
        }
        Ok(Self {
            credentials,
            entry,
            resolver,
            service,
            store,
            usage,
            builtin_tools: None,
            limits,
        })
    }

    pub async fn boundary(&self) -> anyhow::Result<ControlledTurnBoundary> {
        let record = self
            .store
            .load(&self.entry.session_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("controlled session unavailable"))?;
        Ok(ControlledTurnBoundary {
            loop_state: record.loop_state,
            plan: checkpoint_todos(&self.entry.session_id),
            responses: self
                .resolver
                .model
                .read()
                .await
                .responses
                .as_ref()
                .and_then(ResponsesState::snapshot),
        })
    }

    pub async fn rollback(&self, boundary: ControlledTurnBoundary) -> anyhow::Result<()> {
        if let Some(tools) = &self.builtin_tools {
            tools.invalidate_file_reads().await;
        }
        self.service
            .restore_controlled_turn(&self.entry.session_id, boundary.loop_state)
            .await?;
        self.resolver
            .model
            .read()
            .await
            .restore_responses(boundary.responses)?;
        restore_checkpoint_todos(&self.entry.session_id, boundary.plan);
        Ok(())
    }

    pub async fn portable_context(&self) -> anyhow::Result<PortableContext> {
        let boundary = self.boundary().await?;
        let messages = boundary
            .loop_state
            .map(|state| Arc::unwrap_or_clone(state.messages))
            .unwrap_or_default();
        let responses = self
            .resolver
            .model
            .read()
            .await
            .responses
            .as_ref()
            .and_then(|state| {
                state.prune(&messages);
                state.snapshot()
            });
        let mut context = PortableContext {
            messages: messages
                .into_iter()
                .map(TryInto::try_into)
                .collect::<anyhow::Result<_>>()?,
            plan: encode_plan(boundary.plan)?,
            responses,
        };
        let secrets = &self.credentials;
        let mut changed = false;
        for message in &mut context.messages {
            if let Some(reasoning) = &mut message.reasoning_content {
                changed |= secrets.redact(reasoning);
            }
            for block in &mut message.blocks {
                match block {
                    PortableBlock::Text { text } => {
                        changed |= secrets.redact(text);
                    }
                    PortableBlock::ToolUse {
                        call_id,
                        tool_name,
                        input,
                    } => {
                        changed |= secrets.redact(call_id);
                        changed |= secrets.redact(tool_name);
                        changed |= secrets.redact_input(input)?;
                    }
                    PortableBlock::ToolResult {
                        call_id,
                        tool_name,
                        output,
                        ..
                    } => {
                        changed |= secrets.redact(call_id);
                        changed |= secrets.redact(tool_name);
                        changed |= secrets.redact(output);
                    }
                }
            }
        }
        changed |= secrets.redact_plan(&mut context.plan);
        // Signed reasoning must stay with the original, unmodified context.
        if changed {
            context.responses = None;
        } else if let Some(snapshot) = &context.responses {
            if secrets.contains(&serde_json::to_value(snapshot)?) || context.validate().is_err() {
                context.responses = None;
            }
        }
        context.validate()?;
        Ok(context)
    }

    pub fn tool_names(&self) -> Vec<String> {
        let mut names = self
            .resolver
            .tools
            .filter_for(&AgentId("main".into()))
            .visible_tools()
            .into_iter()
            .map(|spec| spec.name().0.clone())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    pub fn turn_tool_names(
        &self,
        requested: Option<&[String]>,
        interaction: bool,
    ) -> anyhow::Result<Vec<String>> {
        let mut tools = self.tool_names();
        if let Some(requested) = requested {
            anyhow::ensure!(
                requested.iter().all(|name| tools.contains(name)),
                "requested tool is outside the session allowlist"
            );
            tools.retain(|name| requested.contains(name));
        }
        if !interaction {
            tools.retain(|name| name != "ask_user_question");
        }
        Ok(tools)
    }

    pub fn max_turns(&self) -> Option<u32> {
        self.resolver.role.max_turns
    }

    pub async fn select_model(&self, mut profile: ControlledModel<'_>) -> anyhow::Result<()> {
        profile.2 = self.credentials.clone();
        let model = profile.resolve(self.usage.clone(), self.limits).await?;
        let boundary = self.boundary().await?;
        if let (Some(state), Some(snapshot)) = (&model.responses, boundary.responses) {
            state.restore_compatible(snapshot)?;
            if let Some(loop_state) = boundary.loop_state.as_ref() {
                state.prune(&loop_state.messages);
            }
        }
        *self.resolver.model.write().await = model;
        Ok(())
    }

    pub async fn prompt(
        &self,
        text: String,
        tools: Vec<String>,
        reasoning: ReasoningEffort,
        events: Arc<dyn LoopEventSink>,
        cancel: CancellationToken,
    ) -> (
        Result<TurnOutcome, super::SessionServiceError>,
        ControlledTurnUsage,
    ) {
        *self.usage.lock().unwrap_or_else(|error| error.into_inner()) = TurnUsage::default();
        let mut request = self.entry.clone().into_turn_request(text);
        request.reasoning_effort = Some(reasoning);
        let result = {
            let _turn_tools = self.resolver.restrict_turn_tools(tools);
            self.service
                .run_turn_with_interaction(
                    request,
                    Some(events),
                    None,
                    None,
                    Some(cancel.clone()),
                    None,
                )
                .await
                .map(|turn| turn.outcome)
        };
        if result
            .as_ref()
            .is_ok_and(|outcome| !matches!(outcome, TurnOutcome::Cancelled))
        {
            let responses = self.resolver.model.read().await.responses.clone();
            if let Some(responses) = responses {
                if let Some(state) = self
                    .store
                    .load(&self.entry.session_id)
                    .await
                    .and_then(|record| record.loop_state)
                {
                    responses.prune(&state.messages);
                }
            }
        }
        let usage = self.usage.lock().unwrap_or_else(|error| error.into_inner());
        let usage = usage.report(result.is_err() || matches!(result, Ok(TurnOutcome::Cancelled)));
        (result, usage)
    }

    pub async fn close(&self) -> Result<(), super::SessionServiceError> {
        self.service
            .force_close_session(&self.entry.session_id)
            .await?;
        restore_checkpoint_todos(&self.entry.session_id, Vec::new());
        Ok(())
    }
}

// Only model placeholders may occur in prose. Header and bearer values always match.
fn credential_matches<'a>(
    text: &'a str,
    key: &'a str,
    strict: bool,
) -> impl Iterator<Item = usize> + 'a {
    let whole = !strict && text.trim() == key;
    text.match_indices(key).filter_map(move |(pos, _)| {
        let prefix = text[..pos].trim_end_matches([' ', '\t', '"', '\'']);
        let tail = &text[pos + key.len()..];
        let assigned = prefix.ends_with(['=', ':']) || prefix.ends_with("Bearer");
        (strict || whole || (assigned && !tail.starts_with(char::is_alphanumeric))).then_some(pos)
    })
}

fn value_contains_credential(value: &Value, credentials: &HashMap<String, bool>) -> bool {
    let contains = |text: &str| {
        credentials
            .iter()
            .any(|(key, strict)| credential_matches(text, key, *strict).next().is_some())
    };
    match value {
        serde_json::Value::String(text) => contains(text),
        serde_json::Value::Array(values) => values
            .iter()
            .any(|value| value_contains_credential(value, credentials)),
        serde_json::Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| contains(key) || value_contains_credential(value, credentials)),
        serde_json::Value::Number(_) | serde_json::Value::Bool(_) | serde_json::Value::Null => {
            contains(&value.to_string())
        }
    }
}

struct TextOnlyBackend {
    session_id: String,
    root: BackendPath,
}

fn text_only() -> OperationError {
    OperationError::Unsupported {
        message: "workspace operations are disabled in text sessions".to_string(),
    }
}

#[async_trait]
impl OperationBackend for TextOnlyBackend {
    fn backend_id(&self) -> &str {
        &self.session_id
    }

    fn capabilities(&self) -> OperationBackendCapabilities {
        OperationBackendCapabilities {
            supports_atomic_write: false,
            supports_grep: false,
            supports_export_file: false,
            supports_lsp: false,
        }
    }

    fn paths(&self) -> &dyn OperationPathResolver {
        self
    }
    fn files(&self) -> &dyn OperationFileSystem {
        self
    }
    fn search(&self) -> &dyn OperationSearch {
        self
    }
    fn exec(&self) -> &dyn OperationExec {
        self
    }
    fn export(&self) -> &dyn OperationExport {
        self
    }

    async fn shutdown(&self) -> Result<(), OperationError> {
        Ok(())
    }
}

#[async_trait]
impl OperationPathResolver for TextOnlyBackend {
    fn workspace_root(&self) -> &BackendPath {
        &self.root
    }
    fn home_dir(&self) -> Option<&BackendPath> {
        None
    }
    async fn resolve_path(&self, _: ResolvePathRequest) -> Result<BackendPath, OperationError> {
        Err(text_only())
    }
}

#[async_trait]
impl OperationFileSystem for TextOnlyBackend {
    async fn stat(&self, _: &BackendPath) -> Result<PathStat, OperationError> {
        Err(text_only())
    }
    async fn read_bytes(&self, _: ReadBytesRequest) -> Result<Vec<u8>, OperationError> {
        Err(text_only())
    }
    async fn write_bytes(&self, _: WriteBytesRequest) -> Result<WriteBytesOutcome, OperationError> {
        Err(text_only())
    }
    async fn create_dir_all(&self, _: &BackendPath) -> Result<(), OperationError> {
        Err(text_only())
    }
    async fn temp_path(&self, _: TempPathRequest) -> Result<BackendPath, OperationError> {
        Err(text_only())
    }
}

#[async_trait]
impl OperationSearch for TextOnlyBackend {
    async fn glob(&self, _: GlobRequest) -> Result<GlobResult, OperationError> {
        Err(text_only())
    }
    async fn grep(&self, _: GrepRequest) -> Result<GrepResult, OperationError> {
        Err(text_only())
    }
}

#[async_trait]
impl OperationExec for TextOnlyBackend {
    async fn exec(&self, _: ExecRequest) -> Result<ExecResult, OperationError> {
        Err(text_only())
    }
}

#[async_trait]
impl OperationExport for TextOnlyBackend {
    async fn export_file(
        &self,
        _: ExportFileRequest,
    ) -> Result<SharedExportedFileHandle, OperationError> {
        Err(text_only())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/shared/gateway/controlled_session_test.rs"]
mod tests;
