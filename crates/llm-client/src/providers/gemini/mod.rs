use async_trait::async_trait;

use crate::convert::{
    parse_tool_arguments, parsed_chunk_to_stream_chunk, wire_usage_to_usage, DeltaPolicy,
};
use crate::error::{map_api_status_error, map_reqwest_error_raw as map_reqwest_error, LlmError};
use crate::providers::stream_utf8::StreamUtf8Decoder;
use crate::wire_types::ParsedChunk;
use agent_contracts::{LlmProvider, ProviderCapabilities};
use agent_types::{
    AssistantMessage, LlmRequest, LlmResponse, StopReason, StreamChunk, ToolUseBlock,
};

pub(super) mod convert;
mod types;

use convert::{
    build_gemini_request_body, extract_gemini_text, extract_gemini_tool_call_deltas,
    extract_gemini_tool_calls, gemini_usage_to_wire, normalize_model_name,
};
use types::GeminiResponseBody;

/// One spelling shared by every sender and by the redactor's auth-header
/// list: gateways echo request headers back in error responses, and a
/// literal that drifts between the two stops being redacted.
pub(crate) const GEMINI_API_KEY_HEADER: &str = "x-goog-api-key";

pub(crate) struct GeminiProvider {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
    capabilities: ProviderCapabilities,
}

impl GeminiProvider {
    pub(crate) fn new(api_key: String, base_url: String, model: String) -> Self {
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
                max_context_window: crate::provider_registry::ProtocolFamily::Gemini
                    .static_context_window(),
                model_name: model,
            },
        }
    }
}

#[async_trait]
impl LlmProvider for GeminiProvider {
    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        let model_name = normalize_model_name(&self.capabilities.model_name);
        let url = format!("{}/v1beta/{}:generateContent", self.base_url, model_name);
        let mut redactor = crate::error::ErrorRedactor::new(&url, &self.api_key);
        let result = async {
            let body = build_gemini_request_body(request, &self.capabilities.model_name);
            let body_str = serde_json::to_string(&body).unwrap_or_default();

            // The key travels in the x-goog-api-key header, never the URL
            // query: request lines surface in TLS-terminating proxies, server
            // access logs, and reqwest error Display, none of which the
            // redactor can reach.
            let request = self
                .client
                .post(&url)
                .header(GEMINI_API_KEY_HEADER, &self.api_key)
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
            crate::error::record_model_response(status, &headers, &redactor);
            if !status.is_success() {
                let resp_body = response.text().await.unwrap_or_default();
                return Err(map_api_status_error(
                    status,
                    &resp_body,
                    &body_str,
                    Some(&headers),
                ));
            }

            let gemini_response: GeminiResponseBody =
                response.json().await.map_err(map_reqwest_error)?;
            let parts = gemini_response
                .candidates
                .as_ref()
                .and_then(|c| c.first())
                .and_then(|c| c.content.as_ref())
                .map(|c| c.parts.as_slice())
                .unwrap_or(&[]);

            let content = extract_gemini_text(parts);
            let tool_calls = extract_gemini_tool_calls(parts);

            let finish_reason = gemini_response
                .candidates
                .as_ref()
                .and_then(|c| c.first())
                .and_then(|c| c.finish_reason.clone());

            let stop_reason = match finish_reason.as_deref() {
                Some("STOP") => StopReason::EndTurn,
                Some("MAX_TOKENS") => StopReason::MaxTokens,
                _ => StopReason::EndTurn,
            };

            let usage = gemini_response
                .usage_metadata
                .as_ref()
                .map(|u| wire_usage_to_usage(&gemini_usage_to_wire(u)))
                .unwrap_or_default();

            let tool_use_blocks: Vec<ToolUseBlock> = tool_calls
                .unwrap_or_default()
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
                    reasoning_content: None,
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

impl GeminiProvider {
    /// One streamed `streamGenerateContent` call; a discarding `policy` rejects
    /// a truncated stream.
    async fn stream(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
        policy: DeltaPolicy,
    ) -> Result<LlmResponse, LlmError> {
        let started = std::time::Instant::now();
        let model_name = normalize_model_name(&self.capabilities.model_name);
        let url = format!(
            "{}/v1beta/{}:streamGenerateContent?alt=sse",
            self.base_url, model_name
        );
        let mut redactor = crate::error::ErrorRedactor::new(&url, &self.api_key);
        let result = async {
            let body = build_gemini_request_body(request, &self.capabilities.model_name);
            let body_str = serde_json::to_string(&body).unwrap_or_default();

            let request = self
                .client
                .post(&url)
                .header(GEMINI_API_KEY_HEADER, &self.api_key)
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
            let mut full_tool_calls: Vec<crate::wire_types::WireToolCall> = Vec::new();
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

                    let data = line.strip_prefix("data: ").unwrap_or(&line).trim();
                    if data.is_empty() {
                        continue;
                    }
                    if data == "[DONE]" {
                        saw_terminal = true;
                        break 'stream;
                    }

                    let gemini_resp: GeminiResponseBody = match serde_json::from_str(data) {
                        Ok(r) => r,
                        Err(_) => continue,
                    };

                    let parts = gemini_resp
                        .candidates
                        .as_ref()
                        .and_then(|c| c.first())
                        .and_then(|c| c.content.as_ref())
                        .map(|c| c.parts.as_slice())
                        .unwrap_or(&[]);

                    let content = extract_gemini_text(parts);
                    let tool_call_deltas = extract_gemini_tool_call_deltas(parts);

                    if let Some(ref c) = content {
                        full_text.push_str(c);
                    }

                    let finish_reason = gemini_resp
                        .candidates
                        .as_ref()
                        .and_then(|c| c.first())
                        .and_then(|c| c.finish_reason.clone());

                    if let Some(ref r) = finish_reason {
                        saw_terminal = true;
                        final_stop_reason = match r.as_str() {
                            "STOP" => StopReason::EndTurn,
                            "MAX_TOKENS" => StopReason::MaxTokens,
                            _ => StopReason::EndTurn,
                        };
                    }

                    let usage = gemini_resp
                        .usage_metadata
                        .as_ref()
                        .map(gemini_usage_to_wire);
                    if let (Some(wire), Some(metadata)) = (&usage, &gemini_resp.usage_metadata) {
                        final_usage = Some(agent_types::Usage {
                            explicitly_reported: metadata.prompt_token_count.is_some()
                                && metadata.candidates_token_count.is_some()
                                && metadata.total_token_count.is_some(),
                            ..wire_usage_to_usage(wire)
                        });
                    }

                    let parsed = ParsedChunk {
                        content,
                        reasoning: None,
                        finish_reason,
                        usage,
                        tool_calls: tool_call_deltas,
                        kv_transfer_params: None,
                    };

                    super::openai_family::accumulate_tool_call_deltas_pub(
                        &mut full_tool_calls,
                        &parsed,
                    );
                    on_chunk(parsed_chunk_to_stream_chunk(&parsed));
                    if saw_terminal {
                        break 'stream;
                    }
                }
            }

            decoder.finish(&mut buffer);

            if !saw_terminal && policy.discards_deltas() {
                return Err(LlmError::StreamError {
                    message: "stream ended without a finishReason or [DONE]".to_string(),
                });
            }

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
                    reasoning_content: None,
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
}
