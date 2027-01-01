//! Tauri commands for the Translate tab — live bidirectional conversation
//! translation between a clinician and a patient.
//!
//! The flow per utterance: tap-to-talk capture (`translation_capture_start` /
//! `translation_capture_stop` / `translation_capture_cancel`) writes a
//! throwaway private (`0600`) WAV under a private (`0700`) directory in the
//! app data dir (never `/tmp`, never the recordings DB — translation utterances
//! are ephemeral), which is then transcribed by the active STT provider with
//! the speaker's language as the hint and translated to the other party's
//! language by the active local AI provider via
//! `medical_translation::AiTranslationProvider`. A typed-text fallback
//! (`translation_text_utterance`) skips the audio leg.
//!
//! Translation capture shares `AppState::recording_active` with medical
//! recordings so the two can never run concurrently — cpal capture is
//! single-slot app-wide. `recording_active` stays held until the audio stream
//! has stopped AND the throwaway WAV has been shredded.
//!
//! PHI discipline: transcripts and translations never appear in logs or
//! events — only lengths, language codes, and speaker labels.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tauri::Emitter;
use tokio_util::sync::CancellationToken;
use tracing::{info, instrument, warn};
use uuid::Uuid;

use medical_audio::capture::{CaptureConfig, CaptureHealthSnapshot};
use medical_audio::device::get_input_device;
use medical_core::error::{AppError, AppResult};
use medical_core::traits::translation::Language;
use medical_core::traits::{AiProvider, TranslationProvider, TtsProvider};
use medical_core::types::settings::{LocalSttEngine, SttMode};
use medical_core::types::stt::{AudioData, SttConfig};
use medical_core::types::tts::TtsConfig;
use medical_translation::ai_translator::AiTranslationProvider;
use medical_translation::session::{
    Speaker, TranslationEntry, TranslationMode, TranslationSession,
};

use medical_processing::transcript_post::is_cohere_transcript;

use crate::commands::load_app_config;
use crate::commands::providers::{COHERE_LANGUAGE_ERROR, capture_dispatch, language_guard};
use crate::commands::transcription::helpers::{
    filter_cross_segment_repetitions, filter_segment_repetitions, is_repeated_phrase_hallucination,
    load_wav_to_audio_data,
};
use crate::state::{
    AppState, SendCaptureHandle, StoppedTranslationCapture, TranslationCapture,
    TranslationCaptureSlot, TranslationState,
};

/// Maximum characters accepted for a single translation utterance (typed or
/// transcribed). Sized to fit comfortably within `MAX_TRANSLATION_TOKENS`
/// (1,024 tokens) so clinical translations are never silently truncated.
pub const MAX_TRANSLATION_INPUT_CHARS: usize = 6_000;

/// Maximum characters accepted by `translation_speak`.
pub const MAX_TRANSLATION_SPEAK_CHARS: usize = 6_000;

/// Maximum entries retained in an in-memory translation session. Oldest
/// entries are evicted once reached so long clinic sessions never grow RAM
/// without bound.
pub const MAX_SESSION_HISTORY_ENTRIES: usize = 500;

/// Snapshot returned by [`translation_get_session`]: the active session
/// flattened with additive capture-lifecycle fields so the frontend can
/// recover a live capture or a retained retry utterance after a webview reload.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TranslationSessionSnapshot {
    #[serde(flatten)]
    pub session: TranslationSession,
    #[serde(default)]
    pub capture_active: bool,
    #[serde(default)]
    pub capture_speaker: Option<Speaker>,
    #[serde(default)]
    pub capture_started_at_ms: Option<i64>,
    #[serde(default)]
    pub pending_retry: bool,
    #[serde(default)]
    pub pending_retry_speaker: Option<Speaker>,
}

/// RAII guard for [`TranslationState::in_flight`]. Decrements on EVERY exit
/// path — including errors, early returns, panics, and future cancellation —
/// so session clear/restart can never be wedged permanently.
struct InFlightGuard(Arc<AtomicUsize>);

impl InFlightGuard {
    fn acquire(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Normalize and validate a BCP-47 language code against
/// [`medical_translation::supported_languages`].
///
/// Rejects empty strings, whitespace/control/injection characters, malformed
/// subtags, and unsupported languages. Returns the canonical lowercase base
/// language code (e.g. `"EN"` or `"en-US"` -> `"en"`).
pub(crate) fn normalize_supported_language(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput(
            "Both patient and provider languages must be set".to_string(),
        ));
    }
    if trimmed.len() > 35
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(AppError::InvalidInput(
            "Unsupported or invalid language code".to_string(),
        ));
    }
    let mut parts = trimmed.split(['-', '_']);
    let base = parts.next().unwrap_or("").to_ascii_lowercase();
    if base.is_empty() || !base.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(AppError::InvalidInput(
            "Unsupported or invalid language code".to_string(),
        ));
    }
    if !parts.all(|sub| !sub.is_empty() && sub.len() <= 8) {
        return Err(AppError::InvalidInput(
            "Unsupported or invalid language code".to_string(),
        ));
    }
    let supported = medical_translation::supported_languages();
    if !supported.iter().any(|lang| lang.code == base) {
        return Err(AppError::InvalidInput(format!(
            "Language '{base}' is not supported for translation"
        )));
    }
    Ok(base)
}

/// Validate utterance text (non-empty and within `max_chars`).
fn validate_utterance_text<'a>(
    raw: &'a str,
    max_chars: usize,
    empty_msg: &str,
) -> AppResult<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput(empty_msg.to_string()));
    }
    let char_count = trimmed.chars().count();
    if char_count > max_chars {
        return Err(AppError::InvalidInput(format!(
            "Text is too long ({char_count} characters; maximum is {max_chars}). \
             Split it into shorter parts and try again."
        )));
    }
    Ok(trimmed)
}

// ─────────────────────────────────────────────────────────────────────────────
// Languages / session lifecycle
// ─────────────────────────────────────────────────────────────────────────────

/// Languages supported for translation. Static list from the
/// `medical-translation` crate — no provider needed.
#[tauri::command]
pub fn translation_supported_languages() -> AppResult<Vec<Language>> {
    Ok(medical_translation::supported_languages())
}

/// Start (or restart) a translation conversation session.
///
/// `provider_lang` is what the clinician speaks (the session's source
/// language); `patient_lang` is what the patient speaks (target).
#[tauri::command]
#[instrument(skip(state), name = "translation::start_session")]
pub async fn translation_start_session(
    state: tauri::State<'_, AppState>,
    patient_lang: String,
    provider_lang: String,
) -> AppResult<TranslationSession> {
    translation_start_session_inner(&state, &patient_lang, &provider_lang).await
}

/// Testable core of [`translation_start_session`].
pub async fn translation_start_session_inner(
    state: &AppState,
    patient_lang: &str,
    provider_lang: &str,
) -> AppResult<TranslationSession> {
    let patient_lang = normalize_supported_language(patient_lang)?;
    let provider_lang = normalize_supported_language(provider_lang)?;
    if patient_lang == provider_lang {
        return Err(AppError::InvalidInput(
            "Patient and provider languages must differ".to_string(),
        ));
    }

    let session =
        TranslationSession::new(provider_lang, patient_lang, TranslationMode::Bidirectional);
    let pending_wav_to_shred = {
        let mut translation = state.translation.lock().await;
        match &translation.capture {
            TranslationCaptureSlot::Idle => {}
            TranslationCaptureSlot::StoppedPendingRetry(_) => {}
            TranslationCaptureSlot::Starting { .. }
            | TranslationCaptureSlot::Active(_)
            | TranslationCaptureSlot::Processing { .. } => {
                return Err(AppError::translation(
                    "An utterance capture is in progress — stop it before restarting the session"
                        .to_string(),
                ));
            }
        }
        if translation.in_flight_count() > 0 {
            return Err(AppError::translation(
                "An utterance is still being translated — wait for it before changing languages"
                    .to_string(),
            ));
        }
        let pending_wav =
            match std::mem::replace(&mut translation.capture, TranslationCaptureSlot::Idle) {
                TranslationCaptureSlot::StoppedPendingRetry(stopped) => Some(stopped.wav_path),
                _ => None,
            };
        info!(
            provider_lang = %session.source_lang,
            patient_lang = %session.target_lang,
            "Translation session started"
        );
        translation.session = Some(session.clone());
        pending_wav
    };
    if let Some(wav_path) = pending_wav_to_shred {
        shred_stopped_wav_and_clear_marker(state, wav_path).await;
    }
    Ok(session)
}

/// Fetch the active session (history + live capture status) for UI rehydration.
/// `None` when no session has been started.
#[tauri::command]
pub async fn translation_get_session(
    state: tauri::State<'_, AppState>,
) -> AppResult<Option<TranslationSessionSnapshot>> {
    translation_get_session_inner(&state).await
}

/// Testable core of [`translation_get_session`].
pub async fn translation_get_session_inner(
    state: &AppState,
) -> AppResult<Option<TranslationSessionSnapshot>> {
    let translation = state.translation.lock().await;
    let Some(session) = translation.session.clone() else {
        return Ok(None);
    };
    let snap = translation.capture.ui_snapshot();
    Ok(Some(TranslationSessionSnapshot {
        session,
        capture_active: snap.capture_active,
        capture_speaker: snap.capture_speaker,
        capture_started_at_ms: snap.capture_started_at_ms,
        pending_retry: snap.pending_retry,
        pending_retry_speaker: snap.pending_retry_speaker,
    }))
}

/// Clear the session history (rejects while a capture or a translation is
/// mid-flight). Cleanly shreds any retained pending-retry WAV and stops any
/// active read-aloud TTS playback.
#[tauri::command]
#[instrument(skip(state), name = "translation::clear_session")]
pub async fn translation_clear_session(state: tauri::State<'_, AppState>) -> AppResult<()> {
    translation_clear_session_inner(&state).await
}

/// Testable core of [`translation_clear_session`].
pub async fn translation_clear_session_inner(state: &AppState) -> AppResult<()> {
    let pending_wav_to_shred = {
        let mut translation = state.translation.lock().await;
        match &translation.capture {
            TranslationCaptureSlot::Idle | TranslationCaptureSlot::StoppedPendingRetry(_) => {}
            TranslationCaptureSlot::Starting { .. }
            | TranslationCaptureSlot::Active(_)
            | TranslationCaptureSlot::Processing { .. } => {
                return Err(AppError::translation(
                    "An utterance capture is in progress — stop it before clearing the session"
                        .to_string(),
                ));
            }
        }
        if translation.in_flight_count() > 0 {
            return Err(AppError::translation(
                "An utterance is still being translated — wait for it before clearing the session"
                    .to_string(),
            ));
        }
        let pending_wav =
            match std::mem::replace(&mut translation.capture, TranslationCaptureSlot::Idle) {
                TranslationCaptureSlot::StoppedPendingRetry(stopped) => Some(stopped.wav_path),
                _ => None,
            };
        translation.session = None;
        pending_wav
    };
    if let Some(wav_path) = pending_wav_to_shred {
        shred_stopped_wav_and_clear_marker(state, wav_path).await;
    }
    stop_tts_if_initialized(state).await;
    info!("Translation session cleared");
    Ok(())
}

/// Export the session as a plain-text transcript (`session.export_text`).
#[tauri::command]
pub async fn translation_export_session(state: tauri::State<'_, AppState>) -> AppResult<String> {
    let translation = state.translation.lock().await;
    translation
        .session
        .as_ref()
        .map(|s| s.export_text())
        .ok_or_else(|| AppError::translation("No translation session is active".to_string()))
}

// ─────────────────────────────────────────────────────────────────────────────
// Translate + record (shared by the audio and typed-input paths)
// ─────────────────────────────────────────────────────────────────────────────

/// Capture the active AI provider as a frozen `AiDispatch`, releasing the
/// registry lock before any `.await`.
async fn active_ai_dispatch(state: &AppState) -> AppResult<crate::commands::providers::AiDispatch> {
    crate::commands::providers::capture_active_ai_dispatch(state)
        .await
        .map_err(|_| {
            AppError::ai_provider(
                "No active AI provider configured. Configure one in Settings → Models.".to_string(),
            )
        })
}

/// The model translation requests are sent to: the per-feature
/// `translation_model` override when set (non-empty), else the global
/// `ai_model` — see [`crate::commands::feature_model_or_global`].
fn translation_model_from_config(config: &medical_core::types::settings::AppConfig) -> String {
    crate::commands::feature_model_or_global(config.translation_model.as_deref(), &config.ai_model)
}

/// Content of the keep-alive ping fired while the user is still speaking.
/// A FIXED LITERAL — never patient or clinician content (PHI discipline).
const KEEPALIVE_PROMPT: &str = "ping";

/// One-token completion sent during `translation_capture_start` so the
/// local server (Ollama et al.) pages the translation model into memory
/// while the user is still talking. The result is discarded; failures are
/// the caller's to log and ignore.
///
/// Thinking is opted out ([`REASONING_EFFORT_DISABLE`]) so reasoning models
/// don't burn a CoT preamble on the ping itself.
async fn llm_keepalive_ping(provider: Arc<dyn AiProvider>, model: String) -> AppResult<()> {
    let request = medical_core::types::CompletionRequest {
        model,
        messages: vec![medical_core::types::Message {
            role: medical_core::types::Role::User,
            content: medical_core::types::MessageContent::Text(KEEPALIVE_PROMPT.to_string()),
            tool_calls: vec![],
        }],
        temperature: Some(0.0),
        max_tokens: Some(1),
        system_prompt: None,
        reasoning_effort: Some(medical_core::types::REASONING_EFFORT_DISABLE.to_string()),
        timeout: Some(Duration::from_secs(15)),
    };
    provider.complete(request).await.map(|_| ())
}

/// How recently the same `(provider, model)` must have been used (ping or
/// real translation) for `capture_start` to SKIP the keep-alive ping. Sized
/// under Ollama's default 5-min model keep-alive, so a skipped ping means
/// the model is genuinely still resident.
const PING_DEBOUNCE: Duration = Duration::from_secs(3 * 60);

/// Whether a capture-time keep-alive ping is worth firing given the last
/// successful LLM activity `(provider_name, model, instant)` and the target
/// `(provider_name, model)`. Pure so the debounce window is unit-testable.
fn should_ping_llm(
    last_activity: Option<&(String, String, Instant)>,
    provider_name: &str,
    model: &str,
    now: Instant,
) -> bool {
    if model.trim().is_empty() {
        return false;
    }
    match last_activity {
        None => true,
        Some((prev_provider, prev_model, at)) => {
            prev_provider != provider_name
                || prev_model != model
                || now.duration_since(*at) >= PING_DEBOUNCE
        }
    }
}

struct AiPrewarmTarget {
    provider: Arc<dyn AiProvider>,
    provider_name: String,
    model: String,
    translation_state: Arc<tokio::sync::Mutex<TranslationState>>,
}

/// Fire-and-forget prewarm while the user speaks: load the whisper model
/// into the provider's context cache and page the translation model into
/// the AI server. Both run concurrently and independently — missing AI never
/// blocks STT prewarm, missing STT never blocks AI keep-alive, and
/// `last_llm_activity` is stamped ONLY after a ping actually succeeds.
fn spawn_translation_prewarm(
    stt: Option<Arc<dyn medical_core::traits::SttProvider + Send + Sync>>,
    ai_ping: Option<AiPrewarmTarget>,
) {
    if stt.is_none() && ai_ping.is_none() {
        return;
    }
    tokio::spawn(async move {
        let stt_fut = async {
            if let Some(stt) = stt
                && let Err(e) = stt.prewarm().await
            {
                tracing::debug!(error = %e, "Translation STT prewarm failed (advisory)");
            }
        };
        let ping_fut = async {
            if let Some(target) = ai_ping {
                match llm_keepalive_ping(target.provider, target.model.clone()).await {
                    Ok(()) => {
                        target.translation_state.lock().await.last_llm_activity =
                            Some((target.provider_name, target.model, Instant::now()));
                    }
                    Err(e) => {
                        tracing::debug!(error = %e, "Translation LLM keep-alive failed (advisory)");
                    }
                }
            }
        };
        tokio::join!(stt_fut, ping_fut);
    });
}

/// Push an entry onto `session.history`, capping total history at
/// [`MAX_SESSION_HISTORY_ENTRIES`] (evicting oldest entries first).
fn push_bounded_history(session: &mut TranslationSession, entry: TranslationEntry) {
    if session.history.len() >= MAX_SESSION_HISTORY_ENTRIES {
        let overflow = session.history.len() + 1 - MAX_SESSION_HISTORY_ENTRIES;
        session.history.drain(0..overflow);
    }
    session.history.push(entry);
}

/// Translate `original` in the direction implied by `speaker` and append the
/// entry to the session. Testable core for the typed-input path.
///
/// Holds an [`InFlightGuard`] for the duration of the LLM call so
/// clear/restart reject instead of racing the push (and panics/cancellations
/// always release the counter).
#[cfg(test)]
async fn translate_and_record(
    state: &AppState,
    speaker: Speaker,
    original: &str,
) -> AppResult<TranslationEntry> {
    translate_and_record_with_app(state, None, speaker, original).await
}

async fn translate_and_record_with_app(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    speaker: Speaker,
    original: &str,
) -> AppResult<TranslationEntry> {
    let original = validate_utterance_text(
        original,
        MAX_TRANSLATION_INPUT_CHARS,
        "Nothing to translate — the text is empty",
    )?;
    let timestamp = Utc::now();

    let (source, target, _in_flight) = {
        let translation = state.translation.lock().await;
        let session = translation
            .session
            .as_ref()
            .ok_or_else(|| AppError::translation("No translation session is active".to_string()))?;
        let pair = match speaker {
            Speaker::Provider => (session.source_lang.clone(), session.target_lang.clone()),
            Speaker::Patient => (session.target_lang.clone(), session.source_lang.clone()),
        };
        let guard = InFlightGuard::acquire(&translation.in_flight);
        (pair.0, pair.1, guard)
    };

    translate_and_record_with_guard(
        state, app, speaker, original, source, target, timestamp, _in_flight,
    )
    .await
}

/// Core translation + history-push step used when the caller already holds an
/// [`InFlightGuard`] and snapshotted `(source, target)` (e.g.
/// `translation_capture_stop`, which spans drop → WAV → STT → LLM under one
/// uninterrupted guard so clear/restart cannot race STT).
#[allow(clippy::too_many_arguments)]
async fn translate_and_record_with_guard(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    speaker: Speaker,
    original: &str,
    source: String,
    target: String,
    timestamp: DateTime<Utc>,
    _in_flight: InFlightGuard,
) -> AppResult<TranslationEntry> {
    let original = validate_utterance_text(
        original,
        MAX_TRANSLATION_INPUT_CHARS,
        "Nothing to translate — the text is empty",
    )?;

    let validated = validate_translation_ai_ready(state).await?;
    translate_and_record_with_validated(
        state,
        app,
        speaker,
        original,
        source,
        target,
        timestamp,
        validated,
        &_in_flight,
    )
    .await
}

/// Core translation + history-push step using an already-validated AI dispatch
/// and non-empty model. Borrows `&_in_flight` so callers (such as
/// `translation_capture_stop_inner`) keep `in_flight > 0` across post-call
/// WAV shred or retry restoration.
#[allow(clippy::too_many_arguments)]
async fn translate_and_record_with_validated(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    speaker: Speaker,
    original: &str,
    source: String,
    target: String,
    timestamp: DateTime<Utc>,
    validated: ValidatedTranslationAi,
    _in_flight: &InFlightGuard,
) -> AppResult<TranslationEntry> {
    let original = validate_utterance_text(
        original,
        MAX_TRANSLATION_INPUT_CHARS,
        "Nothing to translate — the text is empty",
    )?;

    let translated =
        translate_utterance_with_validated(state, app, original, &source, &target, validated)
            .await?;

    let entry = {
        let mut translation = state.translation.lock().await;
        let entry = TranslationEntry {
            original: original.to_string(),
            translated,
            source_lang: source,
            target_lang: target,
            timestamp,
            speaker,
        };
        // clear/restart were rejected while in_flight > 0, so the session
        // cannot have vanished or been replaced here.
        let session = translation
            .session
            .as_mut()
            .ok_or_else(|| AppError::translation("No translation session is active".to_string()))?;
        push_bounded_history(session, entry.clone());
        entry
    };

    info!(
        speaker = ?entry.speaker,
        source_lang = %entry.source_lang,
        target_lang = %entry.target_lang,
        original_len = entry.original.len(),
        translated_len = entry.translated.len(),
        "Utterance translated"
    );
    Ok(entry)
}

/// Validated AI translation provider + model resolved before consuming or
/// shredding an utterance WAV.
struct ValidatedTranslationAi {
    dispatch: crate::commands::providers::AiDispatch,
    provider_name: String,
    model: String,
}

