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
    /// Safe against in-flight users: a transcription that raced this call
    /// holds its own `Arc`, so the weights are freed only after the last
    /// decode using them finishes.
    pub fn evict_if_idle(&self, max_idle: Duration) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Idleness is measured through the injected clock so both timestamps
        // come from the same source (the production clock IS Instant::now,
        // making this equivalent to last_used.elapsed()).
        match guard.as_ref() {
            Some(cached) if (self.clock)().duration_since(cached.last_used) < max_idle => false,
            _ => guard.take().is_some(),
        }
    }
}

/// Normalize a caller-supplied language hint for Whisper (local whisper-rs and
/// remote OpenAI-compatible whisper.cpp servers).
///
/// - Trims surrounding whitespace; empty strings and `"auto"` map to `None`
///   (Whisper auto-detect).
/// - Splits BCP-47 / POSIX tags on `'-'` or `'_'` and keeps the primary
///   language subtag, lowercased (e.g. `"EN-US"` → `"en"`, `"fr_CA"` → `"fr"`).
/// - Preserves 3-letter ISO-639-2/3 codes supported by Whisper such as `"yue"`
///   (Cantonese) and `"haw"` (Hawaiian) instead of truncating to 2 chars.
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
    Some(primary)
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
        let ctx = self.cache.get(&self.model_path)?;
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

        let lang_code = normalize_whisper_language(language);
        params.set_language(lang_code.as_deref());
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params.set_translate(false);
        params.set_no_timestamps(false);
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

        info!(
            samples = audio_16k_mono.len(),
            duration_s = audio_16k_mono.len() as f64 / 16_000.0,
            "Running local Whisper inference"
        );

        state
            .full(params, audio_16k_mono)
            .map_err(|e| AppError::stt_provider(format!("Whisper inference failed: {e}")))?;

        let num_segments = state.full_n_segments();
        let mut segments = Vec::with_capacity(num_segments as usize);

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
            }
        }

        info!(segments = segments.len(), "Whisper transcription complete");
        Ok(segments)
    }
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
    fn evicted_context_stays_alive_for_its_holder() {
        let loader = Arc::new(FakeLoader::default());
        let (now, clock) = fake_clock();
        let cache = WhisperContextCache::<DummyCtx>::with_clock(
            Arc::new(fake_loader(Arc::clone(&loader))),
            clock,
        );
        let held = cache.get(Path::new("/models/ggml-base.bin")).expect("load");
        advance(&now, Duration::from_secs(120));
        assert!(cache.evict_if_idle(Duration::from_secs(60)));
        // The Arc holder keeps the (dummy) context usable — eviction only
        // drops the CACHE's reference.
        assert_eq!(held.0, 0);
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
    }
}
