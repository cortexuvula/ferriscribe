//! Tauri commands for transcription. The heavy lifting lives in [`inner`];
//! [`helpers`] holds the audio-loading, hallucination-detection, persistence,
//! and failure-bookkeeping utilities (and their tests).

use tracing::instrument;

use medical_core::error::AppResult;

use crate::state::AppState;

pub(crate) mod helpers;
mod inner;

// `transcribe_recording_inner` is a regular async fn (not a Tauri command),
// re-exported for `commands::pipeline:97` which calls it directly with a
// cancel token. Also re-export the transcription outcome types so the
// pipeline can pattern-match on the result.
pub use inner::TranscriptionOutcomeKind;
pub use inner::transcribe_recording_inner;
#[cfg(test)]
pub(crate) use inner::{DiarizationOutcome, publish_transcript_output};

/// Wire-shaped standalone STT outcome (W1). The transcript text alone cannot
/// tell a caller whether it APPLIED: a retained conflict draft or a
/// preservation failure leaves the generated transcript UNAPPLIED, and
/// consumers must branch on `outcome` — never treat text as success or fire a
/// chime on a non-applied result.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscribeResponse {
    pub text: String,
    /// "applied" | "draft_retained" | "preservation_failed".
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_reason: Option<String>,
}

/// Transcribe a previously recorded WAV file using the local STT provider.
///
/// Emits `transcription-progress` events ("loading", "transcribing",
/// "complete" / "draft_retained" / "preservation_failed") so the frontend can
/// display live status. Returns a typed outcome carrying the text AND the
/// application result — never a bare `Ok(String)` that erases a retained or
/// failed state.
#[tauri::command]
#[instrument(skip(app, state), fields(recording_id = %recording_id))]
pub async fn transcribe_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    recording_id: String,
    language: Option<String>,
    diarize: Option<bool>,
) -> AppResult<TranscribeResponse> {
    // The #[tauri::command] wrapper: frontend callers don't pass a token, so
    // `transcribe_recording_inner` registers a per-recording cancel slot in
    // `state.pipeline_cancels` (rejecting concurrent transcription/pipeline
    // runs on the same recording and honoring `cancel_pipeline` / quit).
    // Pipeline callers invoke `transcribe_recording_inner` directly with
    // `Some(token)` after acquiring the slot themselves.
    let result =
        transcribe_recording_inner(app, state, recording_id, language, diarize, None).await?;
    Ok(TranscribeResponse {
        text: result.text,
        outcome: match result.outcome_kind {
            TranscriptionOutcomeKind::Applied => "applied".to_string(),
            TranscriptionOutcomeKind::DraftRetained => "draft_retained".to_string(),
            TranscriptionOutcomeKind::PreservationFailed => "preservation_failed".to_string(),
        },
        draft_id: result.draft_id.map(|id| id.to_string()),
        job_id: result.job_id.map(|id| id.to_string()),
        conflict_reason: result.conflict_reason,
    })
}

#[tauri::command]
pub async fn list_stt_providers(
    state: tauri::State<'_, AppState>,
) -> AppResult<Vec<(String, bool)>> {
    let guard = state.stt_providers.lock().await;
    match guard.as_ref() {
        Some(provider) => Ok(vec![(provider.name().to_string(), true)]),
        None => Ok(vec![]),
    }
}
