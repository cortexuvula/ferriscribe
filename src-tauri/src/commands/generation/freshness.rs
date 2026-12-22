//! Generation freshness: authoritative, digest-based staleness verdicts for
//! the Generation tab, plus the Rust-owned effective-input digest builders
//! shared by the generation commands (write side) and the freshness read.
//!
//! Contract (spec 2026-09-11):
//! - **Rust owns the effective inputs.** The canonical `input_digest` is
//!   built here from live frontend values + current settings + resolved
//!   template/specialty + the source content the type is derived from —
//!   exactly what generation consumes. Generation commands persist the
//!   digest atomically with their output; the read side rebuilds it from
//!   the CURRENT row + CURRENT settings + the LIVE frontend values. The
//!   frontend never computes or caches digests, and a just-succeeded
//!   generation is never assumed current.
//! - **PHI-free, read-only.** `get_generation_freshness` returns per-type
//!   `{status: fresh|stale|unknown, reasons: [...]}` with non-content
//!   reason codes only. It takes no generation lock and writes nothing.
//! - **Missing provenance is never current.** A type with no provenance
//!   row (legacy outputs, generations pre-dating the table) is `unknown`
//!   with reason `missing_provenance`.
//! - **SOAP-derived types** (referral, letter) bind their SOURCE: fresh
//!   only while `source_digest == digest(recordings.soap_note)`. A
//!   hand-edited or regenerated SOAP note flags downstream outputs stale.
//! - **Peer mirrors the transcript** (its true input), not the SOAP note.
//! - **Output binding.** If the stored output no longer digests to the
//!   recorded `output_digest` (hand edit, editor autosave), the verdict is
//!   `unknown`/`output_modified` — provenance can no longer speak for an
//!   edited document.

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::sync::Arc;
use uuid::Uuid;

use medical_core::error::{AppError, AppResult};
use medical_core::types::PatientContext;
use medical_core::types::recording::Recording;
use medical_core::types::settings::AppConfig;

use super::helpers::{fold_structured_context, patient_context_is_empty, resolve_soap_template};
use crate::state::AppState;

// ---------------------------------------------------------------------------
// Digest primitives
// ---------------------------------------------------------------------------

/// Canonical SHA-256 of a value's JSON serialization. Struct field order
/// is the canonical key order — the serialize side is plain data structs,
/// so this is stable across runs. One-way: a digest cannot leak content.
pub(super) fn digest_json(value: &impl Serialize) -> String {
    // Serialization of these plain data structs cannot fail; on the
    // impossible failure path an empty-byte digest is still deterministic.
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    format!("{:x}", hasher.finalize())
}

