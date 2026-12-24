use crate::input::Input;
use ratatui::widgets::ScrollbarState;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};
use xiaoo_shared::session_diff::FileChangeDelta as SharedFileChangeDelta;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExecutionStatus {
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChangeDelta {
    pub file_path: String,
    pub additions: u32,
    pub deletions: u32,
}

impl From<SharedFileChangeDelta> for FileChangeDelta {
    fn from(delta: SharedFileChangeDelta) -> Self {
        Self {
            file_path: delta.file_path,
            additions: delta.additions,
            deletions: delta.deletions,
        }
    }
}

impl From<FileChangeDelta> for SharedFileChangeDelta {
    fn from(delta: FileChangeDelta) -> Self {
        Self {
            file_path: delta.file_path,
            additions: delta.additions,
            deletions: delta.deletions,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolExecutionUpdate {
    pub call_id: String,
    pub tool: String,
    pub summary: String,
    pub args_preview: String,
    pub command_preview: Option<String>,
    pub command: Option<String>,
    pub detail: String,
    pub status: ToolExecutionStatus,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub file_change: Option<FileChangeDelta>,
}

pub use xiaoo_shared::plan::{TodoDisplayStatus, TodoSnapshotUpdate};

#[derive(Debug, Clone)]
pub struct ToolMessageState {
    pub call_id: String,
    pub tool: String,
    pub summary: String,
    pub args_preview: String,
    pub command_preview: Option<String>,
    pub command: Option<String>,
    pub detail: String,
    pub expanded: bool,
    pub status: ToolExecutionStatus,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct TodoMessageState {
    pub title: String,
    pub items: Vec<(TodoDisplayStatus, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedTurn {
    pub prompt: String,
    /// Slash-command metadata when the queued turn originated from a
    /// `~/.xiaoo/commands/<name>.md` invocation; `None` for free-form input.
    /// Carried through the queue so `*.Chat.command.before` still fires when
    /// the turn is dequeued after the running turn finishes.
    pub command_context: Option<xiaoo_api::chat::CommandContext>,
    /// Cross-turn `send_prompt` chain depth. `0` for user-typed turns
    /// (resets the chain). When a `SendPrompt` hook action is enqueued
    /// because a turn is already running, the daemon-stamped
    /// `action.chain_depth` is carried here so `start_next_queued_turn`
    /// relays it back to the daemon via `RuntimeTurnRequest.chain_depth`.
    pub chain_depth: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CompletionCheckMessageState {
    pub reason: String,
    pub missing_information: String,
    pub next_step_hint: String,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: MessageRole,
    pub content: String,
    pub thinking_content: String,
    pub timestamp: chrono::DateTime<chrono::Local>,
    pub is_streaming: bool,
    pub tool_state: Option<ToolMessageState>,
    pub completion_check_state: Option<CompletionCheckMessageState>,
    pub render_revision: u64,
    /// Horizontal display-column window start applied to this message's wide
    /// markdown tables (see `render::markdown::render_markdown_with_horiz`).
    ///
    /// Stored on the message rather than in an index-keyed side table so the
    /// window travels with the message: deleting turns, switching between the
    /// main transcript and subagent lanes, and session resets can all move or
    /// replace messages without leaving a stale offset behind.
    ///
    /// All wide tables of one message share this one window (v1); each table
    /// re-clamps it against its own natural width at render time.
    pub table_horiz_offset: usize,
    /// Display-only cutoff notice, regenerated on every transcript rebuild.
    pub notice_kind: Option<CutoffKind>,
    /// `ChatMessage::timestamp_ms` this entry was rebuilt from (for a notice:
    /// the message it explains); `None` for TUI-created entries.
    pub source_message_timestamp_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MessageRole {
    User,
    Assistant,
    System,
    Error,
    Tool,
}

/// Which soft termination a notice explains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutoffKind {
    /// The provider cut the round off at its output cap.
    OutputBudget,
    /// The loop stopped at its turn-count cap.
    MaxTurns,
}

/// Which config file runs the turn a cutoff notice points the user at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnConfigOrigin {
    Local,
    Daemon,
}

impl TurnConfigOrigin {
    pub fn from_remote(remote: bool) -> Self {
        if remote {
            Self::Daemon
        } else {
            Self::Local
        }
    }

    fn config_label(self) -> &'static str {
        match self {
            Self::Local => "this TUI's config",
            Self::Daemon => "the daemon's config",
        }
    }
}

/// Notice copy; `{config}` and the token placeholders are filled per cutoff.
const OUTPUT_BUDGET_NOTICE: &str = "This turn was cut off by the output token limit, so the task \
     is incomplete (reasoning {reasoning_tokens} tokens, visible output {visible_tokens} tokens). \
     Raise the output limit — `[llm].max_tokens` in {config} — and retry.";

const MAX_TURNS_NOTICE: &str =
    "This turn stopped because the maximum number of turns was reached, \
     so the task is incomplete. Raise the turn limit — `[agent.<role>].max_turns` for the active \
     agent role in {config} — and retry.";

fn fill_notice(template: &str, origin: TurnConfigOrigin) -> String {
    template.replace("{config}", origin.config_label())
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            content: content.into(),
            thinking_content: String::new(),
            timestamp: chrono::Local::now(),
            is_streaming: false,
            tool_state: None,
            completion_check_state: None,
            render_revision: 0,
            table_horiz_offset: 0,
            notice_kind: None,
            source_message_timestamp_ms: None,
        }
    }

    pub fn assistant_streaming() -> Self {
        Self {
            role: MessageRole::Assistant,
            content: String::new(),
            thinking_content: String::new(),
            timestamp: chrono::Local::now(),
            is_streaming: true,
            tool_state: None,
            completion_check_state: None,
            render_revision: 0,
            table_horiz_offset: 0,
            notice_kind: None,
            source_message_timestamp_ms: None,
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::System,
            content: content.into(),
            thinking_content: String::new(),
            timestamp: chrono::Local::now(),
            is_streaming: false,
            tool_state: None,
            completion_check_state: None,
            render_revision: 0,
            table_horiz_offset: 0,
            notice_kind: None,
            source_message_timestamp_ms: None,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Error,
            content: content.into(),
            thinking_content: String::new(),
            timestamp: chrono::Local::now(),
            is_streaming: false,
            tool_state: None,
            completion_check_state: None,
            render_revision: 0,
            table_horiz_offset: 0,
            notice_kind: None,
            source_message_timestamp_ms: None,
        }
    }

    /// Notice for a turn the provider cut off at its output cap.
    pub fn budget_exhausted_notice(
        anchor_timestamp_ms: Option<u64>,
        reasoning_tokens: u64,
        visible_tokens: u64,
        origin: TurnConfigOrigin,
    ) -> Self {
        Self::notice(
            CutoffKind::OutputBudget,
            fill_notice(OUTPUT_BUDGET_NOTICE, origin)
                .replace("{reasoning_tokens}", &reasoning_tokens.to_string())
                .replace("{visible_tokens}", &visible_tokens.to_string()),
            anchor_timestamp_ms,
        )
    }

    /// Notice for a turn the loop stopped at its turn-count cap.
    pub fn max_turns_reached_notice(
        anchor_timestamp_ms: Option<u64>,
        origin: TurnConfigOrigin,
    ) -> Self {
        Self::notice(
            CutoffKind::MaxTurns,
            fill_notice(MAX_TURNS_NOTICE, origin),
            anchor_timestamp_ms,
        )
    }

    /// Display-only `Error`-styled entry; unanchored it trails the transcript.
    fn notice(
        kind: CutoffKind,
        content: impl Into<String>,
        anchor_timestamp_ms: Option<u64>,
    ) -> Self {
        Self {
            notice_kind: Some(kind),
            source_message_timestamp_ms: anchor_timestamp_ms,
            ..Self::error(content)
        }
    }

    pub fn tool_event(update: ToolExecutionUpdate) -> Self {
        Self {
            role: MessageRole::Tool,
            content: String::new(),
            thinking_content: String::new(),
            timestamp: chrono::Local::now(),
            is_streaming: false,
            tool_state: Some(ToolMessageState {
                call_id: update.call_id,
                tool: update.tool,
                summary: update.summary,
                args_preview: update.args_preview,
                command_preview: update.command_preview,
                command: update.command,
                detail: update.detail,
                expanded: false,
                status: update.status,
                exit_code: update.exit_code,
                duration_ms: update.duration_ms,
            }),
            completion_check_state: None,
            render_revision: 0,
            table_horiz_offset: 0,
            notice_kind: None,
            source_message_timestamp_ms: None,
        }
    }

    pub fn set_content(&mut self, content: impl Into<String>) {
        self.content = content.into();
        self.mark_render_dirty();
    }

    pub fn append_content(&mut self, chunk: &str) {
        self.content.push_str(chunk);
        self.mark_render_dirty();
    }

    pub fn set_thinking_content(&mut self, content: impl Into<String>) {
        self.thinking_content = content.into();
        self.mark_render_dirty();
    }

    pub fn set_streaming(&mut self, streaming: bool) {
        if self.is_streaming != streaming {
            self.is_streaming = streaming;
            self.mark_render_dirty();
        }
    }

    pub fn mark_render_dirty(&mut self) {
        self.render_revision = self.render_revision.wrapping_add(1);
    }
}

/// Re-inserts a rebuilt transcript's cutoff notices right after the entries they
/// are anchored to. A notice whose anchor left `history` is dropped; one whose
/// anchor rendered nothing trails the transcript, in history order.
pub fn insert_cutoff_notices(
    messages: &mut Vec<Message>,
    notices: xiaoo_api::runtime::checkpoint::RestoreTruncation,
    origin: TurnConfigOrigin,
    history: &[xiaoo_api::chat::ChatMessage],
) {
    if notices.output_budget_truncations.is_empty()
        && notices.max_turns_reached_message_timestamps_ms.is_empty()
    {
        return;
    }

    let mut pending: Vec<(u64, Message)> = Vec::with_capacity(
        notices.output_budget_truncations.len()
            + notices.max_turns_reached_message_timestamps_ms.len(),
    );
    for truncation in &notices.output_budget_truncations {
        let anchor = truncation.message_timestamp_ms;
        pending.push((
            anchor,
            Message::budget_exhausted_notice(
                Some(anchor),
                truncation.reasoning_tokens,
                truncation.visible_tokens,
                origin,
            ),
        ));
    }
    for anchor in &notices.max_turns_reached_message_timestamps_ms {
        pending.push((
            *anchor,
            Message::max_turns_reached_notice(Some(*anchor), origin),
        ));
    }

    // Last entry per anchor: two entries can share a millisecond.
    let mut last_entry_by_anchor: HashMap<u64, usize> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        if let Some(anchor) = message.source_message_timestamp_ms {
            last_entry_by_anchor.insert(anchor, index);
        }
    }
    // Last history position per anchor: orders the notices that trail.
    let mut last_history_by_anchor: HashMap<u64, usize> = HashMap::new();
    for (index, message) in history.iter().enumerate() {
        last_history_by_anchor.insert(message.timestamp_ms, index);
    }

    let mut after_entry: Vec<(usize, Message)> = Vec::with_capacity(pending.len());
    let mut trailing: Vec<(usize, Message)> = Vec::new();
    for (anchor, notice) in pending {
        if let Some(index) = last_entry_by_anchor.get(&anchor) {
            after_entry.push((*index, notice));
        } else if let Some(index) = last_history_by_anchor.get(&anchor) {
            trailing.push((*index, notice));
        }
    }
    // Stable, so notices sharing an entry (or an anchor) keep marker order.
    after_entry.sort_by_key(|(index, _)| *index);
    trailing.sort_by_key(|(index, _)| *index);

    // Back to front, so the earlier indices stay valid.
    for (index, notice) in after_entry.into_iter().rev() {
        messages.insert(index + 1, notice);
    }
    messages.extend(trailing.into_iter().map(|(_, notice)| notice));
}

/// Appends a live turn's notice unless the same kind is already anchored to the
/// same message (copy is not compared: two cutoffs of one kind share their text).
pub fn push_live_cutoff_notice(messages: &mut Vec<Message>, notice: Message) {
    let duplicate = notice
        .notice_kind
        .zip(notice.source_message_timestamp_ms)
        .is_some_and(|(kind, anchor)| {
            messages.iter().any(|message| {
                message.notice_kind == Some(kind)
                    && message.source_message_timestamp_ms == Some(anchor)
            })
        });
    if !duplicate {
        messages.push(notice);
    }
}

/// Reconstruct TUI display `Message`s from the daemon-side LLM conversation
/// context (`LoopStateSnapshot.messages`). Used when switching to a remote
/// session that already has history so the user sees the prior turns
/// instead of a blank transcript.
///
/// Lossy by design: the daemon only stores the LLM-facing
/// `ChatMessage`s (role + content blocks + reasoning_content), not the
/// TUI's rich per-message metadata (render revisions, subagent lane
/// layout, completion-check state, etc.). What we recover:
/// - User text → `Message::user`
/// - Assistant text + `reasoning_content` → `Message::assistant` (with
///   thinking content)
/// - Tool results → `Message::tool_event` with args pulled from the
///   matching earlier `ToolUse` block (same `call_id`)
///
/// System messages are dropped: they are internal LLM context (system
/// prompt, tool descriptions) and not part of the user-visible chat
/// transcript the TUI maintains.
pub fn messages_from_chat_messages(messages: Vec<xiaoo_api::chat::ChatMessage>) -> Vec<Message> {
    use xiaoo_api::chat::{ContentBlock, MessageRole};

    // First pass: collect ToolUse (tool_name, args) keyed by call_id so the
    // ToolResult pass can attach the original invocation args to the same
    // tool card. The LLM context stores the call (Assistant role with
    // ToolUse block) and the result (Tool role with ToolResult block) in
    // separate ChatMessages; the TUI display wants a single tool card per
    // call_id showing both args and output.
    let mut tool_args: HashMap<String, (String, String)> = HashMap::new();
    for msg in &messages {
        if !matches!(msg.role, MessageRole::Assistant) {
            continue;
        }
        for block in &msg.blocks {
            if let ContentBlock::ToolUse {
                call_id,
                tool_name,
                input,
            } = block
            {
                let args_preview = input.to_string();
                tool_args.insert(call_id.clone(), (tool_name.clone(), args_preview));
            }
        }
    }

    let mut result: Vec<Message> = Vec::new();
    for msg in messages {
        let source_message_timestamp_ms = Some(msg.timestamp_ms);
        if !msg.projects_to_transcript_entry() {
            continue;
        }
        match msg.role {
            MessageRole::System => continue,
            MessageRole::User => {
                let text: String = msg
                    .blocks
                    .into_iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let mut message = Message::user(text);
                message.source_message_timestamp_ms = source_message_timestamp_ms;
                result.push(message);
            }
            MessageRole::Assistant => {
                let text: String = msg
                    .blocks
                    .into_iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let mut message = Message::assistant_streaming();
                message.set_content(text);
                message.set_streaming(false);
                if let Some(reasoning) = msg.reasoning_content {
                    message.set_thinking_content(reasoning);
                }
                message.source_message_timestamp_ms = source_message_timestamp_ms;
                result.push(message);
            }
            MessageRole::Tool => {
                for block in msg.blocks {
                    if let ContentBlock::ToolResult {
                        call_id,
                        tool_name,
                        output,
                        is_error,
                    } = block
                    {
                        let (tool, args_preview) = tool_args
                            .remove(&call_id)
                            .unwrap_or((tool_name, String::new()));
                        let update = ToolExecutionUpdate {
                            call_id,
                            tool,
                            summary: if is_error {
                                "tool failed".to_string()
                            } else {
                                "tool completed".to_string()
                            },
                            args_preview,
                            command_preview: None,
                            command: None,
                            detail: output,
                            status: if is_error {
                                ToolExecutionStatus::Failed
                            } else {
                                ToolExecutionStatus::Completed
                            },
                            exit_code: None,
                            duration_ms: None,
                            file_change: None,
                        };
                        let mut message = Message::tool_event(update);
                        message.source_message_timestamp_ms = source_message_timestamp_ms;
                        result.push(message);
                    }
                }
            }
        }
    }
    result
}

pub struct ChatState {
    pub messages: Vec<Message>,
    pub input: Input,
    /// Persisted user input history, ordered from oldest to newest.
    pub input_history: Vec<String>,
    /// Current input-history cursor, indexing into `input_history`.
    pub input_history_cursor: Option<usize>,
    /// Draft text to restore after navigating back to the newest history edge.
    pub input_history_draft: String,
    pub pending_turns: VecDeque<QueuedTurn>,
    /// Line-based scroll: number of lines skipped from the top of the message list.
    pub scroll_offset: usize,
    pub scrollbar_state: ScrollbarState,
    pub is_loading: bool,
    pub available_providers: Vec<ProviderInfo>,
    /// Per-provider official model-list fetch state (absent = `Builtin`).
    /// Reset by `build_chat_state` on session/workspace switch, like
    /// `available_providers`.
    pub provider_model_status: BTreeMap<String, ModelListState>,
    /// When true, view stays at bottom when new content arrives (e.g. streaming).
    pub stick_to_bottom: bool,
    /// Total line count of the message list (updated each render).
    pub total_lines: usize,
    /// Inner height of the Messages area (updated each render) for scroll clamping.
    pub last_visible_height: usize,
    /// True while user is dragging the scrollbar thumb.
    pub scrollbar_dragging: bool,
    pub subagent_lanes: BTreeMap<String, SubagentLaneState>,
    pub active_subagent_stack: Vec<String>,
}

pub struct SubagentLaneState {
    pub agent_id: String,
    pub parent_agent_id: Option<String>,
    pub title: String,
    pub description: String,
    pub task_goal: String,
    pub messages: Vec<Message>,
    pub stream_message_index: Option<usize>,
    pub scroll_offset: usize,
    pub scrollbar_state: ScrollbarState,
    pub stick_to_bottom: bool,
    pub total_lines: usize,
    pub last_visible_height: usize,
    pub scrollbar_dragging: bool,
    pub is_running: bool,
    pub last_turn: Option<u32>,
}

impl SubagentLaneState {
    pub fn new(
        agent_id: String,
        parent_agent_id: Option<String>,
        title: String,
        description: String,
        task_goal: String,
    ) -> Self {
        Self {
            agent_id,
            parent_agent_id,
            title,
            description,
            task_goal,
            messages: Vec::new(),
            stream_message_index: None,
            scroll_offset: 0,
            scrollbar_state: ScrollbarState::default(),
            stick_to_bottom: true,
            total_lines: 0,
            last_visible_height: 0,
            scrollbar_dragging: false,
            is_running: true,
            last_turn: None,
        }
    }

    pub fn update_metadata(
        &mut self,
        parent_agent_id: Option<String>,
        title: String,
        description: String,
        task_goal: String,
    ) {
        if self.parent_agent_id.is_none() {
            self.parent_agent_id = parent_agent_id;
        }
        if !title.trim().is_empty() {
            self.title = title;
        }
        if !description.trim().is_empty() {
            self.description = description;
        }
        if !task_goal.trim().is_empty() {
            self.task_goal = task_goal;
        }
    }

    pub fn max_scroll_offset(&self) -> usize {
        self.total_lines
            .saturating_sub(self.last_visible_height)
            .min(self.total_lines)
    }

    pub fn sync_scrollbar_state(&mut self) {
        let max_scroll = self.max_scroll_offset();
        let scrollbar_content_length = max_scroll.saturating_add(1);
        self.scrollbar_state = self
            .scrollbar_state
            .content_length(scrollbar_content_length)
            .viewport_content_length(self.last_visible_height)
            .position(self.scroll_offset.min(max_scroll));
    }

    pub fn scroll_up(&mut self) {
        self.stick_to_bottom = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(1);
        self.sync_scrollbar_state();
    }

    pub fn scroll_down(&mut self) {
        let max = self.max_scroll_offset();
        if self.scroll_offset < max {
            self.scroll_offset = (self.scroll_offset + 1).min(max);
        }
        if self.scroll_offset >= max {
            self.stick_to_bottom = true;
        }
        self.sync_scrollbar_state();
    }

    /// Same semantics as the same-named `ChatState` method (clamping and
    /// stick-to-bottom included); documented there.
    pub fn scroll_up_by(&mut self, lines: usize) {
        self.stick_to_bottom = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
        self.sync_scrollbar_state();
    }

    pub fn scroll_down_by(&mut self, lines: usize) {
        let max = self.max_scroll_offset();
        self.scroll_offset = self.scroll_offset.saturating_add(lines).min(max);
        self.stick_to_bottom = self.scroll_offset >= max;
        self.sync_scrollbar_state();
    }

    pub fn set_scroll_offset(&mut self, line_offset: usize) {
        let max = self.max_scroll_offset();
        self.scroll_offset = line_offset.min(max);
        self.stick_to_bottom = self.scroll_offset >= max;
        self.sync_scrollbar_state();
    }
}

#[derive(Debug, Clone)]
pub struct ProviderInfo {
    pub name: String,
    pub models: Vec<ModelInfo>,
}

#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
}

/// Official model-list fetch state for one provider, keyed by provider name
/// in [`ChatState::provider_model_status`].
///
/// State and list are deliberately separate: the stored models are only
/// ever replaced on a successful fetch, so "one success permanently
/// replaces the builtin list" is guaranteed by the data structure — no
/// `replaced` flag needed.
#[derive(Debug, Clone, Default)]
pub enum ModelListState {
    /// Never fetched successfully; the builtin list
    /// ([`default_provider_list`]) is shown.
    #[default]
    Builtin,
    /// Fetch in flight; `since` drives the staleness check
    /// ([`Self::is_stale_loading`]).
    Loading { since: Instant },
    /// Official list has replaced the builtin one; `fetched_at` drives the
    /// TTL decision.
    Ready { fetched_at: Instant },
    /// Last fetch failed; the list is left untouched (builtin or the last
    /// successful result). `hint_only` marks a configuration hint (e.g.
    /// missing API key) rendered muted instead of as an error.
    Failed {
        message: String,
        failed_at: Instant,
        hint_only: bool,
    },
    /// The provider profile declares no official catalog endpoint
    /// (`supports_model_catalog=false`): no request, no retry.
    Unsupported,
}

/// A `Loading` state older than this is treated as "the result will never
/// arrive" and may be re-fetched.
pub const MODEL_LIST_STALE_AFTER: Duration = Duration::from_secs(60);

/// Normal refresh interval after `Ready`: reopening the dialog / switching
/// providers re-fetches only past this interval.
pub const MODEL_LIST_TTL: Duration = Duration::from_secs(300);
/// Minimum retry interval after `Failed`, so a broken endpoint is not
/// hammered repeatedly.
pub const MODEL_LIST_FAILURE_BACKOFF: Duration = Duration::from_secs(30);

impl ModelListState {
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading { .. })
    }

    /// `Loading` has waited too long: the result is presumed lost.
    ///
    /// The task's report-back is the preferred input for leaving `Loading`;
    /// if the task vanishes before reporting, the state sits in `Loading`
    /// until this window expires — while inside it, `needs_refresh` is
    /// false and the in-flight slot stays taken, so nothing can fetch. The
    /// next trigger after expiry (dialog open / highlight change) makes
    /// `start_model_fetch` clear the stale registration and re-fetch. The
    /// threshold is 3x the facade timeout (20s) so normally slow requests
    /// are not misjudged.
    pub fn is_stale_loading(&self, now: Instant) -> bool {
        match self {
            Self::Loading { since } => {
                now.saturating_duration_since(*since) >= MODEL_LIST_STALE_AFTER
            }
            _ => false,
        }
    }

    /// Whether the on-demand refresh path should re-fetch.
    ///
    /// - `Builtin`: never succeeded → fetch;
    /// - `Loading`: already in flight → no duplicate fetch;
    /// - `Unsupported`: profile statically declares no catalog → never;
    /// - `Ready` / `Failed`: only past their respective intervals.
    ///
    /// `saturating_duration_since` treats a `now` earlier than the recorded
    /// instant (theoretically impossible) as 0 instead of panicking.
    pub fn needs_refresh(&self, now: Instant) -> bool {
        match self {
            Self::Builtin => true,
            // A stale `Loading` counts as re-fetchable (the result can no
            // longer arrive).
            Self::Loading { since } => {
                now.saturating_duration_since(*since) >= MODEL_LIST_STALE_AFTER
            }
            Self::Unsupported => false,
            Self::Ready { fetched_at } => {
                now.saturating_duration_since(*fetched_at) >= MODEL_LIST_TTL
            }
            Self::Failed { failed_at, .. } => {
                now.saturating_duration_since(*failed_at) >= MODEL_LIST_FAILURE_BACKOFF
            }
        }
    }
}

