use async_trait::async_trait;

use super::openai_family::parse_openai_family_stream_line;
use crate::convert::{
    chat_messages_to_wire, parsed_chunk_to_stream_chunk, wire_usage_to_usage, DeltaPolicy,
};
use crate::error::{
    map_api_status_error, map_reqwest_error_raw as map_reqwest_error, map_serde_error, LlmError,
};
use crate::providers::stream_utf8::StreamUtf8Decoder;
use crate::wire_types::{ParsedChunk, WireUsage};
use agent_contracts::{LlmProvider, ProviderCapabilities};
use agent_types::{AssistantMessage, LlmRequest, LlmResponse, StopReason, StreamChunk, Usage};

pub(crate) struct OllamaProvider {
    client: reqwest::Client,
    base_url: String,
    capabilities: ProviderCapabilities,
    explicit_output_limit: bool,
}

impl OllamaProvider {
    pub(crate) fn new(base_url: String, model: String) -> Self {
        Self {
            // No total client timeout; request_policy owns every deadline.
            client: crate::http::with_forced_http1(reqwest::Client::builder())
                .connect_timeout(crate::request_policy::CONNECT_TIMEOUT)
                .danger_accept_invalid_certs(crate::http::tls_verification_disabled())
                .build()
                .unwrap_or_else(crate::http::client_build_failed),
            base_url,
            explicit_output_limit: false,
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: true,
                supports_json_mode: true,
                max_context_window: crate::provider_registry::ProtocolFamily::Ollama
                    .static_context_window(),
                model_name: model,
            },
        }
    }

    pub(crate) fn with_explicit_output_limit(mut self, enabled: bool) -> Self {
        self.explicit_output_limit = enabled;
        self
    }

    fn build_ollama_body(&self, request: &LlmRequest, stream: bool) -> serde_json::Value {
        let wire_messages = chat_messages_to_wire(&request.messages);

        let mut body = serde_json::json!({
            "model": self.capabilities.model_name,
            "messages": wire_messages,
            "stream": stream,
        });

        if self.explicit_output_limit {
            if let Some(max_tokens) = request.max_tokens {
                body["options"] = serde_json::json!({ "num_predict": max_tokens });
            }
        }

        let wire_format = crate::convert::response_format_to_wire(&request.response_format);
        if let Some(ref wf) = wire_format {
            match wf.format_type.as_str() {
                "json_object" => {
                    body["format"] = serde_json::json!("json");
                }
                "json_schema" => {
                    if let Some(ref schema_def) = wf.json_schema {
                        body["format"] = schema_def.schema.clone();
                    } else {
                        body["format"] = serde_json::json!("json");
                    }
                }
                _ => {}
            }
        }

        if !request.tools.is_empty() {
            let wire_tools: Vec<_> = request
                .tools
                .iter()
                .map(crate::convert::tool_to_wire)
                .collect();
            body["tools"] = serde_json::json!(wire_tools);
        }

        body
    }
}

