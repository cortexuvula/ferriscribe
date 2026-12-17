//! Encrypted conflict-draft storage for generated output that cannot
//! auto-apply because a concurrent clinician edit, frontier uncertainty,
//! or changed input occurred during the generation (Stage17 E2,
//! selected-e2-runtime-contract §2, DB-safety plan DB-08).
//!
//! All data lives inside the already-encrypted clinical DB's
//! [`recording_generated_drafts`](crate::migrations::m025_recording_generated_drafts)
//! table — no plaintext files, no settings/localStorage fallback.
//!
//! Lifecycle: `unapplied` → ( `applied` | `dismissed` ). Rows are
//! retained for the recording's lifetime (including soft-delete),
//! cascade on hard purge, and survive sync (they are never transferred).

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::DbResult;
use crate::content_identity::{ContentField, ContentIdentityRepo, FieldMutationIdentity};

/// Typed conflict reason, serialized as snake_case string in the DB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictReason {
    #[serde(rename = "target_modified_since_start")]
    TargetModifiedSinceStart,
    #[serde(rename = "input_modified_since_start")]
    InputModifiedSinceStart,
    #[serde(rename = "frontier_dirty_or_uncertain")]
    FrontierDirtyOrUncertain,
}

impl ConflictReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TargetModifiedSinceStart => "target_modified_since_start",
            Self::InputModifiedSinceStart => "input_modified_since_start",
            Self::FrontierDirtyOrUncertain => "frontier_dirty_or_uncertain",
        }
    }

    pub fn from_str_exact(s: &str) -> Option<Self> {
        match s {
            "target_modified_since_start" => Some(Self::TargetModifiedSinceStart),
            "input_modified_since_start" => Some(Self::InputModifiedSinceStart),
            "frontier_dirty_or_uncertain" => Some(Self::FrontierDirtyOrUncertain),
            _ => None,
        }
    }
}

/// Lifecycle state for a generated draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DraftLifecycle {
    #[serde(rename = "unapplied")]
    Unapplied,
    #[serde(rename = "applied")]
    Applied,
    #[serde(rename = "dismissed")]
    Dismissed,
}

impl DraftLifecycle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unapplied => "unapplied",
            Self::Applied => "applied",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn from_str_exact(s: &str) -> Option<Self> {
        match s {
            "unapplied" => Some(Self::Unapplied),
            "applied" => Some(Self::Applied),
            "dismissed" => Some(Self::Dismissed),
            _ => None,
        }
    }
}

/// The full generated-draft row, as stored in the DB.
#[derive(Debug, Clone)]
pub struct GeneratedDraft {
    pub draft_id: Uuid,
    pub job_id: Uuid,
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    pub field: ContentField,
    pub doc_type: String,
    pub body: String,
    pub bound_metadata_json: String,
    pub captured_target_generation: i64,
    pub captured_inputs_json: String,
    pub observed_target_generation: i64,
    pub provider_name: String,
    pub model_name: String,
    pub conflict_reason: ConflictReason,
    pub lifecycle_state: DraftLifecycle,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub applied_operation_id: Option<Uuid>,
    pub applied_result_generation: Option<i64>,
}

/// A summary of a draft, suitable for list responses (no body).
#[derive(Debug, Clone, Serialize)]
pub struct DraftSummary {
    pub draft_id: Uuid,
    pub job_id: Uuid,
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    pub field: String,
    pub doc_type: String,
    pub conflict_reason: String,
    pub lifecycle_state: String,
    pub captured_target_generation: i64,
    pub observed_target_generation: i64,
    pub provider_name: String,
    pub model_name: String,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

/// Data needed to insert a new generated draft row.
pub struct NewGeneratedDraft {
    pub job_id: Uuid,
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    pub field: ContentField,
    pub doc_type: String,
    pub body: String,
    pub bound_metadata_json: String,
    pub captured_target_generation: i64,
    pub captured_inputs_json: String,
    pub observed_target_generation: i64,
    pub provider_name: String,
    pub model_name: String,
    pub conflict_reason: ConflictReason,
    pub created_at: DateTime<Utc>,
}

/// Repository for `recording_generated_drafts`.
pub struct GeneratedDraftsRepo;

impl GeneratedDraftsRepo {
    /// Insert a new draft row (idempotent on `job_id`).
    /// Returns the existing row if `job_id` already exists.
    pub fn insert_in_tx(
        conn: &Connection,
        new: &NewGeneratedDraft,
    ) -> DbResult<Option<GeneratedDraft>> {
        // Idempotent: if the job_id already exists, return the existing row.
        if let Some(existing) = Self::find_by_job_id(conn, &new.job_id)? {
            return Ok(Some(existing));
        }

        let draft_id = Uuid::new_v4();
        let created_at_str = new.created_at.to_rfc3339();
        conn.execute(
            "INSERT INTO recording_generated_drafts
             (draft_id, job_id, recording_id, incarnation, field, doc_type,
              body, bound_metadata_json, captured_target_generation,
              captured_inputs_json, observed_target_generation,
              provider_name, model_name, conflict_reason, lifecycle_state,
              created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'unapplied', ?15)",
            params![
                draft_id.to_string(),
                new.job_id.to_string(),
                new.recording_id.to_string(),
                new.incarnation.to_string(),
                new.field.as_str(),
                new.doc_type,
                new.body,
                new.bound_metadata_json,
                new.captured_target_generation,
                new.captured_inputs_json,
                new.observed_target_generation,
                new.provider_name,
                new.model_name,
                new.conflict_reason.as_str(),
                created_at_str,
            ],
        )?;

        Ok(None)
    }

    /// Find a draft by draft_id.
    pub fn find_by_draft_id(
        conn: &Connection,
        draft_id: &Uuid,
    ) -> DbResult<Option<GeneratedDraft>> {
        let id_str = draft_id.to_string();
        let mut stmt = conn.prepare(
            "SELECT draft_id, job_id, recording_id, incarnation, field, doc_type,
                    body, bound_metadata_json, captured_target_generation,
                    captured_inputs_json, observed_target_generation,
                    provider_name, model_name, conflict_reason, lifecycle_state,
                    created_at, resolved_at, applied_operation_id, applied_result_generation
             FROM recording_generated_drafts WHERE draft_id = ?1",
        )?;

        let mut rows = stmt.query_map(params![id_str], Self::row_mapper)?;
        match rows.next() {
            Some(Ok(draft)) => Ok(Some(draft)),
            Some(Err(e)) => Err(crate::DbError::Sqlite(e)),
            None => Ok(None),
        }
    }

