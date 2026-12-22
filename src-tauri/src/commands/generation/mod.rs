//! Tauri commands for AI-powered document generation (SOAP, referral, letter, synopsis).
//!
//! Each command lives in its own submodule; helpers shared between them sit in
//! [`helpers`]. Tauri command names and the public path
//! `commands::generation::*` are unchanged from the pre-split layout.

use serde::{Deserialize, Serialize};

use medical_core::error::AppError;

#[cfg(test)]
mod e2_frontend_bridge_tests;
#[cfg(test)]
mod e2_journey_tests;
#[cfg(test)]
mod e2_ownership_tests;
pub mod e2_publish;
#[cfg(test)]
mod e2_stt_backup_tests;
pub mod freshness;
#[cfg(test)]
pub mod freshness_acceptance;
#[cfg(test)]
pub mod freshness_acceptance2;
mod helpers;
pub mod letter;
pub mod letter_writer;
pub mod peer_discussion;
pub mod referral;
pub mod soap;
#[cfg(feature = "synthetic-native")]
pub(crate) mod stage19;
pub(super) mod stream;
pub mod synopsis;
#[cfg(test)]
pub(crate) mod test_helpers;

// Re-exposed for `commands::pipeline`, which validates the same payload before
// kicking off its own generation flow.
pub(super) use helpers::validate_patient_context;

// Re-exposed for `commands::letter_audiences`, which shares the exact same
// character-count cap on audience prompts as generation time.
pub(crate) use helpers::ensure_audience_prompt_within_cap;

// Re-exposed for `commands::ocr`, which needs to resolve the configured AI
// provider before calling the OCR pipeline.

// ---------------------------------------------------------------------------
// Input size bounds
// ---------------------------------------------------------------------------

/// Maximum size of a user-supplied `context` string (roughly ~12k tokens).
/// Prevents pasting multi-megabyte documents that would blow past provider
/// token limits or cause excessive memory usage.
pub(crate) const MAX_CONTEXT_CHARS: usize = 50_000;

/// Maximum length of a `letter_type` field (e.g. "Follow-up & Return-to-Work").
pub(super) const MAX_LETTER_TYPE_CHARS: usize = 120;

/// Per-list item count cap on `PatientContext`. Generous against realistic
/// clinical input; exists to reject pathological payloads.
pub(super) const PATIENT_CTX_MAX_ITEMS_PER_LIST: usize = 50;

/// Per-item character cap on `PatientContext` entries. A single med string
/// like "Lisinopril 10mg PO daily once in the morning with food" is well
/// under this; an entry over 500 chars is malformed input.
pub(super) const PATIENT_CTX_MAX_ITEM_CHARS: usize = 500;

/// Maximum size of a recording transcript we will send to a provider.
/// A 2-hour transcript at ~150 wpm is ~180k chars; 500k gives comfortable
/// headroom while still catching obviously-corrupt or runaway inputs.
pub(super) const MAX_TRANSCRIPT_CHARS: usize = 500_000;

/// Maximum size of a SOAP note re-fed into downstream document generation
/// (referral / letter / synopsis). SOAP notes are AI-generated, so this is
/// a sanity upper bound rather than an expected boundary.
pub(super) const MAX_SOAP_NOTE_CHARS: usize = 500_000;

/// Maximum size of a source document (e.g. OCR'd text) accepted by the
/// standalone Letter Writer. Multi-page scans can run long, so this matches
/// the SOAP/transcript headroom; it exists to reject pathological input.
pub(super) const MAX_DOCUMENT_CHARS: usize = 500_000;

// ---------------------------------------------------------------------------
// Progress event payload
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GenerationProgress {
    #[serde(rename = "type")]
    pub doc_type: String,
    pub status: String,
    pub recording_id: String,
    /// Omitted from the JSON when absent; defaults back to `None` on
    /// deserialize (the mobile registry ignores it either way).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub progress: Option<GenerationProgressStats>,
}

