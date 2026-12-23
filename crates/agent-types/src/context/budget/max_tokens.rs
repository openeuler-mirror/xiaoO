//! 校验模型的单轮输出上限与已解析的上下文窗口。各入口共享系统预留和错误信息。

use std::path::Path;

/// 输出占比超过该值时提示输入空间可能受限。
pub const MAX_REASONABLE_OUTPUT_RATIO: f64 = 0.5;

/// 系统提示的默认预留量。
pub const DEFAULT_SYSTEM_TOKEN_RESERVE: usize = 2048;

/// 预留量最多为窗口减一。极小窗口仍需校验能否同时容纳输入与输出。
pub fn system_reserve(window: usize) -> usize {
    DEFAULT_SYSTEM_TOKEN_RESERVE.min(window.saturating_sub(1))
}

/// 扣除完整的单轮输出上限和系统预留后，至少要留出一个输入 token。
pub fn validate_max_tokens_against_window(
    max_tokens: usize,
    window: usize,
    system_reserve: usize,
    model: &str,
    config_path: &Path,
    config_section: &str,
) -> Result<(), String> {
    if max_tokens.saturating_add(system_reserve) < window {
        return Ok(());
    }
    let reserve_clause = if system_reserve == 0 {
        String::new()
    } else {
        format!(
            "together with the system reserve of {} tokens, ",
            system_reserve
        )
    };
    // 窗口扣除预留后连 1 token 输出都容不下时，唯一能过门的 max_tokens 是 0，
    // 而两端配置层都禁止 0——此时"下调 max_tokens"是死胡同建议，改为直指
    // 窗口过小。
    if window.saturating_sub(system_reserve) <= 1 {
        return Err(format!(
            "the context window {} for model {} is too small: {}no positive max_tokens \
             value leaves space for input.\n\
             Configuration file: {}\n\
             Suggestions:\n\
               - Use a model with a larger context window",
            window,
            model,
            reserve_clause,
            config_path.display(),
        ));
    }
    Err(format!(
        "max_tokens {} is too large relative to the context window {} for model {}: \
         {}this would leave NO space for input.\n\
         Configuration file: {}\n\
         Suggestions:\n\
           - Reduce max_tokens (currently {}) in {} section",
        max_tokens,
        window,
        model,
        reserve_clause,
        config_path.display(),
        max_tokens,
        config_section,
    ))
}
