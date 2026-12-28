use crate::context::PromptContext;
use agent_types::common::sanitize_prompt_field;

pub struct ChannelPromptSections<'a> {
    pub memory_prompt: &'a str,
    pub identity_prompt: &'a str,
    pub group_session_context: Option<&'a str>,
}

// Keep these markers in sync with apps/shared/src/gateway/workspace_prompt.rs.
const WORKSPACE_PROMPT_MARKER_BEGIN: &str = "<xiaoo_workspace_prompt>";
const WORKSPACE_PROMPT_MARKER_END: &str = "</xiaoo_workspace_prompt>";

// The repo map is appended to the base system prompt by the runtime resolver
// (see `compose_repo_map` in apps/shared/src/gateway/workspace_prompt.rs). It
// always begins with this header. The composer detects it by header so the
// repo map can be lifted out of the base block and rendered after the skills
// catalog — without persisting any marker into the saved system prompt.
const REPO_MAP_HEADER: &str = "## Repository map\nStatic overview of source files and their top-level definitions (not exhaustive; use glob/grep for full detail):";

const CHANNEL_MEMORY_WRITE_INSTRUCTION: &str =
    include_str!("prompts/channel_memory_write_instruction.md");
const CHANNEL_HONESTY_INSTRUCTION: &str = include_str!("prompts/channel_honesty_instruction.md");
const CHANNEL_FILE_INSTRUCTION: &str = include_str!("prompts/channel_file_instruction.md");
const CHANNEL_CONTEXT_BOUNDARY_INSTRUCTION: &str =
    include_str!("prompts/channel_context_boundary_instruction.md");

/// Compose the system prompt as cache-stable parts only: base prompt,
/// workspace rules, skills catalog, repo map when present, and the
/// environment block (constant within a session — the date is the fastest
/// mover at once per day). Returns the parts un-joined so callers can either
/// join them into a single string or feed the array to the
/// `*.Chat.system.transform` hooker.
///
/// Per-turn-volatile context (horizon, plan, memory) deliberately does NOT
/// render here: the system message is the first span of the token stream, so
/// any per-turn byte change in it would invalidate provider prefix caching
/// for the entire conversation history behind it. That context is composed by
/// [`compose_turn_context_reminder`] and injected as a trailing message
/// instead (see `builder_impl`), keeping the change point at the very end of
/// the prompt.
pub(crate) fn compose_system_sections(base_system: &str, context: &PromptContext) -> Vec<String> {
    let (base_system, workspace_prompt) = split_workspace_prompt_block(base_system);
    let (base_system, repo_map) = split_repo_map_section(&base_system);
    let mut stable = Vec::new();
    let base_system = base_system.trim();
    if !base_system.is_empty() {
        stable.push(base_system.to_string());
    }
    if let Some(workspace_prompt) = workspace_prompt {
        stable.push(workspace_prompt);
    }
    if let Some(skill_section) = compose_skill_section(context) {
        stable.push(skill_section);
    }
    // Repo map sits after the skills catalog so it does not split
    // `## Skills System` from `### Available Skills`. It is workspace-derived
    // and stable, so it stays in the cacheable prefix.
    if let Some(repo_map) = repo_map {
        stable.push(repo_map);
    }
    if let Some(environment) = compose_environment_section(context) {
        stable.push(environment);
    }
    stable
}

/// The per-turn dynamic block: remaining-budget horizon, the live plan from
/// the `todo_write` store, pinned instructions, and recalled memory — wrapped
/// in `<system-reminder>` tags so the model reads it as runtime-injected
/// state, not user-authored text.
///
/// Rendered as the LAST message of each request (ephemeral, never persisted
/// into session history). Because it sits at the tail of the token stream,
/// its per-turn churn invalidates nothing before it: the system prompt and
/// the whole conversation history remain a byte-identical prefix and keep
/// hitting provider prefix caches.
pub(crate) fn compose_turn_context_reminder(context: &PromptContext) -> Option<String> {
    let mut blocks = Vec::new();
    if let Some(section) = compose_compaction_section(context) {
        blocks.push(section);
    }
    if let Some(section) = compose_progress_section(context) {
        blocks.push(section);
    }
    if let Some(section) = compose_plan_section(context) {
        blocks.push(section);
    }
    if let Some(section) = compose_instructions_section(context) {
        blocks.push(section);
    }
    if let Some(section) = compose_memory_section(context) {
        blocks.push(section);
    }
    if blocks.is_empty() {
        None
    } else {
        Some(format!(
            "<system-reminder>\n# Context\nAuto-injected runtime state for this turn (not authored by the user); the latest reminder supersedes any earlier ones.\n\n{}\n</system-reminder>",
            blocks.join("\n\n")
        ))
    }
}

