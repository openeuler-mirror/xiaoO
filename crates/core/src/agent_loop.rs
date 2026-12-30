use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use agent_contracts::context::budget::{
    RequestEstimate, TokenEstimator as _, UnifiedTokenEstimator,
};
use agent_contracts::context::prompt::input::PromptBuildInput;
use agent_contracts::events::LoopEventSink;
use agent_contracts::trace::{TraceOutcome, TraceSpanHandle, TraceSpanKind};
use agent_contracts::{
    CompressionError, Hooker, RequestTokenCaliber, RuntimeView, ESTIMATOR_VERSION,
};
use agent_llm::{AssistantMessageExt, ChatMessageExt, MessageRoleExt};
use agent_types::chat::{ChatSystemTransformInput, ChatSystemTransformResult, ModelRef};
use agent_types::compression::{ContextAnalysis, ContextSeverity, EstimateSource};
use agent_types::context::prompt::result::PromptBuildResult;
use agent_types::hook::{
    HookInvokeInput, HookInvokeMetadata, HookInvokeOutput, HookInvokePrimary, HookPointId,
};
use agent_types::outcome::{AgentError, AgentOutcome};
use agent_types::{
    AgentId, AssistantMessage, ChatMessage, ContentBlock, LlmError, LlmRequest, MessageRole,
    ReasoningEffort, ResponseFormat, StopReason, StreamChunk, Tool, ToolChoice, Usage,
};
use llm_client::factory::complete_stream_scoped_with_retry_guard;
use serde_json::{json, Value};

use crate::input::AgentLoopInput;
use crate::loop_state::{CutoffMarker, LoopState, OutputBudgetTruncation, TokenCalibration};
use crate::runtime::AgentRuntime;
use crate::skill_discovery::{
    compensate_pending_write_pivot, inject_user_signal_skill_hints, settle_initial_user_message_l2,
    InitialUserMessageL2, SkillDiscoveryView,
};
use crate::snapshot::RuntimeSnapshot;
use crate::suspend::LoopRunResult;

use crate::spawn_evict;

#[path = "tool_exec.rs"]
mod tool_exec;

pub use tool_exec::build_tool_result_message;

pub enum LoopDecision {
    Continue,
    ReturnComplete,
    ReturnMaxTurns,
    ReturnBudgetExhausted,
    ReturnCancelled,
    /// 回合产出不可接受（空回合重试耗尽 / ContentFilter）：以 `AgentError` 终止。
    ReturnFailed {
        error: AgentError,
        stop_reason: &'static str,
    },
}

struct PendingCompression {
    error: AgentError,
    messages: Vec<ChatMessage>,
    meta: agent_types::CompressionMeta,
    estimated_tokens: usize,
}

pub struct TurnState {
    pub turn_number: u32,
    estimated_input_tokens: usize,
    pending_compression: Option<PendingCompression>,
    pub build_messages_output: Option<PromptBuildResult>,
    /// Token split of `build_messages_output`, measured after the hooks.
    pub request_estimate: Option<RequestEstimate>,
    /// Already compacted this turn; a second pass would burn a summary call.
    compacted_this_turn: bool,
    pub assistant_message: Option<AssistantMessage>,
    pub decision: Option<LoopDecision>,
    pub turn_span: Option<TraceSpanHandle>,
    pub ttft_ms: u64,
    pub total_time_ms: u64,
    pub tpot_ms: f64,
    pub force_return_complete: bool,
    checkpoint_restored: bool,
    /// 本轮 LLM 响应的终止语义标签；`None` = 尚未收到响应。
    llm_stop_reason: Option<&'static str>,
    /// 本轮响应是否带有 usage 帧；false = 终流疑似被切断。
    llm_usage_reported: bool,
}

impl TurnState {
    pub fn new(turn_number: u32) -> Self {
        Self {
            turn_number,
            estimated_input_tokens: 0,
            pending_compression: None,
            build_messages_output: None,
            request_estimate: None,
            compacted_this_turn: false,
            assistant_message: None,
            decision: None,
            turn_span: None,
            ttft_ms: 0,
            total_time_ms: 0,
            tpot_ms: 0.0,
            force_return_complete: false,
            checkpoint_restored: false,
            llm_stop_reason: None,
            llm_usage_reported: false,
        }
    }
}

fn stop_reason_tag(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::ToolUse => "tool_use",
        StopReason::ContentFilter => "content_filter",
    }
}

pub struct LoopContext<'a> {
    pub snapshot: RuntimeSnapshot,
    pub state: &'a mut LoopState,
    pub input: AgentLoopInput,
    pub turn: TurnState,
    /// Borrowed reference to the per-run token estimator so push sites can
    /// populate `ChatMessage::estimated_tokens` before appending. Without
    /// this, every pre-check / compress call re-estimates unchanged messages.
    pub estimator: &'a UnifiedTokenEstimator,
    /// L2 skill 发现视图（本 run 一次构建，语义见 `SkillDiscoveryView`）
    pub skill_discovery: SkillDiscoveryView,
}

impl LoopContext<'_> {
    async fn flush_checkpoint(&mut self) {
        if let Some(driver) = self.input.checkpoint_driver.as_ref() {
            if driver.flush(self.state, &mut self.turn.turn_number).await {
                self.turn.checkpoint_restored = true;
                self.turn.assistant_message = None;
                self.turn.build_messages_output = None;
                self.turn.estimated_input_tokens = 0;
                self.turn.request_estimate = None;
                self.turn.compacted_this_turn = false;
            }
        }
    }
}

/// 初始用户消息的入史准备（新外部用户回合；恢复 suspended lane 用
/// `append_user_message=false`，不经此路径）：`/skill-name` 展开、
/// `command.execute.before` / `chat.message` hook、deny 早返回判定。
///
/// `Err(result)` = 命令被插件 deny，run 以该结果提前终止（调用方直接
/// 返回）。消息 push 与 token 估算缓存在本函数内完成；L2 结算素材经
/// 返回值交给调用方（消费时机见 `run_agent_loop`）。
async fn append_initial_user_message(
    state: &mut LoopState,
    estimator: &UnifiedTokenEstimator,
    input: &mut AgentLoopInput,
    skill_registry: &dyn agent_contracts::SkillRegistry,
) -> Result<InitialUserMessageL2, LoopRunResult> {
    // A new external user turn starts a new accounting period.
    state.token_usage = Default::default();
    state.last_token_usage = Default::default();
    state.last_token_usage_stale = false;
    state.calibration = None;
    state.pre_check_streak = 0;
    state.empty_response_nudged = false;

    // Detect `/skill-name [args]` prefix and expand skill prompt inline.
    // Expanded content is skill body, not user intent: it must not feed the
    // user-input discovery signal (Claude's skipSkillDiscovery gate). The
    // hint-ledger record is DEFERRED until the expanded body actually lands
    // in history: the command-deny early return, the command-rewrite path,
    // and a chat.message hook rewrite of the persisted text all drop the
    // body before it is persisted, and a ledgered-but-never-persisted skill
    // would silence future discovery hints for good.
    let mut expanded_from_skill = false;
    let mut expanded_skill_id: Option<String> = None;
    if let Some(expanded) = try_expand_skill_prefix(&input.user_message, skill_registry) {
        expanded_from_skill = true;
        expanded_skill_id = Some(expanded.skill_id);
        input.user_message = expanded.body;
    }
    // command.execute.before — fires before chat.message so the
    // command-layer body rewrite feeds into the message-layer hook.
    if let Some(cmd_ctx) = input.command_context.as_ref() {
        if let Some(runtime_view) = input.runtime_view.as_ref() {
            let (body, deny) = run_command_execute_before_hook(
                runtime_view,
                &state.session_id,
                input.agent_id.as_ref(),
                &cmd_ctx.command,
                &cmd_ctx.arguments,
                input.user_message.clone(),
            )
            .await;
            if let Some(reason) = deny {
                let deny_text =
                    format!("Command '{}' denied by plugin: {}", cmd_ctx.command, reason);
                let mut deny_msg = ChatMessage::text(MessageRole::Assistant, &deny_text, now_ms());
                estimator.update_message_cache(&mut deny_msg);
                state.messages.write().push(deny_msg);
                if let Some(ref sink) = input.event_sink {
                    let agent_id = agent_id_or_anonymous(input.agent_id.as_ref());
                    sink.on_assistant_message(agent_id, &deny_text);
                }
                let mut reply = deny_text;
                let mut turn_count = 0;
                let mut token_usage = agent_types::outcome::TokenUsage::default();
                if let Some(driver) = input.checkpoint_driver.as_ref() {
                    if driver.flush(state, &mut 1).await {
                        reply = restored_reply(state).unwrap_or_default();
                        turn_count = state.turn_count;
                        token_usage = state.token_usage.clone();
                    }
                }
                // skill 展开记账不发生：全文未入史（deny 早返回）
                return Err(LoopRunResult::Complete(AgentOutcome::Complete {
                    reply,
                    messages: state.messages.read().clone(),
                    turn_count,
                    token_usage,
                    estimated_input_tokens: 0,
                }));
            }
            if input.user_message != body {
                // 命令 hook 重写了消息体：skill 全文不再进入历史，
                // 记账资格取消（skip 门保留——展开谱系仍可能引用全文）
                expanded_skill_id = None;
            }
            input.user_message = body;
        }
    }
    let candidate = ChatMessage::text(MessageRole::User, &input.user_message, now_ms());
    // chat.message — fires before the user message is persisted.
    let mut final_message = apply_chat_message_hook(
        input.runtime_view.as_ref(),
        &state.session_id.to_string(),
        input.agent_id.as_ref(),
        candidate,
    )
    .await;
    // chat.message hook 重写检测：`input.user_message` 此刻仍持有待持久化
    // 的展开体（命令层重写已在上面剔除记账资格）。持久化文本一旦与其
    // 不一致——被替换（Transform）或转为非文本消息——skill 全文即未
    // 进入历史，记账资格取消（与命令层同一理由：不压制后续发现提示）。
    // skip 门保留：展开谱系消息仍不触发用户输入信号匹配
    if expanded_skill_id.is_some()
        && final_message.text_content() != Some(input.user_message.as_str())
    {
        expanded_skill_id = None;
    }
    // Sync transformed text back into loop input for event sinks/tracing.
    // Non-text transforms are persisted as-is via the message push below.
    if let Some(text) = final_message.text_content() {
        input.user_message = text.to_string();
    }
    estimator.update_message_cache(&mut final_message);
    state.messages.write().push(final_message);
    // 用户输入信号文本（终态、模型可见形态；chat hook 转成非文本消息时
    // 文本不回写，匹配的仍是用户原始输入——发现信号取用户意图为本源，
    // 不依赖模型可见形态）。信号不在此消费：注入统一延迟到 loop 首轮
    // checkpoint `process_pending` 之后（时序理由见 `run_agent_loop`）。
    let signal_text = (!expanded_from_skill).then(|| input.user_message.clone());

    Ok(InitialUserMessageL2 {
        expanded_skill_id,
        signal_text,
    })
}

