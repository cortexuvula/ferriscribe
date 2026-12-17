//! Stripping of inlined reasoning ("thinking") from model output.
//!
//! Some providers — notably Ollama's OpenAI-compatible endpoint with
//! reasoning models — inline the model's `<think>…</think>` block into the
//! content/delta `content` field instead of returning it in a separate
//! reasoning field (which the wire layer already reduces to a length).
//! Both providers delegate to the shared OpenAI-compatible client, so
//! stripping here covers every consumer of `complete`, `complete_stream`,
//! and `complete_with_tools` — chat, SOAP, letters, translation, OCR, and
//! the agent loop alike.
//!
//! PHI: reasoning can echo clinical content. Stripping it inside the
//! provider layer means the reasoning text never crosses the provider
//! boundary — only the answer does.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_core::stream::Stream;

use medical_core::{error::AppResult, types::StreamChunk};

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

/// Strip a leading `<think>…</think>` block from a complete response. If the
/// block is never closed, everything is reasoning — return the empty
/// remainder. Only a LEADING block (after optional whitespace) is stripped;
/// mid-text blocks are left alone.
pub fn strip_leading_think_block(content: &str) -> &str {
    let trimmed = content.trim_start();
    let Some(rest) = trimmed.strip_prefix(THINK_OPEN) else {
        return content;
    };
    match rest.find(THINK_CLOSE) {
        Some(end) => rest[end + THINK_CLOSE.len()..].trim_start(),
        None => "",
    }
}

/// State of a [`ThinkFilter`].
#[derive(Default)]
enum ThinkState {
    /// Still deciding whether the stream opens with a `<think>` block;
    /// `buf` holds everything seen so far (bounded ambiguity — see
    /// [`ThinkFilter::push`]).
    #[default]
    Undecided,
    /// Inside a leading think block; `buf` holds the not-yet-searched tail
    /// (kept to at most `THINK_CLOSE.len() - 1` bytes so a closing tag split
    /// across deltas is still matched). Discarded content — never emitted.
    Thinking,
    /// Think block closed; `buf` holds the whitespace run directly after
    /// `</think>` until the first non-whitespace answer character arrives
    /// (mirrors the `trim_start` in [`strip_leading_think_block`]).
    AnswerWhitespace,
    /// Not a thinking stream, or stripping complete — everything passes.
    Passthrough,
}

/// Streaming counterpart of [`strip_leading_think_block`]: feed it every
/// `Delta` text in order; it returns exactly the text that is safe to emit
/// (possibly empty while a leading think block or an ambiguous tag prefix is
/// still being received). Call [`ThinkFilter::finish`] at end of stream.
///
/// The ambiguity window is tiny: the filter only holds text while everything
/// received so far is whitespace plus a prefix of `<think>` (7 bytes). Any
/// other content settles the decision and is flushed immediately, so normal
/// streams are never delayed.
#[derive(Default)]
pub(super) struct ThinkFilter {
    state: ThinkState,
    buf: String,
}

/// Output of one [`ThinkFilter::push`] call: visible answer text (possibly
/// empty) plus the byte length of any stripped inlined `<think>…</think>`
/// reasoning consumed during this step. Reasoning text is never returned
/// (PHI rule); only its byte length is surfaced so downstream stream drivers
/// keep their idle timers alive and report live progress during thinking.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ThinkFilterOutput {
    pub(super) text: String,
    pub(super) reasoning_len: usize,
}