/// Default provider and model list shown in the TUI.
pub fn default_provider_list() -> Vec<ProviderInfo> {
    vec![
        ProviderInfo {
            name: "openai".to_string(),
            models: vec![
                ModelInfo {
                    id: "gpt-5.6".to_string(),
                    name: "GPT-5.6 (Latest)".to_string(),
                },
                ModelInfo {
                    id: "gpt-5.6-sol".to_string(),
                    name: "GPT-5.6 Sol (Flagship)".to_string(),
                },
                ModelInfo {
                    id: "gpt-5.6-terra".to_string(),
                    name: "GPT-5.6 Terra (Balanced)".to_string(),
                },
                ModelInfo {
                    id: "gpt-5.6-luna".to_string(),
                    name: "GPT-5.6 Luna (Efficient)".to_string(),
                },
                ModelInfo {
                    id: "gpt-4o".to_string(),
                    name: "GPT-4o".to_string(),
                },
                ModelInfo {
                    id: "gpt-4-turbo".to_string(),
                    name: "GPT-4 Turbo".to_string(),
                },
                ModelInfo {
                    id: "gpt-3.5-turbo".to_string(),
                    name: "GPT-3.5 Turbo".to_string(),
                },
            ],
        },
        ProviderInfo {
            name: "anthropic".to_string(),
            models: vec![
                ModelInfo {
                    id: "claude-fable-5".to_string(),
                    name: "Claude Fable 5".to_string(),
                },
                ModelInfo {
                    id: "claude-sonnet-5".to_string(),
                    name: "Claude Sonnet 5".to_string(),
                },
                ModelInfo {
                    id: "claude-sonnet-4-20250514".to_string(),
                    name: "Claude Sonnet 4".to_string(),
                },
                ModelInfo {
                    id: "claude-3-5-sonnet-20241022".to_string(),
                    name: "Claude 3.5 Sonnet".to_string(),
                },
            ],
        },
        ProviderInfo {
            name: "deepseek".to_string(),
            models: vec![
                ModelInfo {
                    id: "deepseek-v4-flash".to_string(),
                    name: "DeepSeek V4 Flash".to_string(),
                },
                ModelInfo {
                    id: "deepseek-v4-pro".to_string(),
                    name: "DeepSeek V4 Pro".to_string(),
                },
                ModelInfo {
                    id: "deepseek-chat".to_string(),
                    name: "DeepSeek Chat V3".to_string(),
                },
                ModelInfo {
                    id: "deepseek-reasoner".to_string(),
                    name: "DeepSeek Reasoner V3".to_string(),
                },
            ],
        },
        // Zhipu AI (Zhipu / BigModel) — open.bigmodel.cn
        // Aliases resolved by core: zai, zai-cn, zai-china, zai-global, z-ai, z.ai, bigmodel, glm-cn
        ProviderInfo {
            name: "zhipu".to_string(),
            models: vec![
                ModelInfo {
                    id: "glm-5.2".to_string(),
                    name: "GLM-5.2 (Flagship)".to_string(),
                },
                ModelInfo {
                    id: "glm-5".to_string(),
                    name: "GLM-5 (Flagship)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.7".to_string(),
                    name: "GLM-4.7".to_string(),
                },
                ModelInfo {
                    id: "glm-4.7-flash".to_string(),
                    name: "GLM-4.7 Flash (Fast)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.6".to_string(),
                    name: "GLM-4.6".to_string(),
                },
                ModelInfo {
                    id: "glm-4.6v".to_string(),
                    name: "GLM-4.6V (Vision)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.5".to_string(),
                    name: "GLM-4.5".to_string(),
                },
                ModelInfo {
                    id: "glm-4.5-air".to_string(),
                    name: "GLM-4.5 Air".to_string(),
                },
                ModelInfo {
                    id: "glm-4.5v".to_string(),
                    name: "GLM-4.5V (Vision)".to_string(),
                },
                ModelInfo {
                    id: "glm-4-plus".to_string(),
                    name: "GLM-4-Plus".to_string(),
                },
                ModelInfo {
                    id: "glm-4-flash".to_string(),
                    name: "GLM-4-Flash".to_string(),
                },
                ModelInfo {
                    id: "glm-4-long".to_string(),
                    name: "GLM-4-Long (1M ctx)".to_string(),
                },
            ],
        },
        ProviderInfo {
            name: "openrouter".to_string(),
            models: vec![
                ModelInfo {
                    id: "openai/gpt-5.6-sol".to_string(),
                    name: "GPT-5.6 Sol".to_string(),
                },
                ModelInfo {
                    id: "openai/gpt-5.6-terra".to_string(),
                    name: "GPT-5.6 Terra".to_string(),
                },
                ModelInfo {
                    id: "openai/gpt-5.6-luna".to_string(),
                    name: "GPT-5.6 Luna".to_string(),
                },
                ModelInfo {
                    id: "anthropic/claude-fable-5".to_string(),
                    name: "Claude Fable 5".to_string(),
                },
                ModelInfo {
                    id: "anthropic/claude-sonnet-5".to_string(),
                    name: "Claude Sonnet 5".to_string(),
                },
                ModelInfo {
                    id: "moonshotai/kimi-k3".to_string(),
                    name: "Kimi K3".to_string(),
                },
                ModelInfo {
                    id: "z-ai/glm-5.2".to_string(),
                    name: "GLM-5.2 (z-ai)".to_string(),
                },
                ModelInfo {
                    id: "z-ai/glm-5".to_string(),
                    name: "GLM-5 (z-ai)".to_string(),
                },
                ModelInfo {
                    id: "minimax/minimax-m2.7".to_string(),
                    name: "MiniMax M2.7".to_string(),
                },
                ModelInfo {
                    id: "minimax/minimax-m2.5".to_string(),
                    name: "MiniMax M2.5".to_string(),
                },
                ModelInfo {
                    id: "minimax/minimax-m2.5:free".to_string(),
                    name: "MiniMax M2.5 (free)".to_string(),
                },
                ModelInfo {
                    id: "anthropic/claude-sonnet-4".to_string(),
                    name: "Claude Sonnet 4".to_string(),
                },
                ModelInfo {
                    id: "openai/gpt-4o".to_string(),
                    name: "GPT-4o".to_string(),
                },
            ],
        },
        ProviderInfo {
            name: "minimax".to_string(),
            models: vec![
                ModelInfo {
                    id: "MiniMax-M2.7".to_string(),
                    name: "MiniMax M2.7".to_string(),
                },
                ModelInfo {
                    id: "MiniMax-M2.7-highspeed".to_string(),
                    name: "MiniMax M2.7 Highspeed".to_string(),
                },
                ModelInfo {
                    id: "MiniMax-M2.5".to_string(),
                    name: "MiniMax M2.5".to_string(),
                },
                ModelInfo {
                    id: "MiniMax-M2.5-highspeed".to_string(),
                    name: "MiniMax M2.5 Highspeed".to_string(),
                },
            ],
        },
        ProviderInfo {
            name: "kimi".to_string(),
            models: vec![
                ModelInfo {
                    id: "kimi-k3".to_string(),
                    name: "Kimi K3 (Flagship)".to_string(),
                },
                ModelInfo {
                    id: "kimi-k2.7-code".to_string(),
                    name: "Kimi K2.7 Code".to_string(),
                },
                ModelInfo {
                    id: "kimi-k2.7-code-highspeed".to_string(),
                    name: "Kimi K2.7 Code Highspeed".to_string(),
                },
                ModelInfo {
                    id: "kimi-k2.6".to_string(),
                    name: "Kimi K2.6".to_string(),
                },
            ],
        },
        ProviderInfo {
            name: "ollama".to_string(),
            models: vec![
                ModelInfo {
                    id: "llama3.2".to_string(),
                    name: "Llama 3.2".to_string(),
                },
                ModelInfo {
                    id: "qwen2.5".to_string(),
                    name: "Qwen 2.5".to_string(),
                },
            ],
        },
        ProviderInfo {
            name: "local".to_string(),
            models: vec![ModelInfo {
                id: "glm4.7".to_string(),
                name: "GLM 4.7 (Local)".to_string(),
            }],
        },
        ProviderInfo {
            name: "gitcode".to_string(),
            models: vec![ModelInfo {
                id: "Qwen/Qwen3.5-397B-A17B".to_string(),
                name: "Qwen 3.5 (GitCode)".to_string(),
            }],
        },
        // MiniMax Coding Plan — api.minimax.io OpenAI-compatible endpoint
        ProviderInfo {
            name: "minimax-coding-plan".to_string(),
            models: vec![
                ModelInfo {
                    id: "MiniMax-M2.7".to_string(),
                    name: "MiniMax M2.7 (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "MiniMax-M2.7-highspeed".to_string(),
                    name: "MiniMax M2.7 Highspeed (Coding Plan)".to_string(),
                },
            ],
        },
        // Kimi Coding Plan — api.kimi.com/coding/v1 OpenAI-compatible endpoint
        ProviderInfo {
            name: "kimi-coding-plan".to_string(),
            models: vec![ModelInfo {
                id: "kimi-for-coding".to_string(),
                name: "Kimi for Coding".to_string(),
            }],
        },
        // Z.AI Coding Plan (Zhipu Coding Plan) — api.z.ai OpenAI-compatible
        // Models: glm-4.5, glm-4.5-air, glm-4.5-flash, glm-4.5v, glm-4.6, glm-4.6v, glm-4.7
        ProviderInfo {
            name: "zai-coding-plan".to_string(),
            models: vec![
                ModelInfo {
                    id: "glm-5.2".to_string(),
                    name: "GLM-5.2 (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "glm-5.1".to_string(),
                    name: "GLM-5.1 (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "glm-5".to_string(),
                    name: "GLM-5 (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.7".to_string(),
                    name: "GLM-4.7 (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.6".to_string(),
                    name: "GLM-4.6 (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.6v".to_string(),
                    name: "GLM-4.6V (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.5".to_string(),
                    name: "GLM-4.5 (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.5-air".to_string(),
                    name: "GLM-4.5 Air (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.5-flash".to_string(),
                    name: "GLM-4.5 Flash (Coding Plan)".to_string(),
                },
                ModelInfo {
                    id: "glm-4.5v".to_string(),
                    name: "GLM-4.5V (Coding Plan)".to_string(),
                },
            ],
        },
    ]
}

