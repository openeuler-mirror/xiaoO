//! 配置文件默认值的唯一来源。
//!
//! CLI / TUI / Daemon / ACP 与 daemon 的 `config_schema` 都从本模块取默认值，
//! 不要在入口或各端配置结构里复制字面量。底层 crate 自有的默认值仍需引用
//! 该 crate 的具名常量，再由本模块或 schema 复用。

use anyhow::{anyhow, Result};
use std::path::PathBuf;

/// `~/.config/xiaoo` 下的配置目录名。
pub const DEFAULT_CONFIG_DIR_NAME: &str = "xiaoo";
/// 配置文件名。
pub const DEFAULT_CONFIG_FILE_NAME: &str = "config.toml";

/// 未显式配置 agent id 时的默认值。
pub const DEFAULT_AGENT_ID: &str = "main";

/// 未设置 `[llm].max_tokens` 时的输出 token 预算。
pub const DEFAULT_OUTPUT_TOKENS: usize = 16_384;

/// Daemon 默认监听地址与端口。
pub const DEFAULT_DAEMON_HOST: &str = "127.0.0.1";
pub const DEFAULT_DAEMON_PORT: u16 = 18_080;

/// Dashboard 默认监听地址与端口。
pub const DEFAULT_DASHBOARD_HOST: &str = "127.0.0.1";
pub const DEFAULT_DASHBOARD_PORT: u16 = 28_081;
/// Dashboard 端口冲突时向上探测的最大次数。
pub const DEFAULT_DASHBOARD_PORT_CONFLICT_ATTEMPTS: u16 = 100;

/// `[channels].interaction_timeout_secs` 默认值。
pub const DEFAULT_INTERACTION_TIMEOUT_SECS: u64 = 600;

/// 渠道默认 API 基址与 Telegram 轮询默认值。
pub const DEFAULT_FEISHU_BASE_URL: &str = "https://open.feishu.cn";
pub const DEFAULT_TELEGRAM_BASE_URL: &str = "https://api.telegram.org";
pub const DEFAULT_TELEGRAM_POLLING_TIMEOUT_SECS: u64 = 50;
pub const DEFAULT_TELEGRAM_POLLING_LIMIT: u16 = 100;

/// `[mcp_server]` 默认 bearer token 环境变量名与 chatbot 工作区。
pub const DEFAULT_MCP_CHATBOT_BEARER_TOKEN_ENV: &str = "XIAOO_MCP_CHATBOT_TOKEN";
pub const DEFAULT_MCP_AGENT_BEARER_TOKEN_ENV: &str = "XIAOO_MCP_AGENT_TOKEN";
pub const DEFAULT_MCP_CHATBOT_WORKSPACE: &str = "~/.xiaoo/mcp-chatbot-empty";

/// `[mcp_server]` 超时默认值与下限（秒）。
pub const DEFAULT_MCP_IDLE_TIMEOUT_SECS: u64 = 600;
pub const DEFAULT_MCP_TIMEOUT_FLOOR_SECS: u64 = 300;
/// MCP runtime reaper 默认扫描间隔（秒）。
pub const DEFAULT_MCP_REAPER_INTERVAL_SECS: u64 = 30;

/// `[cron]` 默认并发、超时与单任务重试间隔。
pub const DEFAULT_CRON_MAX_CONCURRENT_JOBS: usize = 3;
pub const DEFAULT_CRON_TIMEOUT_SECS: u64 = 3600;
pub const DEFAULT_CRON_RETRY_DELAY_SECS: u64 = 60;
pub const DEFAULT_CRON_MAX_RETRIES: u32 = 0;

/// 平台配置根；配置文件和 `[cron].jobs_dir` 共用这一份解析。
pub(crate) fn platform_config_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        dirs::home_dir().map(|home| home.join(".config").join(DEFAULT_CONFIG_DIR_NAME))
    }

    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|dir| dir.join(DEFAULT_CONFIG_DIR_NAME))
    }

    #[cfg(not(any(unix, windows)))]
    {
        dirs::config_dir().map(|dir| dir.join(DEFAULT_CONFIG_DIR_NAME))
    }
}

/// 平台默认配置目录；平台根无法解析时返回错误。
pub fn default_config_dir() -> Result<PathBuf> {
    platform_config_dir().ok_or_else(|| anyhow!("unable to resolve platform config directory"))
}

/// `[cron].jobs_dir` 默认值：`<平台配置根>/cron`。
///
/// 平台根无法解析时返回错误，不再静默回退到依赖进程 cwd 的相对路径。
pub fn default_cron_jobs_dir() -> Result<String> {
    cron_jobs_dir_from(platform_config_dir())
}

pub(crate) fn cron_jobs_dir_from(platform_root: Option<PathBuf>) -> Result<String> {
    let root = platform_root.ok_or_else(|| {
        anyhow!("unable to resolve platform config directory for [cron].jobs_dir")
    })?;
    Ok(root.join("cron").to_string_lossy().into_owned())
}
