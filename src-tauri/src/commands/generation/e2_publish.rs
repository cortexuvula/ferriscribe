//! Stage17 E2: shared producer publish-or-create-draft CAS transaction.
//!
//! Wraps producer persistence with a compare-and-swap guard that captures
//! the recording's content identity AND a coherent Active `Recording`
//! snapshot at producer START, then re-checks the identity at publish time
//! inside an `IMMEDIATE` transaction. If the identity advanced (clinician
//! edit, another producer, etc.), clinician text is preserved and the
//! generated output is stored as an `unapplied` draft in
//! `recording_generated_drafts`.
//!
//! Stage17 R3 (C1/C3/C5): the start snapshot is a single coherent read
//! (Active recording + all field identities) so producers can build model
//! inputs from the exact captured contents; every failed mutating arm
//! rolls the transaction back; clean auto-apply installs the full bound
//! payload (metadata patch — object or array form — sibling-preserving
//! `generation_stats` merge, `stt_provider` column, LWW revision row,
//! freshness provenance, and — for transcript targets — the atomic
//! `processing_status` completion) in the SAME transaction.

use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_core::types::recording::{ProcessingStatus, Recording};
use medical_db::content_identity::{ContentField, ContentIdentityRepo};
use medical_db::generated_drafts::{ConflictReason, GeneratedDraftsRepo, NewGeneratedDraft};
use uuid::Uuid;

/// Snapshot recorded at producer START (before inference).
///
/// C1: `recording_snapshot` is the coherent Active `Recording` read in the
/// SAME connection scope as the identity generations below. Producers MUST
/// build their model prompts/inputs from this snapshot — never from a
/// recording loaded earlier — so the captured generations always describe
/// the exact content that fed inference.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ProducerStartSnapshot {
    pub job_id: Uuid,
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    pub target_field: ContentField,
    pub captured_target_generation: i64,
    pub captured_inputs_json: String,
    pub provider_name: String,
    pub model_name: String,
    pub doc_type: String,
    /// Coherent Active recording contents captured with the identities.
    pub recording_snapshot: Recording,
}

/// Outcome of the CAS publish-or-create-draft transaction.
#[derive(Debug)]
#[allow(dead_code)]
pub enum ProducerPublishOutcome {
    /// Output was applied cleanly.
    Applied {
        job_id: Uuid,
        field: ContentField,
        result_generation: i64,
    },
    /// Conflict detected — draft saved in encrypted DB.
    DraftRetained {
        draft_id: Uuid,
        job_id: Uuid,
        recording_id: Uuid,
        incarnation: Uuid,
        field: ContentField,
        conflict_reason: String,
        captured_target_generation: i64,
        observed_target_generation: i64,
    },
    /// DB error during draft preservation.
    PreservationFailed {
        job_id: Uuid,
        recording_id: Uuid,
        incarnation: Uuid,
        field: ContentField,
        conflict_reason: String,
        error: String,
    },
}

impl ProducerPublishOutcome {
    /// True when `conflict_reason` denotes a terminal recording lifecycle
    /// refusal (`"not_active"` = recording trashed/purged, `"incarnation"` =
    /// purged and reinserted under a new incarnation). Such outputs can never
    /// be retried against the original recording identity and MUST NOT be
    /// enqueued in process retry memory (`retry_drafts`).
    pub fn is_terminal_lifecycle_reason(conflict_reason: &str) -> bool {
        matches!(conflict_reason, "not_active" | "incarnation")
    }

    /// True when this outcome is a retryable `PreservationFailed` (transient
    /// DB/pool/transaction failure) rather than a terminal lifecycle refusal.
    #[allow(dead_code)]
    pub fn is_retryable_preservation_failure(&self) -> bool {
        matches!(
            self,
            Self::PreservationFailed { conflict_reason, .. }
                if !Self::is_terminal_lifecycle_reason(conflict_reason)
        )
    }

    /// The sole machine projection: never serialize the IDs/body/error container.
    pub fn diagnostic(&self) -> Option<medical_db::diagnostics::DiagnosticRecord> {
        use medical_db::diagnostics::{DiagnosticCategory, DiagnosticRecord};
        let category = match self {
            Self::Applied { .. } => return None,
            Self::DraftRetained { .. } => DiagnosticCategory::ProducerConflict,
            Self::PreservationFailed { .. } => DiagnosticCategory::PreservationFailed,
        };
        Some(DiagnosticRecord::new(category, 1))
    }
}

/// Map a producer `doc_type` string to the static provenance vocabulary.
/// Unknown doc types skip the provenance write (nothing is invented).
fn static_doc_type(doc_type: &str) -> Option<&'static str> {
    match doc_type {
        "transcript" => Some("transcript"),
        "soap" => Some("soap"),
        "referral" => Some("referral"),
        "letter" => Some("letter"),
        "peer_discussion" => Some("peer_discussion"),
        "synopsis" => Some("synopsis"),
        _ => None,
    }
}

/// Apply a `metadata_patch` entry into the target metadata object.
///
/// C5.4: `generation_stats` is merged ONE LEVEL (Stage16 semantics) — the
/// patch carries just this doc-type's sub-object and sibling doc-type stats
/// in the row's current metadata are preserved. Every other key replaces.
fn install_patch_entry(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: serde_json::Value,
) {
    if key == "generation_stats"
        && let (Some(existing), Some(incoming)) = (obj.get("generation_stats"), value.as_object())
        && existing.is_object()
    {
        let mut merged = existing.as_object().cloned().unwrap_or_default();
        for (k, v) in incoming {
            merged.insert(k.clone(), v.clone());
        }
        obj.insert("generation_stats".into(), serde_json::Value::Object(merged));
        return;
    }
    obj.insert(key.to_string(), value);
}

/// Capture the pre-inference identity snapshot for a recording and field.
///
/// C1: ONE coherent read — the Active `Recording` row (Trash / missing
/// recordings are refused before any inference runs) together with all
/// `ContentIdentityRepo` field generations. Callers run this on a blocking
/// thread at real execution start and build model inputs strictly from the
/// returned `recording_snapshot`.
#[allow(dead_code)]
pub fn capture_start_snapshot(
    db: &Arc<medical_db::Database>,
    recording_id: &Uuid,
    target_field: ContentField,
    input_fields: &[ContentField],
    provider_name: &str,
    model_name: &str,
    doc_type: &str,
) -> AppResult<ProducerStartSnapshot> {
    let conn = db.conn().map_err(AppError::from)?;
    coherent_capture(
        &conn,
        recording_id,
        target_field,
        input_fields,
        provider_name,
        model_name,
        doc_type,
    )
    .map_err(AppError::from)
}

