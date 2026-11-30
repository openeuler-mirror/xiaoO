use async_trait::async_trait;

use crate::convert::{parse_tool_arguments, parsed_chunk_to_stream_chunk, wire_usage_to_usage};
use crate::error::{
    map_api_status_error, map_reqwest_error_raw as map_reqwest_error, map_serde_error, LlmError,
};
use crate::providers::stream_utf8::StreamUtf8Decoder;
use crate::wire_types::{ParsedChunk, WireToolCallDelta, WireToolCallFunctionDelta, WireUsage};
use agent_contracts::{LlmProvider, ProviderCapabilities};
use agent_types::{
    AssistantMessage, LlmRequest, LlmResponse, ReasoningEffort, StopReason, StreamChunk,
    ToolUseBlock, Usage,
};

mod convert;

use convert::{
    anthropic_messages, anthropic_system_blocks, extract_anthropic_tool_calls,
    to_anthropic_output_format, to_anthropic_tool, to_anthropic_tool_choice,
};

pub(crate) struct AnthropicProvider {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
    capabilities: ProviderCapabilities,
}

impl AnthropicProvider {
    pub(crate) fn new(api_key: String, base_url: String, model: String) -> Self {
        let max_context_window =
            crate::provider_registry::ProtocolFamily::Anthropic.static_context_window();
        Self {
            // No total client timeout; request_policy owns every deadline.
            client: crate::http::with_forced_http1(reqwest::Client::builder())
                .connect_timeout(crate::request_policy::CONNECT_TIMEOUT)
                .danger_accept_invalid_certs(crate::http::tls_verification_disabled())
                .build()
                .unwrap_or_else(crate::http::client_build_failed),
            api_key,
            base_url,
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: true,
                supports_json_mode: true,
                max_context_window,
                model_name: model,
            },
        }
    }

    fn build_body(&self, request: &LlmRequest, stream: bool) -> serde_json::Value {
        let system_blocks = anthropic_system_blocks(&request.messages);
        let mut other_messages = anthropic_messages(&request.messages);

        // Incremental prefix caching over the conversation history: mark the
        // final content block of the last two non-system messages as cache
        // breakpoints. The prompt builder appends the per-turn `<system-reminder>`
        // context as the final message (ephemeral, never persisted), so the
        // breakpoint on the second-to-last message is the one that lands on
        // stable history and yields the cache hit next turn; the one on the
        // tail costs only a small re-write of the reminder itself. Budget:
        // 2 breakpoints here + system breakpoints stays within Anthropic's
        // limit of 4.
        for msg in other_messages.iter_mut().rev().take(2) {
            if let Some(last_block) = msg["content"]
                .as_array_mut()
                .and_then(|blocks| blocks.last_mut())
            {
                last_block["cache_control"] = serde_json::json!({ "type": "ephemeral" });
            }
        }

        let requested_max_tokens = request.max_tokens.unwrap_or(16384);
        let (max_tokens, thinking, output_effort) = anthropic_reasoning_config(
            &self.capabilities.model_name,
            request.reasoning_effort,
            requested_max_tokens,
        );

        let mut body = serde_json::json!({
            "model": self.capabilities.model_name,
            "messages": other_messages,
            "max_tokens": max_tokens,
        });

        if stream {
            body["stream"] = serde_json::json!(true);
        }

        if !system_blocks.is_empty() {
            let block_count = system_blocks.len();
            let blocks: Vec<serde_json::Value> = system_blocks
                .into_iter()
                .enumerate()
                .map(|(idx, text)| {
                    let mut block = serde_json::json!({ "type": "text", "text": text });
                    if block_count == 1 || idx + 1 < block_count {
                        block["cache_control"] = serde_json::json!({ "type": "ephemeral" });
                    }
                    block
                })
                .collect();
            body["system"] = serde_json::json!(blocks);
        }

        if !request.tools.is_empty() {
            body["tools"] = serde_json::json!(request
                .tools
                .iter()
                .map(to_anthropic_tool)
                .collect::<Vec<_>>());
        }

        let wire_tool_choice = crate::convert::tool_choice_to_wire(&request.tool_choice);
        body["tool_choice"] = to_anthropic_tool_choice(&wire_tool_choice);

        let mut output_config = serde_json::Map::new();
        let wire_format = crate::convert::response_format_to_wire(&request.response_format);
        if let Some(ref wf) = wire_format {
            if let Some(output_format) = to_anthropic_output_format(wf) {
                output_config.insert("format".to_string(), output_format);
            }
        }

        if let Some(effort) = output_effort {
            output_config.insert("effort".to_string(), serde_json::json!(effort));
        }
        if !output_config.is_empty() {
            body["output_config"] = serde_json::Value::Object(output_config);
        }

        if let Some(thinking) = thinking {
            body["thinking"] = thinking;
        }

        body
    }
}

