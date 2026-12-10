use crate::input::core::input_display_text;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph,
        Scrollbar, ScrollbarOrientation, Wrap,
    },
    Frame,
};

use crate::app::App;
use crate::app_state::{ApiKeyDialogState, InputMode, ModelsDialog, SandboxDialog};
use crate::btw_dialog::{BtwDialog, BtwStatus};
use crate::chat::{ChatState, ModelListState};
use crate::interaction_prompt::{interaction_prompt_outer_height, render_interaction_prompt};
use crate::provider_dialog::ProviderDialog;
use crate::remote_sessions_service::{
    daemon_display, format_remote_time, RemoteSessionDialog, RemoteSessionDialogEntry,
    RemoteSessionDialogMode,
};
use crate::services::turn_delete::DeleteDialog;
use crate::session_snapshot_service::{
    format_snapshot_time, SessionSnapshotDialog, SessionSnapshotListEntry, SessionSnapshotPane,
};
use crate::theme::Theme;

use super::utils::{
    fit_popup_rect, fits_in_frame, line_prefix_width, sanitize_terminal_text, split_hint_row,
};

/// Flatten newlines and truncate `text` to fit within `max_width` terminal columns,
/// appending "..." when truncated.
fn truncate_to_width(text: &str, max_width: u16) -> String {
    let flattened = text.replace('\n', " ");
    if flattened.is_empty() || max_width == 0 {
        return String::new();
    }
    let max = max_width as usize;
    if max <= 3 {
        return ".".repeat(max);
    }
    let full_width: usize = flattened.chars().map(char_display_width).sum();
    if full_width <= max {
        return flattened;
    }
    let target = max - 3;
    let mut width = 0;
    let mut end = 0;
    for (i, c) in flattened.char_indices() {
        let cw = char_display_width(c);
        if width + cw > target {
            break;
        }
        width += cw;
        end = i + c.len_utf8();
    }
    format!("{}...", &flattened[..end])
}

fn char_display_width(c: char) -> usize {
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
}

fn expand_popup_area(area: Rect, bounds: Rect, margin: u16) -> Rect {
    let left = area.x.saturating_sub(margin).max(bounds.x);
    let top = area.y.saturating_sub(margin).max(bounds.y);
    let right = area
        .x
        .saturating_add(area.width)
        .saturating_add(margin)
        .min(bounds.x.saturating_add(bounds.width));
    let bottom = area
        .y
        .saturating_add(area.height)
        .saturating_add(margin)
        .min(bounds.y.saturating_add(bounds.height));

    Rect {
        x: left,
        y: top,
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
    }
}

pub(super) fn render_popup_backdrop(
    frame: &mut Frame,
    area: Rect,
    bounds: Rect,
    bg: ratatui::style::Color,
) {
    let backdrop = expand_popup_area(area, bounds, 1);
    frame.render_widget(Clear, backdrop);
    frame.render_widget(Block::default().style(Style::default().bg(bg)), backdrop);
}

impl App {
    pub(crate) fn render_pending_turns(&self, frame: &mut Frame, input_area: Rect, bounds: Rect) {
        let pending = &self.state.chat_state.pending_turns;
        if pending.is_empty() || input_area.y <= bounds.y {
            return;
        }

        let visible_count = if pending.len() > 3 { 2 } else { pending.len() };
        let skipped = pending.len().saturating_sub(visible_count);
        let line_count = visible_count + usize::from(skipped > 0);
        let height = (line_count as u16 + 2).min(input_area.y.saturating_sub(bounds.y));
        if height == 0 {
            return;
        }

        let available_width = bounds.width.min(input_area.width).max(1);
        let width = if available_width >= 32 {
            available_width.min(56)
        } else {
            available_width
        };
        let x = bounds
            .x
            .saturating_add(bounds.width)
            .saturating_sub(width.saturating_add(2))
            .max(bounds.x);
        let y = input_area
            .y
            .saturating_sub(height.saturating_add(1))
            .max(bounds.y);
        let area = Rect {
            x,
            y,
            width,
            height,
        };
        frame.render_widget(Clear, area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.state.theme.muted))
            .title(" 待发送 ")
            .style(Style::default().bg(self.state.theme.input_bg));

        let inner_width = width.saturating_sub(4) as usize;
        let mut lines = Vec::new();
        if skipped > 0 {
            lines.push(Line::styled(
                format!("  ... 还有 {skipped} 条更早输入"),
                Style::default().fg(self.state.theme.muted),
            ));
        }

        for queued in pending.iter().skip(skipped) {
            let prompt = one_line_preview(&queued.prompt, inner_width.saturating_sub(5));
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default().fg(self.state.theme.muted)),
                Span::styled(prompt, Style::default().fg(self.state.theme.muted)),
                Span::styled("  ", Style::default().fg(self.state.theme.muted)),
                Span::styled(
                    sanitize_terminal_text("●"),
                    Style::default()
                        .fg(self.state.theme.primary)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }

        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    pub(crate) fn render_interaction_prompt_dialog(&mut self, frame: &mut Frame, area: Rect) {
        let Some(prompt) = self.state.interaction_prompt.as_ref() else {
            self.state.render_state.interaction_prompt_list_area = None;
            self.state.render_state.interaction_prompt_supplement_area = None;
            return;
        };

        let available_width = area.width.saturating_sub(4).max(1);
        let width = if available_width >= 36 {
            available_width.clamp(36, 88)
        } else {
            available_width
        };
        let inner_width = width.saturating_sub(2);
        let max_height = (area.height as f32 * 0.8).ceil() as u16;
        let available_height = area.height.saturating_sub(4).max(1).min(max_height);
        let desired_height = interaction_prompt_outer_height(&prompt.request, inner_width).max(6);
        let height = desired_height.min(available_height);
        let dialog_area = fit_popup_rect(area, width, height);

        render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
        render_interaction_prompt(
            frame,
            dialog_area,
            prompt,
            &self.state.theme,
            &mut self.state.render_state.interaction_prompt_list_area,
            &mut self.state.render_state.interaction_prompt_supplement_area,
        );
    }

    pub(crate) fn render_slash_popup_dialog(&mut self, frame: &mut Frame, area: Rect) {
        if !self.state.slash_menu_visible() {
            self.state.render_state.slash_popup_inner = None;
            return;
        }

        let value = self.state.chat_state.input.value();
        let cursor = self.state.chat_state.input.cursor();
        let candidates: Vec<String> = crate::slash_complete::slash_typed_prefix(value, cursor)
            .map(|prefix| {
                crate::slash_complete::candidates_for_prefix(&prefix, &self.state.external_commands)
            })
            .unwrap_or_default();
        if candidates.is_empty() {
            self.state.render_state.slash_popup_inner = None;
            return;
        }

        let available_width = area.width.saturating_sub(4).max(1);
        let width = if available_width >= 32 {
            available_width.clamp(32, 64)
        } else {
            available_width
        };
        let available_height = area.height.saturating_sub(4).max(1);
        let desired_height = (candidates.len() as u16 + 2).max(4);
        let height = desired_height.min(available_height);
        let dialog_area = fit_popup_rect(area, width, height);

        render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
        let refs: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
        self.render_slash_popup(frame, dialog_area, &refs, self.state.slash.selected);
    }