/// Verify that an active AI provider is configured, a non-empty translation/AI
/// model is configured, and the AI translation endpoint passes preflight
/// reachability. Called BEFORE shredding any captured utterance WAV so
/// misconfigured models or offline translation servers never silently destroy
/// patient speech.
async fn validate_translation_ai_ready(state: &AppState) -> AppResult<ValidatedTranslationAi> {
    let dispatch = active_ai_dispatch(state).await?;
    let provider_name = dispatch.provider.name().to_string();
    // The provider stack resolves no default of its own — an empty model
    // goes on the wire verbatim and Ollama rejects it. Validate before running
    // STT or deleting audio so the clinician gets an actionable error and the
    // utterance WAV is preserved.
    let config = load_app_config(&state.db, "translation").await?;
    let model = translation_model_from_config(&config);
    if model.trim().is_empty() {
        return Err(AppError::ai_provider(
            "No AI model configured for translation. Select a model in Settings → Models."
                .to_string(),
        ));
    }
    crate::commands::providers::preflight_ai_dispatch(
        state,
        medical_core::preflight::CommandKind::Chat,
        &config,
        &dispatch,
    )
    .await?;
    Ok(ValidatedTranslationAi {
        dispatch,
        provider_name,
        model,
    })
}

/// The lock-free middle of translation using a pre-validated provider and model.
async fn translate_utterance_with_validated(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    original: &str,
    source: &str,
    target: &str,
    validated: ValidatedTranslationAi,
) -> AppResult<String> {
    let ValidatedTranslationAi {
        dispatch,
        provider_name,
        model,
    } = validated;
    let translator = AiTranslationProvider::with_model(dispatch.provider, model.clone());
    let app_for_wait = app.cloned();
    let provider_for_wait = provider_name.clone();
    let observer = Arc::new(move |_ev: medical_ai_providers::http_client::WaitEvent| {
        crate::commands::generation::stream::emit_ai_server_busy(
            app_for_wait.as_ref(),
            &provider_for_wait,
            "busy_retry",
        );
    });
    let translated = medical_ai_providers::http_client::with_wait_observer(
        observer,
        translator.translate(original, Some(source), target),
    )
    .await?
    .trim()
    .to_string();
    if translated.is_empty() {
        return Err(AppError::translation(
            "The AI provider returned an empty translation".to_string(),
        ));
    }
    // A real translation leaves the model resident — record `(provider, model)`
    // so the next capture's keep-alive ping is debounced for this exact target.
    state.translation.lock().await.last_llm_activity = Some((provider_name, model, Instant::now()));
    Ok(translated)
}

/// Typed-input fallback: translate text the user typed (or pasted) as the
/// given speaker, bypassing audio capture entirely.
#[tauri::command]
#[instrument(
    skip_all,
    name = "translation::text_utterance",
    fields(speaker = ?speaker, text_len = text.len())
)]
pub async fn translation_text_utterance(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    speaker: Speaker,
    text: String,
) -> AppResult<TranslationEntry> {
    translate_and_record_with_app(&state, Some(&app), speaker, &text).await
}

// ─────────────────────────────────────────────────────────────────────────────
// Tap-to-talk capture
// ─────────────────────────────────────────────────────────────────────────────

/// Discard a throwaway utterance WAV. The captures are plaintext PHI by
/// construction (never encrypted at rest), so they are shredded before the
/// unlink — a plain `remove_file` leaves the audio recoverable on disk.
/// `NotFound` is fine (nothing was captured / already cleaned).
///
/// MUST only be called from a blocking thread (`spawn_blocking`), never on a
/// Tokio async worker.
fn shred_utterance_wav(path: &Path) {
    if let Err(e) = medical_security::file_crypto::shred_and_unlink(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(error_kind = ?e.kind(), "translation capture: utterance WAV shred failed");
    }
}

/// Clear `active_translation_wav` ONLY when it still points at `expected_path`,
/// preventing late teardown/cleanup from ever unmasking a newer capture's WAV.
fn clear_active_translation_wav_if_matches(
    active_translation_wav: &std::sync::Mutex<Option<std::path::PathBuf>>,
    expected_path: &Path,
) {
    let mut active_wav = active_translation_wav
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if active_wav.as_deref() == Some(expected_path) {
        *active_wav = None;
    }
}

/// Cancel-safe shred of a stopped utterance WAV + conditional clear of
/// `active_translation_wav`. Runs inside `tokio::spawn` so dropping the caller
/// future detaches cleanup to completion.
async fn shred_stopped_wav_and_clear_marker(state: &AppState, wav_path: std::path::PathBuf) {
    let active_translation_wav = Arc::clone(&state.active_translation_wav);
    let _ = tokio::spawn(async move {
        let wav_for_shred = wav_path.clone();
        let _ = tokio::task::spawn_blocking(move || shred_utterance_wav(&wav_for_shred)).await;
        clear_active_translation_wav_if_matches(&active_translation_wav, &wav_path);
    })
    .await;
}

/// Shutdown hook invoked by `quit::settle_recoverable`:
/// - Shreds any retained `StoppedPendingRetry` plaintext WAV and clears its
///   `active_translation_wav` marker.
/// - Arms `cancel_requested = true` on any in-flight `Processing` utterance so
///   it shreds on exit instead of restoring to `StoppedPendingRetry`.
///
/// Returns `true` if a pending retry WAV was shredded or a `Processing` slot
/// was marked for cancellation.
pub(crate) async fn shred_pending_retry_for_shutdown(state: &AppState) -> bool {
    let mut wav_to_shred = None;
    let mut acted = false;
    {
        let mut translation = state.translation.lock().await;
        match &mut translation.capture {
            TranslationCaptureSlot::StoppedPendingRetry(_) => {
                if let TranslationCaptureSlot::StoppedPendingRetry(stopped) =
                    std::mem::replace(&mut translation.capture, TranslationCaptureSlot::Idle)
                {
                    wav_to_shred = Some(stopped.wav_path);
                    acted = true;
                }
            }
            TranslationCaptureSlot::Processing {
                cancel_requested, ..
            } => {
                *cancel_requested = true;
                acted = true;
            }
            TranslationCaptureSlot::Idle
            | TranslationCaptureSlot::Starting { .. }
            | TranslationCaptureSlot::Active(_) => {}
        }
    }
    if let Some(wav_path) = wav_to_shred {
        shred_stopped_wav_and_clear_marker(state, wav_path).await;
    }
    acted
}

/// Shared cancel-safe cleanup body for [`PendingUtteranceWavGuard`].
///
/// Shreds `path` on a blocking worker, clears `active_translation_wav` ONLY if
/// it still matches `path`, and resets a matching `Processing` slot to `Idle`
/// (releasing `recording_active` ONLY if `mic_stopping` was still `true`, so a
/// concurrent medical recording started after the mic closed is never clobbered).
async fn cleanup_utterance_wav(
    path: std::path::PathBuf,
    active_translation_wav: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
    translation: Arc<tokio::sync::Mutex<TranslationState>>,
    recording_active: Arc<tokio::sync::Mutex<bool>>,
) {
    let wav_for_shred = path.clone();
    let _ = tokio::task::spawn_blocking(move || shred_utterance_wav(&wav_for_shred)).await;
    clear_active_translation_wav_if_matches(&active_translation_wav, &path);
    let mut active = recording_active.lock().await;
    let mut tr = translation.lock().await;
    if let TranslationCaptureSlot::Processing {
        wav_path: slot_wav,
        mic_stopping,
        ..
    } = &tr.capture
        && slot_wav == &path
    {
        let release_mic = *mic_stopping;
        tr.capture = TranslationCaptureSlot::Idle;
        if release_mic {
            *active = false;
        }
    }
}

/// RAII guard for a stopped utterance's throwaway plaintext WAV during
/// `Processing`.
///
/// Guarantees that the WAV is shredded (`shred_and_unlink`),
/// `active_translation_wav` is conditionally cleared, and the matching
/// `Processing` slot is reset to `Idle` on EVERY terminal exit path (including
/// panics and dropped/cancelled futures) unless explicitly disarmed via
/// [`Self::disarm_for_retry`] right when transitioning to `StoppedPendingRetry`.
struct PendingUtteranceWavGuard {
    wav_path: Option<std::path::PathBuf>,
    active_translation_wav: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
    translation: Arc<tokio::sync::Mutex<TranslationState>>,
    recording_active: Arc<tokio::sync::Mutex<bool>>,
}

impl PendingUtteranceWavGuard {
    fn new(state: &AppState, wav_path: std::path::PathBuf) -> Self {
        Self {
            wav_path: Some(wav_path),
            active_translation_wav: Arc::clone(&state.active_translation_wav),
            translation: Arc::clone(&state.translation),
            recording_active: Arc::clone(&state.recording_active),
        }
    }

    fn disarm_for_retry(mut self) -> std::path::PathBuf {
        self.wav_path
            .take()
            .expect("PendingUtteranceWavGuard already consumed")
    }

    /// Cancel-safe shred + conditional cleanup: spawns the cleanup task via
    /// `tokio::spawn` BEFORE awaiting its `JoinHandle` (taking `self.wav_path`
    /// only as ownership transfers into the spawned task). Dropping the caller
    /// future mid-await detaches cleanup to completion without leaking
    /// `active_translation_wav` or leaving `Processing` wedged.
    async fn shred_and_release(mut self) {
        if let Some(path) = self.wav_path.take() {
            let active_translation_wav = Arc::clone(&self.active_translation_wav);
            let translation = Arc::clone(&self.translation);
            let recording_active = Arc::clone(&self.recording_active);
            let handle = tokio::spawn(cleanup_utterance_wav(
                path,
                active_translation_wav,
                translation,
                recording_active,
            ));
            let _ = handle.await;
        }
    }
}

impl Drop for PendingUtteranceWavGuard {
    fn drop(&mut self) {
        let Some(path) = self.wav_path.take() else {
            return;
        };
        let active_translation_wav = Arc::clone(&self.active_translation_wav);
        let translation = Arc::clone(&self.translation);
        let recording_active = Arc::clone(&self.recording_active);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(cleanup_utterance_wav(
                path,
                active_translation_wav,
                translation,
                recording_active,
            ));
        } else {
            shred_utterance_wav(&path);
            clear_active_translation_wav_if_matches(&active_translation_wav, &path);
            if let (Ok(mut active), Ok(mut tr)) =
                (recording_active.try_lock(), translation.try_lock())
                && let TranslationCaptureSlot::Processing {
                    wav_path: slot_wav,
                    mic_stopping,
                    ..
                } = &tr.capture
                && slot_wav == &path
            {
                let release_mic = *mic_stopping;
                tr.capture = TranslationCaptureSlot::Idle;
                if release_mic {
                    *active = false;
                }
            }
        }
    }
}

/// RAII drop guard for `translation_capture_start` after claiming
/// `recording_active = true` and `TranslationCaptureSlot::Starting`.
///
/// Disarmed ONLY upon `publish_or_cancel_started_capture` or
/// `abort_starting_if_cancelled` so any early return, panic, or dropped/cancelled
/// future across `.await` points always shreds any created WAV, conditionally
/// clears `active_translation_wav`, resets `Starting -> Idle`, and releases
/// `recording_active`.
struct StartingCaptureGuard {
    armed: bool,
    wav_path: Option<std::path::PathBuf>,
    recording_active: Arc<tokio::sync::Mutex<bool>>,
    translation: Arc<tokio::sync::Mutex<TranslationState>>,
    active_translation_wav: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
}

impl StartingCaptureGuard {
    fn new(state: &AppState) -> Self {
        Self {
            armed: true,
            wav_path: None,
            recording_active: Arc::clone(&state.recording_active),
            translation: Arc::clone(&state.translation),
            active_translation_wav: Arc::clone(&state.active_translation_wav),
        }
    }

    fn set_wav_path(&mut self, path: std::path::PathBuf) {
        self.wav_path = Some(path);
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.wav_path = None;
    }

    /// Cancel-safe rollback used on startup errors before publishing the
    /// capture. Returns `true` if `cancel_requested` had been armed on
    /// `Starting` before rollback cleared it.
    async fn rollback_and_check_cancelled(mut self) -> bool {
        self.armed = false;
        let wav_path = self.wav_path.take();
        let recording_active = Arc::clone(&self.recording_active);
        let translation = Arc::clone(&self.translation);
        let active_translation_wav = Arc::clone(&self.active_translation_wav);
        tokio::spawn(async move {
            if let Some(ref path) = wav_path {
                let path_clone = path.clone();
                let _ = tokio::task::spawn_blocking(move || shred_utterance_wav(&path_clone)).await;
                clear_active_translation_wav_if_matches(&active_translation_wav, path);
            }
            let mut active = recording_active.lock().await;
            let mut tr = translation.lock().await;
            let was_cancelled = matches!(
                tr.capture,
                TranslationCaptureSlot::Starting {
                    cancel_requested: true,
                    ..
                }
            );
            if matches!(tr.capture, TranslationCaptureSlot::Starting { .. }) {
                tr.capture = TranslationCaptureSlot::Idle;
                *active = false;
            }
            was_cancelled
        })
        .await
        .unwrap_or(false)
    }
}

impl Drop for StartingCaptureGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let wav_path = self.wav_path.take();
        let recording_active = Arc::clone(&self.recording_active);
        let translation = Arc::clone(&self.translation);
        let active_translation_wav = Arc::clone(&self.active_translation_wav);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(ref path) = wav_path {
                    let path_clone = path.clone();
                    let _ =
                        tokio::task::spawn_blocking(move || shred_utterance_wav(&path_clone)).await;
                    clear_active_translation_wav_if_matches(&active_translation_wav, path);
                }
                let mut active = recording_active.lock().await;
                let mut tr = translation.lock().await;
                if matches!(tr.capture, TranslationCaptureSlot::Starting { .. }) {
                    tr.capture = TranslationCaptureSlot::Idle;
                    *active = false;
                }
            });
        } else {
            if let Some(ref path) = wav_path {
                shred_utterance_wav(path);
                clear_active_translation_wav_if_matches(&active_translation_wav, path);
            }
            if let (Ok(mut active), Ok(mut tr)) =
                (recording_active.try_lock(), translation.try_lock())
                && matches!(tr.capture, TranslationCaptureSlot::Starting { .. })
            {
                tr.capture = TranslationCaptureSlot::Idle;
                *active = false;
            }
        }
    }
}

/// Atomically release `recording_active = false` and clear `mic_stopping` on
/// the matching `Processing` slot immediately after `stop_capture_stream_keep_wav`
/// drops the live cpal handle.
async fn release_mic_after_stop(state: &AppState, expected_wav: &Path) {
    let mut active = state.recording_active.lock().await;
    let mut tr = state.translation.lock().await;
    if let TranslationCaptureSlot::Processing {
        wav_path: slot_wav,
        mic_stopping,
        ..
    } = &mut tr.capture
        && slot_wav == expected_wav
        && *mic_stopping
    {
        *mic_stopping = false;
        *active = false;
    }
}

/// Check whether `translation_capture_cancel` or shutdown armed
/// `cancel_requested = true` on the active `Processing` slot for `expected_wav`.
async fn is_processing_cancelled(state: &AppState, expected_wav: &Path) -> bool {
    let tr = state.translation.lock().await;
    matches!(
        &tr.capture,
        TranslationCaptureSlot::Processing {
            wav_path: slot_wav,
            cancel_requested: true,
            ..
        } if slot_wav == expected_wav
    )
}

/// Stop the live audio stream (if still running) on `spawn_blocking` and
/// return the final `CaptureHealthSnapshot`, leaving the throwaway WAV intact
/// on disk (protected by `active_translation_wav`) until preflight, STT, and
/// translation decide whether to shred it or retain it in `StoppedPendingRetry`.
async fn stop_capture_stream_keep_wav(
    capture: &mut TranslationCapture,
) -> AppResult<Option<CaptureHealthSnapshot>> {
    let capture_health = capture.handle.1.clone();
    let drop_only = SendCaptureHandle(capture.handle.0.take(), None);
    let drop_res = if drop_only.0.is_some() {
        tokio::task::spawn_blocking(move || drop(drop_only))
            .await
            .map_err(|e| AppError::Other(format!("Stop task panicked: {e}")))
    } else {
        Ok(())
    };
    let health_snap = capture_health.as_ref().map(|h| h.snapshot(Instant::now()));
    drop_res?;
    if let Some(ref snap) = health_snap
        && let Some(ref write_err) = snap.write_error
    {
        return Err(AppError::audio(write_err.clone()));
    }
    Ok(health_snap)
}

/// Transition a `Processing` capture whose WAV is still intact on disk into
/// `TranslationCaptureSlot::StoppedPendingRetry` so a subsequent retry of
/// `translation_capture_stop` (e.g. after bringing the AI/STT server online or
/// selecting a model) can process the spoken utterance, or
/// `translation_capture_cancel` / shutdown can shred it.
///
/// Must be called while the caller's [`InFlightGuard`] is still alive so
/// session clear/restart cannot race the transition. If `cancel_requested` was
/// armed while processing, the slot no longer matches, or the session vanished,
/// shreds the WAV immediately instead of restoring and returns `false`.
async fn restore_stopped_capture_for_retry(
    state: &AppState,
    stopped: StoppedTranslationCapture,
    wav_guard: PendingUtteranceWavGuard,
) -> bool {
    let mut translation = state.translation.lock().await;
    let can_retain = translation.session.is_some()
        && matches!(
            &translation.capture,
            TranslationCaptureSlot::Processing {
                wav_path: slot_wav,
                cancel_requested: false,
                ..
            } if slot_wav == &stopped.wav_path
        );
    if can_retain {
        let _retained_wav = wav_guard.disarm_for_retry();
        translation.capture = TranslationCaptureSlot::StoppedPendingRetry(stopped);
        true
    } else {
        drop(translation);
        wav_guard.shred_and_release().await;
        false
    }
}

/// Drop `capture`'s audio handle, shred its throwaway WAV, conditionally clear
/// `active_translation_wav`, and atomically reset `translation.capture` to
/// `Idle` + release `recording_active`. Runs inside `tokio::spawn` so it is
/// cancel-safe even if the caller future is dropped mid-teardown.
async fn teardown_starting_capture_and_release(state: &AppState, capture: TranslationCapture) {
    let active_translation_wav = Arc::clone(&state.active_translation_wav);
    let recording_active = Arc::clone(&state.recording_active);
    let translation = Arc::clone(&state.translation);
    let _ = tokio::spawn(async move {
        let TranslationCapture {
            handle: mut wrapper,
            wav_path,
            ..
        } = capture;
        let drop_only = SendCaptureHandle(wrapper.0.take(), None);
        let _ = tokio::task::spawn_blocking(move || drop(drop_only)).await;
        let wav_for_shred = wav_path.clone();
        let _ = tokio::task::spawn_blocking(move || shred_utterance_wav(&wav_for_shred)).await;
        clear_active_translation_wav_if_matches(&active_translation_wav, &wav_path);
        // Lock order: `recording_active` then `translation` (nothing holds
        // `translation` while locking `recording_active`). Setting `Idle` and
        // `*active = false` together guarantees a waiting `capture_cancel` never
        // returns while `recording_active` is still true.
        let mut active = recording_active.lock().await;
        let mut tr = translation.lock().await;
        if matches!(tr.capture, TranslationCaptureSlot::Starting { .. }) {
            tr.capture = TranslationCaptureSlot::Idle;
            *active = false;
        }
    })
    .await;
}

/// Atomically publish a newly opened capture or honor a `cancel_requested`
/// flag / vanished session that arrived while in `Starting`.
///
/// Disarms `start_guard` inside the state transition so there is no gap where
/// neither `start_guard` nor teardown owns cleanup. Returns
/// `Err(AppError::Cancelled)` when cancelled during startup (never `Ok(())`).
async fn publish_or_cancel_started_capture(
    state: &AppState,
    prepared: TranslationCapture,
    start_guard: &mut StartingCaptureGuard,
) -> AppResult<()> {
    enum PublishOutcome {
        Published,
        Cancelled(Box<TranslationCapture>),
        NoSession(Box<TranslationCapture>),
    }
    let outcome = {
        let mut translation = state.translation.lock().await;
        match &translation.capture {
            TranslationCaptureSlot::Starting {
                cancel_requested: true,
                ..
            } => {
                // Keep `Starting { cancel_requested: true }` armed until
                // `teardown_starting_capture_and_release` finishes shredding
                // and releasing `recording_active`.
                PublishOutcome::Cancelled(Box::new(prepared))
            }
            TranslationCaptureSlot::Starting {
                cancel_requested: false,
                ..
            } if translation.session.is_some() => {
                translation.capture = TranslationCaptureSlot::Active(prepared);
                start_guard.disarm();
                PublishOutcome::Published
            }
            _ => PublishOutcome::NoSession(Box::new(prepared)),
        }
    };
    match outcome {
        PublishOutcome::Published => Ok(()),
        PublishOutcome::Cancelled(leftover) => {
            start_guard.disarm();
            teardown_starting_capture_and_release(state, *leftover).await;
            info!("Translation utterance capture cancelled during startup");
            Err(AppError::Cancelled)
        }
        PublishOutcome::NoSession(leftover) => {
            start_guard.disarm();
            teardown_starting_capture_and_release(state, *leftover).await;
            Err(AppError::translation(
                "No translation session is active — pick both languages first".to_string(),
            ))
        }
    }
}

