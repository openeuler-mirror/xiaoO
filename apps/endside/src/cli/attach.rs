use std::io::Write;
use std::path::Path;

use futures_util::StreamExt;
use serde_json::Value;
use xiaoo_shared::gateway::{AppTurnRequest, GatewayEntryContext, SessionOpenRequest, TurnOutcome};

use super::deadline::{RunAbort, CANCEL_RPC_TIMEOUT, DETACH_RPC_TIMEOUT, SESSION_CLOSE_TIMEOUT};
use super::entry::{
    exit_abort, exit_failed_run, exit_run_error, report_termination, OutputFormat, RunMode,
    RunOnceTarget,
};

const DAEMON_TOKEN: &str = "XIAOO_DAEMON_TOKEN";

fn attach_token(
    config_path: Option<&Path>,
    env_token: Option<std::ffi::OsString>,
) -> Option<String> {
    match env_token {
        Some(value) => value.into_string().ok().filter(|token| !token.is_empty()),
        None => xiaoo_shared::llm_secrets::get_llm_secret(config_path?, DAEMON_TOKEN).ok(),
    }
}

pub(super) async fn run_with_attach(
    url: &str,
    prompt: String,
    format: OutputFormat,
    title: Option<String>,
    target: RunOnceTarget,
    config_path: Option<&Path>,
) {
    let RunOnceTarget {
        session,
        agent,
        deadline,
        interrupt,
    } = target;
    let base_url = url.trim_end_matches('/').to_string();
    let bearer_token = attach_token(config_path, std::env::var_os(DAEMON_TOKEN));

    let client = reqwest::Client::builder()
        .connect_timeout(CANCEL_RPC_TIMEOUT)
        .build()
        .unwrap_or_else(|error| {
            exit_run_error(
                format!("failed to build HTTP client: {error}"),
                format == OutputFormat::Json,
            )
        });

    // This process's identity for the daemon's attach-lease table.
    let client_id = format!("cli-{}", std::process::id());
    let session_id = session.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let is_json = format == OutputFormat::Json;

    if is_json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "type": "session_start",
                "data": {
                    "session_id": &session_id,
                    "title": &title,
                    "agent": &agent,
                }
            }))
            .unwrap()
        );
        let _ = std::io::stdout().flush();
    }

    let attached_session = AttachedSession {
        client: &client,
        base_url: &base_url,
        bearer_token: bearer_token.as_deref(),
        session_id: &session_id,
        client_id: &client_id,
        is_json,
    };
    let result = deadline
        .run(&interrupt, async {
            // 1. Open (or re-open) the session so this process holds the lease --
            //    required before submitting a turn when the daemon enforces lease
            //    ownership (`XIAOO_ENFORCE_LEASE=on`).
            let open_request = SessionOpenRequest {
                session_id: session_id.clone(),
                conversation_id: session_id.clone(),
                sender_id: "cli-user".to_string(),
                entry: GatewayEntryContext::cli(),
                channel: None,
                channel_instance_id: None,
                llm: None,
                workspace: None,
                skills: None,
                client_id: Some(client_id.clone()),
                client_pid: Some(std::process::id()),
                client_hostname: None,
            };
            let open_url = format!("{base_url}/api/v1/runtimes/open");
            let mut open_req = client.post(&open_url).json(&open_request);
            if let Some(token) = bearer_token.as_ref() {
                open_req = open_req.bearer_auth(token);
            }
            match open_req.send().await {
                Ok(resp) if !resp.status().is_success() => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    return Err(format!("session open failed: HTTP {status} {body}"));
                }
                Ok(_) => {}
                Err(error) => return Err(format!("failed to connect to daemon: {error}")),
            }

            // 2. Submit the turn; the daemon replies with an SSE event stream.
            let turn_request = AppTurnRequest {
                session_id: session_id.clone(),
                entry: GatewayEntryContext::cli(),
                channel: None,
                message_id: None,
                conversation_id: session_id.clone(),
                sender_id: "cli-user".to_string(),
                text: prompt,
                channel_instance_id: None,
                channel_identity_prompt: None,
                reply_to_message_id: None,
                root_message_id: None,
                mentions: Vec::new(),
                reasoning_effort: None,
                llm: None,
                workspace: None,
                skills: None,
                command_context: None,
                chain_depth: 0,
                client_id: Some(client_id.clone()),
            };
            let input_url = format!("{base_url}/api/v1/runtimes/input");
            let mut input_req = client.post(&input_url).json(&turn_request);
            if let Some(token) = bearer_token.as_ref() {
                input_req = input_req.bearer_auth(token);
            }
            let response = match input_req.send().await {
                Ok(response) => response,
                Err(error) => return Err(format!("failed to submit turn: {error}")),
            };
            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(format!("turn submission failed: HTTP {status} {body}"));
            }

            // 3. Consume the SSE event stream emitted by /api/v1/runtimes/input.
            let mut stream = response.bytes_stream();
            let mut buffer = String::new();
            let mut printed_any_text = false;
            while let Some(chunk) = stream.next().await {
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(error) => return Err(format!("stream read error: {error}")),
                };
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(frame) = take_sse_frame(&mut buffer) {
                    let Some(event) = parse_sse_event(&frame) else {
                        continue;
                    };
                    let typ = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match typ {
                        "text_delta" => {
                            if is_json {
                                println!("{}", serde_json::to_string(&event).unwrap_or_default());
                                let _ = std::io::stdout().flush();
                            } else if let Some(delta) = event.get("delta").and_then(|v| v.as_str())
                            {
                                print!("{delta}");
                                let _ = std::io::stdout().flush();
                                printed_any_text = true;
                            }
                        }
                        "done" => {
                            if is_json {
                                println!("{}", serde_json::to_string(&event).unwrap_or_default());
                                let _ = std::io::stdout().flush();
                            } else if !printed_any_text {
                                // Daemon sent no incremental deltas; emit the final reply.
                                if let Some(reply) = event.get("reply").and_then(|v| v.as_str()) {
                                    println!("{reply}");
                                    let _ = std::io::stdout().flush();
                                }
                            }
                            // Completion does not depend on the SSE connection closing.
                            return Ok(done_outcome(&event));
                        }
                        "error" => {
                            let message = event
                                .get("error")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown daemon error");
                            return Err(message.to_string());
                        }
                        _ => {
                            if is_json {
                                println!("{}", serde_json::to_string(&event).unwrap_or_default());
                                let _ = std::io::stdout().flush();
                            }
                        }
                    }
                }
            }

            Err("daemon stream ended without a completion event".to_string())
        })
        .await;
    match result {
        Ok(Ok(outcome)) => {
            attached_session.detach().await;
            match outcome {
                DoneOutcome::Unreported => {}
                DoneOutcome::Unknown => report_unknown_outcome(is_json),
                DoneOutcome::Soft(outcome) => {
                    report_termination(&outcome, is_json, RunMode::Attach);
                    exit_failed_run();
                }
            }
        }
        Ok(Err(error)) => attached_session.fail(RunAbort::Error(error)).await,
        Err(abort) => attached_session.fail(abort).await,
    }
}

