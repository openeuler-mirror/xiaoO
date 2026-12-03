//! State for the one-shot `/btw` side-question overlay.
//!
//! The dialog is intentionally transient: it is never serialized, never part
//! of the transcript, and lives only while the user is asking/reviewing a
//! side question.

use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::ScrollbarState;

use crate::input::Input;

/// Lifecycle of one `/btw` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtwStatus {
    /// Question input is focused (opened with `/btw` and no argument).
    Editing,
    /// Request dispatched, answer streaming in.
    Running,
    /// Answer complete.
    Done,
    /// Request failed; any already-streamed answer is kept for context.
    Failed(String),
}

/// One-shot side-question dialog.
pub struct BtwDialog {
    pub input: Input,
    /// Frozen question once submitted (empty while editing).
    pub question: String,
    pub answer: String,
    pub status: BtwStatus,
    /// Wrapped-line scroll offset into the rendered answer.
    pub scroll_offset: usize,
    /// Keep the view pinned to the newest answer line while streaming.
    pub follow_tail: bool,
    /// Total wrapped lines of the rendered answer (written by the renderer).
    pub total_lines: usize,
    /// Answer viewport height (written by the renderer).
    pub visible_height: usize,
    /// Scrollbar track state, synced from the last painted viewport.
    pub scrollbar_state: ScrollbarState,
    /// Scrollbar hit area (outer x/width, body y/height) — written by the
    /// renderer every frame, `None` while the answer fits the body.
    pub scrollbar_area: Option<Rect>,
    /// True while the scrollbar thumb is being dragged.
    pub scrollbar_dragging: bool,
    /// Cached markdown render of `answer` (invalidated by length/width).
    pub rendered_lines: Vec<Line<'static>>,
    pub rendered_answer_len: usize,
    pub rendered_width: u16,
}

impl BtwDialog {
    /// Open an empty dialog with the question input focused.
    pub fn editing() -> Self {
        Self::with_state("", BtwStatus::Editing)
    }

    /// Open a dialog with a question already submitted and streaming.
    pub fn submitted(question: impl Into<String>) -> Self {
        Self::with_state(question.into(), BtwStatus::Running)
    }

    fn with_state(question: impl Into<String>, status: BtwStatus) -> Self {
        let question = question.into();
        let input = if question.is_empty() {
            Input::default()
        } else {
            Input::default()
                .with_value(question.clone())
                .with_cursor(question.chars().count())
        };
        Self {
            input,
            question,
            answer: String::new(),
            status,
            scroll_offset: 0,
            follow_tail: true,
            total_lines: 0,
            visible_height: 0,
            scrollbar_state: ScrollbarState::default(),
            scrollbar_area: None,
            scrollbar_dragging: false,
            rendered_lines: Vec::new(),
            rendered_answer_len: 0,
            rendered_width: 0,
        }
    }

    pub fn is_editable(&self) -> bool {
        matches!(self.status, BtwStatus::Editing)
    }

    pub fn is_running(&self) -> bool {
        matches!(self.status, BtwStatus::Running)
    }

    /// Freeze the typed question and switch to `Running`.
    /// Returns the trimmed question to dispatch.
    pub fn submit_question(&mut self) -> Option<String> {
        if !self.is_editable() {
            return None;
        }
        let question = self.input.value().trim().to_string();
        if question.is_empty() {
            return None;
        }
        self.question = question.clone();
        self.status = BtwStatus::Running;
        self.answer.clear();
        self.scroll_offset = 0;
        self.follow_tail = true;
        self.scrollbar_dragging = false;
        self.invalidate_render();
        Some(question)
    }

    /// Append a streamed delta; `reset` discards the answer shown so far.
    pub fn apply_delta(&mut self, delta: &str, reset: bool) {
        if reset {
            self.answer.clear();
            // A retry can legitimately produce a new answer of the SAME byte
            // length as the discarded one; the render cache is keyed by length,
            // so invalidate it explicitly or the old answer would stay visible.
            self.invalidate_render();
        }
        if !delta.is_empty() {
            self.answer.push_str(delta);
        }
        if self.follow_tail {
            self.scroll_offset = self.max_scroll_offset();
        }
    }