pub(super) fn digest_str(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Digest of a stored text column; trimmed-empty/absent → None (a missing
/// source contributes nothing to any input).
///
/// Trim normalization is the digest CONTRACT for every text compared
/// against a stored column: the read side trims before hashing, so every
/// write-side digest of text that will be read back (provenance
/// `output_digest`, SOAP-derived `source_digest`) must go through this
/// variant — hashing the raw text made a generated output ending in "\n"
/// (`strip_markdown` does not trim) read `output_modified` immediately
/// after generation.
pub(super) fn text_digest(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(digest_str)
}

// ---------------------------------------------------------------------------
// Effective-input builders — THE shared truth for write and read sides
// ---------------------------------------------------------------------------

/// Settings that change generation output. Part of every type's effective
/// input — a settings change invalidates every proven output.
/// (Struct field order is the canonical JSON key order; never reorder.)
#[derive(Serialize)]
pub(super) struct EffectiveSettings<'a> {
    pub ai_model: &'a str,
    pub temperature: f32,
    pub soap_template: String,
    pub icd_version: &'a medical_core::types::settings::IcdVersion,
    pub specialty: Option<&'a str>,
    pub custom_prompt: Option<&'a str>,
}

impl<'a> EffectiveSettings<'a> {
    fn soap(config: &'a AppConfig, template_request: Option<&str>) -> Self {
        Self {
            ai_model: &config.ai_model,
            temperature: config.temperature,
            soap_template: format!("{:?}", resolve_soap_template(template_request, config)),
            icd_version: &config.icd_version,
            specialty: config.specialty.as_deref(),
            custom_prompt: config.custom_soap_prompt.as_deref(),
        }
    }

    fn simple(config: &'a AppConfig, custom_prompt: Option<&'a str>) -> Self {
        Self {
            ai_model: &config.ai_model,
            temperature: config.temperature,
            soap_template: String::new(),
            icd_version: &config.icd_version,
            specialty: config.specialty.as_deref(),
            custom_prompt,
        }
    }
}

/// The freeform-context component shared by the derived types: the F2 Rust
/// fold (structured fields + freeform context), identical on the write
/// side (generation commands) and the read side (freshness).
fn folded_context(
    patient_context: Option<&PatientContext>,
    context: Option<&str>,
) -> Option<String> {
    fold_structured_context(
        patient_context.filter(|pc| !patient_context_is_empty(pc)),
        context.map(str::trim).filter(|c| !c.is_empty()),
    )
}

/// Effective-input digest for the SOAP note.
///
/// `template_request` is the explicit template override (None from the
/// Generate tab — same as `generate_soap` receives).
pub(super) fn soap_input_digest(
    recording: &Recording,
    config: &AppConfig,
    template_request: Option<&str>,
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
) -> String {
    let input = serde_json::json!({
        "v": 1,
        "transcript": text_digest(recording.transcript.as_deref()),
        // Post-F1: SOAP's freeform context is notes + OCR only; structured
        // fields travel exclusively via patient_context below.
        "context": context.map(str::trim).filter(|c| !c.is_empty()),
        "patient_context": patient_context.filter(|pc| !patient_context_is_empty(pc)),
        "settings": EffectiveSettings::soap(config, template_request),
    });
    digest_json(&input)
}

/// Effective-input digest for the referral letter.
pub(super) fn referral_input_digest(
    context_folded: Option<&str>,
    recipient_type: Option<&str>,
    urgency: Option<&str>,
    config: &AppConfig,
) -> String {
    let input = serde_json::json!({
        "v": 1,
        "context": context_folded,
        "doc": {
            "recipient_type": recipient_type.unwrap_or("Specialist"),
            "urgency": urgency.unwrap_or("routine"),
        },
        "settings": EffectiveSettings::simple(config, config.custom_referral_prompt.as_deref()),
    });
    digest_json(&input)
}

/// Effective settings for patient letters.
///
/// Pruned to fields that actually influence `build_letter_prompt`:
/// - `icd_version` is excluded (letters do not generate billing codes).
/// - When an audience is selected (`audience_id.is_some()`), `specialty` and
///   `custom_prompt` are excluded because `build_letter_prompt` ignores both
///   when an audience prompt is active.
#[derive(Serialize)]
struct LetterEffectiveSettings<'a> {
    ai_model: &'a str,
    temperature: f32,
    specialty: Option<&'a str>,
    custom_prompt: Option<&'a str>,
}

/// Resolved audience input for [`letter_input_digest`].
///
/// Binds the audience's actual content (`name`, `system_prompt`, `user_template`),
/// not just its UUID, so editing an audience marks previously generated letters
/// stale. A deleted/missing audience hashes a distinct `"missing"` sentinel so
/// it can never collide with a previously resolved audience and falsely report
/// `Fresh`.
#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum LetterAudienceDigestInput<'a> {
    None,
    Resolved {
        id: Uuid,
        name: &'a str,
        system_prompt: &'a str,
        user_template: Option<&'a str>,
    },
    Missing {
        id: Uuid,
    },
}

