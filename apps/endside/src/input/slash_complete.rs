//! Slash-command completion for the TUI chat input. Must stay in sync with
//! the slash-command dispatch in `input/event_key.rs` (plus the `/dir` /
//! `/cd` interception in `services/workspace.rs`).

use crate::input::Input;
use crate::services::command_loader::ExternalCommand;

pub struct SlashCommandSpec {
    pub name: &'static str,
    pub summary: &'static str,
}

/// Canonical slash commands (ASCII only).
pub const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "/btw",
        summary: "向当前会话上下文发起一次性侧问，不写入主对话（仅本地模式）。",
    },
    SlashCommandSpec {
        name: "/connect",
        summary: "打开 provider / model 选择窗口并连接当前后端。",
    },
    SlashCommandSpec {
        name: "/cron",
        summary: "管理 cron 定时任务：查看、配置、删除、启用/禁用。",
    },
    SlashCommandSpec {
        name: "/dir",
        summary: "切换当前工作目录（仅本地模式，remote 会话不支持）。",
    },
    SlashCommandSpec {
        name: "/delete",
        summary: "从当前会话中删除选定的对话。",
    },
    SlashCommandSpec {
        name: "/load",
        summary: "打开手动/自动存档列表；带名称时仅匹配手动存档。",
    },
    SlashCommandSpec {
        name: "/mcp",
        summary: "列出当前已配置的 MCP 服务端信息。",
    },
    SlashCommandSpec {
        name: "/models",
        summary: "在 config.toml 的 [[llm.models]] 条目间快速切换当前模型。",
    },
    SlashCommandSpec {
        name: "/new",
        summary: "清空当前对话上下文并创建一个新的 session。",
    },
    SlashCommandSpec {
        name: "/save",
        summary: "保存手动检查点；不带名称时自动生成唯一名称。",
    },
    SlashCommandSpec {
        name: "/remote",
        summary: "连接远端 gateway daemon，或使用 off/status/close 管理远端模式。",
    },
    SlashCommandSpec {
        name: "/sandbox",
        summary: "切换本地 sandbox backend，例如 Local 或 macOS Seatbelt。",
    },
    SlashCommandSpec {
        name: "/sessions",
        summary: "切换到当前远端 daemon 上的其它 session。可带 session_id 直接切换。",
    },
    SlashCommandSpec {
        name: "/skills",
        summary: "列出当前可用的 skills。",
    },
];

/// Prefix of the current line being edited (from `/` through cursor), if the line starts a slash command.
pub fn slash_typed_prefix(value: &str, cursor: usize) -> Option<String> {
    let (line_start, line_end) = line_char_bounds(value, cursor);
    let line_len = line_end.saturating_sub(line_start);
    let line_before_cursor = cursor.saturating_sub(line_start).min(line_len);
    let line_chars: Vec<char> = value.chars().skip(line_start).take(line_len).collect();
    let before_cursor: String = line_chars.iter().take(line_before_cursor).collect();
    let lead_ws = before_cursor
        .chars()
        .take_while(|c| c.is_whitespace())
        .count();
    let typed: String = before_cursor.chars().skip(lead_ws).collect();
    if typed.starts_with('/') {
        Some(typed)
    } else {
        None
    }
}

/// Commands whose canonical form starts with `typed` (ASCII case-insensitive).
/// Includes both built-in commands and external commands from `~/.xiaoo/commands/`.
pub fn candidates_for_prefix(typed: &str, external: &[ExternalCommand]) -> Vec<String> {
    let typed_lower = typed.to_ascii_lowercase();
    let mut result: Vec<String> = SLASH_COMMANDS
        .iter()
        .map(|spec| spec.name)
        .filter(|cmd| cmd.to_ascii_lowercase().starts_with(&typed_lower))
        .map(|s| s.to_string())
        .collect();
    for cmd in external {
        let slash_name = format!("/{}", cmd.name);
        if slash_name.to_ascii_lowercase().starts_with(&typed_lower) {
            result.push(slash_name);
        }
    }
    result
}

