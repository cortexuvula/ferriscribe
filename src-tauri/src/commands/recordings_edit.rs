//! Edit-save flow: persist user edits to a recording's text fields.
//!
//! Used by EditorTab when the clinician edits the SOAP / referral /
//! letter / transcript directly in the app. Each call also wires
//! into the training-corpus pipeline when the field is `soap_note`
//! and capture is enabled.

use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_db::Connection;
use medical_db::generations::GenerationsRepo;
use uuid::Uuid;

use crate::state::AppState;

// `Manager` provides `AppHandle::state::<T>()` used by the content-sync push.
use tauri::Manager;

/// Whitelist of fields that the frontend is allowed to edit. Anything
/// else returns an error. Keeps the surface tight; non-text fields like
/// patient_name, tags, metadata get their own commands.
const EDITABLE_FIELDS: &[&str] = &[
    "transcript",
    "soap_note",
    "referral",
    "letter",
    "peer_discussion",
    "chat",
];

/// Per-field character caps for edited content. Mirrors the generation
/// pipeline's `MAX_*_CHARS` bounds so a misbehaving/compromised frontend
/// can't store multi-megabyte strings that would later be re-fed to AI
/// providers or bloat the DB. Empty values (field-clear) bypass the cap.
/// Per-field character caps for edited content. Mirrors the generation
/// pipeline's `MAX_*_CHARS` bounds so a misbehaving/compromised frontend
/// can't store multi-megabyte strings that would later be re-fed to AI
/// providers or bloat the DB. Empty values (field-clear) bypass the cap.
///
/// The `_` arm is a fallback for forward-compat; the
/// `every_editable_field_has_explicit_cap` test guards that adding a field
/// to `EDITABLE_FIELDS` without an explicit cap here fails the test.
pub(crate) fn max_chars_for_field(field: &str) -> usize {
    match field {
        "transcript" => 500_000,
        "soap_note" | "referral" | "letter" | "peer_discussion" | "chat" => 500_000,
        _ => 50_000,
    }
}

/// Core save used by both the Tauri command and the restart-time pending
/// edit flush (`commands::restart`). Loads `capture_for_training` off the
/// async worker, then persists the edit. Content-sync push stays in the
/// command path only (it is a fire-and-forget debounced task — pointless
/// to spawn right before a restart exit).
pub(crate) async fn save_recording_field_core(
    db: &Arc<medical_db::Database>,
    recording_id: &str,
    field: &str,
    value: &str,
) -> AppResult<()> {
    // Load capture_for_training off the async worker — preserve the
    // `unwrap_or_default()` semantics so a settings load failure still lets
    // the edit go through without training capture. The JoinError itself is
    // surfaced as a real error (it indicates a panic).
    let capture = {
        let db_cfg = Arc::clone(db);
        tokio::task::spawn_blocking(move || -> bool {
            let conn = match db_cfg.conn() {
                Ok(c) => c,
                Err(_) => return false,
            };
            medical_db::settings::SettingsRepo::load_config(&conn)
                .unwrap_or_default()
                .capture_for_training
        })
        .await
        .map_err(crate::commands::join_err)?
    };
    let recording_id = recording_id.to_string();
    let field = field.to_string();
    let value = value.to_string();
    let db = Arc::clone(db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        save_recording_field_inner(
            Arc::clone(&db),
            &conn,
            &recording_id,
            &field,
            &value,
            capture,
        )
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Save a clinician-edited text field on a recording.
///
/// Thinly wraps [`save_recording_field_core`] + a best-effort content-sync
/// push so the inner logic can be unit-tested without `tauri::State`.
#[tauri::command]
pub async fn save_recording_field(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    recording_id: String,
    field: String,
    value: String,
) -> AppResult<()> {
    let db = state.db.clone();
    save_recording_field_core(&db, &recording_id, &field, &value).await?;

    // Best-effort content sync push (fire-and-forget, debounced ~2s). The
    // debounce coaleses back-to-back edits (e.g. the frontend saving SOAP
    // then referral within the same second) into a single push batch. The
    // owned `PairedConnection` is moved into the task and `ContentRemote`
    // borrows it from within the task scope, mirroring the condition-chip
    // push pattern.
    let app_clone = app.clone();
    let rec_id = recording_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let st = app_clone.state::<AppState>();
        if let Some((conn, bearer, client)) =
            crate::commands::content_sync::content_sync_target(&st).await
            && let Some(remote) =
                crate::content_remote::ContentRemote::from(&conn, Some(bearer), client)
        {
            let db = st.db.clone();
            let rec_id_clone = rec_id.clone();
            let push_result = tokio::task::spawn_blocking(move || -> AppResult<_> {
                let c = db.conn()?;
                crate::commands::content_sync::build_sync_recording(&c, &rec_id_clone)
            })
            .await;
            if let Ok(Ok(sync_rec)) = push_result {
                let _ = remote.push(vec![sync_rec]).await;
            }
        }
    });

    Ok(())
}