/// Effective-input digest for the patient letter.
pub(super) fn letter_input_digest(
    context_folded: Option<&str>,
    letter_type: Option<&str>,
    audience: &LetterAudienceDigestInput<'_>,
    config: &AppConfig,
) -> String {
    let has_audience = !matches!(audience, LetterAudienceDigestInput::None);
    let normalized_letter_type = letter_type
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("follow-up");
    let settings = LetterEffectiveSettings {
        ai_model: &config.ai_model,
        temperature: config.temperature,
        specialty: if has_audience {
            None
        } else {
            config.specialty.as_deref()
        },
        custom_prompt: if has_audience {
            None
        } else {
            config.custom_letter_prompt.as_deref()
        },
    };
    let input = serde_json::json!({
        "v": 2,
        "context": context_folded,
        "doc": {
            "letter_type": normalized_letter_type,
            "audience": audience,
        },
        "settings": settings,
    });
    digest_json(&input)
}

/// Effective-input digest for the peer discussion note (transcript-based).
pub(super) fn peer_input_digest(
    recording: &Recording,
    context_folded: Option<&str>,
    physician_name: &str,
    specialty: &str,
    reason: &str,
    config: &AppConfig,
) -> String {
    let input = serde_json::json!({
        "v": 1,
        "transcript": text_digest(recording.transcript.as_deref()),
        "context": context_folded,
        "doc": {
            "physician_name": physician_name,
            "specialty": specialty,
            "reason": reason,
        },
        "settings": EffectiveSettings::simple(
            config,
            config.custom_peer_discussion_prompt.as_deref(),
        ),
    });
    digest_json(&input)
}

// ---------------------------------------------------------------------------
// Freshness read: wire types
// ---------------------------------------------------------------------------

/// Freshness verdict for one document type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FreshnessStatus {
    Fresh,
    Stale,
    Unknown,
}

/// Per-type result. `reasons` are non-content reason codes (stable strings
/// the frontend may group on); never clinical text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FreshnessVerdict {
    pub status: FreshnessStatus,
    pub reasons: Vec<&'static str>,
}

impl FreshnessVerdict {
    fn fresh() -> Self {
        Self {
            status: FreshnessStatus::Fresh,
            reasons: vec![],
        }
    }
    fn with_reasons(status: FreshnessStatus, reasons: Vec<&'static str>) -> Self {
        Self { status, reasons }
    }
}

/// Wire shape of the freshness command: one entry per surfaced document
/// type, keyed by the same snake_case names the frontend uses.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FreshnessReport {
    pub soap: FreshnessVerdict,
    pub referral: FreshnessVerdict,
    pub letter: FreshnessVerdict,
    pub peer_discussion: FreshnessVerdict,
}

/// Live document inputs from the Generation tab, mirroring the generate
/// commands' parameters. Fields a type doesn't use are ignored when
/// building its effective input. CamelCase on the wire (Tauri convention).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentDocInputs {
    /// Freeform supporting-context text (post-F1: for SOAP this carries
    /// only notes + OCR — never structured fields).
    pub context: Option<String>,
    pub patient_context: Option<PatientContext>,
    /// Explicit SOAP template request (Generate tab always passes null;
    /// kept for parity with `generate_soap`).
    pub template: Option<String>,
    pub letter_type: Option<String>,
    pub audience_id: Option<Uuid>,
    pub recipient_type: Option<String>,
    pub urgency: Option<String>,
    pub physician_name: Option<String>,
    pub specialty: Option<String>,
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// Freshness read: command
// ---------------------------------------------------------------------------