/// Look up a summary/description for a command name, checking built-in then external.
pub fn summary_for_command(command: &str, external: &[ExternalCommand]) -> Option<String> {
    if let Some(spec) = SLASH_COMMANDS
        .iter()
        .find(|spec| spec.name.eq_ignore_ascii_case(command))
    {
        return Some(spec.summary.to_string());
    }
    let name = command.strip_prefix('/').unwrap_or(command);
    external
        .iter()
        .find(|cmd| cmd.name.eq_ignore_ascii_case(name))
        .map(|cmd| cmd.description.clone())
}

/// Replace the slash token on the current line with `chosen` (full command string).
pub fn apply_slash_pick(input: &mut Input, chosen: &str) {
    let value = input.value();
    let cursor = input.cursor();
    let (line_start, line_end) = line_char_bounds(value, cursor);
    let line_len = line_end.saturating_sub(line_start);
    let line_before_cursor = cursor.saturating_sub(line_start).min(line_len);
    let line_chars: Vec<char> = value.chars().skip(line_start).take(line_len).collect();
    let before_cursor: String = line_chars.iter().take(line_before_cursor).collect();
    let lead_ws = before_cursor
        .chars()
        .take_while(|c| c.is_whitespace())
        .count();
    let replace_start = line_start + lead_ws;
    let replace_end = cursor;
    let new_value: String = value
        .chars()
        .take(replace_start)
        .chain(chosen.chars())
        .chain(value.chars().skip(replace_end))
        .collect();
    let new_cursor = replace_start + chosen.chars().count();
    *input = Input::default()
        .with_value(new_value)
        .with_cursor(new_cursor);
}

/// Tab: longest-prefix expand (bash-style), or single match. Returns `true` if the buffer changed.
pub fn apply_slash_tab(input: &mut Input, external: &[ExternalCommand]) -> bool {
    let value = input.value();
    let cursor = input.cursor();
    let Some(typed) = slash_typed_prefix(value, cursor) else {
        return false;
    };
    let candidates = candidates_for_prefix(&typed, external);
    if candidates.is_empty() {
        return false;
    }
    let refs: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
    let new_token = if refs.len() == 1 {
        refs[0].to_string()
    } else {
        longest_common_prefix(&refs)
    };
    if new_token == typed {
        return false;
    }
    apply_slash_pick(input, &new_token);
    true
}

fn line_char_bounds(s: &str, cursor: usize) -> (usize, usize) {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let cursor = cursor.min(n);
    let mut line_start = 0usize;
    for (i, &ch) in chars.iter().enumerate().take(cursor) {
        if ch == '\n' {
            line_start = i + 1;
        }
    }
    let mut line_end = n;
    for (j, &ch) in chars.iter().enumerate().skip(line_start) {
        if ch == '\n' {
            line_end = j;
            break;
        }
    }
    (line_start, line_end)
}

/// Longest byte-wise common prefix of `strs`, clamped to a UTF-8 char
/// boundary.
///
/// The byte-wise comparison is intentional (it is what bash does), but the
/// resulting length can land inside a multi-byte character when command names
/// are non-ASCII (e.g. `测一分享` / `测二分享` share `/测` plus one continuation
/// byte) — slicing there used to panic. Equal bytes always imply equal chars
/// up to the boundary, so clamping preserves the prefix semantics.
fn longest_common_prefix(strs: &[&str]) -> String {
    if strs.is_empty() {
        return String::new();
    }
    let first = strs[0].as_bytes();
    let mut len = first.len();
    for s in &strs[1..] {
        let b = s.as_bytes();
        len = len.min(
            first
                .iter()
                .zip(b.iter())
                .take_while(|(a, c)| a == c)
                .count(),
        );
    }
    let boundary = xiaoo_shared::text_bounds::floor_char_boundary(strs[0], len);
    strs[0][..boundary].to_string()
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/input/slash_complete_test.rs"]
mod tests;