pub async fn run_agent_loop(
    runtime: &AgentRuntime,
    state: &mut LoopState,
    mut input: AgentLoopInput,
) -> Result<LoopRunResult, AgentError> {
    let snapshot = runtime.snapshot();
    let estimator = UnifiedTokenEstimator::new();

    // L2 skill 发现视图：matcher 经 `Arc` 克隆自 registry（无重编译），
    // 门控失败时视图自行退化（匹配器零调用）
    let skill_discovery = SkillDiscoveryView::new(
        &snapshot.feature_flags,
        snapshot.skill_registry.skill_matcher(),
    );

    // 初始用户消息入史（`/skill-name` 展开、command/chat hook、deny 早
    // 返回均在 helper 内完成）。L2 结算素材（展开记账 + 用户输入信号）
    // 不在 push 时立即消费——消费时机与时序理由见 skill_discovery
    // 模块 doc。
    let mut initial_message_l2 = if input.append_user_message {
        match append_initial_user_message(state, &estimator, &mut input, &*snapshot.skill_registry)
            .await
        {
            Err(denied) => return Ok(denied),
            Ok(l2) => Some(l2),
        }
    } else {
        None
    };

    let mut ctx = LoopContext {
        snapshot,
        state,
        input,
        turn: TurnState::new(1),
        estimator: &estimator,
        skill_discovery,
    };

    // 两个一次性 L2 守卫：初始消息结算与 write pivot 补偿都只在本 run
    // 首轮执行一次
    let mut initial_l2_settled = false;
    let mut write_pivot_compensated = false;

    loop {
        if let Some(driver) = ctx.input.checkpoint_driver.as_ref() {
            driver
                .process_pending(
                    ctx.state,
                    &mut ctx.turn.turn_number,
                    ctx.input.append_user_message,
                )
                .await;
        }
        // 两处 L2 结算都必须在 checkpoint `process_pending` 之后（restore
        // 回插/回滚交互的时序理由见 skill_discovery 模块 doc）
        if !initial_l2_settled {
            initial_l2_settled = true;
            if let Some(l2) = initial_message_l2.take() {
                settle_initial_user_message_l2(&mut ctx, l2);
            }
        }
        if !write_pivot_compensated {
            write_pivot_compensated = true;
            compensate_pending_write_pivot(&mut ctx);
        }
        ctx.turn = TurnState::new(ctx.turn.turn_number);
        begin_turn_span(&mut ctx).await;

        if let Some(ref sink) = ctx.input.event_sink {
            let agent_id = agent_id_or_anonymous(ctx.input.agent_id.as_ref());
            sink.on_turn_start(agent_id, ctx.turn.turn_number);
        }
        drain_pending_user_messages(&mut ctx).await;
        if let Err(error) = compress(&mut ctx, CompressionTrigger::Automatic).await {
            end_turn_span(
                &mut ctx,
                TraceOutcome::Error,
                json!({"stop_reason": "compression_error"}),
            )
            .await;
            finalize_trace_for_ctx(
                &ctx,
                TraceOutcome::Error,
                Some(error.to_string()),
                "compression_error",
            )
            .await;
            ctx.flush_checkpoint().await;
            return Err(error);
        }
        if let Err(error) = build_messages(&mut ctx).await {
            end_turn_span(
                &mut ctx,
                TraceOutcome::Error,
                json!({"stop_reason": "prompt_build_error"}),
            )
            .await;
            finalize_trace_for_ctx(
                &ctx,
                TraceOutcome::Error,
                Some(error.to_string()),
                "prompt_build_error",
            )
            .await;
            ctx.flush_checkpoint().await;
            return Err(error);
        }
        if let Err(error) = pre_check_token_budget(&mut ctx).await {
            end_turn_span(
                &mut ctx,
                TraceOutcome::Error,
                json!({"stop_reason": "pre_check_error"}),
            )
            .await;
            finalize_trace_for_ctx(
                &ctx,
                TraceOutcome::Error,
                Some(error.to_string()),
                "pre_check_error",
            )
            .await;
            ctx.flush_checkpoint().await;
            return Err(error);
        }
        if let Err(error) = llm_call_with_recovery(&mut ctx).await {
            end_turn_span(
                &mut ctx,
                TraceOutcome::Error,
                json!({"stop_reason": "llm_call_error"}),
            )
            .await;
            finalize_trace_for_ctx(
                &ctx,
                TraceOutcome::Error,
                Some(error.to_string()),
                "llm_call_error",
            )
            .await;
            ctx.flush_checkpoint().await;
            return Err(error);
        }
        update_turn_span_after_llm(&mut ctx).await;
        let suspended_calls = match tool_exec::run(&mut ctx).await {
            Ok(suspended_calls) => suspended_calls,
            Err(error) => {
                end_turn_span(
                    &mut ctx,
                    TraceOutcome::Error,
                    json!({"stop_reason": "tool_exec_error"}),
                )
                .await;
                finalize_trace_for_ctx(
                    &ctx,
                    TraceOutcome::Error,
                    Some(error.to_string()),
                    "tool_exec_error",
                )
                .await;
                ctx.flush_checkpoint().await;
                return Err(error);
            }
        };
        if !suspended_calls.is_empty() {
            // Resume appends the outstanding results before the next boundary.
            // Do not save or restore history independently of suspended_calls.
            end_turn_span(
                &mut ctx,
                TraceOutcome::Ok,
                json!({"stop_reason": "suspended"}),
            )
            .await;
            emit_loop_end(&ctx, "suspended");
            finalize_trace_for_ctx(
                &ctx,
                TraceOutcome::Ok,
                Some("suspended".to_string()),
                "suspended",
            )
            .await;
            return Ok(LoopRunResult::Suspended(suspended_calls));
        }
        decide(&mut ctx);

        // Take by value: `ReturnFailed` carries an owned error.
        match ctx.turn.decision.take() {
            Some(LoopDecision::Continue) => {
                end_turn_span(
                    &mut ctx,
                    TraceOutcome::Ok,
                    json!({"stop_reason": "continue"}),
                )
                .await;
                ctx.state.turn_count += 1;
                ctx.turn = TurnState::new(ctx.turn.turn_number + 1);
            }
            Some(LoopDecision::ReturnComplete) => {
                ctx.state.turn_count += 1;
                break;
            }
            Some(LoopDecision::ReturnMaxTurns) => {
                ctx.state.turn_count += 1;
                let marker = ctx
                    .state
                    .with_messages(ChatMessage::newest_transcript_anchor)
                    .map(CutoffMarker::MaxTurns);
                record_cutoff_marker(&mut ctx, marker).await;
                let outcome = build_outcome_max_turns(&ctx);
                end_turn_span(
                    &mut ctx,
                    TraceOutcome::Error,
                    json!({"stop_reason": "max_turns"}),
                )
                .await;
                finalize_trace_for_ctx(
                    &ctx,
                    TraceOutcome::Error,
                    Some("max turns reached".to_string()),
                    "max_turns",
                )
                .await;
                emit_loop_end(&ctx, "max_turns");
                return Ok(LoopRunResult::Complete(outcome));
            }
            Some(LoopDecision::ReturnBudgetExhausted) => {
                ctx.state.turn_count += 1;
                let marker = budget_truncation_marker(&ctx).map(CutoffMarker::OutputBudget);
                record_cutoff_marker(&mut ctx, marker).await;
                let outcome = build_outcome_budget(&ctx);
                end_turn_span(
                    &mut ctx,
                    TraceOutcome::Error,
                    json!({"stop_reason": "budget_exhausted"}),
                )
                .await;
                finalize_trace_for_ctx(
                    &ctx,
                    TraceOutcome::Error,
                    Some("budget exhausted".to_string()),
                    "budget_exhausted",
                )
                .await;
                emit_loop_end(&ctx, "budget_exhausted");
                return Ok(LoopRunResult::Complete(outcome));
            }
            Some(LoopDecision::ReturnCancelled) => {
                ctx.flush_checkpoint().await;
                let outcome = build_outcome_cancelled(&ctx);
                end_turn_span(
                    &mut ctx,
                    TraceOutcome::Cancelled,
                    json!({"stop_reason": "cancelled"}),
                )
                .await;
                finalize_trace_for_ctx(
                    &ctx,
                    TraceOutcome::Cancelled,
                    Some("cancelled".to_string()),
                    "cancelled",
                )
                .await;
                emit_loop_end(&ctx, "cancelled");
                return Ok(LoopRunResult::Complete(outcome));
            }
            Some(LoopDecision::ReturnFailed { error, stop_reason }) => {
                end_turn_span(
                    &mut ctx,
                    TraceOutcome::Error,
                    json!({"stop_reason": stop_reason}),
                )
                .await;
                finalize_trace_for_ctx(
                    &ctx,
                    TraceOutcome::Error,
                    Some(error.to_string()),
                    stop_reason,
                )
                .await;
                emit_loop_end(&ctx, stop_reason);
                ctx.flush_checkpoint().await;
                return Err(error);
            }
            None => {
                let error = AgentError::LlmProvider("loop decision was not set".into());
                end_turn_span(
                    &mut ctx,
                    TraceOutcome::Error,
                    json!({"stop_reason": "missing_decision"}),
                )
                .await;
                finalize_trace_for_ctx(
                    &ctx,
                    TraceOutcome::Error,
                    Some(error.to_string()),
                    "missing_decision",
                )
                .await;
                ctx.flush_checkpoint().await;
                return Err(error);
            }
        }
    }
    ctx.flush_checkpoint().await;
    end_turn_span(
        &mut ctx,
        TraceOutcome::Ok,
        json!({"stop_reason": "complete"}),
    )
    .await;

    let reply = outcome_reply(&ctx).unwrap_or_default();

    emit_loop_end(&ctx, "complete");

    finalize_trace_for_ctx(&ctx, TraceOutcome::Ok, None, "complete").await;

    // Extract the messages snapshot and token estimate to locals before
    // constructing the return value so the `RwLockReadGuard` temporary is
    // dropped before `ctx` (and therefore `estimator`) goes out of scope.
    let messages = ctx.state.messages.read().clone();
    let turn_count = ctx.state.turn_count;
    let token_usage = ctx.state.token_usage.clone();
    let estimated_input_tokens = ctx.turn.estimated_input_tokens;

    Ok(LoopRunResult::Complete(AgentOutcome::Complete {
        reply,
        messages,
        turn_count,
        token_usage,
        estimated_input_tokens,
    }))
}

async fn drain_pending_user_messages(ctx: &mut LoopContext<'_>) {
    let Some(source) = ctx.input.pending_user_messages.clone() else {
        return;
    };

    for message in source.drain_pending_user_messages().await {
        if message.trim().is_empty() {
            continue;
        }
        let candidate = ChatMessage::text(MessageRole::User, &message, now_ms());
        let mut final_message = apply_chat_message_hook(
            ctx.input.runtime_view.as_ref(),
            &ctx.state.session_id,
            ctx.input.agent_id.as_ref(),
            candidate,
        )
        .await;
        ctx.estimator.update_message_cache(&mut final_message);
        // 用户输入信号（L2 发现）：drain 消息同样是用户意图的表达，
        // push 后触发匹配（注入不过 chat hook）
        let signal_text = final_message
            .text_content()
            .map(str::to_owned)
            .unwrap_or(message);
        ctx.state.messages.write().push(final_message);
        // 中途排入的新用户意图重新获得空回合 nudge 预算。
        ctx.state.empty_response_nudged = false;
        inject_user_signal_skill_hints(
            ctx.state,
            ctx.estimator,
            &ctx.skill_discovery,
            &signal_text,
        );
    }
}

async fn finalize_trace_for_ctx(
    ctx: &LoopContext<'_>,
    outcome: TraceOutcome,
    message: Option<String>,
    stop_reason: &'static str,
) {
    let Some(runtime_view) = ctx.input.runtime_view.as_ref() else {
        return;
    };

    runtime_view
        .trace_recorder()
        .finalize_trace(
            outcome,
            json!({
                "message": message,
                "stop_reason": stop_reason,
                "turn_count": ctx.state.turn_count,
                "total_tokens": ctx.state.token_usage.total_tokens,
            }),
        )
        .await;
}

async fn begin_turn_span(ctx: &mut LoopContext<'_>) {
    let Some(runtime_view) = ctx.input.runtime_view.clone() else {
        return;
    };
    let agent_id = chat_agent_segment(ctx.input.agent_id.as_ref());
    let span = runtime_view
        .trace_recorder()
        .begin_span(
            TraceSpanKind::Turn,
            std::borrow::Cow::Borrowed("turn"),
            json!({
                "turn_number": ctx.turn.turn_number,
                "agent_id": agent_id,
            }),
        )
        .await;
    ctx.turn.turn_span = Some(span);
}

async fn update_turn_span_after_llm(ctx: &mut LoopContext<'_>) {
    let Some(runtime_view) = ctx.input.runtime_view.clone() else {
        return;
    };
    let Some(span) = ctx.turn.turn_span.as_ref() else {
        return;
    };
    let (
        prompt_tokens,
        completion_tokens,
        reasoning_tokens,
        total_tokens,
        cached_tokens,
        has_tool_calls,
    ) = match ctx.turn.assistant_message.as_ref() {
        Some(msg) => (
            msg.usage.prompt_tokens,
            msg.usage.completion_tokens,
            msg.usage.reasoning_tokens,
            msg.usage.total_tokens,
            msg.usage.cached_tokens,
            msg.has_tool_calls(),
        ),
        None => (0, 0, 0, 0, 0, false),
    };
    runtime_view
        .trace_recorder()
        .update_span(
            span,
            json!({
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "reasoning_tokens": reasoning_tokens,
                "total_tokens": total_tokens,
                "cached_tokens": cached_tokens,
                "has_tool_calls": has_tool_calls,
            }),
        )
        .await;
}

