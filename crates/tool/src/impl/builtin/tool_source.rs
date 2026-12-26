use std::sync::Arc;

use agent_contracts::tool::{DiscoveredTool, ToolSource};
use tokio::sync::Mutex;

use super::ask_user_question::discover_ask_user_question;
use super::bash::discover_bash;
use super::count_text_length::discover_count_text_length;
use super::file_edit::discover_file_edit;
use super::file_read::{discover_file_read, DedupStateStore};
use super::file_write::discover_file_write;
use super::glob::discover_glob;
use super::grep::discover_grep;
use super::join_subagent::discover_join_subagent;
use super::lsp::discover_lsp;
use super::print_hello_world::discover_print_hello_world;
use super::send_file::discover_send_file;
use super::skill::discover_skill;
use super::spawn_subagent::discover_spawn_subagent;
use super::todo_write::discover_todo_write;
use super::webfetch::discover_webfetch;
use super::websearch::discover_web_search;
use crate::r#impl::ToolRuntimeServices;

pub struct BuiltinToolSource {
    services: ToolRuntimeServices,
    bash_timeout: super::ExecutionTimeout,
    grep_timeout: super::ExecutionTimeout,
    file_read_state: Arc<Mutex<DedupStateStore>>,
}

impl BuiltinToolSource {
    pub fn new(services: ToolRuntimeServices) -> Self {
        Self {
            services,
            bash_timeout: Default::default(),
            grep_timeout: Default::default(),
            file_read_state: Arc::new(Mutex::new(DedupStateStore::new())),
        }
    }

    pub fn with_client_timeouts(mut self, bash_ms: Option<u64>, grep_ms: Option<u64>) -> Self {
        self.bash_timeout = super::ExecutionTimeout::Client(bash_ms);
        self.grep_timeout = super::ExecutionTimeout::Client(grep_ms);
        self
    }

    pub async fn invalidate_file_reads(&self) {
        *self.file_read_state.lock().await = DedupStateStore::default();
    }
}

impl ToolSource for BuiltinToolSource {
    fn discover(&self) -> Vec<DiscoveredTool> {
        vec![
            discover_ask_user_question(),
            discover_print_hello_world(),
            discover_count_text_length(),
            discover_file_edit(self.services.clone(), Arc::clone(&self.file_read_state)),
            discover_file_read(self.services.clone(), Arc::clone(&self.file_read_state)),
            discover_file_write(self.services.clone(), Arc::clone(&self.file_read_state)),
            discover_bash(self.bash_timeout),
            discover_glob(),
            discover_grep(self.grep_timeout),
            discover_webfetch(),
            discover_web_search(),
            discover_spawn_subagent(self.services.clone()),
            discover_join_subagent(self.services.clone()),
            discover_skill(),
            discover_todo_write(),
            discover_send_file(),
            discover_lsp(self.services.clone()),
        ]
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/tool/impl/builtin/tool_source_test.rs"]
mod tests;