/// Async wrapper that offloads [`capture_start_snapshot`] onto Tokio's
/// blocking pool so synchronous SQLite/SQLCipher I/O never stalls async
/// runtime workers (P2-24).
pub async fn capture_start_snapshot_async(
    db: &Arc<medical_db::Database>,
    recording_id: Uuid,
    target_field: ContentField,
    input_fields: &[ContentField],
    provider_name: &str,
    model_name: &str,
    doc_type: &str,
) -> AppResult<ProducerStartSnapshot> {
    let db = Arc::clone(db);
    let input_fields = input_fields.to_vec();
    let provider_name = provider_name.to_string();
    let model_name = model_name.to_string();
    let doc_type = doc_type.to_string();
    tokio::task::spawn_blocking(move || {
        capture_start_snapshot(
            &db,
            &recording_id,
            target_field,
            &input_fields,
            &provider_name,
            &model_name,
            &doc_type,
        )
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// The coherent capture core, usable inside a caller-owned connection.
fn coherent_capture(
    conn: &rusqlite::Connection,
    recording_id: &Uuid,
    target_field: ContentField,
    input_fields: &[ContentField],
    provider_name: &str,
    model_name: &str,
    doc_type: &str,
) -> medical_db::DbResult<ProducerStartSnapshot> {
    // C1a (R4): ONE coherent read. The Active `Recording` row and ALL
    // identity generations are read inside a SINGLE DEFERRED transaction so
    // SQLite's WAL read snapshot freezes BOTH at the same point. A committed
    // edit on another pooled connection landing BETWEEN these reads can no
    // longer pair old content with new identities: the read transaction
    // keeps the first-read snapshot, so the captured generations describe
    // the exact content returned here, and the publish-time CAS then sees
    // the advanced generation and retains a draft instead of certifying
    // stale inputs.
    let tx = conn
        .unchecked_transaction()
        .map_err(medical_db::DbError::Sqlite)?;

    // Active-only: a trashed or missing recording is refused up front.
    let recording = medical_db::recordings::RecordingsRepo::get_by_id_active(&tx, recording_id)?;

    let snapshot = ContentIdentityRepo::snapshot(&tx, recording_id)?;

    let target = snapshot
        .fields
        .iter()
        .find(|f| f.field == target_field)
        .ok_or_else(|| {
            medical_db::DbError::Constraint(format!(
                "target field {:?} not in identity snapshot",
                target_field.as_str()
            ))
        })?;

    let mut inputs_map = serde_json::Map::new();
    for f in input_fields {
        if let Some(ident) = snapshot.fields.iter().find(|sf| sf.field == *f) {
            inputs_map.insert(
                ident.field.as_str().to_string(),
                serde_json::Value::String(ident.generation.to_string()),
            );
        }
    }
    let captured_inputs_json = serde_json::to_string(&inputs_map).unwrap_or_else(|_| "{}".into());

    let result = ProducerStartSnapshot {
        job_id: Uuid::new_v4(),
        recording_id: *recording_id,
        incarnation: target.incarnation,
        target_field,
        captured_target_generation: target.generation,
        captured_inputs_json,
        provider_name: provider_name.to_string(),
        model_name: model_name.to_string(),
        doc_type: doc_type.to_string(),
        recording_snapshot: recording,
    };

    // Read-only capture: release the read snapshot immediately. The returned
    // snapshot carries owned copies only — nothing borrows the transaction.
    tx.commit().map_err(medical_db::DbError::Sqlite)?;
    Ok(result)
}

/// Serialize the atomic `processing_status = Completed` JSON payload.
fn completed_status_json(now_rfc3339: &str) -> String {
    let completed_at = chrono::DateTime::parse_from_rfc3339(now_rfc3339)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .unwrap_or_else(|_| chrono::Utc::now());
    serde_json::to_string(&ProcessingStatus::Completed { completed_at })
        .unwrap_or_else(|_| r#"{"status":"completed"}"#.into())
}

/// The core CAS publish-or-create-draft transaction.
///
/// Opens an IMMEDIATE transaction, re-checks identities, then either
/// auto-applies (Branch A — full bound payload, LWW revision, provenance,
/// and for transcript targets the atomic processing-status completion, all
/// in this one transaction), inserts an unapplied draft (Branch B —
/// clinician state untouched, plus the in-transaction Processing→Completed
/// status recovery for transcript targets), or returns PreservationFailed
/// (Branch C). C3: every error arm ROLLS BACK; only a complete Applied
/// write or a complete DraftRetained insert is ever committed.
#[allow(clippy::too_many_arguments, dead_code)]
pub fn publish_or_create_draft(
    db: &Arc<medical_db::Database>,
    start: &ProducerStartSnapshot,
    body: &str,
    bound_metadata_json: &str,
    metadata_patch: Vec<(String, serde_json::Value)>,
    metadata_remove: Vec<String>,
    frontier_clean: bool,
    now_rfc3339: &str,
) -> ProducerPublishOutcome {
    let conn = match db.conn() {
        Ok(c) => c,
        Err(e) => {
            return ProducerPublishOutcome::PreservationFailed {
                job_id: start.job_id,
                recording_id: start.recording_id,
                incarnation: start.incarnation,
                field: start.target_field,
                conflict_reason: "db_pool".into(),
                error: format!("{e}"),
            };
        }
    };

    let tx = match medical_db::unchecked_transaction_immediate(&conn) {
        Ok(tx) => tx,
        Err(e) => {
            return ProducerPublishOutcome::PreservationFailed {
                job_id: start.job_id,
                recording_id: start.recording_id,
                incarnation: start.incarnation,
                field: start.target_field,
                conflict_reason: "begin_immediate".into(),
                error: format!("{e}"),
            };
        }
    };

    let id_str = start.recording_id.to_string();
    let preservation_failed =
        |reason: &str, error: String| ProducerPublishOutcome::PreservationFailed {
            job_id: start.job_id,
            recording_id: start.recording_id,
            incarnation: start.incarnation,
            field: start.target_field,
            conflict_reason: reason.to_string(),
            error,
        };

    // 1. Verify Active.
    let active: bool = tx
        .query_row(
            "SELECT deleted_at IS NULL FROM recordings WHERE id = ?1",
            [&id_str],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !active {
        // Read-only refusal: roll back cleanly, never resurrect the row.
        let _ = tx.rollback();
        return preservation_failed("not_active", "recording was deleted or purged".into());
    }

    // 2. Read identity snapshot inside the transaction.
    let snap = match ContentIdentityRepo::snapshot(&tx, &start.recording_id) {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.rollback();
            return preservation_failed("identity_read", format!("{e}"));
        }
    };

    // 3. Check incarnation.
    if snap.incarnation != start.incarnation {
        let _ = tx.rollback();
        return preservation_failed(
            "incarnation",
            "incarnation changed (recording was purged and reinserted)".into(),
        );
    }

    // 4. Target generation check.
    let current_target_gen = snap
        .fields
        .iter()
        .find(|f| f.field == start.target_field)
        .map(|f| f.generation)
        .unwrap_or(-1);
    let target_matches = current_target_gen == start.captured_target_generation;

    // 5. Input generation check.
    let inputs_match = {
        if start.captured_inputs_json.is_empty() || start.captured_inputs_json == "{}" {
            true
        } else {
            let parsed: serde_json::Value = match serde_json::from_str(&start.captured_inputs_json)
            {
                Ok(v) => v,
                Err(_) => {
                    let _ = tx.rollback();
                    return preservation_failed(
                        "parse_inputs",
                        "captured_inputs_json is invalid".into(),
                    );
                }
            };
            let map = parsed.as_object().cloned().unwrap_or_default();
            let mut ok = true;
            for (input_field, expected_val) in &map {
                let expected: i64 = match expected_val.as_str().and_then(|s| s.parse().ok()) {
                    Some(g) => g,
                    None => {
                        ok = false;
                        break;
                    }
                };
                let current = snap
                    .fields
                    .iter()
                    .find(|f| f.field.as_str() == input_field.as_str())
                    .map(|f| f.generation)
                    .unwrap_or(-1);
                if current != expected {
                    ok = false;
                    break;
                }
            }
            ok
        }
    };

    let conflict_detected = !target_matches || !inputs_match || !frontier_clean;

    let conflict_reason = if !target_matches {
        ConflictReason::TargetModifiedSinceStart
    } else if !frontier_clean {
        ConflictReason::FrontierDirtyOrUncertain
    } else {
        ConflictReason::InputModifiedSinceStart
    };

    // Parsed bound payload (object form when valid; array/primitive forms
    // are tolerated here for draft STORAGE — Apply normalizes both).
    let bound_meta: serde_json::Value =
        serde_json::from_str(bound_metadata_json).unwrap_or(serde_json::Value::Null);

    if !conflict_detected {
        // ── Branch A: Clean auto-apply ──────────────────────────────
        // Read current metadata for merge.
        let current_meta: Option<String> = match tx.query_row(
            "SELECT metadata FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
            [&id_str],
            |r| r.get(0),
        ) {
            Ok(s) => s,
            Err(e) => {
                let _ = tx.rollback();
                return preservation_failed("meta_read", format!("{e}"));
            }
        };

        let mut metadata: serde_json::Value = current_meta
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        if !metadata.is_object() {
            metadata = serde_json::json!({});
        }
        let original_metadata = metadata.clone();
        // C5.2: the STT provider belongs in the recordings.stt_provider
        // COLUMN (not a shadow metadata key) — bound payload wins, then an
        // explicit patch entry. Resolve BEFORE mutating `metadata` so we
        // never install a shadow `metadata.stt_provider` key.
        let stt_provider_col: Option<String> = (start.target_field == ContentField::Transcript)
            .then(|| {
                bound_meta
                    .as_object()
                    .and_then(|b| b.get("stt_provider"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| {
                        metadata_patch
                            .iter()
                            .find(|(k, _)| k == "stt_provider")
                            .and_then(|(_, v)| v.as_str())
                            .map(str::to_string)
                    })
            })
            .flatten();

        let obj = metadata.as_object_mut().expect("just made object");
        let mut installed_patch_keys =
            std::collections::HashSet::with_capacity(metadata_patch.len());
        for (k, v) in &metadata_patch {
            if k == "stt_provider" && stt_provider_col.is_some() {
                continue;
            }
            install_patch_entry(obj, k, v.clone());
            installed_patch_keys.insert(k.as_str());
        }
        // Bound-payload doc-type patch entries (object OR array-of-pairs
        // serialization) install identically on clean publish (C5.1), skipping
        // keys already installed from `metadata_patch` to avoid duplicate
        // merges/clones when callers pass the same patch in both places.
        if let Some(bound) = bound_meta.as_object()
            && let Some(patch) = bound.get("metadata_patch")
        {
            match patch {
                serde_json::Value::Object(map) => {
                    for (k, v) in map {
                        if (k == "stt_provider" && stt_provider_col.is_some())
                            || installed_patch_keys.contains(k.as_str())
                        {
                            continue;
                        }
                        install_patch_entry(obj, k, v.clone());
                    }
                }
                serde_json::Value::Array(pairs) => {
                    for pair in pairs {
                        if let Some(kv) = pair.as_array()
                            && kv.len() == 2
                            && let Some(k) = kv[0].as_str()
                        {
                            if (k == "stt_provider" && stt_provider_col.is_some())
                                || installed_patch_keys.contains(k)
                            {
                                continue;
                            }
                            install_patch_entry(obj, k, kv[1].clone());
                        }
                    }
                }
                _ => {}
            }
        }
        let mut removed_keys = std::collections::HashSet::with_capacity(metadata_remove.len());
        for k in &metadata_remove {
            obj.remove(k);
            removed_keys.insert(k.as_str());
        }
        if let Some(bound) = bound_meta.as_object()
            && let Some(remove_keys) = bound.get("metadata_remove").and_then(|v| v.as_array())
        {
            for key in remove_keys {
                if let Some(k) = key.as_str()
                    && !removed_keys.contains(k)
                {
                    obj.remove(k);
                }
            }
        }
        // Mirror `GeneratedDraftsRepo::apply_in_tx`: strip any legacy shadow
        // `metadata.stt_provider` key when the real column is written so the
        // two can never disagree.
        if stt_provider_col.is_some() {
            obj.remove("stt_provider");
        }
        let metadata_mutated = metadata != original_metadata;

        // Build UPDATE with dynamic columns.
        let mut sets = vec!["metadata = ?1".to_string()];
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(metadata.to_string())];
        let mut idx = 2usize;

        if let Some(col) = start.target_field.column()
            && col != "chat"
        {
            let val: Option<String> = if body.is_empty() {
                None
            } else {
                Some(body.to_string())
            };
            sets.push(format!("{col} = ?{idx}"));
            params.push(Box::new(val));
            idx += 1;
        }
        if let Some(provider) = stt_provider_col {
            sets.push(format!("stt_provider = ?{idx}"));
            params.push(Box::new(provider));
            idx += 1;
        }
        // C5.6: atomic processing-status completion for clean STT apply —
        // qualified to the row's current Processing state so a clinician
        // race to another status is never clobbered.
        let mut completed_status: Option<String> = None;
        if start.target_field == ContentField::Transcript {
            completed_status = Some(completed_status_json(now_rfc3339));
            sets.push(format!("processing_status = ?{idx}"));
            params.push(Box::new(completed_status.clone()));
            idx += 1;
        }
        sets.push(format!("updated_at = ?{idx}"));
        params.push(Box::new(now_rfc3339.to_string()));
        idx += 1;
        params.push(Box::new(id_str.clone()));

        let processing_guard_col = completed_status.is_some();
        let sql = if processing_guard_col {
            // Only a row still in THIS job's Processing state transitions;
            // the LIKE guard matches the serde `{"status":"processing"...}`
            // wire form and never a Completed/Failed/Pending row.
            format!(
                "UPDATE recordings SET {} WHERE id = ?{idx} AND deleted_at IS NULL \
                 AND processing_status LIKE '%\"status\":\"processing\"%'",
                sets.join(", ")
            )
        } else {
            format!(
                "UPDATE recordings SET {} WHERE id = ?{idx} AND deleted_at IS NULL",
                sets.join(", ")
            )
        };

        let affected = match tx.execute(
            &sql,
            rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
        ) {
            Ok(n) => n,
            Err(e) => {
                // C3: an UPDATE error (including AFTER UPDATE RAISE(FAIL))
                // must ROLL BACK — SQLite does not undo the statement effects
                // itself, so committing here would persist partial writes.
                let _ = tx.rollback();
                return preservation_failed("update", format!("{e}"));
            }
        };

        // C5 (R4): a ZERO-row UPDATE is not an apply. It means the row's
        // `deleted_at`/`processing_status` guard no longer matched (e.g. a
        // clinician raced the Processing→Failed transition). Never advance
        // identity or claim Applied for a row this transaction did not touch:
        // roll back and preserve the full candidate through the explicit
        // non-Applied (PreservationFailed) path, retaining the ownership
        // guard on the status column.
        if affected != 1 {
            let _ = tx.rollback();
            return preservation_failed(
                "zero_row_update",
                format!("recording UPDATE affected {affected} rows (expected exactly 1)"),
            );
        }

        // C5.5: mandatory LWW revision row in the SAME transaction — matching
        // `GeneratedDraftsRepo::apply_in_tx` and `RecordingsRepo::persist_producer_update`.
        // Synopsis lives inside `recordings.metadata`, so its syncable field
        // revision is `"metadata"`; physical-column writes stamp their own
        // column AND `"metadata"` whenever `recordings.metadata` mutated
        // (`transcript_segments`, `diarization_outcome`, `icd_codes`, etc.).
        if start.target_field == ContentField::Synopsis {
            if let Err(e) = medical_db::content_sync::ContentSyncRepo::upsert_revision(
                &tx,
                &start.recording_id,
                "metadata",
                now_rfc3339,
                None,
            ) {
                let _ = tx.rollback();
                return preservation_failed("revision", format!("{e}"));
            }
        } else {
            if let Err(e) = medical_db::content_sync::ContentSyncRepo::upsert_revision(
                &tx,
                &start.recording_id,
                start.target_field.as_str(),
                now_rfc3339,
                None,
            ) {
                let _ = tx.rollback();
                return preservation_failed("revision", format!("{e}"));
            }
            if metadata_mutated
                && let Err(e) = medical_db::content_sync::ContentSyncRepo::upsert_revision(
                    &tx,
                    &start.recording_id,
                    "metadata",
                    now_rfc3339,
                    None,
                )
            {
                let _ = tx.rollback();
                return preservation_failed("metadata_revision", format!("{e}"));
            }
        }
        if processing_guard_col
            && let Err(e) = medical_db::content_sync::ContentSyncRepo::upsert_revision(
                &tx,
                &start.recording_id,
                "processing_status",
                now_rfc3339,
                None,
            )
        {
            let _ = tx.rollback();
            return preservation_failed("status_revision", format!("{e}"));
        }

        // C5.5: freshness provenance in the SAME transaction — the bound
        // payload carries the captured input/output/source digests the
        // producer computed from its coherent start snapshot.
        if let Some(bound) = bound_meta.as_object()
            && let (Some(input_digest), Some(output_digest)) = (
                bound.get("input_digest").and_then(|v| v.as_str()),
                bound.get("output_digest").and_then(|v| v.as_str()),
            )
            && let Some(doc_type) = static_doc_type(&start.doc_type)
        {
            let insert = medical_db::generation_provenance::ProvenanceInsert {
                recording_id: start.recording_id,
                doc_type,
                ai_provider: start.provider_name.clone(),
                ai_model: start.model_name.clone(),
                input_digest: input_digest.to_string(),
                output_digest: output_digest.to_string(),
                source_digest: bound
                    .get("source_digest")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            };
            if let Err(e) =
                medical_db::generation_provenance::GenerationProvenanceRepo::upsert(&tx, &insert)
            {
                let _ = tx.rollback();
                return preservation_failed("provenance", format!("{e}"));
            }
        }

        // Advance identity.
        // C3: ROLL BACK the transaction on advance failure — we already
        // wrote the recording field above, and committing without advancing
        // identity would leave the content changed without a matching
        // mutation identity. The rollback undoes the text UPDATE, the
        // metadata write, the revision and provenance rows so the recording
        // is left in its pre-publish state.
        let result = match ContentIdentityRepo::advance_in_tx(
            &tx,
            &start.recording_id,
            start.target_field,
        ) {
            Ok(id) => id,
            Err(e) => {
                let _ = tx.rollback();
                return preservation_failed("advance", format!("{e}"));
            }
        };

        if let Err(e) = tx.commit() {
            return preservation_failed("commit", format!("{e}"));
        }

        ProducerPublishOutcome::Applied {
            job_id: start.job_id,
            field: start.target_field,
            result_generation: result.generation,
        }
    } else {
        // ── Branch B: Conflict → draft ──────────────────────────────
        // Clinician text, metadata, transcript_segments, LWW stamps,
        // provenance and mutations stay 100% UNCHANGED. The only permitted
        // write is the draft row itself plus the narrow Processing→
        // Completed status recovery (same transaction, C5.6).
        if start.target_field == ContentField::Transcript {
            // Only update a row STILL active and in `Processing`. Mirror
            // `recover_processing_status_after_preservation_failure`: never
            // falsely mark an untranscribed (`transcript IS NULL` / empty)
            // recording `Completed` when its first transcription landed as an
            // unapplied conflict draft — only transition to `Completed` when
            // a persisted transcript already exists on the row. Stamp the
            // `processing_status` LWW revision ONLY when a row was updated.
            let existing_transcript: Option<Option<String>> = match tx.query_row(
                "SELECT transcript FROM recordings
                  WHERE id = ?1 AND deleted_at IS NULL
                    AND processing_status LIKE '%\"status\":\"processing\"%'",
                [&id_str],
                |r| r.get(0),
            ) {
                Ok(val) => Some(val),
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                Err(e) => {
                    let _ = tx.rollback();
                    return preservation_failed("status_recovery", format!("{e}"));
                }
            };
            if let Some(transcript_opt) = existing_transcript {
                let has_persisted_transcript = transcript_opt
                    .as_deref()
                    .is_some_and(|t| !t.trim().is_empty());
                let status_json = if has_persisted_transcript {
                    completed_status_json(now_rfc3339)
                } else {
                    serde_json::to_string(&ProcessingStatus::Failed {
                        error:
                            "Transcript saved as conflict draft; review and apply from the editor."
                                .to_string(),
                        retry_count: 0,
                    })
                    .unwrap_or_else(|_| {
                        r#"{"status":"failed","error":"conflict draft","retry_count":0}"#.into()
                    })
                };
                let affected = match tx.execute(
                    "UPDATE recordings SET processing_status = ?1, updated_at = ?2
                     WHERE id = ?3 AND deleted_at IS NULL
                     AND processing_status LIKE '%\"status\":\"processing\"%'",
                    rusqlite::params![status_json, now_rfc3339, id_str],
                ) {
                    Ok(n) => n,
                    Err(e) => {
                        let _ = tx.rollback();
                        return preservation_failed("status_recovery", format!("{e}"));
                    }
                };
                if affected == 1
                    && let Err(e) = medical_db::content_sync::ContentSyncRepo::upsert_revision(
                        &tx,
                        &start.recording_id,
                        "processing_status",
                        now_rfc3339,
                        None,
                    )
                {
                    let _ = tx.rollback();
                    return preservation_failed("status_revision", format!("{e}"));
                }
            }
        }

        let new_draft = NewGeneratedDraft {
            job_id: start.job_id,
            recording_id: start.recording_id,
            incarnation: start.incarnation,
            field: start.target_field,
            doc_type: start.doc_type.clone(),
            body: body.to_string(),
            bound_metadata_json: bound_metadata_json.to_string(),
            captured_target_generation: start.captured_target_generation,
            captured_inputs_json: start.captured_inputs_json.clone(),
            observed_target_generation: current_target_gen,
            provider_name: start.provider_name.clone(),
            model_name: start.model_name.clone(),
            conflict_reason,
            created_at: chrono::Utc::now(),
        };

        match GeneratedDraftsRepo::insert_in_tx(&tx, &new_draft) {
            Ok(_) => {
                let draft = match GeneratedDraftsRepo::find_by_job_id(&tx, &start.job_id) {
                    Ok(Some(d)) => d,
                    _ => {
                        let _ = tx.rollback();
                        return preservation_failed("draft_rb", "could not read back draft".into());
                    }
                };

                if let Err(e) = tx.commit() {
                    return preservation_failed("commit", format!("{e}"));
                }

                ProducerPublishOutcome::DraftRetained {
                    draft_id: draft.draft_id,
                    job_id: start.job_id,
                    recording_id: start.recording_id,
                    incarnation: start.incarnation,
                    field: start.target_field,
                    conflict_reason: conflict_reason.as_str().to_string(),
                    captured_target_generation: start.captured_target_generation,
                    observed_target_generation: current_target_gen,
                }
            }
            Err(e) => {
                // ── Branch C: DB error on draft insert ──────────────
                // C3: roll back — never commit a partial conflict
                // transaction.
                let _ = tx.rollback();
                ProducerPublishOutcome::PreservationFailed {
                    job_id: start.job_id,
                    recording_id: start.recording_id,
                    incarnation: start.incarnation,
                    field: start.target_field,
                    conflict_reason: conflict_reason.as_str().to_string(),
                    error: format!("draft insert failed: {e}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Stage17 R3 permanent regressions — the R3 probe scenarios as
    //! in-tree tests (C3 UPDATE-FAIL rollback, LWW stamp, STT provider
    //! column, atomic conflict status completion, sibling stats, actual
    //! array payload apply, Trash refusal at capture, coherent-capture
    //! stale-input conflict).
    use super::*;
    use medical_db::recordings::{ProducerPersist, RecordingsRepo};

    fn setup() -> (tempfile::TempDir, Arc<medical_db::Database>, Uuid) {
        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(
            medical_db::Database::open(&tmp.path().join("synthetic.db"), Some([17; 32])).unwrap(),
        );
        let rec = Recording::new("synthetic.wav", tmp.path().join("synthetic.wav"));
        RecordingsRepo::insert(&db.conn().unwrap(), &rec).unwrap();
        (tmp, db, rec.id)
    }

    fn start(
        db: &Arc<medical_db::Database>,
        id: &Uuid,
        field: ContentField,
        inputs: &[ContentField],
    ) -> ProducerStartSnapshot {
        capture_start_snapshot(db, id, field, inputs, "mock", "mock", "soap").unwrap()
    }

    fn publish(
        db: &Arc<medical_db::Database>,
        s: &ProducerStartSnapshot,
        body: &str,
        patch: Vec<(String, serde_json::Value)>,
    ) -> ProducerPublishOutcome {
        publish_or_create_draft(
            db,
            s,
            body,
            "{}",
            patch,
            vec![],
            true,
            "2026-11-15T00:00:00Z",
        )
    }

    #[test]
    fn e18_producer_conflict_and_preservation_safe_projection() {
        let (_t, db, id) = setup();
        let s = capture_start_snapshot(
            &db,
            &id,
            ContentField::SoapNote,
            &[],
            "SYNTHETIC_E18_PROVIDER_KEY",
            "SYNTHETIC_E18_MODEL_ID",
            "soap",
        )
        .unwrap();
        RecordingsRepo::persist_producer_update(
            &db.conn().unwrap(),
            &id,
            &ProducerPersist {
                soap_note: Some("SYNTHETIC_E18_CLINICIAN_NOTE".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let body = "SYNTHETIC_E18_OUTPUT_PATH_SQL_KEY_ERROR";
        let conflict = publish(&db, &s, body, vec![]);
        assert!(matches!(
            conflict,
            ProducerPublishOutcome::DraftRetained { .. }
        ));
        assert_eq!(
            serde_json::to_value(conflict.diagnostic().unwrap()).unwrap(),
            serde_json::json!({"category":"producer_conflict","count":1}),
            "E18_CONFLICT_NO_RAW_FIELDS"
        );
        assert_eq!(
            RecordingsRepo::get_by_id(&db.conn().unwrap(), &id)
                .unwrap()
                .soap_note
                .as_deref(),
            Some("SYNTHETIC_E18_CLINICIAN_NOTE")
        );
        let s2 = start(&db, &id, ContentField::SoapNote, &[]);
        db.conn().unwrap().execute_batch("CREATE TRIGGER e18_fail BEFORE INSERT ON recording_generated_drafts BEGIN SELECT RAISE(ABORT, 'SYNTHETIC_E18_SQL_ERROR_PATH_KEY'); END;").unwrap();
        let failed = publish_or_create_draft(
            &db,
            &s2,
            body,
            "{}",
            vec![],
            vec![],
            false,
            "2026-11-15T00:00:00Z",
        );
        assert!(matches!(
            failed,
            ProducerPublishOutcome::PreservationFailed { .. }
        ));
        assert_eq!(
            serde_json::to_value(failed.diagnostic().unwrap()).unwrap(),
            serde_json::json!({"category":"preservation_failed","count":1}),
            "E18_PRESERVATION_NO_RAW_FIELDS"
        );
        assert_eq!(
            medical_db::generated_drafts::GeneratedDraftsRepo::count_unapplied(
                &db.conn().unwrap(),
                &id
            )
            .unwrap(),
            1
        );
        db.conn()
            .unwrap()
            .execute_batch("DROP TRIGGER e18_fail")
            .unwrap();
        let retry = publish_or_create_draft(
            &db,
            &s2,
            body,
            "{}",
            vec![],
            vec![],
            false,
            "2026-11-15T00:00:00Z",
        );
        assert!(matches!(
            retry,
            ProducerPublishOutcome::DraftRetained { .. }
        ));
        assert_eq!(
            medical_db::generated_drafts::GeneratedDraftsRepo::count_unapplied(
                &db.conn().unwrap(),
                &id
            )
            .unwrap(),
            2
        );
    }

    #[test]
    fn regression_content_update_fail_must_rollback() {
        let (_t, db, id) = setup();
        let s = start(&db, &id, ContentField::SoapNote, &[]);
        db.conn()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER r3_fail_content AFTER UPDATE ON recordings \
                 BEGIN SELECT RAISE(FAIL, 'synthetic update failure'); END;",
            )
            .unwrap();
        assert!(matches!(
            publish_or_create_draft(
                &db,
                &s,
                "must rollback",
                "{}",
                vec![],
                vec![],
                true,
                "2026-11-15T00:00:00Z"
            ),
            ProducerPublishOutcome::PreservationFailed { .. }
        ));
        assert_eq!(
            RecordingsRepo::get_by_id(&db.conn().unwrap(), &id)
                .unwrap()
                .soap_note,
            None,
            "an UPDATE error must roll back text, not commit partial statement effects"
        );
    }

    #[test]
    fn regression_identity_advance_fault_must_rollback_content() {
        let (_t, db, id) = setup();
        let s = start(&db, &id, ContentField::SoapNote, &[]);
        db.conn()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER r3_fail_identity BEFORE UPDATE ON recording_field_mutations \
                 BEGIN SELECT RAISE(ABORT, 'identity fault'); END;",
            )
            .unwrap();
        assert!(matches!(
            publish(&db, &s, "generated", vec![]),
            ProducerPublishOutcome::PreservationFailed { .. }
        ));
        assert_eq!(
            RecordingsRepo::get_by_id(&db.conn().unwrap(), &id)
                .unwrap()
                .soap_note,
            None,
            "failed identity advance must roll back text UPDATE"
        );
    }

    #[test]
    fn regression_capture_is_a_single_coherent_transaction() {
        // C1a (R4): a committed edit landing BETWEEN the Active-read and the
        // identity-read (injected at the exact identity SELECT boundary) must
        // NOT pair old content with new identities. The capture reads both
        // inside one DEFERRED transaction, so the returned generation still
        // describes the returned text and the publish CAS retains a draft.
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(
            medical_db::Database::open(&tmp.path().join("synthetic.db"), Some([17; 32])).unwrap(),
        );
        let mut rec = Recording::new("synthetic.wav", tmp.path().join("synthetic.wav"));
        rec.transcript = Some("old model input".into());
        RecordingsRepo::insert(&db.conn().unwrap(), &rec).unwrap();
        let id = rec.id;

        struct Hook {
            db: Arc<medical_db::Database>,
            id: Uuid,
            fired: AtomicBool,
            error: std::sync::Mutex<Option<String>>,
        }
        unsafe extern "C" fn trace(
            _mask: u32,
            ctx: *mut std::ffi::c_void,
            statement: *mut std::ffi::c_void,
            _sql: *mut std::ffi::c_void,
        ) -> i32 {
            let h = unsafe { &*(ctx as *const Hook) };
            let sql = unsafe {
                rusqlite::ffi::sqlite3_sql(statement as *mut rusqlite::ffi::sqlite3_stmt)
            };
            if sql.is_null() {
                return 0;
            }
            let sql = unsafe { std::ffi::CStr::from_ptr(sql) }.to_string_lossy();
            if sql.starts_with("SELECT incarnation FROM recording_content_identity")
                && !h.fired.swap(true, Ordering::SeqCst)
            {
                let r = h.db.conn().and_then(|c| {
                    RecordingsRepo::persist_producer_update(
                        &c,
                        &h.id,
                        &ProducerPersist {
                            transcript: Some("new clinician input".into()),
                            ..Default::default()
                        },
                    )
                });
                if let Err(e) = r {
                    *h.error.lock().unwrap() = Some(format!("{e}"));
                }
            }
            0
        }

        let conn = db.conn().unwrap();
        let hook = Hook {
            db: db.clone(),
            id,
            fired: AtomicBool::new(false),
            error: std::sync::Mutex::new(None),
        };
        let rc = unsafe {
            rusqlite::ffi::sqlite3_trace_v2(
                conn.handle(),
                rusqlite::ffi::SQLITE_TRACE_STMT,
                Some(trace),
                &hook as *const Hook as *mut std::ffi::c_void,
            )
        };
        assert_eq!(rc, 0);

        let s = coherent_capture(
            &conn,
            &id,
            ContentField::SoapNote,
            &[ContentField::Transcript],
            "mock",
            "mock",
            "soap",
        )
        .unwrap();
        unsafe { rusqlite::ffi::sqlite3_trace_v2(conn.handle(), 0, None, std::ptr::null_mut()) };

        assert!(
            hook.fired.load(Ordering::SeqCst),
            "injection reached exact boundary"
        );
        assert!(
            hook.error.lock().unwrap().is_none(),
            "writer injection must commit"
        );
        assert_eq!(
            s.recording_snapshot.transcript.as_deref(),
            Some("old model input"),
            "the captured content and identities come from ONE snapshot"
        );
        assert_eq!(
            s.captured_inputs_json, r#"{"transcript":"0"}"#,
            "captured generation reflects the OLD text, not the injected edit"
        );

        let output = format!(
            "derived from {}",
            s.recording_snapshot.transcript.clone().unwrap()
        );
        let out = publish_or_create_draft(
            &db,
            &s,
            &output,
            "{}",
            vec![],
            vec![],
            true,
            "2026-11-15T00:00:00Z",
        );
        assert!(
            matches!(out, ProducerPublishOutcome::DraftRetained { .. }),
            "old content with newer live identity must not auto-apply: {out:?}"
        );
    }

    #[test]
    fn regression_zero_row_stt_update_must_not_report_applied() {
        // C5 (R4): the status ownership guard can race a Processing→Failed
        // transition; the content UPDATE then affects ZERO rows. It must
        // roll back and preserve the candidate, never claim Applied or
        // advance identity for a row this transaction did not touch.
        let (_t, db, id) = setup();
        RecordingsRepo::set_processing_status(
            &db.conn().unwrap(),
            &id,
            &ProcessingStatus::Processing {
                started_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let s = start(&db, &id, ContentField::Transcript, &[]);
        RecordingsRepo::set_processing_status(
            &db.conn().unwrap(),
            &id,
            &ProcessingStatus::Failed {
                error: "another status transition".into(),
                retry_count: 0,
            },
        )
        .unwrap();
        let out = publish_or_create_draft(
            &db,
            &s,
            "new transcript",
            r#"{"stt_provider":"mock"}"#,
            vec![],
            vec![],
            true,
            "2026-11-15T00:00:00Z",
        );
        let current = RecordingsRepo::get_by_id(&db.conn().unwrap(), &id).unwrap();
        assert!(
            !matches!(out, ProducerPublishOutcome::Applied { .. }),
            "zero affected row cannot be Applied: {out:?}"
        );
        assert!(
            matches!(out, ProducerPublishOutcome::PreservationFailed { .. }),
            "zero affected row must preserve the candidate through the non-Applied path: {out:?}"
        );
        assert_eq!(
            current.transcript.as_deref(),
            None,
            "the transcript must be untouched after a zero-row refusal"
        );
    }

    #[test]
    fn regression_clean_publish_must_write_lww_stamp() {
        let (_t, db, id) = setup();
        let s = start(&db, &id, ContentField::SoapNote, &[]);
        let _ = publish(&db, &s, "generated", vec![]);
        let count: i64 = db
            .conn()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'soap_note'",
                [id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "Applied must atomically publish the LWW revision");
    }

    #[test]
    fn regression_start_snapshot_must_reject_trash() {
        let (_t, db, id) = setup();
        db.conn()
            .unwrap()
            .execute(
                "UPDATE recordings SET deleted_at = '2026-11-15T00:00:00Z' WHERE id = ?1",
                [id.to_string()],
            )
            .unwrap();
        assert!(
            capture_start_snapshot(&db, &id, ContentField::SoapNote, &[], "m", "m", "soap")
                .is_err(),
            "start must refuse Trash before inference"
        );
    }

    #[test]
    fn regression_coherent_capture_stale_input_must_conflict() {
        // C1: the producer builds its output from the CAPTURED recording;
        // a clinician edit after the capture must force DraftRetained —
        // the captured input generation no longer matches the live row.
        let (_t, db, id) = setup();
        RecordingsRepo::persist_producer_update(
            &db.conn().unwrap(),
            &id,
            &ProducerPersist {
                transcript: Some("old input".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let s = start(
            &db,
            &id,
            ContentField::SoapNote,
            &[ContentField::Transcript],
        );
        let output = format!(
            "derived from {}",
            s.recording_snapshot.transcript.clone().unwrap()
        );
        // Clinician edits the transcript AFTER the coherent capture.
        RecordingsRepo::persist_producer_update(
            &db.conn().unwrap(),
            &id,
            &ProducerPersist {
                transcript: Some("clinician changed input".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let out = publish(&db, &s, &output, vec![]);
        assert!(
            matches!(out, ProducerPublishOutcome::DraftRetained { .. }),
            "output derived from the captured (older) input must not auto-apply: {out:?}"
        );
        assert_eq!(
            RecordingsRepo::get_by_id(&db.conn().unwrap(), &id)
                .unwrap()
                .soap_note,
            None
        );
    }

    #[test]
    fn regression_clean_stt_must_write_provider_column_and_complete_status() {
        let (_t, db, id) = setup();
        RecordingsRepo::persist_producer_update(
            &db.conn().unwrap(),
            &id,
            &ProducerPersist {
                stt_provider: Some("old-provider".into()),
                ..Default::default()
            },
        )
        .unwrap();
        RecordingsRepo::set_processing_status(
            &db.conn().unwrap(),
            &id,
            &ProcessingStatus::Processing {
                started_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let s = start(&db, &id, ContentField::Transcript, &[]);
        let patch = vec![
            (
                "stt_provider".to_string(),
                serde_json::json!("new-provider"),
            ),
            ("transcript_segments".to_string(), serde_json::json!([])),
            (
                "transcript_format_version".to_string(),
                serde_json::json!(2),
            ),
        ];
        let bound = r#"{"stt_provider":"new-provider","transcript_segments":[]}"#;
        assert!(matches!(
            publish_or_create_draft(
                &db,
                &s,
                "new transcript",
                bound,
                patch,
                vec![],
                true,
                "2026-11-15T00:00:00Z"
            ),
            ProducerPublishOutcome::Applied { .. }
        ));
        let rec = RecordingsRepo::get_by_id(&db.conn().unwrap(), &id).unwrap();
        assert_eq!(
            rec.stt_provider.as_deref(),
            Some("new-provider"),
            "STT provider must update the real recordings column"
        );
        assert!(
            matches!(rec.status, ProcessingStatus::Completed { .. }),
            "clean STT apply must complete processing_status atomically"
        );
        // High #10-3: clean STT apply must NOT write a shadow metadata.stt_provider
        // key AND must stamp the `"metadata"` LWW revision alongside `"transcript"`.
        assert!(
            rec.metadata.get("stt_provider").is_none(),
            "stt_provider must live in the column, never as a shadow metadata key: {}",
            rec.metadata
        );
        let meta_rev_count: i64 = db
            .conn()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'metadata'",
                [id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            meta_rev_count, 1,
            "clean publish that mutates metadata must stamp the 'metadata' LWW revision"
        );
    }

    #[test]
    fn regression_stt_conflict_on_untranscribed_row_does_not_mark_completed() {
        let (_t, db, id) = setup();
        RecordingsRepo::set_processing_status(
            &db.conn().unwrap(),
            &id,
            &ProcessingStatus::Processing {
                started_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let s = start(&db, &id, ContentField::Transcript, &[]);
        // Dirty frontier on a brand-new recording (transcript IS NULL):
        // Branch B retains the draft and must NOT falsely mark Completed.
        assert!(matches!(
            publish_or_create_draft(
                &db,
                &s,
                "first transcript draft",
                "{}",
                vec![],
                vec![],
                false,
                "2026-11-15T00:00:00Z"
            ),
            ProducerPublishOutcome::DraftRetained { .. }
        ));
        let rec = RecordingsRepo::get_by_id(&db.conn().unwrap(), &id).unwrap();
        assert!(rec.transcript.is_none());
        assert!(
            matches!(rec.status, ProcessingStatus::Failed { .. }),
            "untranscribed conflict draft must recover Processing to Failed, not Completed: {:?}",
            rec.status
        );
    }

    #[test]
    fn regression_stt_conflict_non_processing_row_does_not_stamp_status_revision() {
        let (_t, db, id) = setup();
        // Row stays Pending (not Processing).
        let s = start(&db, &id, ContentField::Transcript, &[]);
        assert!(matches!(
            publish_or_create_draft(
                &db,
                &s,
                "draft body",
                "{}",
                vec![],
                vec![],
                false,
                "2026-11-15T00:00:00Z"
            ),
            ProducerPublishOutcome::DraftRetained { .. }
        ));
        let status_rev_count: i64 = db
            .conn()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'processing_status'",
                [id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            status_rev_count, 0,
            "0-row processing_status UPDATE must not stamp processing_status LWW revision"
        );
    }

    #[test]
    fn regression_stt_conflict_transaction_must_complete_status() {
        let (_t, db, id) = setup();
        RecordingsRepo::set_processing_status(
            &db.conn().unwrap(),
            &id,
            &ProcessingStatus::Processing {
                started_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let s = start(&db, &id, ContentField::Transcript, &[]);
        RecordingsRepo::persist_producer_update(
            &db.conn().unwrap(),
            &id,
            &ProducerPersist {
                transcript: Some("clinician".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(
            publish(&db, &s, "stale", vec![]),
            ProducerPublishOutcome::DraftRetained { .. }
        ));
        assert!(
            matches!(
                RecordingsRepo::get_by_id(&db.conn().unwrap(), &id)
                    .unwrap()
                    .status,
                ProcessingStatus::Completed { .. }
            ),
            "conflict transaction must complete the owned Processing status atomically"
        );
    }

    #[test]
    fn regression_clean_publish_stats_preserve_siblings() {
        let (_t, db, id) = setup();
        RecordingsRepo::persist_producer_update(
            &db.conn().unwrap(),
            &id,
            &ProducerPersist {
                metadata_patch: vec![(
                    "generation_stats".into(),
                    serde_json::json!({"letter": {"keep": true}}),
                )],
                ..Default::default()
            },
        )
        .unwrap();
        let s = start(&db, &id, ContentField::SoapNote, &[]);
        let _ = publish(
            &db,
            &s,
            "generated",
            vec![(
                "generation_stats".into(),
                serde_json::json!({"soap": {"model": "mock"}}),
            )],
        );
        assert_eq!(
            RecordingsRepo::get_by_id(&db.conn().unwrap(), &id)
                .unwrap()
                .metadata["generation_stats"]["letter"]["keep"],
            serde_json::json!(true),
            "clean publish must one-level merge generation_stats, preserving siblings"
        );
    }

    #[test]
    fn regression_actual_document_array_payload_must_install_metadata_on_apply() {
        let (_t, db, id) = setup();
        let s = start(&db, &id, ContentField::SoapNote, &[]);
        // Exact production serialization (Vec<(String, Value)> → array of pairs).
        let patch: Vec<(String, serde_json::Value)> =
            vec![("icd_codes".into(), serde_json::json!(["synthetic-code"]))];
        let bound = serde_json::json!({ "metadata_patch": serde_json::to_value(&patch).unwrap() })
            .to_string();
        assert!(matches!(
            publish_or_create_draft(
                &db,
                &s,
                "generated",
                &bound,
                patch.clone(),
                vec![],
                false,
                "2026-11-15T00:00:00Z"
            ),
            ProducerPublishOutcome::DraftRetained { .. }
        ));
        let c = db.conn().unwrap();
        let d = medical_db::generated_drafts::GeneratedDraftsRepo::find_by_job_id(&c, &s.job_id)
            .unwrap()
            .unwrap();
        let tx = medical_db::unchecked_transaction_immediate(&c).unwrap();
        medical_db::generated_drafts::GeneratedDraftsRepo::apply_in_tx(
            &tx,
            &d.draft_id,
            Uuid::new_v4(),
            "2026-11-15T00:00:00Z",
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            RecordingsRepo::get_by_id(&c, &id).unwrap().metadata["icd_codes"],
            serde_json::json!(["synthetic-code"]),
            "actual producer array payload must install metadata on apply"
        );
    }

    #[test]
    fn control_clean_publish_and_target_conflict() {
        let (_t, db, id) = setup();
        let s = start(&db, &id, ContentField::SoapNote, &[]);
        assert!(matches!(
            publish(&db, &s, "generated", vec![]),
            ProducerPublishOutcome::Applied { .. }
        ));
        assert_eq!(
            RecordingsRepo::get_by_id(&db.conn().unwrap(), &id)
                .unwrap()
                .soap_note
                .as_deref(),
            Some("generated")
        );
        let s = start(&db, &id, ContentField::SoapNote, &[]);
        RecordingsRepo::persist_producer_update(
            &db.conn().unwrap(),
            &id,
            &ProducerPersist {
                soap_note: Some("clinician".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(
            publish(&db, &s, "stale", vec![]),
            ProducerPublishOutcome::DraftRetained { .. }
        ));
        let conn = db.conn().unwrap();
        assert_eq!(
            RecordingsRepo::get_by_id(&conn, &id)
                .unwrap()
                .soap_note
                .as_deref(),
            Some("clinician")
        );
        assert_eq!(
            medical_db::generated_drafts::GeneratedDraftsRepo::count_unapplied(&conn, &id).unwrap(),
            1
        );
    }
}