/// `get_generation_freshness` — read-only freshness verdicts for the four
/// surfaced document types.
///
/// Takes NO generation lock and writes nothing; generation commands own
/// provenance writes (inside their lock, atomically with the output).
#[tauri::command]
pub async fn get_generation_freshness(
    state: tauri::State<'_, AppState>,
    recording_id: String,
    inputs: CurrentDocInputs,
) -> AppResult<FreshnessReport> {
    let uuid = Uuid::parse_str(&recording_id)
        .map_err(|e| AppError::InvalidInput(format!("Invalid recording ID: {e}")))?;

    // Single blocking task, single pooled connection: recording + settings
    // load, provenance reads, and verdict computation (in-memory test
    // pools are max_size=1 — two tasks would deadlock on the pool).
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || -> AppResult<FreshnessReport> {
        let conn = db.conn()?;
        // Same semantics as the generation loader: active-only recording
        // lookup (tombstoned rows are invisible), migrated config.
        let recording = medical_db::recordings::RecordingsRepo::get_by_id_active(&conn, &uuid)?;
        let mut config = medical_db::settings::SettingsRepo::load_config(&conn)?;
        config.migrate();
        Ok(compute_report(&conn, &recording, &config, &inputs))
    })
    .await
    .map_err(crate::commands::join_err)?
}

// ---------------------------------------------------------------------------
// Freshness read: verdict computation (pure over its inputs — test seam)
// ---------------------------------------------------------------------------

fn compute_report(
    conn: &rusqlite::Connection,
    recording: &Recording,
    config: &AppConfig,
    inputs: &CurrentDocInputs,
) -> FreshnessReport {
    use medical_db::generation_provenance::GenerationProvenanceRepo as Repo;

    let _t_digest = text_digest(recording.transcript.as_deref());
    let s_digest = text_digest(recording.soap_note.as_deref());

    // ── SOAP ────────────────────────────────────────────────────────────
    let soap_now = soap_input_digest(
        recording,
        config,
        inputs.template.as_deref(),
        inputs.context.as_deref(),
        inputs.patient_context.as_ref(),
    );
    let soap_verdict = match Repo::get(conn, recording.id, "soap") {
        Ok(None) | Err(_) => unknown_read("missing_provenance"),
        Ok(Some(p)) => {
            if s_digest.as_deref() != Some(p.output_digest.as_str()) {
                FreshnessVerdict::with_reasons(FreshnessStatus::Unknown, vec!["output_modified"])
            } else if p.input_digest != soap_now {
                FreshnessVerdict::with_reasons(FreshnessStatus::Stale, vec!["inputs_changed"])
            } else {
                FreshnessVerdict::fresh()
            }
        }
    };

    // ── Referral (SOAP-derived) ─────────────────────────────────────────
    let folded = folded_context(inputs.patient_context.as_ref(), inputs.context.as_deref());
    let referral_now = referral_input_digest(
        folded.as_deref(),
        inputs.recipient_type.as_deref(),
        inputs.urgency.as_deref(),
        config,
    );
    let referral_verdict = derived_verdict(
        Repo::get(conn, recording.id, "referral"),
        &referral_now,
        recording.referral.as_deref(),
        Some(s_digest.as_deref()),
    );

    // ── Letter (SOAP-derived) ───────────────────────────────────────────
    let letter_audience_row = inputs
        .audience_id
        .and_then(|id| medical_db::LetterAudiencesRepo::get_by_id(conn, &id).ok());
    let letter_audience = match (inputs.audience_id, letter_audience_row.as_ref()) {
        (None, _) => LetterAudienceDigestInput::None,
        (Some(id), Some(aud)) => LetterAudienceDigestInput::Resolved {
            id,
            name: &aud.name,
            system_prompt: &aud.system_prompt,
            user_template: aud.user_template.as_deref(),
        },
        (Some(id), None) => LetterAudienceDigestInput::Missing { id },
    };
    let letter_now = letter_input_digest(
        folded.as_deref(),
        inputs.letter_type.as_deref(),
        &letter_audience,
        config,
    );
    let letter_verdict = derived_verdict(
        Repo::get(conn, recording.id, "letter"),
        &letter_now,
        recording.letter.as_deref(),
        Some(s_digest.as_deref()),
    );

    // ── Peer discussion (transcript-mirroring) ──────────────────────────
    let peer_now = peer_input_digest(
        recording,
        folded.as_deref(),
        inputs.physician_name.as_deref().unwrap_or(""),
        inputs.specialty.as_deref().unwrap_or(""),
        inputs.reason.as_deref().unwrap_or(""),
        config,
    );
    let peer_verdict = derived_verdict(
        Repo::get(conn, recording.id, "peer_discussion"),
        &peer_now,
        recording.peer_discussion.as_deref(),
        None, // transcript-based: no SOAP source binding
    );

    FreshnessReport {
        soap: soap_verdict,
        referral: referral_verdict,
        letter: letter_verdict,
        peer_discussion: peer_verdict,
    }
}

