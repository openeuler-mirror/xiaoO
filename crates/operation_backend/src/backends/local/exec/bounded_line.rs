//! Bounded line reading for streaming exec.
//!
//! `BufReader::lines()` allocates a `String` for the whole line before the
//! caller can apply any limit. A tool that emits a multi-hundred-MiB single
//! line (for example GNU `grep` over a serialized JSON blob) therefore makes
//! the xiaoO process allocate the entire line, and the downstream
//! `replace` / JSON serialization / disk write copy it several more times.
//!
//! [`read_bounded_line`] keeps at most [`MAX_LINE_BYTES`] in memory for a
//! single line while still consuming the rest of the line from the pipe, so
//! the child keeps running and later lines remain readable.

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Maximum number of bytes kept for a single output line.
pub(super) const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Maximum number of bytes a single exec may hand to the caller or sink.
pub(super) const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;

/// Marker appended to a line that was cut at [`MAX_LINE_BYTES`].
pub(super) const LINE_TRUNCATED_MARKER: &str =
    " [...xiaoo: line truncated at 1 MiB; re-run with a narrower command...]";

/// Marker appended to a buffered stream that was cut at [`MAX_STREAM_BYTES`].
pub(super) const STREAM_TRUNCATED_MARKER: &str =
    "\n[xiaoo: output truncated at 16 MiB; re-run with a narrower command or page the output]\n";

/// Result of reading one line with [`read_bounded_line`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LineRead {
    /// The pipe reached EOF without producing any bytes.
    Eof,
    /// A complete line, or the final unterminated line, was read.
    ///
    /// `truncated` is true when the line exceeded the byte budget and only
    /// its prefix is in `buf`.
    Line { truncated: bool },
}

/// Read one line from `reader` into `buf`, keeping at most `max_bytes`.
///
/// The remainder of an over-long line is consumed and discarded so the reader
/// stays aligned with the next line. `buf` is cleared on entry and never
/// exceeds `max_bytes`.
pub(super) async fn read_bounded_line<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<LineRead>
where
    R: AsyncBufRead + Unpin,
{
    buf.clear();
    let mut truncated = false;

    loop {
        let available = match reader.fill_buf().await {
            Ok(available) => available,
            Err(_) => {
                // Return whatever prefix was captured before the pipe error;
                // an empty prefix at EOF-like conditions is still EOF.
                if buf.is_empty() && !truncated {
                    return Ok(LineRead::Eof);
                }
                return Ok(LineRead::Line { truncated });
            }
        };
        if available.is_empty() {
            if buf.is_empty() && !truncated {
                return Ok(LineRead::Eof);
            }
            return Ok(LineRead::Line { truncated });
        }

        let newline = available.iter().position(|&byte| byte == b'\n');
        let (line_bytes, consume, line_done) = match newline {
            Some(position) => (position, position + 1, true),
            None => (available.len(), available.len(), false),
        };

        if !truncated {
            let keep = line_bytes.min(max_bytes.saturating_sub(buf.len()));
            buf.extend_from_slice(&available[..keep]);
            if keep < line_bytes {
                truncated = true;
            }
        }

        reader.consume(consume);

        if line_done {
            return Ok(LineRead::Line { truncated });
        }
    }
}

/// Drop trailing bytes that form an incomplete UTF-8 sequence.
///
/// `read_bounded_line` cuts an over-long line at a byte boundary, which can
/// split a multi-byte character. Callers that need valid UTF-8 (for example
/// the dyn-sandbox stderr parser, which drops non-UTF-8 lines) call this
/// before decoding so a truncated line is not discarded wholesale.
pub(super) fn trim_incomplete_utf8(bytes: &mut Vec<u8>) {
    for _ in 0..3 {
        match std::str::from_utf8(bytes) {
            Ok(_) => return,
            Err(error) if error.error_len().is_none() => {
                bytes.pop();
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
#[path = "../../../../../../tests/unit/operation_backend/backends/local/exec/bounded_line_test.rs"]
mod tests;
