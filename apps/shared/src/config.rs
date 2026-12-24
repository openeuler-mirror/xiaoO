//! 配置文件路径解析与文件读写的唯一入口。
//!
//! CLI / TUI / Daemon / ACP 共享同一套查找顺序：
//! `--config`（显式路径） > `XIAOO_CONFIG` 环境变量 > 平台默认路径。
//! 显式路径与 `XIAOO_CONFIG` 都视为“用户指定”，缺失时调用方应报错；
//! 平台默认路径缺失则允许按各端语义处理（CLI 可用纯参数运行）。
//!
//! 配置写入统一走临时同目录文件 + `rename`，必要时自动创建父目录；Unix 保留目标
//! 权限并使用 0600 初始权限，非 Unix 使用平台默认创建权限，避免崩溃截断已有配置。

use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config_lock::hidden_sibling;

pub use crate::config_defaults as defaults;
pub use crate::config_defaults::{
    default_config_dir, default_cron_jobs_dir, DEFAULT_AGENT_ID, DEFAULT_CONFIG_DIR_NAME,
    DEFAULT_CONFIG_FILE_NAME, DEFAULT_CRON_MAX_CONCURRENT_JOBS, DEFAULT_CRON_RETRY_DELAY_SECS,
    DEFAULT_CRON_TIMEOUT_SECS, DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT, DEFAULT_DASHBOARD_HOST,
    DEFAULT_DASHBOARD_PORT, DEFAULT_DASHBOARD_PORT_CONFLICT_ATTEMPTS, DEFAULT_FEISHU_BASE_URL,
    DEFAULT_INTERACTION_TIMEOUT_SECS, DEFAULT_MCP_AGENT_BEARER_TOKEN_ENV,
    DEFAULT_MCP_CHATBOT_BEARER_TOKEN_ENV, DEFAULT_MCP_CHATBOT_WORKSPACE,
    DEFAULT_MCP_IDLE_TIMEOUT_SECS, DEFAULT_MCP_REAPER_INTERVAL_SECS,
    DEFAULT_MCP_TIMEOUT_FLOOR_SECS, DEFAULT_OUTPUT_TOKENS, DEFAULT_TELEGRAM_BASE_URL,
    DEFAULT_TELEGRAM_POLLING_LIMIT, DEFAULT_TELEGRAM_POLLING_TIMEOUT_SECS,
};

/// 覆盖默认配置路径的环境变量。
pub const CONFIG_ENV_VAR: &str = "XIAOO_CONFIG";

/// 生效的配置路径来自哪一层查找。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPathSource {
    /// 命令行显式传入。
    Explicit,
    /// `XIAOO_CONFIG` 环境变量。
    Environment,
    /// 平台默认路径。
    Default,
}

/// 解析后的配置路径与来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConfigPath {
    pub path: PathBuf,
    pub source: ConfigPathSource,
}

impl ResolvedConfigPath {
    /// 用户是否显式指定了路径（命令行或环境变量）。
    ///
    /// 显式指定的文件不存在时必须报错，不能静默退回默认配置。
    pub fn is_explicit(&self) -> bool {
        self.source != ConfigPathSource::Default
    }
}

/// 空白字符串（含纯空白）视为未设置；非空白路径保持原样，不裁剪路径中的空格。
fn non_blank_os(value: Option<&OsStr>) -> Option<&OsStr> {
    value.filter(|value| {
        !value.is_empty() && value.to_str().is_none_or(|text| !text.trim().is_empty())
    })
}

fn explicit_or_env(
    explicit: Option<&Path>,
    env_value: Option<&OsStr>,
) -> Option<ResolvedConfigPath> {
    if let Some(path) = non_blank_os(explicit.map(Path::as_os_str)) {
        return Some(ResolvedConfigPath {
            path: PathBuf::from(path),
            source: ConfigPathSource::Explicit,
        });
    }
    if let Some(path) = non_blank_os(env_value) {
        return Some(ResolvedConfigPath {
            path: PathBuf::from(path),
            source: ConfigPathSource::Environment,
        });
    }
    None
}

/// 按统一优先级解析配置路径：显式参数 > `XIAOO_CONFIG` > 平台默认。
pub fn resolve_config_path(explicit: Option<&Path>) -> Result<ResolvedConfigPath> {
    let env_value = std::env::var_os(CONFIG_ENV_VAR);
    if let Some(resolved) = explicit_or_env(explicit, env_value.as_deref()) {
        return Ok(resolved);
    }
    Ok(ResolvedConfigPath {
        path: default_config_path()?,
        source: ConfigPathSource::Default,
    })
}

/// 可注入环境值与默认路径的纯解析入口，供调用方与测试复用。
pub fn resolve_config_path_with(
    explicit: Option<&Path>,
    env_value: Option<&OsStr>,
    default: &Path,
) -> ResolvedConfigPath {
    explicit_or_env(explicit, env_value).unwrap_or_else(|| ResolvedConfigPath {
        path: default.to_path_buf(),
        source: ConfigPathSource::Default,
    })
}

/// 平台默认配置文件路径。
pub fn default_config_path() -> Result<PathBuf> {
    Ok(default_config_dir()?.join(DEFAULT_CONFIG_FILE_NAME))
}

/// 读取配置文件文本；不存在返回 `Ok(None)`，其他 I/O 错误带路径上下文返回。
///
/// 读取与解析必须使用同一份内容（配置身份快照依赖该约束），调用方不要读两次。
pub fn read_config_file(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("failed to read config file {}", path.display()))
        }
    }
}

/// 原子写入配置文件：必要时创建父目录，同目录临时文件 + rename。
pub fn write_config_atomically(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
    }
    let temp_path = hidden_sibling(path, &unique_temp_suffix());
    let result =
        write_temp_file(&temp_path, content, path).and_then(|_| fs::rename(&temp_path, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result.with_context(|| format!("failed to write config file {}", path.display()))
}

fn unique_temp_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static CALL: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!(
        "tmp-{}-{}-{}",
        std::process::id(),
        nanos,
        CALL.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(unix)]
/// `create_new`（不跟随符号链接）、沿用目标权限位并 flush。
fn write_temp_file(temp_path: &Path, content: &str, dest: &Path) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp_path)?;
    if let Some(mode) = fs::metadata(dest)
        .ok()
        // Mask off the file-type bits; chmod only sees permission bits.
        .map(|meta| meta.permissions().mode() & 0o7777)
    {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    file.write_all(content.as_bytes())?;
    file.sync_all()
}

#[cfg(not(unix))]
/// `create_new`（不跟随符号链接）并 flush；非 Unix 使用平台默认创建权限。
fn write_temp_file(temp_path: &Path, content: &str, _dest: &Path) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_path)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
#[path = "../../../tests/unit/shared/config_test.rs"]
mod tests;