/// Inner logic — testable without `tauri::State`.
///
/// Steps:
///  1. Validate `field` against the whitelist.
///  2. Parse `recording_id` as UUID.
///  3. Persist the edit column-scoped ([`persist_edited_field`]).
///  4. If `field == "soap_note"` and `capture_enabled`, update the
///     matching generations row's `final_text` and spawn the
///     background edit-distance task.
pub fn save_recording_field_inner(
    db: Arc<medical_db::Database>,
    conn: &Connection,
    recording_id: &str,
    field: &str,
    value: &str,
    capture_enabled: bool,
) -> AppResult<()> {
    if !EDITABLE_FIELDS.contains(&field) {
        return Err(AppError::Other(format!(
            "field '{field}' is not editable; allowed: {EDITABLE_FIELDS:?}"
        )));
    }

    // Length cap: defend against unbounded text (defense-in-depth — the
    // frontend shouldn't send megabytes, but don't trust it). Empty values
    // (clearing a field) are allowed through.
    let max_chars = max_chars_for_field(field);
    if !value.is_empty() && value.chars().count() > max_chars {
        return Err(AppError::Other(format!(
            "field '{field}' value exceeds {max_chars} character limit (got {})",
            value.chars().count()
        )));
    }

    let id = Uuid::parse_str(recording_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;

    // Empty string means "clear the field" (SQL NULL); otherwise the value.
    let owned_value = if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    };

    persist_edited_field(conn, &id, field, owned_value.as_deref())?;

    // Training-corpus finalize hook. Only applies to soap_note (v1 captures
    // only SOAP). Best-effort — failures are logged but never returned to
    // the caller.
    if field == "soap_note" && capture_enabled {
        match GenerationsRepo::update_final_text(conn, id, "soap", value) {
            Ok(Some(g)) => {
                tracing::debug!(generation_id = %g.id, "updated final_text via edit-save");
                crate::commands::generation::soap::spawn_edit_distance_task(
                    db,
                    g.id,
                    g.draft_text.clone(),
                    value.to_owned(),
                );
            }
            Ok(None) => {
                // No generation row for this recording — capture was off when
                // the SOAP was generated. Nothing to update.
            }
            Err(e) => {
                tracing::warn!(
                    error_kind = crate::phi_safe_log::db_error_kind(&e),
                    sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(&e),
                    field = %field,
                    "edit-save finalize failed"
                );
            }
        }
    }

    Ok(())
}

/// Column-scoped persist for the editor path — the consumer-side twin of
/// [`RecordingsRepo::persist_producer_update`]. Writes ONLY the edited text
/// column (NULL when the field is cleared) plus, for transcript edits, the
/// metadata read-modify-write the transcript arm owns (segment removal +
/// fold evidence, computed against the row's CURRENT metadata inside this
/// transaction); bumps `updated_at` and stamps the edited field's revision
/// in the SAME transaction. The whole-row `RecordingsRepo::update` this
/// replaces carried a read-modify-write snapshot: a producer persist
/// (transcription, document generation) landing between the editor's read
/// and its write was silently reverted column-by-column.
fn persist_edited_field(
    conn: &Connection,
    id: &Uuid,
    field: &str,
    value: Option<&str>,
) -> AppResult<()> {
    // IMMEDIATE: the transcript arm's metadata read-modify-write must
    // serialize against concurrent metadata writers — the same discipline
    // `persist_producer_update` uses for its patch merge. Stage15 E1b:
    // the transaction is owned HERE (legacy wrapper); the new edit
    // protocol composes the same in-transaction core
    // ([`persist_edited_field_in_tx`]) inside the coordinator's
    // caller-owned transaction, so the two paths share one production
    // primitive — never a duplicated stronger replacement.
    let tx = medical_db::unchecked_transaction_immediate(conn)?;
    // E15-3 seam: the legacy wrapper stays on the LIVE clock.
    let now = chrono::Utc::now().to_rfc3339();
    persist_edited_field_in_tx(&tx, id, field, value, &now)?;
    tx.commit().map_err(medical_db::DbError::from)?;
    Ok(())
}

