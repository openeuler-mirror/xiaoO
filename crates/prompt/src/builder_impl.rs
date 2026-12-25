use agent_contracts::{
    PromptBuildInput, PromptBuilder, TokenEstimator, ToolSpecView, UnifiedTokenEstimator,
};
use agent_llm::ChatMessageExt;
use agent_types::context::prompt::{PromptBuildError, PromptBuildResult};
use agent_types::{ChatMessage, LlmRequest, MessageRole, ReasoningEffort, Tool};
use async_trait::async_trait;

use crate::compose::compose_system_sections;
use crate::context::collect_prompt_context;
use crate::decision::decide_prompt;

#[derive(Debug, Default, Clone, Copy)]
pub struct PromptBuilderImpl;

struct OutputConfiguredPromptBuilder(Option<usize>);

impl PromptBuilderImpl {
    pub fn with_max_tokens(max_tokens: Option<usize>) -> impl PromptBuilder {
        OutputConfiguredPromptBuilder(max_tokens)
    }

    fn build_inner(
        &self,
        mut input: PromptBuildInput,
        max_tokens: Option<usize>,
    ) -> Result<PromptBuildResult, PromptBuildError> {
        validate_input(&input)?;

        if !input.feature_flags.skill_matching {
            // L1 清单段以 skill_matching 关闭：清空快照（compose 据此省略
            // 该节），不回退到 registry 重新取数
            input.skill_summaries = Default::default();
        }

        let decision = decide_prompt(&input.messages, !input.visible_tools.is_empty())?;
        let history = std::mem::take(&mut input.messages);
        let context = collect_prompt_context(&input);
        // Compose the system prompt: cache-stable parts only (base, workspace,
        // skills, repo map, environment), un-joined. They feed both the joined
        // system message and the `system_parts` array exposed to the
        // `*.Chat.system.transform` hooker. Per-turn-volatile context is NOT
        // part of the system message — see the reminder injection below.
        let system_parts = compose_system_sections(&input.system_prompt, &context);
        let system_text = system_parts.join("\n\n");

        if system_text.trim().is_empty() {
            return Err(PromptBuildError::BuildFailed {
                message: "missing required context: system_prompt".to_string(),
            });
        }

        let mut messages = Vec::with_capacity(history.len() + 2);
        messages.push(ChatMessage::system(system_text));

        messages.extend(
            history
                .into_iter()
                .filter(|m| m.role != MessageRole::System),
        );

        // Per-turn-volatile context (horizon, plan, memory) rides in an
        // ephemeral `<system-reminder>` user message appended at the very END
        // of the request, never persisted into session history. Rationale:
        // the request token stream is [system, history..., reminder]; putting
        // per-turn churn in the system tail would invalidate provider prefix
        // caches for the whole history every turn, while a tail message keeps
        // everything before it byte-identical. A dedicated user message (not
        // a text block on the last history message) is required because the
        // OpenAI-family wire conversion collapses a Tool message to a single
        // `content` field — an extra text block there would clobber the tool
        // result.
        if let Some(reminder) =
            crate::compose::compose_turn_context_reminder(&context).filter(|r| !r.trim().is_empty())
        {
            messages.push(ChatMessage::user(reminder));
        }

        let request = LlmRequest {
            messages,
            tools: project_tools(&input.visible_tools),
            tool_choice: decision.tool_choice,
            max_tokens,
            temperature: None,
            response_format: decision.response_format,
            reasoning_effort: ReasoningEffort::Default,
        };

        let request_estimate = UnifiedTokenEstimator::new().estimate_request(&request);

        Ok(PromptBuildResult {
            estimated_input_tokens: request_estimate.total_tokens(),
            request_estimate,
            request,
            system_parts,
        })
    }
}

#[async_trait]
impl PromptBuilder for PromptBuilderImpl {
    async fn build(&self, input: PromptBuildInput) -> Result<PromptBuildResult, PromptBuildError> {
        let max_tokens = Some(input.budget.reserved_for_output);
        self.build_inner(input, max_tokens)
    }
}

#[async_trait]
impl PromptBuilder for OutputConfiguredPromptBuilder {
    async fn build(&self, input: PromptBuildInput) -> Result<PromptBuildResult, PromptBuildError> {
        PromptBuilderImpl.build_inner(input, self.0)
    }
}

fn validate_input(input: &PromptBuildInput) -> Result<(), PromptBuildError> {
    if input.system_prompt.trim().is_empty() {
        return Err(PromptBuildError::BuildFailed {
            message: "missing required context: system_prompt".to_string(),
        });
    }

    if input.messages.is_empty() {
        return Err(PromptBuildError::EmptyMessages);
    }

    if input.budget.total_budget == 0 {
        return Err(PromptBuildError::BuildFailed {
            message: "prompt budget exhausted".to_string(),
        });
    }

    if !input.feature_flags.tool_execution && !input.visible_tools.is_empty() {
        return Err(PromptBuildError::BuildFailed {
            message: "invalid prompt state: visible tools provided while tool execution feature is disabled"
                .to_string(),
        });
    }

    Ok(())
}

fn project_tools(visible_tools: &[std::sync::Arc<dyn ToolSpecView>]) -> Vec<Tool> {
    let mut tools: Vec<Tool> = visible_tools
        .iter()
        .map(|tool| Tool {
            name: tool.name().0.clone(),
            description: tool.description().to_string(),
            parameters: tool.input_schema().schema.clone(),
        })
        .collect();
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools
}

#[cfg(test)]
#[path = "../../../tests/unit/prompt/builder_impl_test.rs"]
mod tests;