/// Verdict for a derived type: output binding + own-input + source checks.
///
/// `source_digest_now`:
/// - `None` when the doc type has no SOAP source binding (`peer_discussion`).
/// - `Some(Some(hash))` when SOAP-derived and a non-empty SOAP note exists.
/// - `Some(None)` when SOAP-derived and the source SOAP note was cleared/emptied
///   (so a provenance row with `source_digest = Some(old_hash)` flags
///   `source_changed` / `Stale` instead of falsely reporting `Fresh`, P2-21).
fn derived_verdict(
    provenance: Result<
        Option<medical_db::generation_provenance::GenerationProvenance>,
        medical_db::DbError,
    >,
    input_digest_now: &str,
    stored_output: Option<&str>,
    source_digest_now: Option<Option<&str>>,
) -> FreshnessVerdict {
    let p = match provenance {
        Ok(None) | Err(_) => return unknown_read("missing_provenance"),
        Ok(Some(p)) => p,
    };

    let mut reasons: Vec<&'static str> = Vec::new();
    let out_now = text_digest(stored_output);
    if out_now.as_deref() != Some(p.output_digest.as_str()) {
        reasons.push("output_modified");
    }
    if p.input_digest != input_digest_now {
        reasons.push("inputs_changed");
    }
    if let Some(current_source) = source_digest_now
        && p.source_digest.as_deref() != current_source
    {
        reasons.push("source_changed");
    }

    if reasons.is_empty() {
        FreshnessVerdict::fresh()
    } else if reasons.contains(&"output_modified") && reasons.len() == 1 {
        FreshnessVerdict::with_reasons(FreshnessStatus::Unknown, reasons)
    } else {
        // Any input-side change is stale (the user can regenerate); a lone
        // output_modified is the only unknown (provenance cannot vouch).
        FreshnessVerdict::with_reasons(FreshnessStatus::Stale, reasons)
    }
}

/// Unknown verdict on a failed provenance read — never claim freshness
/// from a DB error.
fn unknown_read(reason: &'static str) -> FreshnessVerdict {
    FreshnessVerdict::with_reasons(FreshnessStatus::Unknown, vec![reason])
}

#[cfg(test)]
pub(crate) fn compute_report_for_test(
    conn: &rusqlite::Connection,
    recording: &Recording,
    config: &AppConfig,
    inputs: &CurrentDocInputs,
) -> FreshnessReport {
    compute_report(conn, recording, config, inputs)
}

#[cfg(test)]
mod tests {
    // The 9-case acceptance matrix lives in freshness_acceptance.rs.
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_core::types::settings::IcdVersion;
    use medical_db::generation_provenance::{GenerationProvenanceRepo, ProvenanceInsert};

