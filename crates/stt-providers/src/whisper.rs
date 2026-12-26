//! Whisper transcription via whisper-rs.
//!
//! Wraps the whisper-rs FFI bindings to run local Whisper inference. Decodes
//! with `Greedy { best_of: 1 }` sampling plus anti-hallucination parameters
//! (suppress_blank, suppress_nst, no_context) to minimize repetition loops;
//! callers can override the sampling strategy (`best_of` > 1 → beam search)
//! and `no_context` per call. Must run inside `spawn_blocking` — the C++
//! inference is CPU/GPU-bound.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use tracing::{info, instrument};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use medical_core::error::{AppError, AppResult};

/// A timestamped text segment from local Whisper transcription.
///
/// Timestamps are in seconds (converted from whisper.cpp's centisecond output).
#[derive(Debug, Clone)]
pub struct WhisperSegment {
    /// The transcribed text for this segment, trimmed of whitespace.
    pub text: String,
    /// Segment start time in seconds.
    pub start: f64,
    /// Segment end time in seconds.
    pub end: f64,
}

/// A timestamped word from local Whisper transcription, stitched from BPE
/// subword tokens with Whisper special tokens removed.
///
/// Timestamps are in seconds (converted from whisper.cpp's centisecond output).
#[derive(Debug, Clone, PartialEq)]
pub struct TimedWord {
    /// The stitched word text, trimmed of leading/trailing whitespace.
    pub text: String,
    /// Word start time in seconds.
    pub start: f64,
    /// Word end time in seconds.
    pub end: f64,
}

impl From<TimedWord> for WhisperSegment {
    fn from(word: TimedWord) -> Self {
        Self {
            text: word.text,
            start: word.start,
            end: word.end,
        }
    }
}

/// Combined segment-level and word-level output from
/// [`WhisperTranscriber::transcribe_with_words`].
#[derive(Debug, Clone)]
pub struct WhisperTranscriptWithWords {
    /// Segment-level timestamps and text (identical to [`WhisperTranscriber::transcribe`]).
    pub segments: Vec<WhisperSegment>,
    /// Word-level timestamps stitched from BPE subword tokens.
    pub words: Vec<TimedWord>,
    /// Effective language code: normalized requested language when explicitly
    /// provided, or Whisper's detected language (`state.full_lang_id_from_state()`)
    /// when auto-detecting.
    pub language: Option<String>,
}

/// A single raw token emitted by whisper.cpp before BPE subword stitching and
/// special-token filtering.
#[derive(Debug, Clone, PartialEq)]
pub struct RawWhisperToken {
    /// Raw token text (leading whitespace marks a GPT-2/Whisper BPE word boundary).
    pub text: String,
    /// Token start time in seconds.
    pub start: f64,
    /// Token end time in seconds.
    pub end: f64,
    /// True when whisper.cpp flagged the token ID as special (`id >= token_eot`).
    pub is_special: bool,
}

/// A raw byte-level token extracted from `WhisperToken::to_bytes()` prior to
/// cross-token UTF-8 reassembly.
#[derive(Debug, Clone, PartialEq)]
pub struct RawWhisperByteToken {
    /// Raw bytes for this token (may begin or end mid-UTF-8 codepoint).
    pub bytes: Vec<u8>,
    /// Token start time in seconds.
    pub start: f64,
    /// Token end time in seconds.
    pub end: f64,
    /// True when whisper.cpp flagged the token ID as special (`id >= token_eot`).
    pub is_special: bool,
}

