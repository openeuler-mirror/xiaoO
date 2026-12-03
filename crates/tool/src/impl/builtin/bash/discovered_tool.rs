use std::sync::Arc;

use agent_contracts::tool::DiscoveredTool;

use super::super::ExecutionTimeout;
use super::executor::BashExecutor;
use super::spec::BashToolSpec;

pub(crate) fn discover_bash(timeout: ExecutionTimeout) -> DiscoveredTool {
    let spec = Arc::new(BashToolSpec::with_timeout(timeout));
    let executor = BashExecutor::with_timeout(Arc::clone(&spec), timeout);

    DiscoveredTool {
        spec,
        executor: Arc::new(executor),
    }
}