    #[test]
    fn soap_freshness_invalidates_across_icd9_icd10_and_icd11_switches() {
        let db = medical_db::Database::open_in_memory().expect("in-memory db");
        let conn = db.conn().expect("conn");

        let mut rec = Recording::new("Visit", "/tmp/visit.wav".into());
        rec.transcript = Some("Patient with essential hypertension.".into());
        rec.soap_note =
            Some("S: HTN\nO: BP 148/92\nA: Essential hypertension\nP: Lisinopril".into());
        medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("insert recording");

        let mut cfg = AppConfig::default();
        cfg.icd_version = IcdVersion::Icd9;
        let digest_9 = soap_input_digest(&rec, &cfg, None, None, None);

        cfg.icd_version = IcdVersion::Icd10;
        let digest_10 = soap_input_digest(&rec, &cfg, None, None, None);

        cfg.icd_version = IcdVersion::Icd11;
        let digest_11 = soap_input_digest(&rec, &cfg, None, None, None);

        assert_ne!(
            digest_9, digest_10,
            "icd9 -> icd10 must change SOAP input digest"
        );
        assert_ne!(
            digest_10, digest_11,
            "icd10 -> icd11 must change SOAP input digest"
        );
        assert_ne!(
            digest_9, digest_11,
            "icd9 -> icd11 must change SOAP input digest"
        );

        // Record provenance under ICD-9 and verify switching to ICD-10 or ICD-11 marks SOAP stale.
        let prov = ProvenanceInsert {
            recording_id: rec.id,
            doc_type: "soap",
            ai_provider: "ollama".into(),
            ai_model: "test-model".into(),
            input_digest: digest_9,
            output_digest: text_digest(rec.soap_note.as_deref()).unwrap(),
            source_digest: None,
        };
        GenerationProvenanceRepo::upsert(&conn, &prov).expect("upsert provenance");

        let inputs = CurrentDocInputs::default();
        cfg.icd_version = IcdVersion::Icd9;
        let fresh = compute_report(&conn, &rec, &cfg, &inputs);
        assert_eq!(fresh.soap.status, FreshnessStatus::Fresh);

        cfg.icd_version = IcdVersion::Icd10;
        let stale_10 = compute_report(&conn, &rec, &cfg, &inputs);
        assert_eq!(stale_10.soap.status, FreshnessStatus::Stale);
        assert!(stale_10.soap.reasons.contains(&"inputs_changed"));

        cfg.icd_version = IcdVersion::Icd11;
        let stale_11 = compute_report(&conn, &rec, &cfg, &inputs);
        assert_eq!(stale_11.soap.status, FreshnessStatus::Stale);
        assert!(stale_11.soap.reasons.contains(&"inputs_changed"));
    }