/// Reassemble incomplete multi-byte UTF-8 sequences split across consecutive
/// non-special Whisper BPE tokens before word stitching.
///
/// Whisper's byte-level BPE tokenizer routinely splits multi-byte UTF-8
/// characters (accented Latin, CJK ideographs, smart quotes, em-dashes) across
/// 2-4 consecutive tokens. Decoding each token independently with
/// `to_str_lossy()` replaces every split fragment with `U+FFFD`, causing
/// `word_spans_graceful` to lose alignment against `segment.to_str_lossy()`.
/// Buffering incomplete tail sequences across consecutive non-special tokens
/// (and extending the combined `[start, end]` span) preserves valid UTF-8 and
/// exact word-level timestamps.
pub fn decode_raw_byte_tokens(tokens: &[RawWhisperByteToken]) -> Vec<RawWhisperToken> {
    struct PendingUtf8 {
        bytes: Vec<u8>,
        start: f64,
        end: f64,
    }

    let sanitize_time =
        |t: f64, fallback: f64| -> f64 { if t.is_finite() { t.max(0.0) } else { fallback } };

    let flush_pending = |pending_opt: &mut Option<PendingUtf8>, out: &mut Vec<RawWhisperToken>| {
        if let Some(pending) = pending_opt.take()
            && !pending.bytes.is_empty()
        {
            out.push(RawWhisperToken {
                text: String::from_utf8_lossy(&pending.bytes).into_owned(),
                start: pending.start,
                end: pending.end,
                is_special: false,
            });
        }
    };

    let mut out = Vec::with_capacity(tokens.len());
    let mut pending_opt: Option<PendingUtf8> = None;

    for tok in tokens {
        let start = sanitize_time(tok.start, 0.0);
        let end = sanitize_time(tok.end, start).max(start);

        if tok.is_special {
            flush_pending(&mut pending_opt, &mut out);
            out.push(RawWhisperToken {
                text: String::from_utf8_lossy(&tok.bytes).into_owned(),
                start,
                end,
                is_special: true,
            });
            continue;
        }

        if tok.bytes.is_empty() {
            continue;
        }

        let pending = match pending_opt.as_mut() {
            Some(p) => {
                p.bytes.extend_from_slice(&tok.bytes);
                p.end = p.end.max(end);
                p
            }
            None => pending_opt.insert(PendingUtf8 {
                bytes: tok.bytes.clone(),
                start,
                end,
            }),
        };

        loop {
            match std::str::from_utf8(&pending.bytes) {
                Ok(valid) => {
                    if !valid.is_empty() {
                        out.push(RawWhisperToken {
                            text: valid.to_owned(),
                            start: pending.start,
                            end: pending.end,
                            is_special: false,
                        });
                    }
                    pending_opt = None;
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    match err.error_len() {
                        // Incomplete multi-byte UTF-8 sequence at the tail:
                        // keep buffered until the next non-special token supplies
                        // the remaining continuation bytes.
                        None => break,
                        // Permanently invalid byte sequence (cannot become valid
                        // with more bytes): emit valid prefix + U+FFFD and resume
                        // scanning any remaining bytes.
                        Some(bad_len) => {
                            let mut chunk = String::new();
                            if valid_up_to > 0 {
                                chunk.push_str(
                                    std::str::from_utf8(&pending.bytes[..valid_up_to])
                                        .expect("valid UTF-8 prefix"),
                                );
                            }
                            chunk.push('\u{FFFD}');
                            out.push(RawWhisperToken {
                                text: chunk,
                                start: pending.start,
                                end: pending.end,
                                is_special: false,
                            });
                            pending.bytes.drain(..valid_up_to + bad_len);
                            if pending.bytes.is_empty() {
                                pending_opt = None;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    flush_pending(&mut pending_opt, &mut out);
    out
}

/// True if `trimmed` is a Whisper special or non-speech control token such as
/// `[_BEG_]`, `[_TT_50]`, `[BLANK_AUDIO]`, `[MUSIC]`, or `<|startoftranscript|>`.
fn is_special_token_text(trimmed: &str) -> bool {
    (trimmed.starts_with("<|") && trimmed.ends_with("|>") && trimmed.len() >= 4)
        || (trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2)
}

/// True if `c` is a CJK ideograph or kana/hangul syllable where words are not
/// space-delimited, so consecutive CJK tokens must remain separate timed units.
fn is_cjk_char(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{309F}' // Hiragana
            | '\u{30A0}'..='\u{30FF}' // Katakana
            | '\u{3400}'..='\u{4DBF}' // CJK Unified Ideographs Extension A
            | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
            | '\u{AC00}'..='\u{D7AF}' // Hangul Syllables
    )
}

/// True when `trimmed` consists solely of closing/trailing punctuation that
/// belongs attached to the preceding word (e.g. `,`, `.`, `?`, `!`, `...`, `)`).
fn is_attaching_punctuation(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.chars().all(|c| {
            matches!(
                c,
                '.' | ','
                    | '!'
                    | '?'
                    | ';'
                    | ':'
                    | ')'
                    | ']'
                    | '}'
                    | '%'
                    | '…'
                    | '。'
                    | '，'
                    | '！'
                    | '？'
                    | '；'
                    | '：'
                    | '、'
            )
        })
}

/// Stitch raw whisper.cpp BPE tokens (for a single segment) into word-level
/// [`TimedWord`]s.
///
/// - Drops special tokens (`is_special == true`, `[...]`, `<|...|>`).
/// - Merges continuation BPE subwords (tokens without leading whitespace, e.g.
///   `" hyper"` + `"tensive"` → `"hypertensive"`, `" don"` + `"'t"` → `"don't"`).
/// - Attaches trailing/closing punctuation (`,`, `.`, `?`, `!`, `;`, `:`, etc.)
///   to the preceding word while extending its `end` timestamp.
/// - Preserves separate timestamps for non-space-delimited CJK characters.
pub fn stitch_tokens_to_words(tokens: &[RawWhisperToken]) -> Vec<TimedWord> {
    let mut words: Vec<TimedWord> = Vec::new();
    let mut word_broken = true;

    for tok in tokens {
        if tok.is_special {
            word_broken = true;
            continue;
        }
        let trimmed = tok.text.trim();
        if trimmed.is_empty() || is_special_token_text(trimmed) {
            word_broken = true;
            continue;
        }

        let start = if tok.start.is_finite() {
            tok.start.max(0.0)
        } else {
            0.0
        };
        let end = if tok.end.is_finite() {
            tok.end.max(start)
        } else {
            start
        };

        let has_leading_space = tok.text.starts_with(char::is_whitespace);
        let has_trailing_space = tok.text.ends_with(char::is_whitespace);

        // Rare multi-word token containing internal whitespace: split cleanly
        // and interpolate timestamps proportionally by character count.
        if trimmed.chars().any(char::is_whitespace) {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let total_chars: usize = parts
                .iter()
                .map(|p| p.chars().count())
                .sum::<usize>()
                .max(1);
            let span = (end - start).max(0.0);
            let mut offset_chars = 0usize;
            for (idx, part) in parts.iter().enumerate() {
                if is_special_token_text(part) {
                    word_broken = true;
                    continue;
                }
                let part_chars = part.chars().count();
                let p_start = start + span * (offset_chars as f64 / total_chars as f64);
                offset_chars += part_chars;
                let p_end = start + span * (offset_chars as f64 / total_chars as f64);
                let attach = idx == 0
                    && !word_broken
                    && words.last().is_some()
                    && ((!has_leading_space && !part.chars().next().is_some_and(is_cjk_char))
                        || is_attaching_punctuation(part));
                if attach {
                    let prev = words.last_mut().expect("checked above");
                    prev.text.push_str(part);
                    prev.end = prev.end.max(p_end);
                } else {
                    words.push(TimedWord {
                        text: (*part).to_owned(),
                        start: p_start,
                        end: p_end.max(p_start),
                    });
                }
                word_broken = false;
            }
            word_broken = has_trailing_space;
            continue;
        }

        let starts_cjk = trimmed.chars().next().is_some_and(is_cjk_char);
        let is_punct = is_attaching_punctuation(trimmed);
        let should_attach = !word_broken
            && words.last().is_some()
            && ((!has_leading_space && !starts_cjk) || is_punct);

        if should_attach {
            let prev = words.last_mut().expect("checked above");
            prev.text.push_str(trimmed);
            prev.end = prev.end.max(end);
        } else {
            words.push(TimedWord {
                text: trimmed.to_owned(),
                start,
                end,
            });
        }

        word_broken = has_trailing_space;
    }

    words
}

/// How a cache loads a context — injectable so tests can pin the cache's
/// contracts (reuse, eviction, failure-not-cached) without a real ggml file.
pub type ContextLoader<C> = Arc<dyn Fn(&Path) -> AppResult<Arc<C>> + Send + Sync>;

/// The cache's clock — injectable so idle eviction is deterministically
/// testable (production uses [`Instant::now`]).
pub type CacheClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Cache of one loaded context, keyed by model path.
///
/// Building a whisper context means reading the whole ggml file off disk
/// and initializing the compute graph (~1-2 s for base, ~5 s for
/// large-v3-turbo) — a per-utterance cost the translate tab paid on every
/// tap before this existed. The cache keeps one loaded context alive
/// across `transcribe` calls; each call creates its own `WhisperState`
/// from the shared context (the whisper.cpp-endorsed way to run
/// concurrent decodes).
///
/// A different `model_path` evicts and reloads — insurance against the
/// model file being switched under a live provider — and
/// [`evict_if_idle`](WhisperContextCache::evict_if_idle) drops the context
/// after a configurable span of disuse so the resident weights (up to
/// ~1.6 GB for large-v3-turbo) don't pin memory forever. The cache lives
/// as long as the owning provider: `reinit_providers`, model downloads,
/// and pairing all rebuild the provider and drop its cache.
///
/// Generic over the context type purely as a test seam — production is
/// `WhisperContextCache<WhisperContext>`.
pub struct WhisperContextCache<C> {
    loader: ContextLoader<C>,
    clock: CacheClock,
    inner: std::sync::Mutex<Option<CachedContext<C>>>,
}

struct CachedContext<C> {
    model_path: PathBuf,
    context: Arc<C>,
    last_used: Instant,
}

impl<C> WhisperContextCache<C> {
    /// Create an empty cache loading contexts with `loader` and measuring
    /// idleness against the wall clock. No model is loaded until the first
    /// [`get`](WhisperContextCache::get).
    pub fn new(loader: ContextLoader<C>) -> Self {
        Self::with_clock(loader, Arc::new(Instant::now))
    }

    /// Test seam: [`new`](WhisperContextCache::new) with an injectable clock.
    pub fn with_clock(loader: ContextLoader<C>, clock: CacheClock) -> Self {
        Self {
            loader,
            clock,
            inner: std::sync::Mutex::new(None),
        }
    }

    /// Return the loaded context for `model_path`, loading it on first use
    /// and refreshing the idle timestamp on every call.
    ///
    /// The lock is held only for the get-or-init; the returned `Arc` keeps
    /// the context alive after the lock is dropped, and a failed load is
    /// never cached (the next call retries — the missing-model error a user
    /// sees stays live rather than going stale after they download it).
    ///
    /// A poisoned lock is recovered from rather than propagated: the guarded
    /// state is always a fully-constructed `Option` (single assignment), and
    /// bricking every future transcription off one panicking load would be
    /// far worse than re-using whatever was cached.
    pub fn get(&self, model_path: &Path) -> AppResult<Arc<C>> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.as_mut()
            && cached.model_path == model_path
        {
            cached.last_used = (self.clock)();
            return Ok(Arc::clone(&cached.context));
        }
        let context = (self.loader)(model_path)?;
        *guard = Some(CachedContext {
            model_path: model_path.to_owned(),
            last_used: (self.clock)(),
            context: Arc::clone(&context),
        });
        Ok(context)
    }

    /// Drop the cached context when it has gone `max_idle` without a
    /// [`get`](WhisperContextCache::get) — frees the resident weights (the
    /// next transcription pays one model load). Returns whether a context
    /// was evicted; an empty cache is a no-op.
    ///
    /// Never evicts while an in-flight decode still holds an `Arc` to the
    /// cached context (`Arc::strong_count > 1`): refreshes `last_used` instead
    /// so a long CPU decode isn't evicted mid-flight (which would otherwise
    /// cause an overlapping or follow-up decode to load a second 1.6 GB copy).
    pub fn evict_if_idle(&self, max_idle: Duration) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Idleness is measured through the injected clock so both timestamps
        // come from the same source (the production clock IS Instant::now,
        // making this equivalent to last_used.elapsed()).
        match guard.as_mut() {
            Some(cached) if Arc::strong_count(&cached.context) > 1 => {
                cached.last_used = (self.clock)();
                false
            }
            Some(cached) if (self.clock)().duration_since(cached.last_used) < max_idle => false,
            _ => guard.take().is_some(),
        }
    }

    /// Immediately evict the cached context if it matches `model_path` (e.g.
    /// after deleting or replacing a downloaded Whisper model file). Returns
    /// `true` if an entry was removed. Any in-flight decode keeps its own `Arc`
    /// alive until completion.
    pub fn evict_path(&self, model_path: &Path) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .as_ref()
            .is_some_and(|cached| cached.model_path == model_path)
        {
            guard.take();
            true
        } else {
            false
        }
    }

    /// Immediately drop any cached context regardless of path or idleness.
    pub fn clear(&self) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.take().is_some()
    }
}

/// Complete set of language codes accepted by `whisper.cpp`'s `g_lang` table
/// (97 ISO-639-1 codes plus `"haw"` and `"yue"`). Forwarding any other tag
/// causes `whisper_lang_id` to return `-1` (local error; remote `whisper-server`
/// crash/502).
const WHISPER_SUPPORTED_LANGUAGES: &[&str] = &[
    "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar", "sv", "it",
    "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu", "ta", "no", "th", "ur",
    "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa", "lv", "bn", "sr", "az", "sl", "kn",
    "et", "mk", "br", "eu", "is", "hy", "ne", "mn", "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si",
    "km", "sn", "yo", "so", "af", "oc", "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo",
    "ht", "ps", "tk", "nn", "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln",
    "ha", "ba", "jw", "su", "yue",
];

/// Map common ISO-639-2/3 aliases onto their `whisper.cpp` code.
fn map_iso639_alias(code: &str) -> &str {
    match code {
        "eng" => "en",
        "spa" => "es",
        "fra" | "fre" => "fr",
        "deu" | "ger" => "de",
        "zho" | "chi" | "cmn" => "zh",
        "jpn" => "ja",
        "kor" => "ko",
        "por" => "pt",
        "ara" => "ar",
        "hin" => "hi",
        "rus" => "ru",
        "ita" => "it",
        "ell" | "gre" => "el",
        "nld" | "dut" => "nl",
        "pol" => "pl",
        "vie" => "vi",
        other => other,
    }
}

/// Normalize a caller-supplied language hint for Whisper (local whisper-rs and
/// remote OpenAI-compatible whisper.cpp servers).
///
/// - Trims surrounding whitespace; empty strings and `"auto"` map to `None`
///   (Whisper auto-detect).
/// - Splits BCP-47 / POSIX tags on `'-'` or `'_'` and keeps the primary
///   language subtag, lowercased (e.g. `"EN-US"` → `"en"`, `"fr_CA"` → `"fr"`).
/// - Maps common ISO-639-2/3 aliases (e.g. `"zho"` / `"cmn"` → `"zh"`) and
///   preserves whisper.cpp's supported 3-letter codes (`"yue"`, `"haw"`).
/// - Rejects unknown/unsupported tags to `None` (auto-detect) so an invalid
///   tag can never crash `whisper-server` (`whisper_lang_id == -1`).
pub(crate) fn normalize_whisper_language(language: Option<&str>) -> Option<String> {
    let trimmed = language?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let primary = trimmed
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if primary.is_empty() || primary == "auto" {
        return None;
    }
    let mapped = map_iso639_alias(&primary);
    if WHISPER_SUPPORTED_LANGUAGES.contains(&mapped) {
        Some(mapped.to_string())
    } else {
        None
    }
}

/// Resolve the sampling strategy for a decode attempt.
///
/// The default (and `Some(1)`, which is greedy's own floor) is
/// `Greedy { best_of: 1 }`; a `best_of` override above 1 switches to
/// `BeamSearch { beam_size: n, patience: 1.0 }` — the alternate decode shape
/// for recordings where greedy collapsed into a repetition loop.
fn sampling_strategy(best_of: Option<u32>) -> SamplingStrategy {
    match best_of.filter(|n| *n > 1) {
        Some(n) => SamplingStrategy::BeamSearch {
            beam_size: n as i32,
            patience: 1.0,
        },
        _ => SamplingStrategy::Greedy { best_of: 1 },
    }
}

/// Resolve the effective Whisper thread count for `available_parallelism`.
///
/// On macOS (Metal GPU builds), keep CPU helper threads bounded at `1..=4` so
/// mel preprocessing does not contend with Metal host threads or concurrent
/// CPU diarization. On Linux/Windows CPU builds, scale up to `8` threads
/// (whisper.cpp defaults to 4, underutilizing 8-16 core machines).
fn whisper_thread_count(available_parallelism: usize, is_macos: bool) -> i32 {
    let cap = if is_macos { 4 } else { 8 };
    available_parallelism.clamp(1, cap) as i32
}

fn whisper_thread_count_for_host() -> i32 {
    let cores = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4);
    whisper_thread_count(cores, cfg!(target_os = "macos"))
}

/// Resolve the reported language for a local Whisper transcript: prefer the
/// normalized caller-requested language when explicit, otherwise use Whisper's
/// detected language from `state.full_lang_id_from_state()`.
fn resolve_whisper_language(
    requested_normalized: Option<&str>,
    detected_from_state: Option<&str>,
) -> Option<String> {
    if let Some(req) = requested_normalized {
        return Some(req.to_owned());
    }
    detected_from_state
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// C abort callback invoked by whisper.cpp / ggml before graph computation.
///
/// NOTE: We deliberately wire `FullParams::set_abort_callback` +
/// `set_abort_callback_user_data` instead of `whisper-rs 0.16.0`'s
/// `set_abort_callback_safe` because `whisper-rs 0.16.0` has an upstream
/// soundness bug in `set_abort_callback_safe` (`whisper_params.rs:645`: passes
/// `*mut Box<dyn FnMut() -> bool>` to `trampoline::<F>`, causing type-confusion
/// UB on any capturing closure and leaking the boxed closure).
///
/// # Safety
/// `user_data` must be either null or a valid pointer to a live
/// `CancellationToken` that strictly outlives the synchronous `state.full()` call.
unsafe extern "C" fn cancel_token_abort_callback(user_data: *mut std::ffi::c_void) -> bool {
    if user_data.is_null() {
        return false;
    }
    // SAFETY: Caller passes `&CancellationToken` as `user_data` and keeps it
    // live across the entire synchronous `state.full()` invocation.
    // `CancellationToken::is_cancelled()` is lock-free and never unwinds.
    let token = unsafe { &*(user_data as *const CancellationToken) };
    token.is_cancelled()
}

/// Production context loader: read the ggml file and build the
/// (GPU-enabled per build features) whisper context.
pub fn load_whisper_context(model_path: &Path) -> AppResult<Arc<WhisperContext>> {
    Ok(Arc::new(
        WhisperContext::new_with_params(model_path, WhisperContextParameters::default())
            .map_err(|e| AppError::stt_provider(format!("Failed to load Whisper model: {e}")))?,
    ))
}

/// Wrapper around whisper-rs for local transcription.
///
/// Resolves its model through a shared [`WhisperContextCache`] so
/// consecutive transcriptions skip the model-load cost. Each `transcribe()`
/// still creates a fresh `WhisperState` — decoder state is per-call, the
/// loaded weights are not.
pub struct WhisperTranscriber {
    model_path: PathBuf,
    cache: Arc<WhisperContextCache<WhisperContext>>,
}

impl WhisperTranscriber {
    /// Create a transcriber that loads the model at `model_path` through
    /// `cache` on first use and reuses it afterwards.
    pub fn new(model_path: PathBuf, cache: Arc<WhisperContextCache<WhisperContext>>) -> Self {
        Self { model_path, cache }
    }

    /// Load (or reuse) the model context — the work `prewarm` performs
    /// ahead of the first transcription.
    pub fn prewarm(&self) -> AppResult<()> {
        self.cache.get(&self.model_path).map(|_| ())
    }

    /// Transcribe 16 kHz mono f32 audio.
    ///
    /// Must be called inside `tokio::task::spawn_blocking` — the underlying
    /// whisper.cpp inference is CPU/GPU-bound and would block the async runtime.
    ///
    /// # Parameters
    ///
    /// - `audio_16k_mono` — 16 kHz mono f32 PCM samples (preprocessed by [`crate::audio_prep`])
    /// - `language` — optional 2-letter language code (e.g. `"en"`); `None` = auto-detect
    /// - `best_of` — decode override: `Some(n)` with `n > 1` switches from greedy
    ///   to beam search with beam size `n` (see [`sampling_strategy`])
    /// - `no_context` — decode override: `Some(false)` disables the default
    ///   `no_context = true` anti-hallucination flag
    #[instrument(skip(self, audio_16k_mono), fields(provider = "whisper_local"))]
    pub fn transcribe(
        &self,
        audio_16k_mono: &[f32],
        language: Option<&str>,
        best_of: Option<u32>,
        no_context: Option<bool>,
    ) -> AppResult<Vec<WhisperSegment>> {
        self.transcribe_inner(audio_16k_mono, language, best_of, no_context, false, None)
            .map(|out| out.segments)
    }

    /// Transcribe 16 kHz mono f32 audio with both segment-level and word-level
    /// timestamps enabled (`params.set_token_timestamps(true)`).
    ///
    /// BPE subword tokens are reassembled across multi-byte UTF-8 boundaries
    /// via [`decode_raw_byte_tokens`] and stitched into words via
    /// [`stitch_tokens_to_words`] with Whisper special tokens (`[...]`,
    /// `<|...|>`, `id >= token_eot`) filtered out. Must be called inside
    /// `tokio::task::spawn_blocking`.
    #[instrument(skip(self, audio_16k_mono), fields(provider = "whisper_local"))]
    pub fn transcribe_with_words(
        &self,
        audio_16k_mono: &[f32],
        language: Option<&str>,
        best_of: Option<u32>,
        no_context: Option<bool>,
    ) -> AppResult<WhisperTranscriptWithWords> {
        self.transcribe_inner(audio_16k_mono, language, best_of, no_context, true, None)
    }

    /// Cancellable transcription entry point wired to whisper.cpp's ggml abort
    /// callback so cancelling a long recording aborts mid-inference cleanly.
    #[instrument(skip(self, audio_16k_mono, cancel), fields(provider = "whisper_local"))]
    pub fn transcribe_cancellable(
        &self,
        audio_16k_mono: &[f32],
        language: Option<&str>,
        best_of: Option<u32>,
        no_context: Option<bool>,
        token_timestamps: bool,
        cancel: &CancellationToken,
    ) -> AppResult<WhisperTranscriptWithWords> {
        self.transcribe_inner(
            audio_16k_mono,
            language,
            best_of,
            no_context,
            token_timestamps,
            Some(cancel),
        )
    }

    fn transcribe_inner(
        &self,
        audio_16k_mono: &[f32],
        language: Option<&str>,
        best_of: Option<u32>,
        no_context: Option<bool>,
        token_timestamps: bool,
        cancel: Option<&CancellationToken>,
    ) -> AppResult<WhisperTranscriptWithWords> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(AppError::Cancelled);
        }
        let lang_code = normalize_whisper_language(language);
        if audio_16k_mono.is_empty() {
            return Ok(WhisperTranscriptWithWords {
                segments: Vec::new(),
                words: Vec::new(),
                language: lang_code,
            });
        }

        let ctx = self.cache.get(&self.model_path)?;
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(AppError::Cancelled);
        }
        let mut state = ctx
            .create_state()
            .map_err(|e| AppError::stt_provider(format!("Failed to create Whisper state: {e}")))?;

        // Greedy decoding is more resistant to repetition loops than BeamSearch.
        // Beam search explores multiple paths and picks the highest cumulative
        // probability — which is often the repetition loop. Greedy takes the
        // single best token at each step, breaking out of loops more easily.
        // Combined with suppress_blank + no_context + trailing-silence trim,
        // this is the standard whisper.cpp anti-hallucination configuration.
        // A `best_of` override > 1 deliberately switches to beam search — the
        // retry's alternate decode shape for audio greedy couldn't decode.
        let mut params = FullParams::new(sampling_strategy(best_of));

        let n_threads = whisper_thread_count_for_host();
        params.set_n_threads(n_threads);
        params.set_language(lang_code.as_deref());
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params.set_translate(false);
        params.set_no_timestamps(false);
        params.set_token_timestamps(token_timestamps);
        // Temperature fallback breaks repetition loops: if a decoding attempt
        // looks degenerate, whisper.cpp retries with temperature += 0.2. These
        // are whisper.cpp's own default values.
        params.set_temperature(0.0);
        params.set_temperature_inc(0.2);

        // Anti-hallucination parameters — these are critical for preventing
        // the repetition loops that plague medical transcripts ("I don't know
        // if I was going to go through it" × 30, "I see a counsellor once
        // every two weeks" × 100). Without these, whisper.cpp's decoder gets
        // stuck in high-probability loops during low-energy/noisy audio.
        //
        // suppress_blank: drops the blank token from the top-k sampling,
        //   which is the #1 cause of repetition loops (the model emits blank,
        //   then repeats the preceding context).
        // suppress_non_speech_tokens: filters out tokens like [BLANK], [NOISE],
        //   [MUSIC], etc. that trigger loop behavior.
        // no_context: prevents the model from carrying decoded text from one
        // segment into the next as prompt context — this stops a loop in
        // one segment from propagating to subsequent segments. A `Some(false)`
        // override turns it off (the retry's alternate decode shape);
        // `None` keeps the anti-hallucination default.
        // max_len: caps each segment to 60 tokens (~1-2 sentences). Without
        // this, a single degenerate segment can grow to thousands of tokens
        // of repeated text.
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        params.set_no_context(no_context.unwrap_or(true));
        // Note: set_max_len is NOT used — it caps segment LENGTH IN CHARACTERS
        // (not tokens as the name might suggest). A value of 60 would
        // fragment every transcript into ~10-word pieces. The trailing-silence
        // trim + cross-segment repetition filter handle hallucinations without
        // segment-length restrictions.

        if let Some(cancel_token) = cancel {
            // SAFETY: `cancel_token` outlives the synchronous `state.full()`
            // call below, `params` is consumed by `state.full()`, and
            // `cancel_token_abort_callback` only performs a lock-free
            // `is_cancelled()` read.
            unsafe {
                params.set_abort_callback(Some(cancel_token_abort_callback));
                params.set_abort_callback_user_data(
                    cancel_token as *const CancellationToken as *mut std::ffi::c_void,
                );
            }
        }

        info!(
            samples = audio_16k_mono.len(),
            duration_s = audio_16k_mono.len() as f64 / 16_000.0,
            token_timestamps,
            n_threads,
            "Running local Whisper inference"
        );

        let full_res = state.full(params, audio_16k_mono);
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(AppError::Cancelled);
        }
        full_res.map_err(|e| AppError::stt_provider(format!("Whisper inference failed: {e}")))?;

        let detected_language = resolve_whisper_language(
            lang_code.as_deref(),
            whisper_rs::get_lang_str(state.full_lang_id_from_state()),
        );

        let num_segments = state.full_n_segments();
        let segment_capacity = validate_segment_count(num_segments)?;
        let mut segments = Vec::with_capacity(segment_capacity);
        let mut words = Vec::new();
        let eot_id = if token_timestamps {
            Some(ctx.token_eot())
        } else {
            None
        };

        for i in 0..num_segments {
            let segment = state
                .get_segment(i)
                .ok_or_else(|| AppError::stt_provider(format!("Segment {i} out of bounds")))?;

            let text = segment.to_str_lossy().map_err(|e| {
                AppError::stt_provider(format!("Failed to get segment {i} text: {e}"))
            })?;

            // whisper.cpp timestamps are in centiseconds.
            let start = segment.start_timestamp() as f64 / 100.0;
            let end = segment.end_timestamp() as f64 / 100.0;

            let text_trimmed = text.trim().to_owned();
            if !text_trimmed.is_empty() {
                segments.push(WhisperSegment {
                    text: text_trimmed,
                    start,
                    end,
                });

                if let Some(eot) = eot_id {
                    let n_tokens = segment.n_tokens();
                    let mut raw_byte_tokens = Vec::with_capacity(n_tokens.max(0) as usize);
                    for t in 0..n_tokens {
                        let Some(tok) = segment.get_token(t) else {
                            continue;
                        };
                        let data = tok.token_data();
                        let is_special = data.id >= eot;
                        let tok_bytes = tok.to_bytes().map_err(|e| {
                            AppError::stt_provider(format!(
                                "Failed to get segment {i} token {t} bytes: {e}"
                            ))
                        })?;
                        let t_start = if data.t0 >= 0 {
                            data.t0 as f64 / 100.0
                        } else {
                            start
                        };
                        let t_end = if data.t1 >= 0 {
                            (data.t1 as f64 / 100.0).max(t_start)
                        } else {
                            end.max(t_start)
                        };
                        raw_byte_tokens.push(RawWhisperByteToken {
                            bytes: tok_bytes.to_vec(),
                            start: t_start,
                            end: t_end,
                            is_special,
                        });
                    }
                    let raw_tokens = decode_raw_byte_tokens(&raw_byte_tokens);
                    words.extend(stitch_tokens_to_words(&raw_tokens));
                }
            }
        }

        info!(
            segments = segments.len(),
            words = words.len(),
            language = detected_language.as_deref().unwrap_or("unknown"),
            "Whisper transcription complete"
        );
        Ok(WhisperTranscriptWithWords {
            segments,
            words,
            language: detected_language,
        })
    }
}

