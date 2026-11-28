use std::sync::Arc;

use agent_contracts::tool::DiscoveredTool;

use super::super::ExecutionTimeout;
use super::executor::GrepExecutor;
use super::spec::GrepToolSpec;

pub(crate) fn discover_grep(timeout: ExecutionTimeout) -> DiscoveredTool {
    let spec = Arc::new(GrepToolSpec::with_timeout(timeout));
    let executor = GrepExecutor::with_timeout(Arc::clone(&spec), timeout);

    DiscoveredTool {
        spec,
        executor: Arc::new(executor),
    }
}
