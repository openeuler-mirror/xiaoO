//! opencode-style text paging.
//!
//! The read tool never materialises a whole file: it asks the backend for byte
//! ranges (`FIRST_CHUNK` first, growing to `MAX_SCAN_CHUNK`) and stops as soon as
//! one page is full. A page is bounded by `PAGE_LINES` lines and `PAGE_BYTES`
//! bytes; a line larger than a page is never returned whole — only its
//! `EXCERPT_CHARS` head, with `next` pointing right past it.
//!
//! Reference: opencode `packages/core/src/tool/read-filesystem.ts`
//! (`MAX_READ_LINES`, `MAX_READ_BYTES`, `FIRST_CHUNK`, `MAX_SCAN_CHUNK`,
//! `EXCERPT_CHARS`, `oversized`/`next`).

use std::time::Duration;

use agent_contracts::backend::capability::filesystem::{OperationFileSystem, ReadRangeRequest};
use agent_contracts::backend::{BackendPath, OperationError};
use tokio::time::Instant;

use super::super::output::TextOutput;
use crate::r#impl::fs_timeout::{timed, DEFAULT_FS_TIMEOUT_MS};

pub const PAGE_LINES: u64 = 2_000;
pub const PAGE_BYTES: usize = 50 * 1024;
pub const EXCERPT_CHARS: usize = 2_000;
const FIRST_CHUNK: u64 = 256 * 1024;
const MAX_SCAN_CHUNK: u64 = 4 * 1024 * 1024;
/// Total wall-clock budget for one paged read. Each range call is already
/// individually timed; this bounds the *sum* so a backend that answers slowly
/// (rather than hanging outright) cannot stretch a single read indefinitely.
const PAGE_TOTAL_TIMEOUT_MS: u64 = 3 * DEFAULT_FS_TIMEOUT_MS;
/// Bytes kept per line: one page, plus enough to decode `EXCERPT_CHARS` in UTF-8.
const HEAD_CAP: usize = PAGE_BYTES + 4 * (EXCERPT_CHARS + 1);

#[derive(Debug)]
pub struct TextPage {
    pub output: TextOutput,
    /// A NUL byte appeared inside the consumed range → treat as binary.
    pub binary: bool,
}

struct Page {
    start_line: u64,
    max_lines: u64,
    lines: Vec<String>,
    bytes: usize,
    next: Option<u64>,
    oversized: Option<(u64, u64)>,
    done: bool,
}

impl Page {
    fn new(start_line: u64, max_lines: u64) -> Self {
        Self {
            start_line,
            max_lines,
            lines: Vec::new(),
            bytes: 0,
            next: None,
            oversized: None,
            done: false,
        }
    }

    /// One complete line: `head` holds at most `HEAD_CAP` bytes, `len` is its
    /// true byte length.
    fn push(&mut self, line_no: u64, head: &[u8], len: usize) {
        if self.done || line_no < self.start_line {
            return;
        }
        if len > PAGE_BYTES {
            if self.lines.is_empty() {
                self.oversized = Some((line_no, len as u64));
                self.next = Some(line_no + 1);
                self.lines.push(excerpt(head));
            } else {
                self.next = Some(line_no);
            }
            self.done = true;
            return;
        }
        if line_no - self.start_line >= self.max_lines {
            self.next = Some(line_no);
            self.done = true;
            return;
        }
        let text = decode_line(head);
        let cost = text.len() + usize::from(!self.lines.is_empty());
        if !self.lines.is_empty() && self.bytes + cost > PAGE_BYTES {
            self.next = Some(line_no);
            self.done = true;
            return;
        }
        self.bytes += cost;
        self.lines.push(text);
        if self.lines.len() as u64 >= self.max_lines {
            self.next = Some(line_no + 1);
            self.done = true;
        }
    }
}

