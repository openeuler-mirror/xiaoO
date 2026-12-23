use crate::gateway::{
    AppTurnRequest, AppTurnResult, BtwAnswer, BtwEventSink, BtwSideRequest, SessionDetachRequest,
    SessionHeartbeatRequest, SessionOpenRequest, SessionRecord, SessionSubmitReceipt,
};
use crate::{
    RuntimeCheckoutRequest, RuntimeCheckoutResult, RuntimeCheckpointRequest,
    RuntimeCheckpointResult, RuntimeCheckpointSnapshotDeleteRequest,
    RuntimeCheckpointSnapshotDeleteResult, RuntimeExecRequest, RuntimeExecResult,
    RuntimePauseRequest, RuntimePauseResult, RuntimeReadFileRequest, RuntimeReadFileResult,
    RuntimeResumeRequest, RuntimeResumeResult, RuntimeWriteFileRequest, RuntimeWriteFileResult,
};
use agent_contracts::backend::ExecutionState;
use agent_contracts::{ChannelFileSender, InteractionHandle, LoopEventSink};
use async_trait::async_trait;
use memory::MemorySnapshot;
use std::sync::Arc;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tool::ToolSpecSnapshot;
use xiaoo_api::runtime::LoopStateSnapshot;

/// Wire marker emitted in HTTP 409 bodies for
/// [`SessionServiceError::RuntimeConflict`], letting clients discriminate
/// a workspace/skills re-bind rejection from the attach-lease 409 without
/// matching Display wording.
pub const RUNTIME_CONFLICT_KIND: &str = "runtime_conflict";

#[derive(Debug, Error)]
pub enum SessionServiceError {
    #[error("invalid request: {message}")]
    InvalidRequest { message: String },
    #[error("runtime conflict: {message}")]
    RuntimeConflict { message: String },
    #[error("request payload too large: {message}")]
    PayloadTooLarge { message: String },
    #[error("session store failed: {message}")]
    SessionStore { message: String },
    #[error("runtime resolution failed: {message}")]
    RuntimeResolve { message: String },
    #[error("runtime build failed: {message}")]
    RuntimeBuild { message: String },
    #[error("runtime shutdown failed: {message}")]
    RuntimeShutdown { message: String },
    #[error("core runtime execution failed: {message}")]
    CoreRun { message: String },
    #[error("core runtime execution interrupted ({execution_state}): {message}")]
    RuntimeExecInterrupted {
        message: String,
        stdout_base64: String,
        stderr_base64: String,
        execution_state: ExecutionState,
    },
    #[error("core runtime execution failed with partial state: {message}")]
    CoreRunWithState {
        message: String,
        /// Boxed: the two snapshots below dominate the enum's size, and a wide
        /// `SessionServiceError` is carried through every `Result` in this
        /// crate (`result_large_err`).
        partial_loop_state: Box<LoopStateSnapshot>,
        partial_memory_snapshot: Box<MemorySnapshot>,
        tool_manifest: Arc<[ToolSpecSnapshot]>,
    },
    #[error("memory handling failed: {message}")]
    Memory { message: String },
    #[error("unsupported capability: {capability}")]
    UnsupportedCapability { capability: String },
    #[error("session not found: {session_id}")]
    SessionNotFound { session_id: String },
    #[error("session busy: {session_id}: {message}")]
    SessionBusy { session_id: String, message: String },
    #[error("session closed: {session_id}")]
    SessionClosed { session_id: String },
    #[error(
        "session attached by another client: {session_id} (held by {holder_client_id}@{holder_hostname} pid={holder_pid}, last_heartbeat_ms={last_heartbeat_ms}, stale={stale})"
    )]
    SessionAttachedByAnotherClient {
        session_id: String,
        holder_client_id: String,
        holder_hostname: String,
        holder_pid: u32,
        last_heartbeat_ms: u64,
        /// `true` when `now - last_heartbeat_ms > STALE_LEASE_THRESHOLD_MS` at
        /// the moment the error was constructed. Lets a TUI decide whether to
        /// auto-retry (stale → safe to take over on the next `acquire`) or
        /// surface the error to the user (live → another process holds the
        /// session; the user must stop it before retrying).
        stale: bool,
    },
    /// Returned by lease guards when the daemon requires an identified
    /// `client_id` for mutating RPCs but the request omitted one. HTTP 401
    /// (so a misconfigured TUI gets a clear "client_id required" message).
    #[error("lease required: anonymous callers are not permitted on session {session_id}")]
    LeaseRequired { session_id: String },
    /// Daemon wall clock is before `UNIX_EPOCH`. Lease enforcement is
    /// fail-closed — `acquire` / `heartbeat` / holder checks refuse to
    /// proceed rather than silently relaxing single-writer. HTTP 503 so the
    /// operator notices and the TUI can retry once the clock is corrected.
    #[error("lease clock skew: daemon wall clock is before UNIX_EPOCH; lease enforcement is fail-closed for session {session_id}")]
    LeaseClockSkew { session_id: String },
}

