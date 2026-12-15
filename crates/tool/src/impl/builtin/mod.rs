mod ask_user_question;
mod bash;
mod count_text_length;
mod file_edit;
pub mod file_read;
mod file_write;
mod glob;
mod grep;
mod join_subagent;
mod lsp;
mod print_hello_world;
mod send_file;
mod skill;
mod spawn_subagent;
mod todo_write;
mod tool_source;
mod webfetch;
mod websearch;

#[cfg(test)]
#[path = "../../../../../tests/unit/tool/impl/builtin/test_support.rs"]
mod test_support;

use agent_contracts::backend::capability::filesystem::WriteMode;

pub use todo_write::{
    checkpoint_todos, open_todo_lines, restore_checkpoint_todos, CheckpointTodoItem,
};
pub use tool_source::BuiltinToolSource;

pub use file_edit::FILE_EDIT_TOOL_NAME;
pub use file_write::FILE_WRITE_TOOL_NAME;
pub use skill::{SKILL_NAME_INPUT_KEY, SKILL_TOOL_NAME};

/// 单个不可中断内置工具调用的最坏耗时上限（毫秒）：`bash` / `grep` / `webfetch` 可被各自的
/// `*_MAX_TIMEOUT_MS` 抬高，`websearch` 固定为 `DEFAULT_TIMEOUT_MS`。**这是下界**（串行批次
/// 求和、`lsp` / plugin 无上限），调用方必须自行 clamp 到硬上限。
pub fn max_uninterruptible_tool_timeout_ms() -> u64 {
    bash::max_timeout_ms()
        .max(grep::max_timeout_ms())
        .max(webfetch::max_timeout_ms())
        .max(websearch::DEFAULT_TIMEOUT_MS)
}

/// Input key carrying the target file path in the `file_write` / `file_edit`
/// schemas (same field for both tools). Anchored once here——the two specs'
/// JSON schemas, the typed inputs, and the agent loop's write-pivot
/// collection all reference this spelling.
pub const FILE_PATH_INPUT_KEY: &str = "file_path";

#[derive(Clone, Copy, Default)]
enum ExecutionTimeout {
    #[default]
    ToolDefault,
    Client(Option<u64>),
}

impl ExecutionTimeout {
    fn value(self, tool_default: impl FnOnce() -> u64) -> Option<u64> {
        match self {
            Self::ToolDefault => Some(tool_default()),
            Self::Client(timeout) => timeout,
        }
    }

    fn description(self, default_ms: impl FnOnce() -> u64, max_ms: impl FnOnce() -> u64) -> String {
        match self {
            Self::ToolDefault => format!(
                "Optional execution timeout in milliseconds. Defaults to {}ms and may not exceed {}ms.",
                default_ms(), max_ms(),
            ),
            Self::Client(Some(ms)) => format!(
                "Optional execution timeout in milliseconds. Defaults to {ms}ms and may not exceed {ms}ms.",
            ),
            Self::Client(None) => "Optional execution timeout in milliseconds. Unlimited when omitted.".into(),
        }
    }
}

fn preferred_overwrite_mode(supports_atomic_write: bool) -> WriteMode {
    if supports_atomic_write {
        WriteMode::AtomicOverwrite
    } else {
        WriteMode::Overwrite
    }
}

// Keep client results below the core's file-backed truncation threshold.
const CLIENT_RESULT_LIMIT: usize = 32 * 1024;

fn result_json<T: serde::Serialize>(output: &T, client: bool) -> serde_json::Result<String> {
    if !client {
        return serde_json::to_string(output);
    }

    Ok(client_result_json(output)?.unwrap_or_else(|| {
        r#"{"truncated":true,"message":"Client tool result exceeds the display limit. Request a narrower result."}"#
            .into()
    }))
}

fn client_result_json<T: serde::Serialize>(output: &T) -> serde_json::Result<Option<String>> {
    let mut writer = ClientResultWriter::default();
    match serde_json::to_writer(&mut writer, output) {
        Ok(()) => Ok(Some(
            String::from_utf8(writer.bytes).expect("JSON is UTF-8"),
        )),
        Err(_) if writer.exceeded => Ok(None),
        Err(error) => Err(error),
    }
}

/// The longest UTF-8 prefix that fits the escaped JSON string body budget.
fn json_string_prefix(text: &str, mut budget: usize) -> usize {
    for (index, ch) in text.char_indices() {
        let encoded = match ch {
            '\\' | '"' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
            '\0'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if encoded > budget {
            return index;
        }
        budget -= encoded;
    }
    text.len()
}

#[derive(Default)]
struct ClientResultWriter {
    bytes: Vec<u8>,
    exceeded: bool,
}

impl std::io::Write for ClientResultWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > CLIENT_RESULT_LIMIT - self.bytes.len() {
            self.exceeded = true;
            return Err(std::io::Error::other("client result limit exceeded"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub use ask_user_question::{
    validate_question_input, AnswerItem, AskUserQuestionInput, AskUserQuestionOutput,
    ConfirmAnswer, QuestionItem,
};
