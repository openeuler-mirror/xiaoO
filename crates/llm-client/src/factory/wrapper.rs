use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::{observe_failure, ModelFailure};
use crate::provider_registry::ProtocolFamily;
use agent_contracts::runtime::RuntimeView;
use agent_contracts::trace::{TraceOutcome, TraceSpanHandle, TraceSpanKind};
use agent_contracts::{LlmProvider, ProviderCapabilities};
use agent_types::hook::HookPointId;
use agent_types::hook::{HookInvokeInput, HookInvokeMetadata, HookInvokePrimary};
use agent_types::llm::ReasoningEffort;
use agent_types::llm::{
    ErrorLlmHookInput, ErrorLlmHookResult, LlmError, LlmRequest, LlmResponse, PostLlmHookInput,
    PostLlmHookResult, PreLlmHookInput, PreLlmHookResult, StreamChunk,
};
use async_trait::async_trait;
use hook::{resolve_hook_point_category, HookPointCategory};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::trace::{
    begin_trace_span, effective_request_trace_fields, end_trace_span, error_trace_fields,
    llm_error_kind, merge_trace_fields, redact_trace_fields, response_trace_fields,
    stream_trace_fields, trace_outcome_for_error, update_trace_span, StreamTraceStats,
};

type FailureObserver = Arc<dyn Fn(Option<ModelFailure>) + Send + Sync>;

#[derive(Clone)]
pub struct LlmProviderWrapper {
    inner: Arc<dyn LlmProvider>,
    /// Present only when hooks are enabled.
    agent_id: Option<String>,
    default_runtime_view: Option<Arc<dyn RuntimeView>>,
    trace_redactor: Option<Arc<crate::error::ErrorRedactor>>,
    protocol: Option<ProtocolFamily>,
    output_limit: Option<usize>,
    turn_max_tokens: Option<usize>,
    completion_cancel: Option<CancellationToken>,
    responses: Option<crate::providers::responses::ResponsesState>,
    request_policy: Option<RequestPolicy>,
    use_default_request_transport: bool,
    failure_observer: Option<FailureObserver>,
}

#[derive(Clone, Copy)]
pub struct RequestPolicy {
    pub max_tokens: Option<usize>,
    /// Overrides the limit of off-path (compaction) calls; `None` keeps the caller's.
    pub background_max_tokens: Option<usize>,
    pub attempt_timeout: Option<Duration>,
    pub overall_timeout: Option<Duration>,
    pub retry_count: u32,
}

/// Off-path streaming budget (context compaction): two attempts, each bounded by
/// `attempt_timeout`, with no overall budget.
#[derive(Clone, Copy, Debug)]
pub struct BackgroundStreamBudget {
    attempt_timeout: Duration,
}

impl BackgroundStreamBudget {
    pub fn from_secs(attempt_timeout_secs: u64) -> Result<Self, LlmError> {
        if !Self::is_valid_secs(attempt_timeout_secs) {
            return Err(LlmError::ConfigError(format!(
                "off-path stream attempt timeout must be in 1..={}s",
                Self::max_attempt_timeout().as_secs()
            )));
        }
        Ok(Self {
            attempt_timeout: Duration::from_secs(attempt_timeout_secs),
        })
    }

    pub fn is_valid_secs(attempt_timeout_secs: u64) -> bool {
        attempt_timeout_secs > 0 && attempt_timeout_secs <= Self::max_attempt_timeout().as_secs()
    }

    pub const fn default_attempt_timeout() -> Duration {
        crate::request_policy::OFF_PATH_STREAM_ATTEMPT_TIMEOUT
    }

    pub const fn max_attempt_timeout() -> Duration {
        crate::request_policy::OFF_PATH_STREAM_ATTEMPT_TIMEOUT_MAX
    }
}

impl Default for BackgroundStreamBudget {
    fn default() -> Self {
        Self {
            attempt_timeout: Self::default_attempt_timeout(),
        }
    }
}

impl LlmProviderWrapper {
    /// Constructs a wrapper around the given provider.  When `agent_id` and
    /// `runtime_view` are both `Some`, hooks fire on every `complete` /
    /// `complete_stream` call.  Pass `None` for either to disable hooks.
    pub fn new(
        inner: Arc<dyn LlmProvider>,
        agent_id: Option<String>,
        runtime_view: Option<Arc<dyn RuntimeView>>,
    ) -> Self {
        Self {
            inner,
            agent_id,
            default_runtime_view: runtime_view,
            trace_redactor: None,
            protocol: None,
            output_limit: None,
            turn_max_tokens: None,
            completion_cancel: None,
            responses: None,
            request_policy: None,
            use_default_request_transport: false,
            failure_observer: None,
        }
    }

    pub(super) fn with_trace_redactor(
        mut self,
        redactor: Option<Arc<crate::error::ErrorRedactor>>,
    ) -> Self {
        self.trace_redactor = redactor;
        self
    }

    pub(super) fn with_protocol(mut self, protocol: ProtocolFamily) -> Self {
        self.protocol = Some(protocol);
        self
    }

    pub(super) fn with_responses_state(
        mut self,
        state: Option<crate::providers::responses::ResponsesState>,
    ) -> Self {
        self.responses = state;
        self
    }

    pub fn responses_state(&self) -> Option<crate::providers::responses::ResponsesState> {
        self.responses.clone()
    }

