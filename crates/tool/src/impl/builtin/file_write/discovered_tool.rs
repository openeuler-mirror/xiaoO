use std::sync::Arc;

use agent_contracts::tool::DiscoveredTool;
use tokio::sync::Mutex;

use super::executor::FileWriteExecutor;
use super::spec::FileWriteToolSpec;
use crate::r#impl::builtin::file_read::DedupStateStore;
use crate::r#impl::ToolRuntimeServices;

pub(crate) fn discover_file_write(
    services: ToolRuntimeServices,
    file_read_state: Arc<Mutex<DedupStateStore>>,
) -> DiscoveredTool {
    let spec = Arc::new(FileWriteToolSpec::new());
    let executor = FileWriteExecutor::new(Arc::clone(&spec), services, file_read_state);

    DiscoveredTool {
        spec,
        executor: Arc::new(executor),
    }
}