fn compose_compaction_section(context: &PromptContext) -> Option<String> {
    let snippet = context
        .memory_snippets
        .iter()
        .find(|snippet| snippet.source == "compacted")?;
    let content = snippet.content.trim();
    if content.is_empty() {
        return None;
    }
    Some(format!("## Context reset\n{}", content))
}

/// Remaining-horizon notice: turns and tokens consumed so far, with a wrap-up
/// nudge as the turn cap approaches so the model commits its best partial result.
/// Rendered from the `horizon` snippet the agent loop injects each turn.
fn compose_progress_section(context: &PromptContext) -> Option<String> {
    let snippet = context
        .memory_snippets
        .iter()
        .find(|snippet| snippet.source == "horizon")?;
    let content = snippet.content.trim();
    if content.is_empty() {
        return None;
    }
    Some(format!("## Progress\n{}", content))
}

/// Live plan: the open `todo_write` items, re-injected every turn so plan state
/// is load-bearing context rather than a write-only decoration.
fn compose_plan_section(context: &PromptContext) -> Option<String> {
    let items: Vec<&str> = context
        .memory_snippets
        .iter()
        .filter(|snippet| snippet.source == "plan")
        .map(|snippet| snippet.content.trim())
        .filter(|content| !content.is_empty())
        .collect();
    if items.is_empty() {
        return None;
    }
    let mut section = String::from(
        "## Active plan\nOpen items from your todo list — keep working until each is done or you update the plan with todo_write:",
    );
    for item in items {
        section.push_str("\n- ");
        section.push_str(item);
    }
    Some(section)
}

pub fn compose_system_text(base_system: &str, context: &PromptContext) -> String {
    compose_system_sections(base_system, context).join("\n\n")
}

pub fn compose_channel_system_prompt(sections: ChannelPromptSections<'_>) -> String {
    let mut parts = vec![
        CHANNEL_CONTEXT_BOUNDARY_INSTRUCTION.trim().to_string(),
        CHANNEL_MEMORY_WRITE_INSTRUCTION.trim().to_string(),
        CHANNEL_HONESTY_INSTRUCTION.trim().to_string(),
        CHANNEL_FILE_INSTRUCTION.trim().to_string(),
    ];

    let identity_prompt = sections.identity_prompt.trim();
    if !identity_prompt.is_empty() {
        parts.push(format!("## 当前群成员身份\n\n{}", identity_prompt));
    }

    let memory_prompt = sections.memory_prompt.trim();
    if !memory_prompt.is_empty() {
        parts.push(format!("## 长期记忆与稳定背景\n\n{}", memory_prompt));
    }

    if let Some(group_session_context) = sections.group_session_context {
        let group_session_context = group_session_context.trim();
        if !group_session_context.is_empty() {
            parts.push(format!(
                "## 群聊背景片段（仅作参考，非当前问题本身）\n\n{}",
                group_session_context
            ));
        }
    }

    parts.join("\n\n")
}

fn split_workspace_prompt_block(base_system: &str) -> (String, Option<String>) {
    let base_system = base_system.trim();
    let Some(start_index) = base_system.find(WORKSPACE_PROMPT_MARKER_BEGIN) else {
        return (base_system.to_string(), None);
    };

    let workspace_start = start_index + WORKSPACE_PROMPT_MARKER_BEGIN.len();
    let Some(relative_end_index) = base_system[workspace_start..].find(WORKSPACE_PROMPT_MARKER_END)
    else {
        return (base_system.to_string(), None);
    };
    let workspace_end = workspace_start + relative_end_index;

    let workspace_prompt = base_system[workspace_start..workspace_end].trim();
    let before = base_system[..start_index].trim();
    let after = base_system[workspace_end + WORKSPACE_PROMPT_MARKER_END.len()..].trim();

    let mut remaining_sections = Vec::new();
    if !before.is_empty() {
        remaining_sections.push(before.to_string());
    }
    if !after.is_empty() {
        remaining_sections.push(after.to_string());
    }

    (
        remaining_sections.join("\n\n"),
        (!workspace_prompt.is_empty()).then(|| workspace_prompt.to_string()),
    )
}