    /// Rebind a configured provider to another agent, keeping its trace redaction.
    pub fn for_agent(&self, agent_id: String) -> Self {
        Self {
            inner: self.inner(),
            agent_id: Some(agent_id),
            default_runtime_view: None,
            trace_redactor: self.trace_redactor.clone(),
            protocol: self.protocol,
            output_limit: self.output_limit,
            turn_max_tokens: self.turn_max_tokens,
            completion_cancel: self.completion_cancel.clone(),
            responses: self.responses.clone(),
            request_policy: self.request_policy,
            use_default_request_transport: self.use_default_request_transport,
            failure_observer: self.failure_observer.clone(),
        }
    }

    /// Bind completions and off-path streams, including their retry waits, to a
    /// caller-owned turn.
    pub fn with_completion_cancel(&self, cancel: CancellationToken) -> Self {
        Self {
            completion_cancel: Some(cancel),
            ..self.clone()
        }
    }

    pub fn with_request_policy(mut self, policy: RequestPolicy) -> Self {
        self.request_policy = Some(policy);
        self.use_default_request_transport = false;
        self
    }

    /// Set the generation budget for runtime turns without changing transport
    /// or overriding separate requests such as summaries and side questions.
    pub fn with_turn_max_tokens(&self, max_tokens: u32) -> Self {
        Self {
            turn_max_tokens: Some(max_tokens as usize),
            ..self.clone()
        }
    }

    /// Keep output limits and use the standard model transport deadlines and retries.
    pub fn with_default_request_transport(mut self, policy: RequestPolicy) -> Self {
        self.request_policy = Some(policy);
        self.use_default_request_transport = true;
        self
    }

    pub fn with_failure_observer(mut self, observer: FailureObserver) -> Self {
        self.failure_observer = Some(observer);
        self
    }

    async fn observe<T>(
        &self,
        call: impl std::future::Future<Output = Result<T, LlmError>>,
    ) -> Result<T, LlmError> {
        match &self.failure_observer {
            Some(observer) => observe_failure(call, observer.as_ref()).await,
            None => call.await,
        }
    }

    pub fn request_policy(&self) -> Option<RequestPolicy> {
        self.request_policy
    }

    fn transport_policy(&self) -> Option<RequestPolicy> {
        self.request_policy
            .filter(|_| !self.use_default_request_transport)
    }

    pub fn repair_retries(&self) -> u32 {
        self.transport_policy()
            .map_or(1, |policy| policy.retry_count)
    }

    /// Apply a per-completion ceiling after request hooks and before transport retries.
    pub fn with_max_output_tokens(
        mut self,
        limit: u32,
        effort: ReasoningEffort,
    ) -> Result<Self, LlmError> {
        let limit = limit as usize;
        self.validate_output_limit(limit, effort)?;
        self.output_limit = Some(limit);
        Ok(self)
    }

    pub fn validate_output_limit(
        &self,
        limit: usize,
        effort: ReasoningEffort,
    ) -> Result<(), LlmError> {
        if limit == 0 {
            return Err(LlmError::ConfigError(
                "max output tokens must be positive".into(),
            ));
        }
        if matches!(self.protocol, None | Some(ProtocolFamily::Ollama)) {
            return Err(LlmError::ConfigError(
                "--max-tokens is unsupported by this provider adapter".into(),
            ));
        }
        if self.protocol == Some(ProtocolFamily::Anthropic) {
            let (required, _, _) = crate::providers::anthropic::anthropic_reasoning_config(
                &self.capabilities().model_name,
                effort,
                limit,
            );
            if required > limit {
                return Err(LlmError::ConfigError(format!(
                    "Anthropic reasoning effort requires at least {required} output tokens, got {limit}"
                )));
            }
        }
        Ok(())
    }

    /// Returns the provider this wrapper delegates to. In the factory path
    /// that is the admission-gated provider (not the bare HTTP provider), so
    /// re-wrapping the result keeps the process-wide rate/concurrency gate —
    /// see [`crate::rate_limit`].
    pub fn inner(&self) -> Arc<dyn LlmProvider> {
        self.inner.clone()
    }

    /// Replace the inner provider while retaining this wrapper's configuration.
    pub fn with_inner(mut self, inner: Arc<dyn LlmProvider>) -> Self {
        self.inner = inner;
        self
    }

    fn redact_trace_fields(&self, mut fields: serde_json::Value) -> serde_json::Value {
        if let Some(redactor) = self.trace_redactor.as_deref() {
            redact_trace_fields(redactor, &mut fields);
        }
        fields
    }

    fn build_llm_hook_point(&self, stage: &str) -> Option<HookPointId> {
        self.agent_id
            .as_deref()
            .map(|id| HookPointId(format!("{}.Llm.complete.{}", id, stage)))
    }

    /// Whether any enabled pre-hook is registered for `*.Llm.complete.pre`.
    /// Used to skip the per-call `LlmRequest` clone when no pre-hooks exist.
    fn has_enabled_pre_hooks(&self, runtime_view: Option<&dyn RuntimeView>) -> bool {
        let Some(rv) = runtime_view else {
            return false;
        };
        let Some(hook_point) = self.build_llm_hook_point("pre") else {
            return false;
        };
        let registry = rv.hookers();
        let hookers = registry.list_for_hook_point(&hook_point);
        hookers.iter().any(|h| registry.is_enabled(h.id()))
    }