#[async_trait]
impl LlmProvider for OllamaProvider {
    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        let url = format!("{}/api/chat", self.base_url);
        let mut redactor = crate::error::ErrorRedactor::new(&url, "");
        let result = async {
            let body = self.build_ollama_body(request, false);
            let body_str = serde_json::to_string(&body).unwrap_or_default();

            let request = self
                .client
                .post(&url)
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
            if !status.is_success() {
                let headers = response.headers().clone();
                redactor.headers(&headers);
                crate::error::record_model_response(status, &headers, &redactor);
                let resp_body = response.text().await.unwrap_or_default();
                return Err(map_api_status_error(
                    status,
                    &resp_body,
                    &body_str,
                    Some(&headers),
                ));
            }

            let ollama_response: serde_json::Value =
                response.json().await.map_err(map_reqwest_error)?;
            let content = ollama_response["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let usage = usage_from_ollama_json(&ollama_response);
            let stop_reason = stop_reason_from_ollama_json(&ollama_response);

            Ok(LlmResponse {
                message: AssistantMessage {
                    text: Some(content),
                    reasoning_content: None,
                    tool_calls: vec![],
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
        self.stream(request, on_chunk, DeltaPolicy::Forward).await
    }

    async fn complete_stream_discarding_deltas(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        self.stream(request, on_chunk, DeltaPolicy::Discard).await
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

impl OllamaProvider {
    /// One streamed `/api/chat` call; a discarding `policy` rejects a truncated
    /// stream.
    async fn stream(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
        policy: DeltaPolicy,
    ) -> Result<LlmResponse, LlmError> {
        let started = std::time::Instant::now();
        let url = format!("{}/api/chat", self.base_url);
        let mut redactor = crate::error::ErrorRedactor::new(&url, "");
        let result = async {
            let body = self.build_ollama_body(request, true);
            let body_str = serde_json::to_string(&body).unwrap_or_default();

            let request = self
                .client
                .post(&url)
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
            crate::error::record_model_response(status, &headers, &redactor);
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

            let mut full_text = String::new();
            let mut final_usage = None;
            let mut final_stop_reason = StopReason::EndTurn;
            let mut saw_terminal = false;

            let mut decoder = StreamUtf8Decoder::default();
            let mut buffer = String::new();
            let mut byte_stream = response.bytes_stream();
            let mut bytes_received: usize = 0;

            'stream: loop {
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

                while let Some(pos) = buffer.find('\n') {
                    let line = buffer[..pos].to_string();
                    buffer = buffer[pos + 1..].to_string();
                    if line.is_empty() {
                        continue;
                    }

                    // Only the native dialect ends the read at its `done: true`
                    // chunk; the compatible one may still send a usage-only chunk.
                    let native_dialect = {
                        let trimmed = line.trim();
                        !(trimmed.starts_with("data:") || trimmed == "[DONE]")
                    };

                    match parse_ollama_stream_line(&line)? {
                        Some(parsed) => {
                            if let Some(ref content) = parsed.content {
                                full_text.push_str(content);
                            }
                            if let Some(ref usage) = parsed.usage {
                                // A usage frame arrived, so the counts are reported.
                                final_usage = Some(Usage {
                                    explicitly_reported: true,
                                    ..wire_usage_to_usage(usage)
                                });
                            }
                            if let Some(ref reason) = parsed.finish_reason {
                                saw_terminal = true;
                                final_stop_reason = match reason.as_str() {
                                    "stop" | "end_turn" => StopReason::EndTurn,
                                    "length" | "max_tokens" => StopReason::MaxTokens,
                                    _ => StopReason::EndTurn,
                                };
                            }
                            on_chunk(parsed_chunk_to_stream_chunk(&parsed));
                            if saw_terminal && native_dialect {
                                break 'stream;
                            }
                        }
                        // `[DONE]` from the OpenAI-compatible dialect.
                        None => {
                            saw_terminal = true;
                            break 'stream;
                        }
                    }
                }
            }

            decoder.finish(&mut buffer);

            if !saw_terminal && policy.discards_deltas() {
                return Err(LlmError::StreamError {
                    message: "stream ended without a done chunk or [DONE]".to_string(),
                });
            }

            Ok(LlmResponse {
                message: AssistantMessage {
                    text: if full_text.is_empty() {
                        None
                    } else {
                        Some(full_text)
                    },
                    reasoning_content: None,
                    tool_calls: vec![],
                    usage: final_usage.unwrap_or_default(),
                    stop_reason: final_stop_reason,
                },
                kv_cache_chunk_hashes: vec![],
            })
        }
        .await;
        redactor.error_result(result)
    }
}

fn usage_from_ollama_json(json: &serde_json::Value) -> Usage {
    let prompt_tokens = json["prompt_eval_count"].as_u64().unwrap_or(0) as usize;
    let completion_tokens = json["eval_count"].as_u64().unwrap_or(0) as usize;
    Usage {
        cache_write_tokens: 0,
        prompt_tokens,
        completion_tokens,
        // Ollama's `eval_count` includes thinking tokens but reports no
        // breakdown, so reasoning stays zero here.
        reasoning_tokens: 0,
        total_tokens: prompt_tokens + completion_tokens,
        cached_tokens: 0,
        // A response without both counts carries no usage at all.
        explicitly_reported: json["prompt_eval_count"].is_u64() && json["eval_count"].is_u64(),
    }
}

fn stop_reason_from_ollama_json(json: &serde_json::Value) -> StopReason {
    match json["done_reason"].as_str() {
        Some("length") => StopReason::MaxTokens,
        Some("stop") | Some("end_turn") | None => StopReason::EndTurn,
        _ => StopReason::EndTurn,
    }
}

fn parse_ollama_stream_line(line: &str) -> Result<Option<ParsedChunk>, LlmError> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(Some(ParsedChunk::default()));
    }

    if line.starts_with("data:") || line == "[DONE]" {
        return parse_openai_family_stream_line(line);
    }

    let json: serde_json::Value = serde_json::from_str(line).map_err(map_serde_error)?;
    let content = json["message"]["content"].as_str().map(|s| s.to_string());
    let usage = {
        let usage = usage_from_ollama_json(&json);
        if usage.total_tokens == 0 {
            None
        } else {
            Some(WireUsage {
                prompt_tokens: usage.prompt_tokens as u32,
                completion_tokens: usage.completion_tokens as u32,
                total_tokens: usage.total_tokens as u32,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            })
        }
    };
    let finish_reason = json["done"]
        .as_bool()
        .filter(|done| *done)
        .map(|_| json["done_reason"].as_str().unwrap_or("stop").to_string());

    Ok(Some(ParsedChunk {
        content,
        reasoning: None,
        finish_reason,
        usage,
        tool_calls: None,
        kv_transfer_params: None,
    }))
}

#[cfg(test)]
#[path = "../../../../tests/unit/llm-client/providers/ollama_test.rs"]
mod tests;
