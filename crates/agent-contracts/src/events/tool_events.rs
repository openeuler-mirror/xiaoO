use agent_types::common::ids::AgentId;
use agent_types::events::ToolLifecycleEvent;

pub trait ToolEventSink: Send + Sync {
    fn emit(&self, event: ToolLifecycleEvent);

    /// Replace this call's transient progress display with a complete frame.
    fn progress(&self, _call_id: &str, _message: &str) {}

    fn scoped_progress(&self, _agent_id: &AgentId, call_id: &str, message: &str) {
        self.progress(call_id, message);
    }
}
