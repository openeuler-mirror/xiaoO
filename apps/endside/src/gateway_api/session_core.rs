use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::gateway::{
    AppBootstrap, AppDependencies, AppTurnRequest, BtwSideRequest, HostedSessionRuntimeConfig,
    HostedSessionRuntimeResolver, McpMemoryAutomation, MemoryAutomationHealth, ReaperPolicy,
    SessionControlPlane, SessionOpenRequest, SessionRecord, SessionRuntimeBindings, SessionStore,
};
use crate::interaction_prompt::UserPromptResult;

use super::session::{
    ChannelInteractionHandle, ChannelLoopEventSink, ChannelPendingUserMessages,
    ChannelToolEventSink, SessionGateway, SessionTurnUpdate,
};
use xiaoo_api::runtime::spawn_prefetch;

fn memory_status_from_health(health: MemoryAutomationHealth) -> crate::status_panel::MemoryStatus {
    match health {
        MemoryAutomationHealth::Healthy => crate::status_panel::MemoryStatus::Connected,
        MemoryAutomationHealth::Degraded => crate::status_panel::MemoryStatus::Degraded,
    }
}

impl SessionGateway {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns (or lazily initialises) the lifecycle-only control plane.
    /// The lifecycle control plane shares `session_store` with all per-turn
    /// bootstraps, but uses a noop resolver — safe to call only for
    /// `open_session` / `force_close_session`.
    async fn get_or_init_lifecycle_control_plane(
        &self,
        hooker_config: xiaoo_api::chat::HookerRegistryConfig,
    ) -> Result<Arc<dyn SessionControlPlane>, String> {
        let mut lock = self.lifecycle_control_plane.lock().await;
        if let Some(cp) = lock.as_ref() {
            return Ok(cp.clone());
        }
        let store: Arc<dyn SessionStore> = self.session_store.clone();
        let deps = AppBootstrap::lifecycle_only(store, hooker_config, self.backend_manager.clone())
            .map_err(|error| error.to_string())?;
        let cp = deps.session_control_plane;
        *lock = Some(cp.clone());
        Ok(cp)
    }

    pub async fn ensure_session_open(
        &self,
        runtime_config: HostedSessionRuntimeConfig,
        request: SessionOpenRequest,
    ) -> Result<(), String> {
        let session_id = request.session_id.clone();
        let hooker_config = runtime_config.hooker.clone();

        // open_session calls resolve() to build the SessionRecord, so it needs a
        // real resolver. The lifecycle-only CP uses NoopSessionRuntimeResolver and
        // must not be used here; it is only safe for force_close_session (close_all_sessions).
        self.build_control_plane(runtime_config, SessionRuntimeBindings::default())?
            .session_control_plane
            .open_session(request)
            .await
            .map_err(|error| error.to_string())?;

        // Ensure the lifecycle CP is ready for close_all_sessions.
        self.get_or_init_lifecycle_control_plane(hooker_config)
            .await?;
        self.active_session_ids.lock().await.insert(session_id);
        Ok(())
    }

    pub async fn session_snapshot(&self, session_id: &str) -> Option<SessionRecord> {
        self.session_store.load(session_id).await
    }

    async fn get_or_init_memory_automation(
        memory_automation: &tokio::sync::Mutex<
            Option<Option<Arc<dyn crate::gateway::TurnMemoryAutomation>>>,
        >,
        config: &crate::gateway::HostedSessionRuntimeConfig,
    ) -> (
        Option<Arc<dyn crate::gateway::TurnMemoryAutomation>>,
        Option<crate::status_panel::MemoryStatus>,
    ) {
        let mut state = memory_automation.lock().await;
        if let Some(automation) = state.as_ref() {
            return (automation.clone(), None);
        }
        if !config.memory_automation.enabled {
            *state = Some(None);
            return (None, Some(crate::status_panel::MemoryStatus::Disabled));
        }
        match McpMemoryAutomation::connect(config.memory_automation.clone(), &config.mcp_servers)
            .await
        {
            Ok(automation) => {
                *state = Some(automation.clone());
                (
                    automation,
                    Some(crate::status_panel::MemoryStatus::Connected),
                )
            }
            Err(error) => {
                tracing::warn!(error = %error, "memory automation disabled after TUI startup error");
                // Keep the state uninitialized: an optional MCP server can
                // recover while the TUI is still open, so the next turn gets
                // a fresh connection attempt instead of permanent fail-open.
                (None, Some(crate::status_panel::MemoryStatus::Degraded))
            }
        }
    }