    pub(crate) fn render_file_mention_popup_dialog(&mut self, frame: &mut Frame, area: Rect) {
        if !self.state.file_mention_menu_visible() {
            self.state.render_state.file_mention_popup_inner = None;
            return;
        }
        self.state.refresh_file_mention_candidates();
        let candidate_count = self.state.file_mention_candidate_count();
        if candidate_count == 0 {
            self.state.render_state.file_mention_popup_inner = None;
            return;
        }

        let desired_height = (candidate_count as u16 + 2).max(3);
        let available_height = area.height.saturating_sub(4).max(1);
        let height = desired_height.min(available_height).max(3).min(area.height);
        let available_width = area.width.saturating_sub(4).max(1);
        let width = if available_width >= 32 {
            available_width.clamp(32, 80)
        } else {
            available_width
        };
        let dialog_area = fit_popup_rect(area, width, height);

        render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
        self.render_file_mention_popup(
            frame,
            dialog_area,
            self.state.file_mention_selected_candidates(),
            self.state.file_mention.selected,
        );
    }

    pub(crate) fn render_file_mention_popup(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        candidates: Vec<crate::input::file_mention::FileMentionCandidate>,
        selected: usize,
    ) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.state.theme.border_active))
            .title(" @ 文件 ")
            .style(Style::default().bg(self.state.theme.background));
        let inner = block.inner(area);
        self.state.render_state.file_mention_popup_inner = Some(inner);

        let items: Vec<ListItem> = candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| {
                let is_selected = index == selected;
                let style = if is_selected {
                    Style::default()
                        .fg(self.state.theme.foreground)
                        .bg(self.state.theme.selection)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(self.state.theme.foreground)
                };
                let label = if candidate.path.is_empty() {
                    "@.".to_string()
                } else {
                    format!("@{}", candidate.path)
                };
                let trailing = if candidate.is_dir { "/" } else { "" };
                ListItem::new(Line::from(vec![
                    Span::styled(label, style),
                    Span::styled(trailing, Style::default().fg(self.state.theme.muted)),
                ]))
            })
            .collect();
        let view_len = inner.height as usize;
        let start = selected
            .saturating_sub(view_len.saturating_sub(1))
            .min(candidates.len().saturating_sub(view_len));
        let end = (start + view_len).min(candidates.len());
        self.state.render_state.file_mention_view_start = start;
        let list = List::new(items.into_iter().skip(start).take(end - start)).block(block);
        frame.render_widget(list, area);
    }

    pub(crate) fn render_slash_popup(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        candidates: &[&str],
        selected: usize,
    ) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.state.theme.border_active))
            .title(" / 命令 ")
            .style(Style::default().bg(self.state.theme.background));
        let inner = block.inner(area);
        self.state.render_state.slash_popup_inner = Some(inner);
        let max_command_width = candidates
            .iter()
            .map(|command| command.chars().count())
            .max()
            .unwrap_or(0);
        let items: Vec<ListItem> = candidates
            .iter()
            .enumerate()
            .map(|(index, command)| {
                let is_selected = index == selected;
                let style = if is_selected {
                    Style::default()
                        .fg(self.state.theme.foreground)
                        .bg(self.state.theme.selection)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(self.state.theme.foreground)
                };
                let mut spans = vec![Span::styled(
                    format!("{command:<width$}", width = max_command_width),
                    style,
                )];
                if let Some(summary) = crate::slash_complete::summary_for_command(
                    command,
                    &self.state.external_commands,
                ) {
                    spans.push(Span::styled(
                        format!("  {}", summary),
                        Style::default().fg(self.state.theme.muted),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let list = List::new(items).block(block);
        frame.render_widget(list, area);
    }

    pub(crate) fn render_input(&mut self, frame: &mut Frame, area: Rect) {
        let has_tool_cards = self.state.active_transcript_has_tool_cards();
        let readonly_subagent_view = self.state.is_subagent_view_active()
            && self.state.input_mode == InputMode::Editing
            && self.state.api_key_dialog.is_none()
            && self.state.provider_dialog.is_none()
            && self.state.sandbox_dialog.is_none()
            && self.state.remote_session_dialog.is_none()
            && self.state.session_snapshot_dialog.is_none()
            && self.state.delete_dialog.is_none()
            && self.state.interaction_prompt.is_none();
        let title = if self.state.input_mode == InputMode::InteractionPrompt {
            " ↑↓ 选择 | Enter 确认 | Esc 取消 | Tab 切换补充 "
        } else if self.state.slash_menu_visible() || self.state.file_mention_menu_visible() {
            " ↑↓ 选择 | Enter 补全 | Esc 关闭列表 | Ctrl+C 退出 "
        } else if self.state.api_key_dialog.is_some() {
            " Enter 连接 | Esc 取消 "
        } else if self.state.session_snapshot_dialog.is_some() {
            " ↑↓ 选择快照 | Enter 读取 | Esc 取消 "
        } else if self.state.remote_session_dialog.is_some() {
            " ↑↓ 选择 remote session | Enter 确认 | Esc 取消 "
        } else if self.state.delete_dialog.is_some() {
            " ↑↓ 选择 | Enter 确认 | Esc 取消 "
        } else if self.state.provider_dialog.is_some() {
            " ↑↓ 选择 | ←→ 切换列 | Enter 连接 | Esc 取消 "
        } else if self.state.models_dialog.is_some() {
            " ↑↓ 选择模型 | Enter 切换 | Esc 取消 "
        } else if readonly_subagent_view {
            " Subagent view is read-only | ← Back "
        } else if self.state.chat_state.is_loading {
            " Enter 加入队列 | Esc 取消当前任务 "
        } else if has_tool_cards {
            " Enter 发送 | Ctrl+J 换行 | / 命令 | Click 工具详情 | Ctrl+C 退出 "
        } else {
            " Enter 发送 | Ctrl+J 换行 | / 命令 | Ctrl+C 退出 "
        };
        let input_style = self.state.theme.default_style();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.state.theme.border_style(true))
            .title(sanitize_terminal_text(title))
            .padding(Padding::horizontal(1))
            .style(Style::default().bg(self.state.theme.input_bg));

        let inner = block.inner(area);
        // Expose the input content area for mouse drag-select (see
        // event_mouse.rs handle_input_mouse).
        self.state.render_state.input_area = Some(inner);
        let readonly_value;
        let (value, cursor, selection) = if readonly_subagent_view {
            readonly_value = self.state.active_subagent_readonly_text();
            (
                readonly_value.as_str(),
                readonly_value.chars().count(),
                None,
            )
        } else {
            (
                self.state.chat_state.input.value(),
                self.state.chat_state.input.cursor(),
                self.state.chat_state.input.selected_range(),
            )
        };

        let inner_height = inner.height.max(1) as usize;
        let max_width = inner.width.max(1) as usize;

        let (visual_row, visual_col) = calculate_visual_cursor_position(value, cursor, max_width);
        let scroll_y = visual_row.saturating_sub(inner_height.saturating_sub(1));

        let selection_style = Style::default()
            .fg(self.state.theme.background)
            .bg(self.state.theme.foreground)
            .add_modifier(Modifier::BOLD);

        let paragraph = if let Some(sel_range) = selection {
            let text =
                build_input_text_with_selection(value, &sel_range, input_style, selection_style);
            Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .scroll((scroll_y as u16, 0))
                .block(block)
        } else {
            Paragraph::new(input_display_text(value))
                .style(input_style)
                .wrap(Wrap { trim: false })
                .scroll((scroll_y as u16, 0))
                .block(block)
        };
        frame.render_widget(paragraph, area);

        if inner.width > 0
            && inner.height > 0
            && self.state.interaction_prompt.is_none()
            && self.state.api_key_dialog.is_none()
            && self.state.provider_dialog.is_none()
            && self.state.models_dialog.is_none()
            && self.state.sandbox_dialog.is_none()
            && self.state.remote_session_dialog.is_none()
            && self.state.session_snapshot_dialog.is_none()
            && !readonly_subagent_view
            && matches!(
                self.state.input_mode,
                InputMode::Editing
                    | InputMode::ProviderSelection
                    | InputMode::ModelSelection
                    | InputMode::SandboxSelection
                    | InputMode::RemoteSessionSelection
                    | InputMode::SessionSnapshotSelection
            )
        {
            let y_on_screen = visual_row.saturating_sub(scroll_y);
            if y_on_screen < inner_height {
                let adjusted_visual_col = if visual_col >= inner.width as usize {
                    inner.width.saturating_sub(1) as usize
                } else {
                    visual_col
                };
                let cursor_x = inner.x.saturating_add(adjusted_visual_col as u16);
                let cursor_y = inner.y.saturating_add(y_on_screen as u16);
                frame.set_cursor_position((cursor_x, cursor_y));
            }
        }
    }

    /// Two tiers of hint-line text: a `Length(1)` row cannot hold a second
    /// line — the overflow tail is simply cut (`Wrap` only folds within the
    /// visible lines) — so narrow dialogs degrade to the compact variant.
    ///
    /// Inner width = `dialog_width` minus the borders, and `dialog_width`
    /// is `width.clamp(60, 80)`: inner width is at least 58 and 78 on
    /// ≥80-column terminals; the full text is 73 columns, so 58..=72 picks
    /// compact and 73..=78 full. The decision uses `Line::width()` (the same
    /// width algorithm as rendering) — do not switch to a character count.
    const PROVIDER_HINT_FULL: &str =
        "↑↓ select | PgUp/PgDn page | Home/End | Ctrl+R | Enter apply | Esc cancel";
    const PROVIDER_HINT_COMPACT: &str = "↑↓ select | PgUp/PgDn page | Ctrl+R refresh | Esc cancel";

    fn provider_dialog_hint(width: u16) -> &'static str {
        if usize::from(width) >= Line::from(Self::PROVIDER_HINT_FULL).width() {
            Self::PROVIDER_HINT_FULL
        } else {
            Self::PROVIDER_HINT_COMPACT
        }
    }

    pub(crate) fn render_provider_dialog(
        frame: &mut Frame,
        area: Rect,
        dialog: &mut ProviderDialog,
        theme: &Theme,
        chat_state: &ChatState,
    ) {
        let dialog_area = fit_popup_rect(area, area.width.clamp(60, 80), area.height.clamp(12, 20));

        render_popup_backdrop(frame, dialog_area, area, theme.background);
        let dialog_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.border_active))
            .style(Style::default().bg(theme.background));
        let inner = dialog_block.inner(dialog_area);
        frame.render_widget(dialog_block, dialog_area);

        // Two fixed rows at the bottom: official-list status line + hint
        // line. The list takes the remaining space so the status text never
        // squeezes or covers list rows (same as sandbox / snapshot dialogs).
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(4),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(inner);
        let list_area = rows[0];
        let status_area = rows[1];
        let hint_area = rows[2];

        // Single source of truth for the page step: the list column's
        // content rows (minus the top/bottom borders). Measured here and
        // written back into the dialog state, PageUp/PageDn steps equal one
        // full page (window bookkeeping in
        // `ProviderDialog::provider_window`).
        dialog.page_height = usize::from(list_area.height.saturating_sub(2));

        let horizontal = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(list_area);
        let left = horizontal[0];
        let right = horizontal[1];

        let providers: Vec<Line> = dialog
            .providers
            .iter()
            .enumerate()
            .map(|(index, provider)| {
                let style = if index == dialog.selected_provider {
                    Style::default()
                        .fg(theme.foreground)
                        .bg(theme.selection)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.foreground)
                };
                Line::from(Span::styled(provider.name.clone(), style))
            })
            .collect();

        let provider_list = List::new(providers).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme.border_style(true))
                .title(" Providers ")
                .padding(Padding::horizontal(1)),
        );
        // ListState both keeps the selection visible and aligns whole
        // pages: the official list can be far taller than the viewport
        // (openrouter 300+), and a stateless List would stay pinned at the
        // top. Per-row styling stays with the Spans above — no
        // highlight_style. The `offset` comes from the dialog: paging needs
        // page alignment, while ListState by itself only scrolls minimally
        // (see `ProviderDialog::provider_window`).
        let mut provider_state = ListState::default()
            .with_offset(dialog.provider_window())
            .with_selected(Some(dialog.selected_provider));
        frame.render_stateful_widget(provider_list, left, &mut provider_state);
        // ratatui corrects the offset to the first item actually visible
        // now (`state.offset = first_visible_index` inside `List::render`).
        // Recording it lets the next page step start from the **visible**
        // window — especially important right after the list is replaced or
        // preselected deep into it.
        let provider_visible = provider_state.offset();

        let provider_name = dialog.selected_provider_name().unwrap_or_default();
        let status = chat_state.model_list_state(provider_name);
        let models = dialog.current_models_ref();

        let model_lines: Vec<Line> = if models.is_empty() {
            let placeholder = if status.is_loading() {
                "Loading models..."
            } else {
                "(no models available)"
            };
            vec![Line::from(Span::styled(
                placeholder,
                Style::default()
                    .fg(theme.muted)
                    .add_modifier(Modifier::ITALIC),
            ))]
        } else {
            models
                .iter()
                .enumerate()
                .map(|(index, model)| {
                    let style = if index == dialog.selected_model {
                        Style::default()
                            .fg(theme.foreground)
                            .bg(theme.selection)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme.foreground)
                    };
                    Line::from(Span::styled(model.name.clone(), style))
                })
                .collect()
        };

        let models_title = if status.is_loading() && !models.is_empty() {
            format!(" Models ({}) · refreshing… ", models.len())
        } else {
            format!(" Models ({}) ", models.len())
        };
        let model_list = List::new(model_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme.border_style(true))
                .title(models_title)
                .padding(Padding::horizontal(1)),
        );
        let mut model_state = ListState::default()
            .with_offset(dialog.model_window())
            .with_selected(Some(
                dialog.selected_model.min(models.len().saturating_sub(1)),
            ));
        frame.render_stateful_widget(model_list, right, &mut model_state);
        let model_visible = model_state.offset();

        // Status line, one sentence per fetch state: success reports the
        // count, failure the reason, missing key just a hint.
        let (status_text, status_style) = match &status {
            ModelListState::Builtin => (String::new(), Style::default().fg(theme.muted)),
            ModelListState::Loading { .. } => (
                "Fetching the model list from the provider…".to_string(),
                Style::default().fg(theme.muted),
            ),
            ModelListState::Ready { .. } => (
                format!("Official model list · {} models", models.len()),
                Style::default().fg(theme.muted),
            ),
            ModelListState::Failed {
                message,
                hint_only: true,
                ..
            } => (
                format!("{message} (showing the existing list)"),
                Style::default().fg(theme.muted),
            ),
            ModelListState::Failed {
                message,
                hint_only: false,
                ..
            } => (
                format!("Failed to fetch the official model list: {message}"),
                Style::default().fg(theme.error),
            ),
            ModelListState::Unsupported => (
                "This provider has no model catalog (showing the built-in list)".to_string(),
                Style::default().fg(theme.muted),
            ),
        };
        // The `models` borrow of dialog ends above; here we take back the
        // ratatui-corrected windows.
        dialog.record_visible_windows(provider_visible, model_visible);

        frame.render_widget(
            Paragraph::new(status_text)
                .style(status_style)
                .wrap(Wrap { trim: true }),
            status_area,
        );

        let hint = Paragraph::new(Self::provider_dialog_hint(hint_area.width))
            .style(Style::default().fg(theme.muted))
            .wrap(Wrap { trim: true });
        frame.render_widget(hint, hint_area);
    }

    pub(crate) fn render_sandbox_dialog(
        &self,
        frame: &mut Frame,
        area: Rect,
        dialog: &SandboxDialog,
    ) {
        let visible = dialog.options.len() as u16;
        let dialog_area = fit_popup_rect(area, area.width.clamp(48, 72), (visible + 4).max(7));

        render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
        let block = Block::default()
            .title(" Sandbox ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.state.theme.border_active))
            .style(Style::default().bg(self.state.theme.background))
            .padding(Padding::horizontal(1));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        // One decision drives both: when the hint is dropped, the list gets its row.
        let (list_area, hint_area) = split_hint_row(inner);

        let name_width = dialog
            .options
            .iter()
            .map(|option| option.name.chars().count())
            .max()
            .unwrap_or(0);
        let items: Vec<ListItem> = dialog
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                let style = if index == dialog.selected {
                    Style::default()
                        .fg(self.state.theme.foreground)
                        .bg(self.state.theme.selection)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(self.state.theme.foreground)
                };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{:<name_width$}", option.name), style),
                    Span::styled("  ", style),
                    Span::styled(option.description, style),
                ]))
            })
            .collect();

        let mut list_state = ListState::default();
        list_state.select(Some(dialog.selected));
        frame.render_stateful_widget(List::new(items), list_area, &mut list_state);

        // The hint is the dialog's least important row: `split_hint_row` drops it
        // (rather than painting it over the list) when the box shrank to a single
        // row, and hands that row to the list.
        if let Some(hint_area) = hint_area {
            let hint = Paragraph::new("↑↓ 选择  Enter 应用  Esc 取消")
                .style(Style::default().fg(self.state.theme.muted));
            frame.render_widget(hint, hint_area);
        }
    }

    /// `/models` switch dialog: one row per `[[llm.models]]` entry,
    /// entry 0 (active) marked with ●.
    pub(crate) fn render_models_dialog(
        &self,
        frame: &mut Frame,
        area: Rect,
        dialog: &ModelsDialog,
    ) {
        let entry_count = dialog.entries.len().min(u16::MAX as usize) as u16;
        let dialog_area = fit_popup_rect(
            area,
            area.width.clamp(48, 72),
            entry_count.saturating_add(4).max(7),
        );

        render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
        let block = Block::default()
            .title(" Models ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.state.theme.border_active))
            .style(Style::default().bg(self.state.theme.background))
            .padding(Padding::horizontal(1));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let (list_area, hint_area) = split_hint_row(inner);

        let items: Vec<ListItem> = dialog
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let selected = index == dialog.selected;
                let style = if selected {
                    Style::default()
                        .fg(self.state.theme.foreground)
                        .bg(self.state.theme.selection)
                        .add_modifier(Modifier::BOLD)
                } else if index == 0 {
                    Style::default().fg(self.state.theme.foreground)
                } else {
                    Style::default().fg(self.state.theme.muted)
                };
                let marker = if index == 0 { "● " } else { "  " };
                let mut spans = vec![
                    Span::styled(marker, style),
                    Span::styled(
                        sanitize_terminal_text(&format!("{}/{}", entry.provider, entry.model)),
                        style,
                    ),
                ];
                if !entry.api_base.trim().is_empty() {
                    spans.push(Span::styled("  ", style));
                    spans.push(Span::styled(
                        sanitize_terminal_text(&entry.api_base),
                        Style::default().fg(self.state.theme.muted),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        let mut list_state = ListState::default();
        list_state.select(Some(dialog.selected));
        frame.render_stateful_widget(List::new(items), list_area, &mut list_state);

        if let Some(hint_area) = hint_area {
            let hint = Paragraph::new("↑↓ 选择  Enter 切换  Esc 取消（● 为当前模型）")
                .style(Style::default().fg(self.state.theme.muted));
            frame.render_widget(hint, hint_area);
        }
    }

    pub(crate) fn render_remote_session_dialog(
        &self,
        frame: &mut Frame,
        area: Rect,
        dialog: &RemoteSessionDialog,
    ) {
        let desired_height = match dialog.mode {
            RemoteSessionDialogMode::List => (dialog.entries.len() as u16 + 4).clamp(8, 22),
            RemoteSessionDialogMode::NewUrl => 9,
        };
        let dialog_area = fit_popup_rect(area, area.width.clamp(56, 92), desired_height);

        render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
        let title = if dialog.switch_only {
            " Switch Session "
        } else {
            " Remote Sessions "
        };
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.state.theme.border_style(true))
            .style(Style::default().bg(self.state.theme.background))
            .padding(Padding::horizontal(1));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        match dialog.mode {
            RemoteSessionDialogMode::List => {
                // One decision drives both: when the hint is dropped, the list gets its row.
                let (list_area, hint_area) = split_hint_row(inner);
                // In switch mode every row belongs to the same daemon, so
                // drop the daemon column and show a session_id tail instead.
                // Reserve 2 cols for the current-session marker (`* ` / `  `).
                let marker_width = 2usize;
                let time_width = 12usize;
                let daemon_width = if dialog.switch_only {
                    0usize
                } else {
                    (list_area.width / 3).clamp(16, 28) as usize
                };
                let id_width = if dialog.switch_only { 14usize } else { 0usize };
                let preview_width = list_area
                    .width
                    .saturating_sub(daemon_width as u16)
                    .saturating_sub(id_width as u16)
                    .saturating_sub(time_width as u16)
                    .saturating_sub(marker_width as u16)
                    .saturating_sub(6) as usize;
                let items: Vec<ListItem> = dialog
                    .entries
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| {
                        let selected = index == dialog.selected;
                        let style = if selected {
                            Style::default()
                                .fg(self.state.theme.foreground)
                                .bg(self.state.theme.selection)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(self.state.theme.foreground)
                        };
                        match entry {
                            RemoteSessionDialogEntry::Existing(record) => {
                                let is_current = dialog
                                    .current_session_id
                                    .as_deref()
                                    .map(|id| id == record.session_id.as_str())
                                    .unwrap_or(false);
                                let marker = if is_current { "* " } else { "  " };
                                let marker_style = if is_current {
                                    Style::default().fg(self.state.theme.accent)
                                } else {
                                    style
                                };
                                let mut spans = Vec::with_capacity(
                                    1 + 2 * ((daemon_width > 0) as usize)
                                        + 2 * ((id_width > 0) as usize)
                                        + 3,
                                );
                                spans.push(Span::styled(marker, marker_style));
                                if daemon_width > 0 {
                                    let daemon = truncate_chars(
                                        &daemon_display(&record.base_url),
                                        daemon_width,
                                    );
                                    spans.push(Span::styled(
                                        format!("{daemon:<daemon_width$}"),
                                        style,
                                    ));
                                    spans.push(Span::styled("  ", style));
                                }
                                if id_width > 0 {
                                    let id_tail = truncate_chars(&record.session_id, id_width);
                                    spans
                                        .push(Span::styled(format!("{id_tail:<id_width$}"), style));
                                    spans.push(Span::styled("  ", style));
                                }
                                let time = format_remote_time(record.last_active_at_ms);
                                spans.push(Span::styled(format!("{time:<time_width$}"), style));
                                spans.push(Span::styled("  ", style));
                                let preview = record
                                    .first_message_preview
                                    .as_deref()
                                    .filter(|value| !value.trim().is_empty())
                                    .unwrap_or("No messages yet");
                                let preview = truncate_chars(preview, preview_width.max(8));
                                spans.push(Span::styled(preview, style));
                                ListItem::new(Line::from(spans))
                            }
                            RemoteSessionDialogEntry::New => ListItem::new(Line::from(vec![
                                Span::styled("New remote session...", style),
                                Span::styled(
                                    "  configure daemon URL",
                                    Style::default().fg(self.state.theme.muted),
                                ),
                            ])),
                        }
                    })
                    .collect();
                let mut list_state = ListState::default();
                list_state.select(Some(dialog.selected));
                frame.render_stateful_widget(List::new(items), list_area, &mut list_state);

                let hint_text = if dialog.switch_only {
                    "* 当前 session  Enter 切换  Esc 取消"
                } else {
                    "Enter 继续/新建  Esc 取消"
                };
                // Drop the hint row before letting it overlap the list when the
                // popup shrank to a single row -- `split_hint_row` also gives the
                // freed row to the list.
                if let Some(hint_area) = hint_area {
                    let hint = Paragraph::new(hint_text)
                        .style(Style::default().fg(self.state.theme.muted));
                    frame.render_widget(hint, hint_area);
                }
            }
            RemoteSessionDialogMode::NewUrl => {
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(1),
                        Constraint::Length(3),
                        Constraint::Length(1),
                        Constraint::Min(1),
                    ])
                    .split(inner);
                frame.render_widget(
                    Paragraph::new("Daemon URL / IP:port")
                        .style(Style::default().fg(self.state.theme.muted)),
                    chunks[0],
                );
                let input_block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(self.state.theme.border_style(true))
                    .padding(Padding::horizontal(1));
                let input_inner = input_block.inner(chunks[1]);
                frame.render_widget(
                    Paragraph::new(dialog.url_input.value())
                        .style(self.state.theme.default_style())
                        .block(input_block),
                    chunks[1],
                );
                let cursor_x = input_inner.x.saturating_add(
                    line_prefix_width(dialog.url_input.value(), dialog.url_input.cursor())
                        .min(input_inner.width.saturating_sub(1) as usize)
                        as u16,
                );
                frame.set_cursor_position((cursor_x, input_inner.y));

                if let Some(error) = dialog.error.as_ref() {
                    frame.render_widget(
                        Paragraph::new(error.as_str())
                            .style(Style::default().fg(self.state.theme.error)),
                        chunks[2],
                    );
                }
                frame.render_widget(
                    Paragraph::new("Enter 连接并创建新的本地 session  Esc 返回列表")
                        .style(Style::default().fg(self.state.theme.muted))
                        .wrap(Wrap { trim: true }),
                    chunks[3],
                );
            }
        }
    }

    pub(crate) fn render_session_snapshot_dialog(
        &self,
        frame: &mut Frame,
        area: Rect,
        dialog: &SessionSnapshotDialog,
    ) {
        let visible_manual = dialog.manual_entries.len().min(8) as u16;
        let visible_automatic = dialog.automatic_entries.len().min(8) as u16;
        let desired_height = (visible_manual + visible_automatic + 9).clamp(14, 30);
        let dialog_area = fit_popup_rect(area, area.width.clamp(54, 96), desired_height);

        render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
        let block = Block::default()
            .title(" Load Session ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.state.theme.border_style(true))
            .style(Style::default().bg(self.state.theme.background))
            .padding(Padding::horizontal(1));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage(50),
                Constraint::Percentage(50),
                Constraint::Length(1),
            ])
            .split(inner);

        self.render_snapshot_pane(
            frame,
            chunks[0],
            " 手动存档 ",
            &dialog.manual_entries,
            dialog.manual_selected,
            dialog.active_pane == SessionSnapshotPane::Manual,
        );
        self.render_snapshot_pane(
            frame,
            chunks[1],
            " 自动存档 ",
            &dialog.automatic_entries,
            dialog.automatic_selected,
            dialog.active_pane == SessionSnapshotPane::Automatic,
        );

        let hint = Paragraph::new("↑↓ 选择  Tab 切换分栏  Enter 读取  Esc 取消")
            .style(Style::default().fg(self.state.theme.muted))
            .wrap(Wrap { trim: true });
        frame.render_widget(hint, chunks[2]);
    }

    fn render_snapshot_pane(
        &self,
        frame: &mut Frame,
        area: Rect,
        title: &str,
        entries: &[SessionSnapshotListEntry],
        selected_index: usize,
        active: bool,
    ) {
        let block = Block::default()
            .title(format!("{title}({}) ", entries.len()))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.state.theme.border_style(active))
            .style(Style::default().bg(self.state.theme.background));

        if entries.is_empty() {
            frame.render_widget(
                Paragraph::new("暂无存档")
                    .block(block)
                    .style(Style::default().fg(self.state.theme.muted)),
                area,
            );
            return;
        }

        let content_width = area.width.saturating_sub(4) as usize;
        let items: Vec<ListItem> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let selected = active && index == selected_index;
                let style = if selected {
                    Style::default()
                        .fg(self.state.theme.foreground)
                        .bg(self.state.theme.selection)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(self.state.theme.foreground)
                };
                let time = format_snapshot_time(entry.saved_at_ms);
                let detail = match entry.kind {
                    crate::session_snapshot_service::SnapshotKind::Manual => entry
                        .parent_name
                        .as_ref()
                        .map(|parent| format!("fork: {parent}"))
                        .unwrap_or_default(),
                    crate::session_snapshot_service::SnapshotKind::Auto => entry
                        .base_manual_name
                        .as_ref()
                        .map(|name| format!("来源: {name}"))
                        .unwrap_or_else(|| "未绑定".to_string()),
                };
                let prefix = if entry.depth == 0 {
                    String::new()
                } else {
                    format!("{}└ ", "  ".repeat(entry.depth.saturating_sub(1)))
                };
                let detail_width = if detail.is_empty() {
                    0
                } else {
                    (content_width / 3).clamp(8, 24)
                };
                let detail = truncate_chars(&detail, detail_width);
                let reserved = time.chars().count() + detail_width + 4;
                let name_width = content_width.saturating_sub(reserved).max(1);
                let name = truncate_chars(&format!("{prefix}{}", entry.name), name_width);
                let mut spans = vec![
                    Span::styled(format!("{name:<name_width$}"), style),
                    Span::styled("  ", style),
                    Span::styled(time, style),
                ];
                if !detail.is_empty() {
                    spans.push(Span::styled(
                        format!("  {detail}"),
                        Style::default().fg(self.state.theme.muted),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        let mut list_state = ListState::default();
        list_state.select(Some(selected_index.min(entries.len() - 1)));
        frame.render_stateful_widget(List::new(items).block(block), area, &mut list_state);
    }

    pub(crate) fn render_delete_dialog(
        &self,
        frame: &mut Frame,
        area: Rect,
        dialog: &DeleteDialog,
    ) {
        match dialog {
            DeleteDialog::Selecting { entries, selected } => {
                let max_visible = 8u16;
                let visible = (entries.len() as u16).min(max_visible);
                let dialog_area =
                    fit_popup_rect(area, area.width.clamp(50, 80), (visible + 3).max(6));

                render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
                let block = Block::default()
                    .title(" Select a turn to delete ")
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(self.state.theme.border_style(true))
                    .style(Style::default().bg(self.state.theme.background))
                    .padding(Padding::horizontal(1));
                let inner = block.inner(dialog_area);

                frame.render_widget(block, dialog_area);

                // Separate list and hint areas to avoid overlap
                // One decision drives both: when the hint is dropped, the list gets its row.
                let (list_area, hint_area) = split_hint_row(inner);

                let prefix_width = format!("{}. ", entries.len()).len() as u16;
                let content_width = list_area.width.saturating_sub(prefix_width);

                let items: Vec<ListItem> = entries
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| {
                        let is_selected = index == *selected;
                        let style = if is_selected {
                            Style::default()
                                .fg(self.state.theme.foreground)
                                .bg(self.state.theme.selection)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(self.state.theme.foreground)
                        };
                        let display = truncate_to_width(&entry.full_content, content_width);
                        ListItem::new(Line::from(Span::styled(
                            format!("{}. {}", entry.index, display),
                            style,
                        )))
                    })
                    .collect();

                // Use ListState for automatic scrolling
                let mut list_state = ListState::default();
                list_state.select(Some(*selected));
                let list = List::new(items);
                frame.render_stateful_widget(list, list_area, &mut list_state);

                // Same degradation as the other list popups: the hint row goes
                // first when there is no room for both rows, and the list keeps it.
                if let Some(hint_area) = hint_area {
                    let hint = Paragraph::new("↑↓ 选择  Enter 确认  Esc 取消")
                        .style(Style::default().fg(self.state.theme.muted));
                    frame.render_widget(hint, hint_area);
                }
            }
            DeleteDialog::Confirming {
                turn,
                subsequent_count,
            } => {
                let dialog_area = fit_popup_rect(
                    area,
                    area.width.clamp(36, 50),
                    if *subsequent_count > 0 { 8 } else { 6 },
                );

                render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
                let block = Block::default()
                    .title(" 确认删除 ")
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(self.state.theme.border_active))
                    .style(Style::default().bg(self.state.theme.background))
                    .padding(Padding::horizontal(1));
                let _inner = block.inner(dialog_area);
                let label = "删除对话: ";
                let content_width = _inner.width.saturating_sub(label.len() as u16);
                let display = truncate_to_width(&turn.full_content, content_width);

                let mut lines: Vec<Line<'_>> = vec![
                    Line::from(Span::styled(
                        format!("{}{}", label, display),
                        Style::default().fg(self.state.theme.foreground),
                    )),
                    Line::from(""),
                ];

                if *subsequent_count > 0 {
                    lines.push(Line::from(Span::styled(
                        format!("⚠ 该轮次之后还有 {} 轮对话，", subsequent_count),
                        Style::default().fg(self.state.theme.error),
                    )));
                    lines.push(Line::from(Span::styled(
                        "删除后可能丢失相关上下文。".to_string(),
                        Style::default().fg(self.state.theme.error),
                    )));
                }

                lines.push(Line::from(""));
                lines.push(Line::from(vec![
                    Span::styled(
                        "Enter 确认",
                        Style::default()
                            .fg(self.state.theme.foreground)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("  "),
                    Span::styled("Esc 取消", Style::default().fg(self.state.theme.muted)),
                ]));

                let paragraph = Paragraph::new(lines).block(block);
                frame.render_widget(paragraph, dialog_area);
            }
        }
    }

    pub(crate) fn render_quit_confirm_dialog(&self, frame: &mut Frame, area: Rect) {
        let dialog_area = fit_popup_rect(area, area.width.clamp(40, 56), 7);

        render_popup_backdrop(frame, dialog_area, area, self.state.theme.background);
        let block = Block::default()
            .title(" 退出 xiaoO ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.state.theme.border_active))
            .style(Style::default().bg(self.state.theme.background))
            .padding(Padding::horizontal(1));

        let lines: Vec<Line<'_>> = vec![
            Line::from(Span::styled(
                "确定退出 xiaoO 吗？当前会话会在退出前自动保存。",
                Style::default().fg(self.state.theme.foreground),
            )),
            Line::from(""),
            Line::from(vec![
                Span::styled(
                    "Enter 退出",
                    Style::default()
                        .fg(self.state.theme.foreground)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled("Esc 取消", Style::default().fg(self.state.theme.muted)),
                Span::raw("  "),
                Span::styled(
                    "Ctrl+C 再次确认",
                    Style::default().fg(self.state.theme.muted),
                ),
            ]),
        ];

        let paragraph = Paragraph::new(lines).block(block).wrap(Wrap { trim: true });
        frame.render_widget(paragraph, dialog_area);
    }

    pub(crate) fn render_api_key_dialog(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        dialog: &ApiKeyDialogState,
    ) {
        let rect = fit_popup_rect(area, area.width.clamp(40, 56), 8);

        render_popup_backdrop(frame, rect, area, self.state.theme.background);
        let title = sanitize_terminal_text(&format!(
            " Enter API key — {} / {} ",
            dialog.provider, dialog.model
        ));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.state.theme.border_active))
            .title(title);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2),
                Constraint::Length(3),
                Constraint::Min(1),
            ])
            .split(inner);

        let hint = Paragraph::new("Enter your API key, then press Enter. Esc to cancel.")
            .style(Style::default().fg(self.state.theme.muted));
        frame.render_widget(hint, chunks[0]);

        let toggle_label = if dialog.show_plaintext {
            "Hide"
        } else {
            "Show"
        };
        let toggle_width = toggle_label.chars().count() as u16;
        let row_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(toggle_width.saturating_add(2)),
            ])
            .split(chunks[1]);

        let input_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.state.theme.border))
            .padding(Padding::horizontal(1));
        let input_inner = input_block.inner(row_chunks[0]);
        frame.render_widget(
            input_block.style(Style::default().bg(self.state.theme.input_bg)),
            row_chunks[0],
        );

        let display_value = dialog.input.display_value(!dialog.show_plaintext);
        let input_paragraph = Paragraph::new(display_value).style(
            Style::default()
                .fg(self.state.theme.foreground)
                .bg(self.state.theme.input_bg),
        );
        frame.render_widget(input_paragraph, input_inner);

        // The toggle is pinned by hand to the middle row of the input box, so
        // it is the one area in this dialog that a collapsed `inner` does not
        // bound: on a frame too short for the box the row lands past the frame
        // and `Paragraph` would write out of bounds. Drop the button (and its
        // click target) in that case.
        let toggle_area = Rect {
            x: row_chunks[1].x,
            y: row_chunks[1].y + 1,
            width: row_chunks[1].width,
            height: 1,
        };
        self.state.render_state.api_key_toggle_area = None;
        if fits_in_frame(area, toggle_area) {
            let toggle_button =
                Paragraph::new(toggle_label).style(Style::default().fg(self.state.theme.primary));
            frame.render_widget(toggle_button, toggle_area);
            self.state.render_state.api_key_toggle_area = Some(toggle_area);
        }

        let cursor_offset = if dialog.show_plaintext {
            dialog.input.visual_cursor() as u16
        } else {
            dialog.input.cursor() as u16
        };
        let cursor_x = (input_inner.x + cursor_offset)
            .min(input_inner.x + input_inner.width.saturating_sub(1));
        frame.set_cursor_position((cursor_x, input_inner.y));

        if let Some(error) = &dialog.error {
            let error_paragraph = Paragraph::new(error.as_str())
                .style(self.state.theme.error_style())
                .wrap(Wrap { trim: true });
            frame.render_widget(error_paragraph, chunks[2]);
        }
    }
}