impl SessionServiceError {
    /// The worker stores AgentError as text alongside the partial state.
    /// Only fixed diagnostics may cross the controlled session boundary.
    pub fn compression_failure(&self) -> Option<&'static str> {
        let (Self::CoreRun { message } | Self::CoreRunWithState { message, .. }) = self else {
            return None;
        };
        let reason = message.strip_prefix("compression error: ")?;
        let reason = reason
            .strip_prefix("compression failed: ")
            .unwrap_or(reason);
        Some(match reason {
            "summary truncated after compact retry" => {
                "compression failed: summary truncated after compact retry"
            }
            "summary model request failed" => "compression failed: summary model request failed",
            "summary cancelled" => "compression failed: summary cancelled",
            _ if reason.starts_with("summary parse failed:") => {
                "compression failed: invalid summary JSON"
            }
            _ if reason.starts_with("summary budget exhausted:") => {
                "compression failed: summary budget exhausted"
            }
            _ if reason.starts_with("llm error:") && reason.contains("timeout") => {
                "compression failed: summary model request timed out"
            }
            _ if reason.starts_with("invalid configuration:") => {
                "compression failed: invalid configuration"
            }
            _ => "compression failed: unable to compact history",
        })
    }

    /// Convenience constructor for the
    /// `SessionAttachedByAnotherClient` variant from a `LeaseCheckFailure`.
    pub(crate) fn from_lease_check_failure(
        session_id: impl Into<String>,
        failure: crate::gateway::session_lease::LeaseCheckFailure,
    ) -> Self {
        match failure {
            crate::gateway::session_lease::LeaseCheckFailure::Busy {
                holder_client_id,
                holder_hostname,
                holder_pid,
                last_heartbeat_ms,
                stale,
            } => Self::SessionAttachedByAnotherClient {
                session_id: session_id.into(),
                holder_client_id,
                holder_hostname: holder_hostname.unwrap_or_default(),
                holder_pid: holder_pid.unwrap_or(0),
                last_heartbeat_ms,
                stale,
            },
            crate::gateway::session_lease::LeaseCheckFailure::ClockSkew => Self::LeaseClockSkew {
                session_id: session_id.into(),
            },
        }
    }
}

#[async_trait]
pub trait SessionService: Send + Sync {
    async fn run_turn(&self, request: AppTurnRequest)
        -> Result<AppTurnResult, SessionServiceError>;

    /// Answer a one-shot `/btw` side question against an existing session.
    ///
    /// Implementations must treat this as a read-only query: load the session
    /// record, answer against the persisted system prompt + history, and never
    /// write the session store, transcripts, snapshots or traces. The optional
    /// sink receives streamed text deltas. `Ok(None)` means the call was
    /// cancelled before completion; callers should close the side view
    /// silently instead of surfacing an error.
    ///
    /// Default: unsupported (channels/daemon-only services do not expose it).
    async fn btw(
        &self,
        _request: BtwSideRequest,
        _sink: Option<Arc<dyn BtwEventSink>>,
        _cancel: Option<CancellationToken>,
    ) -> Result<Option<BtwAnswer>, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "btw".to_string(),
        })
    }

    async fn run_turn_with_events(
        &self,
        request: AppTurnRequest,
        _event_sink: Option<Arc<dyn LoopEventSink>>,
    ) -> Result<AppTurnResult, SessionServiceError> {
        self.run_turn(request).await
    }

    async fn run_turn_with_interaction(
        &self,
        request: AppTurnRequest,
        event_sink: Option<Arc<dyn LoopEventSink>>,
        _interaction_handle: Option<Arc<dyn InteractionHandle>>,
        _channel_file_sender: Option<Arc<dyn ChannelFileSender>>,
        _cancellation_token: Option<CancellationToken>,
        _tool_event_sink: Option<Arc<dyn agent_contracts::ToolEventSink>>,
    ) -> Result<AppTurnResult, SessionServiceError> {
        self.run_turn_with_events(request, event_sink).await
    }

    async fn export_session(
        &self,
        _session_id: &str,
    ) -> Result<SessionRecord, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "export_session".to_string(),
        })
    }
}