/// Caller-owned transaction core (Stage15 E1b, selected-e1-runtime-contract
/// §3): the editor's column-scoped write, transcript metadata arm, LWW
/// revision stamp and Stage14 identity advance, performed INSIDE the
/// caller's already-open IMMEDIATE transaction. No BEGIN, no COMMIT —
/// the caller (legacy wrapper or edit coordinator) owns the transaction
/// so a receipt INSERT can join the same atomic commit.
///
/// Semantics are byte-identical to the legacy wrapper: the whitelist
/// gate, transcript segment invalidation + fold evidence, `updated_at`
/// bump, strict revision stamp and identity advance are the SAME code,
/// extracted verbatim.
///
/// Stage15 closure E15-3 seam (FERRISCRIBE-STAGE15-CLOSE-20261112): the
/// timestamp is a DEEP-BOUNDARY PARAMETER. Production callers pass a
/// live `chrono::Utc::now().to_rfc3339()` value; the edit coordinator
/// computes it from its own (default-live) clock delegate so the
/// fixed-clock ABA oracle can freeze the persistence layer exactly. The
/// stamp is used verbatim — never recomputed inside this function.
pub(crate) fn persist_edited_field_in_tx(
    tx: &Connection,
    id: &Uuid,
    field: &str,
    value: Option<&str>,
    now_rfc3339: &str,
) -> AppResult<()> {
    // Column name comes from this closed mapping, never from the caller's
    // string (the field is whitelist-validated by the caller; this match is
    // the injection-safe second gate).
    let column = match field {
        "transcript" | "soap_note" | "referral" | "letter" | "peer_discussion" | "chat" => field,
        _ => {
            return Err(AppError::Other(format!(
                "field '{field}' is not editable; allowed: {EDITABLE_FIELDS:?}"
            )));
        }
    };

    let mut sets: Vec<String> = vec![format!("{column} = ?1")];
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> =
        vec![Box::new(value.map(str::to_string))];
    let mut next_idx = 2usize;

    let mut metadata_mutated = false;

    if field == "transcript" {
        // TRANSCRIPT SEGMENT INVALIDATION (review contract line C,
        // docs/reviews/transcript-render-2026-09-13, finding 2): saving an
        // edited transcript must drop the stale `transcript_segments`
        // metadata in the SAME transaction as the text save. Segments take
        // precedence over text parsing in the rich view, so retaining them
        // hid saved corrections behind the pre-edit words (a corrected dose
        // or negation appeared to revert despite a successful save). The
        // text (with its `[Speaker unassigned]` markers / speaker labels)
        // becomes the single source of truth until the next
        // retranscription re-persists fresh segments. Cleared by KEY
        // REMOVAL, not null-write: the frontend's shape validator treats a
        // null value the same as an absent key, but removal is the honest
        // state — there ARE no segments for this text.
        //
        // The metadata is read from the row's CURRENT value (never a stale
        // editor snapshot) inside this IMMEDIATE transaction.
        //
        // DIARIZATION FOLD EVIDENCE (hard-block design, legacy folded
        // transcripts): whether the cleared segments COULD have been folded
        // by the old `seg.speaker.or(last_speaker)` formatter is only
        // observable here — once the segments are removed, a folded span is
        // indistinguishable from the speaker's own speech in stored text.
        // Record it BEFORE the removal, in the same pass, as a closed
        // vocabulary value (content-free by construction: no span text, no
        // speaker labels, no counts). Three states, and unknown must stay
        // distinguishable from "no":
        //   "fold_possible"  — an unlabelled segment FOLLOWED a labelled one
        //                      (the only ordering the inheritance could
        //                      corrupt).
        //   "none_observed"  — segments were present and parseable, and
        //                      showed no such ordering.
        //   key ABSENT       — segments missing/unparseable at clear time:
        //                      UNKNOWN. Never guessed, never defaulted to
        //                      "none_observed" (stale/pre-flag recordings
        //                      must not silently read as clean). An existing
        //                      historical value is likewise left untouched —
        //                      the evidence was recorded when it existed.
        let current: Option<String> = tx
            .query_row(
                "SELECT metadata FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
                [&id.to_string()],
                |row| row.get(0),
            )
            .map_err(medical_db::DbError::from)?;
        let mut metadata: serde_json::Value = current
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        if !metadata.is_object() {
            metadata = serde_json::json!({});
        }
        let original_metadata = metadata.clone();
        let obj = metadata.as_object_mut().expect("just made an object");
        let fold_evidence = obj
            .get("transcript_segments")
            .and_then(diarization_fold_evidence);
        obj.remove("transcript_segments");
        if let Some(evidence) = fold_evidence {
            obj.insert(
                "diarization_fold_evidence".into(),
                serde_json::Value::String(evidence.as_str().to_owned()),
            );
        }
        metadata_mutated = metadata != original_metadata;
        sets.push(format!("metadata = ?{next_idx}"));
        params.push(Box::new(metadata.to_string()));
        next_idx += 1;
    }

    // Content change → row stamp moves (the changed-since delta query and
    // the wire builder's max(revision, row) rider both rely on it).
    // E15-3 seam: the stamp comes from the deep-boundary parameter.
    let now = now_rfc3339.to_string();
    sets.push(format!("updated_at = ?{next_idx}"));
    params.push(Box::new(now.clone()));
    next_idx += 1;

    params.push(Box::new(id.to_string()));
    let sql = format!(
        "UPDATE recordings SET {} WHERE id = ?{next_idx} AND deleted_at IS NULL",
        sets.join(", ")
    );
    let rows = tx
        .execute(
            sql.as_str(),
            rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
        )
        .map_err(medical_db::DbError::from)?;
    if rows == 0 {
        return Err(AppError::from(medical_db::DbError::NotFound(format!(
            "recording {id}"
        ))));
    }

    // Per-field LWW revision for content sync, stamped in the SAME
    // transaction as the write — a dropped stamp costs this edit its sync
    // priority. Field name only — no PHI.
    //
    // Stage14 E1a (R1): STRICT. A failed revision stamp now fails the
    // whole save — text, transcript-segment evidence, the revision itself
    // and the local content identity all land together or all roll back.
    // The previous warn-and-commit left committed text with no revision
    // and no identity, silently costing the edit its LWW priority and
    // corrupting identity-vs-content coherence.
    medical_db::ContentSyncRepo::upsert_revision(tx, id, field, &now, None)?;
    // High #10-3: when a transcript edit clears `transcript_segments` or
    // records `diarization_fold_evidence`, stamp `"metadata"` in the same
    // transaction so multi-device LWW sync never resurrects stale segments.
    if metadata_mutated {
        medical_db::ContentSyncRepo::upsert_revision(tx, id, "metadata", &now, None)?;
    }

    // Stage14 E1a: durable local identity for this accepted edit, in the
    // same transaction. `field` is whitelist-validated to the six editable
    // columns, every one of which has a ContentField mapping.
    let content_field = medical_db::content_identity::ContentField::from_str_exact(field)
        .ok_or_else(|| {
            AppError::Other(format!("field '{field}' has no content identity mapping"))
        })?;
    medical_db::content_identity::ContentIdentityRepo::advance_in_tx(tx, id, content_field)?;

    Ok(())
}