async fn end_turn_span(
    ctx: &mut LoopContext<'_>,
    outcome: TraceOutcome,
    mut fields: serde_json::Value,
) {
    let Some(runtime_view) = ctx.input.runtime_view.clone() else {
        return;
    };
    let Some(span) = ctx.turn.turn_span.take() else {
        return;
    };
    // LLM 终止诊断；无响应即无 `llm_stop_reason`（如取消回合）。
    if let Some(stop_reason) = ctx.turn.llm_stop_reason {
        fields["llm_stop_reason"] = serde_json::json!(stop_reason);
    }
    fields["llm_usage_reported"] = serde_json::json!(ctx.turn.llm_usage_reported);
    runtime_view
        .trace_recorder()
        .end_span(span, outcome, fields)
        .await;
}

#[derive(Clone, Copy)]
enum CompressionTrigger {
    Automatic,
    ContextLimitRetry,
    PreCheckExceeded,
}

impl CompressionTrigger {
    fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::ContextLimitRetry => "context_limit_retry",
            Self::PreCheckExceeded => "pre_check_exceeded",
        }
    }

    fn is_forced(self) -> bool {
        matches!(self, Self::ContextLimitRetry | Self::PreCheckExceeded)
    }
}

/// Consecutive pre-check alarms a *real* compaction could not clear.
const PRE_CHECK_ESCALATION_STREAK: u32 = 2;

/// Anchors an estimate on real `prompt_tokens`; the anchor only ever scales up.
fn calibrated_estimate(
    calibration: Option<TokenCalibration>,
    estimate: RequestEstimate,
) -> (RequestEstimate, EstimateSource, f64) {
    match calibration {
        Some(anchor) if anchor.estimated_input_tokens > 0 && anchor.real_prompt_tokens > 0 => {
            let factor = anchor.factor();
            if factor > 1.0 {
                (estimate.scaled(factor), EstimateSource::Mixed, factor)
            } else {
                (estimate, EstimateSource::Real, factor)
            }
        }
        _ => (estimate, EstimateSource::Estimate, 1.0),
    }
}

/// Anchored request-level analysis; the caliber travels with the decision.
fn calibrated_analysis(
    ctx: &LoopContext<'_>,
    estimate: RequestEstimate,
) -> (ContextAnalysis, RequestTokenCaliber) {
    let (effective, source, factor) = calibrated_estimate(ctx.state.calibration, estimate);
    let mut analysis = ctx
        .snapshot
        .compression_pipeline
        .analyze_request(&effective, &*ctx.snapshot.token_budget_policy);
    analysis.estimate_source = source;
    analysis.calibration_factor = factor;
    let caliber = RequestTokenCaliber {
        estimate: effective,
        calibration_factor: factor,
        estimate_source: source,
    };
    (analysis, caliber)
}

/// A budget with no input space cannot be repaired by compression.
fn budget_is_unusable(
    analysis: &ContextAnalysis,
    context_window: usize,
    max_tokens: usize,
) -> bool {
    let unusable = analysis.input_budget == 0 || max_tokens >= context_window;
    if unusable {
        tracing::warn!(
            estimated_tokens = analysis.estimated_tokens,
            available_tokens = analysis.available_tokens,
            context_window,
            max_tokens,
            "Pre-check detected invalid configuration: no available input space. \
             System will attempt API call to trigger auto-detection of actual context window."
        );
    }
    unusable
}

/// Either caliber must exceed the input budget to justify a hard failure.
fn escalation_is_corroborated(
    ctx: &LoopContext<'_>,
    uncalibrated: RequestEstimate,
    analysis: &ContextAnalysis,
) -> bool {
    if uncalibrated.total_tokens() > analysis.input_budget {
        return true;
    }
    ctx.state
        .calibration
        .is_some_and(|anchor| anchor.real_prompt_tokens > analysis.input_budget)
}

/// Fixed part (system + tools) by descending fidelity: this turn's request, the
/// last built request, then a synthetic floor (first turn, checkpoint restore).
fn fixed_overhead_estimate(ctx: &LoopContext<'_>) -> RequestEstimate {
    if let Some(estimate) = ctx.turn.request_estimate {
        return RequestEstimate {
            history_tokens: 0,
            ..estimate
        };
    }

    if ctx.state.last_fixed_overhead_tokens > 0 {
        return RequestEstimate {
            system_tokens: ctx.state.last_fixed_overhead_tokens,
            ..RequestEstimate::default()
        };
    }

    let request = LlmRequest {
        messages: vec![ChatMessage::system(ctx.snapshot.system_prompt.to_string())],
        tools: ctx
            .input
            .visible_tools
            .iter()
            .map(|tool| Tool {
                name: tool.name().0.clone(),
                description: tool.description().to_string(),
                parameters: tool.input_schema().schema.clone(),
            })
            .collect(),
        tool_choice: ToolChoice::Auto,
        max_tokens: None,
        temperature: None,
        response_format: ResponseFormat::Text,
        reasoning_effort: ReasoningEffort::Default,
    };

    ctx.estimator.estimate_request(&request)
}

async fn pre_check_token_budget(ctx: &mut LoopContext<'_>) -> Result<(), AgentError> {
    let Some(estimate) = ctx.turn.request_estimate else {
        // Nothing was built for this turn (checkpoint restore mid-turn).
        return Ok(());
    };

    let pending = ctx.turn.pending_compression.take();
    let failure = ctx.state.with_messages(|messages| {
        pending.filter(|p| p.meta == ctx.state.compression_meta && p.messages == messages)
    });

    let (analysis, _) = calibrated_analysis(ctx, estimate);
    let context_window = ctx.snapshot.token_budget_config.total_budget;
    let max_tokens = ctx.snapshot.token_budget_config.reserved_for_output;

    if let Some(failed) = failure {
        if ctx.state.cancel.is_cancelled() {
            return Err(failed.error);
        }
        if budget_is_unusable(&analysis, context_window, max_tokens) {
            return Ok(());
        }
        let unsendable = analysis.severity == ContextSeverity::Blocking
            || analysis.estimated_tokens > analysis.input_budget;
        if !unsendable {
            tracing::warn!(
                error = %failed.error,
                estimated_tokens = failed.estimated_tokens,
                messages = failed.messages.len(),
                severity = ?analysis.severity,
                input_budget = analysis.input_budget,
                "automatic compression failed; continuing with unchanged history"
            );
            if ctx.snapshot.llm_provider.request_policy().is_some() {
                use std::io::Write;
                let event = json!({
                    "event": "context_compaction_deferred",
                    "messages": failed.messages.len(),
                    "estimated_tokens": failed.estimated_tokens,
                });
                let _ = writeln!(std::io::stderr().lock(), "{event}");
            }
            if !analysis.needs_compression() {
                ctx.state.pre_check_streak = 0;
            }
            return Ok(());
        }
        // The deferred failure kept a sendable request; the rebuilt one is not.
        // Fall through to a forced pass, which may compact without a summary.
        tracing::warn!(
            error = %failed.error,
            estimated_tokens = analysis.estimated_tokens,
            messages = failed.messages.len(),
            severity = ?analysis.severity,
            input_budget = analysis.input_budget,
            "deferred compression failure became unsendable; retrying as a forced pass"
        );
    }

    if !analysis.needs_compression() {
        ctx.state.pre_check_streak = 0;
        tracing::debug!(
            estimated_input_tokens = analysis.estimated_tokens,
            available_tokens = analysis.available_tokens,
            input_budget = analysis.input_budget,
            context_window,
            "Pre-check passed: input tokens within budget"
        );
        return Ok(());
    }

    if budget_is_unusable(&analysis, context_window, max_tokens) {
        return Ok(());
    }

    // Same-cause alarms are logged in full once per streak; repeats only count.
    if ctx.state.pre_check_streak == 0 {
        tracing::warn!(
            estimated_input_tokens = analysis.estimated_tokens,
            available_tokens = analysis.available_tokens,
            input_budget = analysis.input_budget,
            fixed_tokens = analysis.fixed_tokens,
            calibration_factor = analysis.calibration_factor,
            estimate_source = ?analysis.estimate_source,
            context_window,
            max_tokens,
            trigger = "pre_check_exceeded",
            "Pre-check failed: input tokens exceed available budget, forcing compression"
        );
    } else {
        tracing::debug!(
            estimated_input_tokens = analysis.estimated_tokens,
            streak = ctx.state.pre_check_streak,
            "Pre-check still exceeding budget"
        );
    }

    // Only a real compaction may escalate; the rebuilt request is re-measured below.
    let (compacted, compressed_here) = if ctx.turn.compacted_this_turn {
        (true, false)
    } else {
        // The oversized request will be rebuilt. Release it before summarization.
        ctx.turn.build_messages_output = None;
        let compacted = compress(ctx, CompressionTrigger::PreCheckExceeded).await?;
        build_messages(ctx).await?;
        (compacted, true)
    };

    let Some(rebuilt) = ctx.turn.request_estimate else {
        return Ok(());
    };
    let (after, _) = calibrated_analysis(ctx, rebuilt);

    if !after.needs_compression() {
        ctx.state.pre_check_streak = 0;
        tracing::info!(
            new_estimated_tokens = after.estimated_tokens,
            available_tokens = after.available_tokens,
            "Pre-check passed after compression"
        );
        return Ok(());
    }

    if budget_is_unusable(&after, context_window, max_tokens) {
        return Ok(());
    }

    if !compacted {
        // The streak stays untouched so a later compacting turn can still escalate.
        tracing::warn!(
            estimated_tokens = after.estimated_tokens,
            available_tokens = after.available_tokens,
            input_budget = after.input_budget,
            fixed_tokens = after.fixed_tokens,
            "Pre-check still exceeds budget and no history was compactable; \
             allowing the API call so the provider reports the real window"
        );
        return Ok(());
    }

    // Compaction cannot clear this alarm when the fixed part alone eats the
    // input budget, or when the pass that just ran did not shrink the request.
    let fixed_part_eats_input_budget = after.fixed_tokens >= after.input_budget;
    let no_gain = compressed_here && after.estimated_tokens >= analysis.estimated_tokens;
    if fixed_part_eats_input_budget || no_gain {
        tracing::warn!(
            estimated_tokens = after.estimated_tokens,
            fixed_tokens = after.fixed_tokens,
            input_budget = after.input_budget,
            history_tokens = after.history_tokens,
            compressed_here,
            "Pre-check still exceeds budget and compaction cannot clear it; \
             allowing the API call so the provider reports the real window"
        );
        return Ok(());
    }

    ctx.state.pre_check_streak = ctx.state.pre_check_streak.saturating_add(1);
    if ctx.state.pre_check_streak >= PRE_CHECK_ESCALATION_STREAK
        && escalation_is_corroborated(ctx, rebuilt, &after)
    {
        return Err(AgentError::Compression(format!(
            "pre-check exceeded after forced compression: {} input tokens, {} available \
             ({} consecutive alarms)",
            after.estimated_tokens, after.available_tokens, ctx.state.pre_check_streak
        )));
    }

    tracing::warn!(
        estimated_tokens = after.estimated_tokens,
        available_tokens = after.available_tokens,
        streak = ctx.state.pre_check_streak,
        calibration_factor = after.calibration_factor,
        "Pre-check still exceeds budget after forced compression; allowing one more attempt"
    );

    Ok(())
}

