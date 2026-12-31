//! Server-Sent Events stream parser for AI provider streaming responses.
//!
//! Implemented directly in-crate per the WHATWG EventSource framing rules
//! (instead of `eventsource-stream`, which carries unpatched panic advisory
//! `RUSTSEC-2026-0733` on UTF-8 BOM-prefixed streams).

use std::collections::VecDeque;
use std::pin::Pin;

use bytes::Bytes;
use futures_core::Stream;
use futures_util::StreamExt;
use reqwest::Response;

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// A parsed Server-Sent Events item from a streaming AI provider response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseEvent {
    /// A non-empty JSON payload line from `data: ...`.
    Data(String),
    /// The explicit SSE stream terminator `data: [DONE]`.
    Done,
}

/// Incremental WHATWG-compliant SSE byte-stream parser.
///
/// Operates on raw bytes before line-level UTF-8 decoding so neither a
/// leading UTF-8 BOM nor multi-byte UTF-8 characters split across TCP/HTTP
/// chunks can ever panic.
#[derive(Default)]
struct SseParser {
    bom_done: bool,
    bom_buf: Vec<u8>,
    pending_cr: bool,
    line_buf: Vec<u8>,
    data_lines: Vec<String>,
    pending_events: VecDeque<SseEvent>,
}

impl SseParser {
    fn feed(&mut self, chunk: &[u8]) {
        let mut slice = chunk;
        if !self.bom_done {
            while !slice.is_empty() && !self.bom_done {
                self.bom_buf.push(slice[0]);
                slice = &slice[1..];
                if !UTF8_BOM.starts_with(&self.bom_buf) {
                    self.bom_done = true;
                    let buffered = std::mem::take(&mut self.bom_buf);
                    self.feed_bytes(&buffered);
                } else if self.bom_buf.len() == UTF8_BOM.len() {
                    // Exact leading UTF-8 BOM — strip it safely.
                    self.bom_buf.clear();
                    self.bom_done = true;
                }
            }
        }
        if !slice.is_empty() {
            self.feed_bytes(slice);
        }
    }

    fn feed_bytes(&mut self, bytes: &[u8]) {
        let mut i = 0;
        if self.pending_cr {
            self.pending_cr = false;
            if bytes.first() == Some(&b'\n') {
                i = 1;
            }
        }
        while i < bytes.len() {
            match bytes[i] {
                b'\n' => {
                    self.finish_line();
                    i += 1;
                }
                b'\r' => {
                    self.finish_line();
                    if bytes.get(i + 1) == Some(&b'\n') {
                        i += 2;
                    } else {
                        if i + 1 == bytes.len() {
                            self.pending_cr = true;
                        }
                        i += 1;
                    }
                }
                b => {
                    self.line_buf.push(b);
                    i += 1;
                }
            }
        }
    }

    fn finish_line(&mut self) {
        let raw = std::mem::take(&mut self.line_buf);
        if raw.is_empty() {
            self.dispatch_event();
            return;
        }
        let line = String::from_utf8_lossy(&raw);
        // Comment lines start with ':' and are ignored.
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line.as_ref(), ""),
        };
        if field == "data" {
            self.data_lines.push(value.to_string());
        }
    }

    fn dispatch_event(&mut self) {
        if self.data_lines.is_empty() {
            return;
        }
        let data = std::mem::take(&mut self.data_lines).join("\n");
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed == "[DONE]" {
            self.pending_events.push_back(SseEvent::Done);
        } else {
            self.pending_events.push_back(SseEvent::Data(data));
        }
    }

    fn pop_event(&mut self) -> Option<SseEvent> {
        self.pending_events.pop_front()
    }
}

/// Parse an arbitrary chunked byte stream into [`SseEvent`] items.
fn parse_sse_byte_stream<S, E>(
    byte_stream: S,
) -> Pin<Box<dyn Stream<Item = Result<SseEvent, String>> + Send>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let stream = futures_util::stream::unfold(
        (Box::pin(byte_stream), SseParser::default(), false),
        |(mut inner, mut parser, mut done)| async move {
            loop {
                if let Some(ev) = parser.pop_event() {
                    return Some((Ok(ev), (inner, parser, done)));
                }
                if done {
                    return None;
                }
                match inner.next().await {
                    Some(Ok(bytes)) => {
                        parser.feed(&bytes);
                    }
                    Some(Err(err)) => {
                        done = true;
                        return Some((Err(err.to_string()), (inner, parser, done)));
                    }
                    None => {
                        return None;
                    }
                }
            }
        },
    );
    Box::pin(stream)
}