/// Validate the signed segment count returned by `whisper_full_n_segments`.
/// Negative values indicate an FFI/state error and must never be cast directly
/// to `usize` (which would pass `usize::MAX` into `Vec::with_capacity` and abort).
fn validate_segment_count(num_segments: std::ffi::c_int) -> AppResult<usize> {
    usize::try_from(num_segments).map_err(|_| {
        AppError::stt_provider(format!(
            "Whisper returned negative segment count ({num_segments})"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Test double for `WhisperContext` — identity is all the cache needs.
    #[derive(Debug)]
    struct DummyCtx(u32);

    /// Loader harness: counts invocations; a raised `fail` flag makes loads
    /// error until cleared.
    #[derive(Default)]
    struct FakeLoader {
        calls: AtomicUsize,
        fail: AtomicBool,
    }

    impl FakeLoader {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    fn fake_loader(
        harness: Arc<FakeLoader>,
    ) -> impl Fn(&Path) -> AppResult<Arc<DummyCtx>> + Send + Sync {
        move |_path| {
            let n = harness.calls.fetch_add(1, Ordering::SeqCst);
            if harness.fail.load(Ordering::SeqCst) {
                Err(AppError::stt_provider("model not found".to_string()))
            } else {
                Ok(Arc::new(DummyCtx(n as u32)))
            }
        }
    }

    fn fake_cache(loader: &Arc<FakeLoader>) -> WhisperContextCache<DummyCtx> {
        WhisperContextCache::new(Arc::new(fake_loader(Arc::clone(loader))))
    }

    /// Clock harness: a mutable timestamp the test advances manually.
    fn fake_clock() -> (Arc<std::sync::Mutex<Instant>>, CacheClock) {
        let now = Arc::new(std::sync::Mutex::new(Instant::now()));
        let clock = {
            let now = Arc::clone(&now);
            Arc::new(move || *now.lock().unwrap()) as CacheClock
        };
        (now, clock)
    }

    fn advance(now: &Arc<std::sync::Mutex<Instant>>, by: Duration) {
        *now.lock().unwrap() += by;
    }

    #[test]
    fn none_or_one_keeps_greedy_sampling() {
        // The default decode (None) and an explicit Some(1) — greedy's own
        // floor — must both select the anti-hallucination greedy strategy.
        assert!(matches!(
            sampling_strategy(None),
            SamplingStrategy::Greedy { best_of: 1 }
        ));
        assert!(matches!(
            sampling_strategy(Some(1)),
            SamplingStrategy::Greedy { best_of: 1 }
        ));
    }

    #[test]
    fn best_of_above_one_switches_to_beam_search() {
        match sampling_strategy(Some(5)) {
            SamplingStrategy::BeamSearch {
                beam_size,
                patience,
            } => {
                assert_eq!(beam_size, 5);
                assert_eq!(patience, 1.0);
            }
            other => panic!("expected BeamSearch, got {other:?}"),
        }
    }

    #[test]
    fn same_path_reuses_one_load() {
        let loader = Arc::new(FakeLoader::default());
        let cache = fake_cache(&loader);
        let path = Path::new("/models/ggml-base.bin");

        let first = cache.get(path).expect("first load");
        let second = cache.get(path).expect("second get");
        assert_eq!(loader.calls(), 1, "the second get must be a cache hit");
        assert!(
            Arc::ptr_eq(&first, &second),
            "same path must return the SAME context"
        );
    }

    #[test]
    fn different_path_evicts_and_reloads() {
        let loader = Arc::new(FakeLoader::default());
        let cache = fake_cache(&loader);
        let a = cache.get(Path::new("/models/ggml-base.bin")).expect("a");
        let b = cache.get(Path::new("/models/ggml-small.bin")).expect("b");
        assert_eq!(loader.calls(), 2);
        assert!(!Arc::ptr_eq(&a, &b), "a model switch must reload");
    }

    #[test]
    fn failed_load_is_not_cached() {
        let loader = Arc::new(FakeLoader::default());
        loader.fail.store(true, Ordering::SeqCst);
        let cache = fake_cache(&loader);
        let path = Path::new("/models/ggml-base.bin");

        assert!(cache.get(path).is_err(), "failing load must error");

        // The model "appears" — the failure must not have been cached.
        loader.fail.store(false, Ordering::SeqCst);
        cache.get(path).expect("retry after the model appears");
        assert_eq!(loader.calls(), 2, "the failed get re-attempted the load");
    }

    #[test]
    fn evict_if_idle_drops_only_stale_contexts() {
        let loader = Arc::new(FakeLoader::default());
        let (now, clock) = fake_clock();
        let cache = WhisperContextCache::<DummyCtx>::with_clock(
            Arc::new(fake_loader(Arc::clone(&loader))),
            clock,
        );

        // Empty cache: no-op, reports no eviction.
        assert!(!cache.evict_if_idle(Duration::from_secs(60)));

        cache.get(Path::new("/models/ggml-base.bin")).expect("load");
        // Freshly used — kept.
        assert!(!cache.evict_if_idle(Duration::from_secs(60)));
        // Advance past the idle window — evicted, and the next get reloads.
        advance(&now, Duration::from_secs(61));
        assert!(cache.evict_if_idle(Duration::from_secs(60)));
        cache
            .get(Path::new("/models/ggml-base.bin"))
            .expect("reload");
        assert_eq!(loader.calls(), 2, "post-eviction get reloads");

        // Eviction is idempotent (already empty).
        assert!(!cache.evict_if_idle(Duration::from_secs(60)));
    }

    #[test]
    fn idle_timer_refreshes_on_every_get() {
        let loader = Arc::new(FakeLoader::default());
        let (now, clock) = fake_clock();
        let cache = WhisperContextCache::<DummyCtx>::with_clock(
            Arc::new(fake_loader(Arc::clone(&loader))),
            clock,
        );
        let path = Path::new("/models/ggml-base.bin");
        cache.get(path).expect("load");

        // 50s idle then a get — the idle window restarts, so a later check
        // 50s after THAT still keeps the context.
        advance(&now, Duration::from_secs(50));
        cache.get(path).expect("refreshing get");
        advance(&now, Duration::from_secs(50));
        assert!(
            !cache.evict_if_idle(Duration::from_secs(60)),
            "the get must refresh the idle timestamp"
        );
    }

    #[test]
    fn active_holder_prevents_idle_eviction_until_released() {
        let loader = Arc::new(FakeLoader::default());
        let (now, clock) = fake_clock();
        let cache = WhisperContextCache::<DummyCtx>::with_clock(
            Arc::new(fake_loader(Arc::clone(&loader))),
            clock,
        );
        let held = cache.get(Path::new("/models/ggml-base.bin")).expect("load");
        advance(&now, Duration::from_secs(120));
        // While `held` is alive (`strong_count > 1`), idle eviction skips and
        // refreshes `last_used` so an active decode never triggers a duplicate load.
        assert!(!cache.evict_if_idle(Duration::from_secs(60)));
        assert_eq!(held.0, 0);

        drop(held);
        // Freshly refreshed on the previous check -> still kept for another 60 s.
        assert!(!cache.evict_if_idle(Duration::from_secs(60)));
        advance(&now, Duration::from_secs(61));
        assert!(cache.evict_if_idle(Duration::from_secs(60)));
    }

    #[test]
    fn evict_path_drops_cache_entry_while_existing_holder_stays_alive() {
        let loader = Arc::new(FakeLoader::default());
        let cache = fake_cache(&loader);
        let path = Path::new("/models/ggml-base.bin");
        let held = cache.get(path).expect("load");

        assert!(!cache.evict_path(Path::new("/models/other.bin")));
        assert!(cache.evict_path(path));
        assert!(!cache.evict_path(path));
        // Existing holder stays usable even after explicit eviction.
        assert_eq!(held.0, 0);
        // Next get reloads fresh weights.
        let reloaded = cache.get(path).expect("reload");
        assert!(!Arc::ptr_eq(&held, &reloaded));
        assert_eq!(loader.calls(), 2);
    }

    #[test]
    fn poisoned_cache_lock_is_recovered_from_not_fatal() {
        let loader = Arc::new(FakeLoader::default());
        let cache = Arc::new(fake_cache(&loader));
        // Poison the lock via a panic inside the critical section.
        let poisoning = Arc::clone(&cache);
        let handle = std::thread::spawn(move || {
            let _guard = poisoning.inner.lock().unwrap();
            panic!("intentional poison");
        });
        assert!(handle.join().is_err());
        // A poisoned lock must neither hang, panic the caller, nor brick the
        // cache: `get` recovers and still loads.
        cache
            .get(Path::new("/models/ggml-base.bin"))
            .expect("poison is recovered from");
        assert_eq!(loader.calls(), 1);
    }

    /// End-to-end sanity against a REAL model file through the production
    /// loader: two `get` calls return the same context. Gated behind
    /// `FERRISCRIBE_STT_MODEL=<path>` because it needs an actual ggml file
    /// (~148 MB for base); skipped otherwise so
    /// `cargo test --workspace --lib` stays runnable everywhere.
    #[test]
    fn real_model_context_is_reused_across_gets() {
        let Ok(model_path) = std::env::var("FERRISCRIBE_STT_MODEL") else {
            eprintln!("skipping: FERRISCRIBE_STT_MODEL not set");
            return;
        };
        let cache = WhisperContextCache::new(Arc::new(load_whisper_context));
        let first = cache.get(Path::new(&model_path)).expect("first load");
        let second = cache.get(Path::new(&model_path)).expect("second get");
        assert!(
            Arc::ptr_eq(&first, &second),
            "same path must return the cached context"
        );
    }

    #[test]
    fn normalize_whisper_language_handles_bcp47_auto_empty_and_three_letter_codes() {
        assert_eq!(normalize_whisper_language(None), None);
        assert_eq!(normalize_whisper_language(Some("")), None);
        assert_eq!(normalize_whisper_language(Some("   ")), None);
        assert_eq!(normalize_whisper_language(Some("auto")), None);
        assert_eq!(normalize_whisper_language(Some("AUTO")), None);
        assert_eq!(normalize_whisper_language(Some(" auto ")), None);
        assert_eq!(normalize_whisper_language(Some("-US")), None);
        assert_eq!(
            normalize_whisper_language(Some("en")).as_deref(),
            Some("en")
        );
        assert_eq!(
            normalize_whisper_language(Some("EN-US")).as_deref(),
            Some("en")
        );
        assert_eq!(
            normalize_whisper_language(Some(" fr_CA ")).as_deref(),
            Some("fr")
        );
        assert_eq!(
            normalize_whisper_language(Some("yue")).as_deref(),
            Some("yue")
        );
        assert_eq!(
            normalize_whisper_language(Some("yue-HK")).as_deref(),
            Some("yue")
        );
        assert_eq!(
            normalize_whisper_language(Some("haw")).as_deref(),
            Some("haw")
        );
        // ISO-639-2/3 aliases map cleanly to whisper.cpp codes.
        assert_eq!(
            normalize_whisper_language(Some("zho")).as_deref(),
            Some("zh")
        );
        assert_eq!(
            normalize_whisper_language(Some("cmn-CN")).as_deref(),
            Some("zh")
        );
        assert_eq!(
            normalize_whisper_language(Some("eng")).as_deref(),
            Some("en")
        );
        assert_eq!(
            normalize_whisper_language(Some("ell")).as_deref(),
            Some("el")
        );
        // Unsupported / invalid tags fall back to None (auto-detect) instead of
        // crashing whisper.cpp (`whisper_lang_id == -1`).
        assert_eq!(normalize_whisper_language(Some("xyz")), None);
        assert_eq!(normalize_whisper_language(Some("invalid")), None);
        assert_eq!(normalize_whisper_language(Some("tlh")), None);
    }

    fn raw_tok(text: &str, start: f64, end: f64) -> RawWhisperToken {
        RawWhisperToken {
            text: text.to_owned(),
            start,
            end,
            is_special: false,
        }
    }

    fn special_tok(text: &str, start: f64, end: f64) -> RawWhisperToken {
        RawWhisperToken {
            text: text.to_owned(),
            start,
            end,
            is_special: true,
        }
    }

    #[test]
    fn stitch_tokens_merges_bpe_subwords_and_preserves_span() {
        let tokens = vec![
            raw_tok(" Patient", 0.10, 0.40),
            raw_tok(" has", 0.40, 0.55),
            raw_tok(" hyper", 0.60, 0.85),
            raw_tok("tensive", 0.85, 1.25),
            raw_tok(" cardio", 1.30, 1.55),
            raw_tok("my", 1.55, 1.70),
            raw_tok("opathy", 1.70, 2.05),
        ];
        let words = stitch_tokens_to_words(&tokens);
        assert_eq!(
            words,
            vec![
                TimedWord {
                    text: "Patient".into(),
                    start: 0.10,
                    end: 0.40,
                },
                TimedWord {
                    text: "has".into(),
                    start: 0.40,
                    end: 0.55,
                },
                TimedWord {
                    text: "hypertensive".into(),
                    start: 0.60,
                    end: 1.25,
                },
                TimedWord {
                    text: "cardiomyopathy".into(),
                    start: 1.30,
                    end: 2.05,
                },
            ]
        );
    }

    #[test]
    fn stitch_tokens_attaches_punctuation_contractions_and_hyphens() {
        let tokens = vec![
            raw_tok(" I", 0.00, 0.10),
            raw_tok("'m", 0.10, 0.25),
            raw_tok(" don", 0.30, 0.45),
            raw_tok("'t", 0.45, 0.60),
            raw_tok(",", 0.60, 0.65),
            raw_tok(" follow", 0.70, 1.00),
            raw_tok("-", 1.00, 1.05),
            raw_tok("up", 1.05, 1.25),
            raw_tok(" ?", 1.25, 1.30),
        ];
        let words = stitch_tokens_to_words(&tokens);
        assert_eq!(
            words,
            vec![
                TimedWord {
                    text: "I'm".into(),
                    start: 0.00,
                    end: 0.25,
                },
                TimedWord {
                    text: "don't,".into(),
                    start: 0.30,
                    end: 0.65,
                },
                TimedWord {
                    text: "follow-up?".into(),
                    start: 0.70,
                    end: 1.30,
                },
            ]
        );
    }

    #[test]
    fn stitch_tokens_filters_special_tokens_and_breaks_adjacent_words() {
        let tokens = vec![
            special_tok("[_BEG_]", 0.00, 0.00),
            raw_tok("<|startoftranscript|>", 0.00, 0.00),
            raw_tok("<|en|>", 0.00, 0.00),
            raw_tok(" Hello", 0.10, 0.40),
            special_tok("[_TT_40]", 0.40, 0.40),
            raw_tok("[MUSIC]", 0.40, 0.90),
            // No leading space after [MUSIC]: special token must prevent fusing "Hello" + "world".
            raw_tok("world", 0.95, 1.30),
            raw_tok(".", 1.30, 1.35),
            raw_tok("[BLANK_AUDIO]", 1.35, 1.50),
            raw_tok("<|endoftext|>", 1.50, 1.50),
        ];
        let words = stitch_tokens_to_words(&tokens);
        assert_eq!(
            words,
            vec![
                TimedWord {
                    text: "Hello".into(),
                    start: 0.10,
                    end: 0.40,
                },
                TimedWord {
                    text: "world.".into(),
                    start: 0.95,
                    end: 1.35,
                },
            ]
        );
    }

    #[test]
    fn stitch_tokens_preserves_cjk_boundaries_and_handles_whitespace_and_nan() {
        let tokens = vec![
            raw_tok("   ", 0.0, 0.1),
            raw_tok("你", 0.10, 0.30),
            raw_tok("好", 0.30, 0.50),
            raw_tok("，", 0.50, 0.55),
            raw_tok("世", 0.60, 0.80),
            raw_tok("界", 0.80, 1.00),
            raw_tok("。", 1.00, 1.05),
            raw_tok(" ok", f64::NAN, f64::INFINITY),
        ];
        let words = stitch_tokens_to_words(&tokens);
        assert_eq!(
            words,
            vec![
                TimedWord {
                    text: "你".into(),
                    start: 0.10,
                    end: 0.30,
                },
                TimedWord {
                    text: "好，".into(),
                    start: 0.30,
                    end: 0.55,
                },
                TimedWord {
                    text: "世".into(),
                    start: 0.60,
                    end: 0.80,
                },
                TimedWord {
                    text: "界。".into(),
                    start: 0.80,
                    end: 1.05,
                },
                TimedWord {
                    text: "ok".into(),
                    start: 0.0,
                    end: 0.0,
                },
            ]
        );
    }

    #[test]
    fn stitch_tokens_splits_rare_multiword_token_and_converts_to_segment() {
        let tokens = vec![raw_tok(" good morning", 1.00, 2.20)];
        let words = stitch_tokens_to_words(&tokens);
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "good");
        assert_eq!(words[1].text, "morning");
        assert!((words[0].start - 1.00).abs() < 1e-6);
        assert!(words[0].end > words[0].start && words[0].end < words[1].end);
        assert!((words[1].end - 2.20).abs() < 1e-6);

        let seg: WhisperSegment = words[0].clone().into();
        assert_eq!(seg.text, "good");
        assert_eq!(seg.start, words[0].start);
        assert_eq!(seg.end, words[0].end);
    }

    #[test]
    fn validate_segment_count_rejects_negative_values() {
        assert_eq!(validate_segment_count(0).unwrap(), 0);
        assert_eq!(validate_segment_count(42).unwrap(), 42);
        let err = validate_segment_count(-1).expect_err("-1 must return Err");
        assert!(err.to_string().contains("negative segment count"));
        assert!(validate_segment_count(std::ffi::c_int::MIN).is_err());
    }

    fn byte_tok(bytes: &[u8], start: f64, end: f64) -> RawWhisperByteToken {
        RawWhisperByteToken {
            bytes: bytes.to_vec(),
            start,
            end,
            is_special: false,
        }
    }

    #[test]
    fn decode_raw_byte_tokens_reassembles_split_multibyte_utf8_and_preserves_word_alignment() {
        // Split "café" (é = C3 A9), smart apostrophe "don’t" (’ = E2 80 99),
        // and 3-byte CJK "你好" (你 = E4 BD A0, 好 = E5 A5 BD) across BPE tokens.
        let byte_tokens = vec![
            byte_tok(b" caf\xC3", 0.10, 0.30),
            byte_tok(b"\xA9", 0.30, 0.45),
            byte_tok(b" don\xE2\x80", 0.50, 0.70),
            byte_tok(b"\x99t", 0.70, 0.90),
            byte_tok(&[0xE4], 1.00, 1.10),
            byte_tok(&[0xBD], 1.10, 1.20),
            byte_tok(&[0xA0], 1.20, 1.35),
            byte_tok(&[0xE5, 0xA5], 1.40, 1.55),
            byte_tok(&[0xBD], 1.55, 1.70),
        ];

        let decoded = decode_raw_byte_tokens(&byte_tokens);
        let words = stitch_tokens_to_words(&decoded);
        assert_eq!(
            words,
            vec![
                TimedWord {
                    text: "café".into(),
                    start: 0.10,
                    end: 0.45,
                },
                TimedWord {
                    text: "don\u{2019}t".into(),
                    start: 0.50,
                    end: 0.90,
                },
                TimedWord {
                    text: "你".into(),
                    start: 1.00,
                    end: 1.35,
                },
                TimedWord {
                    text: "好".into(),
                    start: 1.40,
                    end: 1.70,
                },
            ]
        );
        assert!(
            words.iter().all(|w| !w.text.contains('\u{FFFD}')),
            "reassembled tokens must contain zero U+FFFD replacement chars"
        );

        // Verify alignment with clean segment text reaches 100% coverage.
        let full_text = "café don\u{2019}t 你好";
        let word_segs: Vec<WhisperSegment> = words.into_iter().map(Into::into).collect();
        let aligned = crate::merge::word_spans_graceful(full_text, &word_segs);
        assert!(
            crate::is_word_alignment_usable(
                full_text,
                &aligned,
                crate::merge::DEFAULT_MIN_ALIGNMENT_COVERAGE
            ),
            "multilingual split BPE tokens must align cleanly for word-level diarization"
        );
    }

    #[test]
    fn decode_raw_byte_tokens_handles_invalid_bytes_and_special_token_interruptions() {
        let byte_tokens = vec![
            // Invalid stray 0xFF followed by split valid "é".
            byte_tok(b"\xFF\xC3", 0.0, 0.2),
            byte_tok(b"\xA9", 0.2, 0.4),
            // Incomplete sequence interrupted by a special token flushes lossily.
            byte_tok(b" x\xE4", 0.5, 0.6),
            RawWhisperByteToken {
                bytes: b"[_TT_60]".to_vec(),
                start: 0.6,
                end: 0.6,
                is_special: true,
            },
            byte_tok(b" ok", 0.7, 0.9),
        ];

        let decoded = decode_raw_byte_tokens(&byte_tokens);
        assert_eq!(decoded[0].text, "\u{FFFD}");
        assert_eq!(decoded[1].text, "é");
        assert!((decoded[1].start - 0.0).abs() < 1e-6);
        assert!((decoded[1].end - 0.4).abs() < 1e-6);
        assert_eq!(decoded[2].text, " x\u{FFFD}");
        assert!(decoded[3].is_special);
        assert_eq!(decoded[4].text, " ok");
    }

    #[test]
    fn whisper_thread_count_language_resolution_and_abort_callback() {
        // macOS caps CPU helper threads at 4; non-macOS scales up to 8.
        assert_eq!(whisper_thread_count(0, true), 1);
        assert_eq!(whisper_thread_count(2, true), 2);
        assert_eq!(whisper_thread_count(12, true), 4);
        assert_eq!(whisper_thread_count(1, false), 1);
        assert_eq!(whisper_thread_count(6, false), 6);
        assert_eq!(whisper_thread_count(16, false), 8);

        // Explicit normalized request wins; auto-detect uses Whisper's state lang.
        assert_eq!(
            resolve_whisper_language(Some("fr"), Some("en")).as_deref(),
            Some("fr")
        );
        assert_eq!(
            resolve_whisper_language(None, Some("es")).as_deref(),
            Some("es")
        );
        assert_eq!(resolve_whisper_language(None, None), None);
        assert_eq!(resolve_whisper_language(None, Some("  ")), None);

        // C abort callback observes CancellationToken state and tolerates null.
        let token = CancellationToken::new();
        let ptr = &token as *const CancellationToken as *mut std::ffi::c_void;
        unsafe {
            assert!(!cancel_token_abort_callback(std::ptr::null_mut()));
            assert!(!cancel_token_abort_callback(ptr));
            token.cancel();
            assert!(cancel_token_abort_callback(ptr));
        }
    }
}