/// Lift the repo map out of the base system string so the composer can
/// reposition it after the skills catalog. The resolver appends the repo map
/// (produced by `compose_repo_map`) to the base prompt; that block always
/// begins with `REPO_MAP_HEADER`. We detect it by header — no marker is
/// persisted into the saved system prompt. Everything from the header to the
/// end of the base is treated as the repo map (it is always appended last).
fn split_repo_map_section(base_system: &str) -> (String, Option<String>) {
    let base_system = base_system.trim();
    let Some(start_index) = base_system.find(REPO_MAP_HEADER) else {
        return (base_system.to_string(), None);
    };

    let before = base_system[..start_index].trim();
    let repo_map = base_system[start_index..].trim();

    let base = (!before.is_empty()).then(|| before.to_string());
    let repo = (!repo_map.is_empty()).then(|| repo_map.to_string());
    (base.unwrap_or_default(), repo)
}

fn compose_environment_section(context: &PromptContext) -> Option<String> {
    let mut lines = Vec::new();

    if !context.environment.model.trim().is_empty() {
        lines.push(format!("- model: {}", context.environment.model));
    }
    if !context.environment.agent_id.trim().is_empty() {
        lines.push(format!("- agent_id: {}", context.environment.agent_id));
    }
    if !context.environment.date.trim().is_empty() {
        lines.push(format!("- today: {}", context.environment.date));
    }

    if !context.environment.cwd.trim().is_empty() {
        lines.push(format!("- cwd: {}", context.environment.cwd));
    }

    if let Some(workspace_root) = context.environment.workspace_root.as_deref() {
        if !workspace_root.trim().is_empty() {
            lines.push(format!("- workspace_root: {}", workspace_root));
        }
    }

    if lines.is_empty() {
        None
    } else {
        Some(format!("## Environment\n{}", lines.join("\n")))
    }
}

/// Recalled memory: facts the agent loop pins into context, re-surfaced every
/// turn. Excludes the `horizon`/`plan`/`compacted` snippets, which render in
/// their own sections.
fn compose_memory_section(context: &PromptContext) -> Option<String> {
    let lines: Vec<String> = context
        .memory_snippets
        .iter()
        .filter(|snippet| {
            snippet.source != "horizon" && snippet.source != "plan" && snippet.source != "compacted"
        })
        .filter(|snippet| !snippet.content.trim().is_empty())
        .map(|snippet| {
            let label = snippet.source.trim().replace(':', "/");
            if label.is_empty() {
                snippet.content.trim().to_string()
            } else {
                format!("[{}] {}", label, snippet.content.trim())
            }
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(format!("## Memory\n{}", lines.join("\n")))
}

fn compose_instructions_section(context: &PromptContext) -> Option<String> {
    if context.instructions.is_empty() {
        return None;
    }
    let lines: Vec<String> = context
        .instructions
        .iter()
        .map(|instruction| {
            format!(
                "- {}: {}",
                instruction.source.trim(),
                instruction.content.trim()
            )
        })
        .collect();
    Some(format!("## Instructions\n{}", lines.join("\n")))
}

fn compose_skill_section(context: &PromptContext) -> Option<String> {
    // disable_model_invocation = 仅用户可 /skill-name 触发，模型侧无法调用
    // （skill 执行器会拒绝）。系统提示是模型侧视图，列出这类 skill 只会
    // 引导模型做必然失败的调用，故过滤；用户侧视图（/skills、管理目录）
    // 不过滤，仍展示全部。
    // 可信边界：skill 元数据（skill_id / description）是第三方可写内容，
    // 插值前一律过 `sanitize_prompt_field`（与 L2 发现提示同源，见
    // agent-types 的 text_sanitize）——换行折叠防伪 system prompt 段落
    // 结构、闭合标签中和防逃逸提醒包裹层。截断已在 registry 快照完成
    // （截断后文本可能残留不完整的闭合标签前缀，不构成合法闭合形式）。
    let lines: Vec<String> = context
        .skill_snippets
        .iter()
        .filter(|snippet| !snippet.disable_model_invocation)
        .map(|snippet| {
            format!(
                "- {}: {}",
                sanitize_prompt_field(snippet.skill_id.trim()),
                sanitize_prompt_field(snippet.description.trim())
            )
        })
        .collect();
    if lines.is_empty() {
        return None;
    }

    let mut section = String::from("### Available Skills\n\nInvoke skills by name using `skill` tool or `/skill-name` command.\n");
    section.push_str(&lines.join("\n"));
    Some(section)
}

#[cfg(test)]
#[path = "../../../tests/unit/prompt/compose_test.rs"]
mod tests;