    /// Shared pre-hook + trace-update phase for `complete_scoped` and
    /// `complete_stream_scoped`. Returns `(pre_hook_count, pre_hook_error)`.
    /// No-op when `effective_request` is `None`.
    async fn run_pre_hook_phase(
        &self,
        runtime_view: &dyn RuntimeView,
        effective_request: &mut Option<LlmRequest>,
        trace_span: Option<&TraceSpanHandle>,
        is_stream: bool,
    ) -> (usize, Option<String>) {
        let mut pre_hook_count = 0;
        let mut pre_hook_error = None;
        if let Some(ref mut req) = effective_request {
            match self.run_pre_hook_sequence(Some(runtime_view), req).await {
                Ok(results) => {
                    pre_hook_count = results.len();
                }
                Err(e) => {
                    pre_hook_error = Some(e.to_string());
                    if is_stream {
                        tracing::warn!("llm pre-hook phase failed (stream): {}", e);
                    } else {
                        tracing::warn!("llm pre-hook phase failed: {}", e);
                    }
                }
            }

            update_trace_span(
                Some(runtime_view),
                trace_span,
                merge_trace_fields(
                    json!({
                        "phase": "pre_hooks_done",
                        "pre_hook_count": pre_hook_count,
                        "pre_hook_error": pre_hook_error,
                    }),
                    self.redact_trace_fields(effective_request_trace_fields(req)),
                ),
            )
            .await;
        }
        (pre_hook_count, pre_hook_error)
    }

    async fn run_pre_hook_sequence(
        &self,
        runtime_view: Option<&dyn RuntimeView>,
        request: &mut LlmRequest,
    ) -> Result<Vec<PreLlmHookResult>, LlmError> {
        let runtime_view = match runtime_view {
            Some(rv) => rv,
            None => return Ok(Vec::new()),
        };

        let hook_point = match self.build_llm_hook_point("pre") {
            Some(hp) => hp,
            None => return Ok(Vec::new()),
        };

        let category =
            resolve_hook_point_category(&hook_point).map_err(|e| LlmError::RequestFailed {
                message: format!(
                    "failed to resolve pre-hook category (hook_point='{}'): {}",
                    hook_point.0, e
                ),
            })?;

        if category != HookPointCategory::LlmPre {
            return Err(LlmError::RequestFailed {
                message: format!(
                    "pre-hook sequence expected LlmPre category but got {:?} for hook point {}",
                    category, hook_point.0
                ),
            });
        }

        let registry = runtime_view.hookers();
        let mut hookers = registry.list_for_hook_point(&hook_point);
        hookers.retain(|h| registry.is_enabled(h.id()));
        hookers.sort_by(|a, b| a.id().0.cmp(&b.id().0));

        if hookers.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = Vec::new();

        for hooker in hookers {
            let hook_span = runtime_view
                .trace_recorder()
                .begin_span(
                    TraceSpanKind::Hook,
                    Cow::Borrowed("llm_pre_hook"),
                    json!({
                        "hook_kind": "llm_pre",
                        "hooker_id": hooker.id().to_string(),
                        "hook_point": hook_point.0,
                    }),
                )
                .await;

            let input = HookInvokeInput::LlmPre {
                input: PreLlmHookInput {
                    request: request.clone(),
                },
                metadata: hook_invoke_metadata(&hook_span),
            };

            let output = match hooker.invoke(input, runtime_view).await {
                Ok(o) => o,
                Err(e) => {
                    tracing::warn!(
                        "llm pre-hook invoke failed for hooker '{}' (hook_point='{}'): {}",
                        hooker.id(),
                        hook_point.0,
                        e
                    );
                    runtime_view
                        .trace_recorder()
                        .end_span(
                            hook_span,
                            TraceOutcome::Error,
                            json!({"error": e.to_string()}),
                        )
                        .await;
                    continue;
                }
            };

            let pre_result = match output.primary {
                HookInvokePrimary::LlmPre(r) => r,
                other => {
                    tracing::warn!(
                        "llm pre-hooker '{}' returned unexpected output {:?} for hook_point '{}'",
                        hooker.id(),
                        other,
                        hook_point.0
                    );
                    runtime_view
                        .trace_recorder()
                        .end_span(
                            hook_span,
                            TraceOutcome::Error,
                            json!({"error": "unexpected output variant"}),
                        )
                        .await;
                    continue;
                }
            };

            match pre_result {
                PreLlmHookResult::Allow => {
                    results.push(PreLlmHookResult::Allow);
                    runtime_view
                        .trace_recorder()
                        .end_span(hook_span, TraceOutcome::Ok, json!({"result": "allow"}))
                        .await;
                }
                PreLlmHookResult::Transform {
                    ref modified_request,
                } => {
                    *request = modified_request.clone();
                    runtime_view
                        .trace_recorder()
                        .end_span(hook_span, TraceOutcome::Ok, json!({"result": "transform"}))
                        .await;
                    results.push(pre_result);
                }
            }
        }

        Ok(results)
    }

