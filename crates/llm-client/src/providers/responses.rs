use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use agent_contracts::{LlmProvider, ProviderCapabilities};
use agent_types::{
    AssistantMessage, ChatMessage, ContentBlock, LlmError, LlmRequest, LlmResponse, MessageRole,
    ReasoningEffort, ResponseFormat, StopReason, StreamChunk, ToolChoice, ToolUseBlock, Usage,
};
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use reqwest::{header::HeaderMap, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponsesContinuation {
    domain: String,
    entries: Vec<ContinuationEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinuationEntry {
    call_id: String,
    message_hash: String,
    items: Vec<ReasoningItem>,
    tag: [u8; 32],
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReasoningItem {
    id: String,
    encrypted_content: String,
    before_tool: usize,
}

#[derive(Clone)]
pub struct ResponsesState {
    domain: String,
    signing_key: [u8; 32],
    entries: Arc<Mutex<HashMap<String, ContinuationEntry>>>,
}

impl ResponsesState {
    pub fn snapshot(&self) -> Option<ResponsesContinuation> {
        let mut entries: Vec<_> = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .cloned()
            .collect();
        entries.sort_by(|a, b| a.call_id.cmp(&b.call_id));
        (!entries.is_empty()).then(|| ResponsesContinuation {
            domain: self.domain.clone(),
            entries,
        })
    }

    pub fn restore(&self, snapshot: Option<ResponsesContinuation>) -> Result<(), LlmError> {
        let entries = match snapshot {
            Some(snapshot) if snapshot.domain == self.domain => snapshot.entries,
            Some(_) => {
                return Err(LlmError::ConfigError(
                    "Responses continuation domain mismatch".into(),
                ))
            }
            None => Vec::new(),
        };
        for entry in &entries {
            self.verify(entry)?;
        }
        *self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = entries
            .into_iter()
            .map(|entry| (entry.call_id.clone(), entry))
            .collect();
        Ok(())
    }

    /// Migrate a snapshot into a newly resolved model with the same domain.
    pub fn restore_compatible(&self, snapshot: ResponsesContinuation) -> Result<(), LlmError> {
        if snapshot.domain == self.domain {
            self.restore(Some(snapshot))?;
        }
        Ok(())
    }

    pub fn prune(&self, messages: &[ChatMessage]) {
        let present: HashMap<_, _> = messages.iter().filter_map(message_identity).collect();
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|id, entry| present.get(id.as_str()) == Some(&entry.message_hash));
    }

    fn items(&self, message: &ChatMessage) -> Result<Vec<ReasoningItem>, LlmError> {
        let Some((call_id, hash)) = message_identity(message) else {
            return Ok(Vec::new());
        };
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(entry) = entries
            .get(call_id)
            .filter(|entry| entry.message_hash == hash)
        else {
            return Ok(Vec::new());
        };
        self.verify(entry)?;
        Ok(entry.items.clone())
    }

    fn authenticator(&self, entry: &ContinuationEntry) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.signing_key).expect("valid HMAC key");
        let payload = serde_json::to_vec(&(
            &self.domain,
            &entry.call_id,
            &entry.message_hash,
            &entry.items,
        ))
        .expect("serializable continuation entry");
        mac.update(&payload);
        mac
    }

    fn verify(&self, entry: &ContinuationEntry) -> Result<(), LlmError> {
        self.authenticator(entry)
            .verify_slice(&entry.tag)
            .map_err(|_| malformed())
    }

    fn record(
        &self,
        message: &AssistantMessage,
        items: Vec<ReasoningItem>,
    ) -> Result<(), LlmError> {
        let Some(first) = message.tool_calls.first().filter(|_| !items.is_empty()) else {
            return Ok(());
        };
        let mut blocks = Vec::new();
        if let Some(text) = &message.text {
            blocks.push(ContentBlock::Text { text: text.clone() });
        }
        blocks.extend(message.tool_calls.iter().map(|call| ContentBlock::ToolUse {
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            input: call.input.clone(),
        }));
        let mut entry = ContinuationEntry {
            call_id: first.call_id.clone(),
            message_hash: message_hash(&blocks, message.reasoning_content.as_deref()),
            items,
            tag: [0; 32],
        };
        if validate_entry(&entry).is_err() {
            tracing::warn!("Skipping invalid Responses continuation");
            return Ok(());
        }
        entry.tag = self.authenticator(&entry).finalize().into_bytes().into();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match entries.entry(entry.call_id.clone()) {
            Entry::Occupied(_) => tracing::warn!("Skipping duplicate Responses continuation"),
            Entry::Vacant(slot) => {
                slot.insert(entry);
            }
        }
        Ok(())
    }
}

