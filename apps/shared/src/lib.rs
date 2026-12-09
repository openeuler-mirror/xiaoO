pub mod backend;
pub mod builtin_agent_roles;
pub mod channels;
pub mod config_identity;
pub mod config_lock;
pub mod cron;
pub mod custom_tool_support;
pub mod daemon_protocol;
pub mod gateway;
pub mod hook_support;
pub mod host_identity;
pub mod llm_secrets;
pub mod lsp_support;
pub mod mcp_support;
pub mod plan;
pub mod runtime_checkpoint;
pub mod session_diff;
pub mod skills_support;
pub mod text_bounds;
pub mod text_utils;
pub mod toml_errors;

pub mod trace_support {
    pub use trace::{
        default_trace_db_path, inspect_recent_hook_executions, inspect_trace_database,
        HookExecutionDiagnosticSummary, TraceDiagnosticSummary,
    };
}

/// 共享 error.log 约定的门面转发:权威实现在 agent-types,endside
/// 受门面约束不能直接依赖底层 crate,必须经此转发获取。路径解析、
/// 0o600 权限与统一块框架(`append_error_log_block`)都在同一处,
/// 各写入方不得复制打开/落盘逻辑。
pub use agent_types::common::error_log::{append_error_log_block, error_log_path};

#[cfg(feature = "test-support")]
#[path = "../../../tests/unit/shared/testing.rs"]
pub mod testing;

pub use runtime_checkpoint::{
    RuntimeCheckoutRequest, RuntimeCheckoutResult, RuntimeCheckpointRequest,
    RuntimeCheckpointResult, RuntimeCheckpointSnapshotDeleteRequest,
    RuntimeCheckpointSnapshotDeleteResult, RuntimeCheckpointSummary, RuntimeExecRequest,
    RuntimeExecResult, RuntimePauseRequest, RuntimePauseResult, RuntimeReadFileRequest,
    RuntimeReadFileResult, RuntimeRecord, RuntimeResumeRequest, RuntimeResumeResult,
    RuntimeWriteFileRequest, RuntimeWriteFileResult,
};

/// Application entry points for executable writes and process creation.
pub mod process_support;