pub(crate) fn anthropic_reasoning_config(
    model: &str,
    effort: ReasoningEffort,
    requested_max_tokens: usize,
) -> (usize, Option<serde_json::Value>, Option<&'static str>) {
    if is_claude_fable_5_model(model) || is_claude_sonnet_5_model(model) {
        return match effort {
            // Default follows the provider default by omitting any thinking
            // configuration.
            ReasoningEffort::Default => (requested_max_tokens, None, None),
            ReasoningEffort::Off if is_claude_sonnet_5_model(model) => (
                requested_max_tokens,
                Some(serde_json::json!({ "type": "disabled" })),
                None,
            ),
            // Fable 5 always uses adaptive thinking, so its "off" setting is
            // represented by omitting an unsupported disabled request.
            ReasoningEffort::Off => (requested_max_tokens, None, None),
            ReasoningEffort::High => (
                requested_max_tokens,
                Some(serde_json::json!({ "type": "adaptive" })),
                Some("high"),
            ),
            ReasoningEffort::Max => (
                requested_max_tokens,
                Some(serde_json::json!({ "type": "adaptive" })),
                Some("max"),
            ),
        };
    }

    let (max_tokens, thinking_budget) = anthropic_reasoning_budget(effort, requested_max_tokens);
    let thinking = thinking_budget.map(|budget_tokens| {
        serde_json::json!({
            "type": "enabled",
            "budget_tokens": budget_tokens,
        })
    });
    (max_tokens, thinking, None)
}

fn is_claude_fable_5_model(model: &str) -> bool {
    normalized_model_leaf(model).starts_with("claude-fable-5")
}

fn is_claude_sonnet_5_model(model: &str) -> bool {
    normalized_model_leaf(model).starts_with("claude-sonnet-5")
}