impl ResponsesContinuation {
    pub fn validate(&self, messages: &[ChatMessage]) -> Result<(), LlmError> {
        let mut present = HashMap::new();
        let mut duplicates = HashSet::new();
        for (id, hash) in messages.iter().filter_map(message_identity) {
            if present.insert(id, hash).is_some() {
                duplicates.insert(id);
            }
        }
        let mut attached = HashSet::new();
        if self.entries.is_empty() {
            return Err(malformed());
        }
        for entry in &self.entries {
            validate_entry(entry)?;
            if !attached.insert(&entry.call_id)
                || duplicates.contains(entry.call_id.as_str())
                || present.get(entry.call_id.as_str()) != Some(&entry.message_hash)
            {
                return Err(malformed());
            }
        }
        Ok(())
    }
}

fn validate_entry(entry: &ContinuationEntry) -> Result<(), LlmError> {
    if entry.call_id.is_empty()
        || entry.call_id.len() > 256
        || entry.items.is_empty()
        || entry.items.len() > 32
        || !entry.items.is_sorted_by_key(|item| item.before_tool)
        || entry.items.iter().any(|item| {
            item.id.is_empty()
                || item.id.len() > 256
                || item.encrypted_content.is_empty()
                || item.encrypted_content.len() > 256 * 1024
        })
    {
        return Err(malformed());
    }
    Ok(())
}

fn message_identity(message: &ChatMessage) -> Option<(&str, String)> {
    if message.role != MessageRole::Assistant {
        return None;
    }
    let id = message.blocks.iter().find_map(|block| match block {
        ContentBlock::ToolUse { call_id, .. } => Some(call_id.as_str()),
        _ => None,
    })?;
    Some((
        id,
        message_hash(&message.blocks, message.reasoning_content.as_deref()),
    ))
}

fn message_hash(blocks: &[ContentBlock], reasoning: Option<&str>) -> String {
    let data = serde_json::to_vec(&(blocks, reasoning)).expect("serializable assistant message");
    format!("{:x}", Sha256::digest(data))
}

pub(crate) struct ResponsesProvider {
    client: reqwest::Client,
    endpoint: Url,
    key: String,
    headers: HeaderMap,
    caps: ProviderCapabilities,
    state: ResponsesState,
}