fn one_line_preview(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = collapsed.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

/// Build a ratatui `Text` value for the input box where the characters in
/// `sel_range` (char indices) are highlighted with `sel_style`.
fn build_input_text_with_selection(
    value: &str,
    sel_range: &std::ops::Range<usize>,
    normal_style: Style,
    sel_style: Style,
) -> Text<'static> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut char_offset: usize = 0;

    for source_line in value.split('\n') {
        let line_len = source_line.chars().count();
        let line_end = char_offset + line_len;

        let overlap_start = sel_range.start.max(char_offset);
        let overlap_end = sel_range.end.min(line_end);

        let mut spans: Vec<Span<'static>> = Vec::new();
        if overlap_start >= overlap_end {
            // No selection overlap on this line.
            spans.push(Span::styled(input_display_text(source_line), normal_style));
        } else {
            // Before selection
            let before: String = source_line
                .chars()
                .take(overlap_start - char_offset)
                .collect();
            if !before.is_empty() {
                spans.push(Span::styled(input_display_text(&before), normal_style));
            }
            // Selected portion
            let sel_local_start = overlap_start - char_offset;
            let sel_local_end = overlap_end - char_offset;
            let selected: String = source_line
                .chars()
                .skip(sel_local_start)
                .take(sel_local_end - sel_local_start)
                .collect();
            if !selected.is_empty() {
                spans.push(Span::styled(input_display_text(&selected), sel_style));
            }
            // After selection
            let after: String = source_line.chars().skip(sel_local_end).collect();
            if !after.is_empty() {
                spans.push(Span::styled(input_display_text(&after), normal_style));
            }
        }

        lines.push(Line::from(spans));
        // +1 accounts for the '\n' that was consumed by split.
        char_offset = line_end + 1;
    }

    Text::from(lines)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    let char_count = value.chars().count();
    if char_count <= max_chars {
        return value.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut truncated: String = value.chars().take(max_chars - 1).collect();
    truncated.push('…');
    truncated
}

/// Whitespace/word runs buffered while wrapping one line, plus their running
/// display widths. Drained together by `flush_pending`.
#[derive(Default)]
struct PendingBuffers {
    ws: Vec<usize>,
    ws_width: usize,
    word: Vec<usize>,
    word_width: usize,
}

/// Commit pending whitespace then pending word into the current line at
/// `(row, line_width)`, recording each char's visual position and advancing
/// the line width. Both pending buffers are drained and their width trackers
/// reset to 0. Returns the updated line width.
fn flush_pending(
    pos: &mut [(usize, usize)],
    chars: &[char],
    pending: &mut PendingBuffers,
    row: usize,
    line_width: usize,
) -> usize {
    let mut lw = line_width;
    for ci in pending.ws.drain(..) {
        pos[ci] = (row, lw);
        lw += char_display_width(chars[ci]);
    }
    pending.ws_width = 0;
    for ci in pending.word.drain(..) {
        pos[ci] = (row, lw);
        lw += char_display_width(chars[ci]);
    }
    pending.word_width = 0;
    lw
}

/// Calculate the visual cursor position considering automatic line wrapping.
///
/// Faithfully mirrors ratatui 0.28's `WordWrapper` with `Wrap { trim: false }`,
/// which is exactly what the input `Paragraph` uses. The previous
/// implementation trimmed trailing whitespace from each wrapped line, but
/// ratatui keeps it on the current line (filling up to the column width) and
/// only consumes whitespace that would overflow the break. That mismatch left
/// the cursor on the wrong row/column whenever long text wrapped around runs
/// of spaces, hit exact-fill boundaries, or mixed CJK with word breaks.
///
/// `pos[p]` holds the visual (row, col) where character `p` is rendered, and
/// `pos[len]` the end-of-text cursor. `pos[cursor]` is returned.
pub(crate) fn calculate_visual_cursor_position(
    value: &str,
    cursor: usize,
    max_width: usize,
) -> (usize, usize) {
    let positions = input_visual_positions(value, max_width);
    positions[cursor.min(positions.len() - 1)]
}

/// Character boundaries in the original input, using the rendered projection.
pub(crate) fn input_visual_positions(value: &str, max_width: usize) -> Vec<(usize, usize)> {
    let display = input_display_text(value);
    let positions = display_visual_positions(&display, max_width);
    let mut offset = 0;
    let mut mapped = Vec::with_capacity(value.chars().count() + 1);
    for ch in value.chars() {
        mapped.push(positions[offset]);
        offset += if ch == '\t' { 4 } else { 1 };
    }
    mapped.push(positions[offset]);
    mapped
}

fn display_visual_positions(value: &str, max_width: usize) -> Vec<(usize, usize)> {
    let chars: Vec<char> = value.chars().collect();
    let n = chars.len();
    let mut pos = vec![(0, 0); n + 1];
    if max_width == 0 || value.is_empty() {
        return pos;
    }

    // ratatui WordWrapper state (trim == false).
    let mut row = 0usize;
    let mut line_width = 0usize; // width of committed pending_line content
    let mut non_ws_prev = false;
    let mut pending = PendingBuffers::default();

    for (idx, &ch) in chars.iter().enumerate() {
        // ratatui splits Paragraph text on '\n' into separate input Lines
        // before wrapping, so a newline is a hard line break.
        if ch == '\n' {
            line_width = flush_pending(&mut pos, &chars, &mut pending, row, line_width);
            pos[idx] = (row, line_width);
            row += 1;
            line_width = 0;
            non_ws_prev = false;
            continue;
        }

        let sw = char_display_width(ch);
        if sw > max_width {
            // ratatui silently drops symbols wider than the line limit.
            pos[idx] = (row, line_width);
            non_ws_prev = !ch.is_whitespace();
            continue;
        }
        let is_ws = ch.is_whitespace();

        let word_found = non_ws_prev && is_ws;
        // `untrimmed_overflow` only fires when trim == false (our case) and the
        // line has no committed content yet but the symbol would overflow.
        let untrimmed_overflow =
            line_width == 0 && pending.word_width + pending.ws_width + sw > max_width;

        if word_found || untrimmed_overflow {
            // commit pending whitespace then pending word into the current line
            line_width = flush_pending(&mut pos, &chars, &mut pending, row, line_width);
        }

        let line_full = line_width >= max_width;
        let pending_word_overflow =
            sw > 0 && line_width + pending.ws_width + pending.word_width >= max_width;

        if line_full || pending_word_overflow {
            let pushed_row = row;
            let pushed_width = line_width;
            line_width = 0;
            row += 1;

            // ratatui consumes leading pending whitespace to fill the remainder
            // of the just-pushed line (rendered as background). Those chars land
            // on the pushed line, not the next one.
            let mut remaining = max_width.saturating_sub(pushed_width);
            let mut fill_col = pushed_width;
            while let Some(&ci) = pending.ws.first() {
                let cw = char_display_width(chars[ci]);
                if cw > remaining {
                    break;
                }
                pos[ci] = (pushed_row, fill_col);
                fill_col += cw;
                remaining -= cw;
                pending.ws.remove(0);
                pending.ws_width -= cw;
            }

            // When the pending whitespace buffer is fully consumed at the break,
            // ratatui drops the current whitespace symbol (the first one of the
            // next word). Position it at the end of the just-pushed line so the
            // cursor clamps there instead of jumping to the next row prematurely.
            if is_ws && pending.ws.is_empty() {
                pos[idx] = (pushed_row, max_width);
                non_ws_prev = false;
                continue;
            }
        }

        if is_ws {
            pending.ws.push(idx);
            pending.ws_width += sw;
        } else {
            pending.word.push(idx);
            pending.word_width += sw;
        }
        non_ws_prev = !is_ws;
    }

    // end-of-input tail, mirroring ratatui's `process_input`
    if line_width == 0 && pending.word.is_empty() && !pending.ws.is_empty() {
        // trailing whitespace with no following word on an empty line: ratatui
        // emits a blank line first, then the whitespace starts the next row.
        row += 1;
    }
    line_width = flush_pending(&mut pos, &chars, &mut pending, row, line_width);
    pos[n] = (row, line_width);

    pos
}

impl App {
    /// Render the one-shot `/btw` side-question overlay.
    ///
    /// Layout mirrors the transcript dialogs: rounded border, the question as
    /// the header, streamed markdown answer in the body, and a one-line key
    /// hint at the bottom. The answer body is fixed-height and pages by one
    /// screen; the writer adopts the measured row count / viewport height back
    /// into the dialog so the key handler can page and clamp against the last
    /// painted viewport, and draws a border-column scrollbar plus a
    /// `first-last/total` window in the title when the answer overflows.
    pub(crate) fn render_btw_dialog(
        frame: &mut Frame,
        area: Rect,
        dialog: &mut BtwDialog,
        theme: Theme,
        spinner: &str,
    ) {
        let width = (area.width * 3 / 4).clamp(48, 100).min(area.width);
        let height = (area.height / 2).clamp(9, 20).min(area.height);
        let dialog_area = fit_popup_rect(area, width, height);
        // Every early return below leaves no scrollbar to hit-test, so the
        // pointer area is cleared up front and only restored when the track is
        // actually painted.
        dialog.scrollbar_area = None;
        if dialog_area.is_empty() {
            return;
        }
        render_popup_backdrop(frame, dialog_area, area, theme.background);

        let inner = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1)])
            .margin(1)
            .split(dialog_area)[0];
        if inner.is_empty() {
            return;
        }
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner);
        let (header_area, status_area, body_area) = (rows[0], rows[1], rows[2]);

        // Body: markdown answer, cached by (answer length, width). The
        // markdown renderer emits one `Line` per *logical* line, so a paragraph
        // longer than the body would be clipped; wrap every line into visual
        // rows here. The cached list is then exactly what the body paints, and
        // the pager counts and pages real screen rows.
        let body_width = body_area.width;
        if body_width > 0
            && !dialog.answer.is_empty()
            && (dialog.rendered_answer_len != dialog.answer.len()
                || dialog.rendered_width != body_width)
        {
            let (lines, _) =
                crate::markdown::render_markdown_with_horiz(&dialog.answer, &theme, body_width, 0);
            dialog.rendered_lines = lines
                .iter()
                .flat_map(|line| crate::render::wrap_line_to_visual_lines(line, body_width))
                .collect();
            dialog.rendered_answer_len = dialog.answer.len();
            dialog.rendered_width = body_width;
        }
        let total_lines = dialog.rendered_lines.len();
        dialog.sync_viewport(total_lines, body_area.height as usize);
        let max_scroll = dialog.max_scroll_offset();
        let position = (max_scroll > 0).then(|| {
            let first = dialog.scroll_offset + 1;
            let last = (dialog.scroll_offset + dialog.visible_height).min(dialog.total_lines);
            format!(" {first}-{last}/{} ", dialog.total_lines)
        });

        let hint = if dialog.is_editable() {
            " Enter 提交   esc 关闭 "
        } else {
            " copy c   j/k ↑/↓ PgUp/PgDn Home/End  esc "
        };
        let mut title = vec![Span::styled(
            " /btw ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )];
        if let Some(position) = position {
            title.push(Span::styled(position, Style::default().fg(theme.muted)));
        }
        let block = Block::default()
            .title(Line::from(title))
            .title_bottom(Line::from(Span::styled(
                hint,
                Style::default().fg(theme.muted),
            )))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.border_active))
            .style(Style::default().fg(theme.foreground).bg(theme.background));
        frame.render_widget(block, dialog_area);

        // Question / editable input line. Editable text reuses the same
        // display projection as the other dialogs, and the caret is drawn by
        // the terminal cursor instead of a synthetic block character.
        let editable = dialog.is_editable();
        let (question_text, question_style) = if editable {
            (
                dialog.input.display_value(false),
                Style::default().fg(theme.foreground),
            )
        } else {
            (
                dialog.question.clone(),
                Style::default().fg(theme.secondary),
            )
        };
        let header = Paragraph::new(Line::from(vec![
            Span::styled(
                "/btw  ",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(sanitize_terminal_text(&question_text), question_style),
        ]));
        frame.render_widget(header, header_area);
        if editable && header_area.width > 0 {
            let prefix_width = 6u16; // "/btw  "
            let x = header_area
                .x
                .saturating_add(prefix_width)
                .saturating_add(dialog.input.visual_cursor() as u16);
            let max_x = header_area
                .x
                .saturating_add(header_area.width)
                .saturating_sub(1);
            frame.set_cursor_position((x.min(max_x), header_area.y));
        }

        // Status line: spinner while waiting for the first token, or the error
        // (a partial answer may already be visible below it).
        if let BtwStatus::Failed(error) = &dialog.status {
            let status = Paragraph::new(sanitize_terminal_text(&format!("✗ {error}")))
                .style(Style::default().fg(theme.error));
            frame.render_widget(status, status_area);
        } else if dialog.is_running() && dialog.answer.is_empty() {
            let status = Paragraph::new(sanitize_terminal_text(spinner))
                .style(Style::default().fg(theme.muted));
            frame.render_widget(status, status_area);
        }

        // Body: only the rows of the measured window are painted (the cache is
        // already visual rows), so no whole-answer clone and no scroll offset
        // conversion is needed.
        if body_width == 0 {
            return;
        }
        let start = dialog.scroll_offset.min(dialog.rendered_lines.len());
        let end = start
            .saturating_add(dialog.visible_height)
            .min(dialog.rendered_lines.len());
        let body = Paragraph::new(dialog.rendered_lines[start..end].to_vec());
        frame.render_widget(body, body_area);

        // Scrollbar on the right border column — the same convention as the
        // plan panel: the thumb sits on the border, so the body keeps its full
        // width. Only drawn when the answer actually overflows the body, and
        // the painted rect doubles as the mouse hit area for thumb dragging.
        if max_scroll > 0 && body_area.height > 0 {
            let scrollbar_area = Rect {
                x: dialog_area.x,
                y: body_area.y,
                width: dialog_area.width,
                height: body_area.height,
            };
            dialog.scrollbar_area = Some(scrollbar_area);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_style(Style::default().fg(theme.border))
                .thumb_style(Style::default().fg(theme.accent));
            frame.render_stateful_widget(scrollbar, scrollbar_area, &mut dialog.scrollbar_state);
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/render/overlay_test.rs"]
mod tests;
