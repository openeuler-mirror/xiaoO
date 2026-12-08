use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// 解析共享 error.log 的落盘位置,是所有写入方的 single source of truth。
///
/// llm-client 的流式错误块(`source=llm_stream_error`)与 endside 的 TUI
/// 错误条目(`source=remote_input` 等)写同一份文件;该约定一旦分叉,
/// 一次事故的线索会被拆进两个文件,所以不要在调用方复制这段逻辑。
///
/// XIAOO_ERROR_LOG 是运维重定向钩子(例如把日志收集到容器卷),未设置
/// 或为空时回落到按用户布局的 ~/.xiaoo/log/error.log;home 目录解析
/// 失败(无 HOME 的服务进程)时落到同构的相对路径布局,保证"提示消息
/// 指向的文件"与"实际写入的文件"始终一致。
pub fn error_log_path() -> PathBuf {
    if let Ok(path) = std::env::var("XIAOO_ERROR_LOG") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    dirs::home_dir()
        .map(|h| h.join(".xiaoo").join("log").join("error.log"))
        .unwrap_or_else(|| PathBuf::from(".xiaoo").join("log").join("error.log"))
}

/// 块分隔横幅宽度:所有 source 块共用的 `=` 行宽度。分叉会让同一份
/// 文件里出现两种块边界,grep 模式无法统一。
const BLOCK_RULE_WIDTH: usize = 60;

/// 以 0o600 创建(或追加打开)error.log 句柄。诊断块携带端点、请求
/// 标识与主机信息,不能停留在 umask 默认的宽松权限上;创建即收紧,
/// 避免"谁先建文件谁决定权限"的竞态。
pub fn create_error_log(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// [`create_error_log`] 之后尽力把权限收紧回 0o600:即使文件已被其他
/// 写入方以更宽松的权限创建,下一次写入也会尝试纠正。收紧是
/// best-effort——chmod 要求文件属主,XIAOO_ERROR_LOG 重定向到"进程
/// 可写但不属主"的目标(容器卷、root 预建文件)会 EPERM;此时诊断块
/// 仍照常落盘,失败仅告警,否则重定向场景会既丢块又丢调用方的定位
/// 话术,比权限暂不收紧更糟。
pub fn open_error_log(path: &Path) -> std::io::Result<File> {
    let file = create_error_log(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
            tracing::warn!("error.log 权限收紧失败(写入继续): {e}");
        }
    }
    Ok(file)
}

/// 以统一块框架把 `body`(多行文本,不带结尾换行)追加到 error.log:
///
/// ```text
/// (空行)
/// ============================================================
/// ===== <rfc3339> source=<source> =====
/// ============================================================
/// (空行)
/// <body 各行>
/// (空行)
/// ============================================================
/// (空行)
/// ```
///
/// 整块用单次 `write_all` 落盘(O_APPEND 下单次 write 原子),返回
/// `Ok` 即代表完整块在盘上;`source` 中的空白折叠为 `_`,保证块头
/// 可被 `grep 'source='` 稳定检索。错误(建目录失败/打开失败/写入
/// 失败)原样返回给调用方决定话术,llm-client 落 tracing、endside
/// 上屏、serverside 拼后缀,各自的用户面不同。
pub fn append_error_log_block(path: &Path, source: &str, body: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = open_error_log(path)?;
    let source = source.split_whitespace().collect::<Vec<_>>().join("_");
    let timestamp = chrono::Local::now().to_rfc3339();
    let rule = "=".repeat(BLOCK_RULE_WIDTH);
    let block = format!(
        "\n{rule}\n===== {timestamp} source={source} =====\n{rule}\n\n{body}\n\n{rule}\n\n"
    );
    file.write_all(block.as_bytes())
}