/// Logical-synopsis arm of the edit core (Stage15 E1b): the synopsis has
/// no dedicated column — it lives at `metadata.synopsis`. This in-tx
/// primitive reproduces the producer path's exact synopsis semantics
/// (set as a plain string, clear by KEY REMOVAL) with the editor's
/// strict LWW/identity discipline: metadata write, `updated_at` bump,
/// `metadata` revision stamp and the Synopsis identity advance all land
/// in the CALLER's open transaction, or all roll back. Sibling metadata
/// keys are preserved (read-modify-write against the row's CURRENT
/// metadata, never a stale snapshot).
pub(crate) fn persist_synopsis_in_tx(
    tx: &Connection,
    id: &Uuid,
    value: Option<&str>,
    now_rfc3339: &str,
) -> AppResult<()> {
    let current: Option<String> = tx
        .query_row(
            "SELECT metadata FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
            [&id.to_string()],
            |row| row.get(0),
        )
        .map_err(medical_db::DbError::from)?;
    let mut metadata: serde_json::Value = current
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(serde_json::Value::Null);
    if !metadata.is_object() {
        metadata = serde_json::json!({});
    }
    let obj = metadata.as_object_mut().expect("just made an object");
    match value {
        Some(text) => {
            obj.insert(
                "synopsis".into(),
                serde_json::Value::String(text.to_owned()),
            );
        }
        None => {
            // Clear is KEY REMOVAL — matching the producer path's
            // metadata_remove semantics (an explicit synopsis removal).
            obj.remove("synopsis");
        }
    }

    let now = now_rfc3339.to_string();
    let rows = tx
        .execute(
            "UPDATE recordings SET metadata = ?1, updated_at = ?2
             WHERE id = ?3 AND deleted_at IS NULL",
            rusqlite::params![metadata.to_string(), now.clone(), id.to_string()],
        )
        .map_err(medical_db::DbError::from)?;
    if rows == 0 {
        return Err(AppError::from(medical_db::DbError::NotFound(format!(
            "recording {id}"
        ))));
    }

    // The producer path stamps `metadata` (not a synopsis-specific
    // revision row) for synopsis rides-metadata writes — keep that
    // exact LWW shape.
    medical_db::ContentSyncRepo::upsert_revision(tx, id, "metadata", &now, None)?;
    medical_db::content_identity::ContentIdentityRepo::advance_in_tx(
        tx,
        id,
        medical_db::content_identity::ContentField::Synopsis,
    )?;
    Ok(())
}

/// Closed vocabulary for the persisted `diarization_fold_evidence` metadata
/// key. Written ONLY at transcript-segment clear time (see the transcript
/// arm above); never a third value — absence of the key is the unknown
/// state and is meaningful on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiarizationFoldEvidence {
    /// An unlabelled segment followed a labelled one — the ordering the old
    /// formatter's `last_speaker` inheritance could fold into the wrong
    /// speaker.
    FoldPossible,
    /// Segments were present and parseable, but never showed a labelled →
    /// unlabelled ordering.
    NoneObserved,
}

impl DiarizationFoldEvidence {
    fn as_str(self) -> &'static str {
        match self {
            Self::FoldPossible => "fold_possible",
            Self::NoneObserved => "none_observed",
        }
    }
}