impl ResponsesProvider {
    pub(crate) fn new(
        base: &str,
        model: String,
        key: String,
        headers: HeaderMap,
    ) -> Result<Self, LlmError> {
        let mut endpoint = Url::parse(base).map_err(|_| route_error())?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || key.is_empty()
            || headers.contains_key("host")
            || headers.contains_key("authorization")
        {
            return Err(route_error());
        }
        let path = endpoint.path().trim_end_matches('/');
        if !path.ends_with("/responses") {
            let path = format!("{path}/responses");
            endpoint.set_path(&path);
        }
        let mut domain =
            Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
        domain.update(b"xiaoo-responses-continuation-v1\0");
        domain.update(endpoint.as_str().as_bytes());
        domain.update(b"\0");
        domain.update(model.as_bytes());
        let mut signing_key =
            Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
        signing_key.update(b"xiaoo-responses-entry-key-v1");
        let state = ResponsesState {
            domain: format!("{:x}", domain.finalize().into_bytes()),
            signing_key: signing_key.finalize().into_bytes().into(),
            entries: Default::default(),
        };
        let client = crate::http::with_forced_http1(reqwest::Client::builder())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| route_error())?;
        Ok(Self {
            client,
            endpoint,
            key,
            headers,
            state,
            caps: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: true,
                supports_json_mode: true,
                max_context_window: 128_000,
                model_name: model,
            },
        })
    }

    pub(crate) fn state(&self) -> ResponsesState {
        self.state.clone()
    }

    fn body(&self, request: &LlmRequest, stream: bool) -> Result<Value, LlmError> {
        let mut input = Vec::new();
        for kept in crate::convert::kept_messages(&request.messages) {
            let message = kept.message;
            let mut reasoning = self.state.items(message)?.into_iter().peekable();
            let mut tool_index = 0;
            let role = match message.role {
                MessageRole::System => "system",
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::Tool => "tool",
            };
            for block in &message.blocks {
                if matches!(block, ContentBlock::ToolUse { .. }) {
                    while reasoning
                        .peek()
                        .is_some_and(|item| item.before_tool == tool_index)
                    {
                        input.extend(reasoning.next().map(reasoning_input));
                    }
                    tool_index += 1;
                }
                input.push(match block {
                    ContentBlock::Text { text } => json!({"role":role,"content":text}),
                    ContentBlock::ToolUse { call_id, tool_name, input } => {
                        let args = if input.is_null() { "{}".to_owned() } else { input.to_string() };
                        json!({"type":"function_call","call_id":call_id,"name":tool_name,"arguments":args})
                    }
                    ContentBlock::ToolResult { call_id, output, .. } =>
                        json!({"type":"function_call_output","call_id":call_id,"output":output}),
                    ContentBlock::Image { .. } | ContentBlock::Document { .. } =>
                        return Err(LlmError::ConfigError("Responses requires text or tool messages".into())),
                });
            }
            for item in reasoning {
                if item.before_tool != tool_index {
                    return Err(malformed());
                }
                input.push(reasoning_input(item));
            }
        }
        let mut body = json!({
            "model":self.caps.model_name, "store":false, "stream":stream, "input":input,
            "include":["reasoning.encrypted_content"]
        });
        if let Some(tokens) = request.max_tokens {
            body["max_output_tokens"] = json!(tokens);
        }
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        }
        match request.reasoning_effort {
            ReasoningEffort::Default => (),
            ReasoningEffort::Off => body["reasoning"] = json!({"effort":"none"}),
            ReasoningEffort::High => body["reasoning"] = json!({"effort":"high","summary":"auto"}),
            ReasoningEffort::Max => body["reasoning"] = json!({"effort":"xhigh","summary":"auto"}),
        }
        if !request.tools.is_empty() {
            body["tools"] = json!(request
                .tools
                .iter()
                .map(|tool| json!({
                    "type":"function","name":tool.name,"description":tool.description,
                    "parameters":tool.parameters,"strict":false
                }))
                .collect::<Vec<_>>());
            body["tool_choice"] = match &request.tool_choice {
                ToolChoice::Auto => json!("auto"),
                ToolChoice::None => json!("none"),
                ToolChoice::Required => json!("required"),
                ToolChoice::Specific(name) => json!({"type":"function","name":name}),
            };
        }
        match &request.response_format {
            ResponseFormat::Text => (),
            ResponseFormat::JsonObject => body["text"] = json!({"format":{"type":"json_object"}}),
            ResponseFormat::JsonSchema { name, schema } => {
                body["text"] = json!({"format":{"type":"json_schema","name":name,"schema":schema}});
            }
        }
        Ok(body)
    }

    fn build_request(
        &self,
        request: &LlmRequest,
        stream: bool,
    ) -> Result<reqwest::Request, LlmError> {
        self.client
            .post(self.endpoint.clone())
            .headers(self.headers.clone())
            .bearer_auth(&self.key)
            .json(&self.body(request, stream)?)
            .build()
            .map_err(send_error)
    }

    fn classify(&self, response: reqwest::Response) -> Result<reqwest::Response, LlmError> {
        let mut redactor = crate::error::ErrorRedactor::new(self.endpoint.as_str(), &self.key);
        redactor.headers(&self.headers);
        redactor.headers(response.headers());
        crate::error::record_model_response(response.status(), response.headers(), &redactor);
        match response.status() {
            status if status.is_success() => Ok(response),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(LlmError::AuthError {
                message: "Responses authentication failed".into(),
            }),
            StatusCode::NOT_FOUND => Err(LlmError::ModelNotFound {
                model: self.caps.model_name.clone(),
            }),
            status @ StatusCode::TOO_MANY_REQUESTS => Err(LlmError::RateLimited {
                retry_after_ms: 0,
                message: "Responses rate limit".into(),
                response_status: Some(status.as_u16()),
            }),
            status => Err(LlmError::ApiError(format!(
                "HTTP {} Responses request failed",
                status.as_u16()
            ))),
        }
    }

    async fn send(&self, request: &LlmRequest) -> Result<reqwest::Response, LlmError> {
        let response = self
            .client
            .execute(self.build_request(request, false)?)
            .await
            .map_err(send_error)?;
        self.classify(response)
    }

    /// Streaming head under the shared first-chunk deadline.
    async fn send_stream(&self, request: &LlmRequest) -> Result<reqwest::Response, LlmError> {
        let response = crate::request_policy::execute_stream_request(
            &self.client,
            self.build_request(request, true)?,
            send_error,
        )
        .await?;
        self.classify(response)
    }

    fn parse(&self, reply: Value) -> Result<LlmResponse, LlmError> {
        let status = reply["status"].as_str().ok_or_else(malformed)?;
        if !matches!(status, "completed" | "incomplete") {
            return Err(LlmError::ApiError("Responses request failed".into()));
        }
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut calls = Vec::new();
        let mut items = Vec::new();
        let mut refused = false;
        for item in reply["output"].as_array().ok_or_else(malformed)? {
            match item["type"].as_str() {
                Some("message") => {
                    for block in item["content"].as_array().ok_or_else(malformed)? {
                        match block["type"].as_str() {
                            Some("output_text") => text.push_str(field(block, "text")?),
                            Some("refusal") => {
                                refused = true;
                                text.push_str(field(block, "refusal")?);
                            }
                            _ => return Err(malformed()),
                        }
                    }
                }
                Some("function_call") if status == "incomplete" => {}
                Some("function_call") => {
                    let call_id = field(item, "call_id")?;
                    let tool_name = field(item, "name")?;
                    if call_id.is_empty()
                        || tool_name.is_empty()
                        || calls
                            .iter()
                            .any(|call: &ToolUseBlock| call.call_id == call_id)
                    {
                        return Err(malformed());
                    }
                    calls.push(ToolUseBlock {
                        call_id: call_id.to_owned(),
                        tool_name: tool_name.to_owned(),
                        input: serde_json::from_str(field(item, "arguments")?)
                            .map_err(|_| malformed())?,
                        arguments_unparsed: false,
                    });
                }
                Some("reasoning") => {
                    if let Some(summary) = item["summary"].as_array() {
                        for part in summary {
                            reasoning.push_str(field(part, "text")?);
                        }
                    }
                    if let Some(ciphertext) = item["encrypted_content"].as_str() {
                        items.push(ReasoningItem {
                            id: item["id"].as_str().unwrap_or_default().to_owned(),
                            encrypted_content: ciphertext.to_owned(),
                            before_tool: calls.len(),
                        });
                    }
                }
                _ => return Err(malformed()),
            }
        }
        let incomplete_reason = reply["incomplete_details"]["reason"].as_str();
        let stop_reason = if incomplete_reason == Some("max_output_tokens") {
            StopReason::MaxTokens
        } else if refused || incomplete_reason == Some("content_filter") {
            StopReason::ContentFilter
        } else if status == "incomplete" {
            StopReason::MaxTokens
        } else if calls.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        };
        if !matches!(stop_reason, StopReason::ToolUse) {
            calls.clear();
        }
        let tokens = |value: &Value| value.as_u64().and_then(|n| n.try_into().ok()).unwrap_or(0);
        let usage = &reply["usage"];
        let message = AssistantMessage {
            text: (!text.is_empty()).then_some(text),
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            tool_calls: calls,
            usage: Usage {
                prompt_tokens: tokens(&usage["input_tokens"]),
                completion_tokens: tokens(&usage["output_tokens"]),
                total_tokens: tokens(&usage["total_tokens"]),
                cached_tokens: tokens(&usage["input_tokens_details"]["cached_tokens"]),
                reasoning_tokens: tokens(&usage["output_tokens_details"]["reasoning_tokens"]),
                explicitly_reported: ["input_tokens", "output_tokens", "total_tokens"]
                    .into_iter()
                    .all(|key| usage[key].as_u64().is_some()),
                ..Usage::default()
            },
            stop_reason,
        };
        self.state.record(&message, items)?;
        Ok(LlmResponse {
            message,
            kv_cache_chunk_hashes: Vec::new(),
        })
    }
}