impl ThinkFilter {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Feed one text delta; returns visible answer text plus the byte length
    /// of any stripped reasoning consumed by this delta.
    pub(super) fn push(&mut self, text: &str) -> ThinkFilterOutput {
        self.buf.push_str(text);
        let mut reasoning_len = 0usize;
        loop {
            match self.state {
                ThinkState::Undecided => {
                    let trimmed = self.buf.trim_start();
                    if let Some(rest) = trimmed.strip_prefix(THINK_OPEN) {
                        // Leading think block confirmed — everything held so
                        // far is reasoning and is discarded, never emitted.
                        self.buf = rest.to_string();
                        self.state = ThinkState::Thinking;
                        continue;
                    }
                    if trimmed.is_empty() || THINK_OPEN.starts_with(trimmed) {
                        // Whitespace or a partial `<think>` prefix — could
                        // still become a think block, keep holding.
                        return ThinkFilterOutput {
                            text: String::new(),
                            reasoning_len,
                        };
                    }
                    // Definitively not a think block — flush verbatim
                    // (leading whitespace included, like the strip helper).
                    self.state = ThinkState::Passthrough;
                    return ThinkFilterOutput {
                        text: std::mem::take(&mut self.buf),
                        reasoning_len,
                    };
                }
                ThinkState::Thinking => {
                    if let Some(pos) = self.buf.find(THINK_CLOSE) {
                        reasoning_len += pos;
                        self.buf.drain(..pos + THINK_CLOSE.len());
                        self.state = ThinkState::AnswerWhitespace;
                        continue;
                    }
                    // No close tag yet — keep only a tag-length-minus-one
                    // tail so a split `</think>` still matches later.
                    let mut keep = self.buf.len().saturating_sub(THINK_CLOSE.len() - 1);
                    while keep < self.buf.len() && !self.buf.is_char_boundary(keep) {
                        keep += 1;
                    }
                    self.buf.drain(..keep);
                    reasoning_len += keep;
                    return ThinkFilterOutput {
                        text: String::new(),
                        reasoning_len,
                    };
                }
                ThinkState::AnswerWhitespace => match self.buf.find(|c: char| !c.is_whitespace()) {
                    Some(i) => {
                        self.buf.drain(..i);
                        self.state = ThinkState::Passthrough;
                        return ThinkFilterOutput {
                            text: std::mem::take(&mut self.buf),
                            reasoning_len,
                        };
                    }
                    // Whitespace-only so far — hold until the answer starts
                    // (a pure-whitespace remainder is dropped, like the
                    // strip helper's trim_start).
                    None => {
                        return ThinkFilterOutput {
                            text: String::new(),
                            reasoning_len,
                        };
                    }
                },
                ThinkState::Passthrough => {
                    return ThinkFilterOutput {
                        text: std::mem::take(&mut self.buf),
                        reasoning_len,
                    };
                }
            }
        }
    }

    /// End of stream (or a terminal marker): flush held text that was never
    /// proven to be part of a think block. An unterminated think block and a
    /// whitespace-only answer remainder are discarded — matching
    /// [`strip_leading_think_block`]. Afterwards the filter passes through.
    pub(super) fn finish(&mut self) -> String {
        let was_undecided = matches!(self.state, ThinkState::Undecided);
        self.state = ThinkState::Passthrough;
        if was_undecided {
            std::mem::take(&mut self.buf)
        } else {
            self.buf.clear();
            String::new()
        }
    }
}

/// Stream adapter that runs every `Delta` through a [`ThinkFilter`] so an
/// inlined leading think block never reaches the consumer as text.
///
/// `Usage`/`Done` markers are forwarded only after any still-held text is
/// flushed — the generation driver stops at `Done`, so a flush emitted
/// after it would be lost. The filter's `finish` runs when the inner stream
/// ends (or a marker arrives, whichever comes first).
pub(super) struct ThinkStripStream<S> {
    inner: S,
    filter: ThinkFilter,
    queue: VecDeque<AppResult<StreamChunk>>,
    done: bool,
}

impl<S> ThinkStripStream<S>
where
    S: Stream<Item = AppResult<StreamChunk>> + Unpin,
{
    pub(super) fn new(inner: S) -> Self {
        Self {
            inner,
            filter: ThinkFilter::new(),
            queue: VecDeque::new(),
            done: false,
        }
    }
}