fn normalized_model_leaf(model: &str) -> String {
    model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn anthropic_reasoning_budget(
    effort: ReasoningEffort,
    requested_max_tokens: usize,
) -> (usize, Option<usize>) {
    match effort {
        ReasoningEffort::Default | ReasoningEffort::Off => (requested_max_tokens, None),
        ReasoningEffort::High | ReasoningEffort::Max => {
            let max_tokens = requested_max_tokens.max(2048);
            let divisor = if effort == ReasoningEffort::High {
                4
            } else {
                2
            };
            let cap = if effort == ReasoningEffort::High {
                8192
            } else {
                32768
            };
            let budget = (max_tokens / divisor).clamp(1024, cap).min(max_tokens - 1);
            (max_tokens, Some(budget))
        }
    }
}

fn anthropic_stop_reason(reason: &str) -> StopReason {
    match reason {
        "tool_use" => StopReason::ToolUse,
        "max_tokens" | "model_context_window_exceeded" => StopReason::MaxTokens,
        "refusal" => StopReason::ContentFilter,
        _ => StopReason::EndTurn,
    }
}

fn anthropic_response_text(response: &serde_json::Value) -> Option<String> {
    let content = response["content"].as_array().map(|blocks| {
        blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("")
    });

    content.filter(|text| !text.is_empty()).or_else(|| {
        response["stop_details"]["explanation"]
            .as_str()
            .filter(|explanation| !explanation.is_empty())
            .map(str::to_string)
    })
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        let url = format!("{}/messages", self.base_url);
        let mut redactor = crate::error::ErrorRedactor::new(&url, &self.api_key);
        let result = async {
            let body = self.build_body(request, false);
            let body_str = serde_json::to_string(&body).unwrap_or_default();

            let request = self
                .client
                .post(&url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
                .header("Content-Type", "application/json")
                .json(&body)
                .build()
                .map_err(map_reqwest_error)?;
            redactor.headers(request.headers());
            let response = self
                .client
                .execute(request)
                .await
                .map_err(map_reqwest_error)?;

            let status = response.status();
            let headers = response.headers().clone();
            redactor.headers(&headers);
            let resp_body = response.text().await.unwrap_or_default();

            if !status.is_success() {
                return Err(map_api_status_error(
                    status,
                    &resp_body,
                    &body_str,
                    Some(&headers),
                ));
            }

            let anthropic_response: serde_json::Value =
                serde_json::from_str(&resp_body).map_err(map_serde_error)?;

            let content = anthropic_response_text(&anthropic_response);
            let reasoning_content = anthropic_response["content"].as_array().and_then(|arr| {
                let thinking = arr
                    .iter()
                    .filter_map(|c| c["thinking"].as_str())
                    .collect::<Vec<_>>()
                    .join("");
                (!thinking.is_empty()).then_some(thinking)
            });
            let tool_calls = extract_anthropic_tool_calls(&anthropic_response["content"]);

            let usage = anthropic_usage(&anthropic_response["usage"]);

            let finish_reason = anthropic_response["stop_reason"]
                .as_str()
                .unwrap_or("end_turn");
            let stop_reason = anthropic_stop_reason(finish_reason);

            let tool_use_blocks: Vec<ToolUseBlock> = tool_calls
                .iter()
                .map(|tc| ToolUseBlock {
                    call_id: tc.id.clone(),
                    tool_name: tc.function.name.clone(),
                    input: parse_tool_arguments(&tc.function.arguments),
                })
                .collect();

            Ok(LlmResponse {
                message: AssistantMessage {
                    text: if matches!(stop_reason, StopReason::MaxTokens)
                        || tool_use_blocks.is_empty()
                    {
                        content
                    } else {
                        None
                    },
                    reasoning_content,
                    tool_calls: tool_use_blocks,
                    usage,
                    stop_reason,
                },
                kv_cache_chunk_hashes: vec![],
            })
        }
        .await;
        redactor.error_result(result)
    }

    async fn complete_stream(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        let started = std::time::Instant::now();
        let url = format!("{}/messages", self.base_url);
        let mut redactor = crate::error::ErrorRedactor::new(&url, &self.api_key);
        let result = async {
            let body = self.build_body(request, true);
            let body_str = serde_json::to_string(&body).unwrap_or_default();

            let request = self
                .client
                .post(&url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
                .header("Content-Type", "application/json")
                .json(&body)
                .build()
                .map_err(map_reqwest_error)?;
            redactor.headers(request.headers());
            let response = crate::request_policy::execute_stream_request(
                &self.client,
                request,
                map_reqwest_error,
            )
            .await?;

            let status = response.status();
            let headers = response.headers().clone();
            redactor.headers(&headers);
            if !status.is_success() {
                let error_body =
                    crate::request_policy::read_error_body_with_deadline(response).await?;
                return Err(map_api_status_error(
                    status,
                    &error_body,
                    &body_str,
                    Some(&headers),
                ));
            }

            let content_type = headers
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !content_type.to_lowercase().starts_with("text/event-stream") {
                let full_response =
                    crate::request_policy::read_error_body_with_deadline(response).await?;
                return Err(crate::error::map_protocol_mismatch(
                    &url,
                    &redactor,
                    status.as_u16(),
                    &headers,
                    format!("unexpected content type: {}", content_type),
                    started,
                    &full_response,
                ));
            }

            let mut full_text = String::new();
            let mut full_reasoning = String::new();
            let mut full_tool_calls: Vec<crate::wire_types::WireToolCall> = Vec::new();
            let mut final_usage = None;
            let mut final_stop_reason = StopReason::EndTurn;

            let mut decoder = StreamUtf8Decoder::default();
            let mut buffer = String::new();
            let mut byte_stream = response.bytes_stream();
            let mut bytes_received: usize = 0;
            // Per-stream event_type state. Scoped locally so concurrent streams
            // on the same shared provider don't race on a shared Mutex.
            let mut current_event: Option<String> = None;

            loop {
                let chunk_result = match crate::request_policy::next_stream_chunk(
                    &mut byte_stream,
                    bytes_received,
                )
                .await?
                {
                    Some(result) => result,
                    None => break,
                };
                let bytes = chunk_result.map_err(|e| {
                    crate::error::map_stream_read_error(
                        &url,
                        &redactor,
                        status.as_u16(),
                        &headers,
                        &e,
                        started,
                        bytes_received,
                        &buffer,
                    )
                })?;
                bytes_received += bytes.len();
                decoder.push(&bytes, &mut buffer);

                // Cursor-based SSE scanning: find each '\n' without rebuilding
                // the buffer per line; drain the consumed prefix in place.
                let mut start = 0;
                while let Some(relative) = buffer[start..].find('\n') {
                    let pos = start + relative;
                    let line = &buffer[start..pos];
                    start = pos + 1;

                    if line.is_empty() {
                        continue;
                    }

                    if let Some(parsed) =
                        Self::parse_anthropic_stream_line(&mut current_event, line)?
                    {
                        if let Some(ref content) = parsed.content {
                            full_text.push_str(content);
                        }
                        if let Some(ref reasoning) = parsed.reasoning {
                            full_reasoning.push_str(reasoning);
                        }
                        if let Some(ref usage) = parsed.usage {
                            final_usage =
                                Some(merge_usage(final_usage.take(), wire_usage_to_usage(usage)));
                        }
                        if let Some(ref reason) = parsed.finish_reason {
                            final_stop_reason = anthropic_stop_reason(reason);
                        }
                        super::openai_family::accumulate_tool_call_deltas_pub(
                            &mut full_tool_calls,
                            &parsed,
                        );

                        let stream_chunk = parsed_chunk_to_stream_chunk(&parsed);
                        on_chunk(stream_chunk);
                    }
                }
                // Drop the consumed prefix in place; no per-line allocation.
                if start > 0 {
                    buffer.drain(..start);
                }
            }

            decoder.finish(&mut buffer);

            let tool_use_blocks: Vec<ToolUseBlock> = full_tool_calls
                .iter()
                .map(|tc| ToolUseBlock {
                    call_id: tc.id.clone(),
                    tool_name: tc.function.name.clone(),
                    input: parse_tool_arguments(&tc.function.arguments),
                })
                .collect();

            Ok(LlmResponse {
                message: AssistantMessage {
                    text: if full_text.is_empty() {
                        None
                    } else {
                        Some(full_text)
                    },
                    reasoning_content: if full_reasoning.is_empty() {
                        None
                    } else {
                        Some(full_reasoning)
                    },
                    tool_calls: tool_use_blocks,
                    usage: final_usage.unwrap_or_default(),
                    stop_reason: final_stop_reason,
                },
                kv_cache_chunk_hashes: vec![],
            })
        }
        .await;
        redactor.error_result(result)
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

impl AnthropicProvider {
    /// Parses one SSE line, using `current_event` to remember the last
    /// `event:` line so subsequent `data:` lines can dispatch on the event
    /// type. State is caller-supplied (a local in `complete_stream`) so
    /// concurrent streams on the same shared provider don't race.
    fn parse_anthropic_stream_line(
        current_event: &mut Option<String>,
        line: &str,
    ) -> Result<Option<ParsedChunk>, LlmError> {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(event_type) = line.strip_prefix("event: ") {
            *current_event = Some(event_type.to_string());
            return Ok(Some(ParsedChunk::default()));
        }

        let data = match line.strip_prefix("data: ") {
            Some(d) => d,
            None => return Ok(Some(ParsedChunk::default())),
        };

        let json: serde_json::Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => return Ok(Some(ParsedChunk::default())),
        };

        // Clone the event_type out to release the borrow on `current_event`
        // before the match below.
        let event_type = current_event.clone();

        match event_type.as_deref() {
            Some("message_start") => {
                let input_tokens = json["message"]["usage"]["input_tokens"]
                    .as_u64()
                    .or_else(|| json["usage"]["input_tokens"].as_u64())
                    .map(|t| t as u32);
                let usage_val = json
                    .get("message")
                    .and_then(|m| m.get("usage"))
                    .unwrap_or(&json["usage"]);
                let normalized = anthropic_usage(usage_val);
                let usage = input_tokens.map(|_| WireUsage {
                    prompt_tokens: normalized.prompt_tokens as u32,
                    completion_tokens: normalized.completion_tokens as u32,
                    total_tokens: normalized.total_tokens as u32,
                    prompt_tokens_details: Some(
                        crate::wire_types::response::WirePromptTokensDetails {
                            cached_tokens: usage_val["cache_read_input_tokens"]
                                .as_u64()
                                .unwrap_or(0) as u32,
                            cache_write_tokens: usage_val["cache_creation_input_tokens"]
                                .as_u64()
                                .unwrap_or(0)
                                as u32,
                        },
                    ),
                    completion_tokens_details: None,
                });
                Ok(Some(ParsedChunk {
                    content: None,
                    reasoning: None,
                    finish_reason: None,
                    usage,
                    tool_calls: None,
                    kv_transfer_params: None,
                }))
            }
            Some("content_block_delta") => {
                let delta_type = json["delta"]["type"].as_str();
                let text = json["delta"]["text"].as_str().map(|s| s.to_string());
                let reasoning = json["delta"]["thinking"].as_str().map(|s| s.to_string());
                let tool_calls = if delta_type == Some("input_json_delta") {
                    Some(vec![WireToolCallDelta {
                        index: json["index"].as_u64().unwrap_or(0) as u32,
                        id: None,
                        call_type: Some("function".to_string()),
                        function: Some(WireToolCallFunctionDelta {
                            name: None,
                            arguments: json["delta"]["partial_json"]
                                .as_str()
                                .map(|s| s.to_string()),
                        }),
                    }])
                } else {
                    None
                };
                Ok(Some(ParsedChunk {
                    content: text,
                    reasoning,
                    finish_reason: None,
                    usage: None,
                    tool_calls,
                    kv_transfer_params: None,
                }))
            }
            Some("content_block_start") => {
                if json["content_block"]["type"].as_str() == Some("tool_use") {
                    Ok(Some(ParsedChunk {
                        content: None,
                        reasoning: None,
                        finish_reason: None,
                        usage: None,
                        tool_calls: Some(vec![WireToolCallDelta {
                            index: json["index"].as_u64().unwrap_or(0) as u32,
                            id: json["content_block"]["id"].as_str().map(|s| s.to_string()),
                            call_type: Some("function".to_string()),
                            function: Some(WireToolCallFunctionDelta {
                                name: json["content_block"]["name"]
                                    .as_str()
                                    .map(|s| s.to_string()),
                                arguments: None,
                            }),
                        }]),
                        kv_transfer_params: None,
                    }))
                } else {
                    Ok(Some(ParsedChunk::default()))
                }
            }
            Some("content_block_stop") => Ok(Some(ParsedChunk::default())),
            Some("message_delta") => {
                let stop_reason = json["delta"]["stop_reason"].as_str().map(|s| s.to_string());
                let output_tokens = json["usage"]["output_tokens"].as_u64().map(|t| t as u32);
                let usage = output_tokens.map(|t| WireUsage {
                    prompt_tokens: 0,
                    completion_tokens: t,
                    total_tokens: t,
                    prompt_tokens_details: None,
                    completion_tokens_details: None,
                });
                Ok(Some(ParsedChunk {
                    content: None,
                    reasoning: None,
                    finish_reason: stop_reason,
                    usage,
                    tool_calls: None,
                    kv_transfer_params: None,
                }))
            }
            Some("message_stop") => Ok(None),
            _ => Ok(Some(ParsedChunk::default())),
        }
    }
}

fn anthropic_usage(value: &serde_json::Value) -> Usage {
    let cached_tokens = value["cache_read_input_tokens"].as_u64().unwrap_or(0) as usize;
    let cache_write_tokens = value["cache_creation_input_tokens"].as_u64().unwrap_or(0) as usize;
    let prompt_tokens =
        value["input_tokens"].as_u64().unwrap_or(0) as usize + cached_tokens + cache_write_tokens;
    let completion_tokens = value["output_tokens"].as_u64().unwrap_or(0) as usize;
    Usage {
        prompt_tokens,
        completion_tokens,
        // Anthropic's `output_tokens` includes thinking tokens but the API
        // reports no breakdown, so reasoning stays zero here.
        reasoning_tokens: 0,
        total_tokens: prompt_tokens + completion_tokens,
        cached_tokens,
        cache_write_tokens,
        ..Usage::default()
    }
}

fn merge_usage(existing: Option<Usage>, incoming: Usage) -> Usage {
    let mut merged = existing.unwrap_or_default();
    merged.prompt_tokens = merged.prompt_tokens.max(incoming.prompt_tokens);
    merged.completion_tokens = merged.completion_tokens.max(incoming.completion_tokens);
    merged.cached_tokens = merged.cached_tokens.max(incoming.cached_tokens);
    merged.cache_write_tokens = merged.cache_write_tokens.max(incoming.cache_write_tokens);
    merged.reasoning_tokens = merged.reasoning_tokens.max(incoming.reasoning_tokens);
    merged.total_tokens = merged.prompt_tokens + merged.completion_tokens;
    merged
}

#[cfg(test)]
#[path = "../../../../../tests/unit/llm-client/providers/anthropic_test.rs"]
mod tests;