    async fn run_post_hook_sequence(
        &self,
        runtime_view: Option<&dyn RuntimeView>,
        request: &LlmRequest,
        response: &mut LlmResponse,
    ) -> Result<Vec<PostLlmHookResult>, LlmError> {
        let runtime_view = match runtime_view {
            Some(rv) => rv,
            None => return Ok(Vec::new()),
        };

        let hook_point = match self.build_llm_hook_point("post") {
            Some(hp) => hp,
            None => return Ok(Vec::new()),
        };

        let category =
            resolve_hook_point_category(&hook_point).map_err(|e| LlmError::RequestFailed {
                message: format!(
                    "failed to resolve post-hook category (hook_point='{}'): {}",
                    hook_point.0, e
                ),
            })?;

        if category != HookPointCategory::LlmPost {
            return Err(LlmError::RequestFailed {
                message: format!(
                    "post-hook sequence expected LlmPost category but got {:?} for hook point {}",
                    category, hook_point.0
                ),
            });
        }

        let registry = runtime_view.hookers();
        let mut hookers = registry.list_for_hook_point(&hook_point);
        hookers.retain(|h| registry.is_enabled(h.id()));
        hookers.sort_by(|a, b| a.id().0.cmp(&b.id().0));

        if hookers.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = Vec::new();

        for hooker in hookers {
            let hook_span = runtime_view
                .trace_recorder()
                .begin_span(
                    TraceSpanKind::Hook,
                    Cow::Borrowed("llm_post_hook"),
                    json!({
                        "hook_kind": "llm_post",
                        "hooker_id": hooker.id().to_string(),
                        "hook_point": hook_point.0,
                    }),
                )
                .await;

            let input = HookInvokeInput::LlmPost {
                input: PostLlmHookInput {
                    request: request.clone(),
                    response: response.clone(),
                },
                metadata: hook_invoke_metadata(&hook_span),
            };

            let output = match hooker.invoke(input, runtime_view).await.map_err(|e| {
                LlmError::RequestFailed {
                    message: format!(
                        "llm post-hook invoke failed for hooker '{}' (hook_point='{}'): {}",
                        hooker.id(),
                        hook_point.0,
                        e
                    ),
                }
            }) {
                Ok(o) => o,
                Err(e) => {
                    runtime_view
                        .trace_recorder()
                        .end_span(
                            hook_span,
                            TraceOutcome::Error,
                            json!({"error": e.to_string()}),
                        )
                        .await;
                    return Err(e);
                }
            };

            let post_result = match output.primary {
                HookInvokePrimary::LlmPost(r) => r,
                other => {
                    let err = LlmError::RequestFailed {
                        message: format!(
                            "llm post-hooker '{}' returned unexpected output {:?} for hook_point '{}'",
                            hooker.id(),
                            other,
                            hook_point.0
                        ),
                    };
                    runtime_view
                        .trace_recorder()
                        .end_span(
                            hook_span,
                            TraceOutcome::Error,
                            json!({"error": err.to_string()}),
                        )
                        .await;
                    return Err(err);
                }
            };

            match post_result {
                PostLlmHookResult::Accept => {
                    results.push(PostLlmHookResult::Accept);
                    runtime_view
                        .trace_recorder()
                        .end_span(hook_span, TraceOutcome::Ok, json!({"result": "accept"}))
                        .await;
                }
                PostLlmHookResult::Transform {
                    ref modified_response,
                } => {
                    *response = modified_response.clone();
                    runtime_view
                        .trace_recorder()
                        .end_span(hook_span, TraceOutcome::Ok, json!({"result": "transform"}))
                        .await;
                    results.push(post_result);
                }
            }
        }

        Ok(results)
    }

    async fn run_error_hook_sequence(
        &self,
        runtime_view: Option<&dyn RuntimeView>,
        request: &LlmRequest,
        error: &LlmError,
    ) -> Result<Vec<ErrorLlmHookResult>, LlmError> {
        let runtime_view = match runtime_view {
            Some(rv) => rv,
            None => return Ok(Vec::new()),
        };

        let hook_point = match self.build_llm_hook_point("error") {
            Some(hp) => hp,
            None => return Ok(Vec::new()),
        };

        let category =
            resolve_hook_point_category(&hook_point).map_err(|e| LlmError::RequestFailed {
                message: format!(
                    "failed to resolve error-hook category (hook_point='{}'): {}",
                    hook_point.0, e
                ),
            })?;

        if category != HookPointCategory::LlmError {
            return Err(LlmError::RequestFailed {
                message: format!(
                    "error-hook sequence expected LlmError category but got {:?} for hook point {}",
                    category, hook_point.0
                ),
            });
        }

        let registry = runtime_view.hookers();
        let mut hookers = registry.list_for_hook_point(&hook_point);
        hookers.retain(|h| registry.is_enabled(h.id()));
        hookers.sort_by(|a, b| a.id().0.cmp(&b.id().0));

        if hookers.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = Vec::new();

        for hooker in hookers {
            let hook_span = runtime_view
                .trace_recorder()
                .begin_span(
                    TraceSpanKind::Hook,
                    Cow::Borrowed("llm_error_hook"),
                    json!({
                        "hook_kind": "llm_error",
                        "hooker_id": hooker.id().to_string(),
                        "hook_point": hook_point.0,
                        "error": error.to_string(),
                    }),
                )
                .await;

            let input = HookInvokeInput::LlmError {
                input: ErrorLlmHookInput {
                    request: request.clone(),
                    error: error.clone(),
                },
                metadata: hook_invoke_metadata(&hook_span),
            };

            let output = match hooker.invoke(input, runtime_view).await.map_err(|e| {
                LlmError::RequestFailed {
                    message: format!(
                        "llm error-hook invoke failed for hooker '{}' (hook_point='{}'): {}",
                        hooker.id(),
                        hook_point.0,
                        e
                    ),
                }
            }) {
                Ok(o) => o,
                Err(e) => {
                    runtime_view
                        .trace_recorder()
                        .end_span(
                            hook_span,
                            TraceOutcome::Error,
                            json!({"error": e.to_string()}),
                        )
                        .await;
                    return Err(e);
                }
            };

            let error_result = match output.primary {
                HookInvokePrimary::LlmError(r) => r,
                other => {
                    let err = LlmError::RequestFailed {
                        message: format!(
                            "llm error-hooker '{}' returned unexpected output {:?} for hook_point '{}'",
                            hooker.id(),
                            other,
                            hook_point.0
                        ),
                    };
                    runtime_view
                        .trace_recorder()
                        .end_span(
                            hook_span,
                            TraceOutcome::Error,
                            json!({"error": err.to_string()}),
                        )
                        .await;
                    return Err(err);
                }
            };

            let (trace_outcome, result_label) = match &error_result {
                ErrorLlmHookResult::Propagate => (TraceOutcome::Ok, "propagate"),
                ErrorLlmHookResult::Recover { .. } => (TraceOutcome::Ok, "recover"),
            };
            runtime_view
                .trace_recorder()
                .end_span(hook_span, trace_outcome, json!({"result": result_label}))
                .await;

            results.push(error_result);
        }

        Ok(results)
    }
}