/// Classify a `transcript_segments` metadata value for fold evidence.
///
/// Returns `Some` only when the value is a parseable segment array — the
/// caller then persists exactly that verdict and REMOVES the segments. Any
/// other shape (missing key, non-array, elements that aren't objects with
/// an inspectable `speaker` field) returns `None`: the evidence is UNKNOWN
/// and the key must be left absent rather than guessed (a malformed store
/// or a pre-flag recording is not "no fold").
pub(crate) fn diarization_fold_evidence(
    segments: &serde_json::Value,
) -> Option<DiarizationFoldEvidence> {
    let arr = segments.as_array()?;
    let mut saw_labelled = false;
    for seg in arr {
        let speaker = seg.as_object()?.get("speaker")?;
        if speaker.is_string() {
            saw_labelled = true;
        } else if saw_labelled {
            // Unlabelled (or null) after a labelled span — the exact
            // ordering the old formatter's inheritance corrupted.
            return Some(DiarizationFoldEvidence::FoldPossible);
        }
    }
    Some(DiarizationFoldEvidence::NoneObserved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::recording::{ProcessingStatus, Recording};
    use medical_db::Connection;
    use medical_db::generations::{GenerationInsert, GenerationsRepo};
    use medical_db::migrations::MigrationEngine;
    use medical_db::recordings::RecordingsRepo;
    use std::path::PathBuf;

    fn in_memory_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        MigrationEngine::migrate(&conn).unwrap();
        conn
    }

    fn insert_recording(conn: &Connection) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        let mut rec = Recording::new(
            format!("{}.wav", id),
            PathBuf::from(format!("/tmp/{}.wav", id)),
        );
        rec.id = id;
        rec.status = ProcessingStatus::Pending;
        rec.soap_note = Some("Original SOAP text.".into());
        RecordingsRepo::insert(conn, &rec).unwrap();
        id
    }

    fn insert_generation(conn: &Connection, recording_id: uuid::Uuid) -> uuid::Uuid {
        let g = GenerationsRepo::record_generation(
            conn,
            GenerationInsert {
                recording_id,
                output_type: "soap",
                ai_provider: "ollama",
                ai_model: "llama3",
                prompt_template_name: None,
                input_transcript: "Patient reports headache.",
                input_context_json: None,
                draft_text: "Original SOAP text.",
            },
        )
        .unwrap();
        g.id
    }

    /// Review contract line C (finding 2): saving an edited transcript must
    /// clear `transcript_segments` in the SAME transaction — stale segments
    /// take precedence in the rich view and hid saved corrections.
    #[test]
    fn saving_transcript_clears_stale_segments_in_same_save() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        // Give the recording the producer-shaped metadata: segments the
        // diarizer emitted for the ORIGINAL text, plus the outcome keys.
        {
            let mut rec = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
            rec.metadata = serde_json::json!({
                "transcript_segments": [
                    {"speaker": "Speaker 1", "text": "Original wording.", "start": 0.0, "end": 1.0}
                ],
                "diarization_outcome": "completed",
                "diarization_reason": null,
            });
            rec.transcript =
                Some("00:00:00,000 --> 00:00:01,000 [Speaker 1] \nOriginal wording.".into());
            RecordingsRepo::update(&conn, &rec).unwrap();
        }
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "transcript",
            "00:00:00,000 --> 00:00:01,000 [Speaker 1] \nCorrected wording.",
            false,
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(
            after.transcript.as_deref(),
            Some("00:00:00,000 --> 00:00:01,000 [Speaker 1] \nCorrected wording."),
            "edited text saved"
        );
        // The stale segments are GONE (key removed, not null) — the saved
        // text is now the single source of truth for rendering.
        assert!(
            after.metadata.get("transcript_segments").is_none(),
            "stale transcript_segments must not survive a transcript edit; metadata: {}",
            after.metadata
        );
        // Other metadata keys are untouched — the save is surgical.
        assert_eq!(after.metadata["diarization_outcome"], "completed");
    }

    /// Clearing the transcript (empty value) also drops the segments — an
    /// empty transcript with live segments is the same stale-precedence
    /// hazard in reverse.
    #[test]
    fn clearing_transcript_also_clears_segments() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        {
            let mut rec = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
            rec.metadata = serde_json::json!({
                "transcript_segments": [
                    {"speaker": "Speaker 1", "text": "Original wording.", "start": 0.0, "end": 1.0}
                ]
            });
            rec.transcript = Some("Original wording.".into());
            RecordingsRepo::update(&conn, &rec).unwrap();
        }
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        save_recording_field_inner(db, &conn, &rec_id.to_string(), "transcript", "", false)
            .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(after.transcript, None);
        assert!(after.metadata.get("transcript_segments").is_none());
    }

    /// Helper: seed a recording with the given metadata + transcript, then
    /// save an edited transcript through the full inner path.
    fn save_transcript_edit_with_metadata(
        conn: &Connection,
        metadata: serde_json::Value,
    ) -> medical_core::types::recording::Recording {
        let rec_id = insert_recording(conn);
        {
            let mut rec = RecordingsRepo::get_by_id(conn, &rec_id).unwrap();
            rec.metadata = metadata;
            rec.transcript = Some("Original wording.".into());
            RecordingsRepo::update(conn, &rec).unwrap();
        }
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        save_recording_field_inner(
            db,
            conn,
            &rec_id.to_string(),
            "transcript",
            "Edited wording.",
            false,
        )
        .unwrap();
        RecordingsRepo::get_by_id(conn, &rec_id).unwrap()
    }

    /// Fold evidence, labelled → unlabelled: a null-speaker segment FOLLOWING
    /// a labelled one is the only ordering the old formatter's
    /// `last_speaker` inheritance could corrupt — must record
    /// `fold_possible`.
    #[test]
    fn fold_evidence_labelled_then_unlabelled_yields_fold_possible() {
        let conn = in_memory_db();
        let after = save_transcript_edit_with_metadata(
            &conn,
            serde_json::json!({
                "transcript_segments": [
                    {"speaker": "Speaker 1", "text": "Labelled.", "start": 0.0, "end": 1.0},
                    {"speaker": null, "text": "Unlabelled after.", "start": 1.0, "end": 2.0}
                ],
                "diarization_outcome": "completed"
            }),
        );
        assert_eq!(
            after.metadata.get("diarization_fold_evidence"),
            Some(&serde_json::json!("fold_possible")),
            "labelled→unlabelled ordering must record fold_possible; metadata: {}",
            after.metadata
        );
    }

    /// Fold evidence, leading-unlabelled only: unlabelled spans with no
    /// labelled span before them were never inheritable — `none_observed`.
    #[test]
    fn fold_evidence_leading_unlabelled_only_yields_none_observed() {
        let conn = in_memory_db();
        let after = save_transcript_edit_with_metadata(
            &conn,
            serde_json::json!({
                "transcript_segments": [
                    {"speaker": null, "text": "Unlabelled first.", "start": 0.0, "end": 1.0},
                    {"speaker": null, "text": "Still unlabelled.", "start": 1.0, "end": 2.0}
                ]
            }),
        );
        assert_eq!(
            after.metadata.get("diarization_fold_evidence"),
            Some(&serde_json::json!("none_observed")),
            "leading-unlabelled-only must record none_observed; metadata: {}",
            after.metadata
        );
    }

    /// Fold evidence, no segments at clear time: the key must be ABSENT —
    /// unknown is a distinct third state and must never be silently written
    /// as `none_observed`.
    #[test]
    fn fold_evidence_absent_segments_leaves_key_absent() {
        let conn = in_memory_db();
        let after = save_transcript_edit_with_metadata(
            &conn,
            serde_json::json!({"diarization_outcome": "completed"}),
        );
        assert!(
            after.metadata.get("diarization_fold_evidence").is_none(),
            "no segments at clear time means UNKNOWN — key must be absent, not none_observed; metadata: {}",
            after.metadata
        );
    }

    /// Fold evidence survives the segment clear alongside the outcome keys:
    /// the flag, `diarization_outcome`, and `diarization_reason` all
    /// outlive the removal of `transcript_segments` in the same save.
    #[test]
    fn fold_evidence_survives_segment_clear_alongside_outcome_keys() {
        let conn = in_memory_db();
        let after = save_transcript_edit_with_metadata(
            &conn,
            serde_json::json!({
                "transcript_segments": [
                    {"speaker": "Speaker 2", "text": "Labelled.", "start": 0.0, "end": 1.0},
                    {"speaker": null, "text": "Folded candidate.", "start": 1.0, "end": 2.0}
                ],
                "diarization_outcome": "completed",
                "diarization_reason": null
            }),
        );
        assert!(after.metadata.get("transcript_segments").is_none());
        assert_eq!(
            after.metadata.get("diarization_fold_evidence"),
            Some(&serde_json::json!("fold_possible"))
        );
        assert_eq!(after.metadata["diarization_outcome"], "completed");
        assert!(after.metadata.get("diarization_reason").is_some());
    }

    /// Fold evidence is historical: a SECOND transcript edit that has no
    /// segments to inspect (they were cleared by the first) must not
    /// overwrite the recorded verdict — `fold_possible` stays even though
    /// this clear observed nothing.
    #[test]
    fn fold_evidence_not_overwritten_by_later_edit_without_segments() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        {
            let mut rec = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
            rec.metadata = serde_json::json!({
                "transcript_segments": [
                    {"speaker": "Speaker 1", "text": "Labelled.", "start": 0.0, "end": 1.0},
                    {"speaker": null, "text": "Unlabelled.", "start": 1.0, "end": 2.0}
                ]
            });
            rec.transcript = Some("Original wording.".into());
            RecordingsRepo::update(&conn, &rec).unwrap();
        }
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        // First edit: segments present → fold_possible recorded, segments
        // cleared.
        save_recording_field_inner(
            std::sync::Arc::clone(&db),
            &conn,
            &rec_id.to_string(),
            "transcript",
            "First edit.",
            false,
        )
        .unwrap();
        let first = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(
            first.metadata.get("diarization_fold_evidence"),
            Some(&serde_json::json!("fold_possible"))
        );

        // Second edit: no segments left to inspect — the historical verdict
        // must survive untouched.
        save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "transcript",
            "Second edit.",
            false,
        )
        .unwrap();
        let second = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(
            second.metadata.get("diarization_fold_evidence"),
            Some(&serde_json::json!("fold_possible")),
            "a later segment-free edit must not rewrite historical fold evidence; metadata: {}",
            second.metadata
        );
        assert_eq!(second.transcript.as_deref(), Some("Second edit."));
    }

    /// Editing a NON-transcript field must not touch transcript segments —
    /// a SOAP edit invalidates nothing about the transcript's metadata.
    #[test]
    fn saving_other_field_leaves_transcript_segments_alone() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        {
            let mut rec = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
            rec.metadata = serde_json::json!({
                "transcript_segments": [
                    {"speaker": "Speaker 1", "text": "Original wording.", "start": 0.0, "end": 1.0}
                ]
            });
            RecordingsRepo::update(&conn, &rec).unwrap();
        }
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "soap_note",
            "Amended assessment.",
            false,
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert!(
            after.metadata.get("transcript_segments").is_some(),
            "a non-transcript edit must not invalidate transcript segments"
        );
    }

    #[test]
    fn rejects_non_whitelisted_field() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        let result = save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "patient_name",
            "Dr Smith",
            false,
        );
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("patient_name"));
    }

    #[test]
    fn rejects_value_exceeding_length_cap() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        // 500_001 chars — one over the cap.
        let oversized = "x".repeat(500_001);
        let result = save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "soap_note",
            &oversized,
            false,
        );
        assert!(result.is_err(), "oversized value should be rejected");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("character limit"),
            "error should mention limit: {msg}"
        );
    }

    #[test]
    fn accepts_value_at_length_cap_boundary() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        // Exactly 500_000 chars — the cap (should pass).
        let at_cap = "x".repeat(500_000);
        save_recording_field_inner(db, &conn, &rec_id.to_string(), "soap_note", &at_cap, false)
            .expect("value at the cap boundary should be accepted");
    }

    #[test]
    fn updates_soap_note_field_in_recording() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());

        save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "soap_note",
            "Edited SOAP note.",
            false, // capture off — skip generation hook
        )
        .unwrap();

        let refreshed = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(refreshed.soap_note.as_deref(), Some("Edited SOAP note."));
    }

    #[tokio::test]
    async fn updates_final_text_in_generations_when_capture_enabled() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        let gen_id = insert_generation(&conn, rec_id);

        // Use a dummy Arc<Database> — the edit-distance spawn will fail
        // to open a connection on the in-memory db copy, but the core
        // update_final_text path runs synchronously on `conn`.
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());

        save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "soap_note",
            "Clinician edited version.",
            true, // capture enabled
        )
        .unwrap();

        // The generations row's final_text should now be the new value.
        let g = GenerationsRepo::get_by_id(&conn, gen_id).unwrap();
        assert_eq!(
            g.final_text.as_deref(),
            Some("Clinician edited version."),
            "final_text should be updated by edit-save hook"
        );
    }

    #[test]
    fn clears_field_when_empty_value_given() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());

        save_recording_field_inner(db, &conn, &rec_id.to_string(), "soap_note", "", false).unwrap();

        let refreshed = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert!(
            refreshed.soap_note.is_none(),
            "empty value should clear the field"
        );
    }

    #[test]
    fn every_editable_field_has_explicit_cap() {
        // Guard: if a field is added to EDITABLE_FIELDS without an explicit
        // arm in max_chars_for_field, it silently falls into the _ => 50_000
        // fallback. This test catches that by asserting every whitelisted
        // field gets the intended 500_000 cap (the large-doc limit matching
        // the generation pipeline). A new field must be added to both the
        // match and this assertion.
        for field in EDITABLE_FIELDS {
            assert_eq!(
                max_chars_for_field(field),
                500_000,
                "field '{field}' is in EDITABLE_FIELDS but max_chars_for_field returned the 50_000 fallback — add an explicit cap arm"
            );
        }
    }

    /// Consumer-side twin of the db crate's
    /// `persist_producer_update_does_not_revert_concurrent_column_edits`:
    /// the editor owns ONLY its edited column — a producer persist (e.g. a
    /// SOAP generation completing) that lands around the editor's save must
    /// survive it. The old whole-row `RecordingsRepo::update` carried a
    /// read-modify-write snapshot and reverted such writes column-by-column;
    /// the interleaving here is modeled by ordering (the scoped persist
    /// carries no snapshot to go stale).
    #[test]
    fn editor_save_does_not_revert_a_concurrent_producer_write() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);

        // A producer persist lands (a document generation completing).
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec_id,
            &medical_db::recordings::ProducerPersist {
                soap_note: Some("Producer-written SOAP text.".into()),
                ..Default::default()
            },
        )
        .expect("producer persist");

        // …then the editor saves a transcript edit.
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "transcript",
            "Edited transcript wording.",
            false,
        )
        .expect("editor save");

        let after = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(
            after.transcript.as_deref(),
            Some("Edited transcript wording."),
            "the edited field is saved"
        );
        assert_eq!(
            after.soap_note.as_deref(),
            Some("Producer-written SOAP text."),
            "the concurrent producer's write must survive the editor save"
        );
        // The edit still stamps its own field revision (LWW priority).
        let revisions =
            medical_db::ContentSyncRepo::revisions_for(&conn, &rec_id).expect("revision read");
        assert!(
            revisions.iter().any(|r| r.field == "transcript"),
            "editor save stamps the edited field's revision"
        );
    }

    /// Stage14 E1a helper: current generation for one identity field.
    fn identity_generation(conn: &Connection, id: &uuid::Uuid, field: &str) -> i64 {
        let snap =
            medical_db::content_identity::ContentIdentityRepo::snapshot(conn, id).expect("snap");
        snap.fields
            .iter()
            .find(|f| f.field.as_str() == field)
            .unwrap_or_else(|| panic!("field {field} in snapshot"))
            .generation
    }

    fn raw_metadata(conn: &Connection, id: &uuid::Uuid) -> serde_json::Value {
        let s: String = conn
            .query_row(
                "SELECT metadata FROM recordings WHERE id = ?1",
                [&id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&s).unwrap()
    }

    // ── Stage14 E1a R1: strict editor rollback ────────────────────
    //
    // Inject a failure ONLY in the editor's LWW revision write (a trigger
    // on recording_field_revisions), while an ordinary text UPDATE still
    // works — proving this is the real semantic defect, not a
    // compile/no-table/setup RED. The candidate must REFUSE the save and
    // restore text + metadata + revision + local identity together; a
    // same-process retry after removing the fault must succeed with all
    // four moving coherently.
    #[test]
    fn r1_revision_failure_rolls_back_text_metadata_revision_and_identity() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);

        // Transcript text + stale diarization segments in metadata (the
        // metadata arm of a transcript save: segments are cleared by key
        // removal in the same transaction).
        conn.execute(
            "UPDATE recordings SET transcript = 'Original transcript.',
                metadata = '{\"transcript_segments\":[{\"speaker\":\"A\"},{\"speaker\":null}]}'
             WHERE id = ?1",
            [&rec_id.to_string()],
        )
        .unwrap();

        let pre_incarnation = {
            let snap = medical_db::content_identity::ContentIdentityRepo::snapshot(&conn, &rec_id)
                .unwrap();
            snap.incarnation
        };
        let pre_transcript_gen = identity_generation(&conn, &rec_id, "transcript");

        // Fault injection: ONLY the revision stamp fails.
        conn.execute_batch(
            "CREATE TRIGGER r1_fail_revision_ins BEFORE INSERT ON recording_field_revisions
             BEGIN SELECT RAISE(ABORT, 'r1-injected'); END;
             CREATE TRIGGER r1_fail_revision_upd BEFORE UPDATE ON recording_field_revisions
             BEGIN SELECT RAISE(ABORT, 'r1-injected'); END;",
        )
        .unwrap();

        // NOT a setup RED: an ordinary text UPDATE works under the fault.
        let n = conn
            .execute(
                "UPDATE recordings SET soap_note = 'DirectWriteWorks' WHERE id = ?1",
                [&rec_id.to_string()],
            )
            .unwrap();
        assert_eq!(
            n, 1,
            "ordinary text UPDATE works while revision stamp fails"
        );
        conn.execute(
            "UPDATE recordings SET soap_note = 'Original SOAP text.' WHERE id = ?1",
            [&rec_id.to_string()],
        )
        .unwrap();

        // The save must REFUSE — no warn-and-commit.
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        let outcome = save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "transcript",
            "Edited text that must NOT survive",
            false,
        );
        assert!(outcome.is_err(), "strict rollback: the save must fail");

        // Everything is restored: text, metadata, revision, identity.
        let after = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(after.transcript.as_deref(), Some("Original transcript."));
        let meta = raw_metadata(&conn, &rec_id);
        assert!(
            meta.get("transcript_segments").is_some(),
            "metadata restored — segments still present: {meta}"
        );
        assert!(
            meta.get("diarization_fold_evidence").is_none(),
            "no fold-evidence stamp without a committed save"
        );
        let revs = medical_db::ContentSyncRepo::revisions_for(&conn, &rec_id).unwrap();
        assert!(
            revs.iter().all(|r| r.field != "transcript"),
            "no revision row may leak from the refused save"
        );
        assert_eq!(
            identity_generation(&conn, &rec_id, "transcript"),
            pre_transcript_gen,
            "identity rolled back with the text"
        );
        assert_eq!(
            medical_db::content_identity::ContentIdentityRepo::snapshot(&conn, &rec_id)
                .unwrap()
                .incarnation,
            pre_incarnation,
            "incarnation is stable across a refused save"
        );

        // Same-process retry once the fault clears: all four move together.
        conn.execute_batch("DROP TRIGGER r1_fail_revision_ins; DROP TRIGGER r1_fail_revision_upd;")
            .unwrap();
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "transcript",
            "Edited transcript that survives.",
            false,
        )
        .expect("retry succeeds");
        let after = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(
            after.transcript.as_deref(),
            Some("Edited transcript that survives.")
        );
        let meta = raw_metadata(&conn, &rec_id);
        assert!(
            meta.get("transcript_segments").is_none(),
            "segments cleared"
        );
        assert_eq!(
            meta.get("diarization_fold_evidence")
                .and_then(|v| v.as_str()),
            Some("fold_possible"),
            "fold evidence recorded on the committed save"
        );
        let revs = medical_db::ContentSyncRepo::revisions_for(&conn, &rec_id).unwrap();
        assert!(revs.iter().any(|r| r.field == "transcript"));
        assert_eq!(
            identity_generation(&conn, &rec_id, "transcript"),
            pre_transcript_gen + 1,
            "identity advances exactly once on the committed retry"
        );
    }

    // ── Stage14 E1a R4: runtime wrappers + producer synopsis ──────
    //
    // The editor save and the mobile column PUT share ONE runtime wrapper
    // (save_recording_field_inner — see sharing_vocab_api/mobile.rs's
    // document PUT), so this exercises BOTH families at their exact
    // production core. The mobile synopsis PUT (persist_synopsis) routes
    // every DB effect through RecordingsRepo::persist_producer_update with
    // the exact patch shapes asserted here (synopsis set as a metadata
    // string, clear as removal); an unrelated sibling metadata patch must
    // NOT advance the synopsis identity.
    #[test]
    fn r4_runtime_wrapper_and_producer_synopsis_participate() {
        let conn = in_memory_db();
        let rec_id = insert_recording(&conn);
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());

        // Editor/mobile column PUT via the runtime wrapper.
        save_recording_field_inner(
            db,
            &conn,
            &rec_id.to_string(),
            "soap_note",
            "Edited via the runtime wrapper.",
            false,
        )
        .expect("wrapper save");
        assert_eq!(identity_generation(&conn, &rec_id, "soap_note"), 1);
        assert_eq!(
            identity_generation(&conn, &rec_id, "chat"),
            0,
            "sibling untouched"
        );

        // Empty value → NULL clear is an accepted mutation too.
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        save_recording_field_inner(db, &conn, &rec_id.to_string(), "soap_note", "", false)
            .expect("clear save");
        assert_eq!(
            RecordingsRepo::get_by_id(&conn, &rec_id).unwrap().soap_note,
            None,
            "empty→NULL behavior preserved"
        );
        assert_eq!(identity_generation(&conn, &rec_id, "soap_note"), 2);

        // Mobile synopsis PUT (persist_synopsis): set via producer patch.
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec_id,
            &medical_db::recordings::ProducerPersist {
                metadata_patch: vec![("synopsis".into(), serde_json::json!("A synopsis."))],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(identity_generation(&conn, &rec_id, "synopsis"), 1);
        assert_eq!(
            raw_metadata(&conn, &rec_id)
                .get("synopsis")
                .and_then(|v| v.as_str()),
            Some("A synopsis.")
        );

        // Mobile synopsis clear: metadata_remove naming synopsis advances.
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec_id,
            &medical_db::recordings::ProducerPersist {
                metadata_remove: vec!["synopsis".into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(identity_generation(&conn, &rec_id, "synopsis"), 2);
        assert!(raw_metadata(&conn, &rec_id).get("synopsis").is_none());

        // Unrelated sibling metadata (generation_stats) must NOT stamp
        // the synopsis identity.
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec_id,
            &medical_db::recordings::ProducerPersist {
                metadata_patch: vec![(
                    "generation_stats".into(),
                    serde_json::json!({"soap": {"chars": 32}}),
                )],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            identity_generation(&conn, &rec_id, "synopsis"),
            2,
            "unrelated metadata is identity-neutral"
        );
        assert_eq!(identity_generation(&conn, &rec_id, "transcript"), 0);
    }

    /// High #10-3 regression: editing a transcript clears `transcript_segments`
    /// and writes `diarization_fold_evidence` in `recordings.metadata`, so it
    /// must stamp the `"metadata"` LWW revision in the SAME transaction.
    #[test]
    fn saving_edited_transcript_stamps_metadata_lww_revision() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let conn = db.conn().unwrap();
        let id = insert_recording(&conn);
        let meta = serde_json::json!({
            "transcript_segments": [
                {"speaker": "Speaker 1", "text": "Alpha", "start": 0.0, "end": 1.0},
                {"speaker": null, "text": "Gap", "start": 1.0, "end": 2.0}
            ]
        });
        conn.execute(
            "UPDATE recordings SET metadata = ?1 WHERE id = ?2",
            rusqlite::params![meta.to_string(), id.to_string()],
        )
        .unwrap();

        save_recording_field_inner(
            Arc::clone(&db),
            &conn,
            &id.to_string(),
            "transcript",
            "Edited transcript text",
            false,
        )
        .unwrap();

        let rev_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'metadata'",
                [id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rev_count, 1,
            "transcript edit mutating metadata must stamp 'metadata' LWW revision"
        );
    }

    /// #28.5 regression: production code in `recordings_edit.rs` must never
    /// emit raw `%e` / `?e` error Display/Debug into tracing logs.
    #[test]
    fn recordings_edit_production_code_avoids_raw_error_logging() {
        let src = include_str!("recordings_edit.rs");
        let code_before_tests = &src[..src.find("#[cfg(test)]").expect("tests mod")];
        for banned in ["error = %", "error = ?", "err = %", "err = ?"] {
            assert!(
                !code_before_tests.contains(banned),
                "recordings_edit.rs production code must not contain raw `{banned}` logging"
            );
        }
    }
}