    fn register_memory_health_receiver(
        memory_health: &Mutex<Option<tokio::sync::watch::Receiver<MemoryAutomationHealth>>>,
        automation: Option<&Arc<dyn crate::gateway::TurnMemoryAutomation>>,
    ) {
        let Some(automation) = automation else {
            return;
        };
        let Ok(mut receiver) = memory_health.lock() else {
            tracing::warn!("memory health receiver lock poisoned");
            return;
        };
        if receiver.is_none() {
            *receiver = automation.subscribe_health();
        }
    }

    pub(super) fn take_memory_health_update(&self) -> Option<MemoryAutomationHealth> {
        let mut receiver = self.memory_health.lock().ok()?;
        let receiver = receiver.as_mut()?;
        match receiver.has_changed() {
            Ok(true) => Some(*receiver.borrow_and_update()),
            Ok(false) | Err(_) => None,
        }
    }

    pub(super) fn current_memory_status(&self) -> crate::status_panel::MemoryStatus {
        self.memory_health
            .lock()
            .ok()
            .and_then(|receiver| receiver.as_ref().map(|receiver| *receiver.borrow()))
            .map(memory_status_from_health)
            .unwrap_or(crate::status_panel::MemoryStatus::Disabled)
    }

    pub async fn import_session_snapshot(&self, record: SessionRecord) {
        let session_id = record.session_id.clone();
        let kvcache_enabled = record.runtime.feature_flags.kvcache_enabled;

        let chunk_hashes: Vec<String> = record
            .loop_state
            .as_ref()
            .map(|ls| ls.kv_cache_map.chunk_hashes())
            .unwrap_or_default();

        self.session_store.save(record).await;
        self.active_session_ids
            .lock()
            .await
            .insert(session_id.clone());

        if kvcache_enabled && !chunk_hashes.is_empty() {
            spawn_prefetch(chunk_hashes, "snapshot_prefetch".to_string());
        }
    }