/// Close a failed CLI turn's session before exiting.
struct AttachedSession<'a> {
    client: &'a reqwest::Client,
    base_url: &'a str,
    bearer_token: Option<&'a str>,
    session_id: &'a str,
    client_id: &'a str,
    is_json: bool,
}

impl AttachedSession<'_> {
    async fn post_lifecycle(
        &self,
        action: &str,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        let mut request = self
            .client
            .post(format!("{}/api/v1/runtimes/{action}", self.base_url))
            .json(&serde_json::json!({"runtime_id": self.session_id, "client_id": self.client_id}))
            .timeout(timeout);
        if let Some(token) = self.bearer_token {
            request = request.bearer_auth(token);
        }
        request
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn close(&self) -> Result<(), String> {
        self.post_lifecycle("close", SESSION_CLOSE_TIMEOUT).await
    }

    async fn cancel_and_close(&self) -> Result<(), String> {
        let cancel = self.post_lifecycle("cancel", CANCEL_RPC_TIMEOUT).await;
        // Close is authoritative and must run even if cancel fails.
        match (cancel, self.close().await) {
            (_, Ok(())) => Ok(()),
            (Ok(()), Err(error)) => Err(format!("failed to close session: {error}")),
            (Err(cancel), Err(close)) => Err(format!(
                "failed to cancel session: {cancel}; failed to close session: {close}"
            )),
        }
    }

    /// Best-effort lease release so the daemon need not wait for its staleness
    /// timeout; errors are ignored, the caller is already leaving.
    async fn detach(&self) {
        let _ = self.post_lifecycle("detach", DETACH_RPC_TIMEOUT).await;
    }

    async fn fail(&self, abort: RunAbort) -> ! {
        let abort = match self.cancel_and_close().await {
            Ok(()) => abort,
            Err(error) => abort.with_close_error(error),
        };
        self.detach().await;
        exit_abort(abort, self.is_json)
    }
}

/// Extract a single SSE frame (text up to a blank line) from the buffer.
fn take_sse_frame(buffer: &mut String) -> Option<String> {
    let index = buffer.find("\n\n")?;
    let frame = buffer[..index].to_string();
    buffer.drain(..index + 2);
    Some(frame)
}

/// Parse an SSE frame's `data:` lines into a single JSON value. Returns
/// `None` for keep-alive/comment frames or malformed JSON.
fn parse_sse_event(frame: &str) -> Option<Value> {
    let mut data_lines = Vec::new();
    for line in frame.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with(':') || line.is_empty() {
            continue;
        }
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start());
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    let data = data_lines.join("\n");
    serde_json::from_str(&data).ok()
}

/// Root-turn outcome as reported by the daemon's `done` event.
enum DoneOutcome {
    /// No `turn_outcome` tag (older daemon), or `complete`.
    Unreported,
    /// A soft termination this build understands.
    Soft(TurnOutcome),
    /// A `turn_outcome` tag this build cannot interpret.
    Unknown,
}

/// Read the daemon's root-turn `turn_outcome`; the legacy per-lane
/// `stop_reason` is never used to infer it.
fn done_outcome(event: &Value) -> DoneOutcome {
    let Some(tag) = event.get("turn_outcome") else {
        return DoneOutcome::Unreported;
    };
    match tag.as_str().and_then(TurnOutcome::from_tag) {
        Some(TurnOutcome::Complete) => DoneOutcome::Unreported,
        Some(outcome) => DoneOutcome::Soft(outcome),
        None => DoneOutcome::Unknown,
    }
}

/// Warn that the root-turn outcome could not be interpreted, so an unrecognized
/// soft termination is not mistaken for a verified `complete`.
fn report_unknown_outcome(is_json: bool) {
    const MESSAGE: &str =
        "daemon reported an unknown turn_outcome tag; treating it as unreported and exiting 0";
    if is_json {
        tracing::warn!("{}", MESSAGE);
    } else {
        eprintln!("[warn] {MESSAGE}");
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/cli/attach_test.rs"]
mod attach_sse_tests;
