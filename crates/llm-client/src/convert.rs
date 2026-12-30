use crate::wire_types::{
    ParsedChunk, WireChoice, WireMessage, WireRequest, WireResponse, WireResponseFormat, WireTool,
    WireToolCall, WireToolCallFunction, WireToolChoice, WireToolFunction, WireUsage,
};
use agent_llm::MessageRoleExt;
use agent_types::{AssistantMessage, LlmResponse, StopReason, StreamChunk, ToolUseBlock, Usage};
use agent_types::{ChatMessage, ContentBlock};
use agent_types::{LlmRequest, ResponseFormat, Tool, ToolChoice};
use serde_json::{Map, Value};

/// An assistant message whose blocks all project to nothing carries only a
/// reasoning trace; its bare `{"role": "assistant"}` wire form pollutes the
/// context and can be rejected, so it is dropped at the wire boundary.
fn is_contentless_assistant(msg: &ChatMessage) -> bool {
    msg.role == agent_types::MessageRole::Assistant
        && msg
            .blocks
            .iter()
            .all(|block| matches!(block, ContentBlock::Text { text } if text.trim().is_empty()))
}

pub(crate) struct KeptMessage<'a> {
    pub message: &'a ChatMessage,
    /// `true` when a contentless assistant was dropped right before this
    /// message — the only adjacency a converter may repair by merging.
    pub dropped_before: bool,
}

/// Filters contentless assistants, reporting per kept message whether one was
/// dropped right before it.
pub(crate) fn kept_messages(messages: &[ChatMessage]) -> Vec<KeptMessage<'_>> {
    let mut kept = Vec::with_capacity(messages.len());
    let mut dropped_before = false;
    for message in messages {
        if is_contentless_assistant(message) {
            dropped_before = true;
            continue;
        }
        kept.push(KeptMessage {
            message,
            dropped_before,
        });
        dropped_before = false;
    }
    kept
}

/// Wire messages for the OpenAI-compatible chat format: contentless assistants
/// dropped, the same-role neighbours that leaves kept as they are.
pub(crate) fn chat_messages_to_wire(messages: &[ChatMessage]) -> Vec<WireMessage> {
    kept_messages(messages)
        .into_iter()
        .map(|kept| chat_message_to_wire(kept.message))
        .collect()
}

pub(crate) fn chat_message_to_wire(msg: &ChatMessage) -> WireMessage {
    let role = msg.role.as_str().to_string();

    let mut content: Option<String> = None;
    let mut tool_calls: Option<Vec<WireToolCall>> = None;
    let mut tool_call_id: Option<String> = None;
    // Pass back the reasoning trace only on tool-call rounds. Providers such as
    // DeepSeek ignore the CoT of pure-text rounds, so forwarding it on every
    // assistant turn only inflates the request body and keeps stale reasoning
    // accumulating in the context window — a major driver of unnecessary
    // compression. Align with that rule: drop reasoning on text-only rounds.
    let has_tool_use = msg
        .blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
    let reasoning_content = if msg.role == agent_types::MessageRole::Assistant && has_tool_use {
        msg.reasoning_content.clone()
    } else {
        None
    };

    for block in &msg.blocks {
        match block {
            ContentBlock::Text { text } => {
                content = Some(text.clone());
            }
            ContentBlock::ToolUse {
                call_id,
                tool_name,
                input,
            } => {
                let tc = WireToolCall {
                    id: call_id.clone(),
                    call_type: "function".to_string(),
                    function: WireToolCallFunction {
                        name: tool_name.clone(),
                        arguments: if input.is_null() {
                            "{}".to_string()
                        } else {
                            input.to_string()
                        },
                    },
                };
                tool_calls.get_or_insert_with(Vec::new).push(tc);
            }
            ContentBlock::ToolResult {
                call_id, output, ..
            } => {
                tool_call_id = Some(call_id.clone());
                content = Some(output.clone());
            }
            ContentBlock::Image { description } | ContentBlock::Document { description } => {
                content = Some(description.clone());
            }
        }
    }

    WireMessage {
        role,
        content,
        reasoning_content,
        tool_calls,
        tool_call_id,
    }
}