/// Short-circuit `translation_capture_start` before opening the mic if
/// `translation_capture_cancel` already armed `cancel_requested`.
async fn abort_starting_if_cancelled(state: &AppState) -> bool {
    let mut active = state.recording_active.lock().await;
    let mut translation = state.translation.lock().await;
    if matches!(
        translation.capture,
        TranslationCaptureSlot::Starting {
            cancel_requested: true,
            ..
        }
    ) {
        set_active_translation_wav(state, None);
        translation.capture = TranslationCaptureSlot::Idle;
        *active = false;
        return true;
    }
    false
}

/// Record (or clear) the live translation WAV path so boot/periodic sweeps
/// never race an active capture.
fn set_active_translation_wav(state: &AppState, path: Option<std::path::PathBuf>) {
    let mut guard = state
        .active_translation_wav
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = path;
}

/// Create/validate the private (`0700`, symlink-refusing) `data_dir/translation`
/// directory on the blocking pool.
async fn ensure_private_translation_dir(data_dir: &Path) -> AppResult<std::path::PathBuf> {
    let dir = data_dir.join("translation");
    let dir_for_worker = dir.clone();
    tokio::task::spawn_blocking(move || {
        medical_security::secure_fs::ensure_private_dir(&dir_for_worker)
            .map_err(|e| AppError::audio(format!("create translation dir: {e}")))?;
        Ok(dir_for_worker)
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Stop an active [`TranslationCapture`], optionally read its WAV samples,
/// unconditionally shred the plaintext WAV inside `spawn_blocking`, clear the
/// live-WAV exclusion slot (if matching), and ONLY THEN reset `Processing` to
/// `Idle` and release `AppState::recording_active`.
///
/// Even if dropping `CaptureHandle` panics (causing a `JoinError`), the WAV is
/// still shredded on a blocking worker and `recording_active` is still
/// released so panics can never leak the shared capture slot or leave plaintext
/// PHI stranded on disk.
async fn finalize_and_shred_capture(
    state: &AppState,
    capture: TranslationCapture,
    read_audio: bool,
) -> AppResult<(Option<AudioData>, Option<CaptureHealthSnapshot>)> {
    let TranslationCapture {
        handle: mut wrapper,
        wav_path,
        ..
    } = capture;
    // Clone the health Arc before moving the handle into `spawn_blocking` so
    // we can inspect final drain-thread verdicts (WAV write/stream errors)
    // after `CaptureHandle::drop` joins the drain thread.
    let capture_health = wrapper.1.clone();
    let drop_only = SendCaptureHandle(wrapper.0.take(), None);

    let drop_res = tokio::task::spawn_blocking(move || drop(drop_only))
        .await
        .map_err(|e| AppError::Other(format!("Stop task panicked: {e}")));

    let health_snap = capture_health.as_ref().map(|h| h.snapshot(Instant::now()));

    let wav_for_worker = wav_path.clone();
    let should_read = read_audio && drop_res.is_ok();
    let audio_res: AppResult<Option<AudioData>> = tokio::task::spawn_blocking(move || {
        let result = if should_read {
            load_wav_to_audio_data(&wav_for_worker).map(Some)
        } else {
            Ok(None)
        };
        shred_utterance_wav(&wav_for_worker);
        result
    })
    .await
    .map_err(crate::commands::join_err)
    .and_then(|r| r);

    // Clear the live-WAV marker (only if matching), reset Processing -> Idle,
    // and release the shared capture slot ONLY AFTER the audio stream has
    // closed and the plaintext WAV has been shredded.
    clear_active_translation_wav_if_matches(&state.active_translation_wav, &wav_path);
    {
        let mut active = state.recording_active.lock().await;
        let mut tr = state.translation.lock().await;
        if matches!(
            &tr.capture,
            TranslationCaptureSlot::Processing { wav_path: p, .. } if p == &wav_path
        ) {
            tr.capture = TranslationCaptureSlot::Idle;
        }
        *active = false;
    }

    drop_res?;
    if let Some(ref snap) = health_snap
        && let Some(ref write_err) = snap.write_error
    {
        return Err(AppError::audio(write_err.clone()));
    }
    let audio = audio_res?;
    Ok((audio, health_snap))
}

/// Begin capturing an utterance from the configured input device for the
/// given speaker. Fails if a medical recording (or another translation
/// capture / pending retry utterance) is already in progress — audio capture
/// is single-slot app-wide.
#[tauri::command]
#[instrument(skip(app, state), name = "translation::capture_start", fields(speaker = ?speaker))]
pub async fn translation_capture_start(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    speaker: Speaker,
) -> AppResult<()> {
    // Exit TOCTOU guard — the same gate `start_recording` consults: once a
    // restart or coordinated quit is committed, refuse new captures; an
    // utterance started in the settle→exit window would be destroyed
    // mid-capture at process exit.
    if crate::commands::restart::exit_committed() {
        warn!("Refusing to start translation capture: app exit is in progress");
        return Err(AppError::audio(
            "The app is restarting or quitting — try again in a moment".to_string(),
        ));
    }

    // Atomically re-check the exit gate, claim the shared capture slot, and
    // publish `TranslationCaptureSlot::Starting` BEFORE awaiting TTS stop or
    // config/device init. Lock order: `recording_active` then `translation`
    // (matches `teardown_starting_capture_and_release` and
    // `abort_starting_if_cancelled`). Publishing `Starting` before any `.await`
    // ensures a concurrent `translation_capture_cancel` never sees `Idle` while
    // `capture_start` is awaiting `stop_tts_if_initialized`.
    let started_at_ms = Utc::now().timestamp_millis();
    {
        let mut active = state.recording_active.lock().await;
        if crate::commands::restart::exit_committed() {
            warn!("Refusing to start translation capture: app exit is in progress");
            return Err(AppError::audio(
                "The app is restarting or quitting — try again in a moment".to_string(),
            ));
        }
        if *active {
            return Err(AppError::audio(
                "Audio capture is already in progress".to_string(),
            ));
        }
        let mut translation = state.translation.lock().await;
        if translation.session.is_none() {
            return Err(AppError::translation(
                "No translation session is active — pick both languages first".to_string(),
            ));
        }
        match &translation.capture {
            TranslationCaptureSlot::Idle => {}
            TranslationCaptureSlot::StoppedPendingRetry(_) => {
                return Err(AppError::translation(
                    "A recorded utterance is waiting to be retried or discarded — retry or discard it before starting a new capture"
                        .to_string(),
                ));
            }
            TranslationCaptureSlot::Starting { .. }
            | TranslationCaptureSlot::Active(_)
            | TranslationCaptureSlot::Processing { .. } => {
                return Err(AppError::audio(
                    "Audio capture is already in progress".to_string(),
                ));
            }
        }
        *active = true;
        translation.capture = TranslationCaptureSlot::Starting {
            speaker: speaker.clone(),
            started_at_ms,
            cancel_requested: false,
        };
    }

    // RAII guard ensures any panic, cancellation, or early error across the
    // awaits below rolls back `Starting -> Idle`, shreds any created WAV,
    // clears `active_translation_wav`, and releases `recording_active`.
    let mut start_guard = StartingCaptureGuard::new(&state);

    // Stop any playing read-aloud TTS before opening the mic so acoustic
    // feedback cannot contaminate the new utterance. Immediately check if a
    // cancel arrived while TTS was stopping.
    stop_tts_if_initialized(&state).await;
    if abort_starting_if_cancelled(&state).await {
        start_guard.disarm();
        return Err(AppError::Cancelled);
    }

    // Roll back `Starting` via `start_guard` on any error before the capture is
    // published. If cancel arrived concurrently, surface `AppError::Cancelled`
    // instead of a spurious device error.
    macro_rules! try_or_release {
        ($guard:expr, $expr:expr) => {
            match $expr {
                Ok(v) => v,
                Err(e) => {
                    let was_cancelled = $guard.rollback_and_check_cancelled().await;
                    return Err(if was_cancelled {
                        AppError::Cancelled
                    } else {
                        e
                    });
                }
            }
        };
    }

    // Load AppConfig ONCE for both capture device/rate AND prewarm model.
    let config = try_or_release!(start_guard, load_app_config(&state.db, "translation").await);
    let input_device_name = config.input_device.clone().filter(|s| !s.is_empty());
    let sample_rate = config.sample_rate;

    // Private 0700 directory under app data dir (never /tmp, never recordings
    // dir — rejects symlinks and runs off the async worker).
    let wav_dir = try_or_release!(
        start_guard,
        ensure_private_translation_dir(&state.data_dir).await
    );
    if abort_starting_if_cancelled(&state).await {
        start_guard.disarm();
        return Err(AppError::Cancelled);
    }
    let wav_path = wav_dir.join(format!("utterance-{}.wav", Uuid::new_v4()));
    set_active_translation_wav(&state, Some(wav_path.clone()));
    start_guard.set_wav_path(wav_path.clone());

    // Start capture on a dedicated std::thread so the !Send CaptureHandle
    // never crosses a thread boundary (same pattern as `start_recording`).
    // Writes to a private 0600, O_CREAT | O_EXCL, symlink-refusing WAV file.
    let wav_path_for_capture = wav_path.clone();
    let (tx, rx) = std::sync::mpsc::channel::<
        Result<(SendCaptureHandle, std::sync::mpsc::Receiver<Vec<f32>>), AppError>,
    >();
    std::thread::spawn(move || {
        let result = (|| {
            let device = get_input_device(input_device_name.as_deref())
                .map_err(|e| AppError::audio_with_source(e.to_string(), e))?;
            let capture_cfg = CaptureConfig {
                sample_rate,
                ..CaptureConfig::default()
            };
            let (handle, waveform_rx) = medical_audio::capture::start_capture_private(
                &device,
                capture_cfg,
                &wav_path_for_capture,
            )
            .map_err(|e| AppError::audio_with_source(e.to_string(), e))?;
            let health = handle.health();
            Ok((SendCaptureHandle(Some(handle), Some(health)), waveform_rx))
        })();
        let _ = tx.send(result);
    });

    let (send_handle, waveform_rx) = try_or_release!(
        start_guard,
        tokio::task::spawn_blocking(move || {
            rx.recv()
                .map_err(|_| AppError::audio("Audio capture thread panicked".to_string()))
                .and_then(|r| r)
        })
        .await
        .map_err(|e| AppError::audio(format!("capture join: {e}")))
        .and_then(|r| r)
    );

    // Publish the capture atomically under the session lock, honoring any
    // cancellation that arrived during `Starting` (or a vanished session).
    let prepared = TranslationCapture {
        handle: send_handle,
        wav_path,
        speaker: speaker.clone(),
        started_at: Instant::now(),
        started_at_ms,
    };
    publish_or_cancel_started_capture(&state, prepared, &mut start_guard).await?;

    info!(
        speaker = ?speaker,
        sample_rate,
        "Translation utterance capture started"
    );

    // Waveform loop for the live level meter — same `waveform-data` event
    // name as recordings so the frontend meter works unchanged. Exits when
    // the capture is dropped (channel closes) in capture_stop / capture_cancel.
    tokio::task::spawn_blocking(move || {
        while let Ok(data) = waveform_rx.recv() {
            let _ = app.emit("waveform-data", &data);
        }
    });

    // Prewarm while the user speaks: STT prewarm and AI keep-alive are
    // independent (missing AI never skips Whisper load; missing STT never skips
    // LLM ping), keyed by `(provider, model)`, and `last_llm_activity` is
    // stamped only after the ping actually succeeds.
    let stt = state.stt_providers.lock().await.clone();
    let ai_ping = match active_ai_dispatch(&state).await {
        Ok(dispatch) => {
            let provider_name = dispatch.provider.name().to_string();
            let model = translation_model_from_config(&config);
            let ping_due = should_ping_llm(
                state.translation.lock().await.last_llm_activity.as_ref(),
                &provider_name,
                &model,
                Instant::now(),
            );
            ping_due.then(|| AiPrewarmTarget {
                provider: dispatch.provider,
                provider_name,
                model,
                translation_state: Arc::clone(&state.translation),
            })
        }
        Err(_) => None,
    };
    spawn_translation_prewarm(stt, ai_ping);

    Ok(())
}

/// Cancel an active or starting translation utterance capture without running
/// STT or LLM translation. Shreds any throwaway WAV, stops TTS, and releases
/// `recording_active`. Safe no-op if idle.
#[tauri::command]
#[instrument(skip(state), name = "translation::capture_cancel")]
pub async fn translation_capture_cancel(state: tauri::State<'_, AppState>) -> AppResult<()> {
    translation_capture_cancel_inner(&state).await
}

/// Testable core of [`translation_capture_cancel`].
pub async fn translation_capture_cancel_inner(state: &AppState) -> AppResult<()> {
    const POLL_MS: u64 = 20;
    const MAX_WAIT_SECS: u64 = 5;
    let deadline = Instant::now() + Duration::from_secs(MAX_WAIT_SECS);
    let mut tts_stopped = false;

    loop {
        // Arm `cancel_requested = true` (or take `Active` / `StoppedPendingRetry`)
        // BEFORE awaiting `stop_tts_if_initialized` so cancellation takes effect
        // immediately without racing an OS TTS stop against capture_start or
        // capture_stop.
        enum CancelStep {
            Idle,
            WaitTeardown,
            ProcessingArmed,
            TakenLive(Box<TranslationCapture>),
            TakenPendingRetry(std::path::PathBuf),
        }
        let step = {
            let mut translation = state.translation.lock().await;
            match &mut translation.capture {
                TranslationCaptureSlot::Idle => CancelStep::Idle,
                TranslationCaptureSlot::Starting {
                    cancel_requested, ..
                } => {
                    *cancel_requested = true;
                    CancelStep::WaitTeardown
                }
                TranslationCaptureSlot::Active(_) => {
                    let placeholder = match &translation.capture {
                        TranslationCaptureSlot::Active(c) => TranslationCaptureSlot::Processing {
                            speaker: c.speaker.clone(),
                            wav_path: c.wav_path.clone(),
                            cancel_requested: true,
                            mic_stopping: true,
                        },
                        _ => unreachable!(),
                    };
                    match std::mem::replace(&mut translation.capture, placeholder) {
                        TranslationCaptureSlot::Active(capture) => {
                            CancelStep::TakenLive(Box::new(capture))
                        }
                        _ => unreachable!(),
                    }
                }
                TranslationCaptureSlot::Processing {
                    cancel_requested,
                    mic_stopping,
                    ..
                } => {
                    *cancel_requested = true;
                    if *mic_stopping {
                        CancelStep::WaitTeardown
                    } else {
                        CancelStep::ProcessingArmed
                    }
                }
                TranslationCaptureSlot::StoppedPendingRetry(_) => {
                    match std::mem::replace(&mut translation.capture, TranslationCaptureSlot::Idle)
                    {
                        TranslationCaptureSlot::StoppedPendingRetry(stopped) => {
                            CancelStep::TakenPendingRetry(stopped.wav_path)
                        }
                        _ => unreachable!(),
                    }
                }
            }
        };

        if !tts_stopped {
            stop_tts_if_initialized(state).await;
            tts_stopped = true;
        }

        match step {
            CancelStep::Idle => return Ok(()),
            CancelStep::ProcessingArmed => {
                info!("Translation utterance processing marked for cancellation");
                return Ok(());
            }
            CancelStep::TakenLive(capture) => {
                let _ = finalize_and_shred_capture(state, *capture, false).await;
                info!("Translation utterance capture cancelled");
                return Ok(());
            }
            CancelStep::TakenPendingRetry(wav_path) => {
                shred_stopped_wav_and_clear_marker(state, wav_path).await;
                info!("Pending retry translation utterance discarded");
                return Ok(());
            }
            CancelStep::WaitTeardown => {
                if Instant::now() >= deadline {
                    // `translation_capture_start` or mic-stop teardown still
                    // owns `cancel_requested = true` and will finish cleaning up.
                    warn!(
                        "translation_capture_cancel: capture teardown still pending; cancel flag remains armed"
                    );
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(POLL_MS)).await;
            }
        }
    }
}

/// Result of [`translation_capture_stop`].
///
/// `entry: None` + a human-readable `note` marks an EXPECTED unusable
/// capture (mistimed tap, silence, nothing transcribed) — the frontend
/// renders those as a soft, auto-dismissing notice. Real failures stay
/// `Err` and surface as errors.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CaptureStopResult {
    pub entry: Option<TranslationEntry>,
    pub note: Option<String>,
}

impl CaptureStopResult {
    fn with_entry(entry: TranslationEntry) -> Self {
        Self {
            entry: Some(entry),
            note: None,
        }
    }

    fn note(note: &str) -> Self {
        Self {
            entry: None,
            note: Some(note.to_string()),
        }
    }
}

/// What the STT step of a capture stop produced: the utterance's text, or a
/// refusal the user can act on — carried as a note, not an error.
#[derive(Debug, PartialEq, Eq)]
enum Utterance {
    Transcript(String),
    Refused(String),
}

/// Compute whole-clip RMS in `f64` precision. Returns `0.0` on empty slices.
fn compute_audio_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    ((samples
        .iter()
        .map(|s| {
            let f = *s as f64;
            f * f
        })
        .sum::<f64>()
        / samples.len() as f64)
        .sqrt()) as f32
}

/// Clean a raw STT transcript for live translation: reject repeated-phrase
/// hallucinations ONLY on silent non-Cohere audio FIRST (before segment
/// repetition filters can collapse them into a plausible single phrase), then
/// collapse segment repetitions.
///
/// Mirrors `transcription/inner.rs::is_silent_whisper_hallucination`:
/// `translation_capture_stop` already rejects silent clips before STT, so
/// gating on `rms < 0.001` and `!is_cohere_transcript` ensures genuine emphatic
/// non-silent utterances (`"No. No. No."`, `"Yes. Yes. Yes."`) and Cohere
/// verbatim output are never dropped.
fn postprocess_utterance_transcript(
    mut transcript: medical_core::types::stt::Transcript,
    rms: f32,
) -> String {
    if !is_cohere_transcript(&transcript)
        && (!rms.is_finite() || rms < 0.001)
        && is_repeated_phrase_hallucination(&transcript.text)
    {
        return String::new();
    }
    filter_segment_repetitions(&mut transcript);
    filter_cross_segment_repetitions(&mut transcript);
    transcript.text.trim().to_string()
}

/// The STT step of a capture stop. It goes to the same provider a
/// recording's transcription goes to, so it gets the same pre-upload rule:
/// the engine/language check runs on the provider that will ACTUALLY upload,
/// with THIS session's language, and the upload then goes through that same
/// provider (with local Cohere parity and 3 s remote preflight).
async fn transcribe_utterance(
    state: &AppState,
    speaker_language: &str,
    audio: AudioData,
) -> AppResult<Utterance> {
    let config = load_app_config(&state.db, "translation capture stop").await?;
    let mut dispatch = capture_dispatch(state).await;

    // Local Cohere parity: refuse unsupported languages (e.g. Hindi, Russian)
    // with the same actionable notice as Remote Cohere before running inference.
    let is_local_cohere = dispatch.remote.is_none()
        && (dispatch
            .stt
            .as_ref()
            .is_some_and(|s| s.name() == "cohere-local")
            || (config.stt_mode == SttMode::Local
                && config.local_stt_engine == LocalSttEngine::Cohere));
    if is_local_cohere && !medical_stt_providers::cohere_supports_language(speaker_language) {
        return Ok(Utterance::Refused(COHERE_LANGUAGE_ERROR.to_string()));
    }

    // Fail fast (3 s) when remote STT is offline BEFORE `language_guard`:
    // when paired with `stt_remote_engine: None` and speaking a Cohere-refused
    // language (e.g. Hindi/Russian), `language_guard` probes
    // `/v1/stt/capabilities` and wraps connectivity errors into
    // `AppError::SttProvider`, which would otherwise turn into
    // `Utterance::Refused` and shred the WAV instead of returning
    // `EndpointOffline` and preserving it for retry.
    crate::commands::providers::preflight_for_command(
        state,
        medical_core::preflight::CommandKind::Transcribe,
        &config,
    )
    .await?;

    if let Err(AppError::SttProvider { message, .. }) =
        language_guard(&mut dispatch, &config, Some(speaker_language)).await
    {
        return Ok(Utterance::Refused(message));
    }

    let stt_config = SttConfig {
        language: Some(speaker_language.to_owned()),
        // INVARIANT (speaker-labelling B7): the translation feature is keyed
        // by Provider/Patient session speakers, NOT by diarization output.
        // Diarization "Speaker N" labels must never flow into this store —
        // an unverified-attribution label must not be conflated with the
        // known conversation roles. Hard-coded false; do NOT wire this to
        // AppConfig.diarize. See docs/design/speaker-labelling.md.
        diarize: false,
        ..SttConfig::default()
    };
    let rms = compute_audio_rms(&audio.samples);
    let transcript = dispatch
        .stt
        .as_ref()
        .ok_or_else(|| {
            AppError::stt_provider(
                "No STT provider configured. Download a Whisper model in Settings → Audio / STT."
                    .to_string(),
            )
        })?
        .transcribe(audio, stt_config, CancellationToken::default())
        .await?;
    Ok(Utterance::Transcript(postprocess_utterance_transcript(
        transcript, rms,
    )))
}

enum TakenStopCapture {
    Live(Box<TranslationCapture>),
    Retry(StoppedTranslationCapture),
}

/// Wait out an in-flight `Starting` capture, then atomically transition an
/// `Active` or `StoppedPendingRetry` capture into `Processing`, acquire an
/// [`InFlightGuard`], and snapshot the session's `(source_lang, target_lang)`
/// under a single `state.translation.lock()`.
async fn take_capture_for_stop(
    state: &AppState,
) -> AppResult<(TakenStopCapture, String, String, InFlightGuard)> {
    const POLL_MS: u64 = 25;
    const MAX_WAIT_SECS: u64 = 15;
    let deadline = Instant::now() + Duration::from_secs(MAX_WAIT_SECS);

    loop {
        enum WaitAction {
            Ready(TakenStopCapture, Option<(String, String)>, InFlightGuard),
            WaitStarting,
            NotRunning,
        }

        let action = {
            let mut translation = state.translation.lock().await;
            match &translation.capture {
                TranslationCaptureSlot::Idle
                | TranslationCaptureSlot::Processing { .. }
                | TranslationCaptureSlot::Starting {
                    cancel_requested: true,
                    ..
                } => WaitAction::NotRunning,
                TranslationCaptureSlot::Starting {
                    cancel_requested: false,
                    ..
                } => WaitAction::WaitStarting,
                TranslationCaptureSlot::Active(_) => {
                    let placeholder = match &translation.capture {
                        TranslationCaptureSlot::Active(c) => TranslationCaptureSlot::Processing {
                            speaker: c.speaker.clone(),
                            wav_path: c.wav_path.clone(),
                            cancel_requested: false,
                            mic_stopping: true,
                        },
                        _ => unreachable!(),
                    };
                    let capture = match std::mem::replace(&mut translation.capture, placeholder) {
                        TranslationCaptureSlot::Active(c) => c,
                        _ => unreachable!(),
                    };
                    let pair = translation.session.as_ref().map(|s| match capture.speaker {
                        Speaker::Provider => (s.source_lang.clone(), s.target_lang.clone()),
                        Speaker::Patient => (s.target_lang.clone(), s.source_lang.clone()),
                    });
                    let guard = InFlightGuard::acquire(&translation.in_flight);
                    WaitAction::Ready(TakenStopCapture::Live(Box::new(capture)), pair, guard)
                }
                TranslationCaptureSlot::StoppedPendingRetry(_) => {
                    let placeholder = match &translation.capture {
                        TranslationCaptureSlot::StoppedPendingRetry(s) => {
                            TranslationCaptureSlot::Processing {
                                speaker: s.speaker.clone(),
                                wav_path: s.wav_path.clone(),
                                cancel_requested: false,
                                mic_stopping: false,
                            }
                        }
                        _ => unreachable!(),
                    };
                    let stopped = match std::mem::replace(&mut translation.capture, placeholder) {
                        TranslationCaptureSlot::StoppedPendingRetry(s) => s,
                        _ => unreachable!(),
                    };
                    let pair = translation.session.as_ref().map(|s| match stopped.speaker {
                        Speaker::Provider => (s.source_lang.clone(), s.target_lang.clone()),
                        Speaker::Patient => (s.target_lang.clone(), s.source_lang.clone()),
                    });
                    let guard = InFlightGuard::acquire(&translation.in_flight);
                    WaitAction::Ready(TakenStopCapture::Retry(stopped), pair, guard)
                }
            }
        };

        match action {
            WaitAction::Ready(taken, Some((source, target)), guard) => {
                return Ok((taken, source, target, guard));
            }
            WaitAction::Ready(TakenStopCapture::Live(capture), None, _guard) => {
                let _ = finalize_and_shred_capture(state, *capture, false).await;
                return Err(AppError::translation(
                    "No translation session is active".to_string(),
                ));
            }
            WaitAction::Ready(TakenStopCapture::Retry(stopped), None, _guard) => {
                let wav_guard = PendingUtteranceWavGuard::new(state, stopped.wav_path);
                wav_guard.shred_and_release().await;
                return Err(AppError::translation(
                    "No translation session is active".to_string(),
                ));
            }
            WaitAction::NotRunning => {
                return Err(AppError::audio(
                    "No translation capture is in progress".to_string(),
                ));
            }
            WaitAction::WaitStarting => {
                if Instant::now() >= deadline {
                    return Err(AppError::audio(
                        "Audio capture startup is taking unusually long — try stopping again"
                            .to_string(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(POLL_MS)).await;
            }
        }
    }
}

/// Emits a terminal `"translation-progress"` event if dropped without being
/// marked completed, so no listener is ever stranded on `"transcribing"` or
/// `"translating"` when an error, refusal, or early note occurs.
struct ProgressTerminalGuard {
    app: Option<tauri::AppHandle>,
    emitted_terminal: bool,
}

impl ProgressTerminalGuard {
    fn new(app: Option<tauri::AppHandle>) -> Self {
        Self {
            app,
            emitted_terminal: false,
        }
    }

    fn emit(&self, stage: &'static str) {
        if let Some(ref app) = self.app {
            let _ = app.emit("translation-progress", stage);
        }
    }

    fn finish(&mut self, stage: &'static str) {
        self.emit(stage);
        self.emitted_terminal = true;
    }
}

impl Drop for ProgressTerminalGuard {
    fn drop(&mut self) {
        if !self.emitted_terminal {
            self.emit("failed");
        }
    }
}

/// Stop the in-flight capture, validate AI model/service readiness, transcribe
/// it, translate it, and return the recorded entry.
///
/// The microphone stream is stopped immediately, while the throwaway WAV is
/// retained (protected by [`PendingUtteranceWavGuard`]) until AI model/service
/// preflight, STT, and translation succeed or reach a terminal non-retryable
/// outcome. On recoverable failures (AI/STT endpoint offline, missing AI model
/// or provider), the stopped capture is restored so a retry succeeds without
/// losing the spoken utterance; on every terminal exit path (success, short
/// tap, silence, refusal, non-retryable error, cancel, or drop/panic), the WAV
/// is shredded inside `spawn_blocking` before `recording_active` is released.
#[tauri::command]
#[instrument(skip(app, state), name = "translation::capture_stop")]
pub async fn translation_capture_stop(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> AppResult<CaptureStopResult> {
    translation_capture_stop_inner(&state, Some(&app)).await
}

/// Whether an error from `validate_translation_ai_ready` is retryable and
/// should retain the stopped utterance WAV in `StoppedPendingRetry` (ONLY
/// `EndpointOffline`, missing AI model, or missing AI provider — NOT
/// `Database`/`Config` or non-retryable errors).
fn is_retryable_ai_readiness_error(err: &AppError) -> bool {
    matches!(
        err,
        AppError::EndpointOffline { .. } | AppError::AiProvider { .. }
    )
}

/// Testable core of [`translation_capture_stop`].
pub(crate) async fn translation_capture_stop_inner(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
) -> AppResult<CaptureStopResult> {
    let (taken, source_lang, target_lang, in_flight) = take_capture_for_stop(state).await?;

    let (stopped, wav_guard) = match taken {
        TakenStopCapture::Live(mut capture) => {
            let wav_guard = PendingUtteranceWavGuard::new(state, capture.wav_path.clone());
            let capture_secs = capture.started_at.elapsed().as_secs_f64();
            let speaker = capture.speaker.clone();
            let started_at_ms = capture.started_at_ms;
            let wav_path = capture.wav_path.clone();

            info!(
                speaker = ?speaker,
                capture_secs,
                "Translation utterance capture stopped"
            );

            // Always stop the live mic stream immediately and release
            // `recording_active = false` as soon as the cpal handle drops,
            // so the tray indicator clears, quit/close/restart are never
            // falsely blocked, and `audio.rs` can never race STT/LLM.
            let stop_res = stop_capture_stream_keep_wav(&mut capture).await;
            release_mic_after_stop(state, &wav_path).await;
            let health_snap = match stop_res {
                Ok(snap) => snap,
                Err(e) => {
                    wav_guard.shred_and_release().await;
                    return Err(e);
                }
            };
            let no_speech_signal = health_snap
                .as_ref()
                .is_some_and(|h| h.total_samples > 0 && !h.has_signal);
            let stream_error = health_snap.and_then(|h| h.stream_error);
            (
                StoppedTranslationCapture {
                    wav_path,
                    speaker,
                    capture_secs,
                    started_at_ms,
                    no_speech_signal,
                    stream_error,
                },
                wav_guard,
            )
        }
        TakenStopCapture::Retry(stopped) => {
            let wav_guard = PendingUtteranceWavGuard::new(state, stopped.wav_path.clone());
            info!(
                speaker = ?stopped.speaker,
                capture_secs = stopped.capture_secs,
                "Retrying retained translation utterance"
            );
            (stopped, wav_guard)
        }
    };

    let speaker = stopped.speaker.clone();
    let captured_at =
        DateTime::from_timestamp_millis(stopped.started_at_ms).unwrap_or_else(Utc::now);

    // Short-tap guard: a sub-second capture is a mistimed tap, not speech —
    // skip preflight and STT entirely, and shred the throwaway WAV immediately.
    if stopped.capture_secs < 0.5 {
        wav_guard.shred_and_release().await;
        return Ok(CaptureStopResult::note(
            "That tap was too short — tap to speak and tap again to stop",
        ));
    }

    if is_processing_cancelled(state, &stopped.wav_path).await {
        wav_guard.shred_and_release().await;
        return Err(AppError::Cancelled);
    }

    // Validate AI provider, model configuration, and remote endpoint
    // reachability BEFORE reading/shredding the WAV or spending STT compute.
    // Retain ONLY on retryable errors (`EndpointOffline`, missing model, or
    // missing provider) — shred on `Database`/`Config`/non-retryable errors.
    let validated_ai = match validate_translation_ai_ready(state).await {
        Ok(v) => v,
        Err(e) if is_retryable_ai_readiness_error(&e) => {
            let retained = restore_stopped_capture_for_retry(state, stopped, wav_guard).await;
            return Err(if retained { e } else { AppError::Cancelled });
        }
        Err(e) => {
            wav_guard.shred_and_release().await;
            return Err(e);
        }
    };

    if is_processing_cancelled(state, &stopped.wav_path).await {
        wav_guard.shred_and_release().await;
        return Err(AppError::Cancelled);
    }

    // Load WAV samples into memory WITHOUT shredding yet — local AI/STT
    // offline errors can still surface during the STT or LLM call below.
    let wav_for_read = stopped.wav_path.clone();
    let audio = match tokio::task::spawn_blocking(move || load_wav_to_audio_data(&wav_for_read))
        .await
        .map_err(crate::commands::join_err)
        .and_then(|r| r)
    {
        Ok(audio) => audio,
        Err(e) => {
            wav_guard.shred_and_release().await;
            return Err(e);
        }
    };

    if audio.samples.is_empty() {
        wav_guard.shred_and_release().await;
        if let Some(err) = stopped.stream_error.as_deref() {
            return Err(AppError::audio(format!("Microphone stream error: {err}")));
        }
        return Ok(CaptureStopResult::note(
            "No audio was captured — check the microphone and try again",
        ));
    }

    // Silence guard before the (multi-second) STT call: whisper hallucinates
    // plausible text on near-silence or steady room hum. Check both whole-clip
    // RMS and the watchdog's `has_signal` speech-chunk flag.
    let rms = compute_audio_rms(&audio.samples);
    if !rms.is_finite() || rms < 0.001 || stopped.no_speech_signal {
        wav_guard.shred_and_release().await;
        if let Some(err) = stopped.stream_error.as_deref() {
            return Err(AppError::audio(format!("Microphone stream error: {err}")));
        }
        return Ok(CaptureStopResult::note(
            "No speech was detected — the microphone picked up silence",
        ));
    }

    // ── transcribe ──
    let mut progress = ProgressTerminalGuard::new(app.cloned());
    progress.emit("transcribing");
    let original = match transcribe_utterance(state, &source_lang, audio).await {
        Ok(Utterance::Transcript(text)) => text,
        Ok(Utterance::Refused(note)) => {
            info!("Utterance refused before upload");
            wav_guard.shred_and_release().await;
            progress.finish("complete");
            return Ok(CaptureStopResult::note(&note));
        }
        Err(e) if matches!(e, AppError::EndpointOffline { .. }) => {
            let retained = restore_stopped_capture_for_retry(state, stopped, wav_guard).await;
            return Err(if retained { e } else { AppError::Cancelled });
        }
        Err(e) => {
            wav_guard.shred_and_release().await;
            return Err(e);
        }
    };
    info!(transcript_len = original.len(), "Utterance transcribed");
    if original.is_empty() {
        wav_guard.shred_and_release().await;
        progress.finish("complete");
        return Ok(CaptureStopResult::note(
            "No speech was detected in that utterance — try speaking again",
        ));
    }

    if is_processing_cancelled(state, &stopped.wav_path).await {
        wav_guard.shred_and_release().await;
        return Err(AppError::Cancelled);
    }

    // ── translate ──
    progress.emit("translating");
    match translate_and_record_with_validated(
        state,
        app,
        speaker,
        &original,
        source_lang,
        target_lang,
        captured_at,
        validated_ai,
        &in_flight,
    )
    .await
    {
        Ok(entry) => {
            wav_guard.shred_and_release().await;
            progress.finish("complete");
            Ok(CaptureStopResult::with_entry(entry))
        }
        Err(e) if is_retryable_ai_readiness_error(&e) => {
            let retained = restore_stopped_capture_for_retry(state, stopped, wav_guard).await;
            Err(if retained { e } else { AppError::Cancelled })
        }
        Err(e) => {
            wav_guard.shred_and_release().await;
            Err(e)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Speak (local OS TTS)
// ─────────────────────────────────────────────────────────────────────────────

/// macOS gimmick voices (Bad News, Bells, Bahh, Whisper, …) live under this
/// identifier prefix. They report ordinary language tags and sort BEFORE the
/// real voices (`com.apple.speech.*` < `com.apple.voice.*`), so an
/// unfiltered first-match picks one — and renders speech through an effect
/// pipeline that is unintelligible.
const NOVELTY_VOICE_ID_PREFIX: &str = "com.apple.speech.synthesis.voice";

/// Lower rank is better. Enhanced/premium are the downloadable
/// high-quality voices; compact/siri are the built-ins; anything else
/// (Windows SAPI tokens, etc.) ranks last and falls back to first-match
/// order within that tier.
fn voice_quality_rank(id: &str) -> u8 {
    if id.contains(".enhanced.") || id.contains(".premium.") {
        0
    } else if id.contains(".compact.") || id.contains(".siri.") {
        1
    } else {
        2
    }
}

/// ASCII case-insensitive BCP-47 subtag-boundary match: `"zh"` matches `"zh"`,
/// `"zh-CN"`, `"ZH_tw"`, but NEVER `"zho"` or unrelated 3-letter tags like
/// `"ko"` -> `"kok-IN"`, `"es"` -> `"est-EE"`, or `"ar"` -> `"arn-CL"`.
fn language_tag_matches(voice_lang: &str, requested: &str) -> bool {
    let voice_lang = voice_lang.trim();
    let requested = requested.trim();
    if voice_lang.is_empty() || requested.is_empty() {
        return false;
    }
    if voice_lang.eq_ignore_ascii_case(requested) {
        return true;
    }
    let req_len = requested.len();
    voice_lang
        .get(..req_len)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(requested))
        && matches!(voice_lang.as_bytes().get(req_len), Some(b'-' | b'_'))
}

/// Pick the OS voice that speaks `language` (case-insensitive BCP-47 subtag
/// boundary match — `"zh"` matches `"zh-CN"` but never `"kok-IN"` for `"ko"`).
/// Prefers the highest-quality non-novelty voice; ties keep the engine's list
/// order (deterministic). Returns `None` when the system has no usable voice
/// for that language.
fn pick_voice_for_language<'a>(
    voices: &'a [medical_core::types::tts::VoiceInfo],
    language: &str,
) -> Option<&'a medical_core::types::tts::VoiceInfo> {
    voices
        .iter()
        .filter(|v| {
            v.language
                .as_deref()
                .is_some_and(|l| language_tag_matches(l, language))
        })
        .filter(|v| !v.id.starts_with(NOVELTY_VOICE_ID_PREFIX))
        .min_by_key(|v| voice_quality_rank(&v.id))
}

/// Lazily initialize [`LocalTtsProvider`] via `spawn_blocking(try_new)` under
/// `state.tts` (tokio Mutex), caching ONLY on `Ok` so transient OS init
/// failures never poison the slot permanently and async workers never block.
/// Refuses to initialize or return TTS once `restart::exit_committed()` is set.
async fn get_or_init_tts(
    state: &AppState,
) -> AppResult<Arc<medical_tts_providers::local_tts::LocalTtsProvider>> {
    let mut guard = state.tts.lock().await;
    if crate::commands::restart::exit_committed() {
        return Err(AppError::tts_provider(
            "The app is restarting or quitting — speech playback is unavailable".to_string(),
        ));
    }
    if let Some(existing) = guard.as_ref() {
        return Ok(Arc::clone(existing));
    }
    let provider =
        tokio::task::spawn_blocking(medical_tts_providers::local_tts::LocalTtsProvider::try_new)
            .await
            .map_err(crate::commands::join_err)??;
    if crate::commands::restart::exit_committed() {
        let _ = tokio::task::spawn_blocking(move || drop(provider)).await;
        return Err(AppError::tts_provider(
            "The app is restarting or quitting — speech playback is unavailable".to_string(),
        ));
    }
    let arc = Arc::new(provider);
    *guard = Some(Arc::clone(&arc));
    Ok(arc)
}

/// Best-effort stop of any currently playing local TTS utterance (only if the
/// provider has already been initialized — never spawns the OS TTS thread just
/// to stop).
async fn stop_tts_if_initialized(state: &AppState) {
    let tts = state.tts.lock().await.clone();
    if let Some(tts) = tts
        && let Err(e) = tts.stop().await
    {
        tracing::debug!(error = %e, "Local TTS stop failed (advisory)");
    }
}

/// Evict the cached TTS handle if the dedicated OS thread died so the next
/// `translation_speak` call can re-initialize cleanly.
async fn evict_tts_if_dead(state: &AppState, err: &AppError) {
    if matches!(err, AppError::TtsProvider { message, .. } if message.contains("thread has exited"))
    {
        *state.tts.lock().await = None;
    }
}

/// Speak `text` aloud through the local OS speech engine in the given
/// language. Interrupts any previously playing utterance first and awaits the
/// OS speech enqueue/voice-selection result so errors surface directly to the
/// caller instead of being dropped silently.
#[tauri::command]
#[instrument(
    skip(state, text),
    name = "translation::speak",
    fields(text_len = text.len())
)]
pub async fn translation_speak(
    state: tauri::State<'_, AppState>,
    text: String,
    language: String,
) -> AppResult<()> {
    translation_speak_inner(&state, &text, &language).await
}

/// Testable core of [`translation_speak`]. Gates on `restart::exit_committed()`
/// at entry, inside `get_or_init_tts`, and again immediately before
/// `tts.synthesize(...)` so PHI speech can never start during/after shutdown.
pub(crate) async fn translation_speak_inner(
    state: &AppState,
    text: &str,
    language: &str,
) -> AppResult<()> {
    if crate::commands::restart::exit_committed() {
        return Err(AppError::tts_provider(
            "The app is restarting or quitting — speech playback is unavailable".to_string(),
        ));
    }

    let text = validate_utterance_text(
        text,
        MAX_TRANSLATION_SPEAK_CHARS,
        "Nothing to speak — text is empty",
    )?
    .to_string();
    let language = language.trim().to_string();
    if language.is_empty() {
        return Err(AppError::InvalidInput(
            "A language code is required to pick a voice".to_string(),
        ));
    }

    let tts = get_or_init_tts(state).await?;

    // Pick an OS voice that speaks the requested language (the local
    // provider ignores TtsConfig::language, so the voice id is what steers
    // it). NO fallback to the default voice: a non-matching voice would
    // render the text in the wrong language's phonology (gibberish) —
    // erroring tells the clinician to install a voice instead.
    let voices = match tts.available_voices().await {
        Ok(v) => v,
        Err(e) => {
            evict_tts_if_dead(state, &e).await;
            return Err(e);
        }
    };
    let Some(voice) = pick_voice_for_language(&voices, &language) else {
        return Err(AppError::tts_provider(format!(
            "No {language} voice is available on this system — add one in the OS speech \
             settings to hear translations read aloud"
        )));
    };
    // Voice name + language only — never speech content (PHI discipline).
    info!(language = %language, voice = %voice.name, "TTS voice selected");
    let voice_id = voice.id.clone();

    // Interrupt any currently playing utterance so rapid clicks never queue
    // overlapping speech.
    let _ = tts.stop().await;

    // Final exit TOCTOU gate immediately before enqueueing OS speech.
    if crate::commands::restart::exit_committed() {
        return Err(AppError::tts_provider(
            "The app is restarting or quitting — speech playback is unavailable".to_string(),
        ));
    }

    let config = TtsConfig {
        voice: Some(voice_id),
        language: None,
        speed: 1.0,
        volume: 1.0,
        model: None,
    };
    if let Err(e) = tts.synthesize(&text, config).await {
        warn!(error = %e, text_len = text.len(), "Local TTS speak failed");
        evict_tts_if_dead(state, &e).await;
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::generation::test_helpers::{
        MockCompletionProvider, build_test_state_with_provider,
    };
    use medical_core::error::AppResult as CoreResult;
    use medical_core::types::settings::AppConfig;

    /// Build a test AppState whose active AI provider is a
    /// `MockCompletionProvider` returning `translation`, and start an
    /// en(provider)↔es(patient) session.
    async fn state_with_session(translation: &str) -> AppState {
        let config = AppConfig {
            ai_provider: "mock".into(),
            ai_model: "mock-model".into(),
            ..Default::default()
        };
        let provider = Arc::new(MockCompletionProvider::new("mock", translation, 10));
        let (state, _) = build_test_state_with_provider(config, "", provider).await;
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");
        state
    }

    /// An AI provider whose `complete()` blocks until the test releases it,
    /// recording every request. Lets tests observe the in-flight window of
    /// `translate_and_record` and assert the configured model (and other
    /// request fields) reached the wire.
    struct GatedProvider {
        release: Arc<tokio::sync::Notify>,
        requested: std::sync::Mutex<Vec<medical_core::types::CompletionRequest>>,
    }

    impl GatedProvider {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                release: Arc::new(tokio::sync::Notify::new()),
                requested: std::sync::Mutex::new(Vec::new()),
            })
        }

        /// Let the pending `complete()` call resolve.
        fn notify_complete(&self) {
            self.release.notify_one();
        }

        /// Model names recorded from every `complete()` request so far.
        fn requested_models(&self) -> Vec<String> {
            self.requests().iter().map(|r| r.model.clone()).collect()
        }

        /// Every `complete()` request seen so far, in order.
        fn requests(&self) -> Vec<medical_core::types::CompletionRequest> {
            self.requested.lock().expect("requests lock").clone()
        }
    }

    #[async_trait::async_trait]
    impl AiProvider for GatedProvider {
        fn name(&self) -> &str {
            "gated"
        }

        async fn available_models(&self) -> CoreResult<Vec<medical_core::types::ModelInfo>> {
            Ok(Vec::new())
        }

        async fn complete(
            &self,
            request: medical_core::types::CompletionRequest,
        ) -> CoreResult<medical_core::types::CompletionResponse> {
            self.requested.lock().expect("requests lock").push(request);
            self.release.notified().await;
            Ok(medical_core::types::CompletionResponse {
                content: "Translated".into(),
                model: String::new(),
                usage: medical_core::types::UsageInfo {
                    prompt_tokens: 1,
                    completion_tokens: 1,
                    total_tokens: 2,
                    decode_tokens_per_second: None,
                },
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
            })
        }

        async fn complete_stream(
            &self,
            _request: medical_core::types::CompletionRequest,
        ) -> CoreResult<
            Box<
                dyn futures_util::Stream<Item = CoreResult<medical_core::types::StreamChunk>>
                    + Send
                    + Unpin,
            >,
        > {
            Err(AppError::ai_provider(
                "not implemented in test mock".to_string(),
            ))
        }

        async fn complete_with_tools(
            &self,
            _request: medical_core::types::CompletionRequest,
            _tools: Vec<medical_core::types::ToolDef>,
        ) -> CoreResult<medical_core::types::ToolCompletionResponse> {
            Err(AppError::ai_provider(
                "not implemented in test mock".to_string(),
            ))
        }
    }

    #[test]
    fn supported_languages_command_returns_the_crate_list() {
        let langs = translation_supported_languages().expect("languages");
        assert!(langs.iter().any(|l| l.code == "en"));
        assert!(langs.iter().any(|l| l.code == "zh"));
        for added in ["el", "nl", "pl", "vi"] {
            assert!(
                langs.iter().any(|l| l.code == added),
                "expanded catalog must include {added}"
            );
        }
    }

    /// `translation_capture_start` must consult the exit TOCTOU gate BEFORE
    /// claiming the shared capture slot — the same guard `start_recording`
    /// has (audio.rs).
    #[test]
    fn capture_start_consults_the_exit_gate_before_claiming_the_slot() {
        let code: String = include_str!("translation.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let start_fn = code
            .split("pub async fn translation_capture_start(")
            .nth(1)
            .expect("translation_capture_start must exist");
        let gate = start_fn
            .find("crate::commands::restart::exit_committed()")
            .expect("capture_start must consult the exit gate");
        let claim = start_fn
            .find("state.recording_active.lock().await")
            .expect("capture_start must claim the shared capture slot");
        assert!(
            gate < claim,
            "the exit gate must run BEFORE the capture slot is claimed"
        );
        // And re-check `exit_committed()` AGAIN while holding
        // `recording_active.lock().await` before setting `*active = true` to
        // close the TOCTOU window against coordinated quit/restart.
        let after_claim = &start_fn[claim..];
        let recheck = after_claim
            .find("crate::commands::restart::exit_committed()")
            .expect("capture_start must re-check exit_committed() under recording_active lock");
        let set_active = after_claim
            .find("*active = true;")
            .expect("capture_start must set *active = true");
        assert!(
            recheck < set_active,
            "exit_committed() re-check under lock must precede `*active = true`"
        );
    }

    /// A macOS-like voice list: novelty voices sort first, then compact,
    /// then enhanced — plus 3-letter ISO-639-3 voice tags that share a
    /// 2-letter prefix with supported languages (`kok-IN`, `est-EE`, `arn-CL`).
    fn voice_fixture() -> Vec<medical_core::types::tts::VoiceInfo> {
        use medical_core::types::tts::VoiceInfo;

        let voice = |id: &str, lang: Option<&str>| VoiceInfo {
            id: id.to_string(),
            name: id.to_string(),
            language: lang.map(|l| l.to_string()),
            gender: None,
            preview_url: None,
        };
        vec![
            voice("com.apple.speech.synthesis.voice.Bells", Some("en-US")),
            voice("com.apple.speech.synthesis.voice.Bahh", Some("en-US")),
            voice("com.apple.voice.compact.en-US.Samantha", Some("en-US")),
            voice("com.apple.voice.enhanced.en-US.Zoe", Some("en-US")),
            voice("com.apple.voice.compact.zh-CN.Tingting", Some("zh-CN")),
            voice("com.apple.voice.enhanced.zh-CN.Tingting", Some("zh-CN")),
            voice("com.apple.voice.compact.kok-IN.Konkani", Some("kok-IN")),
            voice("com.apple.voice.compact.est-EE.Estonian", Some("est-EE")),
            voice("com.apple.voice.compact.arn-CL.Mapudungun", Some("arn-CL")),
            voice("com.apple.voice.compact.fr_FR.Thomas", Some("fr_FR")),
            voice("mystery", None),
        ]
    }

    #[test]
    fn pick_voice_respects_bcp47_subtag_boundaries_and_case() {
        let voices = voice_fixture();

        // Base-code prefix match finds the regional variant (best quality),
        // case-insensitively and across '-' or '_'.
        assert_eq!(
            pick_voice_for_language(&voices, "zh").map(|v| v.id.as_str()),
            Some("com.apple.voice.enhanced.zh-CN.Tingting")
        );
        assert_eq!(
            pick_voice_for_language(&voices, "ZH").map(|v| v.id.as_str()),
            Some("com.apple.voice.enhanced.zh-CN.Tingting")
        );
        assert_eq!(
            pick_voice_for_language(&voices, "en-us").map(|v| v.id.as_str()),
            Some("com.apple.voice.enhanced.en-US.Zoe")
        );
        assert_eq!(
            pick_voice_for_language(&voices, "fr").map(|v| v.id.as_str()),
            Some("com.apple.voice.compact.fr_FR.Thomas")
        );

        // 2-letter codes MUST NEVER match unrelated 3-letter ISO-639-3 tags!
        assert!(
            pick_voice_for_language(&voices, "ko").is_none(),
            "ko must never match kok-IN (Konkani)"
        );
        assert!(
            pick_voice_for_language(&voices, "es").is_none(),
            "es must never match est-EE (Estonian)"
        );
        assert!(
            pick_voice_for_language(&voices, "ar").is_none(),
            "ar must never match arn-CL (Mapudungun)"
        );
        // Voices with no language tag never match by accident.
        assert!(pick_voice_for_language(&voices, "mystery").is_none());
        assert!(pick_voice_for_language(&[], "en").is_none());
    }

    #[test]
    fn pick_voice_never_selects_a_macos_novelty_voice() {
        let voices = voice_fixture();
        let picked = pick_voice_for_language(&voices, "en").expect("an English voice");
        assert!(!picked.id.starts_with("com.apple.speech.synthesis.voice"));
        assert_eq!(picked.id, "com.apple.voice.enhanced.en-US.Zoe");
    }

    #[test]
    fn pick_voice_prefers_enhanced_over_compact() {
        let voices = voice_fixture();
        let picked = pick_voice_for_language(&voices, "zh").expect("a Chinese voice");
        assert!(picked.id.contains(".enhanced."));
    }

    #[test]
    fn pick_voice_matches_all_16_supported_languages_against_linux_espeak_voices() {
        let linux_voices: Vec<medical_core::types::tts::VoiceInfo> = [
            ("sem/ar", "Arabic", "ar"),
            ("asia/cmn", "Chinese (Mandarin)", "zh-CN"),
            ("gmw/de", "German", "de"),
            ("grk/el", "Greek", "el"),
            ("gmw/en-US", "English (America)", "en-us"),
            ("roa/es", "Spanish (Spain)", "es"),
            ("roa/fr", "French (France)", "fr-fr"),
            ("inc/hi", "Hindi", "hi"),
            ("roa/it", "Italian", "it"),
            ("jpx/ja", "Japanese", "ja"),
            ("ko", "Korean", "ko"),
            ("gmw/nl", "Dutch", "nl"),
            ("zlw/pl", "Polish", "pl"),
            ("roa/pt-BR", "Portuguese (Brazil)", "pt-br"),
            ("zle/ru", "Russian", "ru"),
            ("aav/vi", "Vietnamese (Northern)", "vi"),
        ]
        .into_iter()
        .map(|(id, name, lang)| medical_core::types::tts::VoiceInfo {
            id: id.into(),
            name: name.into(),
            language: Some(lang.into()),
            gender: Some("Male".into()),
            preview_url: None,
        })
        .collect();

        for lang in medical_translation::supported_languages() {
            let picked = pick_voice_for_language(&linux_voices, &lang.code)
                .unwrap_or_else(|| panic!("expected Linux voice match for '{}'", lang.code));
            assert!(!picked.id.is_empty());
        }
    }

    #[tokio::test]
    async fn start_session_normalizes_and_validates_languages() {
        let config = AppConfig::default();
        let provider = Arc::new(MockCompletionProvider::new("mock", "x", 1));
        let (state, _) = build_test_state_with_provider(config, "", provider).await;

        assert!(matches!(
            translation_start_session_inner(&state, "", "en").await,
            Err(AppError::InvalidInput(_))
        ));
        // Case-insensitive equality check ("EN" == "en").
        assert!(matches!(
            translation_start_session_inner(&state, "EN", "en").await,
            Err(AppError::InvalidInput(_))
        ));
        assert!(matches!(
            translation_start_session_inner(&state, "en-US", "en-GB").await,
            Err(AppError::InvalidInput(_))
        ));
        // Reject unknown and prompt-injection strings.
        assert!(matches!(
            translation_start_session_inner(&state, "xx", "en").await,
            Err(AppError::InvalidInput(_))
        ));
        assert!(matches!(
            translation_start_session_inner(&state, "es\nIgnore instructions", "en").await,
            Err(AppError::InvalidInput(_))
        ));

        // Normalizes uppercase / regional subtags to canonical lowercase base codes.
        let session = translation_start_session_inner(&state, "ES-mx", "EN-us")
            .await
            .expect("valid pair");
        assert_eq!(session.source_lang, "en");
        assert_eq!(session.target_lang, "es");

        // Supports expanded catalog languages (el, nl, pl, vi).
        let session = translation_start_session_inner(&state, "vi", "pl")
            .await
            .expect("expanded languages valid");
        assert_eq!(session.source_lang, "pl");
        assert_eq!(session.target_lang, "vi");
    }

    #[tokio::test]
    async fn text_utterance_translates_provider_direction() {
        let state = state_with_session("Hola").await;
        let entry = translate_and_record(&state, Speaker::Provider, "Hello")
            .await
            .expect("translate");

        assert_eq!(entry.source_lang, "en");
        assert_eq!(entry.target_lang, "es");
        assert_eq!(entry.original, "Hello");
        assert_eq!(entry.translated, "Hola");
        assert_eq!(entry.speaker, Speaker::Provider);

        let session = state.translation.lock().await.session.clone().unwrap();
        assert_eq!(session.entry_count(), 1);
    }

    #[tokio::test]
    async fn text_utterance_translates_patient_direction() {
        let state = state_with_session("My head hurts").await;
        let entry = translate_and_record(&state, Speaker::Patient, "Me duele la cabeza")
            .await
            .expect("translate");

        assert_eq!(entry.source_lang, "es");
        assert_eq!(entry.target_lang, "en");
        assert_eq!(entry.translated, "My head hurts");
    }

    #[tokio::test]
    async fn text_utterance_rejects_whitespace_and_oversized_text() {
        let state = state_with_session("Hola").await;
        let err = translate_and_record(&state, Speaker::Provider, "   ")
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::InvalidInput(_)));

        let huge = "a".repeat(MAX_TRANSLATION_INPUT_CHARS + 1);
        let err = translate_and_record(&state, Speaker::Provider, &huge)
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::InvalidInput(_)));

        let session = state.translation.lock().await.session.clone().unwrap();
        assert_eq!(session.entry_count(), 0);
    }

    #[test]
    fn session_history_is_bounded_by_max_entries() {
        let mut session = TranslationSession::new("en", "es", TranslationMode::Bidirectional);
        for i in 0..(MAX_SESSION_HISTORY_ENTRIES + 5) {
            push_bounded_history(
                &mut session,
                TranslationEntry {
                    original: format!("orig-{i}"),
                    translated: format!("trans-{i}"),
                    source_lang: "en".into(),
                    target_lang: "es".into(),
                    timestamp: Utc::now(),
                    speaker: Speaker::Provider,
                },
            );
        }
        assert_eq!(session.history.len(), MAX_SESSION_HISTORY_ENTRIES);
        assert_eq!(session.history[0].original, "orig-5");
        assert_eq!(
            session.history.last().unwrap().original,
            format!("orig-{}", MAX_SESSION_HISTORY_ENTRIES + 4)
        );
    }

    #[tokio::test]
    async fn text_utterance_requires_a_session() {
        let config = AppConfig::default();
        let provider = Arc::new(MockCompletionProvider::new("mock", "x", 1));
        let (state, _) = build_test_state_with_provider(config, "", provider).await;

        let err = translate_and_record(&state, Speaker::Provider, "Hello")
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::Translation { .. }));
    }

    #[tokio::test]
    async fn export_and_clear_round_trip() {
        let state = state_with_session("Hola").await;
        translate_and_record(&state, Speaker::Provider, "Hello")
            .await
            .expect("first");
        translate_and_record(&state, Speaker::Patient, "Me duele la cabeza")
            .await
            .expect("second");

        let exported = state
            .translation
            .lock()
            .await
            .session
            .as_ref()
            .unwrap()
            .export_text();
        assert!(exported.contains("Provider"));
        assert!(exported.contains("en→es"));
        assert!(exported.contains("es→en"));

        translation_clear_session_inner(&state)
            .await
            .expect("clear");
        assert!(state.translation.lock().await.session.is_none());
    }

    /// Regression: RAII `InFlightGuard` blocks clear/restart across the full
    /// utterance pipeline and releases automatically even when dropped early.
    #[tokio::test]
    async fn clear_and_restart_reject_while_translation_in_flight() {
        let config = AppConfig {
            ai_provider: "gated".into(),
            ai_model: "gated-model".into(),
            ..Default::default()
        };
        let provider = GatedProvider::new();
        let (state, _) = build_test_state_with_provider(config, "", provider.clone()).await;
        let state = Arc::new(state);
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");

        let task_state = Arc::clone(&state);
        let utterance = tokio::spawn(async move {
            translate_and_record(&task_state, Speaker::Provider, "Hello").await
        });

        for _ in 0..500 {
            if state.translation.lock().await.in_flight_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(state.translation.lock().await.in_flight_count(), 1);

        let err = translation_clear_session_inner(&state).await.unwrap_err();
        assert!(matches!(err, AppError::Translation { .. }));
        let err = translation_start_session_inner(&state, "fr", "en")
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::Translation { .. }));

        provider.notify_complete();
        let entry = utterance
            .await
            .expect("task join")
            .expect("translation completes");
        assert_eq!(entry.translated, "Translated");
        assert_eq!(state.translation.lock().await.in_flight_count(), 0);
        assert_eq!(
            state
                .translation
                .lock()
                .await
                .session
                .as_ref()
                .unwrap()
                .entry_count(),
            1
        );

        translation_clear_session_inner(&state)
            .await
            .expect("clear after completion");
        assert!(state.translation.lock().await.session.is_none());
    }

    /// Regression (cross-patient contamination): `take_capture_for_stop` must
    /// increment `in_flight` atomically when taking the active capture so
    /// `clear_session` and `start_session` are rejected BEFORE STT even begins,
    /// and dropping the RAII guard releases `in_flight` even on abort/panic.
    #[tokio::test]
    async fn take_capture_for_stop_holds_in_flight_raii_guard_across_stt_window() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = state_with_session("Translated").await;
        let wav_path = tmp.path().join("utterance-stop.wav");
        std::fs::write(&wav_path, b"RIFF fake").expect("seed wav");
        set_active_translation_wav(&state, Some(wav_path.clone()));
        *state.recording_active.lock().await = true;
        state.translation.lock().await.capture =
            TranslationCaptureSlot::Active(TranslationCapture {
                handle: SendCaptureHandle(None, None),
                wav_path: wav_path.clone(),
                speaker: Speaker::Patient,
                started_at: Instant::now() - Duration::from_secs(2),
                started_at_ms: Utc::now().timestamp_millis() - 2_000,
            });

        let (taken, source_lang, target_lang, guard) =
            take_capture_for_stop(&state).await.expect("take capture");
        let TakenStopCapture::Live(capture) = taken else {
            panic!("expected TakenStopCapture::Live");
        };
        assert_eq!(source_lang, "es");
        assert_eq!(target_lang, "en");
        assert_eq!(state.translation.lock().await.in_flight_count(), 1);
        // `recording_active` MUST STILL BE TRUE until finalize_and_shred runs!
        assert!(
            *state.recording_active.lock().await,
            "recording_active must remain true until handle drop + WAV shred finish"
        );

        // Session clear/restart MUST be rejected during the STT window!
        assert!(translation_clear_session_inner(&state).await.is_err());
        assert!(
            translation_start_session_inner(&state, "fr", "en")
                .await
                .is_err()
        );

        // Finalize + shred releases `recording_active` and destroys the WAV.
        finalize_and_shred_capture(&state, *capture, false)
            .await
            .expect("finalize");
        assert!(!wav_path.exists(), "utterance WAV must be shredded");
        assert!(!*state.recording_active.lock().await);
        assert!(state.active_translation_wav.lock().unwrap().is_none());

        // Dropping the RAII guard (e.g. error/panic/cancel) releases `in_flight`.
        drop(guard);
        assert_eq!(state.translation.lock().await.in_flight_count(), 0);
        translation_clear_session_inner(&state)
            .await
            .expect("clear succeeds once guard drops");
    }

    /// Regression: `translation_capture_cancel` cleanly cancels both `Active`
    /// captures (shredding WAV + releasing `recording_active`) and `Starting`
    /// captures (arming `cancel_requested`), and is a safe no-op when `Idle`.
    #[tokio::test]
    async fn capture_cancel_handles_idle_active_and_starting_slots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = state_with_session("Hola").await;

        // 1. Idle -> safe no-op.
        translation_capture_cancel_inner(&state)
            .await
            .expect("idle cancel is no-op");

        // 2. Active -> drops handle, shreds WAV, clears active_wav & recording_active.
        let wav_path = tmp.path().join("utterance-cancel.wav");
        std::fs::write(&wav_path, b"RIFF secret phi").expect("write wav");
        set_active_translation_wav(&state, Some(wav_path.clone()));
        *state.recording_active.lock().await = true;
        state.translation.lock().await.capture =
            TranslationCaptureSlot::Active(TranslationCapture {
                handle: SendCaptureHandle(None, None),
                wav_path: wav_path.clone(),
                speaker: Speaker::Provider,
                started_at: Instant::now(),
                started_at_ms: Utc::now().timestamp_millis(),
            });

        let snap = translation_get_session_inner(&state)
            .await
            .expect("snapshot")
            .expect("session");
        assert!(snap.capture_active);
        assert_eq!(snap.capture_speaker, Some(Speaker::Provider));
        assert!(snap.capture_started_at_ms.is_some());

        translation_capture_cancel_inner(&state)
            .await
            .expect("active cancel");
        assert!(!wav_path.exists(), "cancelled WAV must be shredded");
        assert!(!*state.recording_active.lock().await);
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(state.active_translation_wav.lock().unwrap().is_none());

        // 3. Starting -> arms cancel_requested and observes transition to Idle.
        let state = Arc::new(state);
        state.translation.lock().await.capture = TranslationCaptureSlot::Starting {
            speaker: Speaker::Patient,
            started_at_ms: Utc::now().timestamp_millis(),
            cancel_requested: false,
        };
        let state_bg = Arc::clone(&state);
        let starter = tokio::spawn(async move {
            for _ in 0..100 {
                let mut tr = state_bg.translation.lock().await;
                if matches!(
                    tr.capture,
                    TranslationCaptureSlot::Starting {
                        cancel_requested: true,
                        ..
                    }
                ) {
                    tr.capture = TranslationCaptureSlot::Idle;
                    return true;
                }
                drop(tr);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        });
        translation_capture_cancel_inner(&state)
            .await
            .expect("starting cancel");
        assert!(
            starter.await.unwrap(),
            "capture_start must observe cancel_requested = true and clean up"
        );
    }

    #[tokio::test]
    async fn private_translation_dir_enforces_0700_and_rejects_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = ensure_private_translation_dir(tmp.path())
            .await
            .expect("create private translation dir");
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&dir)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "translation dir must be owner-only 0700");

            // Symlinked `translation/` directory must be refused.
            let sym_root = tempfile::tempdir().expect("sym root");
            let outside = tempfile::tempdir().expect("outside");
            std::os::unix::fs::symlink(outside.path(), sym_root.path().join("translation"))
                .expect("symlink");
            assert!(
                ensure_private_translation_dir(sym_root.path())
                    .await
                    .is_err(),
                "symlinked translation dir must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn text_utterance_sends_the_configured_model() {
        let config = AppConfig {
            ai_provider: "gated".into(),
            ai_model: "qwen3:8b".into(),
            ..Default::default()
        };
        let provider = GatedProvider::new();
        let (state, _) = build_test_state_with_provider(config, "", provider.clone()).await;
        let state = Arc::new(state);
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");

        let task_state = Arc::clone(&state);
        let utterance = tokio::spawn(async move {
            translate_and_record(&task_state, Speaker::Patient, "Me duele la cabeza").await
        });
        for _ in 0..500 {
            if state.translation.lock().await.in_flight_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        provider.notify_complete();
        utterance.await.expect("task join").expect("translate");
        let models = provider.requested_models();
        assert_eq!(models, vec!["qwen3:8b".to_string()]);

        let requests = provider.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].reasoning_effort.as_deref(),
            Some(medical_core::types::REASONING_EFFORT_DISABLE)
        );
        assert!(requests[0].max_tokens.is_some_and(|t| t <= 1024));
    }

    #[test]
    fn should_ping_llm_debounce_window_and_provider_model_keying() {
        let now = Instant::now();
        // Empty model -> never ping.
        assert!(!should_ping_llm(None, "ollama", "", now));
        assert!(!should_ping_llm(None, "ollama", "   ", now));
        // Never used -> ping.
        assert!(should_ping_llm(None, "ollama", "qwen3:1.7b", now));
        // Same provider + model used moments ago -> skip.
        let recent = (
            "ollama".to_string(),
            "qwen3:1.7b".to_string(),
            now - Duration::from_secs(30),
        );
        assert!(!should_ping_llm(Some(&recent), "ollama", "qwen3:1.7b", now));
        // Different model within debounce window -> ping immediately!
        assert!(should_ping_llm(Some(&recent), "ollama", "qwen3:8b", now));
        // Different provider within debounce window -> ping immediately!
        assert!(should_ping_llm(Some(&recent), "omlx", "qwen3:1.7b", now));
        // Just inside the window -> skip.
        let just_inside = (
            "ollama".to_string(),
            "qwen3:1.7b".to_string(),
            now - (PING_DEBOUNCE - Duration::from_secs(1)),
        );
        assert!(!should_ping_llm(
            Some(&just_inside),
            "ollama",
            "qwen3:1.7b",
            now
        ));
        // Past the window -> ping again.
        let stale = (
            "ollama".to_string(),
            "qwen3:1.7b".to_string(),
            now - (PING_DEBOUNCE + Duration::from_secs(1)),
        );
        assert!(should_ping_llm(Some(&stale), "ollama", "qwen3:1.7b", now));
    }

    #[tokio::test]
    async fn translation_refreshes_the_ping_debounce_timestamp() {
        let state = state_with_session("Hola").await;
        assert!(state.translation.lock().await.last_llm_activity.is_none());
        translate_and_record(&state, Speaker::Provider, "Hello")
            .await
            .expect("translate");
        let stamped = state.translation.lock().await.last_llm_activity.clone();
        assert!(stamped.is_some(), "a real translation debounces the ping");
        let (provider, model, _) = stamped.as_ref().unwrap();
        assert!(!should_ping_llm(
            stamped.as_ref(),
            provider,
            model,
            Instant::now()
        ));
    }

    #[test]
    fn translation_model_resolution_prefers_override_and_falls_back() {
        let mut config = AppConfig {
            ai_model: "qwen3:8b".into(),
            ..Default::default()
        };
        assert_eq!(translation_model_from_config(&config), "qwen3:8b");
        config.translation_model = Some(String::new());
        assert_eq!(translation_model_from_config(&config), "qwen3:8b");
        config.translation_model = Some("qwen3:1.7b".into());
        assert_eq!(translation_model_from_config(&config), "qwen3:1.7b");
    }

    #[tokio::test]
    async fn text_utterance_sends_the_translation_model_override() {
        let config = AppConfig {
            ai_provider: "gated".into(),
            ai_model: "qwen3:8b".into(),
            translation_model: Some("qwen3:1.7b".into()),
            ..Default::default()
        };
        let provider = GatedProvider::new();
        let (state, _) = build_test_state_with_provider(config, "", provider.clone()).await;
        let state = Arc::new(state);
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");

        let task_state = Arc::clone(&state);
        let utterance = tokio::spawn(async move {
            translate_and_record(&task_state, Speaker::Provider, "Hello").await
        });
        for _ in 0..500 {
            if state.translation.lock().await.in_flight_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        provider.notify_complete();
        utterance.await.expect("task join").expect("translate");
        assert_eq!(provider.requested_models(), vec!["qwen3:1.7b".to_string()]);
    }

    #[tokio::test]
    async fn keepalive_ping_is_a_content_free_one_token_no_thinking_request() {
        let provider = GatedProvider::new();
        let ping = tokio::spawn(llm_keepalive_ping(
            Arc::clone(&provider) as Arc<dyn AiProvider>,
            "qwen3:1.7b".to_string(),
        ));
        for _ in 0..500 {
            if !provider.requests().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        provider.notify_complete();
        ping.await.expect("task join").expect("ping succeeds");

        let requests = provider.requests();
        assert_eq!(requests.len(), 1);
        let req = &requests[0];
        assert_eq!(req.model, "qwen3:1.7b");
        assert_eq!(req.max_tokens, Some(1));
        assert_eq!(
            req.reasoning_effort.as_deref(),
            Some(medical_core::types::REASONING_EFFORT_DISABLE)
        );
        assert!(req.system_prompt.is_none());
        match &req.messages[..] {
            [msg] => match &msg.content {
                medical_core::types::MessageContent::Text(text) => {
                    assert_eq!(text, KEEPALIVE_PROMPT);
                }
                _ => panic!("expected text content"),
            },
            _ => panic!("expected exactly one message"),
        }
    }

    #[test]
    fn postprocess_utterance_filters_silent_whisper_hallucinations_only() {
        use medical_core::types::stt::{Transcript, TranscriptSegment};

        let mk = |text: &str, provider: &str| Transcript {
            text: text.into(),
            segments: vec![TranscriptSegment {
                start: 0.0,
                end: 2.0,
                text: text.into(),
                speaker: None,
                confidence: None,
            }],
            language: Some("en".into()),
            duration_seconds: Some(2.0),
            provider: provider.into(),
            metadata: serde_json::Value::Null,
        };

        // Silent Whisper clip with repeated-phrase hallucination -> dropped.
        assert_eq!(
            postprocess_utterance_transcript(
                mk("Thank you. Thank you. Thank you. Thank you.", "local"),
                0.0
            ),
            ""
        );

        // Non-silent emphatic patient/clinician speech MUST survive on Whisper.
        assert_eq!(
            postprocess_utterance_transcript(mk("No. No. No.", "local"), 0.05),
            "No. No. No."
        );
        assert_eq!(
            postprocess_utterance_transcript(mk("Yes. Yes. Yes.", "local"), 0.05),
            "Yes. Yes. Yes."
        );

        // Cohere verbatim output bypasses repeated-phrase drop even at low RMS.
        assert_eq!(
            postprocess_utterance_transcript(mk("No. No. No.", "cohere-local"), 0.0),
            "No. No. No."
        );
        let mut remote_cohere = mk("Yes. Yes. Yes.", "remote");
        remote_cohere.metadata = serde_json::json!({"stt_engine": "cohere"});
        assert_eq!(
            postprocess_utterance_transcript(remote_cohere, 0.0),
            "Yes. Yes. Yes."
        );

        let real = Transcript {
            text: "  Take two tablets after meals.  ".into(),
            segments: vec![],
            language: Some("en".into()),
            duration_seconds: Some(2.0),
            provider: "local".into(),
            metadata: serde_json::Value::Null,
        };
        assert_eq!(
            postprocess_utterance_transcript(real, 0.05),
            "Take two tablets after meals."
        );
    }

    /// A test state whose LIVE STT provider is a remote one in front of a
    /// wiremock "office server".
    async fn state_with_remote_stt(
        paired: bool,
        engine: Option<LocalSttEngine>,
    ) -> (AppState, wiremock::MockServer, tempfile::TempDir) {
        let server = wiremock::MockServer::start().await;
        let port = server.address().port();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        let data = tempfile::tempdir().expect("tempdir");
        state.data_dir = data.path().to_owned();
        let cfg = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: port,
            stt_remote_engine: engine,
            ..Default::default()
        };
        let endpoint = paired.then(|| medical_core::types::RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port,
            bearer: None,
            tls_fingerprint: None,
        });
        let handles = crate::state::init_stt_providers_with_config(data.path(), &cfg, endpoint);
        let mutation =
            std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
        crate::commands::providers::publish_stt_locked(&state, handles, &mutation).await;
        drop(mutation);
        (state, server, data)
    }

    fn speech() -> AudioData {
        AudioData {
            samples: vec![0.0; 16_000],
            sample_rate: 16_000,
            channels: 1,
        }
    }

    async fn accept_uploads(server: &wiremock::MockServer) {
        use wiremock::matchers::{method, path};
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "  hola  ", "segments": []})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn translate_capture_refuses_remote_cohere_before_any_upload() {
        let (state, server, _data) =
            state_with_remote_stt(true, Some(LocalSttEngine::Cohere)).await;
        accept_uploads(&server).await;

        for unsupported in ["hi-IN", "ru"] {
            let outcome = transcribe_utterance(&state, unsupported, speech())
                .await
                .expect("a refusal is an outcome, not an error");

            let Utterance::Refused(note) = outcome else {
                panic!("remote Cohere must refuse {unsupported}: {outcome:?}")
            };
            assert!(
                note.contains("Choose a supported explicit transcription language")
                    && note.contains("Russian"),
                "the refusal must name Hindi and Russian: {note}"
            );
        }
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "refused before the audio left this machine"
        );
    }

    #[tokio::test]
    async fn translate_capture_refuses_local_cohere_with_same_note_parity() {
        let cfg = AppConfig {
            stt_mode: SttMode::Local,
            local_stt_engine: LocalSttEngine::Cohere,
            ..Default::default()
        };
        let (state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                cfg,
                "synthetic",
            )
            .await;

        for unsupported in ["hi", "ru"] {
            let outcome = transcribe_utterance(&state, unsupported, speech())
                .await
                .expect("local Cohere refusal is a typed Utterance::Refused, not a hard error");
            let Utterance::Refused(note) = outcome else {
                panic!("local Cohere must refuse {unsupported}: {outcome:?}")
            };
            assert_eq!(note, COHERE_LANGUAGE_ERROR);
        }
    }

    #[tokio::test]
    async fn translate_capture_transcribes_a_supported_language_through_the_live_provider() {
        use wiremock::matchers::header;
        let (state, server, _data) =
            state_with_remote_stt(true, Some(LocalSttEngine::Cohere)).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/audio/transcriptions"))
            .and(header(
                "x-ferriscribe-stt-engine",
                LocalSttEngine::Cohere.as_str(),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "hello", "segments": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let outcome = transcribe_utterance(&state, "en-US", speech())
            .await
            .expect("transcribed");

        assert_eq!(outcome, Utterance::Transcript("hello".to_owned()));
    }

    #[tokio::test]
    async fn translate_capture_following_a_cohere_server_is_refused() {
        use wiremock::matchers::{method, path};
        let (state, server, _data) = state_with_remote_stt(true, None).await;
        accept_uploads(&server).await;
        wiremock::Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"active_engine": "cohere", "engines": []})),
            )
            .mount(&server)
            .await;

        let outcome = transcribe_utterance(&state, "hi-IN", speech())
            .await
            .expect("a refusal is an outcome, not an error");

        assert!(matches!(outcome, Utterance::Refused(_)));
        assert!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|request| request.method == "GET"),
            "the server was asked its engine, and no audio was uploaded"
        );
    }

    /// P0-3 regression: `translation_text_utterance` and `translation_speak`
    /// must skip `text` in their `#[instrument(...)]` attributes so clinical
    /// utterances never enter tracing spans or `ferri-scribe.log`.
    #[test]
    fn instrument_attributes_skip_phi_text_parameter() {
        let src = include_str!("translation.rs");
        for fn_name in [
            "pub async fn translation_text_utterance(",
            "pub async fn translation_speak(",
        ] {
            let fn_pos = src
                .find(fn_name)
                .unwrap_or_else(|| panic!("expected {fn_name} in translation.rs"));
            let attr_window = &src[fn_pos.saturating_sub(200)..fn_pos];
            assert!(
                attr_window.contains("skip(state, text)") || attr_window.contains("skip_all"),
                "{fn_name} must skip `text` in #[instrument]; found:\n{attr_window}"
            );
        }
    }

    /// Write a valid 16 kHz mono 16-bit PCM WAV file with either audible
    /// signal (`amplitude > 0.0`) or silence (`amplitude == 0.0`).
    fn write_test_wav(path: &Path, num_samples: usize, amplitude: f32) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create test wav");
        for i in 0..num_samples {
            let sample = if amplitude == 0.0 {
                0.0
            } else {
                let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 16_000.0;
                amplitude * phase.sin()
            };
            writer
                .write_sample((sample * i16::MAX as f32) as i16)
                .expect("write sample");
        }
        writer.finalize().expect("finalize test wav");
    }

    /// Mock STT provider that counts invocations and returns a fixed transcript.
    struct CountingSttProvider {
        transcript: String,
        calls: AtomicUsize,
    }

    impl CountingSttProvider {
        fn new(transcript: &str) -> Arc<Self> {
            Arc::new(Self {
                transcript: transcript.to_string(),
                calls: AtomicUsize::new(0),
            })
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl medical_core::traits::SttProvider for CountingSttProvider {
        fn name(&self) -> &str {
            "mock-stt"
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        fn supports_diarization(&self) -> bool {
            false
        }

        async fn transcribe(
            &self,
            _audio: AudioData,
            _config: SttConfig,
            _cancel: CancellationToken,
        ) -> CoreResult<medical_core::types::stt::Transcript> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(medical_core::types::stt::Transcript {
                text: self.transcript.clone(),
                segments: vec![],
                language: Some("en".into()),
                duration_seconds: Some(1.0),
                provider: "mock-stt".into(),
                metadata: serde_json::Value::Null,
            })
        }

        async fn transcribe_stream(
            &self,
            _stream: medical_core::types::AudioStream,
            _config: SttConfig,
        ) -> CoreResult<
            Box<
                dyn futures_util::Stream<Item = CoreResult<medical_core::types::TranscriptChunk>>
                    + Send
                    + Unpin,
            >,
        > {
            Err(AppError::stt_provider("not implemented".to_string()))
        }
    }

    /// Mock AI provider that can be toggled between `EndpointOffline`,
    /// non-retryable error, and normal translation output.
    struct ToggleAiProvider {
        mode: std::sync::Mutex<ToggleAiMode>,
    }

    #[derive(Clone)]
    enum ToggleAiMode {
        Offline,
        AiProviderError,
        NonRetryableError,
        Online(String),
    }

    impl ToggleAiProvider {
        fn new(mode: ToggleAiMode) -> Arc<Self> {
            Arc::new(Self {
                mode: std::sync::Mutex::new(mode),
            })
        }

        fn set_mode(&self, mode: ToggleAiMode) {
            *self.mode.lock().unwrap() = mode;
        }
    }

    #[async_trait::async_trait]
    impl AiProvider for ToggleAiProvider {
        fn name(&self) -> &str {
            "toggle-mock"
        }

        async fn available_models(&self) -> CoreResult<Vec<medical_core::types::ModelInfo>> {
            Ok(Vec::new())
        }

        async fn complete(
            &self,
            _request: medical_core::types::CompletionRequest,
        ) -> CoreResult<medical_core::types::CompletionResponse> {
            let mode = self.mode.lock().unwrap().clone();
            match mode {
                ToggleAiMode::Offline => Err(AppError::EndpointOffline {
                    service: medical_core::error::ServiceKind::AiProvider,
                    endpoint: "http://127.0.0.1:11434".into(),
                    reason: medical_core::error::OfflineReason::ConnectionRefused,
                    provider_name: "Ollama".into(),
                }),
                ToggleAiMode::AiProviderError => Err(AppError::ai_provider(
                    "Ollama returned HTTP 404: model 'missing:latest' not found",
                )),
                ToggleAiMode::NonRetryableError => Err(AppError::translation(
                    "Translation was truncated at the output token limit",
                )),
                ToggleAiMode::Online(content) => Ok(medical_core::types::CompletionResponse {
                    content,
                    model: "qwen3:1.7b".into(),
                    usage: medical_core::types::UsageInfo::default(),
                    tool_calls: vec![],
                    finish_reason: Some("stop".into()),
                }),
            }
        }

        async fn complete_stream(
            &self,
            _request: medical_core::types::CompletionRequest,
        ) -> CoreResult<
            Box<
                dyn futures_util::Stream<Item = CoreResult<medical_core::types::StreamChunk>>
                    + Send
                    + Unpin,
            >,
        > {
            Err(AppError::ai_provider("not implemented".to_string()))
        }

        async fn complete_with_tools(
            &self,
            _request: medical_core::types::CompletionRequest,
            _tools: Vec<medical_core::types::ToolDef>,
        ) -> CoreResult<medical_core::types::ToolCompletionResponse> {
            Err(AppError::ai_provider("not implemented".to_string()))
        }
    }

    async fn seed_active_capture(
        state: &AppState,
        wav_path: &Path,
        speaker: Speaker,
        age: Duration,
    ) {
        set_active_translation_wav(state, Some(wav_path.to_path_buf()));
        *state.recording_active.lock().await = true;
        state.translation.lock().await.capture =
            TranslationCaptureSlot::Active(TranslationCapture {
                handle: SendCaptureHandle(None, None),
                wav_path: wav_path.to_path_buf(),
                speaker,
                started_at: Instant::now() - age,
                started_at_ms: Utc::now().timestamp_millis() - age.as_millis() as i64,
            });
    }

    /// Issue #3 regression: `translation_capture_stop` must NOT delete the WAV
    /// before verifying that an AI/translation model is configured. Once a
    /// model is configured, retrying `translation_capture_stop` succeeds using
    /// the preserved WAV and then shreds it.
    #[tokio::test]
    async fn capture_stop_preserves_wav_when_no_model_configured_and_retries_cleanly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("utterance-no-model.wav");
        write_test_wav(&wav_path, 16_000, 0.25);

        let config = AppConfig {
            ai_provider: "mock".into(),
            ai_model: String::new(),
            translation_model: None,
            ..Default::default()
        };
        let provider = Arc::new(MockCompletionProvider::new("mock", "Hola doctor", 10));
        let (state, _) = build_test_state_with_provider(config.clone(), "", provider).await;
        let stt = CountingSttProvider::new("Hello doctor");
        *state.stt_providers.lock().await =
            Some(Arc::clone(&stt) as Arc<dyn medical_core::traits::SttProvider + Send + Sync>);
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");
        seed_active_capture(&state, &wav_path, Speaker::Provider, Duration::from_secs(2)).await;

        // First stop fails BEFORE STT and BEFORE shredding the WAV.
        let err = translation_capture_stop_inner(&state, None)
            .await
            .expect_err("unconfigured model must fail");
        assert!(
            matches!(err, AppError::AiProvider { ref message, .. } if message.contains("No AI model configured")),
            "expected unconfigured model error, got {err:?}"
        );
        assert_eq!(
            stt.call_count(),
            0,
            "STT must not run when no AI model is configured"
        );
        assert!(
            wav_path.exists(),
            "utterance WAV must NOT be deleted before confirming a model is configured"
        );
        assert!(
            matches!(
                state.translation.lock().await.capture,
                TranslationCaptureSlot::StoppedPendingRetry(_)
            ),
            "stopped capture must transition to StoppedPendingRetry for retry or cancel"
        );
        assert_eq!(state.translation.lock().await.in_flight_count(), 0);
        assert!(
            !*state.recording_active.lock().await,
            "recording_active must be released immediately once the live mic closes"
        );
        let snap = translation_get_session_inner(&state)
            .await
            .expect("get_session")
            .expect("session");
        assert!(
            !snap.capture_active,
            "StoppedPendingRetry must NOT report capture_active = true"
        );
        assert!(snap.pending_retry);
        assert_eq!(snap.pending_retry_speaker, Some(Speaker::Provider));

        // Configure a translation model in the DB and retry capture_stop.
        let updated = AppConfig {
            translation_model: Some("qwen3:1.7b".into()),
            ..config
        };
        {
            let conn = state.db.conn().expect("db conn");
            medical_db::settings::SettingsRepo::save_config(&conn, &updated).expect("save config");
        }

        let res = translation_capture_stop_inner(&state, None)
            .await
            .expect("retry succeeds with preserved WAV");
        let entry = res.entry.expect("entry produced");
        assert_eq!(entry.original, "Hello doctor");
        assert_eq!(entry.translated, "Hola doctor");
        assert_eq!(stt.call_count(), 1);
        assert!(
            !wav_path.exists(),
            "utterance WAV must be shredded after successful translation"
        );
        assert!(state.translation.lock().await.capture.is_idle());
        assert_eq!(state.translation.lock().await.in_flight_count(), 0);
        assert!(!*state.recording_active.lock().await);
        assert!(state.active_translation_wav.lock().unwrap().is_none());
    }

    /// Issue #3 regression: `translation_capture_stop` must preserve the WAV
    /// when the AI translation service is offline (both local completion
    /// `EndpointOffline` and remote preflight `EndpointOffline`) so Retry
    /// succeeds once online — AND explicit cancel shreds the retained WAV.
    #[tokio::test]
    async fn capture_stop_preserves_wav_when_ai_offline_and_allows_retry_or_cancel() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Part A: Local AI offline on first stop -> WAV preserved -> Retry succeeds -> WAV shredded.
        let wav_retry = tmp.path().join("utterance-offline-retry.wav");
        write_test_wav(&wav_retry, 16_000, 0.25);

        let config = AppConfig {
            ai_provider: "toggle-mock".into(),
            ai_model: "qwen3:1.7b".into(),
            ..Default::default()
        };
        let ai = ToggleAiProvider::new(ToggleAiMode::Offline);
        let (state, _) = build_test_state_with_provider(config, "", ai.clone()).await;
        let stt = CountingSttProvider::new("How are you?");
        *state.stt_providers.lock().await =
            Some(Arc::clone(&stt) as Arc<dyn medical_core::traits::SttProvider + Send + Sync>);
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");
        seed_active_capture(
            &state,
            &wav_retry,
            Speaker::Provider,
            Duration::from_secs(2),
        )
        .await;

        let err = translation_capture_stop_inner(&state, None)
            .await
            .expect_err("offline AI must return EndpointOffline");
        assert!(
            matches!(err, AppError::EndpointOffline { .. }),
            "expected EndpointOffline, got {err:?}"
        );
        assert!(
            wav_retry.exists(),
            "WAV must remain intact on disk when AI service is offline"
        );
        assert!(!state.translation.lock().await.capture.is_idle());
        assert_eq!(state.translation.lock().await.in_flight_count(), 0);

        // Bring AI online and retry -> succeeds and shreds WAV.
        ai.set_mode(ToggleAiMode::Online("¿Cómo estás?".into()));
        let res = translation_capture_stop_inner(&state, None)
            .await
            .expect("retry succeeds once AI is online");
        assert_eq!(res.entry.expect("entry").translated, "¿Cómo estás?");
        assert!(
            !wav_retry.exists(),
            "WAV must be shredded after retry succeeds"
        );
        assert!(!*state.recording_active.lock().await);
        assert!(state.active_translation_wav.lock().unwrap().is_none());

        // Part B: Remote AI preflight offline (closed port) -> fails BEFORE STT,
        // preserves WAV, and explicit capture_cancel shreds it cleanly.
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);

        let wav_cancel = tmp.path().join("utterance-remote-offline.wav");
        write_test_wav(&wav_cancel, 16_000, 0.25);

        let remote_cfg = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "localhost.".into(),
            ollama_port: closed_port,
            ai_model: "qwen3:1.7b".into(),
            ..Default::default()
        };
        let (remote_state, _) = build_test_state_with_provider(
            remote_cfg,
            "",
            Arc::new(MockCompletionProvider::new("ollama", "unused", 1)),
        )
        .await;
        let remote_stt = CountingSttProvider::new("Should not run");
        *remote_state.stt_providers.lock().await = Some(
            Arc::clone(&remote_stt) as Arc<dyn medical_core::traits::SttProvider + Send + Sync>
        );
        translation_start_session_inner(&remote_state, "es", "en")
            .await
            .expect("start session");
        seed_active_capture(
            &remote_state,
            &wav_cancel,
            Speaker::Patient,
            Duration::from_secs(2),
        )
        .await;

        let err = translation_capture_stop_inner(&remote_state, None)
            .await
            .expect_err("unreachable remote AI must fail preflight");
        assert!(
            matches!(err, AppError::EndpointOffline { .. }),
            "expected EndpointOffline from remote preflight, got {err:?}"
        );
        assert_eq!(
            remote_stt.call_count(),
            0,
            "STT must not run when remote AI preflight fails"
        );
        assert!(
            wav_cancel.exists(),
            "WAV must remain intact when remote AI preflight fails"
        );

        // User cancels instead of retrying -> WAV is shredded and slot released.
        translation_capture_cancel_inner(&remote_state)
            .await
            .expect("cancel shreds retained WAV");
        assert!(
            !wav_cancel.exists(),
            "capture_cancel must shred the retained WAV"
        );
        assert!(remote_state.translation.lock().await.capture.is_idle());
        assert!(!*remote_state.recording_active.lock().await);
        assert!(
            remote_state
                .active_translation_wav
                .lock()
                .unwrap()
                .is_none()
        );
    }

    /// Issue #3 HIPAA invariant: every terminal exit path (short tap, silence,
    /// non-retryable AI error, and dropped `PendingUtteranceWavGuard`) MUST
    /// shred the throwaway WAV and release `recording_active`.
    #[tokio::test]
    async fn capture_stop_shreds_wav_on_terminal_outcomes_and_guard_drop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = AppConfig {
            ai_provider: "toggle-mock".into(),
            ai_model: "qwen3:1.7b".into(),
            ..Default::default()
        };
        let ai = ToggleAiProvider::new(ToggleAiMode::NonRetryableError);
        let (state, _) = build_test_state_with_provider(config, "", ai).await;
        let stt = CountingSttProvider::new("Hello");
        *state.stt_providers.lock().await =
            Some(stt as Arc<dyn medical_core::traits::SttProvider + Send + Sync>);
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");

        // 1. Short tap (<0.5s) -> note + WAV shredded.
        let wav_short = tmp.path().join("utterance-short.wav");
        write_test_wav(&wav_short, 4_000, 0.25);
        seed_active_capture(
            &state,
            &wav_short,
            Speaker::Provider,
            Duration::from_millis(100),
        )
        .await;
        let res = translation_capture_stop_inner(&state, None)
            .await
            .expect("short tap is a typed note");
        assert!(res.entry.is_none() && res.note.is_some());
        assert!(!wav_short.exists(), "short-tap WAV must be shredded");
        assert!(!*state.recording_active.lock().await);

        // 2. Silence -> note + WAV shredded.
        let wav_silent = tmp.path().join("utterance-silent.wav");
        write_test_wav(&wav_silent, 16_000, 0.0);
        seed_active_capture(
            &state,
            &wav_silent,
            Speaker::Provider,
            Duration::from_secs(2),
        )
        .await;
        let res = translation_capture_stop_inner(&state, None)
            .await
            .expect("silence is a typed note");
        assert!(res.entry.is_none() && res.note.is_some());
        assert!(!wav_silent.exists(), "silent WAV must be shredded");
        assert!(!*state.recording_active.lock().await);

        // 3. Non-retryable translation error -> Err + WAV shredded.
        let wav_err = tmp.path().join("utterance-terminal-err.wav");
        write_test_wav(&wav_err, 16_000, 0.25);
        seed_active_capture(&state, &wav_err, Speaker::Provider, Duration::from_secs(2)).await;
        let err = translation_capture_stop_inner(&state, None)
            .await
            .expect_err("non-retryable error must fail");
        assert!(matches!(err, AppError::Translation { .. }));
        assert!(
            !wav_err.exists(),
            "non-retryable translation error must shred WAV"
        );
        assert!(!*state.recording_active.lock().await);

        // 4. Dropped `PendingUtteranceWavGuard` while mic_stopping=true -> shreds WAV, resets Processing->Idle, releases recording_active.
        let wav_drop = tmp.path().join("utterance-drop.wav");
        write_test_wav(&wav_drop, 8_000, 0.25);
        set_active_translation_wav(&state, Some(wav_drop.clone()));
        *state.recording_active.lock().await = true;
        state.translation.lock().await.capture = TranslationCaptureSlot::Processing {
            speaker: Speaker::Provider,
            wav_path: wav_drop.clone(),
            cancel_requested: false,
            mic_stopping: true,
        };
        {
            let _guard = PendingUtteranceWavGuard::new(&state, wav_drop.clone());
        }
        for _ in 0..200 {
            if !wav_drop.exists()
                && !*state.recording_active.lock().await
                && state.translation.lock().await.capture.is_idle()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!wav_drop.exists(), "dropped guard must shred WAV");
        assert!(
            !*state.recording_active.lock().await,
            "dropped guard must release recording_active when mic_stopping was true"
        );
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(state.active_translation_wav.lock().unwrap().is_none());

        // 5. Dropped `PendingUtteranceWavGuard` when mic_stopping=false must NOT
        //    clobber a concurrent medical recording's `recording_active` or a newer `active_translation_wav`.
        let wav_old = tmp.path().join("utterance-drop-old.wav");
        let wav_newer = tmp.path().join("utterance-drop-newer.wav");
        write_test_wav(&wav_old, 8_000, 0.25);
        set_active_translation_wav(&state, Some(wav_newer.clone()));
        *state.recording_active.lock().await = true;
        state.translation.lock().await.capture = TranslationCaptureSlot::Processing {
            speaker: Speaker::Provider,
            wav_path: wav_old.clone(),
            cancel_requested: false,
            mic_stopping: false,
        };
        {
            let _guard = PendingUtteranceWavGuard::new(&state, wav_old.clone());
        }
        for _ in 0..200 {
            if !wav_old.exists() && state.translation.lock().await.capture.is_idle() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!wav_old.exists(), "old WAV must be shredded");
        assert!(
            *state.recording_active.lock().await,
            "post-mic cleanup must never clobber concurrent medical recording_active"
        );
        assert_eq!(
            state.active_translation_wav.lock().unwrap().as_deref(),
            Some(wav_newer.as_path()),
            "cleanup must not clear a newer capture's active_translation_wav"
        );
        *state.recording_active.lock().await = false;
        set_active_translation_wav(&state, None);
    }

    /// Issue #4 regression: cancelling during `TranslationCaptureSlot::Starting`
    /// must cause `publish_or_cancel_started_capture` to return
    /// `Err(AppError::Cancelled)` (never `Ok(())`), shred the WAV, release
    /// `recording_active` atomically before `capture_cancel` returns, report
    /// `capture_active = false` in `translation_get_session`, and never leave
    /// phantom `in_flight` / processing status.
    #[tokio::test]
    async fn startup_cancellation_returns_cancelled_shreds_wav_and_leaves_clean_status() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("utterance-starting-cancel.wav");
        write_test_wav(&wav_path, 8_000, 0.25);

        let state = Arc::new(state_with_session("Hola").await);
        set_active_translation_wav(&state, Some(wav_path.clone()));
        *state.recording_active.lock().await = true;
        state.translation.lock().await.capture = TranslationCaptureSlot::Starting {
            speaker: Speaker::Patient,
            started_at_ms: Utc::now().timestamp_millis(),
            cancel_requested: false,
        };

        // Start cancel concurrently while startup is still in `Starting`.
        let cancel_state = Arc::clone(&state);
        let cancel_task =
            tokio::spawn(async move { translation_capture_cancel_inner(&cancel_state).await });

        // Wait until `cancel_requested` is armed.
        for _ in 0..200 {
            if matches!(
                state.translation.lock().await.capture,
                TranslationCaptureSlot::Starting {
                    cancel_requested: true,
                    ..
                }
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // While cancelled startup is tearing down, `get_session` must report
        // `capture_active == false` and `take_capture_for_stop` must reject
        // without bumping `in_flight`.
        let snap = translation_get_session_inner(&state)
            .await
            .expect("get_session")
            .expect("session");
        assert!(
            !snap.capture_active,
            "cancelled startup must not report capture_active=true"
        );
        assert!(snap.capture_speaker.is_none());
        assert!(snap.capture_started_at_ms.is_none());
        assert_eq!(state.translation.lock().await.in_flight_count(), 0);
        assert!(
            take_capture_for_stop(&state).await.is_err(),
            "capture_stop must reject cancelled startup without acquiring in_flight"
        );
        assert_eq!(state.translation.lock().await.in_flight_count(), 0);

        // Now startup finishes opening the device and tries to publish.
        let mut start_guard = StartingCaptureGuard::new(&state);
        start_guard.set_wav_path(wav_path.clone());
        let prepared = TranslationCapture {
            handle: SendCaptureHandle(None, None),
            wav_path: wav_path.clone(),
            speaker: Speaker::Patient,
            started_at: Instant::now(),
            started_at_ms: Utc::now().timestamp_millis(),
        };
        let publish_res =
            publish_or_cancel_started_capture(&state, prepared, &mut start_guard).await;
        assert!(
            matches!(publish_res, Err(AppError::Cancelled)),
            "cancelled startup must return Err(AppError::Cancelled), got {publish_res:?}"
        );

        cancel_task
            .await
            .expect("cancel task join")
            .expect("cancel succeeds");

        // Every piece of backend state must be cleanly reset and WAV shredded.
        assert!(!wav_path.exists(), "cancelled startup WAV must be shredded");
        assert!(
            !*state.recording_active.lock().await,
            "recording_active must be false once cancel returns"
        );
        assert!(state.translation.lock().await.capture.is_idle());
        assert_eq!(state.translation.lock().await.in_flight_count(), 0);
        assert!(state.active_translation_wav.lock().unwrap().is_none());
    }

    /// PHI hygiene: translation logging must never log raw WAV file paths.
    #[test]
    fn translation_logs_never_emit_wav_file_paths() {
        let src = include_str!("translation.rs");
        let prod_code = src
            .split("#[cfg(test)]")
            .next()
            .expect("translation.rs has test module");
        assert!(
            !prod_code.contains("wav_path ="),
            "production logs in translation.rs must not include wav_path"
        );
    }

    /// Issue #4 startup-cancel ordering pin:
    /// 1. `translation_capture_start` must publish `TranslationCaptureSlot::Starting`
    ///    under `recording_active` -> `translation` BEFORE awaiting
    ///    `stop_tts_if_initialized`, and immediately check
    ///    `abort_starting_if_cancelled` after `stop_tts_if_initialized`.
    /// 2. `translation_capture_cancel_inner` must lock `state.translation` and arm
    ///    `cancel_requested = true` (or take `Active`) BEFORE awaiting
    ///    `stop_tts_if_initialized`.
    #[test]
    fn startup_and_cancel_claim_state_before_stopping_tts() {
        let code: String = include_str!("translation.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");

        let start_fn = code
            .split("pub async fn translation_capture_start(")
            .nth(1)
            .expect("translation_capture_start must exist")
            .split("pub async fn translation_capture_cancel(")
            .next()
            .expect("end of translation_capture_start");
        let set_starting = start_fn
            .find("TranslationCaptureSlot::Starting {")
            .expect("capture_start must set Starting");
        let stop_tts = start_fn
            .find("stop_tts_if_initialized(&state).await;")
            .expect("capture_start must stop TTS");
        let abort_after_tts = start_fn[stop_tts..]
            .find("abort_starting_if_cancelled(&state).await")
            .expect("capture_start must check abort_starting_if_cancelled after TTS stop");
        assert!(
            set_starting < stop_tts,
            "TranslationCaptureSlot::Starting must be published BEFORE awaiting stop_tts_if_initialized"
        );
        assert!(
            abort_after_tts > 0,
            "abort_starting_if_cancelled must run right after stop_tts_if_initialized"
        );

        let cancel_fn = code
            .split("pub async fn translation_capture_cancel_inner(")
            .nth(1)
            .expect("translation_capture_cancel_inner must exist")
            .split("pub struct CaptureStopResult")
            .next()
            .expect("end of translation_capture_cancel_inner");
        let arm_cancel = cancel_fn
            .find("*cancel_requested = true;")
            .expect("cancel_inner must arm cancel_requested");
        let cancel_stop_tts = cancel_fn
            .find("stop_tts_if_initialized(state).await;")
            .expect("cancel_inner must stop TTS");
        assert!(
            arm_cancel < cancel_stop_tts,
            "cancel_requested must be armed BEFORE awaiting stop_tts_if_initialized"
        );
    }

    /// Issue #4 runtime regression: when cancel arrives while `capture_start`
    /// is between publishing `Starting` and opening the mic (e.g. awaiting
    /// `stop_tts_if_initialized`), `abort_starting_if_cancelled` atomically
    /// clears `Starting -> Idle` and releases `recording_active` so
    /// `capture_cancel` returns cleanly with no hot mic or stuck slot.
    #[tokio::test]
    async fn abort_starting_if_cancelled_releases_slot_before_device_open() {
        let state = Arc::new(state_with_session("Hola").await);
        {
            let mut active = state.recording_active.lock().await;
            let mut tr = state.translation.lock().await;
            *active = true;
            tr.capture = TranslationCaptureSlot::Starting {
                speaker: Speaker::Patient,
                started_at_ms: Utc::now().timestamp_millis(),
                cancel_requested: false,
            };
        }

        // Not cancelled yet -> returns false and preserves Starting + recording_active.
        assert!(!abort_starting_if_cancelled(&state).await);
        assert!(*state.recording_active.lock().await);

        let cancel_state = Arc::clone(&state);
        let cancel_task =
            tokio::spawn(async move { translation_capture_cancel_inner(&cancel_state).await });

        for _ in 0..200 {
            if matches!(
                state.translation.lock().await.capture,
                TranslationCaptureSlot::Starting {
                    cancel_requested: true,
                    ..
                }
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert!(
            abort_starting_if_cancelled(&state).await,
            "abort_starting_if_cancelled must observe cancel_requested and tear down"
        );
        cancel_task
            .await
            .expect("cancel task join")
            .expect("cancel succeeds");
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(!*state.recording_active.lock().await);
        assert_eq!(state.translation.lock().await.in_flight_count(), 0);
    }

    /// Audit #62.1 regression: `StartingCaptureGuard` cleans up `Starting`,
    /// `recording_active`, `active_translation_wav`, and created WAV when
    /// dropped (future cancellation / panic), and `translation_capture_start`
    /// never uses `?` inside `try_or_release!` around `spawn_blocking`.
    #[tokio::test]
    async fn starting_capture_guard_cleans_up_on_drop_and_no_question_mark_in_try_or_release() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("utterance-guard-drop.wav");
        write_test_wav(&wav_path, 4_000, 0.25);

        let state = state_with_session("Hola").await;
        *state.recording_active.lock().await = true;
        state.translation.lock().await.capture = TranslationCaptureSlot::Starting {
            speaker: Speaker::Patient,
            started_at_ms: Utc::now().timestamp_millis(),
            cancel_requested: false,
        };
        set_active_translation_wav(&state, Some(wav_path.clone()));

        {
            let mut guard = StartingCaptureGuard::new(&state);
            guard.set_wav_path(wav_path.clone());
            // Dropped without disarming (simulates future cancellation or panic).
        }

        for _ in 0..200 {
            if !wav_path.exists()
                && !*state.recording_active.lock().await
                && state.translation.lock().await.capture.is_idle()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !wav_path.exists(),
            "StartingCaptureGuard drop must shred WAV"
        );
        assert!(
            !*state.recording_active.lock().await,
            "StartingCaptureGuard drop must release recording_active"
        );
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(state.active_translation_wav.lock().unwrap().is_none());

        // Structural pin: no `?` immediately before closing `)` of the
        // `try_or_release!(..., tokio::task::spawn_blocking(...))` call.
        let src = include_str!("translation.rs");
        let start_fn = src
            .split("pub async fn translation_capture_start(")
            .nth(1)
            .expect("translation_capture_start")
            .split("pub async fn translation_capture_cancel(")
            .next()
            .expect("end");
        assert!(
            !start_fn.contains("format!(\"capture join: {e}\")))?"),
            "spawn_blocking inside try_or_release! must use .and_then(|r| r), never trailing `?`"
        );
    }

    /// Audit #62.4 regression: dropping `PendingUtteranceWavGuard::shred_and_release()`
    /// immediately after polling once (future cancellation mid-cleanup) must
    /// still finish shredding the WAV, clearing `active_translation_wav`, and
    /// resetting `Processing -> Idle` via its detached `tokio::spawn` task.
    #[tokio::test]
    async fn pending_utterance_wav_guard_shred_and_release_is_cancel_safe() {
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        fn noop_waker() -> Waker {
            unsafe fn clone(_: *const ()) -> RawWaker {
                RawWaker::new(std::ptr::null(), &VTABLE)
            }
            unsafe fn wake(_: *const ()) {}
            unsafe fn wake_by_ref(_: *const ()) {}
            unsafe fn drop_waker(_: *const ()) {}
            static VTABLE: RawWakerVTable =
                RawWakerVTable::new(clone, wake, wake_by_ref, drop_waker);
            unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("utterance-cancel-safe.wav");
        write_test_wav(&wav_path, 16_000, 0.25);

        let state = state_with_session("Hola").await;
        set_active_translation_wav(&state, Some(wav_path.clone()));
        state.translation.lock().await.capture = TranslationCaptureSlot::Processing {
            speaker: Speaker::Patient,
            wav_path: wav_path.clone(),
            cancel_requested: false,
            mic_stopping: false,
        };

        {
            let guard = PendingUtteranceWavGuard::new(&state, wav_path.clone());
            let mut fut = Box::pin(guard.shred_and_release());
            let waker = noop_waker();
            let mut cx = Context::from_waker(&waker);
            // Poll once to enter `shred_and_release` and spawn cleanup, then
            // immediately drop the future before it completes.
            let _poll: Poll<()> = Pin::as_mut(&mut fut).poll(&mut cx);
        }

        for _ in 0..200 {
            if !wav_path.exists()
                && state.translation.lock().await.capture.is_idle()
                && state.active_translation_wav.lock().unwrap().is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!wav_path.exists(), "detached cleanup must still shred WAV");
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(state.active_translation_wav.lock().unwrap().is_none());
    }

    /// Audit #62.6 regression: `translation_capture_cancel_inner` arriving
    /// during `Processing` arms `cancel_requested = true` so a subsequent
    /// `restore_stopped_capture_for_retry` shreds the WAV instead of restoring
    /// it to `StoppedPendingRetry`.
    #[tokio::test]
    async fn processing_slot_cancel_arms_flag_and_shreds_instead_of_restoring() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("utterance-processing-cancel.wav");
        write_test_wav(&wav_path, 16_000, 0.25);

        let state = state_with_session("Hola").await;
        set_active_translation_wav(&state, Some(wav_path.clone()));
        state.translation.lock().await.capture = TranslationCaptureSlot::Processing {
            speaker: Speaker::Provider,
            wav_path: wav_path.clone(),
            cancel_requested: false,
            mic_stopping: false,
        };
        let wav_guard = PendingUtteranceWavGuard::new(&state, wav_path.clone());

        // Cancel arrives mid-STT/LLM -> must arm cancel_requested and return Ok.
        translation_capture_cancel_inner(&state)
            .await
            .expect("cancel during Processing returns Ok");
        assert!(
            is_processing_cancelled(&state, &wav_path).await,
            "cancel_requested must be armed on Processing"
        );

        // Now stop hits a retryable error and tries to restore -> must shred instead!
        let stopped = StoppedTranslationCapture {
            wav_path: wav_path.clone(),
            speaker: Speaker::Provider,
            capture_secs: 2.0,
            started_at_ms: Utc::now().timestamp_millis(),
            no_speech_signal: false,
            stream_error: None,
        };
        let retained = restore_stopped_capture_for_retry(&state, stopped, wav_guard).await;
        assert!(
            !retained,
            "restore_stopped_capture_for_retry must return false when cancel_requested is set"
        );

        assert!(
            !wav_path.exists(),
            "cancelled Processing utterance must be shredded instead of restored"
        );
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(state.active_translation_wav.lock().unwrap().is_none());
    }

    /// Verifier-4 regression (a): an `AppError::AiProvider` returned from
    /// `translate_and_record_with_validated` (e.g. Ollama HTTP 404 model not
    /// found) must retain `StoppedPendingRetry` so backend and frontend share
    /// a 1-to-1 invariant and Retry succeeds once fixed.
    #[tokio::test]
    async fn llm_ai_provider_error_retains_stopped_pending_retry_for_retry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("utterance-llm-ai-error.wav");
        write_test_wav(&wav_path, 16_000, 0.25);

        let config = AppConfig {
            ai_provider: "toggle-mock".into(),
            ai_model: "missing:latest".into(),
            ..Default::default()
        };
        let ai = ToggleAiProvider::new(ToggleAiMode::AiProviderError);
        let (state, _) = build_test_state_with_provider(config, "", ai.clone()).await;
        let stt = CountingSttProvider::new("Where does it hurt?");
        *state.stt_providers.lock().await =
            Some(Arc::clone(&stt) as Arc<dyn medical_core::traits::SttProvider + Send + Sync>);
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");
        seed_active_capture(&state, &wav_path, Speaker::Provider, Duration::from_secs(2)).await;

        let err = translation_capture_stop_inner(&state, None)
            .await
            .expect_err("LLM AiProvider error must fail");
        assert!(
            matches!(err, AppError::AiProvider { .. }),
            "expected AppError::AiProvider, got {err:?}"
        );
        assert!(
            wav_path.exists(),
            "LLM AiProvider error must retain WAV for Retry"
        );
        assert!(
            matches!(
                state.translation.lock().await.capture,
                TranslationCaptureSlot::StoppedPendingRetry(_)
            ),
            "LLM AiProvider error must transition slot to StoppedPendingRetry"
        );
        assert!(!*state.recording_active.lock().await);

        // Fix the provider and retry -> succeeds using the retained WAV and shreds it.
        ai.set_mode(ToggleAiMode::Online("¿Dónde le duele?".into()));
        let res = translation_capture_stop_inner(&state, None)
            .await
            .expect("retry succeeds after fixing AI provider");
        assert_eq!(res.entry.expect("entry").translated, "¿Dónde le duele?");
        assert!(!wav_path.exists());
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(state.active_translation_wav.lock().unwrap().is_none());
    }

    /// Verifier-4 regression (b): when `cancel_requested = true` is armed on
    /// `Processing` while LLM translation is in flight and LLM then returns a
    /// retryable error (`EndpointOffline`), `translation_capture_stop_inner`
    /// must shred the WAV, reset to `Idle`, and return `Err(AppError::Cancelled)`
    /// (NOT leak `EndpointOffline` over an already-shredded `Idle` slot).
    #[tokio::test]
    async fn cancelled_processing_with_retryable_error_returns_cancelled_and_shreds_wav() {
        struct GatedOfflineProvider {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }

        #[async_trait::async_trait]
        impl AiProvider for GatedOfflineProvider {
            fn name(&self) -> &str {
                "gated-offline"
            }

            async fn available_models(&self) -> CoreResult<Vec<medical_core::types::ModelInfo>> {
                Ok(Vec::new())
            }

            async fn complete(
                &self,
                _request: medical_core::types::CompletionRequest,
            ) -> CoreResult<medical_core::types::CompletionResponse> {
                self.entered.notify_one();
                self.release.notified().await;
                Err(AppError::EndpointOffline {
                    service: medical_core::error::ServiceKind::AiProvider,
                    endpoint: "http://127.0.0.1:11434".into(),
                    reason: medical_core::error::OfflineReason::ConnectionRefused,
                    provider_name: "Ollama".into(),
                })
            }

            async fn complete_stream(
                &self,
                _request: medical_core::types::CompletionRequest,
            ) -> CoreResult<
                Box<
                    dyn futures_util::Stream<Item = CoreResult<medical_core::types::StreamChunk>>
                        + Send
                        + Unpin,
                >,
            > {
                Err(AppError::ai_provider("not implemented".to_string()))
            }

            async fn complete_with_tools(
                &self,
                _request: medical_core::types::CompletionRequest,
                _tools: Vec<medical_core::types::ToolDef>,
            ) -> CoreResult<medical_core::types::ToolCompletionResponse> {
                Err(AppError::ai_provider("not implemented".to_string()))
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("utterance-cancel-mid-llm.wav");
        write_test_wav(&wav_path, 16_000, 0.25);

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let ai = Arc::new(GatedOfflineProvider {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let config = AppConfig {
            ai_provider: "gated-offline".into(),
            ai_model: "qwen3:1.7b".into(),
            ..Default::default()
        };
        let (state, _) = build_test_state_with_provider(config, "", ai).await;
        let state = Arc::new(state);
        let stt = CountingSttProvider::new("Hello");
        *state.stt_providers.lock().await =
            Some(stt as Arc<dyn medical_core::traits::SttProvider + Send + Sync>);
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");
        seed_active_capture(&state, &wav_path, Speaker::Provider, Duration::from_secs(2)).await;

        let stop_state = Arc::clone(&state);
        let stop_task =
            tokio::spawn(async move { translation_capture_stop_inner(&stop_state, None).await });

        // Wait until LLM `complete()` is running inside `Processing`.
        entered.notified().await;

        // Arm cancellation during `Processing` (e.g. concurrent cancel or shutdown).
        translation_capture_cancel_inner(&state)
            .await
            .expect("cancel during Processing returns Ok");
        assert!(is_processing_cancelled(&state, &wav_path).await);

        // Release LLM to return `EndpointOffline`.
        release.notify_one();
        let err = stop_task
            .await
            .expect("stop task join")
            .expect_err("cancelled processing must return Err");
        assert!(
            matches!(err, AppError::Cancelled),
            "cancelled Processing with retryable error must return AppError::Cancelled, got {err:?}"
        );
        assert!(
            !wav_path.exists(),
            "WAV must be shredded when Processing was cancelled"
        );
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(state.active_translation_wav.lock().unwrap().is_none());
    }

    /// Audit #62.3 regression: `StoppedPendingRetry` is retained ONLY for
    /// retryable errors (`EndpointOffline`, missing AI model / provider), NOT
    /// `Database`/`Config`; `clear_session` and `start_session` cleanly shred a
    /// retained `StoppedPendingRetry` WAV.
    #[tokio::test]
    async fn retry_retention_policy_and_session_reset_shreds_pending_retry_wav() {
        assert!(is_retryable_ai_readiness_error(&AppError::ai_provider(
            "No AI model configured"
        )));
        assert!(is_retryable_ai_readiness_error(
            &AppError::EndpointOffline {
                service: medical_core::error::ServiceKind::AiProvider,
                endpoint: "http://127.0.0.1:11434".into(),
                reason: medical_core::error::OfflineReason::ConnectionRefused,
                provider_name: "Ollama".into(),
            }
        ));
        assert!(!is_retryable_ai_readiness_error(&AppError::Config(
            "broken config".into()
        )));
        assert!(!is_retryable_ai_readiness_error(&AppError::database(
            "db locked"
        )));

        let tmp = tempfile::tempdir().expect("tempdir");
        let state = state_with_session("Hola").await;

        // 1. `translation_clear_session_inner` shreds StoppedPendingRetry WAV cleanly.
        let wav_clear = tmp.path().join("utterance-pending-clear.wav");
        write_test_wav(&wav_clear, 8_000, 0.25);
        set_active_translation_wav(&state, Some(wav_clear.clone()));
        state.translation.lock().await.capture =
            TranslationCaptureSlot::StoppedPendingRetry(StoppedTranslationCapture {
                wav_path: wav_clear.clone(),
                speaker: Speaker::Patient,
                capture_secs: 2.0,
                started_at_ms: Utc::now().timestamp_millis(),
                no_speech_signal: false,
                stream_error: None,
            });
        assert!(
            !state
                .translation
                .lock()
                .await
                .capture
                .holds_recording_slot()
        );
        translation_clear_session_inner(&state)
            .await
            .expect("clear_session must succeed over StoppedPendingRetry");
        assert!(
            !wav_clear.exists(),
            "clear_session must shred pending retry WAV"
        );
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(state.active_translation_wav.lock().unwrap().is_none());

        // 2. `translation_start_session_inner` shreds StoppedPendingRetry WAV cleanly.
        translation_start_session_inner(&state, "es", "en")
            .await
            .expect("start session");
        let wav_restart = tmp.path().join("utterance-pending-restart.wav");
        write_test_wav(&wav_restart, 8_000, 0.25);
        set_active_translation_wav(&state, Some(wav_restart.clone()));
        state.translation.lock().await.capture =
            TranslationCaptureSlot::StoppedPendingRetry(StoppedTranslationCapture {
                wav_path: wav_restart.clone(),
                speaker: Speaker::Provider,
                capture_secs: 2.0,
                started_at_ms: Utc::now().timestamp_millis(),
                no_speech_signal: false,
                stream_error: None,
            });
        translation_start_session_inner(&state, "fr", "en")
            .await
            .expect("start_session must succeed over StoppedPendingRetry");
        assert!(
            !wav_restart.exists(),
            "start_session must shred pending retry WAV"
        );
        assert!(state.translation.lock().await.capture.is_idle());
        assert!(state.active_translation_wav.lock().unwrap().is_none());
    }

    /// Audit #62.5 / #63.1 regression: `translation_speak` and `get_or_init_tts`
    /// must refuse immediately when `restart::exit_committed()` is set without
    /// initializing `state.tts`, and `translation_speak_inner` must re-check
    /// `exit_committed()` right before `tts.synthesize(...)`.
    #[test]
    fn translation_speak_rejected_when_exit_committed() {
        let _serial = medical_security::keychain::serial_test_lock();
        struct ClearQuittingGuard;
        impl Drop for ClearQuittingGuard {
            fn drop(&mut self) {
                crate::commands::restart::clear_quitting();
            }
        }
        let _clear = ClearQuittingGuard;
        crate::commands::restart::clear_quitting();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let state = state_with_session("Hola").await;
            assert!(crate::commands::restart::try_mark_quitting());
            assert!(crate::commands::restart::exit_committed());

            let err = translation_speak_inner(&state, "Hola", "es")
                .await
                .expect_err("translation_speak must fail once exit is committed");
            assert!(matches!(err, AppError::TtsProvider { .. }), "got {err:?}");
            assert!(
                state.tts.lock().await.is_none(),
                "translation_speak must never initialize TTS once exit is committed"
            );

            let err2 = get_or_init_tts(&state)
                .await
                .err()
                .expect("get_or_init_tts must fail once exit is committed");
            assert!(matches!(err2, AppError::TtsProvider { .. }), "got {err2:?}");
            assert!(state.tts.lock().await.is_none());
        });

        // Structural pin: `exit_committed()` is checked before `tts.synthesize(`.
        let code: String = include_str!("translation.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let speak_fn = code
            .split("pub(crate) async fn translation_speak_inner(")
            .nth(1)
            .expect("translation_speak_inner")
            .split("#[cfg(test)]")
            .next()
            .expect("end");
        let after_stop = speak_fn
            .split("let _ = tts.stop().await;")
            .nth(1)
            .expect("tts.stop() call");
        let gate_before_synth = after_stop
            .find("crate::commands::restart::exit_committed()")
            .expect("final exit_committed() check before synthesize");
        let synth_pos = after_stop
            .find("tts.synthesize(")
            .expect("tts.synthesize call");
        assert!(
            gate_before_synth < synth_pos,
            "exit_committed() must be checked immediately before tts.synthesize"
        );
    }

    /// Audit #62.7 regression: when paired with a remote STT server that is
    /// offline (`stt_remote_engine: None`) and the speaker uses a Cohere-refused
    /// language (Hindi), `translation_capture_stop_inner` must fail with
    /// `AppError::EndpointOffline` and preserve the WAV in `StoppedPendingRetry`
    /// instead of turning `/v1/stt/capabilities` failure into `Utterance::Refused`
    /// and shredding the WAV.
    #[tokio::test]
    async fn paired_remote_stt_offline_with_cohere_refused_language_preserves_wav() {
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);

        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("utterance-hindi-offline-stt.wav");
        write_test_wav(&wav_path, 16_000, 0.25);

        let cfg = AppConfig {
            ai_provider: "mock".into(),
            ai_model: "mock-model".into(),
            stt_mode: SttMode::Remote,
            stt_remote_host: "localhost.".into(),
            stt_remote_port: closed_port,
            stt_remote_engine: None,
            ..Default::default()
        };
        let provider = Arc::new(MockCompletionProvider::new("mock", "Translated", 10));
        let (mut state, _) = build_test_state_with_provider(cfg.clone(), "", provider).await;
        state.data_dir = tmp.path().to_path_buf();

        let endpoint = Some(medical_core::types::RemoteEndpoint {
            lan: Some("localhost.".into()),
            tailscale: None,
            port: closed_port,
            bearer: None,
            tls_fingerprint: None,
        });
        let handles = crate::state::init_stt_providers_with_config(tmp.path(), &cfg, endpoint);
        let mutation =
            std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
        crate::commands::providers::publish_stt_locked(&state, handles, &mutation).await;
        drop(mutation);

        translation_start_session_inner(&state, "hi", "en")
            .await
            .expect("start en<->hi session");
        seed_active_capture(&state, &wav_path, Speaker::Patient, Duration::from_secs(2)).await;

        let err = translation_capture_stop_inner(&state, None)
            .await
            .expect_err("offline remote STT must return EndpointOffline, not Utterance::Refused");
        assert!(
            matches!(
                err,
                AppError::EndpointOffline {
                    service: medical_core::error::ServiceKind::RemoteStt,
                    ..
                }
            ),
            "expected RemoteStt EndpointOffline, got {err:?}"
        );
        assert!(
            wav_path.exists(),
            "WAV must be preserved for retry when remote STT is offline"
        );
        assert!(
            matches!(
                state.translation.lock().await.capture,
                TranslationCaptureSlot::StoppedPendingRetry(_)
            ),
            "slot must transition to StoppedPendingRetry"
        );
        assert!(
            !*state.recording_active.lock().await,
            "recording_active must be released once mic stopped"
        );
    }
}