fn hook_invoke_metadata(hook_span: &TraceSpanHandle) -> HookInvokeMetadata {
    HookInvokeMetadata {
        trace_id: Some(hook_span.trace_id().to_string()),
        span_id: Some(hook_span.span_id().to_string()),
        parent_span_id: hook_span.parent_span_id().map(ToString::to_string),
    }
}

impl LlmProviderWrapper {
    async fn complete_with_retry(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        match self.transport_policy() {
            Some(policy) => {
                crate::request_policy::run_with_budget(
                    |_| self.inner.complete(request),
                    crate::request_policy::RetryPolicy {
                        attempt_budget: policy.attempt_timeout,
                        overall_budget: policy.overall_timeout,
                        max_retries: policy.retry_count,
                        rate_limit_retries: policy.retry_count,
                        backoff_cap: None,
                        timeout_hint: crate::request_policy::TimeoutHint::None,
                    },
                    || true,
                )
                .await
            }
            None => crate::request_policy::run(|_| self.inner.complete(request)).await,
        }
    }

    async fn complete_stream_with_retry(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
        can_retry: &(dyn Fn() -> bool + Sync),
    ) -> Result<LlmResponse, LlmError> {
        let call = |attempt| {
            if attempt > 0 {
                on_chunk(reset_chunk());
            }
            self.inner.complete_stream(request, on_chunk)
        };
        match self.transport_policy() {
            Some(policy) => {
                crate::request_policy::run_stream_with_policy(
                    call,
                    can_retry,
                    crate::request_policy::StreamRetries {
                        transport: policy.retry_count,
                        rate_limited: policy.retry_count,
                    },
                    // The ACP policy owns the retry count, so the hint must not name the env knob.
                    crate::request_policy::TimeoutHint::Stream { env_retries: None },
                )
                .await
            }
            None if self.use_default_request_transport => {
                crate::request_policy::run_stream_with_retry_guard(call, can_retry).await
            }
            None => crate::request_policy::run_stream(call).await,
        }
    }

    async fn complete_stream_background_with_retry(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
        budget: BackgroundStreamBudget,
    ) -> Result<LlmResponse, LlmError> {
        let call = |attempt| {
            if attempt > 0 {
                on_chunk(reset_chunk());
            }
            self.inner
                .complete_stream_discarding_deltas(request, on_chunk)
        };
        crate::request_policy::run_stream_background(call, budget.attempt_timeout).await
    }

    pub async fn complete_scoped(
        &self,
        runtime_view: Option<&dyn RuntimeView>,
        request: &LlmRequest,
    ) -> Result<LlmResponse, LlmError> {
        self.run_scoped_lifecycle::<std::future::Pending<()>>(
            runtime_view,
            request,
            ScopedCall::Complete,
        )
        .await
    }