/// Merge config's provider and model into the list: add provider with one model if not present, or add model to existing provider.
pub fn merge_config_provider(
    mut list: Vec<ProviderInfo>,
    provider: &str,
    model_id: &str,
) -> Vec<ProviderInfo> {
    let name = provider.to_string();
    let model = ModelInfo {
        id: model_id.to_string(),
        name: model_id.to_string(),
    };
    if let Some(p) = list.iter_mut().find(|p| p.name.eq_ignore_ascii_case(&name)) {
        if !p.models.iter().any(|m| m.id.eq_ignore_ascii_case(model_id)) {
            p.models.push(model);
        }
    } else {
        list.push(ProviderInfo {
            name,
            models: vec![model],
        });
    }
    list
}

impl Default for ChatState {
    fn default() -> Self {
        Self {
            messages: vec![Message::system(
                "Welcome to XiaoO TUI. Type /connect to select provider/model. Type your message and press Enter to send.",
            )],
            input: Input::default(),
            input_history: Vec::new(),
            input_history_cursor: None,
            input_history_draft: String::new(),
            pending_turns: VecDeque::new(),
            scroll_offset: 0,
            scrollbar_state: ScrollbarState::default(),
            is_loading: false,
            available_providers: default_provider_list(),
            provider_model_status: BTreeMap::new(),
            stick_to_bottom: true,
            total_lines: 0,
            last_visible_height: 0,
            scrollbar_dragging: false,
            subagent_lanes: BTreeMap::new(),
            active_subagent_stack: Vec::new(),
        }
    }
}