/// Compresses history; returns whether the pipeline actually rewrote it.
async fn compress(
    ctx: &mut LoopContext<'_>,
    trigger: CompressionTrigger,
) -> Result<bool, AgentError> {
    let agent_id_str = ctx
        .input
        .agent_id
        .as_ref()
        .map(|id| id.0.clone())
        .unwrap_or_default();

    let compression_span = if let Some(rv) = ctx.input.runtime_view.clone() {
        Some(
            rv.trace_recorder()
                .begin_span(
                    TraceSpanKind::Compression,
                    std::borrow::Cow::Borrowed("compression"),
                    json!({
                        "turn_number": ctx.turn.turn_number,
                        "agent_id": agent_id_str,
                        "message_count": ctx.state.messages.read().len(),
                        "trigger": trigger.as_str(),
                        "estimator_version": ESTIMATOR_VERSION,
                    }),
                )
                .await,
        )
    } else {
        None
    };

    // Analyze under the read guard; release before any subsequent `.await`.
    let (analysis, caliber, msg_count_before) = ctx.state.with_messages(|messages| {
        let raw = RequestEstimate {
            history_tokens: ctx.estimator.estimate_messages_tokens(messages),
            ..fixed_overhead_estimate(ctx)
        };
        let (analysis, caliber) = calibrated_analysis(ctx, raw);
        (analysis, caliber, messages.len())
    });

    tracing::debug!(
        estimated = analysis.estimated_tokens,
        history_tokens = analysis.history_tokens,
        fixed_tokens = analysis.fixed_tokens,
        available = analysis.available_tokens,
        ratio = format!("{:.1}%", analysis.usage_ratio * 100.0),
        severity = ?analysis.severity,
        estimate_source = ?analysis.estimate_source,
        calibration_factor = analysis.calibration_factor,
        msg_count = msg_count_before,
        "compression analysis"
    );

    if let (Some(rv), Some(span)) = (ctx.input.runtime_view.clone(), compression_span.as_ref()) {
        rv.trace_recorder()
            .update_span(
                span,
                json!({
                    "estimated_tokens": analysis.estimated_tokens,
                    "history_tokens": analysis.history_tokens,
                    "fixed_tokens": analysis.fixed_tokens,
                    "input_budget": analysis.input_budget,
                    "available_tokens": analysis.available_tokens,
                    "usage_ratio": analysis.usage_ratio,
                    "severity": format!("{:?}", analysis.severity),
                    "needs_compression": analysis.needs_compression(),
                    "estimate_source": format!("{:?}", analysis.estimate_source),
                    "calibration_factor": analysis.calibration_factor,
                    "forced": trigger.is_forced(),
                }),
            )
            .await;
    }

    if !trigger.is_forced() && !analysis.needs_compression() {
        if let (Some(rv), Some(span)) = (ctx.input.runtime_view.clone(), compression_span) {
            rv.trace_recorder()
                .end_span(span, TraceOutcome::Ok, json!({ "skipped": true }))
                .await;
        }
        return Ok(false);
    }

    // Clone messages before .await to avoid holding RwLockReadGuard across await point
    let messages = ctx.state.messages.read().clone();
    let view = ctx
        .snapshot
        .compression_pipeline
        .compress(
            &messages,
            &*ctx.snapshot.token_budget_policy,
            &ctx.state.compression_meta,
            trigger.is_forced(),
            Some(&caliber),
        )
        .await;

    match view {
        Ok(mut view) => {
            // Piggyback the prune on the compression event: it already
            // invalidates the provider prefix cache wholesale, whereas pruning
            // per turn would move the prune frontier and cap cache hits at it.
            // The summarizer saw the full outputs; only retained messages are
            // pruned, and only when model-facing content actually changed.
            let content_changed = model_message_content_changed(&messages, &view.messages);
            if content_changed {
                prune_stale_tool_output(&mut view.messages);
            }
            drop(messages);
            // Pipeline rewrites can retain stale per-message cache values.
            // Recompute after all rewrites, including tool-output pruning.
            for message in &mut view.messages {
                message.estimated_tokens = None;
                ctx.estimator.update_message_cache(message);
            }
            if content_changed {
                // The provider's `prompt_tokens` no longer describes this history.
                ctx.state.last_token_usage_stale = true;
                ctx.turn.compacted_this_turn = true;
            }
            // The anchor survives the rewrite: it is a caliber ratio, not a
            // property of one history.
            let after_estimate = RequestEstimate {
                history_tokens: ctx.estimator.estimate_messages_tokens(&view.messages),
                ..fixed_overhead_estimate(ctx)
            };
            let (after_analysis, _) = calibrated_analysis(ctx, after_estimate);
            view.estimated_tokens = after_analysis.estimated_tokens;

            tracing::info!(
                severity = ?analysis.severity,
                usage_ratio = format!("{:.1}%", analysis.usage_ratio * 100.0),
                estimated_tokens = analysis.estimated_tokens,
                messages_before = msg_count_before,
                messages_after = view.messages.len(),
                removed = view.removed_count,
                has_summary = view.summary.is_some(),
                trigger = trigger.as_str(),
                "context compression triggered"
            );

            if let (Some(rv), Some(span)) = (ctx.input.runtime_view.clone(), compression_span) {
                rv.trace_recorder()
                    .end_span(
                        span,
                        TraceOutcome::Ok,
                        json!({
                            "skipped": false,
                            "forced": trigger.is_forced(),
                            "messages_before": msg_count_before,
                            "messages_after": view.messages.len(),
                            "removed_count": view.removed_count,
                            "has_summary": view.summary.is_some(),
                            "estimated_tokens_after": view.estimated_tokens,
                            "estimate_source": format!("{:?}", analysis.estimate_source),
                            "calibration_factor": analysis.calibration_factor,
                        }),
                    )
                    .await;
            }

            // Keep one authoritative history, shared with the runtime view.
            *ctx.state.messages.write() = view.messages;
            ctx.state.compression_meta = view.updated_meta;
            // 压缩已 wholesale 重写历史，L2 提示消息已被吃掉——账本清空，
            // 仍相关的 skill 可再次发现（语义见 `skill_hint_sent` 字段注释）
            ctx.state.skill_hint_sent.clear();
            ctx.state.prune_cutoff_markers();

            Ok(content_changed)
        }
        Err(e) => {
            if let (Some(rv), Some(span)) = (ctx.input.runtime_view.clone(), compression_span) {
                rv.trace_recorder()
                    .end_span(span, TraceOutcome::Error, json!({ "error": e.to_string() }))
                    .await;
            }
            if matches!(e, CompressionError::ForcedCompactionInsufficient(_)) {
                // Only a provider-rejected retry fails here; the pre-check owns
                // the escalation and the unusable-budget escape.
                if matches!(trigger, CompressionTrigger::ContextLimitRetry) {
                    return Err(AgentError::Compression(e.to_string()));
                }
                tracing::warn!(
                    trigger = trigger.as_str(),
                    error = %e,
                    estimated_tokens = analysis.estimated_tokens,
                    "compression could not free any history; leaving the escalation to the pre-check"
                );
                return Ok(false);
            }
            let error = AgentError::Compression(e.to_string());
            if trigger.is_forced()
                || analysis.severity != ContextSeverity::AutoCompact
                || ctx.state.cancel.is_cancelled()
            {
                return Err(error);
            }
            // This turn's pre-check decides between unchanged history and
            // failure; the next turn retries.
            ctx.turn.pending_compression = Some(PendingCompression {
                error,
                messages,
                meta: ctx.state.compression_meta.clone(),
                estimated_tokens: analysis.estimated_tokens,
            });
            Ok(false)
        }
    }
}

// Only model-facing content changes invalidate the request prefix. Local IDs,
// timestamps and token accounting can change without rewriting model input.
fn model_message_content_changed(before: &[ChatMessage], after: &[ChatMessage]) -> bool {
    before.len() != after.len()
        || before.iter().zip(after).any(|(before, after)| {
            before.role != after.role
                || before.blocks != after.blocks
                || before.reasoning_content != after.reasoning_content
        })
}

fn prune_stale_tool_output(messages: &mut [ChatMessage]) {
    const KEEP_RECENT_TOOL_BYTES: usize = 40_000;
    const MIN_PRUNABLE_BYTES: usize = 1_000;
    const PRUNED_MARKER: &str =
        "[older tool output pruned to save context — re-run the tool or read the file if you still need it]";
    let mut kept = 0usize;
    let mut pruned = 0usize;
    for message in messages.iter_mut().rev() {
        for block in message.blocks.iter_mut() {
            if let ContentBlock::ToolResult { output, .. } = block {
                if output.as_str() == PRUNED_MARKER {
                    continue;
                }
                if kept < KEEP_RECENT_TOOL_BYTES {
                    kept += output.len();
                } else if output.len() > MIN_PRUNABLE_BYTES {
                    *output = PRUNED_MARKER.to_string();
                    message.estimated_tokens = None;
                    pruned += 1;
                }
            }
        }
    }
    if pruned > 0 {
        tracing::debug!(pruned, "pruned stale tool output beyond recent window");
    }
}

const COMPACTED_RESET_REMINDER: &str = "context was compacted this turn: the earlier history is now a summary. Any statement inside that summary about context usage, token budget or remaining turns describes a history that no longer exists — ignore it, and re-derive the pending work from files, tool state and the active plan.";

/// Per-turn dynamic context: the remaining horizon and the live `todo_write`
/// plan. Rendered by the prompt builder into an ephemeral `<system-reminder>`
/// message appended at the END of each request (see
/// `prompt::compose::compose_turn_context_reminder`) — never into the system
/// prompt, whose per-turn churn would break provider prefix caching for the
/// entire conversation history behind it.
fn live_context_snippets(
    ctx: &LoopContext<'_>,
) -> Vec<agent_types::context::prompt::MemorySnippet> {
    use agent_types::context::prompt::MemorySnippet;
    let mut snippets = Vec::new();

    if ctx.turn.compacted_this_turn {
        snippets.push(MemorySnippet {
            source: "compacted".to_string(),
            content: COMPACTED_RESET_REMINDER.to_string(),
            relevance_score: 1.0,
        });
    }

    let turn = ctx.turn.turn_number;
    let max_turns = ctx.snapshot.max_turns;
    let tokens_used = ctx.state.token_usage.total_tokens;
    let remaining = max_turns.saturating_sub(turn);
    if max_turns > 0 && remaining <= 5 {
        let mut horizon = format!("- turn: {turn}/{max_turns} ({remaining} remaining)");
        if !ctx.state.last_token_usage_stale {
            horizon.push_str(&format!("\n- tokens used so far: ~{tokens_used}"));
        }
        horizon.push_str(
            "\n- NEARING THE TURN LIMIT — stop investigating and converge now: apply your best fix, save the files, and finish this turn. A committed partial fix beats an unfinished exploration that gets cut off.",
        );
        snippets.push(MemorySnippet {
            source: "horizon".to_string(),
            content: horizon,
            relevance_score: 1.0,
        });
    }

    let window = ctx.snapshot.token_budget_config.total_budget;
    let context_input = ctx.state.last_token_usage.prompt_tokens;
    // A stale usage describes a history that no longer exists.
    if !ctx.state.last_token_usage_stale {
        if let Some(pct) = context_input.saturating_mul(100).checked_div(window) {
            if pct >= 25 {
                let mut line = format!(
                    "- context window: ~{pct}% used ({context_input}/{window} input tokens)"
                );
                if pct >= 75 {
                    line.push_str(
                        " — running full; before you finish, write your pending work and breakpoints to files (open todos, next steps) so nothing is lost when the earliest context is compacted away, then converge.",
                    );
                }
                snippets.push(MemorySnippet {
                    source: "budget".to_string(),
                    content: line,
                    relevance_score: 0.95,
                });
            }
        }
    }

    // Active plan: open `todo_write` items for this session, re-injected every
    // turn so plan state is load-bearing rather than write-only.
    if let Some(runtime_view) = ctx.input.runtime_view.as_ref() {
        for line in tool::open_todo_lines(runtime_view.as_ref()) {
            snippets.push(MemorySnippet {
                source: "plan".to_string(),
                content: line,
                relevance_score: 0.9,
            });
        }
    }

    snippets
}