    pub async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        self.complete_scoped(None, request).await
    }

    /// Streaming completion for off-path work (context compaction): honors
    /// [`RequestPolicy::background_max_tokens`] and the turn token.
    pub async fn complete_stream_background(
        &self,
        request: &LlmRequest,
        budget: BackgroundStreamBudget,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        if !self.capabilities().supports_streaming {
            return Err(LlmError::ConfigError(format!(
                "off-path completion requires streaming, but provider {} does not support it",
                self.capabilities().model_name
            )));
        }
        self.run_scoped_lifecycle::<std::future::Pending<()>>(
            None,
            request,
            ScopedCall::BackgroundStream { on_chunk, budget },
        )
        .await
    }

    pub async fn complete_stream_scoped(
        &self,
        runtime_view: Option<&dyn RuntimeView>,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        self.complete_stream_scoped_with_cancel(
            runtime_view,
            request,
            on_chunk,
            std::future::pending(),
        )
        .await
    }

    /// Cancellation-aware variant of [`Self::complete_stream_scoped`]: races
    /// the in-flight stream (including its retries) against `cancel` so a
    /// caller-side cancellation (Esc) lands in milliseconds instead of after
    /// the model finishes the whole response. When `cancel` wins, the losing
    /// stream future is dropped — aborting the underlying HTTP stream — and
    /// `LlmError::Cancelled` is returned after the LLM-call trace span is
    /// closed with `TraceOutcome::Cancelled`. This is why the race lives
    /// here rather than in the caller: dropping an outer future mid-flight
    /// would skip the `end_trace_span` calls below and leave the span
    /// dangling in every traced runtime. Error hooks do not run for a user
    /// cancellation — there is nothing to recover from.
    pub async fn complete_stream_scoped_with_cancel<Fut>(
        &self,
        runtime_view: Option<&dyn RuntimeView>,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
        cancel: Fut,
    ) -> Result<LlmResponse, LlmError>
    where
        Fut: std::future::Future<Output = ()>,
    {
        complete_stream_scoped_with_retry_guard(
            self,
            runtime_view,
            request,
            on_chunk,
            cancel,
            &|| true,
        )
        .await
    }

    /// Shared hook + trace lifecycle for the scoped `complete*` entry
    /// points: lazy request clone, pre-hook phase, provider call, post /
    /// error hook phases, and span bookkeeping. `call` picks the provider
    /// request style (plain vs. streamed-with-cancellation); everything
    /// else is identical between the two paths.
    async fn run_scoped_lifecycle<Fut>(
        &self,
        runtime_view: Option<&dyn RuntimeView>,
        request: &LlmRequest,
        call: ScopedCall<'_, Fut>,
    ) -> Result<LlmResponse, LlmError>
    where
        Fut: std::future::Future<Output = ()>,
    {
        let is_stream = matches!(
            call,
            ScopedCall::StreamWithCancel { .. } | ScopedCall::BackgroundStream { .. }
        );
        let runtime_view = runtime_view.or(self.default_runtime_view.as_deref());
        // Lazy clone: only copy the request when pre-hooks are configured
        // (they may mutate it). Otherwise pass the original by reference,
        // avoiding an O(message-history) clone per LLM call.
        let has_pre_hooks = self.has_enabled_pre_hooks(runtime_view);
        let mut effective_request: Option<LlmRequest> = if has_pre_hooks {
            Some(request.clone())
        } else {
            None
        };
        let max_tokens = match &call {
            ScopedCall::BackgroundStream { .. } => {
                self.request_policy.and_then(|p| p.background_max_tokens)
            }
            _ if runtime_view.is_some() => self.turn_max_tokens,
            _ => None,
        };
        if let Some(limit) = max_tokens.filter(|limit| Some(*limit) != request.max_tokens) {
            effective_request
                .get_or_insert_with(|| request.clone())
                .max_tokens = Some(limit);
        }
        let effective_request_ref: &LlmRequest = effective_request.as_ref().unwrap_or(request);
        let mut trace_span = begin_trace_span(
            runtime_view,
            &self.capabilities().model_name,
            effective_request_ref,
            is_stream,
            self.trace_redactor.as_deref(),
        )
        .await;
        let mut pre_hook_count = 0;
        let mut post_hook_count = 0;
        let mut error_hook_count = 0;
        let mut pre_hook_error = None;
        let mut post_hook_error = None;
        let mut error_hook_error = None;
        let stream_stats = is_stream.then(|| Mutex::new(StreamTraceStats::default()));

        if has_pre_hooks {
            if let Some(rv) = runtime_view {
                let (count, error) = self
                    .run_pre_hook_phase(rv, &mut effective_request, trace_span.as_ref(), is_stream)
                    .await;
                pre_hook_count = count;
                pre_hook_error = error;
            }
        }

        let output_validation = self.output_limit.map_or(Ok(()), |limit| {
            let current = effective_request.as_ref().unwrap_or(request);
            let capped = current.max_tokens.unwrap_or(limit).min(limit);
            self.validate_output_limit(capped, current.reasoning_effort)?;
            if current.max_tokens != Some(capped) {
                effective_request
                    .get_or_insert_with(|| request.clone())
                    .max_tokens = Some(capped);
            }
            Ok(())
        });

        // Re-borrow the (possibly pre-hook-transformed) request; falls back
        // to the original `request` when no pre-hooks ran.
        let effective_request_ref: &LlmRequest = effective_request.as_ref().unwrap_or(request);

        // Always record the (possibly pre-hook-transformed) request payload so
        // the web UI can render prompts/history even when no pre-hooks ran.
        if !has_pre_hooks {
            update_trace_span(
                runtime_view,
                trace_span.as_ref(),
                merge_trace_fields(
                    json!({
                        "phase": "pre_hooks_done",
                        "pre_hook_count": pre_hook_count,
                        "pre_hook_error": pre_hook_error,
                    }),
                    self.redact_trace_fields(effective_request_trace_fields(effective_request_ref)),
                ),
            )
            .await;
        }

        let outcome = match (output_validation, call) {
            (Err(error), _) => ScopedCallOutcome::Response(Err(error)),
            (Ok(()), ScopedCall::Complete) => {
                let completion = self.observe(self.complete_with_retry(effective_request_ref));
                match self.completion_cancel.as_ref() {
                    Some(cancel) => tokio::select! {
                        biased;
                        _ = cancel.cancelled() => ScopedCallOutcome::Cancelled,
                        result = completion => ScopedCallOutcome::Response(result),
                    },
                    None => ScopedCallOutcome::Response(completion.await),
                }
            }
            (
                Ok(()),
                ScopedCall::StreamWithCancel {
                    on_chunk,
                    cancel,
                    can_retry,
                },
            ) => {
                let chunk_sink = traced_on_chunk(stream_stats.as_ref(), on_chunk);
                // biased: poll the stream first, so a response that completed at the
                // same instant cancellation fired is still delivered in full instead
                // of being discarded for a synthesized partial.
                tokio::select! {
                    biased;
                    result = self.observe(self.complete_stream_with_retry(effective_request_ref, &chunk_sink, can_retry)) => stream_outcome(result),
                    _ = cancel => ScopedCallOutcome::Cancelled,
                }
            }
            (Ok(()), ScopedCall::BackgroundStream { on_chunk, budget }) => {
                let chunk_sink = traced_on_chunk(stream_stats.as_ref(), on_chunk);
                let stream = self.observe(self.complete_stream_background_with_retry(
                    effective_request_ref,
                    &chunk_sink,
                    budget,
                ));
                match self.completion_cancel.as_ref() {
                    Some(cancel) => tokio::select! {
                        biased;
                        result = stream => stream_outcome(result),
                        _ = cancel.cancelled() => ScopedCallOutcome::Cancelled,
                    },
                    None => stream_outcome(stream.await),
                }
            }
        };

        match outcome {
            ScopedCallOutcome::Response(Ok(mut response)) => {
                update_trace_span(
                    runtime_view,
                    trace_span.as_ref(),
                    json!({
                        "phase": "provider_completed",
                    }),
                )
                .await;

                if runtime_view.is_some() {
                    match self
                        .run_post_hook_sequence(runtime_view, effective_request_ref, &mut response)
                        .await
                    {
                        Ok(results) => {
                            post_hook_count = results.len();
                        }
                        Err(e) => {
                            post_hook_error = Some(e.to_string());
                            tracing::warn!(
                                "llm post-hook phase failed{}: {}",
                                hook_phase_label(is_stream),
                                e
                            );
                        }
                    }
                }

                end_trace_span(
                    runtime_view,
                    &mut trace_span,
                    self.trace_redactor.as_deref(),
                    agent_contracts::TraceOutcome::Ok,
                    finish_trace_fields(
                        json!({
                            "phase": "finished",
                            "pre_hook_count": pre_hook_count,
                            "post_hook_count": post_hook_count,
                            "error_hook_count": error_hook_count,
                            "pre_hook_error": pre_hook_error,
                            "post_hook_error": post_hook_error,
                            "error_hook_error": error_hook_error,
                            "recovered": false,
                        }),
                        response_trace_fields(&response),
                        stream_stats.as_ref(),
                    ),
                )
                .await;
                Ok(response)
            }
            ScopedCallOutcome::Cancelled => {
                // User cancellation: close the span with the cancelled
                // outcome and the stream stats accumulated so far. Error
                // hooks are deliberately skipped — a cancelled call has
                // nothing to recover, and a `Recover` result would
                // fabricate a response for a stream the caller believes
                // it aborted.
                end_trace_span(
                    runtime_view,
                    &mut trace_span,
                    self.trace_redactor.as_deref(),
                    TraceOutcome::Cancelled,
                    merge_trace_fields(
                        json!({
                            "phase": "cancelled",
                            "pre_hook_count": pre_hook_count,
                            "post_hook_count": 0,
                            "error_hook_count": 0,
                            "pre_hook_error": pre_hook_error,
                            "recovered": false,
                            "error_kind": "cancelled",
                            "error_message": if is_stream { "llm stream cancelled mid-flight" } else { "llm completion cancelled mid-flight" },
                        }),
                        stream_stats
                            .as_ref()
                            .map(stream_trace_fields_of)
                            .unwrap_or_else(|| json!({})),
                    ),
                )
                .await;
                Err(LlmError::Cancelled)
            }
            ScopedCallOutcome::Response(Err(error)) => {
                // Exhaustion remains terminal even when a hook offers recovery.
                if runtime_view.is_some() && !matches!(error, LlmError::RetryExhausted { .. }) {
                    match self
                        .run_error_hook_sequence(runtime_view, effective_request_ref, &error)
                        .await
                    {
                        Ok(results) => {
                            error_hook_count = results.len();
                            for result in results {
                                if let ErrorLlmHookResult::Recover { response } = result {
                                    end_trace_span(
                                        runtime_view,
                                        &mut trace_span,
                                        self.trace_redactor.as_deref(),
                                        agent_contracts::TraceOutcome::Ok,
                                        finish_trace_fields(
                                            json!({
                                                "phase": "finished",
                                                "pre_hook_count": pre_hook_count,
                                                "post_hook_count": post_hook_count,
                                                "error_hook_count": error_hook_count,
                                                "pre_hook_error": pre_hook_error,
                                                "post_hook_error": post_hook_error,
                                                "error_hook_error": error_hook_error,
                                                "recovered": true,
                                                "original_error_kind": llm_error_kind(&error),
                                                "original_error_message": error.to_string(),
                                            }),
                                            response_trace_fields(&response),
                                            stream_stats.as_ref(),
                                        ),
                                    )
                                    .await;
                                    return Ok(response);
                                }
                            }
                        }
                        Err(e) => {
                            error_hook_error = Some(e.to_string());
                            tracing::warn!(
                                "llm error-hook phase failed{}: {}",
                                hook_phase_label(is_stream),
                                e
                            );
                        }
                    }
                }

                end_trace_span(
                    runtime_view,
                    &mut trace_span,
                    self.trace_redactor.as_deref(),
                    trace_outcome_for_error(&error),
                    finish_trace_fields(
                        json!({
                            "phase": "finished",
                            "pre_hook_count": pre_hook_count,
                            "post_hook_count": post_hook_count,
                            "error_hook_count": error_hook_count,
                            "pre_hook_error": pre_hook_error,
                            "post_hook_error": post_hook_error,
                            "error_hook_error": error_hook_error,
                            "recovered": false,
                        }),
                        self.redact_trace_fields(error_trace_fields(&error)),
                        stream_stats.as_ref(),
                    ),
                )
                .await;
                Err(error)
            }
        }
    }

    pub async fn complete_stream(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        self.complete_stream_scoped(None, request, on_chunk).await
    }

    pub fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }
}

