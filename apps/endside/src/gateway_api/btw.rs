//! `/btw` transport plumbing for the local (in-process) runtime.
//!
//! Remote (`/remote` daemon) sessions do not expose `/btw`: the side question
//! needs the daemon-owned session snapshot, and this iteration deliberately
//! keeps the feature protocol-free.

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;
use crate::gateway::BtwSideRequest;

use super::runtime::GatewayRuntime;
use super::runtime_request::{build_runtime_config_from_inputs, TurnConfigInputs};

/// Stream updates for one `/btw` invocation.
pub(crate) enum BtwUpdate {
    Delta {
        delta: String,
        reset: bool,
    },
    Done {
        answer: String,
    },
    /// The provider-side scoped cancellation completed; close silently.
    Cancelled,
    Err(String),
}

impl GatewayRuntime {
    /// Start a one-shot side question against the current local session.
    ///
    /// The caller owns the dialog lifecycle; this only dispatches the request
    /// and stores the private update channel. The runtime config (provider,
    /// model, API key, context window) is built in a background task so the
    /// event loop never blocks on the context-window probe.
    pub async fn start_btw(
        &mut self,
        state: &mut AppState,
        question: String,
    ) -> Result<(), String> {
        if state.btw_dialog.is_none() {
            return Err("/btw dialog is not open".to_string());
        }
        if self.remote.is_some() {
            return Err(
                "/btw is currently available only in local mode (not over /remote)".to_string(),
            );
        }
        let question = crate::gateway::btw::validate_btw_question(&question)
            .map_err(|error| error.to_string())?;
        if self.btw_rx.is_some() {
            return Err("another /btw question is already running".to_string());
        }

        let session_id = state.session_id.clone();
        let reasoning_effort = Some(state.reasoning_effort);
        let open_request = self.session_open_request(state)?;
        let config_inputs = TurnConfigInputs::from_state(state);
        let session_gateway = self.session_gateway.clone();
        let (updates_tx, updates_rx) = unbounded_channel();
        let cancel_token = CancellationToken::new();
        self.btw_rx = Some(updates_rx);
        self.btw_cancel_token = Some(cancel_token.clone());

        tokio::spawn(async move {
            let runtime_config = match build_runtime_config_from_inputs(config_inputs).await {
                Ok(config) => config,
                Err(error) => {
                    let _ = updates_tx.send(BtwUpdate::Err(error));
                    return;
                }
            };
            if cancel_token.is_cancelled() {
                let _ = updates_tx.send(BtwUpdate::Cancelled);
                return;
            }
            // Only open when the session has never been persisted. Re-opening
            // a live session would contend with a running turn's supervisor.
            if session_gateway
                .session_snapshot(&session_id)
                .await
                .is_none()
            {
                if let Err(error) = session_gateway
                    .ensure_session_open(runtime_config.clone(), open_request)
                    .await
                {
                    let _ = updates_tx.send(BtwUpdate::Err(error));
                    return;
                }
            }
            if cancel_token.is_cancelled() {
                let _ = updates_tx.send(BtwUpdate::Cancelled);
                return;
            }
            session_gateway.spawn_btw(
                runtime_config,
                BtwSideRequest {
                    session_id,
                    question,
                    reasoning_effort,
                },
                updates_tx,
                cancel_token,
            );
        });

        Ok(())
    }

    /// Drain `/btw` stream updates into `state.btw_dialog`.
    ///
    /// Returns `true` when anything changed (drives a redraw).
    pub fn poll_btw_updates(&mut self, state: &mut AppState) -> bool {
        if self.btw_rx.is_none() {
            return false;
        }
        if state.btw_dialog.is_none() {
            // The dialog can disappear on session switches while a request is
            // still running; cancel it instead of leaking an unread stream.
            if let Some(token) = self.btw_cancel_token.take() {
                token.cancel();
            }
            self.btw_rx = None;
            return true;
        }
        let mut changed = false;
        let mut terminal = false;
        let mut cancel_task = false;
        let mut close_dialog = false;
        {
            let Some(rx) = self.btw_rx.as_mut() else {
                return false;
            };
            loop {
                match rx.try_recv() {
                    Ok(update) => {
                        changed = true;
                        let Some(dialog) = state.btw_dialog.as_mut() else {
                            // Dialog closed while a late update was in flight:
                            // cancel the sender instead of letting it compute
                            // into a receiver nobody reads.
                            cancel_task = true;
                            terminal = true;
                            break;
                        };
                        match update {
                            BtwUpdate::Delta { delta, reset } => {
                                dialog.apply_delta(&delta, reset);
                            }
                            BtwUpdate::Done { answer } => {
                                dialog.finish(answer);
                                terminal = true;
                            }
                            BtwUpdate::Cancelled => {
                                close_dialog = true;
                                terminal = true;
                                break;
                            }
                            BtwUpdate::Err(error) => {
                                dialog.fail(error);
                                terminal = true;
                            }
                        }
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        if let Some(dialog) = state.btw_dialog.as_mut() {
                            if dialog.is_running() {
                                dialog.fail("/btw stream closed unexpectedly".to_string());
                                changed = true;
                            }
                        }
                        terminal = true;
                        break;
                    }
                }
            }
        }
        if close_dialog {
            state.btw_dialog = None;
        }
        if cancel_task {
            if let Some(token) = self.btw_cancel_token.take() {
                token.cancel();
            }
        }
        if terminal {
            self.btw_rx = None;
            self.btw_cancel_token = None;
        }
        changed
    }

    /// Cancel and clear an in-flight `/btw` request, closing its dialog.
    pub fn cancel_btw(&mut self, state: &mut AppState) {
        if let Some(token) = self.btw_cancel_token.take() {
            token.cancel();
        }
        self.btw_rx = None;
        state.btw_dialog = None;
    }
}

/// Forward streamed deltas into the TUI update channel (local mode).
pub(super) struct ChannelBtwSink {
    tx: UnboundedSender<BtwUpdate>,
}

impl ChannelBtwSink {
    pub(super) fn new(tx: UnboundedSender<BtwUpdate>) -> Self {
        Self { tx }
    }
}

impl crate::gateway::BtwEventSink for ChannelBtwSink {
    fn on_delta(&self, delta: &str, reset: bool) {
        let _ = self.tx.send(BtwUpdate::Delta {
            delta: delta.to_string(),
            reset,
        });
    }
}