    /// P2-21 regression: clearing the source SOAP note must mark SOAP-derived
    /// documents (referral, letter) as `Stale` (`source_changed`) while leaving
    /// transcript-based `peer_discussion` `Fresh`.
    #[test]
    fn clearing_soap_note_marks_referral_and_letter_stale_not_peer_discussion() {
        let db = medical_db::Database::open_in_memory().expect("in-memory db");
        let conn = db.conn().expect("conn");

        let mut rec = Recording::new("Visit", "/tmp/visit.wav".into());
        rec.transcript = Some("Patient reports knee pain.".into());
        rec.soap_note = Some("S: Knee pain\nA: OA\nP: Physio".into());
        rec.referral = Some("Dear Orthopedics, please evaluate knee OA.".into());
        rec.letter = Some("To whom it may concern: patient has knee OA.".into());
        rec.peer_discussion = Some("Discussed conservative management with Dr. Patel.".into());
        medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("insert recording");

        let cfg = AppConfig::default();
        let inputs = CurrentDocInputs::default();
        let soap_digest = text_digest(rec.soap_note.as_deref()).unwrap();

        let ref_in = referral_input_digest(None, None, None, &cfg);
        GenerationProvenanceRepo::upsert(
            &conn,
            &ProvenanceInsert {
                recording_id: rec.id,
                doc_type: "referral",
                ai_provider: "ollama".into(),
                ai_model: "test-model".into(),
                input_digest: ref_in,
                output_digest: text_digest(rec.referral.as_deref()).unwrap(),
                source_digest: Some(soap_digest.clone()),
            },
        )
        .unwrap();

        let let_in = letter_input_digest(None, None, &LetterAudienceDigestInput::None, &cfg);
        GenerationProvenanceRepo::upsert(
            &conn,
            &ProvenanceInsert {
                recording_id: rec.id,
                doc_type: "letter",
                ai_provider: "ollama".into(),
                ai_model: "test-model".into(),
                input_digest: let_in,
                output_digest: text_digest(rec.letter.as_deref()).unwrap(),
                source_digest: Some(soap_digest),
            },
        )
        .unwrap();

        let peer_in = peer_input_digest(&rec, None, "", "", "", &cfg);
        GenerationProvenanceRepo::upsert(
            &conn,
            &ProvenanceInsert {
                recording_id: rec.id,
                doc_type: "peer_discussion",
                ai_provider: "ollama".into(),
                ai_model: "test-model".into(),
                input_digest: peer_in,
                output_digest: text_digest(rec.peer_discussion.as_deref()).unwrap(),
                source_digest: None,
            },
        )
        .unwrap();

        // Baseline: all three are Fresh while SOAP note is intact.
        let before = compute_report(&conn, &rec, &cfg, &inputs);
        assert_eq!(before.referral.status, FreshnessStatus::Fresh);
        assert_eq!(before.letter.status, FreshnessStatus::Fresh);
        assert_eq!(before.peer_discussion.status, FreshnessStatus::Fresh);

        // Clear the SOAP note -> referral & letter must become Stale (`source_changed`),
        // while peer_discussion (transcript-bound) remains Fresh.
        rec.soap_note = None;
        let after_none = compute_report(&conn, &rec, &cfg, &inputs);
        assert_eq!(after_none.referral.status, FreshnessStatus::Stale);
        assert!(after_none.referral.reasons.contains(&"source_changed"));
        assert_eq!(after_none.letter.status, FreshnessStatus::Stale);
        assert!(after_none.letter.reasons.contains(&"source_changed"));
        assert_eq!(after_none.peer_discussion.status, FreshnessStatus::Fresh);

        // Whitespace-only SOAP note behaves identically.
        rec.soap_note = Some("   \n ".into());
        let after_blank = compute_report(&conn, &rec, &cfg, &inputs);
        assert_eq!(after_blank.referral.status, FreshnessStatus::Stale);
        assert!(after_blank.referral.reasons.contains(&"source_changed"));
        assert_eq!(after_blank.letter.status, FreshnessStatus::Stale);
        assert!(after_blank.letter.reasons.contains(&"source_changed"));
        assert_eq!(after_blank.peer_discussion.status, FreshnessStatus::Fresh);
    }