/// For controlled streams, check whether the caller can replay an attempt
/// before issuing a reset and retrying the request.
pub async fn complete_stream_scoped_with_retry_guard<Fut>(
    provider: &LlmProviderWrapper,
    runtime_view: Option<&dyn RuntimeView>,
    request: &LlmRequest,
    on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    cancel: Fut,
    can_retry: &(dyn Fn() -> bool + Sync),
) -> Result<LlmResponse, LlmError>
where
    Fut: std::future::Future<Output = ()>,
{
    provider
        .run_scoped_lifecycle(
            runtime_view,
            request,
            ScopedCall::StreamWithCancel {
                on_chunk,
                cancel,
                can_retry,
            },
        )
        .await
}

/// How the provider call is executed inside
/// [`LlmProviderWrapper::run_scoped_lifecycle`].
enum ScopedCall<'a, Fut> {
    Complete,
    /// Streaming call via `complete_stream_with_retry`, raced against a
    /// caller-supplied cancellation future.
    StreamWithCancel {
        on_chunk: &'a (dyn Fn(StreamChunk) + Send + Sync),
        cancel: Fut,
        can_retry: &'a (dyn Fn() -> bool + Sync),
    },
    /// Off-path streaming call, raced against the turn cancellation token.
    BackgroundStream {
        on_chunk: &'a (dyn Fn(StreamChunk) + Send + Sync),
        budget: BackgroundStreamBudget,
    },
}