pub(crate) fn llm_request_to_wire(request: &LlmRequest, model: &str) -> WireRequest {
    let messages = chat_messages_to_wire(&request.messages);

    let tools = if request.tools.is_empty() {
        None
    } else {
        Some(request.tools.iter().map(tool_to_wire).collect())
    };

    // Only set tool_choice when tools are present (some APIs reject tool_choice without tools)
    let tool_choice = tools
        .as_ref()
        .map(|_| tool_choice_to_wire(&request.tool_choice));

    let response_format = response_format_to_wire(&request.response_format);

    WireRequest {
        model: model.to_string(),
        messages,
        temperature: request
            .temperature
            .map(|t| crate::wire_types::Temperature::new(t as f32)),
        max_tokens: request.max_tokens.map(|t| t as u32),
        stream: None,
        tools,
        tool_choice,
        response_format,
        route_info: None,
    }
}

pub(crate) fn tool_to_wire(tool: &Tool) -> WireTool {
    WireTool {
        tool_type: "function".to_string(),
        function: WireToolFunction {
            name: tool.name.clone(),
            description: Some(tool.description.clone()),
            parameters: Some(normalize_tool_parameters_schema(&tool.parameters)),
        },
    }
}

fn normalize_tool_parameters_schema(schema: &Value) -> Value {
    let Some(object) = schema.as_object() else {
        return empty_object_schema();
    };

    if object.get("type").and_then(Value::as_str) == Some("object") {
        return schema.clone();
    }

    let mut normalized = object.clone();
    normalized.insert("type".to_string(), Value::String("object".to_string()));
    normalized
        .entry("properties".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    Value::Object(normalized)
}

fn empty_object_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {}
    })
}

pub(crate) fn tool_choice_to_wire(choice: &ToolChoice) -> WireToolChoice {
    match choice {
        ToolChoice::Auto => WireToolChoice::auto(),
        ToolChoice::Required => WireToolChoice::required(),
        ToolChoice::None => WireToolChoice::none(),
        ToolChoice::Specific(name) => WireToolChoice::function(name.clone()),
    }
}

pub(crate) fn response_format_to_wire(format: &ResponseFormat) -> Option<WireResponseFormat> {
    match format {
        ResponseFormat::Text => None,
        ResponseFormat::JsonObject => Some(WireResponseFormat::json_object()),
        ResponseFormat::JsonSchema { name, schema } => Some(WireResponseFormat::json_schema(
            if name.is_empty() {
                "response".to_string()
            } else {
                name.clone()
            },
            schema.clone(),
        )),
    }
}

/// Parse `arguments` in one pass: `(input, arguments_unparsed)`. `input` degrades
/// to `null` exactly when `arguments_unparsed`; empty arguments stay a legal
/// no-arg call.
pub(crate) fn parse_tool_arguments_with_status(arguments: &str) -> (serde_json::Value, bool) {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return (serde_json::Value::Null, false);
    }

    parse_tool_arguments_once(trimmed).unwrap_or((serde_json::Value::Null, true))
}

pub(crate) fn wire_tool_call_to_block(tc: &WireToolCall) -> ToolUseBlock {
    let (input, arguments_unparsed) = parse_tool_arguments_with_status(&tc.function.arguments);
    ToolUseBlock {
        call_id: tc.id.clone(),
        tool_name: tc.function.name.clone(),
        input,
        arguments_unparsed,
    }
}

fn parse_tool_arguments_once(arguments: &str) -> Option<(serde_json::Value, bool)> {
    if let Ok(value) = serde_json::from_str(arguments) {
        return Some(normalize_tool_arguments(value));
    }

    let repaired = repair_unclosed_json(arguments)?;
    serde_json::from_str(&repaired)
        .ok()
        .map(normalize_tool_arguments)
}

fn normalize_tool_arguments(value: serde_json::Value) -> (serde_json::Value, bool) {
    match value {
        serde_json::Value::String(inner) => parse_tool_arguments_with_status(&inner),
        other => (other, false),
    }
}

