//! Server-Sent Events stream parser for AI provider streaming responses.

use eventsource_stream::Eventsource;
use futures_core::Stream;
use reqwest::Response;
use std::pin::Pin;
use tokio_stream::StreamExt;

/// A parsed Server-Sent Events item from a streaming AI provider response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseEvent {
    /// A non-empty JSON payload line from `data: ...`.
    Data(String),
    /// The explicit SSE stream terminator `data: [DONE]`.
    Done,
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
/// Transport-level errors from the underlying `eventsource-stream` parser
/// are forwarded as `Err(String)` items in the stream. JSON parse errors
/// are **not** produced here — this function operates on raw SSE data lines
/// only; callers are responsible for deserializing each line.
pub fn parse_sse_response(
    response: Response,
) -> Pin<Box<dyn Stream<Item = Result<SseEvent, String>> + Send>> {
    let stream =
        response
            .bytes_stream()
            .eventsource()
            .filter_map(|event_result| match event_result {
                Err(e) => Some(Err(e.to_string())),
                Ok(event) => {
                    let trimmed = event.data.trim();
                    if trimmed.is_empty() {
                        None
                    } else if trimmed == "[DONE]" {
                        Some(Ok(SseEvent::Done))
                    } else {
                        Some(Ok(SseEvent::Data(event.data)))
                    }
                }
            });

    Box::pin(stream)
}