/// The chunk that tells a caller to discard what a failed attempt emitted.
fn reset_chunk() -> StreamChunk {
    StreamChunk {
        reset: true,
        delta_text: None,
        delta_reasoning: None,
        delta_tool_call: None,
    }
}

fn traced_on_chunk<'a>(
    stats: Option<&'a Mutex<StreamTraceStats>>,
    on_chunk: &'a (dyn Fn(StreamChunk) + Send + Sync),
) -> impl Fn(StreamChunk) + Send + Sync + 'a {
    move |chunk: StreamChunk| {
        if let Some(mut stats) = stats.and_then(|stats| stats.lock().ok()) {
            stats.chunk_count += 1;
            if let Some(text) = chunk.delta_text.as_ref() {
                stats.text_bytes += text.len();
            }
            if chunk.delta_tool_call.is_some() {
                stats.saw_tool_call_delta = true;
            }
        }
        on_chunk(chunk);
    }
}

/// A provider-side `Cancelled` skips error hooks like a user cancellation.
fn stream_outcome(result: Result<LlmResponse, LlmError>) -> ScopedCallOutcome {
    match result {
        Err(LlmError::Cancelled) => ScopedCallOutcome::Cancelled,
        other => ScopedCallOutcome::Response(other),
    }
}

/// Outcome of the provider call itself, distinguishing a user cancellation
/// (which skips error hooks and closes the span as cancelled) from a
/// provider response or error.
enum ScopedCallOutcome {
    Response(Result<LlmResponse, LlmError>),
    Cancelled,
}

/// `""` for plain calls, `" (stream)"` for streaming calls — the only
/// wording difference between the two scoped hook paths.
fn hook_phase_label(is_stream: bool) -> &'static str {
    if is_stream {
        " (stream)"
    } else {
        ""
    }
}

/// Compute the trace fields for the accumulated stream stats, recovering
/// from a poisoned lock (both branches expose the same data).
fn stream_trace_fields_of(stats: &Mutex<StreamTraceStats>) -> serde_json::Value {
    let stats = stats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    stream_trace_fields(&stats)
}

/// Merge the per-phase JSON payload and the per-outcome fields, then the
/// streaming stats when the call was a stream.
fn finish_trace_fields(
    base: serde_json::Value,
    payload: serde_json::Value,
    stream_stats: Option<&Mutex<StreamTraceStats>>,
) -> serde_json::Value {
    let merged = merge_trace_fields(base, payload);
    match stream_stats.map(stream_trace_fields_of) {
        Some(stream_fields) => merge_trace_fields(merged, stream_fields),
        None => merged,
    }
}

#[async_trait]
impl LlmProvider for LlmProviderWrapper {
    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        LlmProviderWrapper::complete(self, request).await
    }

    async fn complete_stream(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        LlmProviderWrapper::complete_stream(self, request, on_chunk).await
    }

    async fn complete_stream_discarding_deltas(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        // A nested wrapper must keep the off-path contract.
        LlmProviderWrapper::complete_stream_background(
            self,
            request,
            BackgroundStreamBudget::default(),
            on_chunk,
        )
        .await
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        LlmProviderWrapper::capabilities(self)
    }
}