fn decode_line(raw: &[u8]) -> String {
    let end = if raw.last() == Some(&b'\r') {
        raw.len() - 1
    } else {
        raw.len()
    };
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

fn excerpt(head: &[u8]) -> String {
    String::from_utf8_lossy(head)
        .chars()
        .take(EXCERPT_CHARS)
        .collect()
}

/// Read one page of `path`, paging with byte ranges so memory stays bounded.
pub async fn read_text_page(
    fs: &dyn OperationFileSystem,
    path: &BackendPath,
    file_path: &str,
    offset: Option<u64>,
    limit: Option<u64>,
) -> Result<TextPage, OperationError> {
    read_text_page_with_budget(
        fs,
        path,
        file_path,
        offset,
        limit,
        DEFAULT_FS_TIMEOUT_MS,
        PAGE_TOTAL_TIMEOUT_MS,
    )
    .await
}

/// [`read_text_page`] with injectable budgets, so tests can prove a stuck
/// backend is cut off without waiting the production 30s/90s out.
pub(crate) async fn read_text_page_with_budget(
    fs: &dyn OperationFileSystem,
    path: &BackendPath,
    file_path: &str,
    offset: Option<u64>,
    limit: Option<u64>,
    call_timeout_ms: u64,
    total_timeout_ms: u64,
) -> Result<TextPage, OperationError> {
    let start_line = offset.unwrap_or(1).max(1);
    let max_lines = limit.unwrap_or(PAGE_LINES).min(PAGE_LINES).max(1);
    let mut page = Page::new(start_line, max_lines);

    let mut byte = 0u64;
    let mut line_no = 1u64;
    let mut head: Vec<u8> = Vec::new();
    let mut line_len = 0usize;
    let mut binary = false;
    let mut chunk_size = FIRST_CHUNK;
    let mut eof = false;
    let mut at_file_start = true;
    let deadline = Instant::now() + Duration::from_millis(total_timeout_ms);

    loop {
        // Every backend hop goes through the tool-layer safety net: local
        // `seek`/`read` run in `spawn_blocking` with no deadline of their own
        // (a stale NFS mount parks them forever), and the client backend falls
        // back to `read_text`. Bypassing `timed` here would silently drop the
        // protection the old whole-file path had.
        if Instant::now() >= deadline {
            return Err(OperationError::ExecutionFailed {
                message: format!(
                    "file_read read_range exceeded the {total_timeout_ms}ms paging budget \
                     while scanning line {line_no}"
                ),
            });
        }
        let chunk = timed(
            "file_read read_range",
            call_timeout_ms,
            fs.read_range(ReadRangeRequest {
                path: path.clone(),
                offset: byte,
                length: chunk_size,
            }),
        )
        .await
        .map_err(|e| OperationError::ExecutionFailed { message: e })?;
        if chunk.is_empty() {
            eof = true;
            break;
        }
        let mut chunk = chunk.as_slice();
        let raw_len = chunk.len() as u64;
        // opencode decodes with `ignoreBOM: true` and strips a leading BOM from the
        // first decoded text; mirror that so line 1 is counted consistently.
        if at_file_start && start_line == 1 && chunk.starts_with(&[0xEF, 0xBB, 0xBF]) {
            chunk = &chunk[3..];
        }
        at_file_start = false;
        for &b in chunk {
            if b == 0 {
                binary = true;
                break;
            }
            if b == b'\n' {
                page.push(line_no, &head, line_len);
                line_no += 1;
                head.clear();
                line_len = 0;
            } else {
                line_len += 1;
                if head.len() < HEAD_CAP {
                    head.push(b);
                }
            }
        }
        if binary || page.done {
            break;
        }
        byte += raw_len;
        // opencode grows the scan chunk ×4 up to MAX_SCAN_CHUNK.
        chunk_size = (chunk_size * 4).min(MAX_SCAN_CHUNK);
    }

    if !binary && !page.done && (line_len > 0 || !eof) {
        // EOF terminates an unterminated last line.
        page.push(line_no, &head, line_len);
    }

    // At EOF the real line count is known: every consumed `\n` bumped `line_no`,
    // and `line_len > 0` means the file ended without a trailing newline (that
    // tail is line `line_no`). Without EOF the file continues, so the total is
    // genuinely unknown and stays 0.
    let total_lines = if eof {
        line_no - 1 + if line_len > 0 { 1 } else { 0 }
    } else {
        0
    };

    // An offset past EOF used to echo the request back as the total
    // (`offset=99` on a 3-line file reported `totalLines: 99`), which reads as a
    // 99-line file to a model that then never self-corrects. Clamp the echoed
    // start to the first line past the end and say where the file ends.
    let requested_start = start_line;
    let start_line = if eof {
        start_line.min(total_lines + 1)
    } else {
        start_line
    };

    let num_lines = page.lines.len() as u64;
    let end_line = start_line + num_lines.saturating_sub(1);
    let mut content = page.lines.join("\n");
    if eof && num_lines == 0 && requested_start > total_lines.max(1) {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str(&format!(
            "…[offset {requested_start} is beyond end of file ({total_lines} lines): \
             no content to show.]…"
        ));
    }
    if let Some((line, size)) = page.oversized {
        content.push_str(&format!(
            "\n\n…[line {line} is {size} bytes, larger than the {PAGE_BYTES}-byte page: showing its first \
             {EXCERPT_CHARS} characters. Re-read with offset={} to continue after it.]…",
            line + 1
        ));
    } else if let Some(next) = page.next {
        content.push_str(&format!(
            "\n\n…[page limited to {PAGE_LINES} lines / {PAGE_BYTES} bytes (opencode-style paging): \
             showing lines {start_line}–{end_line}. Re-read with offset={next} to continue.]…"
        ));
    }

    Ok(TextPage {
        output: TextOutput {
            file_path: file_path.to_string(),
            content,
            num_lines,
            start_line,
            // Exact at EOF; 0 means "unknown, the file continues".
            total_lines,
            next: page.next,
            oversized: page
                .oversized
                .map(|(line, bytes)| super::super::output::OversizedLine { line, bytes }),
        },
        binary,
    })
}