impl<S> Stream for ThinkStripStream<S>
where
    S: Stream<Item = AppResult<StreamChunk>> + Unpin,
{
    type Item = AppResult<StreamChunk>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        while this.queue.is_empty() && !this.done {
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.done = true;
                    let rest = this.filter.finish();
                    if !rest.is_empty() {
                        this.queue.push_back(Ok(StreamChunk::Delta { text: rest }));
                    }
                }
                Poll::Ready(Some(item)) => match item {
                    Ok(StreamChunk::Delta { text }) => {
                        let out = this.filter.push(&text);
                        if out.reasoning_len > 0 {
                            this.queue.push_back(Ok(StreamChunk::ReasoningDelta {
                                len: out.reasoning_len,
                            }));
                        }
                        if !out.text.is_empty() {
                            this.queue
                                .push_back(Ok(StreamChunk::Delta { text: out.text }));
                        }
                    }
                    Ok(marker @ (StreamChunk::Usage(_) | StreamChunk::Done)) => {
                        // Terminal marker: any still-ambiguous held text is
                        // real content and must precede the marker.
                        let held = this.filter.finish();
                        if !held.is_empty() {
                            this.queue.push_back(Ok(StreamChunk::Delta { text: held }));
                        }
                        this.queue.push_back(Ok(marker));
                    }
                    other => this.queue.push_back(other),
                },
            }
        }
        Poll::Ready(this.queue.pop_front())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_edge_cases() {
        assert_eq!(strip_leading_think_block("  <think> forever"), "");
        assert_eq!(strip_leading_think_block("no tags"), "no tags");
        assert_eq!(strip_leading_think_block("<think>x</think>  body"), "body");
        // Mid-text think blocks are left alone (only a LEADING block is stripped).
        assert_eq!(
            strip_leading_think_block("SOAP <think>late</think>"),
            "SOAP <think>late</think>"
        );
        // Leading whitespace before the tag is part of the block.
        assert_eq!(strip_leading_think_block("\n<think>r</think>ok"), "ok");
    }

    #[test]
    fn filter_strips_split_tags_across_deltas() {
        let mut f = ThinkFilter::new();
        let o1 = f.push("<th");
        assert_eq!(o1.text, "");
        assert_eq!(o1.reasoning_len, 0);

        let o2 = f.push("ink>the patient has");
        assert_eq!(o2.text, "");

        let o3 = f.push(" chest pain</th");
        assert_eq!(o3.text, "");

        let o4 = f.push("ink>\n\nS: cough");
        assert_eq!(o4.text, "S: cough");
        assert_eq!(
            o2.reasoning_len + o3.reasoning_len + o4.reasoning_len,
            "the patient has chest pain".len()
        );
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn filter_passes_normal_text_through_immediately() {
        let mut f = ThinkFilter::new();
        assert_eq!(
            f.push("Dear Dr. Smith,"),
            ThinkFilterOutput {
                text: "Dear Dr. Smith,".into(),
                reasoning_len: 0,
            }
        );
        assert_eq!(
            f.push(" hi"),
            ThinkFilterOutput {
                text: " hi".into(),
                reasoning_len: 0,
            }
        );
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn filter_flushes_ambiguous_prefix_when_it_never_becomes_a_tag() {
        // "<think" alone is ambiguous; once it grows into something else,
        // everything flows through untouched.
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("  <think").text, "");
        assert_eq!(f.push("ing of you>").text, "  <thinking of you>");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn filter_drops_unterminated_block() {
        let mut f = ThinkFilter::new();
        let out = f.push("<think>reasoning that never ends");
        assert_eq!(out.text, "");
        assert!(out.reasoning_len > 0);
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn filter_drops_whitespace_only_answer() {
        let mut f = ThinkFilter::new();
        let out = f.push("<think>r</think>\n\n");
        assert_eq!(out.text, "");
        assert_eq!(out.reasoning_len, 1);
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn filter_flushes_undecided_buffer_at_finish() {
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("hi <th").text, "hi <th"); // not a leading tag — immediate
        let mut f2 = ThinkFilter::new();
        assert_eq!(f2.push("  <thi").text, ""); // still ambiguous at end of stream
        assert_eq!(f2.finish(), "  <thi");
    }

    #[test]
    fn filter_mid_text_tag_passes_through() {
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("SOAP note ").text, "SOAP note ");
        assert_eq!(f.push("<think>late</think>").text, "<think>late</think>");
        assert_eq!(f.finish(), "");
    }

    #[tokio::test]
    async fn stream_adapter_strips_think_and_emits_reasoning_lengths_in_order() {
        use futures_util::StreamExt;
        use medical_core::types::UsageInfo;

        let chunks: Vec<AppResult<StreamChunk>> = vec![
            Ok(StreamChunk::Delta { text: "<th".into() }),
            Ok(StreamChunk::Delta {
                text: "ink>reasoning</th".into(),
            }),
            Ok(StreamChunk::Delta {
                text: "ink>\n\nAnswer".into(),
            }),
            Ok(StreamChunk::Usage(UsageInfo {
                prompt_tokens: 1,
                completion_tokens: 2,
                total_tokens: 3,
                decode_tokens_per_second: None,
            })),
            Ok(StreamChunk::Done),
        ];
        let stripped = ThinkStripStream::new(tokio_stream::iter(chunks));
        let out: Vec<AppResult<StreamChunk>> = stripped.collect().await;

        // Every reasoning delta is reduced to length only (no text crosses the
        // boundary), and precedes the answer Delta, Usage, and Done markers.
        let mut total_reasoning = 0usize;
        let mut non_reasoning = Vec::new();
        for item in out {
            match item {
                Ok(StreamChunk::ReasoningDelta { len }) => {
                    assert!(
                        non_reasoning.is_empty(),
                        "reasoning length must precede answer and terminal markers"
                    );
                    total_reasoning += len;
                }
                other => non_reasoning.push(other),
            }
        }
        assert_eq!(total_reasoning, "reasoning".len());
        assert_eq!(non_reasoning.len(), 3, "expect Delta, Usage, Done");
        assert!(matches!(&non_reasoning[0], Ok(StreamChunk::Delta { text }) if text == "Answer"));
        assert!(matches!(&non_reasoning[1], Ok(StreamChunk::Usage(u)) if u.total_tokens == 3));
        assert!(matches!(non_reasoning[2], Ok(StreamChunk::Done)));
    }

    #[tokio::test]
    async fn stream_adapter_flushes_held_text_before_done_marker() {
        use futures_util::StreamExt;

        // "  <thi" stays ambiguous (whitespace + partial tag); when Done
        // arrives it must be flushed as a Delta BEFORE the Done marker.
        let chunks: Vec<AppResult<StreamChunk>> = vec![
            Ok(StreamChunk::Delta {
                text: "  <thi".into(),
            }),
            Ok(StreamChunk::Done),
        ];
        let stripped = ThinkStripStream::new(tokio_stream::iter(chunks));
        let out: Vec<AppResult<StreamChunk>> = stripped.collect().await;

        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], Ok(StreamChunk::Delta { text }) if text == "  <thi"));
        assert!(matches!(out[1], Ok(StreamChunk::Done)));
    }

    #[tokio::test]
    async fn stream_adapter_passes_errors_and_unterminated_block_emits_no_delta_text() {
        use futures_util::StreamExt;

        let chunks: Vec<AppResult<StreamChunk>> = vec![
            Ok(StreamChunk::Delta {
                text: "<think>cut off mid".into(),
            }),
            Err(medical_core::error::AppError::ai_provider(
                "boom".to_string(),
            )),
        ];
        let stripped = ThinkStripStream::new(tokio_stream::iter(chunks));
        let out: Vec<AppResult<StreamChunk>> = stripped.collect().await;

        // No Delta text ever leaks — only a ReasoningDelta length (keeping
        // live streams from tripping idle timeouts) followed by the error.
        assert!(
            out.iter()
                .all(|item| !matches!(item, Ok(StreamChunk::Delta { .. }))),
            "unterminated think block must never emit Delta text"
        );
        assert!(matches!(out.last(), Some(Err(_))));
    }

    #[tokio::test]
    async fn bare_truncated_open_think_tag_is_dropped_not_flushed() {
        use futures_util::StreamExt;

        // Direct filter check: exact "<think>" (with or without leading whitespace)
        // must enter Thinking immediately so `finish()` discards it, matching
        // `strip_leading_think_block("<think>") == ""`.
        assert_eq!(strip_leading_think_block("<think>"), "");
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("<think>").text, "");
        assert_eq!(f.finish(), "");

        let mut f_split = ThinkFilter::new();
        assert_eq!(f_split.push("  <th").text, "");
        assert_eq!(f_split.push("ink>").text, "");
        assert_eq!(f_split.finish(), "");

        // Stream adapter check: bare "<think>" followed immediately by Done
        // must never flush "<think>" as visible Delta text.
        let chunks: Vec<AppResult<StreamChunk>> = vec![
            Ok(StreamChunk::Delta {
                text: "<think>".into(),
            }),
            Ok(StreamChunk::Done),
        ];
        let out: Vec<AppResult<StreamChunk>> = ThinkStripStream::new(tokio_stream::iter(chunks))
            .collect()
            .await;
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Ok(StreamChunk::Done)));
    }
}
