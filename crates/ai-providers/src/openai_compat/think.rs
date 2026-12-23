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
const THOUGHT_OPEN: &str = "<thought>";
const THOUGHT_CLOSE: &str = "</thought>";

/// Find the byte offset of the first ASCII case-insensitive occurrence of
/// `needle` (which must be lowercase ASCII) in `haystack`.
fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

/// Strip an ASCII case-insensitive prefix (`needle` must be lowercase ASCII).
fn strip_prefix_ascii_ci<'a>(s: &'a str, needle: &str) -> Option<&'a str> {
    let n = needle.len();
    if s.len() >= n
        && s.is_char_boundary(n)
        && s.as_bytes()[..n].eq_ignore_ascii_case(needle.as_bytes())
    {
        Some(&s[n..])
    } else {
        None
    }
}

/// Whether `prefix` is an ASCII case-insensitive prefix of `tag`.
fn is_prefix_ascii_ci(tag: &str, prefix: &str) -> bool {
    let p = prefix.len();
    p <= tag.len() && tag.as_bytes()[..p].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Strip a leading reasoning block (`<think>…</think>` or `<thought>…</thought>`,
/// ASCII case-insensitive) from a complete response.
///
/// Handles three shapes:
/// 1. Standard leading block (`<think>…</think>answer` or `<thought>…</thought>answer`).
///    If never closed, everything is reasoning — returns `""`.
/// 2. Prompt-injected opening tag: many local chat templates (Qwen3, DeepSeek-R1,
///    Gemma thinking) append `<think>\n` or `<thought>\n` in the prompt itself so
///    the model's completion begins directly with reasoning and contains only the
///    closing `</think>` / `</thought>` tag. When a closing tag appears with NO
///    preceding matching opening tag, everything through that closing tag is stripped.
/// 3. Mid-text paired blocks (e.g. `"SOAP <think>late</think>"`) have an opening
///    tag before the closing tag and are left untouched.
pub fn strip_leading_think_block(content: &str) -> &str {
    let trimmed = content.trim_start();
    for (open, close) in [(THINK_OPEN, THINK_CLOSE), (THOUGHT_OPEN, THOUGHT_CLOSE)] {
        if let Some(rest) = strip_prefix_ascii_ci(trimmed, open) {
            return match find_ascii_ci(rest, close) {
                Some(end) => rest[end + close.len()..].trim_start(),
                None => "",
            };
        }
    }
    // Prompt-injected opening tag: a closing tag with no matching opening tag
    // anywhere before it means the opening tag lived in the prompt template.
    let mut best_end: Option<usize> = None;
    for (open, close) in [(THINK_OPEN, THINK_CLOSE), (THOUGHT_OPEN, THOUGHT_CLOSE)] {
        if let Some(close_pos) = find_ascii_ci(trimmed, close) {
            let open_before = find_ascii_ci(&trimmed[..close_pos], open).is_some();
            if !open_before {
                let candidate = close_pos + close.len();
                best_end = Some(match best_end {
                    Some(prev) => prev.min(candidate),
                    None => candidate,
                });
            }
        }
    }
    if let Some(end) = best_end {
        return trimmed[end..].trim_start();
    }
    content
}

/// State of a [`ThinkFilter`].
#[derive(Default)]
enum ThinkState {
    /// Still deciding whether the stream opens with a `<think>` / `<thought>`
    /// (or empty prompt-injected `</think>` / `</thought>`) tag; `buf` holds
    /// everything seen so far (bounded ambiguity — at most 10 non-whitespace bytes).
    #[default]
    Undecided,
    /// Inside a leading reasoning block; `buf` holds the not-yet-searched tail
    /// (kept to at most `close_tag.len() - 1` bytes so a closing tag split
    /// across deltas is still matched). Discarded content — never emitted.
    Thinking { close_tag: &'static str },
    /// Reasoning block closed; `buf` holds the whitespace run directly after
    /// the closing tag until the first non-whitespace answer character arrives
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
                    if let Some(rest) = strip_prefix_ascii_ci(trimmed, THINK_OPEN) {
                        self.buf = rest.to_string();
                        self.state = ThinkState::Thinking {
                            close_tag: THINK_CLOSE,
                        };
                        continue;
                    }
                    if let Some(rest) = strip_prefix_ascii_ci(trimmed, THOUGHT_OPEN) {
                        self.buf = rest.to_string();
                        self.state = ThinkState::Thinking {
                            close_tag: THOUGHT_CLOSE,
                        };
                        continue;
                    }
                    // Empty prompt-injected closing tag right at start of stream.
                    if let Some(rest) = strip_prefix_ascii_ci(trimmed, THINK_CLOSE)
                        .or_else(|| strip_prefix_ascii_ci(trimmed, THOUGHT_CLOSE))
                    {
                        self.buf = rest.to_string();
                        self.state = ThinkState::AnswerWhitespace;
                        continue;
                    }
                    let could_be_tag = trimmed.is_empty()
                        || is_prefix_ascii_ci(THINK_OPEN, trimmed)
                        || is_prefix_ascii_ci(THOUGHT_OPEN, trimmed)
                        || is_prefix_ascii_ci(THINK_CLOSE, trimmed)
                        || is_prefix_ascii_ci(THOUGHT_CLOSE, trimmed);
                    if could_be_tag {
                        // Whitespace or a partial opening/closing tag prefix —
                        // could still become a reasoning tag, keep holding.
                        return ThinkFilterOutput {
                            text: String::new(),
                            reasoning_len,
                        };
                    }
                    // Definitively not a leading tag — flush verbatim
                    // (leading whitespace included, like the strip helper).
                    self.state = ThinkState::Passthrough;
                    return ThinkFilterOutput {
                        text: std::mem::take(&mut self.buf),
                        reasoning_len,
                    };
                }
                ThinkState::Thinking { close_tag } => {
                    if let Some(pos) = find_ascii_ci(&self.buf, close_tag) {
                        reasoning_len += pos;
                        self.buf.drain(..pos + close_tag.len());
                        self.state = ThinkState::AnswerWhitespace;
                        continue;
                    }
                    // No close tag yet — keep only a tag-length-minus-one
                    // tail so a split closing tag still matches later.
                    let mut keep = self.buf.len().saturating_sub(close_tag.len() - 1);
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
                    Ok(
                        marker @ (StreamChunk::FinishReason(_)
                        | StreamChunk::Usage(_)
                        | StreamChunk::Done),
                    ) => {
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
        // Prompt-injected `<think>` (no opening tag in completion): strip through `</think>`.
        assert_eq!(
            strip_leading_think_block("Let me translate this.\n</think>\nHola"),
            "Hola"
        );
        assert_eq!(strip_leading_think_block("</think>\nHola"), "Hola");
        // `<thought>...</thought>` and prompt-injected `</thought>` (Gemma/MedGemma).
        assert_eq!(
            strip_leading_think_block("<thought>plan</thought>\nBonjour"),
            "Bonjour"
        );
        assert_eq!(
            strip_leading_think_block("plan</thought>\nBonjour"),
            "Bonjour"
        );
        // Case-insensitive tags.
        assert_eq!(strip_leading_think_block("<THINK>r</THINK> ok"), "ok");
        assert_eq!(strip_leading_think_block("<Thought>r</Thought>\nHi"), "Hi");
        assert_eq!(
            strip_leading_think_block("internal reasoning</THINK>\nHola"),
            "Hola"
        );
        // Unclosed `<thought>` drops everything.
        assert_eq!(strip_leading_think_block("<thought>never ends"), "");
    }

    #[test]
    fn filter_strips_thought_uppercase_and_leading_close_tags() {
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("<Thou").text, "");
        let o2 = f.push("ght>plan</THOU");
        assert_eq!(o2.text, "");
        let o3 = f.push("GHT>\n\nAnswer");
        assert_eq!(o3.text, "Answer");
        assert_eq!(o2.reasoning_len + o3.reasoning_len, "plan".len());
        assert_eq!(f.finish(), "");

        // Immediate leading `</think>` (prompt-injected empty think block).
        let mut f2 = ThinkFilter::new();
        assert_eq!(f2.push("</th").text, "");
        assert_eq!(f2.push("ink>\nHola").text, "Hola");
        assert_eq!(f2.finish(), "");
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

    #[tokio::test]
    async fn stream_adapter_flushes_held_text_before_finish_reason_and_forwards_it() {
        use futures_util::StreamExt;

        let chunks: Vec<AppResult<StreamChunk>> = vec![
            Ok(StreamChunk::Delta {
                text: "  <thi".into(),
            }),
            Ok(StreamChunk::FinishReason("length".into())),
            Ok(StreamChunk::Done),
        ];
        let out: Vec<AppResult<StreamChunk>> = ThinkStripStream::new(tokio_stream::iter(chunks))
            .collect()
            .await;
        assert_eq!(out.len(), 3);
        assert!(matches!(&out[0], Ok(StreamChunk::Delta { text }) if text == "  <thi"));
        assert!(matches!(&out[1], Ok(StreamChunk::FinishReason(r)) if r == "length"));
        assert!(matches!(out[2], Ok(StreamChunk::Done)));
    }
}