    pub fn spawn_turn(
        &self,
        runtime_config: HostedSessionRuntimeConfig,
        request: AppTurnRequest,
        updates_tx: tokio::sync::mpsc::UnboundedSender<SessionTurnUpdate>,
        interaction_rx: tokio::sync::mpsc::UnboundedReceiver<UserPromptResult>,
        pending_user_messages: Arc<Mutex<VecDeque<String>>>,
        cancel_token: Option<tokio_util::sync::CancellationToken>,
    ) {
        let session_store: Arc<dyn SessionStore> = self.session_store.clone();
        let active_session_ids = Arc::clone(&self.active_session_ids);
        let memory_automation_state = Arc::clone(&self.memory_automation);
        let memory_health_state = Arc::clone(&self.memory_health);
        let backend_manager = self.backend_manager.clone();
        #[cfg(unix)]
        let checkpoints = self.checkpoints.clone();
        tokio::spawn(async move {
            active_session_ids
                .lock()
                .await
                .insert(request.session_id.clone());

            #[cfg(unix)]
            let checkpoint_driver = checkpoints.driver(&request.session_id).await;
            #[cfg(not(unix))]
            let checkpoint_driver = None;
            let loop_summary = Arc::new(Mutex::new(None));
            let loop_sink = Arc::new(ChannelLoopEventSink::new(
                updates_tx.clone(),
                Arc::clone(&loop_summary),
            ));
            #[cfg(unix)]
            if let Some(driver) = checkpoint_driver.as_ref() {
                driver.set_update_sink(loop_sink.clone());
            }
            let bindings = SessionRuntimeBindings {
                compact: None,
                checkpoint_driver,
                loop_event_sink: Some(loop_sink),
                tool_event_sink: Some(Arc::new(ChannelToolEventSink::new(
                    updates_tx.clone(),
                    runtime_config.descriptor.workspace_root.clone(),
                ))),
                interaction_handle: Some(Arc::new(ChannelInteractionHandle::new(
                    updates_tx.clone(),
                    interaction_rx,
                ))),
                channel_file_sender: None,
                pending_user_messages: Some(Arc::new(ChannelPendingUserMessages::new(
                    updates_tx.clone(),
                    pending_user_messages,
                ))),
                cancel_token,
            };

            let hooker_config = runtime_config.hooker.clone();
            let (memory_automation, memory_status) =
                Self::get_or_init_memory_automation(&memory_automation_state, &runtime_config)
                    .await;
            Self::register_memory_health_receiver(&memory_health_state, memory_automation.as_ref());
            if let Some(memory_status) = memory_status {
                let _ = updates_tx.send(SessionTurnUpdate::MemoryStatus(memory_status));
            }
            let resolver = Arc::new(HostedSessionRuntimeResolver::new(runtime_config, bindings));
            let memory_automation_for_status = memory_automation.clone();
            let dependencies =
                match AppBootstrap::from_session_components_with_hooks_and_backend_manager_and_memory_automation(
                    session_store,
                    resolver,
                    hooker_config,
                    backend_manager,
                    memory_automation,
                    // No subagent interaction timeout: channel sessions use
                    // ChannelInteractionHandle which carries its own timeout.
                    None,
                    // Local single-process mode: the store dies with the TUI
                    // process and local turns never produce attach leases, so
                    // idle-time reaping could only delete live sessions'
                    // records (see ReaperPolicy).
                    ReaperPolicy::Disabled,
                ) {
                    Ok(dependencies) => dependencies,
                    Err(error) => {
                        let _ = updates_tx.send(SessionTurnUpdate::Err(error.to_string()));
                        return;
                    }
                };

            let result = dependencies.session_service.run_turn(request).await;
            if let Some(automation) = memory_automation_for_status.as_ref() {
                let _ = updates_tx.send(SessionTurnUpdate::MemoryStatus(
                    memory_status_from_health(automation.health()),
                ));
            }
            match result {
                Ok(result) => {
                    // Computed before `hook_actions`/`messages` are moved below.
                    let visible_completion_tokens = result.visible_completion_tokens();
                    let total_tokens = if result.total_tokens == 0 {
                        loop_summary
                            .lock()
                            .ok()
                            .and_then(|summary| summary.as_ref().map(|value| value.total_tokens))
                            .unwrap_or(0) as u64
                    } else {
                        result.total_tokens
                    };
                    // Send HookActions BEFORE Done so the TUI's receive
                    // loop (which exits on `Done` by setting
                    // `stream_rx = None`) drains the actions into
                    // `pending_hook_actions` on the same tick.
                    //
                    // NOTE: this is the local (non-daemon) path. The
                    // actions here have only been *collected* by
                    // `run_turn_inner` (`fire_session_state_hook_and_collect_actions`)
                    // — daemon-side effects (open_session) are NOT
                    // executed, because there is no daemon. The TUI's
                    // `execute_hook_action` → `switch_to_remote_session`
                    // therefore drops them: `remote_base_url()` is None
                    // in local mode, so create_session/switch_session are
                    // no-ops (logged via tracing::warn!). This matches
                    // the documented contract that create/switch actions
                    // only take effect in remote (daemon) mode, where the
                    // HTTP router runs `DaemonHookActionSink` between
                    // `run_turn` and the SSE `Done` event.
                    if !result.hook_actions.is_empty() {
                        let _ =
                            updates_tx.send(SessionTurnUpdate::HookActions(result.hook_actions));
                    }
                    let _ = updates_tx.send(SessionTurnUpdate::Done {
                        prompt_tokens: result.prompt_tokens,
                        prompt_tokens_stale: result.last_token_usage_stale,
                        // opencode accounting: visible output only;
                        // reasoning tokens are reported separately.
                        completion_tokens: visible_completion_tokens,
                        reasoning_tokens: result.reasoning_tokens,
                        total_tokens,
                        cached_tokens: 0,
                        estimated_input_tokens: result.estimated_input_tokens,
                        messages: result.messages,
                        turn_outcome: Some(result.outcome),
                    });
                }
                Err(error) => {
                    let _ = updates_tx.send(SessionTurnUpdate::Err(error.to_string()));
                }
            }
        });
    }