async fn build_messages(ctx: &mut LoopContext<'_>) -> Result<(), AgentError> {
    let skill_summaries = ctx.snapshot.skill_registry.list_skills();

    let agent_id_str = ctx
        .input
        .agent_id
        .as_ref()
        .map(|id| id.0.clone())
        .unwrap_or_default();

    let prompt_build_span = if let Some(rv) = ctx.input.runtime_view.clone() {
        Some(
            rv.trace_recorder()
                .begin_span(
                    TraceSpanKind::PromptBuild,
                    std::borrow::Cow::Borrowed("prompt_build"),
                    json!({
                        "turn_number": ctx.turn.turn_number,
                        "agent_id": agent_id_str,
                    }),
                )
                .await,
        )
    } else {
        None
    };

    let is_final_turn =
        ctx.snapshot.max_turns > 0 && ctx.turn.turn_number >= ctx.snapshot.max_turns;
    let visible_tools = if is_final_turn {
        Vec::new()
    } else {
        ctx.input.visible_tools.clone()
    };

    // History is projected as-is: append-only between compressions so every
    // request shares a byte-identical prefix with the previous one (provider
    // prefix caching). Stale tool output is pruned only inside `compress`,
    // where the cache is being invalidated wholesale anyway.
    let projected_messages = ctx.state.messages.read().clone();

    let input = PromptBuildInput {
        system_prompt: ctx.snapshot.system_prompt.to_string(),
        messages: projected_messages,
        visible_tools,
        skill_summaries,
        memory_snippets: live_context_snippets(ctx),
        environment: agent_types::context::prompt::EnvironmentInfo {
            model: String::new(),
            cwd: String::new(),
            workspace_root: None,
            date: String::new(),
            agent_id: agent_id_str,
        },
        feature_flags: ctx.snapshot.feature_flags.clone(),
        turn_count: ctx.turn.turn_number,
        budget: ctx.snapshot.token_budget_config.clone(),
    };

    if let (Some(rv), Some(span)) = (ctx.input.runtime_view.clone(), prompt_build_span.as_ref()) {
        rv.trace_recorder()
            .update_span(
                span,
                json!({
                    "message_count": input.messages.len(),
                    "visible_tool_count": input.visible_tools.len(),
                    "skill_count": input.skill_summaries.len(),
                    "has_system_prompt": !input.system_prompt.is_empty(),
                }),
            )
            .await;
    }

    let result = ctx
        .snapshot
        .prompt_builder
        .build(input)
        .await
        .map_err(|e| AgentError::PromptBuild(e.to_string()));

    match result {
        Ok(mut result) => {
            result.request.reasoning_effort = ctx.input.reasoning_effort;

            // system.transform — fires on un-merged system parts.
            run_chat_system_transform_sequence(ctx, &mut result).await;

            // Re-price the merged system message after the hook chain, unless
            // the builder measured nothing at all.
            let mut request_estimate = result.request_estimate;
            if request_estimate.total_tokens() == 0 {
                request_estimate = ctx.estimator.estimate_request(&result.request);
            } else {
                request_estimate.system_tokens = ctx
                    .estimator
                    .estimate_system_tokens(&result.request.messages);
            }
            ctx.state.last_fixed_overhead_tokens = request_estimate.fixed_tokens();
            // Unanchored: `llm_call` pairs it with the provider's `prompt_tokens`.
            ctx.turn.request_estimate = Some(request_estimate);
            let (anchored, _, _) = calibrated_estimate(ctx.state.calibration, request_estimate);
            result.estimated_input_tokens = anchored.total_tokens();

            if let (Some(rv), Some(span)) = (ctx.input.runtime_view.clone(), prompt_build_span) {
                rv.trace_recorder()
                    .end_span(
                        span,
                        TraceOutcome::Ok,
                        json!({
                            "estimated_input_tokens": result.estimated_input_tokens,
                            "request_input_tokens": request_estimate.total_tokens(),
                            "request_system_tokens": request_estimate.system_tokens,
                            "request_tools_tokens": request_estimate.tools_tokens,
                            "request_history_tokens": request_estimate.history_tokens,
                            "estimator_version": ESTIMATOR_VERSION,
                            "request_message_count": result.request.messages.len(),
                            "reasoning_effort": result.request.reasoning_effort.to_string(),
                        }),
                    )
                    .await;
            }
            ctx.turn.estimated_input_tokens = result.estimated_input_tokens;
            ctx.turn.build_messages_output = Some(result);
            Ok(())
        }
        Err(e) => {
            if let (Some(rv), Some(span)) = (ctx.input.runtime_view.clone(), prompt_build_span) {
                rv.trace_recorder()
                    .end_span(
                        span,
                        TraceOutcome::Error,
                        json!({
                            "error": e.to_string(),
                        }),
                    )
                    .await;
            }
            Err(e)
        }
    }
}

/// Per-hooker application outcome returned by the callback driving
/// [`run_chat_hook_chain`].
enum HookApply {
    /// Apply succeeded; record `span_fields` on the trace span and keep
    /// iterating the remaining hookers.
    Continue(Value),
    /// Apply succeeded and wants the chain to stop early (e.g. a `Deny`
    /// result). Records `span_fields` then breaks the loop.
    Break(Value),
}

/// Collects the hookers registered for `hook_point`, keeping only enabled
/// ones and sorting by id for a stable, predictable execution order.
fn enabled_hookers_for<'a>(
    runtime_view: &'a Arc<dyn RuntimeView>,
    hook_point: &HookPointId,
) -> Vec<&'a dyn Hooker> {
    let mut hookers = runtime_view.hookers().list_for_hook_point(hook_point);
    hookers.retain(|h| runtime_view.hookers().is_enabled(h.id()));
    hookers.sort_by(|a, b| a.id().0.cmp(&b.id().0));
    hookers
}

/// Extracts the inner payload of a [`HookInvokeOutput`] primary variant, or
/// returns an error string naming the expected variant when the output's
/// primary is any other variant. Used inside `apply` closures to keep the
/// downcast terse. Actions on the output are ignored here; the dispatcher
/// drains them separately.
macro_rules! downcast_hook_output {
    ($output:expr, $variant:ident) => {
        match $output.primary {
            HookInvokePrimary::$variant(r) => r,
            other => {
                return Err(format!(
                    "expected {} primary, got {other:?}",
                    stringify!($variant)
                ));
            }
        }
    };
}

/// Resolve the agent segment used to build chat-level hook point ids.
/// Falls back to `"anonymous"` when the loop has no agent id, mirroring
/// the convention used by the event-sink agent id resolution below.
fn chat_agent_segment(agent_id: Option<&AgentId>) -> String {
    agent_id
        .map(|id| id.0.clone())
        .unwrap_or_else(|| "anonymous".to_string())
}

/// Lazily-initialized shared `"anonymous"` agent id, used as the fallback by
/// [`agent_id_or_anonymous`] so the event-sink sites don't allocate a fresh
/// `AgentId` on every call.
static ANON_AGENT_ID: std::sync::OnceLock<AgentId> = std::sync::OnceLock::new();

/// Returns the loop's agent id, or a shared `"anonymous"` fallback when none
/// is configured. Single source of truth for the agent-id fallback used by
/// every event-sink emission site (`agent_loop.rs`, `tool_exec.rs`).
fn agent_id_or_anonymous(agent_id: Option<&AgentId>) -> &AgentId {
    agent_id.unwrap_or_else(|| ANON_AGENT_ID.get_or_init(|| AgentId("anonymous".to_string())))
}