    #[test]
    fn letter_freshness_tracks_audience_content_deletion_and_prunes_irrelevant_settings() {
        let db = medical_db::Database::open_in_memory().expect("in-memory db");
        let conn = db.conn().expect("conn");

        let mut rec = Recording::new("Visit", "/tmp/visit.wav".into());
        rec.transcript = Some("Patient reports knee pain.".into());
        rec.soap_note = Some("S: Knee pain\nA: OA\nP: Physio".into());
        rec.letter = Some("Dear Patient, follow up for knee OA.".into());
        medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("insert recording");

        let mut audience = medical_core::types::LetterAudience::new(
            "Employer",
            "Write a brief return-to-work letter.",
            Some("Draft {letter_type} from:\n{soap_note}".into()),
        );
        medical_db::LetterAudiencesRepo::upsert(&conn, &audience).expect("insert audience");

        let mut cfg = AppConfig::default();
        cfg.icd_version = IcdVersion::Icd9;
        cfg.specialty = Some("family-medicine".into());
        cfg.custom_letter_prompt = Some("Custom default prompt".into());

        let soap_digest = text_digest(rec.soap_note.as_deref()).unwrap();
        let resolved = LetterAudienceDigestInput::Resolved {
            id: audience.id,
            name: &audience.name,
            system_prompt: &audience.system_prompt,
            user_template: audience.user_template.as_deref(),
        };
        let let_in = letter_input_digest(None, Some("   "), &resolved, &cfg);
        GenerationProvenanceRepo::upsert(
            &conn,
            &ProvenanceInsert {
                recording_id: rec.id,
                doc_type: "letter",
                ai_provider: "ollama".into(),
                ai_model: "test-model".into(),
                input_digest: let_in,
                output_digest: text_digest(rec.letter.as_deref()).unwrap(),
                source_digest: Some(soap_digest),
            },
        )
        .unwrap();

        let inputs = CurrentDocInputs {
            audience_id: Some(audience.id),
            letter_type: None, // whitespace-only write normalized identically to None
            ..Default::default()
        };

        // Baseline: Fresh
        assert_eq!(
            compute_report(&conn, &rec, &cfg, &inputs).letter.status,
            FreshnessStatus::Fresh
        );

        // Changing ICD version, specialty, and custom_letter_prompt while an
        // audience is selected MUST keep letter Fresh (build_letter_prompt ignores them).
        cfg.icd_version = IcdVersion::Icd10;
        cfg.specialty = Some("cardiology".into());
        cfg.custom_letter_prompt = Some("Different custom prompt".into());
        assert_eq!(
            compute_report(&conn, &rec, &cfg, &inputs).letter.status,
            FreshnessStatus::Fresh,
            "icd_version, specialty, and custom_letter_prompt must not stale an audience letter"
        );

        // Editing the audience's system_prompt must mark the letter Stale!
        audience.system_prompt = "Updated return-to-work guidance.".into();
        medical_db::LetterAudiencesRepo::upsert(&conn, &audience).expect("update audience");
        let after_edit = compute_report(&conn, &rec, &cfg, &inputs);
        assert_eq!(after_edit.letter.status, FreshnessStatus::Stale);
        assert!(after_edit.letter.reasons.contains(&"inputs_changed"));

        // Reverting the audience's system_prompt restores Fresh.
        audience.system_prompt = "Write a brief return-to-work letter.".into();
        medical_db::LetterAudiencesRepo::upsert(&conn, &audience).expect("revert audience");
        assert_eq!(
            compute_report(&conn, &rec, &cfg, &inputs).letter.status,
            FreshnessStatus::Fresh
        );

        // Deleting the selected audience must hash the missing sentinel -> Stale!
        medical_db::LetterAudiencesRepo::delete(&conn, &audience.id).expect("delete audience");
        let after_delete = compute_report(&conn, &rec, &cfg, &inputs);
        assert_eq!(
            after_delete.letter.status,
            FreshnessStatus::Stale,
            "deleted audience must never falsely match Fresh"
        );
        assert!(after_delete.letter.reasons.contains(&"inputs_changed"));
    }

    #[test]
    fn letter_without_audience_tracks_specialty_and_custom_prompt_but_not_icd_version() {
        let mut cfg = AppConfig::default();
        cfg.icd_version = IcdVersion::Icd9;
        cfg.specialty = Some("family-medicine".into());
        cfg.custom_letter_prompt = Some("Prompt A".into());

        let base = letter_input_digest(None, None, &LetterAudienceDigestInput::None, &cfg);

        // Changing ICD version does not change letter digest
        cfg.icd_version = IcdVersion::Icd11;
        let after_icd = letter_input_digest(None, None, &LetterAudienceDigestInput::None, &cfg);
        assert_eq!(base, after_icd, "icd_version must not affect letter digest");

        // Changing specialty DOES change letter digest when no audience is selected
        cfg.specialty = Some("pediatrics".into());
        let after_spec = letter_input_digest(None, None, &LetterAudienceDigestInput::None, &cfg);
        assert_ne!(
            base, after_spec,
            "specialty must invalidate default (no-audience) letter"
        );

        // Changing custom_letter_prompt DOES change letter digest when no audience is selected
        cfg.specialty = Some("family-medicine".into());
        cfg.custom_letter_prompt = Some("Prompt B".into());
        let after_custom = letter_input_digest(None, None, &LetterAudienceDigestInput::None, &cfg);
        assert_ne!(
            base, after_custom,
            "custom_letter_prompt must invalidate default (no-audience) letter"
        );
    }
}