    /// Dispatch a `/btw` side question through a fresh control plane.
    ///
    /// The service reads the shared session store only; it never runs a turn,
    /// so this cannot disturb a concurrently running main turn.
    pub fn spawn_btw(
        &self,
        runtime_config: HostedSessionRuntimeConfig,
        request: BtwSideRequest,
        updates_tx: tokio::sync::mpsc::UnboundedSender<super::btw::BtwUpdate>,
        cancel_token: tokio_util::sync::CancellationToken,
    ) {
        let dependencies =
            match self.build_control_plane(runtime_config, SessionRuntimeBindings::default()) {
                Ok(dependencies) => dependencies,
                Err(error) => {
                    let _ = updates_tx.send(super::btw::BtwUpdate::Err(error));
                    return;
                }
            };
        tokio::spawn(async move {
            let sink: Arc<dyn crate::gateway::BtwEventSink> =
                Arc::new(super::btw::ChannelBtwSink::new(updates_tx.clone()));
            let answer = dependencies
                .session_service
                .btw(request, Some(sink), Some(cancel_token))
                .await;
            match answer {
                Ok(Some(answer)) => {
                    let _ = updates_tx.send(super::btw::BtwUpdate::Done {
                        answer: answer.answer,
                    });
                }
                Ok(None) => {
                    let _ = updates_tx.send(super::btw::BtwUpdate::Cancelled);
                }
                Err(error) => {
                    let _ = updates_tx.send(super::btw::BtwUpdate::Err(error.to_string()));
                }
            }
        });
    }

    fn build_control_plane(
        &self,
        runtime_config: HostedSessionRuntimeConfig,
        bindings: SessionRuntimeBindings,
    ) -> Result<AppDependencies, String> {
        let hooker_config = runtime_config.hooker.clone();
        let resolver = Arc::new(HostedSessionRuntimeResolver::new(runtime_config, bindings));
        AppBootstrap::from_session_components_with_hooks_and_backend_manager(
            self.session_store.clone(),
            resolver,
            hooker_config,
            self.backend_manager.clone(),
        )
        .map_err(|error| error.to_string())
    }

    /// Closes all tracked sessions via the lifecycle control plane,
    /// firing the SessionClosed hook for each.
    pub async fn close_all_sessions(&self) {
        #[cfg(unix)]
        self.checkpoints.close(None).await;
        let ids: Vec<String> = {
            let mut lock = self.active_session_ids.lock().await;
            let ids: Vec<_> = lock.iter().cloned().collect();
            lock.clear();
            ids
        };
        let cp = self.lifecycle_control_plane.lock().await.clone();
        if let Some(control_plane) = cp {
            for session_id in ids {
                if let Err(err) = control_plane.force_close_session(&session_id).await {
                    tracing::warn!(
                        session_id = %session_id,
                        error = %err,
                        "failed to close session on exit"
                    );
                }
            }
        }
        let automation = self.memory_automation.lock().await.take().flatten();
        if let Ok(mut receiver) = self.memory_health.lock() {
            *receiver = None;
        }
        if let Some(automation) = automation {
            let close =
                tokio::time::timeout(std::time::Duration::from_secs(5), automation.close()).await;
            match close {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(error = %error, "failed to close MCP memory automation")
                }
                Err(_) => tracing::warn!("MCP memory automation close timed out after 5 seconds"),
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/gateway_api/session_core_test.rs"]
mod tests;