/// Parse a streaming HTTP response as Server-Sent Events (SSE), yielding
/// non-empty data lines as [`SseEvent::Data`] and the `[DONE]` sentinel as
/// [`SseEvent::Done`].
///
/// Blank `data:` keep-alive lines are silently filtered out. Surfacing
/// `data: [DONE]` explicitly lets callers distinguish a clean server-terminated
/// stream from an unexpected mid-stream TCP EOF, without synthesizing `Done`
/// prematurely on intermediate `usage` frames.
///
/// # Errors
///
/// Transport-level errors from the underlying HTTP byte stream are forwarded
/// as `Err(String)` items in the stream. JSON parse errors are **not**
/// produced here — this function operates on raw SSE data lines only; callers
/// are responsible for deserializing each line.
pub fn parse_sse_response(
    response: Response,
) -> Pin<Box<dyn Stream<Item = Result<SseEvent, String>> + Send>> {
    parse_sse_byte_stream(response.bytes_stream())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn collect_chunks(
        chunks: Vec<Result<Vec<u8>, &'static str>>,
    ) -> Vec<Result<SseEvent, String>> {
        let byte_stream =
            futures_util::stream::iter(chunks.into_iter().map(|r| r.map(Bytes::from)));
        parse_sse_byte_stream(byte_stream).collect().await
    }

    #[tokio::test]
    async fn handles_utf8_bom_without_panicking_even_when_split_across_chunks() {
        // Regression test for RUSTSEC-2026-0733 (eventsource-stream panic on UTF-8 BOM).
        let events = collect_chunks(vec![
            Ok(vec![0xEF]),
            Ok(vec![0xBB, 0xBF]),
            Ok(b"data: {\"ok\":true}\n\n".to_vec()),
            Ok(b"data: [DONE]\n\n".to_vec()),
        ])
        .await;

        assert_eq!(
            events,
            vec![
                Ok(SseEvent::Data("{\"ok\":true}".to_string())),
                Ok(SseEvent::Done),
            ]
        );

        // Stream consisting solely of a UTF-8 BOM yields no events and does not panic.
        let bom_only = collect_chunks(vec![Ok(vec![0xEF, 0xBB, 0xBF])]).await;
        assert!(bom_only.is_empty());
    }

    #[tokio::test]
    async fn parses_crlf_cr_lf_multiline_data_comments_and_split_utf8() {
        // Split a 4-byte UTF-8 emoji and CRLF boundary across chunks.
        let emoji = "🩺".as_bytes();
        let mut c1 = b": keep-alive\r\ndata: line1\r\ndata: ".to_vec();
        c1.extend_from_slice(&emoji[..2]);
        let mut c2 = emoji[2..].to_vec();
        c2.extend_from_slice(b"\r");
        let c3 = b"\n\r\ndata:   \n\ndata: [DONE]\r\r".to_vec();

        let events = collect_chunks(vec![Ok(c1), Ok(c2), Ok(c3)]).await;
        assert_eq!(
            events,
            vec![
                Ok(SseEvent::Data("line1\n🩺".to_string())),
                Ok(SseEvent::Done),
            ]
        );
    }

    #[tokio::test]
    async fn discards_unterminated_trailing_frame_on_eof_and_forwards_transport_errors() {
        let truncated = collect_chunks(vec![Ok(
            b"data: first\n\ndata: truncated_without_blank_line".to_vec(),
        )])
        .await;
        assert_eq!(truncated, vec![Ok(SseEvent::Data("first".to_string()))]);

        let errored =
            collect_chunks(vec![Ok(b"data: ok\n\n".to_vec()), Err("connection reset")]).await;
        assert_eq!(
            errored,
            vec![
                Ok(SseEvent::Data("ok".to_string())),
                Err("connection reset".to_string()),
            ]
        );
    }
}
