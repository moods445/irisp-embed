//! Incremental Server-Sent-Events parser.
//!
//! Handles chunk boundaries that split UTF-8 sequences or frame delimiters,
//! `: keepalive` comments, CRLF framing and multi-line `data:` fields.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Raised when a peer streams a frame larger than the parser can buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseError {
    pub message: String,
}

impl std::fmt::Display for SseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SseError {}

#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
}

/// Hard cap so a malformed stream cannot grow the buffer without bound.
const MAX_BUFFER: usize = 16 * 1024 * 1024;

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes, return every frame completed by this chunk.
    ///
    /// Returns an error instead of silently dropping buffered bytes when a
    /// single frame exceeds [`MAX_BUFFER`].
    pub fn push(&mut self, chunk: &[u8]) -> std::result::Result<Vec<SseFrame>, SseError> {
        let pending = self.buf.len() + chunk.len();
        if pending > MAX_BUFFER {
            return Err(SseError {
                message: format!(
                    "SSE frame exceeds the {MAX_BUFFER}-byte buffer limit (got {pending} bytes)"
                ),
            });
        }
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some((idx, sep_len)) = find_separator(&self.buf) {
            let raw: Vec<u8> = self.buf.drain(..idx + sep_len).take(idx).collect();
            if let Some(frame) = parse_frame(&raw) {
                frames.push(frame);
            }
        }
        Ok(frames)
    }

    /// Flush a trailing frame that was never terminated by a blank line.
    pub fn finish(&mut self) -> Option<SseFrame> {
        if self.buf.is_empty() {
            return None;
        }
        let raw = std::mem::take(&mut self.buf);
        parse_frame(&raw)
    }
}

/// Length of a line terminator at `buf[i]`, or `None` when `i` is not one.
///
/// A trailing lone `\r` counts as a CR terminator. If the next chunk turns out
/// to start with `\n` the extra blank line it forms is ignored by
/// [`parse_frame`], so no data is lost either way.
fn terminator_len(buf: &[u8], i: usize) -> Option<usize> {
    match buf.get(i)? {
        b'\n' => Some(1),
        b'\r' => Some(if buf.get(i + 1) == Some(&b'\n') { 2 } else { 1 }),
        _ => None,
    }
}

/// Locate a blank line: two consecutive line terminators (LF, CRLF or CR each
/// count as one), which is what separates SSE frames.
fn find_separator(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < buf.len() {
        let Some(first) = terminator_len(buf, i) else {
            i += 1;
            continue;
        };
        let next = i + first;
        if next >= buf.len() {
            return None;
        }
        if let Some(second) = terminator_len(buf, next) {
            return Some((i, first + second));
        }
        i = next;
    }
    None
}

/// Split text on any SSE line ending (CRLF, LF or CR). Terminators are ASCII so
/// byte offsets always land on `char` boundaries.
fn split_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&text[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&text[start..i]);
                i += if bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn parse_frame(raw: &[u8]) -> Option<SseFrame> {
    let text = String::from_utf8_lossy(raw);
    let mut event = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in split_lines(&text) {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => data_lines.push(value),
            "event" => event = Some(value.to_string()),
            _ => {}
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    Some(SseFrame {
        event,
        data: data_lines.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(p: &mut SseParser, chunk: &[u8]) -> Vec<SseFrame> {
        p.push(chunk).expect("within buffer limit")
    }

    #[test]
    fn parses_single_frame() {
        let mut p = SseParser::new();
        let frames = push(&mut p, b"data: {\"a\":1}\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "{\"a\":1}");
    }

    #[test]
    fn reassembles_frame_split_across_chunks() {
        let mut p = SseParser::new();
        assert!(push(&mut p, b"data: {\"he").is_empty());
        assert!(push(&mut p, b"llo\":\"wor").is_empty());
        let frames = push(&mut p, b"ld\"}\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "{\"hello\":\"world\"}");
    }

    #[test]
    fn assembles_multibyte_utf8_split_across_chunks() {
        let mut p = SseParser::new();
        let text = "data: 中文\n\n".as_bytes();
        // split in the middle of the multi-byte character
        let (a, b) = text.split_at(8);
        let mut frames = push(&mut p, a);
        frames.extend(push(&mut p, b));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "中文");
    }

    #[test]
    fn ignores_keepalive_comments() {
        let mut p = SseParser::new();
        let frames = push(&mut p, b": keepalive\n\n");
        assert!(frames.is_empty());
    }

    #[test]
    fn handles_crlf_framing() {
        let mut p = SseParser::new();
        let frames = push(&mut p, b"data: one\r\n\r\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "one");
    }

    #[test]
    fn handles_mixed_line_endings() {
        for raw in [
            b"data: x\n\r\n".as_slice(),
            b"data: x\r\n\n".as_slice(),
            b"data: x\r\r".as_slice(),
        ] {
            let mut p = SseParser::new();
            let frames = push(&mut p, raw);
            assert_eq!(frames.len(), 1, "raw {:?}", String::from_utf8_lossy(raw));
            assert_eq!(frames[0].data, "x");
        }
    }

    #[test]
    fn handles_crlf_split_across_chunks() {
        let mut p = SseParser::new();
        // A single line terminator is not enough; the blank line completes it.
        assert!(push(&mut p, b"data: x\r").is_empty());
        let frames = push(&mut p, b"\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "x");
    }

    #[test]
    fn joins_multiple_data_lines_and_reads_event_name() {
        let mut p = SseParser::new();
        let frames = push(&mut p, b"event: delta\ndata: a\ndata: b\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event.as_deref(), Some("delta"));
        assert_eq!(frames[0].data, "a\nb");
    }

    #[test]
    fn flushes_unterminated_tail() {
        let mut p = SseParser::new();
        assert!(push(&mut p, b"data: tail").is_empty());
        let frame = p.finish().expect("tail frame");
        assert_eq!(frame.data, "tail");
        assert!(p.finish().is_none());
    }

    #[test]
    fn oversized_frame_returns_error() {
        let mut p = SseParser::new();
        let chunk = vec![b'a'; MAX_BUFFER + 1];
        let error = p.push(&chunk).unwrap_err();
        assert!(error.message.contains("buffer limit"), "{}", error.message);
    }
}