/// Drives the common dispatch loop shared by the three chat-level hook
/// points. `build_input` produces the per-iteration [`HookInvokeInput`]
/// from the current accumulator; `apply` destructures the hooker's output,
/// mutates the accumulator, and returns either [`HookApply::Continue`] to
/// keep iterating or [`HookApply::Break`] to short-circuit the chain. A
/// hooker whose output variant does not match the hook point, or whose
/// invocation errors, is logged and skipped so a single bad hooker can't
/// break the turn.
async fn run_chat_hook_chain<Acc>(
    runtime_view: &Arc<dyn RuntimeView>,
    hook_point: HookPointId,
    span_name: &'static str,
    hook_kind: &'static str,
    acc: &mut Acc,
    build_input: impl Fn(&Acc) -> HookInvokeInput,
    mut apply: impl FnMut(&mut Acc, HookInvokeOutput) -> Result<HookApply, String>,
) {
    let hookers = enabled_hookers_for(runtime_view, &hook_point);
    if hookers.is_empty() {
        return;
    }

    for hooker in hookers {
        let hook_span = runtime_view
            .trace_recorder()
            .begin_span(
                TraceSpanKind::Hook,
                std::borrow::Cow::Borrowed(span_name),
                json!({
                    "hook_kind": hook_kind,
                    "hooker_id": hooker.id().to_string(),
                    "hook_point": hook_point.0,
                }),
            )
            .await;

        let input = build_input(acc);
        let output = match hooker.invoke(input, runtime_view.as_ref()).await {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(
                    "{hook_kind} hook invoke failed for hooker '{}' (hook_point='{}'): {e}",
                    hooker.id(),
                    hook_point.0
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

        let (span_fields, do_break) = match apply(acc, output) {
            Ok(HookApply::Continue(span_fields)) => (span_fields, false),
            Ok(HookApply::Break(span_fields)) => (span_fields, true),
            Err(err) => {
                tracing::warn!(
                    "{hook_kind} hooker '{}' returned unexpected output for hook_point '{}': {err}",
                    hooker.id(),
                    hook_point.0
                );
                runtime_view
                    .trace_recorder()
                    .end_span(hook_span, TraceOutcome::Error, json!({"error": err}))
                    .await;
                continue;
            }
        };
        runtime_view
            .trace_recorder()
            .end_span(hook_span, TraceOutcome::Ok, span_fields)
            .await;
        if do_break {
            break;
        }
    }
}

/// `*.Chat.system.transform` — fires on the prompt builder's un-merged
/// `system: Vec<String>` parts; a `Transform` result replaces both the
/// parts and the joined system message in `request.messages[0]`.
async fn run_chat_system_transform_sequence(ctx: &LoopContext<'_>, result: &mut PromptBuildResult) {
    let Some(runtime_view) = ctx.input.runtime_view.as_ref() else {
        return;
    };

    let agent_segment = chat_agent_segment(ctx.input.agent_id.as_ref());
    let hook_point = HookPointId(format!("{}.Chat.system.transform", agent_segment));

    let session_id = ctx.state.session_id.clone();
    // xiaoo's RuntimeSnapshot does not currently expose provider/model ids
    // at the loop level; pass an empty ModelRef so plugins that key on
    // model still receive the field. Populate when model metadata lands.
    let model = ModelRef::default();

    run_chat_hook_chain(
        runtime_view,
        hook_point,
        "chat_system_transform_hook",
        "chat_system_transform",
        result,
        |result| HookInvokeInput::ChatSystemTransform {
            input: ChatSystemTransformInput {
                session_id: Some(session_id.clone()),
                model: model.clone(),
                current_system: result.system_parts.clone(),
            },
            metadata: HookInvokeMetadata::default(),
        },
        |result, output| {
            let transform_result = downcast_hook_output!(output, ChatSystemTransform);
            match transform_result {
                ChatSystemTransformResult::Allow => {
                    Ok(HookApply::Continue(json!({"result": "allow"})))
                }
                ChatSystemTransformResult::Transform { system } => {
                    result.system_parts = system;
                    // Rewrite the merged system message in-place so the LlmRequest
                    // carries the plugin-authored system text.
                    let joined = result.system_parts.join("\n\n");
                    if let Some(first) = result.request.messages.first_mut() {
                        if first.role == MessageRole::System {
                            first.blocks.clear();
                            first.blocks.push(ContentBlock::Text { text: joined });
                            first.estimated_tokens = None;
                        }
                    }
                    Ok(HookApply::Continue(json!({"result": "transform"})))
                }
            }
        },
    )
    .await;
}

/// `*.Chat.message.received` — fires before a user message is persisted.
/// Returns the (possibly transformed) message; on error or when no hookers
/// are configured, the original candidate is returned unchanged.
async fn run_chat_message_hook(
    runtime_view: &Arc<dyn RuntimeView>,
    session_id: &str,
    agent_id: Option<&AgentId>,
    candidate: ChatMessage,
) -> ChatMessage {
    let agent_segment = chat_agent_segment(agent_id);
    let hook_point = HookPointId(format!("{}.Chat.message.received", agent_segment));

    // Snapshot before the agent loop pushes the current user message into
    // the shared conversation storage — count reflects prior messages only.
    let prior_message_count = runtime_view.agent_context().conversation().message_count();

    let mut current = candidate;
    run_chat_hook_chain(
        runtime_view,
        hook_point,
        "chat_message_hook",
        "chat_message",
        &mut current,
        |message| HookInvokeInput::ChatMessage {
            input: agent_types::chat::ChatMessageHookInput {
                session_id: session_id.to_string(),
                agent: Some(agent_segment.clone()),
                model: None,
                message_id: message.message_id.clone(),
                message: message.clone(),
                prior_message_count,
            },
            metadata: HookInvokeMetadata::default(),
        },
        |message, output| {
            let result = downcast_hook_output!(output, ChatMessage);
            match result {
                agent_types::chat::ChatMessageHookResult::Accept => {
                    Ok(HookApply::Continue(json!({"result": "accept"})))
                }
                agent_types::chat::ChatMessageHookResult::Transform {
                    message: new_message,
                } => {
                    *message = new_message;
                    Ok(HookApply::Continue(json!({"result": "transform"})))
                }
            }
        },
    )
    .await;
    current
}

/// Run `*.Chat.message.received` over `candidate` when a runtime view is
/// configured, otherwise return `candidate` unchanged. Consolidates the
/// "optional hook + push" pattern shared between [`run_agent_loop`] and
/// [`drain_pending_user_messages`]; callers that need to sync the
/// transformed text back into their input read it off the returned message.
async fn apply_chat_message_hook(
    runtime_view: Option<&Arc<dyn RuntimeView>>,
    session_id: &str,
    agent_id: Option<&AgentId>,
    candidate: ChatMessage,
) -> ChatMessage {
    match runtime_view {
        Some(runtime_view) => {
            run_chat_message_hook(runtime_view, session_id, agent_id, candidate).await
        }
        None => candidate,
    }
}

/// `*.Chat.command.before` — fires on an expanded slash-command body
/// before it becomes the user message. Returns `(body, Option<deny_reason>)`;
/// `Some(reason)` short-circuits the turn.
async fn run_command_execute_before_hook(
    runtime_view: &Arc<dyn RuntimeView>,
    session_id: &str,
    agent_id: Option<&AgentId>,
    command: &str,
    arguments: &str,
    body: String,
) -> (String, Option<String>) {
    let agent_segment = chat_agent_segment(agent_id);
    let hook_point = HookPointId(format!("{}.Chat.command.before", agent_segment));

    let mut acc = (body, None);
    run_chat_hook_chain(
        runtime_view,
        hook_point,
        "chat_command_before_hook",
        "chat_command_before",
        &mut acc,
        |acc| HookInvokeInput::CommandExecuteBefore {
            input: agent_types::chat::CommandExecuteBeforeInput {
                command: command.to_string(),
                session_id: session_id.to_string(),
                arguments: arguments.to_string(),
                body: acc.0.clone(),
            },
            metadata: HookInvokeMetadata::default(),
        },
        |acc, output| {
            let result = downcast_hook_output!(output, CommandExecuteBefore);
            match result {
                agent_types::chat::CommandExecuteBeforeResult::Allow => {
                    Ok(HookApply::Continue(json!({"result": "allow"})))
                }
                agent_types::chat::CommandExecuteBeforeResult::Transform { body } => {
                    acc.0 = body;
                    Ok(HookApply::Continue(json!({"result": "transform"})))
                }
                agent_types::chat::CommandExecuteBeforeResult::Deny { reason } => {
                    acc.1 = Some(reason.clone());
                    Ok(HookApply::Break(
                        json!({"result": "deny", "reason": reason}),
                    ))
                }
            }
        },
    )
    .await;
    acc
}

async fn llm_call(ctx: &mut LoopContext<'_>) -> Result<(), LlmError> {
    if ctx.state.cancel.is_cancelled() {
        return Ok(());
    }

    // A retry builds a fresh prompt. Do not pin the request through tool
    // execution, context-limit recovery, or final session snapshotting.
    let build_result = ctx
        .turn
        .build_messages_output
        .take()
        .expect("build_messages must run before llm_call");

    let start = std::time::Instant::now();
    let first_token_at = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

    let event_sink = ctx.input.event_sink.clone();
    // Accumulators + emit throttle state for this one assistant stream —
    // throttle rationale lives on the `STREAM_EMIT_*` constants.
    let stream = AssistantStreamState::default();

    // Extract secrets under the read guard — no clone of the whole message
    // history is needed. Redaction is display-only (history/snapshots hold
    // raw secrets anyway); when the flag is off (local TUI default), pass an
    // empty slice so the delta fast path streams unfiltered and the snapshot
    // fallback's filter is a no-op. The daemon inherits
    // `redact_secrets_display = true` from `FeatureFlags::default()`, keeping
    // its SSE path always-redacted.
    let all_secrets = ctx.state.with_messages(extract_secrets_from_messages);
    let secrets: Vec<String> = if ctx.snapshot.feature_flags.redact_secrets_display {
        all_secrets
    } else {
        Vec::new()
    };

    let runtime_view = ctx.input.runtime_view.as_deref();
    // Clone the agent_id once for the whole stream (it doesn't change mid-stream).
    let agent_id = agent_id_or_anonymous(ctx.input.agent_id.as_ref()).clone();
    let response = if std::env::var("XIAOO_NON_STREAMING").is_ok() {
        ctx.snapshot
            .llm_provider
            .complete_scoped(runtime_view, &build_result.request)
            .await?
    } else {
        let first_token_at = std::sync::Arc::clone(&first_token_at);
        let on_chunk = |chunk: StreamChunk| {
            if !chunk.reset && first_token_at.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                first_token_at.store(
                    start.elapsed().as_millis() as u64,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            stream_assistant_chunk(event_sink.as_deref(), &agent_id, &stream, chunk, &secrets);
        };
        let append_only = ctx.snapshot.llm_provider.request_policy().is_some();
        let can_retry = || {
            !append_only
                || [&stream.last_text_emit, &stream.last_reasoning_emit]
                    .iter()
                    .all(|state| state.lock().is_ok_and(|state| state.last_emit_len() == 0))
        };
        // Race the in-flight stream against cancellation so an Esc lands
        // in milliseconds instead of after the model finishes the whole
        // response: the session supervisor persists the partial loop state
        // only once this call returns (and the TUI's `/save` /
        // interrupt auto-save wait on that — see the endside drain fix).
        // The race lives inside the provider wrapper
        // (`complete_stream_scoped_with_retry_guard`) so the wrapper can close
        // its LLM-call trace span with `TraceOutcome::Cancelled` before
        // dropping the losing stream future (aborting the underlying HTTP
        // stream). On cancellation the wrapper returns
        // `LlmError::Cancelled`; the partial assistant message is
        // synthesized from what has streamed so far, and the turn then
        // winds down through `tool_exec::run` (which appends the partial
        // to the history) and `decide` → `LoopDecision::ReturnCancelled`,
        // which persists it.
        match complete_stream_scoped_with_retry_guard(
            &ctx.snapshot.llm_provider,
            runtime_view,
            &build_result.request,
            &on_chunk,
            ctx.state.cancel.cancelled(),
            &can_retry,
        )
        .await
        {
            Ok(response) => response,
            Err(LlmError::Cancelled) => {
                let partial_text = stream
                    .text
                    .lock()
                    .map(|text| text.clone())
                    .unwrap_or_default();
                let partial_reasoning = stream
                    .reasoning
                    .lock()
                    .map(|reasoning| reasoning.clone())
                    .unwrap_or_default();

                ctx.turn.ttft_ms = first_token_at.load(std::sync::atomic::Ordering::Relaxed);
                ctx.turn.total_time_ms = start.elapsed().as_millis() as u64;
                ctx.turn.tpot_ms = 0.0;

                if partial_text.is_empty() && partial_reasoning.is_empty() {
                    // Nothing streamed yet (Esc before the first token):
                    // mirror the entry-point cancel check above — no
                    // assistant message, `decide` still returns
                    // `ReturnCancelled` with the history as-is.
                    return Ok(());
                }

                // Flush the final partial to the sink when throttling (or
                // the delta fast path, which bypasses the throttle state)
                // left a tail behind — mirrors the post-stream flush below
                // so sink consumers see the same text that gets persisted.
                if let Some(ref sink) = event_sink {
                    let last_text_len = stream
                        .last_text_emit
                        .lock()
                        .map(|state| state.last_emit_len())
                        .unwrap_or(0);
                    if !partial_text.is_empty() && last_text_len != partial_text.len() {
                        let filtered_text = filter_secrets_in_text(&partial_text, &secrets);
                        sink.on_assistant_message(&agent_id, &filtered_text);
                    }
                    let last_reasoning_len = stream
                        .last_reasoning_emit
                        .lock()
                        .map(|state| state.last_emit_len())
                        .unwrap_or(0);
                    if !partial_reasoning.is_empty()
                        && last_reasoning_len != partial_reasoning.len()
                    {
                        let filtered_reasoning =
                            filter_secrets_in_text(&partial_reasoning, &secrets);
                        sink.on_assistant_reasoning(&agent_id, &filtered_reasoning);
                    }
                }

                tracing::info!(
                    text_len = partial_text.len(),
                    reasoning_len = partial_reasoning.len(),
                    "LLM stream cancelled mid-flight; persisting partial assistant message"
                );
                ctx.turn.assistant_message = Some(AssistantMessage {
                    text: (!partial_text.is_empty()).then_some(partial_text),
                    reasoning_content: (!partial_reasoning.is_empty()).then_some(partial_reasoning),
                    // The stream was cut mid-flight: tool calls (had any
                    // started arriving) are incomplete and discarded, and
                    // usage is unknown — report zeros rather than stale
                    // values from a previous turn.
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    // The partial never ended a turn naturally; EndTurn is
                    // the closest variant (stop_reason is not persisted
                    // into the message history).
                    stop_reason: StopReason::EndTurn,
                });
                // No usage came back: the previous anchor no longer applies.
                ctx.state.calibration = None;
                return Ok(());
            }
            Err(LlmError::ContextLengthExceeded { message }) if !can_retry() => {
                // Context recovery would also restart an append-only stream.
                return Err(LlmError::RequestFailed { message });
            }
            Err(error) => return Err(error),
        }
    };

    let total_time_ms = start.elapsed().as_millis() as u64;
    let ttft_ms = if std::env::var("XIAOO_NON_STREAMING").is_ok() {
        total_time_ms
    } else {
        first_token_at.load(std::sync::atomic::Ordering::Relaxed)
    };
    let completion_tokens = response.message.usage.completion_tokens;
    let tpot_ms = if ttft_ms > 0 && completion_tokens > 0 {
        (total_time_ms - ttft_ms) as f64 / completion_tokens as f64
    } else {
        0.0
    };

    ctx.turn.ttft_ms = ttft_ms;
    ctx.turn.total_time_ms = total_time_ms;
    ctx.turn.tpot_ms = tpot_ms;

    ctx.state.last_token_usage = agent_types::outcome::TokenUsage {
        prompt_tokens: response.message.usage.prompt_tokens,
        completion_tokens,
        reasoning_tokens: response.message.usage.reasoning_tokens,
        total_tokens: response.message.usage.total_tokens,
        cached_tokens: response.message.usage.cached_tokens,
        cache_write_tokens: response.message.usage.cache_write_tokens,
    };
    ctx.state.last_token_usage_stale = false;
    ctx.state
        .token_usage
        .add_assign(&ctx.state.last_token_usage);

    // 网关提前断流常表现为"无 usage 帧"，落进 turn span。
    ctx.turn.llm_stop_reason = Some(stop_reason_tag(&response.message.stop_reason));
    ctx.turn.llm_usage_reported = response.message.usage.explicitly_reported;
    if !ctx.turn.llm_usage_reported {
        tracing::warn!(
            "provider returned no usage frame; token accounting for this turn is zeroed"
        );
    }

    ctx.state.calibration = match ctx.turn.request_estimate {
        Some(estimate)
            if estimate.total_tokens() > 0 && response.message.usage.prompt_tokens > 0 =>
        {
            Some(TokenCalibration {
                real_prompt_tokens: response.message.usage.prompt_tokens,
                estimated_input_tokens: estimate.total_tokens(),
            })
        }
        _ => None,
    };

    // Flush the final filtered text/reasoning only when the last in-stream
    // emit did not already cover the full content (throttling may have
    // skipped the last few chunks, or no in-stream emit happened — e.g.
    // non-streaming path).
    if let Some(ref sink) = event_sink {
        let agent_id = agent_id_or_anonymous(ctx.input.agent_id.as_ref());
        if let Some(ref text) = response.message.text {
            let last_emit_len = stream
                .last_text_emit
                .lock()
                .map(|state| state.last_emit_len())
                .unwrap_or(0);
            if last_emit_len != text.len() {
                let filtered_text = filter_secrets_in_text(text, &secrets);
                sink.on_assistant_message(agent_id, &filtered_text);
            }
        }
        if let Some(ref reasoning) = response.message.reasoning_content {
            let last_emit_len = stream
                .last_reasoning_emit
                .lock()
                .map(|state| state.last_emit_len())
                .unwrap_or(0);
            if last_emit_len != reasoning.len() {
                let filtered_reasoning = filter_secrets_in_text(reasoning, &secrets);
                sink.on_assistant_reasoning(agent_id, &filtered_reasoning);
            }
        }
    }

    let mut message = response.message;
    if matches!(message.stop_reason, StopReason::MaxTokens) {
        // The provider may have stopped in the middle of a tool argument.
        message.tool_calls.clear();
    }
    ctx.turn.assistant_message = Some(message);

    if ctx.snapshot.feature_flags.kvcache_enabled {
        let deleted_hashes = ctx
            .state
            .kv_cache_map
            .diff_deleted(&response.kv_cache_chunk_hashes);
        spawn_evict(deleted_hashes);

        // Prefetch and eviction only read the keys. Empty values keep the
        // snapshot format without copying the entire reply for every chunk.
        ctx.state
            .kv_cache_map
            .replace(&response.kv_cache_chunk_hashes, "");

        if !response.kv_cache_chunk_hashes.is_empty()
            && ctx.snapshot.feature_flags.kvcache_debug_enabled
        {
            let cumulative_turn = ctx.state.turn_count + 1;
            let messages: Vec<serde_json::Value> = build_result
                .request
                .messages
                .iter()
                .map(|m| {
                    let blocks: Vec<serde_json::Value> = m
                        .blocks
                        .iter()
                        .map(|b| match b {
                            ContentBlock::Text { text } => {
                                serde_json::json!({"type": "text", "text": text})
                            }
                            ContentBlock::ToolUse {
                                call_id,
                                tool_name,
                                input,
                            } => {
                                serde_json::json!({
                                    "type": "tool_use",
                                    "call_id": call_id,
                                    "tool_name": tool_name,
                                    "input": input,
                                })
                            }
                            ContentBlock::ToolResult {
                                call_id,
                                tool_name,
                                output,
                                is_error,
                            } => {
                                serde_json::json!({
                                    "type": "tool_result",
                                    "call_id": call_id,
                                    "tool_name": tool_name,
                                    "output": output,
                                    "is_error": is_error,
                                })
                            }
                            ContentBlock::Image { description } => {
                                serde_json::json!({"type": "image", "description": description})
                            }
                            ContentBlock::Document { description } => {
                                serde_json::json!({"type": "document", "description": description})
                            }
                        })
                        .collect();
                    let mut msg_json = serde_json::json!({
                        "role": m.role.as_str(),
                        "blocks": blocks,
                    });
                    if let Some(ref rc) = m.reasoning_content {
                        msg_json["reasoning_content"] = serde_json::json!(rc);
                    }
                    msg_json
                })
                .collect();
            let debug_entry = serde_json::json!({
                "session_id": ctx.state.session_id.clone(),
                "turn": cumulative_turn,
                "messages": messages,
                "chunk_hashes": response.kv_cache_chunk_hashes,
                "timing": {
                    "ttft_ms": ctx.turn.ttft_ms,
                    "total_time_ms": ctx.turn.total_time_ms,
                    "tpot_ms": ctx.turn.tpot_ms,
                },
            });
            let dir = std::path::Path::new("kvcache_debug");
            let _ = std::fs::create_dir_all(dir);
            let filename = format!(
                "kvcache_debug_{}_{}.json",
                ctx.state.session_id, cumulative_turn
            );
            let path = dir.join(&filename);
            if let Ok(json) = serde_json::to_string_pretty(&debug_entry) {
                let _ = std::fs::write(&path, json);
                tracing::info!(path = %path.display(), "kvcache debug file written");
            }
        }
    }

    Ok(())
}

// Network retries and timeouts belong exclusively to LlmProviderWrapper.
async fn llm_call_with_recovery(ctx: &mut LoopContext<'_>) -> Result<(), AgentError> {
    let retries = ctx.snapshot.llm_provider.repair_retries();
    for _ in 0..retries {
        match llm_call(ctx).await {
            Err(LlmError::ContextLengthExceeded { message }) => {
                tracing::warn!(
                    turn = ctx.turn.turn_number,
                    "LLM request exceeded provider context limit; forcing compression retry: {message}"
                );
                compress(ctx, CompressionTrigger::ContextLimitRetry).await?;
                build_messages(ctx).await?;
            }
            result => return result.map_err(|error| AgentError::LlmProvider(error.to_string())),
        }
    }
    llm_call(ctx)
        .await
        .map_err(|error| AgentError::LlmProvider(error.to_string()))
}

// Throttle parameters for in-stream sink emits. Without throttling, every
// chunk forces an O(history-length) clone + filter pass, making streaming
// O(N²) in the response length.
//   - emit when >= `MIN_DELTA_CHARS` new chars accumulated since last emit, OR
//   - emit when `MAX_LATENCY` elapsed since last emit (slow streams still progress).
const STREAM_EMIT_MIN_DELTA_CHARS: usize = 32;
const STREAM_EMIT_MAX_LATENCY: Duration = Duration::from_millis(80);

#[derive(Clone, Copy, Default)]
struct StreamEmitState {
    last_emit_len: usize,
    last_emit_at: Option<std::time::Instant>,
}

/// Accumulated content and emit throttle state for a single assistant stream.
///
/// The text/reasoning buffers are always filled, even without a sink: the
/// cancel branch of `llm_call` (Esc racing the in-flight stream) synthesizes
/// the partial assistant message from them.
#[derive(Default)]
struct AssistantStreamState {
    text: Mutex<String>,
    reasoning: Mutex<String>,
    last_text_emit: Mutex<StreamEmitState>,
    last_reasoning_emit: Mutex<StreamEmitState>,
}

impl StreamEmitState {
    fn should_emit(&mut self, current_len: usize) -> bool {
        let now = std::time::Instant::now();
        let delta_ok =
            current_len.saturating_sub(self.last_emit_len) >= STREAM_EMIT_MIN_DELTA_CHARS;
        let latency_ok = self
            .last_emit_at
            .is_some_and(|t| now.duration_since(t) >= STREAM_EMIT_MAX_LATENCY);
        let should = delta_ok || latency_ok;
        if should {
            self.last_emit_len = current_len;
            self.last_emit_at = Some(now);
        }
        should
    }

    /// Length of streamed content at the last in-stream emit (0 if none).
    /// Used by the post-stream flush to skip when the last emit already
    /// covered the full content.
    fn last_emit_len(&self) -> usize {
        self.last_emit_len
    }
}

fn stream_assistant_chunk(
    sink: Option<&dyn LoopEventSink>,
    agent_id: &AgentId,
    stream: &AssistantStreamState,
    chunk: StreamChunk,
    secrets: &[String],
) {
    if chunk.reset {
        stream
            .text
            .lock()
            .expect("assistant stream text mutex should not be poisoned")
            .clear();
        stream
            .reasoning
            .lock()
            .expect("assistant stream reasoning mutex should not be poisoned")
            .clear();
        *stream
            .last_text_emit
            .lock()
            .expect("assistant stream text emit state mutex should not be poisoned") =
            StreamEmitState::default();
        *stream
            .last_reasoning_emit
            .lock()
            .expect("assistant stream reasoning emit state mutex should not be poisoned") =
            StreamEmitState::default();
        if let Some(sink) = sink {
            sink.on_assistant_message(agent_id, "");
            sink.on_assistant_reasoning(agent_id, "");
        }
        return;
    }
    // Buffers fill unconditionally (see `AssistantStreamState` doc). The
    // emits below are individually guarded on `sink`, so a sinkless call
    // only pays the accumulation; the post-stream flush still reads
    // `response.message.text` / `reasoning_content` directly.

    #[cfg(debug_assertions)]
    let _start = std::time::Instant::now();
    #[cfg(debug_assertions)]
    let mut reasoning_len = 0usize;
    #[cfg(debug_assertions)]
    let mut text_len = 0usize;

    if let Some(delta_reasoning) = chunk.delta_reasoning {
        #[cfg(debug_assertions)]
        {
            reasoning_len = delta_reasoning.len();
        }
        let current_len = {
            let mut full_reasoning = stream
                .reasoning
                .lock()
                .expect("assistant stream reasoning mutex should not be poisoned");
            full_reasoning.push_str(&delta_reasoning);
            // Release the streamed_reasoning lock before acquiring the emit
            // state lock to avoid lock-ordering issues.
            full_reasoning.len()
        };
        if let Some(sink) = sink {
            // Delta fast path: O(1) per chunk, no history clone. Only safe
            // when no secrets need redaction — a secret split across a chunk
            // boundary would otherwise leak its already-emitted prefix, since
            // the append-only delta API cannot express a "replace prefix with
            // <SECRET>" correction. Delta is cheap (independent of history
            // length) so it bypasses the throttle below.
            if sink.supports_message_delta() && secrets.is_empty() {
                sink.on_assistant_reasoning_delta(agent_id, &delta_reasoning);
            } else {
                let should_emit = stream
                    .last_reasoning_emit
                    .lock()
                    .expect("assistant stream reasoning emit state mutex should not be poisoned")
                    .should_emit(current_len);
                if should_emit {
                    let snapshot = stream
                        .reasoning
                        .lock()
                        .expect("assistant stream reasoning mutex should not be poisoned")
                        .clone();
                    let filtered_reasoning = filter_secrets_in_text(&snapshot, secrets);
                    sink.on_assistant_reasoning(agent_id, &filtered_reasoning);
                }
            }
        }
    }

    if let Some(delta_text) = chunk.delta_text {
        #[cfg(debug_assertions)]
        {
            text_len = delta_text.len();
        }
        let current_len = {
            let mut full_text = stream
                .text
                .lock()
                .expect("assistant stream text mutex should not be poisoned");
            full_text.push_str(&delta_text);
            full_text.len()
        };
        if let Some(sink) = sink {
            if sink.supports_message_delta() && secrets.is_empty() {
                sink.on_assistant_message_delta(agent_id, &delta_text);
            } else {
                let should_emit = stream
                    .last_text_emit
                    .lock()
                    .expect("assistant stream text emit state mutex should not be poisoned")
                    .should_emit(current_len);
                if should_emit {
                    let snapshot = stream
                        .text
                        .lock()
                        .expect("assistant stream text mutex should not be poisoned")
                        .clone();
                    let filtered_text = filter_secrets_in_text(&snapshot, secrets);
                    sink.on_assistant_message(agent_id, &filtered_text);
                }
            }
        }
    }

    #[cfg(debug_assertions)]
    tracing::debug!(
        target: "perf",
        delta_text_len = text_len,
        delta_reasoning_len = reasoning_len,
        supports_delta = sink.is_some_and(|s| s.supports_message_delta()),
        accumulated_text_len = stream.text.lock().map(|t| t.len()).unwrap_or(0),
        elapsed_us = _start.elapsed().as_micros(),
        "stream_assistant_chunk"
    );
}

/// Extract secret values from message history for filtering in assistant messages
fn extract_secrets_from_messages(messages: &[ChatMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m.role == MessageRole::Tool)
        .flat_map(|m| m.blocks.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name, output, ..
            } => {
                if tool_name == "ask_user_question" {
                    Some(output)
                } else {
                    None
                }
            }
            _ => None,
        })
        .filter_map(|output| serde_json::from_str::<serde_json::Value>(output).ok())
        .filter_map(|json| json.get("answers").and_then(|a| a.as_array()).cloned())
        .flatten()
        .filter_map(|answer| {
            let is_text = answer.get("kind").and_then(|k| k.as_str()) == Some("text");
            let value = answer.get("value").and_then(|v| v.as_str());
            // Only extract as secret if has display_value field (is_secret=true was used)
            let has_display_value = answer
                .get("display_value")
                .map(|v| !v.is_null())
                .unwrap_or(false);

            if is_text && has_display_value && value.map(|v| !v.is_empty()).unwrap_or(false) {
                value.map(|v| v.to_string())
            } else {
                None
            }
        })
        .collect()
}

/// Filter secrets (passwords) in text by replacing them with <SECRET>
fn filter_secrets_in_text(text: &str, secrets: &[String]) -> String {
    let mut filtered = text.to_string();
    for secret in secrets {
        if filtered.contains(secret) {
            filtered = filtered.replace(secret, "<SECRET>");
        }
    }
    filtered
}

/// 回合产出不可接受（空回合重试耗尽 / ContentFilter）的统一失败出口。
fn fail_turn(ctx: &mut LoopContext<'_>, message: &str, stop_reason: &'static str) {
    ctx.turn.decision = Some(LoopDecision::ReturnFailed {
        error: AgentError::LlmProvider(message.to_string()),
        stop_reason,
    });
}

fn decide(ctx: &mut LoopContext<'_>) {
    if ctx.state.cancel.is_cancelled() {
        ctx.turn.decision = Some(LoopDecision::ReturnCancelled);
        return;
    }

    if ctx
        .turn
        .assistant_message
        .as_ref()
        .is_some_and(|message| matches!(message.stop_reason, StopReason::MaxTokens))
    {
        ctx.turn.decision = Some(LoopDecision::ReturnBudgetExhausted);
        return;
    }

    if ctx.turn.force_return_complete {
        ctx.turn.decision = Some(LoopDecision::ReturnComplete);
        return;
    }

    // NOTE: no cumulative token budget check here.
    // Context window pressure is handled by the compression pipeline
    // at the start of each turn.

    // 空回合守卫：无正文、无工具调用（往往只剩半截 reasoning）通常意味上游
    // 流被提前切断却补发了终止帧——曾以 `reply=""` 静默置 idle。必须先于
    // max_turns 判定：空响应落在最后一个允许回合时也应以 `empty_response`
    // 失败。至多 nudge 一次，且只在还有回合预算时 nudge——最后一个允许回合
    // 不再多发请求（与 `plan_nudged` 的守卫一致）。
    if let Some(ref msg) = ctx.turn.assistant_message {
        let empty_turn = msg
            .text
            .as_deref()
            .is_none_or(|text| text.trim().is_empty())
            && !msg.has_tool_calls();

        if empty_turn {
            if matches!(msg.stop_reason, StopReason::ContentFilter) {
                // 被过滤的响应重试无意义：直接失败。
                fail_turn(
                    ctx,
                    "assistant response stopped by content filter",
                    "content_filter",
                );
                return;
            }

            let has_turn_budget =
                ctx.snapshot.max_turns == 0 || ctx.turn.turn_number < ctx.snapshot.max_turns;
            if !has_turn_budget {
                // 最后一个允许回合：nudge 会超出用户配置的回合预算，直接失败。
                fail_turn(
                    ctx,
                    "empty assistant response on the final allowed turn: \
                     no text and no tool calls",
                    "empty_response",
                );
                return;
            }

            if !ctx.state.empty_response_nudged {
                ctx.state.empty_response_nudged = true;
                let reminder = "The previous assistant response contained no text and no \
                                 tool calls — its output may have been cut off mid-stream. \
                                 Continue with the task and produce either a tool call or a \
                                 text answer."
                    .to_string();
                let mut message = ChatMessage::user(reminder);
                ctx.estimator.update_message_cache(&mut message);
                ctx.state.messages.write().push(message);
                ctx.turn.decision = Some(LoopDecision::Continue);
                return;
            }

            fail_turn(
                ctx,
                "empty assistant response: no text and no tool calls after one retry",
                "empty_response",
            );
            return;
        }
    }

    // If we've reached the max_turns limit, end the loop now regardless of
    // whether the assistant produced tool calls. On the final turn, tools
    // are withheld during prompt building (see `build_messages`) so the
    // model commits a text-only final answer rather than a cut-off tool
    // call; we still must surface `MaxTurnsReached` here so downstream
    // consumers (e.g. the `*.Session.lifecycle.state` plugin hook) see the
    // soft-termination outcome instead of a normal `Complete`. Without
    // this guard the loop would fall through to `ReturnComplete` whenever
    // the model complied with the no-tools final turn, making the
    // `max_turns_reached` outcome unreachable for any agent whose limit
    // is hit on a turn that yields text.
    if ctx.snapshot.max_turns > 0 && ctx.turn.turn_number >= ctx.snapshot.max_turns {
        ctx.turn.decision = Some(LoopDecision::ReturnMaxTurns);
        return;
    }

    if let Some(ref msg) = ctx.turn.assistant_message {
        let can_execute_tool_calls = ctx.snapshot.feature_flags.tool_execution
            && !ctx.input.visible_tools.is_empty()
            && ctx.input.runtime_view.is_some();

        // 到达此处的响应必非空：清掉 nudge 标志（须先于下方提前返回）。
        ctx.state.empty_response_nudged = false;

        if msg.has_tool_calls() && can_execute_tool_calls {
            ctx.turn.decision = Some(LoopDecision::Continue);
            return;
        }

        if matches!(msg.stop_reason, StopReason::ContentFilter) {
            // 非空 ContentFilter：半截正文仍按正常完成返回，但留显式告警。
            tracing::warn!(
                "assistant response was cut off by the provider content filter; \
                 the partial text is returned as a complete turn"
            );
        }
    }

    // Don't accept a stop while the model still has open plan items. The first
    // such stop triggers one reminder (bounded by `plan_nudged`, so never an
    // infinite loop — if the model stops again it completes). Only fires when the
    // model actually used `todo_write` and left items open.
    if !ctx.state.plan_nudged
        && (ctx.snapshot.max_turns == 0 || ctx.turn.turn_number < ctx.snapshot.max_turns)
    {
        let open = ctx
            .input
            .runtime_view
            .as_ref()
            .map(|runtime_view| tool::open_todo_lines(runtime_view.as_ref()))
            .unwrap_or_default();
        if !open.is_empty() {
            ctx.state.plan_nudged = true;
            let reminder = format!(
                "You are about to stop, but your plan still has {} open item(s):\n{}\n\
                 Finish them now, or call todo_write to mark them completed/cancelled if they no longer apply — then stop.",
                open.len(),
                open.join("\n")
            );
            let mut msg = ChatMessage::user(reminder);
            ctx.estimator.update_message_cache(&mut msg);
            ctx.state.messages.write().push(msg);
            ctx.turn.decision = Some(LoopDecision::Continue);
            return;
        }
    }

    ctx.turn.decision = Some(LoopDecision::ReturnComplete);
}

fn append_assistant_to_history(ctx: &mut LoopContext<'_>) -> bool {
    let msg = match ctx.turn.assistant_message {
        Some(ref msg) => msg,
        None => return false,
    };

    if matches!(msg.stop_reason, StopReason::MaxTokens)
        && msg.text.as_deref().is_none_or(str::is_empty)
        && msg.reasoning_content.as_deref().is_none_or(str::is_empty)
    {
        return false;
    }

    let mut blocks = Vec::new();

    if let Some(ref text) = msg.text {
        blocks.push(ContentBlock::Text { text: text.clone() });
    }

    for tc in &msg.tool_calls {
        blocks.push(ContentBlock::ToolUse {
            call_id: tc.call_id.clone(),
            tool_name: tc.tool_name.clone(),
            input: tc.input.clone(),
        });
    }

    // Cutoff markers resolve by `timestamp_ms`: keep appended timestamps strictly increasing.
    let timestamp_ms = ctx.state.with_messages(|messages| {
        let newest = messages
            .iter()
            .map(|message| message.timestamp_ms)
            .max()
            .unwrap_or(0);
        now_ms().max(newest.saturating_add(1))
    });

    let mut msg = ChatMessage {
        role: MessageRole::Assistant,
        blocks,
        message_id: None,
        timestamp_ms,
        api_usage_tokens: Some(msg.usage.total_tokens),
        reasoning_content: msg.reasoning_content.clone(),
        estimated_tokens: None,
    };
    ctx.estimator.update_message_cache(&mut msg);
    ctx.state.messages.write().push(msg);
    true
}

/// Records a cutoff marker around the checkpoint flush: before it so a `Save`
/// captures the marker, after it because a `Restore` in the batch rolls markers
/// back with its snapshot; pruning last drops whatever no longer renders.
async fn record_cutoff_marker(ctx: &mut LoopContext<'_>, marker: Option<CutoffMarker>) {
    if let Some(marker) = marker {
        ctx.state.record_cutoff_marker(marker);
    }
    ctx.flush_checkpoint().await;
    if let Some(marker) = marker {
        ctx.state.record_cutoff_marker(marker);
    }
    ctx.state.prune_cutoff_markers();
}

/// Marker for a round the provider cut off at its output cap.
fn budget_truncation_marker(ctx: &LoopContext<'_>) -> Option<OutputBudgetTruncation> {
    Some(OutputBudgetTruncation {
        message_timestamp_ms: ctx
            .state
            .with_messages(ChatMessage::newest_transcript_anchor)?,
        reasoning_tokens: ctx.state.last_token_usage.reasoning_tokens as u64,
        visible_tokens: ctx.state.last_token_usage.visible_completion_tokens() as u64,
    })
}

fn emit_loop_end(ctx: &LoopContext<'_>, stop_reason: &str) {
    if let Some(ref sink) = ctx.input.event_sink {
        let agent_id = agent_id_or_anonymous(ctx.input.agent_id.as_ref());
        sink.on_loop_end(
            agent_id,
            &agent_types::events::LoopEndSummary {
                turn_count: ctx.state.turn_count,
                total_tokens: ctx.state.token_usage.total_tokens,
                stop_reason: stop_reason.into(),
            },
        );
    }
}

/// `/skill-name` 展开产物：`body` = 展开后的消息全文；`skill_id` =
/// registry 规范 skill id（供 L2 账本记账——全文已作为用户消息进入历史，
/// 等同已加载，账本作用域内不再对其做发现提示；规范 id 与
/// `SkillSummary::skill_id` 同一键空间，账本去重才不依赖
/// "调用名 == 清单 id" 的隐性约定）
struct ExpandedSkillPrompt {
    body: String,
    skill_id: String,
}

/// Detect `/skill-name [args]` prefix in user message and expand to skill prompt.
///
/// Returns `Some(expanded)` if a valid skill invocation is detected,
/// `None` otherwise (message is passed through unchanged).
fn try_expand_skill_prefix(
    user_message: &str,
    skill_registry: &dyn agent_contracts::SkillRegistry,
) -> Option<ExpandedSkillPrompt> {
    let trimmed = user_message.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    // Extract skill name (first token after '/') and remaining args.
    let without_slash = &trimmed[1..];
    let (skill_name, args) = match without_slash.find(|c: char| c.is_whitespace()) {
        Some(pos) => (&without_slash[..pos], without_slash[pos..].trim()),
        None => (without_slash, ""),
    };

    if skill_name.is_empty() {
        return None;
    }

    let spec = skill_registry.get_skill(skill_name)?;

    if !spec.user_invocable() {
        return None;
    }

    let mut expanded = String::new();

    // Provide the skill directory so the LLM knows where to run commands.
    if let Some(location) = spec.location() {
        expanded.push_str(&format!("[Skill directory: {}]\n\n", location.display()));
    }

    expanded.push_str(spec.full_prompt());

    if !args.is_empty() {
        expanded.push_str("\n\nUser request: ");
        expanded.push_str(args);
    }

    Some(ExpandedSkillPrompt {
        body: expanded,
        skill_id: spec.skill_id().to_string(),
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// Only the restored tail can represent the returned answer. Searching backwards
// could incorrectly return an answer to an earlier user turn.
fn restored_reply(state: &LoopState) -> Option<String> {
    state
        .messages
        .read()
        .last()
        .filter(|message| message.role == MessageRole::Assistant)
        .and_then(|message| message.text_content().map(str::to_owned))
}

fn outcome_reply(ctx: &LoopContext<'_>) -> Option<String> {
    if ctx.turn.checkpoint_restored {
        restored_reply(ctx.state)
    } else {
        ctx.turn
            .assistant_message
            .as_ref()
            .and_then(|message| message.text.clone())
    }
}

fn build_outcome_max_turns(ctx: &LoopContext<'_>) -> AgentOutcome {
    AgentOutcome::MaxTurnsReached {
        partial_reply: outcome_reply(ctx),
        messages: ctx.state.messages.read().clone(),
        turn_count: ctx.state.turn_count,
        token_usage: ctx.state.token_usage.clone(),
        estimated_input_tokens: ctx.turn.estimated_input_tokens,
    }
}

fn build_outcome_budget(ctx: &LoopContext<'_>) -> AgentOutcome {
    AgentOutcome::BudgetExhausted {
        partial_reply: outcome_reply(ctx),
        messages: ctx.state.messages.read().clone(),
        turn_count: ctx.state.turn_count,
        token_usage: ctx.state.token_usage.clone(),
        estimated_input_tokens: ctx.turn.estimated_input_tokens,
    }
}

fn build_outcome_cancelled(ctx: &LoopContext<'_>) -> AgentOutcome {
    AgentOutcome::Cancelled {
        partial_reply: outcome_reply(ctx),
        messages: ctx.state.messages.read().clone(),
        turn_count: ctx.state.turn_count,
        token_usage: ctx.state.token_usage.clone(),
        estimated_input_tokens: ctx.turn.estimated_input_tokens,
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/core/agent_loop_test.rs"]
mod basics_test;