/// Live throughput stats for an in-flight streaming generation.
/// Counts and durations only — never content (AGENTS.md PHI rule).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct GenerationProgressStats {
    /// Approximate tokens streamed so far (one SSE delta ≈ one token;
    /// the persisted generation stat remains exact via the usage chunk).
    pub tokens: u64,
    /// Ms since the first streamed chunk.
    pub elapsed_ms: u64,
    /// Tokens/sec since the first streamed chunk.
    pub tokens_per_second: f64,
}

/// Typed producer outcome crossing Rust → Tauri IPC → TypeScript (W1).
///
/// `"applied"` — output auto-applied cleanly (text is the generated text).
/// `"draft_retained"` — clinician edits were kept; the output is stored as
/// an encrypted `unapplied` draft (`draft_id` names it).
/// `"preservation_failed"` — the output could not be persisted; it is held
/// in bounded session retry memory (`job_id` names it; Retry Save Draft).
///
/// No caller receives a bare `Ok(String)` for a non-applied outcome, and
/// no consumer may show a success toast/chime for a non-applied outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GenerationOutcome {
    pub outcome: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_reason: Option<String>,
}

impl GenerationOutcome {
    pub(crate) fn applied(text: String) -> Self {
        Self {
            outcome: "applied".into(),
            text,
            draft_id: None,
            job_id: None,
            conflict_reason: None,
        }
    }

    pub(crate) fn draft_retained(
        text: String,
        draft_id: impl Into<String>,
        conflict_reason: impl Into<String>,
    ) -> Self {
        Self {
            outcome: "draft_retained".into(),
            text,
            draft_id: Some(draft_id.into()),
            job_id: None,
            conflict_reason: Some(conflict_reason.into()),
        }
    }

    pub(crate) fn preservation_failed(
        text: String,
        job_id: impl Into<String>,
        conflict_reason: impl Into<String>,
    ) -> Self {
        Self {
            outcome: "preservation_failed".into(),
            text,
            draft_id: None,
            job_id: Some(job_id.into()),
            conflict_reason: Some(conflict_reason.into()),
        }
    }

    pub(crate) fn is_applied(&self) -> bool {
        self.outcome == "applied"
    }
}

/// Emit the truthful terminal `generation-progress` status for a typed
/// producer outcome (W1): `completed` ONLY for `applied`; the distinct
/// `draft_retained` / `preservation_failed` statuses otherwise — never a
/// misleading "completed" for non-applied output.
pub(super) fn emit_outcome_progress(
    app: &tauri::AppHandle,
    doc_type: &str,
    recording_id: &str,
    outcome: &GenerationOutcome,
) {
    use tauri::Emitter;
    let status = match outcome.outcome.as_str() {
        "applied" => crate::job_stages::COMPLETED,
        "draft_retained" => crate::job_stages::DRAFT_RETAINED,
        "preservation_failed" => crate::job_stages::PRESERVATION_FAILED,
        _ => crate::job_stages::COMPLETED,
    };
    let _ = app.emit(
        "generation-progress",
        GenerationProgress {
            doc_type: doc_type.into(),
            status: status.into(),
            recording_id: recording_id.to_string(),
            progress: None,
        },
    );
}

/// Format an error for a `generation-progress` "failed" event. Falls back to a
/// kind-tagged placeholder when `unwrap_app_error_message_ref` returns an empty
/// or whitespace-only string, so the frontend never sees just `"failed: "`.
pub(super) fn format_progress_error(err: &AppError) -> String {
    let msg = crate::commands::unwrap_app_error_message_ref(err);
    let trimmed = msg.trim();
    if trimmed.is_empty() {
        format!(
            "{}: unknown error ({})",
            crate::job_stages::FAILED,
            err.kind_str()
        )
    } else {
        format!("{}: {}", crate::job_stages::FAILED, trimmed)
    }
}