fn repair_unclosed_json(input: &str) -> Option<String> {
    let mut closers = Vec::new();
    let mut in_string = false;
    let mut escaped = false;

    for ch in input.chars() {
        if in_string {
            match ch {
                '\\' if !escaped => {
                    escaped = true;
                }
                '"' if !escaped => {
                    in_string = false;
                }
                _ => {
                    escaped = false;
                }
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '{' => closers.push('}'),
            '[' => closers.push(']'),
            '}' | ']' if closers.pop() != Some(ch) => {
                return None;
            }
            _ => {}
        }
    }

    if in_string || closers.is_empty() {
        return None;
    }

    let mut repaired = input.to_string();
    while let Some(closer) = closers.pop() {
        repaired.push(closer);
    }
    Some(repaired)
}

pub(crate) fn wire_response_to_llm_response(wire: &WireResponse) -> LlmResponse {
    let choice = wire.choices.first();
    let message = match choice {
        Some(c) => wire_choice_to_assistant_message(c),
        None => AssistantMessage {
            text: None,
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
        },
    };

    let kv_cache_chunk_hashes = wire
        .kv_transfer_params
        .as_ref()
        .map(|p| p.chunk_hashes.clone())
        .unwrap_or_default();

    LlmResponse {
        message,
        kv_cache_chunk_hashes,
    }
}

/// Map a wire `finish_reason` onto its termination semantics; `None` = absent
/// or unrecognized.
pub(crate) fn map_finish_reason(reason: Option<&str>) -> Option<StopReason> {
    match reason {
        Some("stop") | Some("end_turn") => Some(StopReason::EndTurn),
        Some("length") | Some("max_tokens") => Some(StopReason::MaxTokens),
        Some("tool_calls") | Some("tool_use") => Some(StopReason::ToolUse),
        Some("content_filter") => Some(StopReason::ContentFilter),
        _ => None,
    }
}

pub(crate) fn wire_choice_to_assistant_message(choice: &WireChoice) -> AssistantMessage {
    let text = choice.message.content.clone();
    let reasoning_content = choice.message.reasoning_content.clone();

    let tool_calls: Vec<ToolUseBlock> = choice
        .tool_calls
        .as_ref()
        .or(choice.message.tool_calls.as_ref())
        .map(|tcs| tcs.iter().map(wire_tool_call_to_block).collect())
        .unwrap_or_default();

    let stop_reason =
        map_finish_reason(choice.finish_reason.as_deref()).unwrap_or(StopReason::EndTurn);

    AssistantMessage {
        text,
        reasoning_content,
        tool_calls,
        usage: Usage::default(),
        stop_reason,
    }
}

pub(crate) fn wire_usage_to_usage(wire: &WireUsage) -> Usage {
    // Per OpenAI semantics `completion_tokens` includes reasoning tokens;
    // `reasoning_tokens` is carried separately (clamped defensively against
    // providers reporting a breakdown larger than the total).
    let reasoning_tokens = wire
        .completion_tokens_details
        .as_ref()
        .map(|d| d.reasoning_tokens as usize)
        .unwrap_or(0)
        .min(wire.completion_tokens as usize);
    Usage {
        cache_write_tokens: wire
            .prompt_tokens_details
            .as_ref()
            .map(|d| d.cache_write_tokens as usize)
            .unwrap_or(0),
        prompt_tokens: wire.prompt_tokens as usize,
        completion_tokens: wire.completion_tokens as usize,
        reasoning_tokens,
        total_tokens: wire.total_tokens as usize,
        cached_tokens: wire
            .prompt_tokens_details
            .as_ref()
            .map(|d| d.cached_tokens as usize)
            .unwrap_or(0),
        ..Usage::default()
    }
}

/// Whether a streaming caller forwards its deltas; a discarding caller never
/// sees a second attempt, so a truncated stream stays retryable.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DeltaPolicy {
    Forward,
    Discard,
}

impl DeltaPolicy {
    pub(crate) fn discards_deltas(self) -> bool {
        matches!(self, Self::Discard)
    }
}

pub(crate) fn parsed_chunk_to_stream_chunk(chunk: &ParsedChunk) -> StreamChunk {
    let delta_tool_call = chunk.tool_calls.as_ref().and_then(|tcs| {
        tcs.first().and_then(|tc| {
            tc.function.as_ref().map(|f| ToolUseBlock {
                call_id: tc.id.clone().unwrap_or_default(),
                tool_name: f.name.clone().unwrap_or_default(),
                input: f
                    .arguments
                    .as_ref()
                    .and_then(|a| serde_json::from_str(a).ok())
                    .unwrap_or(serde_json::Value::Null),
                // Deltas are partial by nature: unparseable-so-far is normal.
                arguments_unparsed: false,
            })
        })
    });

    StreamChunk {
        reset: false,
        delta_text: chunk.content.clone(),
        delta_reasoning: chunk.reasoning.clone(),
        delta_tool_call,
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/llm-client/convert_test.rs"]
mod tests;