fn reasoning_input(item: ReasoningItem) -> Value {
    json!({
        "type": "reasoning", "id": item.id, "encrypted_content": item.encrypted_content,
        "summary": [],
    })
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, LlmError> {
    value[key].as_str().ok_or_else(malformed)
}

fn malformed() -> LlmError {
    LlmError::ParseError("invalid Responses output or continuation".into())
}

fn route_error() -> LlmError {
    LlmError::ConfigError("invalid Responses endpoint or headers".into())
}

fn interrupted() -> LlmError {
    LlmError::StreamError {
        message: "Responses stream ended before a terminal event".into(),
    }
}

fn send_error(err: reqwest::Error) -> LlmError {
    if err.is_timeout() {
        LlmError::Timeout
    } else {
        LlmError::HttpError("Responses connection failed".into())
    }
}

#[async_trait]
impl LlmProvider for ResponsesProvider {
    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        let mut response = self.send(request).await?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| interrupted())? {
            if body.len() + chunk.len() > MAX_REPLY_BYTES {
                return Err(malformed());
            }
            body.extend_from_slice(&chunk);
        }
        self.parse(serde_json::from_slice(&body).map_err(|_| malformed())?)
    }

    async fn complete_stream(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        let response = self.send_stream(request).await?;
        let mut buffer = Vec::new();
        let mut data = Vec::new();
        let mut total_bytes = 0;
        let mut body = response.bytes_stream();
        loop {
            let Some(chunk) =
                crate::request_policy::next_stream_chunk(&mut body, total_bytes).await?
            else {
                break;
            };
            let chunk = chunk.map_err(|_| interrupted())?;
            total_bytes += chunk.len();
            if total_bytes > MAX_REPLY_BYTES {
                return Err(malformed());
            }
            buffer.extend_from_slice(&chunk);
            let mut cursor = 0;
            while let Some(end) = buffer[cursor..].iter().position(|byte| *byte == b'\n') {
                let end = cursor + end;
                let line = &buffer[cursor..end];
                cursor = end + 1;
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if let Some(payload) = line.strip_prefix(b"data:") {
                    data.extend_from_slice(payload);
                    data.push(b'\n');
                } else if line.is_empty() && !data.is_empty() {
                    let event: Value = serde_json::from_slice(&data).map_err(|_| malformed())?;
                    data.clear();
                    let event_type = field(&event, "type")?;
                    match event_type {
                        "response.completed" | "response.incomplete" => {
                            return self.parse(event["response"].clone())
                        }
                        "response.failed" | "error" => {
                            return Err(LlmError::ApiError("Responses stream failed".into()))
                        }
                        "response.output_text.delta" | "response.reasoning_summary_text.delta" => {
                            let delta = field(&event, "delta")?.to_owned();
                            let text = event_type == "response.output_text.delta";
                            let (delta_text, delta_reasoning) = if text {
                                (Some(delta), None)
                            } else {
                                (None, Some(delta))
                            };
                            on_chunk(StreamChunk {
                                reset: false,
                                delta_text,
                                delta_reasoning,
                                delta_tool_call: None,
                            });
                        }
                        _ => (),
                    }
                }
            }
            buffer.drain(..cursor);
        }
        Err(interrupted())
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/llm-client/providers/responses_test.rs"]
mod tests;