    /// Terminal success: replace the streamed accumulation with the final
    /// answer (reconciles provider rewrites/retries).
    pub fn finish(&mut self, answer: String) {
        self.answer = answer;
        self.status = BtwStatus::Done;
        self.invalidate_render();
        if self.follow_tail {
            self.scroll_offset = self.max_scroll_offset();
        }
    }

    pub fn fail(&mut self, error: String) {
        self.status = BtwStatus::Failed(error);
        self.invalidate_render();
    }

    pub fn max_scroll_offset(&self) -> usize {
        self.total_lines.saturating_sub(self.visible_height)
    }

    /// Scroll by `delta` wrapped lines; scrolling up stops tail-following.
    pub fn scroll_by(&mut self, delta: isize) {
        let max = self.max_scroll_offset();
        let next = if delta.is_negative() {
            self.scroll_offset.saturating_sub(delta.unsigned_abs())
        } else {
            self.scroll_offset.saturating_add(delta as usize).min(max)
        };
        self.scroll_offset = next.min(max);
        self.follow_tail = self.scroll_offset >= max;
    }

    /// `End`/`g`: pin the view to the bottom of the answer.
    pub fn scroll_to_bottom(&mut self) {
        self.follow_tail = true;
        self.scroll_offset = self.max_scroll_offset();
    }

    /// Adopt a pointer-derived offset (scrollbar track click or thumb drag),
    /// clamped into range; reaching the bottom re-pins the streaming tail.
    pub fn set_scroll_offset(&mut self, offset: usize) {
        let max = self.max_scroll_offset();
        self.scroll_offset = offset.min(max);
        self.follow_tail = self.scroll_offset >= max;
        self.sync_scrollbar_state();
    }

    /// One page of the answer body: the visible height minus one row, so a
    /// single line of context survives the jump (standard pager behaviour).
    /// Never zero, so paging still works before the first paint.
    pub fn page_step(&self) -> usize {
        self.visible_height.saturating_sub(1).max(1)
    }

    /// Scroll up one page. Paging away from the tail stops tail-following, so
    /// a still-streaming answer no longer drags the view down; when there is
    /// nothing to scroll (the answer fits) the tail stays pinned, matching
    /// `scroll_by`.
    pub fn scroll_page_up(&mut self) {
        let max = self.max_scroll_offset();
        self.scroll_offset = self.scroll_offset.saturating_sub(self.page_step());
        self.follow_tail = self.scroll_offset >= max;
    }

    /// Scroll down one page; reaching the bottom re-pins the streaming tail.
    pub fn scroll_page_down(&mut self) {
        let max = self.max_scroll_offset();
        self.scroll_offset = self.scroll_offset.saturating_add(self.page_step()).min(max);
        self.follow_tail = self.scroll_offset >= max;
    }

    /// `Home`: jump to the first answer line and stop tail-following.
    pub fn scroll_to_top(&mut self) {
        self.follow_tail = false;
        self.scroll_offset = 0;
    }

    /// Adopt the metrics measured by the renderer (the answer is word-wrapped,
    /// so the row count depends on the current body width), pin the tail when
    /// it is still following, clamp the offset into range and refresh the
    /// scrollbar. The renderer is the single writer of `total_lines` /
    /// `visible_height`.
    pub fn sync_viewport(&mut self, total_lines: usize, visible_height: usize) {
        self.total_lines = total_lines;
        self.visible_height = visible_height;
        let max = self.max_scroll_offset();
        if self.follow_tail {
            self.scroll_offset = max;
        }
        self.scroll_offset = self.scroll_offset.min(max);
        self.sync_scrollbar_state();
    }

    /// Rebuild the scrollbar track from the last painted viewport, mirroring
    /// `PlanPanelState::sync_scrollbar_state`.
    pub fn sync_scrollbar_state(&mut self) {
        let max_scroll = self.max_scroll_offset();
        let scrollbar_content_length = max_scroll.saturating_add(1);
        self.scrollbar_state = self
            .scrollbar_state
            .content_length(scrollbar_content_length)
            .viewport_content_length(self.visible_height)
            .position(self.scroll_offset.min(max_scroll));
    }

    pub fn copy_text(&self) -> Option<String> {
        let answer = self.answer.trim();
        if answer.is_empty() {
            None
        } else {
            Some(answer.to_string())
        }
    }

    pub fn invalidate_render(&mut self) {
        self.rendered_answer_len = 0;
        self.rendered_width = 0;
        self.rendered_lines.clear();
    }
}