#[async_trait]
pub trait SessionControlPlane: Send + Sync {
    async fn hibernate_idle_session(
        &self,
        _session_id: &str,
        _idle_before_ms: u64,
    ) -> Result<Option<SessionRecord>, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "hibernate_idle_session".to_string(),
        })
    }

    async fn open_session(
        &self,
        _request: SessionOpenRequest,
    ) -> Result<SessionRecord, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "open_session".to_string(),
        })
    }

    async fn resume_session(
        &self,
        _session_id: &str,
    ) -> Result<Option<SessionRecord>, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "resume_session".to_string(),
        })
    }

    async fn force_close_session(
        &self,
        _session_id: &str,
    ) -> Result<SessionRecord, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "force_close_session".to_string(),
        })
    }

    /// Like [`force_close_session`](Self::force_close_session) but checks the
    /// attach lease first: returns `SessionAttachedByAnotherClient` when
    /// `client_id` is not the current holder. Default impl delegates to
    /// `force_close_session` (no lease check) so existing mocks keep working.
    async fn force_close_session_with_lease(
        &self,
        session_id: &str,
        _client_id: Option<&str>,
    ) -> Result<SessionRecord, SessionServiceError> {
        self.force_close_session(session_id).await
    }

    /// Renew this client's lease on `session_id`. Returns
    /// `SessionAttachedByAnotherClient` if the lease was taken over by a
    /// different `client_id`. Default impl: no-op.
    async fn heartbeat_session(
        &self,
        _request: SessionHeartbeatRequest,
    ) -> Result<(), SessionServiceError> {
        Ok(())
    }

    /// Release this client's lease without destroying the session or its
    /// backend. Idempotent. Default impl: no-op.
    async fn detach_session(
        &self,
        _request: SessionDetachRequest,
    ) -> Result<(), SessionServiceError> {
        Ok(())
    }

    /// Returns `Ok(())` iff `client_id` is the current lease holder of
    /// `session_id` (or no lease is in place). Uniform guard at the top of
    /// every turn-driving RPC. Default impl: always `Ok`.
    async fn assert_lease_holder(
        &self,
        _session_id: &str,
        _client_id: Option<&str>,
    ) -> Result<(), SessionServiceError> {
        Ok(())
    }

    async fn list_runtimes(&self) -> Result<Vec<crate::RuntimeRecord>, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "list_runtimes".to_string(),
        })
    }

    async fn list_runtime_checkpoints(
        &self,
    ) -> Result<Vec<crate::RuntimeCheckpointSummary>, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "list_runtime_checkpoints".to_string(),
        })
    }

    async fn list_sandboxes(
        &self,
    ) -> Result<Vec<crate::backend::BackendInfo>, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "list_sandboxes".to_string(),
        })
    }

    async fn checkpoint_runtime(
        &self,
        _request: RuntimeCheckpointRequest,
    ) -> Result<RuntimeCheckpointResult, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "checkpoint_runtime".to_string(),
        })
    }

    async fn checkout_runtime(
        &self,
        _request: RuntimeCheckoutRequest,
    ) -> Result<RuntimeCheckoutResult, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "checkout_runtime".to_string(),
        })
    }

    async fn pause_runtime(
        &self,
        _request: RuntimePauseRequest,
    ) -> Result<RuntimePauseResult, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "pause_runtime".to_string(),
        })
    }

    async fn resume_runtime(
        &self,
        _request: RuntimeResumeRequest,
    ) -> Result<RuntimeResumeResult, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "resume_runtime".to_string(),
        })
    }

    async fn delete_checkpoint_snapshot(
        &self,
        _request: RuntimeCheckpointSnapshotDeleteRequest,
    ) -> Result<RuntimeCheckpointSnapshotDeleteResult, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "delete_checkpoint_snapshot".to_string(),
        })
    }

    async fn exec_runtime(
        &self,
        _request: RuntimeExecRequest,
    ) -> Result<RuntimeExecResult, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "exec_runtime".to_string(),
        })
    }

    async fn read_runtime_file(
        &self,
        _request: RuntimeReadFileRequest,
    ) -> Result<RuntimeReadFileResult, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "read_runtime_file".to_string(),
        })
    }

    async fn write_runtime_file(
        &self,
        _request: RuntimeWriteFileRequest,
    ) -> Result<RuntimeWriteFileResult, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "write_runtime_file".to_string(),
        })
    }

    async fn submit_input(
        &self,
        _session_id: &str,
        _input: crate::gateway::SessionInput,
    ) -> Result<SessionSubmitReceipt, SessionServiceError> {
        Err(SessionServiceError::UnsupportedCapability {
            capability: "submit_input".to_string(),
        })
    }
}