    /// Find a draft by job_id (idempotent lookup).
    pub fn find_by_job_id(conn: &Connection, job_id: &Uuid) -> DbResult<Option<GeneratedDraft>> {
        let id_str = job_id.to_string();
        let mut stmt = conn.prepare(
            "SELECT draft_id, job_id, recording_id, incarnation, field, doc_type,
                    body, bound_metadata_json, captured_target_generation,
                    captured_inputs_json, observed_target_generation,
                    provider_name, model_name, conflict_reason, lifecycle_state,
                    created_at, resolved_at, applied_operation_id, applied_result_generation
             FROM recording_generated_drafts WHERE job_id = ?1",
        )?;

        let mut rows = stmt.query_map(params![id_str], Self::row_mapper)?;
        match rows.next() {
            Some(Ok(draft)) => Ok(Some(draft)),
            Some(Err(e)) => Err(crate::DbError::Sqlite(e)),
            None => Ok(None),
        }
    }

    /// List drafts for a recording. Optionally filter by lifecycle_state(s)
    /// and field. Returns newest first.
    pub fn list_for_recording(
        conn: &Connection,
        recording_id: &Uuid,
        include_resolved: bool,
        field_filter: Option<ContentField>,
    ) -> DbResult<Vec<GeneratedDraft>> {
        let id_str = recording_id.to_string();

        let mut sql = String::from(
            "SELECT draft_id, job_id, recording_id, incarnation, field, doc_type,
                    body, bound_metadata_json, captured_target_generation,
                    captured_inputs_json, observed_target_generation,
                    provider_name, model_name, conflict_reason, lifecycle_state,
                    created_at, resolved_at, applied_operation_id, applied_result_generation
             FROM recording_generated_drafts WHERE recording_id = ?1",
        );

        if !include_resolved {
            sql.push_str(" AND lifecycle_state = 'unapplied'");
        }
        if let Some(f) = field_filter {
            let field_str = f.as_str().to_string();
            sql.push_str(&format!(" AND field = '{}'", field_str.replace('\'', "''")));
        }
        sql.push_str(" ORDER BY created_at DESC");

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![id_str], Self::row_mapper)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row?);
        }
        Ok(results)
    }

    /// List unapplied drafts for a recording, as summaries.
    pub fn list_summaries(
        conn: &Connection,
        recording_id: &Uuid,
        include_resolved: bool,
    ) -> DbResult<Vec<DraftSummary>> {
        let id_str = recording_id.to_string();

        let mut sql = String::from(
            "SELECT draft_id, job_id, recording_id, incarnation, field, doc_type,
                    conflict_reason, lifecycle_state, captured_target_generation,
                    observed_target_generation, provider_name, model_name,
                    created_at, resolved_at
             FROM recording_generated_drafts WHERE recording_id = ?1",
        );
        if !include_resolved {
            sql.push_str(" AND lifecycle_state = 'unapplied'");
        }
        sql.push_str(" ORDER BY created_at DESC");

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![id_str], |row| {
            let draft_id_str: String = row.get(0)?;
            let job_id_str: String = row.get(1)?;
            let rec_id_str: String = row.get(2)?;
            let incarnation_str: String = row.get(3)?;
            let field_str: String = row.get(4)?;
            let doc_type: String = row.get(5)?;
            let conflict_reason_str: String = row.get(6)?;
            let lifecycle_state_str: String = row.get(7)?;
            let captured_target_generation: i64 = row.get(8)?;
            let observed_target_generation: i64 = row.get(9)?;
            let provider_name: String = row.get(10)?;
            let model_name: String = row.get(11)?;
            let created_at_str: String = row.get(12)?;
            let resolved_at_str: Option<String> = row.get(13)?;

            Ok(DraftSummary {
                draft_id: Uuid::parse_str(&draft_id_str).unwrap_or_default(),
                job_id: Uuid::parse_str(&job_id_str).unwrap_or_default(),
                recording_id: Uuid::parse_str(&rec_id_str).unwrap_or_default(),
                incarnation: Uuid::parse_str(&incarnation_str).unwrap_or_default(),
                field: field_str,
                doc_type,
                conflict_reason: conflict_reason_str,
                lifecycle_state: lifecycle_state_str,
                captured_target_generation,
                observed_target_generation,
                provider_name,
                model_name,
                created_at: created_at_str,
                resolved_at: resolved_at_str,
            })
        })?;

        let mut results = Vec::new();
        for row in rows {
            results.push(row?);
        }
        Ok(results)
    }

    /// Apply a draft: verify lifecycle_state == 'unapplied', write body +
    /// bound_metadata as content + advance identity in the caller's
    /// transaction. DOES NOT commit — the caller owns the transaction so
    /// the apply can be atomic with `ContentIdentityRepo::advance_in_tx`.
    ///
    /// Stage17 R3 (C5/W1-lifecycle):
    /// - refuses a trashed/missing recording (affected-row checked, never
    ///   a silent zero-row "success");
    /// - accepts `metadata_patch` in BOTH object and array-of-pairs form
    ///   (the actual producer serialization);
    /// - `generation_stats` merges ONE LEVEL, preserving sibling doc stats;
    /// - transcript drafts install `transcript_format_version`,
    ///   `metadata_remove`, and the `recordings.stt_provider` COLUMN (not a
    ///   shadow metadata key) and complete the row's `Processing` status in
    ///   this same transaction;
    /// - writes the mandatory LWW `recording_field_revisions` row and the
    ///   freshness `generation_provenance` row (from the bound digests)
    ///   in this same transaction.
    ///
    /// Returns the applied identity.
    pub fn apply_in_tx(
        conn: &Connection,
        draft_id: &Uuid,
        applied_operation_id: Uuid,
        now_rfc3339: &str,
    ) -> DbResult<FieldMutationIdentity> {
        let draft = Self::find_by_draft_id(conn, draft_id)?
            .ok_or_else(|| crate::DbError::NotFound(format!("draft {draft_id} not found")))?;

        if !matches!(draft.lifecycle_state, DraftLifecycle::Unapplied) {
            return Err(crate::DbError::Constraint(format!(
                "draft {draft_id} is in state {:?}; only 'unapplied' can be applied",
                draft.lifecycle_state.as_str()
            )));
        }

        // W1-lifecycle: the owning recording must be Active — a trashed row
        // must refuse, not mark the draft applied over a zero-row update.
        let id_str = draft.recording_id.to_string();
        let is_active: bool = conn
            .query_row(
                "SELECT deleted_at IS NULL FROM recordings WHERE id = ?1",
                [&id_str],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !is_active {
            return Err(crate::DbError::NotFound(format!(
                "recording {} is deleted or missing; draft apply refused",
                draft.recording_id
            )));
        }

        // Write the field content (body) and advance identity.
        let body: Option<&str> = if draft.body.is_empty() {
            None
        } else {
            Some(&draft.body)
        };

        // Parse bound_metadata_json and apply bound auxiliary payload
        // atomically with the text/identity changes. A malformed payload
        // refuses the apply (fail closed) rather than silently installing
        // a partial patch.
        let bound_meta: serde_json::Value = serde_json::from_str(&draft.bound_metadata_json)
            .map_err(|e| {
                crate::DbError::Constraint(format!(
                    "draft {draft_id} bound_metadata_json is not valid JSON: {e}"
                ))
            })?;
        let bound_obj = bound_meta.as_object();

        // Read current metadata for merging.
        let current_meta: Option<String> = conn
            .query_row(
                "SELECT metadata FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
                [&id_str],
                |row| row.get(0),
            )
            .optional()
            .map_err(crate::DbError::from)?;
        let mut metadata: serde_json::Value = current_meta
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        if !metadata.is_object() {
            metadata = serde_json::json!({});
        }
        let original_metadata = metadata.clone();
        let mut metadata_mutated = false;

        // The STT provider for transcript drafts — written to the real
        // recordings column below, never a shadow metadata key.
        let mut stt_provider_col: Option<String> = None;
        // Transcript format evidence bound to the new text.
        let mut transcript_format_version: Option<serde_json::Value> = None;
        // Keys removed from metadata on apply.
        let mut remove_keys: Vec<String> = Vec::new();

        if draft.field == ContentField::Transcript {
            if let Some(bound) = bound_obj
                && let Some(obj) = metadata.as_object_mut()
            {
                if let Some(segments) = bound.get("transcript_segments") {
                    obj.insert("transcript_segments".into(), segments.clone());
                    metadata_mutated = true;
                }
                if let Some(outcome) = bound.get("diarization_outcome") {
                    obj.insert("diarization_outcome".into(), outcome.clone());
                    metadata_mutated = true;
                }
                if let Some(reason) = bound.get("diarization_reason") {
                    obj.insert("diarization_reason".into(), reason.clone());
                    metadata_mutated = true;
                }
                if let Some(version) = bound.get("transcript_format_version") {
                    transcript_format_version = Some(version.clone());
                    metadata_mutated = true;
                }
                if let Some(provider) = bound.get("stt_provider").and_then(|v| v.as_str()) {
                    stt_provider_col = Some(provider.to_string());
                }
                if let Some(removes) = bound.get("metadata_remove").and_then(|v| v.as_array()) {
                    for key in removes {
                        if let Some(k) = key.as_str() {
                            remove_keys.push(k.to_string());
                        }
                    }
                }
            }
        } else {
            // Document drafts (soap, referral, letter, peer_discussion,
            // synopsis): merge metadata_patch entries from the bound
            // payload — BOTH object form and the actual producer
            // array-of-pairs serialization install identically.
            if let Some(bound) = bound_obj
                && let Some(obj) = metadata.as_object_mut()
            {
                match bound.get("metadata_patch") {
                    Some(serde_json::Value::Object(patch)) => {
                        for (k, v) in patch {
                            Self::install_patch_entry(obj, k, v.clone());
                            metadata_mutated = true;
                        }
                    }
                    Some(serde_json::Value::Array(pairs)) => {
                        for pair in pairs {
                            if let Some(kv) = pair.as_array()
                                && kv.len() == 2
                                && let Some(k) = kv[0].as_str()
                            {
                                Self::install_patch_entry(obj, k, kv[1].clone());
                                metadata_mutated = true;
                            }
                        }
                    }
                    _ => {}
                }
                if let Some(removes) = bound.get("metadata_remove").and_then(|v| v.as_array()) {
                    for key in removes {
                        if let Some(k) = key.as_str() {
                            remove_keys.push(k.to_string());
                        }
                    }
                }
            }
        }
        if let Some(version) = transcript_format_version
            && let Some(obj) = metadata.as_object_mut()
        {
            obj.insert("transcript_format_version".into(), version);
            metadata_mutated = true;
        }
        if let Some(obj) = metadata.as_object_mut() {
            for k in &remove_keys {
                obj.remove(k);
                metadata_mutated = true;
            }
            // The provider lives in the column; a legacy shadow metadata
            // key from older rows is cleaned so the two can never disagree.
            if stt_provider_col.is_some() && obj.remove("stt_provider").is_some() {
                metadata_mutated = true;
            }
        }
        if metadata != original_metadata {
            metadata_mutated = true;
        }

        let metadata_str = serde_json::to_string(&metadata).unwrap_or_else(|_| "{}".to_string());

        // Update the recording field — either through column write (for
        // physical columns) or metadata.synopsis update.
        if let Some(col) = draft.field.column() {
            if draft.field == ContentField::Transcript {
                // Column write + provider column + atomic Processing→
                // Completed status recovery in this same statement set.
                let status_json = Self::completed_status_json(now_rfc3339);
                conn.execute(
                    "UPDATE recordings
                     SET transcript = ?2, metadata = ?3, stt_provider = ?4,
                         processing_status = ?5, updated_at = ?6
                     WHERE id = ?1 AND deleted_at IS NULL",
                    params![
                        id_str,
                        body,
                        metadata_str,
                        stt_provider_col,
                        status_json,
                        now_rfc3339
                    ],
                )?;
            } else {
                let rows = conn.execute(
                    &format!(
                        "UPDATE recordings SET {} = ?2, metadata = ?3, updated_at = ?4 WHERE id = ?1 AND deleted_at IS NULL",
                        col
                    ),
                    params![id_str, body, metadata_str, now_rfc3339],
                )?;
                if rows == 0 {
                    return Err(crate::DbError::NotFound(format!(
                        "recording {} was deleted during draft apply",
                        draft.recording_id
                    )));
                }
            }
        } else {
            // Synopsis: body goes into metadata.synopsis (already merged above
            // via bound payload or directly). Need to re-borrow for the
            // synopsis-specific mutation after the bound-payload block dropped
            // its mutable borrow.
            if let Some(obj) = metadata.as_object_mut() {
                match body {
                    Some(text) => {
                        obj.insert(
                            "synopsis".into(),
                            serde_json::Value::String(text.to_owned()),
                        );
                    }
                    None => {
                        obj.remove("synopsis");
                    }
                }
            }
            let final_meta = serde_json::to_string(&metadata).unwrap_or_else(|_| "{}".to_string());
            conn.execute(
                "UPDATE recordings SET metadata = ?1, updated_at = ?2 WHERE id = ?3 AND deleted_at IS NULL",
                params![final_meta, now_rfc3339, id_str],
            )?;
        }

        // C5.5: mandatory LWW revision row in this same transaction.
        // Synopsis lives inside `recordings.metadata`, so its syncable field
        // revision is `"metadata"` (never a non-syncable `"synopsis"` key).
        // Physical-column drafts stamp their own column AND `"metadata"`
        // whenever `recordings.metadata` was modified by the draft's bound
        // payload (e.g. `icd_codes`, `generation_stats`, `transcript_segments`,
        // `diarization_outcome`, or `metadata_remove`).
        if draft.field == ContentField::Synopsis {
            crate::content_sync::ContentSyncRepo::upsert_revision(
                conn,
                &draft.recording_id,
                "metadata",
                now_rfc3339,
                None,
            )?;
        } else {
            crate::content_sync::ContentSyncRepo::upsert_revision(
                conn,
                &draft.recording_id,
                draft.field.as_str(),
                now_rfc3339,
                None,
            )?;
            if metadata_mutated {
                crate::content_sync::ContentSyncRepo::upsert_revision(
                    conn,
                    &draft.recording_id,
                    "metadata",
                    now_rfc3339,
                    None,
                )?;
            }
        }
        if draft.field == ContentField::Transcript {
            // The status transition rides the same transaction; stamp the
            // processing_status revision like the repo's own status writer.
            crate::content_sync::ContentSyncRepo::upsert_revision(
                conn,
                &draft.recording_id,
                "processing_status",
                now_rfc3339,
                None,
            )?;
        }
        // C5.5: freshness provenance from the bound digests, same tx.
        Self::write_bound_provenance(conn, &draft, bound_obj)?;

        // Advance content identity.
        let result_identity =
            ContentIdentityRepo::advance_in_tx(conn, &draft.recording_id, draft.field)?;

        // Mark draft applied.
        conn.execute(
            "UPDATE recording_generated_drafts
             SET lifecycle_state = 'applied',
                 resolved_at = ?2,
                 applied_operation_id = ?3,
                 applied_result_generation = ?4
             WHERE draft_id = ?1",
            params![
                draft_id.to_string(),
                now_rfc3339,
                applied_operation_id.to_string(),
                result_identity.generation,
            ],
        )?;

        Ok(result_identity)
    }

    /// One-level `generation_stats` merge; every other patch key replaces.
    fn install_patch_entry(
        obj: &mut serde_json::Map<String, serde_json::Value>,
        key: &str,
        value: serde_json::Value,
    ) {
        if key == "generation_stats"
            && let (Some(existing), Some(incoming)) =
                (obj.get("generation_stats"), value.as_object())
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

    /// Serialize the atomic `processing_status = Completed` JSON payload.
    fn completed_status_json(now_rfc3339: &str) -> String {
        let completed_at = chrono::DateTime::parse_from_rfc3339(now_rfc3339)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now());
        serde_json::to_string(
            &medical_core::types::recording::ProcessingStatus::Completed { completed_at },
        )
        .unwrap_or_else(|_| r#"{"status":"completed"}"#.into())
    }

    /// Write the freshness provenance row when the bound payload carries
    /// the producer's captured input/output digests.
    fn write_bound_provenance(
        conn: &Connection,
        draft: &GeneratedDraft,
        bound_obj: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> DbResult<()> {
        let Some(bound) = bound_obj else {
            return Ok(());
        };
        let (Some(input_digest), Some(output_digest)) = (
            bound.get("input_digest").and_then(|v| v.as_str()),
            bound.get("output_digest").and_then(|v| v.as_str()),
        ) else {
            return Ok(());
        };
        let doc_type = match draft.doc_type.as_str() {
            "transcript" => "transcript",
            "soap" => "soap",
            "referral" => "referral",
            "letter" => "letter",
            "peer_discussion" => "peer_discussion",
            "synopsis" => "synopsis",
            _ => return Ok(()),
        };
        let insert = crate::generation_provenance::ProvenanceInsert {
            recording_id: draft.recording_id,
            doc_type,
            ai_provider: draft.provider_name.clone(),
            ai_model: draft.model_name.clone(),
            input_digest: input_digest.to_string(),
            output_digest: output_digest.to_string(),
            source_digest: bound
                .get("source_digest")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        };
        crate::generation_provenance::GenerationProvenanceRepo::upsert(conn, &insert)
    }

    /// Dismiss a draft (mark as dismissed without touching recording
    /// content).
    ///
    /// W1-lifecycle: refuses a trashed/missing recording; a REPEATED
    /// dismiss of an already-dismissed draft is an idempotent success
    /// (lost-ACK replay); an `applied` draft refuses.
    pub fn dismiss_in_tx(conn: &Connection, draft_id: &Uuid, now_rfc3339: &str) -> DbResult<()> {
        let draft = Self::find_by_draft_id(conn, draft_id)?
            .ok_or_else(|| crate::DbError::NotFound(format!("draft {draft_id} not found")))?;

        // Idempotent replay: an already-dismissed draft succeeds without
        // a second mutation.
        if matches!(draft.lifecycle_state, DraftLifecycle::Dismissed) {
            return Ok(());
        }

        if !matches!(draft.lifecycle_state, DraftLifecycle::Unapplied) {
            return Err(crate::DbError::Constraint(format!(
                "draft {draft_id} is in state {:?}; only 'unapplied' can be dismissed",
                draft.lifecycle_state.as_str()
            )));
        }

        // W1-lifecycle: refuse dismiss while the recording is in Trash —
        // rows stay retained across soft-delete and reappear on restore.
        let is_active: bool = conn
            .query_row(
                "SELECT deleted_at IS NULL FROM recordings WHERE id = ?1",
                [draft.recording_id.to_string()],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !is_active {
            return Err(crate::DbError::NotFound(format!(
                "recording {} is deleted or missing; draft dismiss refused",
                draft.recording_id
            )));
        }

        // Lifecycle (R4): CONDITIONAL transition guarded on the row still
        // being 'unapplied'. A concurrent Apply that commits between the read
        // above and this UPDATE leaves the row 'applied'; the guarded UPDATE
        // then affects ZERO rows and we refuse instead of overwriting the
        // committed apply (which would corrupt the lifecycle tuple by keeping
        // applied_operation_id / applied_result_generation under a dismissed
        // state). A dismissed row with apply-only fields set is exactly what
        // backup verification refuses.
        let affected = conn.execute(
            "UPDATE recording_generated_drafts
             SET lifecycle_state = 'dismissed', resolved_at = ?2
             WHERE draft_id = ?1 AND lifecycle_state = 'unapplied'",
            params![draft_id.to_string(), now_rfc3339],
        )?;
        if affected == 1 {
            return Ok(());
        }
        // Zero rows: re-read to disambiguate the racer.
        let after = Self::find_by_draft_id(conn, draft_id)?
            .ok_or_else(|| crate::DbError::NotFound(format!("draft {draft_id} not found")))?;
        match after.lifecycle_state {
            DraftLifecycle::Dismissed => Ok(()), // lost-ACK replay, idempotent
            DraftLifecycle::Applied => Err(crate::DbError::Constraint(format!(
                "draft {draft_id} was applied concurrently; dismiss refused"
            ))),
            DraftLifecycle::Unapplied => Err(crate::DbError::Constraint(format!(
                "draft {draft_id} dismiss affected no rows while still unapplied"
            ))),
        }
    }

    /// Count unapplied drafts for a recording.
    pub fn count_unapplied(conn: &Connection, recording_id: &Uuid) -> DbResult<i64> {
        let id_str = recording_id.to_string();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM recording_generated_drafts
             WHERE recording_id = ?1 AND lifecycle_state = 'unapplied'",
            params![id_str],
            |r| r.get(0),
        )?;
        Ok(count)
    }

    /// Map a SQL row to a GeneratedDraft.
    fn row_mapper(row: &rusqlite::Row<'_>) -> rusqlite::Result<GeneratedDraft> {
        let draft_id_str: String = row.get(0)?;
        let job_id_str: String = row.get(1)?;
        let rec_id_str: String = row.get(2)?;
        let incarnation_str: String = row.get(3)?;
        let field_str: String = row.get(4)?;
        let doc_type: String = row.get(5)?;
        let body: String = row.get(6)?;
        let bound_metadata_json: String = row.get(7)?;
        let captured_target_generation: i64 = row.get(8)?;
        let captured_inputs_json: String = row.get(9)?;
        let observed_target_generation: i64 = row.get(10)?;
        let provider_name: String = row.get(11)?;
        let model_name: String = row.get(12)?;
        let conflict_reason_str: String = row.get(13)?;
        let lifecycle_state_str: String = row.get(14)?;
        let created_at_str: String = row.get(15)?;
        let resolved_at_str: Option<String> = row.get(16)?;
        let applied_op_str: Option<String> = row.get(17)?;
        let applied_result_gen: Option<i64> = row.get(18)?;

        let draft_id = Uuid::parse_str(&draft_id_str).unwrap_or_default();
        let job_id = Uuid::parse_str(&job_id_str).unwrap_or_default();
        let recording_id = Uuid::parse_str(&rec_id_str).unwrap_or_default();
        let incarnation = Uuid::parse_str(&incarnation_str).unwrap_or_default();
        let field = ContentField::from_str_exact(&field_str).unwrap_or(ContentField::Transcript);
        let conflict_reason = ConflictReason::from_str_exact(&conflict_reason_str)
            .unwrap_or(ConflictReason::TargetModifiedSinceStart);
        let lifecycle_state = DraftLifecycle::from_str_exact(&lifecycle_state_str)
            .unwrap_or(DraftLifecycle::Unapplied);
        let applied_operation_id = applied_op_str.and_then(|s| Uuid::parse_str(&s).ok());

        Ok(GeneratedDraft {
            draft_id,
            job_id,
            recording_id,
            incarnation,
            field,
            doc_type,
            body,
            bound_metadata_json,
            captured_target_generation,
            captured_inputs_json,
            observed_target_generation,
            provider_name,
            model_name,
            conflict_reason,
            lifecycle_state,
            created_at: crate::parse_db_timestamp(15, &created_at_str, "created_at")
                .unwrap_or_else(|_| DateTime::from_timestamp_nanos(0)),
            resolved_at: resolved_at_str
                .as_deref()
                .and_then(|s| crate::parse_db_timestamp(16, s, "resolved_at").ok()),
            applied_operation_id,
            applied_result_generation: applied_result_gen,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::MigrationEngine;
    use crate::recordings::RecordingsRepo;
    use medical_core::types::recording::Recording;

    fn migrated() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        MigrationEngine::migrate(&conn).unwrap();
        conn
    }

    fn insert_recording(conn: &Connection) -> Uuid {
        let rec = Recording::new("test.wav", std::path::PathBuf::from("/tmp/test.wav"));
        RecordingsRepo::insert(conn, &rec).expect("insert");
        rec.id
    }

    fn make_new_draft(recording_id: Uuid, incarnation: Uuid, job_id: Uuid) -> NewGeneratedDraft {
        NewGeneratedDraft {
            job_id,
            recording_id,
            incarnation,
            field: ContentField::SoapNote,
            doc_type: "soap".into(),
            body: "S: Headache\nO: Alert\nA: Tension HA\nP: Rest".into(),
            bound_metadata_json: r#"{"icd_codes":[]}"#.into(),
            captured_target_generation: 0,
            captured_inputs_json: r#"{"transcript":"0"}"#.into(),
            observed_target_generation: 0,
            provider_name: "ollama".into(),
            model_name: "llama3".into(),
            conflict_reason: ConflictReason::TargetModifiedSinceStart,
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn insert_and_find_by_id() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();
        let job_id = Uuid::new_v4();
        let new = make_new_draft(rec_id, snap.incarnation, job_id);

        let existing = GeneratedDraftsRepo::insert_in_tx(&conn, &new).unwrap();
        assert!(existing.is_none(), "no prior draft");

        let found = GeneratedDraftsRepo::find_by_draft_id(
            &conn,
            &Uuid::parse_str("00000000-0000-0000-0000-000000000000").unwrap(),
        )
        .unwrap();
        assert!(found.is_none(), "bogus draft_id returns none");
    }

    #[test]
    fn job_id_idempotent() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();
        let job_id = Uuid::new_v4();
        let new = make_new_draft(rec_id, snap.incarnation, job_id);

        let r1 = GeneratedDraftsRepo::insert_in_tx(&conn, &new).unwrap();
        assert!(r1.is_none(), "first insert: no existing");

        // Same job_id again.
        let r2 = GeneratedDraftsRepo::insert_in_tx(&conn, &new).unwrap();
        assert!(r2.is_some(), "second insert returns existing");
    }

    #[test]
    fn list_unapplied() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();

        let j1 = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(&conn, &make_new_draft(rec_id, snap.incarnation, j1))
            .unwrap();

        let j2 = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(&conn, &make_new_draft(rec_id, snap.incarnation, j2))
            .unwrap();

        let list = GeneratedDraftsRepo::list_for_recording(&conn, &rec_id, false, None).unwrap();
        assert_eq!(list.len(), 2, "two unapplied drafts");
        assert!(
            list.iter()
                .all(|d| matches!(d.lifecycle_state, DraftLifecycle::Unapplied))
        );
    }

    #[test]
    fn apply_draft_advances_identity() {
        let conn = migrated();
        conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        let rec_id = insert_recording(&conn);
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();
        assert_eq!(
            snap.fields
                .iter()
                .find(|f| f.field == ContentField::SoapNote)
                .unwrap()
                .generation,
            0
        );

        let job_id = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(&conn, &make_new_draft(rec_id, snap.incarnation, job_id))
            .unwrap();

        let draft = GeneratedDraftsRepo::find_by_job_id(&conn, &job_id)
            .unwrap()
            .unwrap();

        let op_id = Uuid::new_v4();
        let now = chrono::Utc::now().to_rfc3339();
        let identity =
            GeneratedDraftsRepo::apply_in_tx(&conn, &draft.draft_id, op_id, &now).unwrap();

        assert_eq!(identity.field, ContentField::SoapNote);
        assert_eq!(identity.generation, 1, "advances from 0 to 1");

        let after = GeneratedDraftsRepo::find_by_draft_id(&conn, &draft.draft_id)
            .unwrap()
            .unwrap();
        assert!(matches!(after.lifecycle_state, DraftLifecycle::Applied));
        assert_eq!(
            after.applied_result_generation,
            Some(1),
            "records result generation"
        );

        // Body was written to the recording.
        let rec = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(
            rec.soap_note.as_deref(),
            Some("S: Headache\nO: Alert\nA: Tension HA\nP: Rest")
        );
    }

    #[test]
    fn dismiss_draft_marks_without_touching_recording() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();

        let job_id = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(&conn, &make_new_draft(rec_id, snap.incarnation, job_id))
            .unwrap();

        let draft = GeneratedDraftsRepo::find_by_job_id(&conn, &job_id)
            .unwrap()
            .unwrap();

        let now = chrono::Utc::now().to_rfc3339();
        GeneratedDraftsRepo::dismiss_in_tx(&conn, &draft.draft_id, &now).unwrap();

        let after = GeneratedDraftsRepo::find_by_draft_id(&conn, &draft.draft_id)
            .unwrap()
            .unwrap();
        assert!(matches!(after.lifecycle_state, DraftLifecycle::Dismissed));
        assert!(after.resolved_at.is_some());
        assert!(after.applied_operation_id.is_none());

        // Recording content unchanged.
        let rec = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert!(rec.soap_note.is_none());
    }

    // ── Stage17 R3 permanent regressions (Codie R3 probe equivalents) ──

    use crate::recordings::ProducerPersist;
    use medical_core::types::recording::ProcessingStatus;

    const NOW: &str = "2026-11-15T00:00:00Z";

    fn trashed(conn: &Connection, rec_id: &Uuid) {
        conn.execute(
            "UPDATE recordings SET deleted_at = '2026-11-15T00:00:00Z' WHERE id = ?1",
            [rec_id.to_string()],
        )
        .unwrap();
    }

    const TRANSCRIPT_PAYLOAD: &str = r#"{"transcript_segments":[{"text":"synthetic new body","speaker":null,"start":0.0,"end":1.0}],"diarization_outcome":"completed","transcript_format_version":2,"metadata_remove":["diarization_fold_evidence"],"stt_provider":"new-provider"}"#;

    #[test]
    fn regression_apply_stt_provider_must_update_column() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec_id,
            &ProducerPersist {
                stt_provider: Some("old-provider".into()),
                metadata_patch: vec![(
                    "generation_stats".into(),
                    serde_json::json!({"letter": {"preserve": "yes"}}),
                )],
                ..Default::default()
            },
        )
        .unwrap();
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();
        let job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: job,
                recording_id: rec_id,
                incarnation: snap.incarnation,
                field: ContentField::Transcript,
                doc_type: "transcript".into(),
                body: "synthetic new body".into(),
                bound_metadata_json: TRANSCRIPT_PAYLOAD.into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "mock".into(),
                model_name: "mock".into(),
                conflict_reason: ConflictReason::TargetModifiedSinceStart,
                created_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&conn, &job)
            .unwrap()
            .unwrap();
        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        GeneratedDraftsRepo::apply_in_tx(&tx, &d.draft_id, Uuid::new_v4(), NOW).unwrap();
        tx.commit().unwrap();
        let rec = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(
            rec.stt_provider.as_deref(),
            Some("new-provider"),
            "provider belongs to the new transcript in recordings.stt_provider, not a shadow metadata key"
        );
        assert_eq!(
            rec.transcript.as_deref(),
            Some("synthetic new body"),
            "apply installs the draft body"
        );
        assert!(
            rec.metadata.get("transcript_segments").is_some(),
            "apply binds transcript evidence with its text"
        );
    }

    #[test]
    fn regression_apply_transcript_format_version_and_removals_must_install() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec_id,
            &ProducerPersist {
                metadata_patch: vec![
                    ("transcript_format_version".into(), serde_json::json!(1)),
                    (
                        "diarization_fold_evidence".into(),
                        serde_json::json!("stale"),
                    ),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();
        let job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: job,
                recording_id: rec_id,
                incarnation: snap.incarnation,
                field: ContentField::Transcript,
                doc_type: "transcript".into(),
                body: "synthetic new body".into(),
                bound_metadata_json: TRANSCRIPT_PAYLOAD.into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "mock".into(),
                model_name: "mock".into(),
                conflict_reason: ConflictReason::TargetModifiedSinceStart,
                created_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&conn, &job)
            .unwrap()
            .unwrap();
        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        GeneratedDraftsRepo::apply_in_tx(&tx, &d.draft_id, Uuid::new_v4(), NOW).unwrap();
        tx.commit().unwrap();
        let rec = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(
            rec.metadata["transcript_format_version"],
            serde_json::json!(2),
            "bound new format must replace the old version atomically"
        );
        assert!(
            rec.metadata.get("diarization_fold_evidence").is_none(),
            "metadata_remove keys must be removed on apply"
        );
    }

    #[test]
    fn regression_apply_stats_must_preserve_sibling() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec_id,
            &ProducerPersist {
                metadata_patch: vec![(
                    "generation_stats".into(),
                    serde_json::json!({"letter": {"preserve": "yes"}}),
                )],
                ..Default::default()
            },
        )
        .unwrap();
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();
        let job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: job,
                recording_id: rec_id,
                incarnation: snap.incarnation,
                field: ContentField::SoapNote,
                doc_type: "soap".into(),
                body: "synthetic new body".into(),
                bound_metadata_json:
                    r#"{"metadata_patch":{"generation_stats":{"soap":{"model":"mock"}}}}"#.into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "mock".into(),
                model_name: "mock".into(),
                conflict_reason: ConflictReason::TargetModifiedSinceStart,
                created_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&conn, &job)
            .unwrap()
            .unwrap();
        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        GeneratedDraftsRepo::apply_in_tx(&tx, &d.draft_id, Uuid::new_v4(), NOW).unwrap();
        tx.commit().unwrap();
        let rec = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(
            rec.metadata["generation_stats"]["letter"]["preserve"],
            serde_json::json!("yes"),
            "applying SOAP must preserve another document's stats"
        );
        assert_eq!(
            rec.metadata["generation_stats"]["soap"]["model"],
            serde_json::json!("mock"),
            "the applied doc's own stats install"
        );
    }

    #[test]
    fn regression_actual_document_array_payload_must_install_metadata() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();
        let job = Uuid::new_v4();
        // Exact production serialization: Vec<(String, Value)> → JSON array.
        let patch: Vec<(String, serde_json::Value)> =
            vec![("icd_codes".into(), serde_json::json!(["synthetic-code"]))];
        let bound = serde_json::json!({ "metadata_patch": serde_json::to_value(&patch).unwrap() })
            .to_string();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: job,
                recording_id: rec_id,
                incarnation: snap.incarnation,
                field: ContentField::SoapNote,
                doc_type: "soap".into(),
                body: "generated".into(),
                bound_metadata_json: bound,
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "mock".into(),
                model_name: "mock".into(),
                conflict_reason: ConflictReason::FrontierDirtyOrUncertain,
                created_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&conn, &job)
            .unwrap()
            .unwrap();
        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        GeneratedDraftsRepo::apply_in_tx(&tx, &d.draft_id, Uuid::new_v4(), NOW).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            RecordingsRepo::get_by_id(&conn, &rec_id).unwrap().metadata["icd_codes"],
            serde_json::json!(["synthetic-code"]),
            "actual producer payload must not be silently ignored by object-only apply reader"
        );
    }

    #[test]
    fn regression_apply_on_trashed_recording_must_refuse() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        let job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &make_new_draft(
                rec_id,
                ContentIdentityRepo::snapshot(&conn, &rec_id)
                    .unwrap()
                    .incarnation,
                job,
            ),
        )
        .unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&conn, &job)
            .unwrap()
            .unwrap();
        trashed(&conn, &rec_id);
        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        assert!(
            GeneratedDraftsRepo::apply_in_tx(&tx, &d.draft_id, Uuid::new_v4(), NOW).is_err(),
            "Trash must refuse apply, not mark applied after a zero-row content update"
        );
        drop(tx);
        let after = GeneratedDraftsRepo::find_by_draft_id(&conn, &d.draft_id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(after.lifecycle_state, DraftLifecycle::Unapplied),
            "draft stays unapplied after refusal"
        );
    }

    #[test]
    fn regression_dismiss_on_trashed_recording_must_refuse() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        let job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &make_new_draft(
                rec_id,
                ContentIdentityRepo::snapshot(&conn, &rec_id)
                    .unwrap()
                    .incarnation,
                job,
            ),
        )
        .unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&conn, &job)
            .unwrap()
            .unwrap();
        trashed(&conn, &rec_id);
        assert!(
            GeneratedDraftsRepo::dismiss_in_tx(&conn, &d.draft_id, NOW).is_err(),
            "Trash must refuse dismiss"
        );
    }

    #[test]
    fn regression_repeat_dismiss_must_be_idempotent() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        let job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &make_new_draft(
                rec_id,
                ContentIdentityRepo::snapshot(&conn, &rec_id)
                    .unwrap()
                    .incarnation,
                job,
            ),
        )
        .unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&conn, &job)
            .unwrap()
            .unwrap();
        GeneratedDraftsRepo::dismiss_in_tx(&conn, &d.draft_id, NOW).unwrap();
        assert!(
            GeneratedDraftsRepo::dismiss_in_tx(&conn, &d.draft_id, NOW).is_ok(),
            "lost-ACK dismiss replay must succeed without a new mutation"
        );
    }

    #[test]
    fn regression_dismiss_racing_apply_must_not_corrupt_lifecycle() {
        // Lifecycle (R4): a concurrent Apply committed at the dismiss UPDATE
        // boundary must NOT be overwritten into a dismissed+applied tuple. The
        // guarded conditional UPDATE affects zero rows once the row is
        // 'applied', and dismiss then refuses instead of corrupting it.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(
            crate::Database::open(&tmp.path().join("synthetic.db"), Some([17; 32])).unwrap(),
        );
        let c = db.conn().unwrap();
        let rec = Recording::new("test.wav", std::path::PathBuf::from("/tmp/test.wav"));
        RecordingsRepo::insert(&c, &rec).unwrap();
        let inc = ContentIdentityRepo::snapshot(&c, &rec.id)
            .unwrap()
            .incarnation;
        let n = NewGeneratedDraft {
            job_id: Uuid::new_v4(),
            recording_id: rec.id,
            incarnation: inc,
            field: ContentField::SoapNote,
            doc_type: "soap".into(),
            body: "synthetic".into(),
            bound_metadata_json: "{}".into(),
            captured_target_generation: 0,
            captured_inputs_json: "{}".into(),
            observed_target_generation: 0,
            provider_name: "mock".into(),
            model_name: "mock".into(),
            conflict_reason: ConflictReason::TargetModifiedSinceStart,
            created_at: chrono::Utc::now(),
        };
        GeneratedDraftsRepo::insert_in_tx(&c, &n).unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&c, &n.job_id)
            .unwrap()
            .unwrap();

        struct Hook {
            db: Arc<crate::Database>,
            draft: Uuid,
            fired: AtomicBool,
            error: std::sync::Mutex<Option<String>>,
        }
        unsafe extern "C" fn trace(
            _mask: u32,
            ctx: *mut std::ffi::c_void,
            stmt: *mut std::ffi::c_void,
            _sql: *mut std::ffi::c_void,
        ) -> i32 {
            let h = unsafe { &*(ctx as *const Hook) };
            let p = unsafe { rusqlite::ffi::sqlite3_sql(stmt as *mut rusqlite::ffi::sqlite3_stmt) };
            if p.is_null() {
                return 0;
            }
            let sql = unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy();
            if sql.contains("SET lifecycle_state = 'dismissed'")
                && !h.fired.swap(true, Ordering::SeqCst)
            {
                let result = (|| -> crate::DbResult<()> {
                    let conn = h.db.conn()?;
                    let tx = crate::unchecked_transaction_immediate(&conn)?;
                    GeneratedDraftsRepo::apply_in_tx(&tx, &h.draft, Uuid::new_v4(), NOW)?;
                    tx.commit()?;
                    Ok(())
                })();
                if let Err(e) = result {
                    *h.error.lock().unwrap() = Some(format!("{e}"));
                }
            }
            0
        }

        let hook = Hook {
            db: db.clone(),
            draft: d.draft_id,
            fired: AtomicBool::new(false),
            error: std::sync::Mutex::new(None),
        };
        unsafe {
            rusqlite::ffi::sqlite3_trace_v2(
                c.handle(),
                // c_uint since libsqlite3-sys 0.40 (was i32 in 0.30).
                rusqlite::ffi::SQLITE_TRACE_STMT,
                Some(trace),
                &hook as *const Hook as *mut std::ffi::c_void,
            );
        }
        let result = GeneratedDraftsRepo::dismiss_in_tx(&c, &d.draft_id, NOW);
        unsafe { rusqlite::ffi::sqlite3_trace_v2(c.handle(), 0, None, std::ptr::null_mut()) };
        assert!(hook.fired.load(Ordering::SeqCst));
        assert!(hook.error.lock().unwrap().is_none());
        let after = GeneratedDraftsRepo::find_by_draft_id(&c, &d.draft_id)
            .unwrap()
            .unwrap();
        assert!(
            !(after.lifecycle_state.as_str() == "dismissed"
                && after.applied_operation_id.is_some()),
            "dismiss cannot overwrite a committed apply into an invalid lifecycle tuple; result={result:?}"
        );
    }

    #[test]
    fn regression_apply_transcript_must_complete_processing_status() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        RecordingsRepo::set_processing_status(
            &conn,
            &rec_id,
            &ProcessingStatus::Processing {
                started_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();
        let job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: job,
                recording_id: rec_id,
                incarnation: snap.incarnation,
                field: ContentField::Transcript,
                doc_type: "transcript".into(),
                body: "new transcript".into(),
                bound_metadata_json: r#"{"transcript_segments":[],"stt_provider":"mock"}"#.into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "mock".into(),
                model_name: "mock".into(),
                conflict_reason: ConflictReason::TargetModifiedSinceStart,
                created_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&conn, &job)
            .unwrap()
            .unwrap();
        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        GeneratedDraftsRepo::apply_in_tx(&tx, &d.draft_id, Uuid::new_v4(), NOW).unwrap();
        tx.commit().unwrap();
        assert!(
            matches!(
                RecordingsRepo::get_by_id(&conn, &rec_id).unwrap().status,
                ProcessingStatus::Completed { .. }
            ),
            "transcript apply must complete the Processing status in the same transaction"
        );
    }

    #[test]
    fn regression_apply_writes_lww_and_provenance_rows() {
        let conn = migrated();
        let rec_id = insert_recording(&conn);
        let snap = ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap();
        let job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: job,
                recording_id: rec_id,
                incarnation: snap.incarnation,
                field: ContentField::SoapNote,
                doc_type: "soap".into(),
                body: "provenance body".into(),
                bound_metadata_json: r#"{"metadata_patch":{},"input_digest":"in-digest","output_digest":"out-digest"}"#.into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "prov".into(),
                model_name: "model".into(),
                conflict_reason: ConflictReason::TargetModifiedSinceStart,
                created_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let d = GeneratedDraftsRepo::find_by_job_id(&conn, &job)
            .unwrap()
            .unwrap();
        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        GeneratedDraftsRepo::apply_in_tx(&tx, &d.draft_id, Uuid::new_v4(), NOW).unwrap();
        tx.commit().unwrap();
        let rev: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'soap_note'",
                [rec_id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev, 1, "apply must write the LWW revision row");
        let prov =
            crate::generation_provenance::GenerationProvenanceRepo::get(&conn, rec_id, "soap")
                .unwrap()
                .expect("provenance row exists");
        assert_eq!(prov.input_digest, "in-digest");
        assert_eq!(prov.output_digest, "out-digest");
    }

    #[test]
    fn regression_p1_1_apply_stamps_metadata_revision_for_synopsis_and_metadata_mutations() {
        let conn = migrated();

        // 1. Synopsis draft: must stamp "metadata" (NOT bogus "synopsis").
        let syn_rec_id = insert_recording(&conn);
        let snap_syn = ContentIdentityRepo::snapshot(&conn, &syn_rec_id).unwrap();
        let syn_job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: syn_job,
                recording_id: syn_rec_id,
                incarnation: snap_syn.incarnation,
                field: ContentField::Synopsis,
                doc_type: "synopsis".into(),
                body: "Updated clinical synopsis".into(),
                bound_metadata_json: r#"{"metadata_patch":{}}"#.into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "prov".into(),
                model_name: "model".into(),
                conflict_reason: ConflictReason::TargetModifiedSinceStart,
                created_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let syn_draft = GeneratedDraftsRepo::find_by_job_id(&conn, &syn_job)
            .unwrap()
            .unwrap();
        let t3 = "2026-11-12T12:00:00Z";
        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        GeneratedDraftsRepo::apply_in_tx(&tx, &syn_draft.draft_id, Uuid::new_v4(), t3).unwrap();
        tx.commit().unwrap();

        let bogus_syn_rev: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'synopsis'",
                [syn_rec_id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            bogus_syn_rev, 0,
            "synopsis apply must never stamp non-syncable 'synopsis' field"
        );
        let syn_meta_ts: String = conn
            .query_row(
                "SELECT updated_at FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'metadata'",
                [syn_rec_id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(syn_meta_ts, t3);

        // 2. SOAP draft mutating metadata (`icd_codes` + `metadata_remove`):
        // must stamp BOTH "soap_note" AND "metadata".
        let soap_rec_id = insert_recording(&conn);
        let snap_soap = ContentIdentityRepo::snapshot(&conn, &soap_rec_id).unwrap();
        let soap_job = Uuid::new_v4();
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: soap_job,
                recording_id: soap_rec_id,
                incarnation: snap_soap.incarnation,
                field: ContentField::SoapNote,
                doc_type: "soap".into(),
                body: "SOAP body".into(),
                bound_metadata_json:
                    r#"{"metadata_patch":{"icd_codes":[{"code":"401","description":"HTN"}]}}"#
                        .into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "prov".into(),
                model_name: "model".into(),
                conflict_reason: ConflictReason::TargetModifiedSinceStart,
                created_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let soap_draft = GeneratedDraftsRepo::find_by_job_id(&conn, &soap_job)
            .unwrap()
            .unwrap();
        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        GeneratedDraftsRepo::apply_in_tx(&tx, &soap_draft.draft_id, Uuid::new_v4(), t3).unwrap();
        tx.commit().unwrap();

        let soap_meta_ts: String = conn
            .query_row(
                "SELECT updated_at FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'metadata'",
                [soap_rec_id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            soap_meta_ts, t3,
            "SOAP apply with metadata_patch must stamp 'metadata' revision"
        );
    }
}