impl ChatState {
    pub fn new() -> Self {
        Self::default()
    }

    /// This provider's model-list fetch state; absent = `Builtin` (builtin
    /// list only).
    pub fn model_list_state(&self, provider: &str) -> ModelListState {
        self.provider_model_status
            .get(provider)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_model_list_state(&mut self, provider: &str, state: ModelListState) {
        self.provider_model_status
            .insert(provider.to_string(), state);
    }

    /// Replace a provider's models with the official list (exact name
    /// match; `false` if not found).
    ///
    /// The only path that writes official results — failure paths never
    /// reach it, so the list is never clobbered by a fallback:
    /// `Unsupported` / network failure simply leave it untouched.
    pub fn replace_provider_models(&mut self, provider: &str, models: Vec<ModelInfo>) -> bool {
        let Some(entry) = self
            .available_providers
            .iter_mut()
            .find(|entry| entry.name == provider)
        else {
            return false;
        };
        entry.models = models;
        true
    }

    pub fn set_input_history(&mut self, history: Vec<String>) {
        self.input_history = history
            .into_iter()
            .filter(|entry| !entry.trim().is_empty())
            .collect();
        let excess = self
            .input_history
            .len()
            .saturating_sub(crate::services::input_history::MAX_INPUT_HISTORY);
        if excess > 0 {
            self.input_history.drain(0..excess);
        }
        self.reset_input_history_navigation();
    }

    pub fn record_input_history(&mut self, input: &str) {
        if !input.trim_start().starts_with('/') {
            crate::services::input_history::append_entry(&mut self.input_history, input);
        }
        self.reset_input_history_navigation();
    }

    pub fn reset_input_history_navigation(&mut self) {
        self.input_history_cursor = None;
        self.input_history_draft.clear();
    }

    pub fn enqueue_pending_turn(
        &mut self,
        prompt: String,
        command_context: Option<xiaoo_api::chat::CommandContext>,
        chain_depth: usize,
    ) {
        self.pending_turns.push_back(QueuedTurn {
            prompt,
            command_context,
            chain_depth,
        });
        self.input.reset();
        self.stick_to_bottom = true;
    }

    pub fn pop_pending_turn(&mut self) -> Option<QueuedTurn> {
        self.pending_turns.pop_front()
    }

    pub fn remove_pending_turn_prompt(&mut self, prompt: &str) -> bool {
        let Some(index) = self
            .pending_turns
            .iter()
            .position(|queued| queued.prompt == prompt)
        else {
            return false;
        };
        self.pending_turns.remove(index);
        true
    }

    pub fn has_pending_turns(&self) -> bool {
        !self.pending_turns.is_empty()
    }

    pub fn previous_input_history(&mut self) -> bool {
        if self.input_history.is_empty() {
            return false;
        }

        let index = match self.input_history_cursor {
            Some(index) => index.saturating_sub(1),
            None => {
                self.input_history_draft = self.input.value().to_string();
                self.input_history.len().saturating_sub(1)
            }
        };
        self.input_history_cursor = Some(index);
        self.input = Input::from(self.input_history[index].clone());
        true
    }

    pub fn next_input_history(&mut self) -> bool {
        let Some(current) = self.input_history_cursor else {
            return false;
        };

        if current + 1 < self.input_history.len() {
            let next = current + 1;
            self.input_history_cursor = Some(next);
            self.input = Input::from(self.input_history[next].clone());
        } else {
            let draft = std::mem::take(&mut self.input_history_draft);
            self.input_history_cursor = None;
            self.input = Input::from(draft);
        }
        true
    }

    /// Max scroll offset (lines) so the last line is visible. Uses last_visible_height and total_lines.
    pub fn max_scroll_offset(&self) -> usize {
        self.total_lines
            .saturating_sub(self.last_visible_height)
            .min(self.total_lines)
    }

    pub fn sync_scrollbar_state(&mut self) {
        let max_scroll = self.max_scroll_offset();
        let scrollbar_content_length = max_scroll.saturating_add(1);
        self.scrollbar_state = self
            .scrollbar_state
            .content_length(scrollbar_content_length)
            .viewport_content_length(self.last_visible_height)
            .position(self.scroll_offset.min(max_scroll));
    }

    pub fn scroll_up(&mut self) {
        self.stick_to_bottom = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(1);
        self.sync_scrollbar_state();
    }

    pub fn scroll_down(&mut self) {
        let max = self.max_scroll_offset();
        if self.scroll_offset < max {
            self.scroll_offset = (self.scroll_offset + 1).min(max);
        }
        if self.scroll_offset >= max {
            self.stick_to_bottom = true;
        }
        self.sync_scrollbar_state();
    }

    /// Scroll up by `lines` lines in one step (mouse wheel notch),
    /// clamped at the top so offset never underflows.
    pub fn scroll_up_by(&mut self, lines: usize) {
        self.stick_to_bottom = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
        self.sync_scrollbar_state();
    }

    /// Scroll down by `lines` lines in one step (mouse wheel notch),
    /// clamped at the bottom so the last line stays visible.
    pub fn scroll_down_by(&mut self, lines: usize) {
        let max = self.max_scroll_offset();
        self.scroll_offset = self.scroll_offset.saturating_add(lines).min(max);
        self.stick_to_bottom = self.scroll_offset >= max;
        self.sync_scrollbar_state();
    }

    /// Set scroll position by line index (e.g. from scrollbar drag). Clamps to valid range.
    pub fn set_scroll_offset(&mut self, line_offset: usize) {
        let max = self.max_scroll_offset();
        self.scroll_offset = line_offset.min(max);
        self.stick_to_bottom = self.scroll_offset >= max;
        self.sync_scrollbar_state();
    }

    /// Page step for PageUp/PageDown: scroll by the visible height minus one line so a
    /// single line of context overlaps between pages (standard pager behavior). Always
    /// at least one line so paging still works on very short viewports.
    fn page_step(&self) -> usize {
        self.last_visible_height.saturating_sub(1).max(1)
    }

    /// Scroll the transcript up by one page (visible height). Disables stick-to-bottom
    /// so the view stays in place instead of jumping back to the streaming tail.
    pub fn scroll_page_up(&mut self) {
        self.stick_to_bottom = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(self.page_step());
        self.sync_scrollbar_state();
    }

    /// Scroll the transcript down by one page (visible height). Re-enables
    /// stick-to-bottom once the bottom of the transcript is reached.
    pub fn scroll_page_down(&mut self) {
        let max = self.max_scroll_offset();
        self.scroll_offset = self.scroll_offset.saturating_add(self.page_step()).min(max);
        self.stick_to_bottom = self.scroll_offset >= max;
        self.sync_scrollbar_state();
    }

    pub fn active_subagent_id(&self) -> Option<&str> {
        self.active_subagent_stack.last().map(String::as_str)
    }

    pub fn is_subagent_view_active(&self) -> bool {
        self.active_subagent_id().is_some()
    }

    pub fn enter_subagent_view(&mut self, agent_id: &str) -> bool {
        if !self.subagent_lanes.contains_key(agent_id) {
            return false;
        }
        if self.active_subagent_id() == Some(agent_id) {
            return true;
        }
        self.active_subagent_stack.push(agent_id.to_string());
        true
    }

    pub fn leave_subagent_view(&mut self) -> bool {
        self.active_subagent_stack.pop().is_some()
    }

    pub fn ensure_subagent_lane(
        &mut self,
        agent_id: String,
        parent_agent_id: Option<String>,
        title: String,
        description: String,
        task_goal: String,
    ) -> &mut SubagentLaneState {
        self.subagent_lanes
            .entry(agent_id.clone())
            .and_modify(|lane| {
                lane.update_metadata(
                    parent_agent_id.clone(),
                    title.clone(),
                    description.clone(),
                    task_goal.clone(),
                );
            })
            .or_insert_with(|| {
                SubagentLaneState::new(agent_id, parent_agent_id, title, description, task_goal)
            })
    }

    /// Like [`Self::ensure_subagent_lane`] but never invokes
    /// [`SubagentLaneState::update_metadata`] on an existing lane: returns
    /// a `&mut` without touching title/description/task_goal; otherwise
    /// inserts a new lane with the supplied fallback metadata. Use this in
    /// handlers that only need the lane present (e.g. `TurnStart` /
    /// `SetAssistantContent` / `Tool` for a subagent whose metadata was
    /// already populated by an earlier `SubagentSpawn` SSE event).
    pub fn ensure_subagent_lane_preserve_metadata(
        &mut self,
        agent_id: String,
        fallback_parent_agent_id: Option<String>,
        fallback_title: String,
        fallback_description: String,
        fallback_task_goal: String,
    ) -> &mut SubagentLaneState {
        self.subagent_lanes
            .entry(agent_id.clone())
            .or_insert_with(|| {
                SubagentLaneState::new(
                    agent_id,
                    fallback_parent_agent_id,
                    fallback_title,
                    fallback_description,
                    fallback_task_goal,
                )
            })
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/state/chat_test.rs"]
mod tests;
