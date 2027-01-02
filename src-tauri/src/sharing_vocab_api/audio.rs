//! Audio file GET/PUT handlers for the `/v1/content/audio/{recording_id}`
//! routes.
//!
//! These move encrypted audio bytes between paired clients and the office
//! server. GET decrypts (or reads legacy plaintext) on the way out; PUT
//! encrypts in memory and writes atomically on the way in. No PHI (audio
//! bytes) is ever logged — only ID lengths and byte counts.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Path;
use axum::extract::State as AxumState;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use medical_db::audio_artifacts::{
    AudioArtifactsRepo, AudioObligation, AudioPlacement, EvidenceCategory, VerifiedAeadEvidence,
};
use medical_db::ownership::{ArtifactAccess, try_acquire_artifact_guard};
use medical_db::recordings::RecordingsRepo;
use medical_security::file_crypto;
use tracing::{info, warn};
use uuid::Uuid;

// Re-export tauri::Emitter so the inline `state.app_handle.emit(...)` call
// below compiles without importing the trait into the module namespace
// (mirrors the pattern in `content_sync.rs`).
use tauri::Emitter as _;

use super::ApiState;

/// Typed error for the audio GET path — each variant maps to a specific
/// HTTP status instead of substring-matching an error message (the old
/// approach misrouted invalid ids and unknown recordings to 500, and any
/// wording change silently broke the routing).
enum AudioGetError {
    /// Malformed recording id — client error.
    InvalidId,
    /// No such recording row (or it's soft-deleted) — client error.
    RecordingNotFound,
    /// Row exists but has no audio file yet — the normal "client hasn't
    /// pushed audio" case, maps to 404.
    FileNotFound,
    /// Path escaped the recordings dir — tampered DB value, client error.
    PathNotAllowed,
    /// Artifact mutation guard is currently held (e.g. purge/encryption in
    /// progress) — transient 503 so syncing clients retry.
    Busy,
    /// Decrypt/read/canonicalize/internal failures — server error. The
    /// inner error exists for construction ergonomics; it's logged at the
    /// map site (status + context) rather than carried to the client.
    Internal(#[allow(dead_code)] medical_core::error::AppError),
}

impl AudioGetError {
    fn status(&self) -> StatusCode {
        match self {
            AudioGetError::InvalidId => StatusCode::BAD_REQUEST,
            AudioGetError::RecordingNotFound | AudioGetError::FileNotFound => StatusCode::NOT_FOUND,
            AudioGetError::PathNotAllowed => StatusCode::FORBIDDEN,
            AudioGetError::Busy => StatusCode::SERVICE_UNAVAILABLE,
            AudioGetError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<medical_db::DbError> for AudioGetError {
    fn from(e: medical_db::DbError) -> Self {
        match e {
            medical_db::DbError::NotFound(_) => AudioGetError::RecordingNotFound,
            other => AudioGetError::Internal(medical_core::error::AppError::from(other)),
        }
    }
}

impl From<medical_core::error::AppError> for AudioGetError {
    fn from(e: medical_core::error::AppError) -> Self {
        // A missing row surfaces as AppError::Database (DbError::NotFound
        // maps there) — everything else is an internal failure.
        match e {
            medical_core::error::AppError::Database { .. } => AudioGetError::RecordingNotFound,
            other => AudioGetError::Internal(other),
        }
    }
}

/// GET /v1/content/audio/{recording_id} — download decrypted audio bytes.
///
/// Loads the recording row, resolves its `audio_path`, and decrypts the
/// file (falling back to plaintext read for legacy unencrypted files). The
/// raw bytes are returned as the response body. Only the ID length and byte
/// count are logged — never the content.
pub(super) async fn content_audio_get_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Path(recording_id): Path<String>,
) -> Result<Response, StatusCode> {
    let id_len = recording_id.len();
    let db = Arc::clone(&state.db);
    let data_dir = state.data_dir.clone();

    let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, AudioGetError> {
        let uuid = Uuid::parse_str(&recording_id).map_err(|_| AudioGetError::InvalidId)?;
        // #6-LOW-11: hold shared Capture guard across the active check and
        // audio byte read so we never race with `shred_and_unlink` during a
        // concurrent purge.
        let _capture_guard = try_acquire_artifact_guard(&data_dir, ArtifactAccess::Capture)
            .map_err(|e| match e {
                medical_db::ownership::ArtifactGuardError::Busy => AudioGetError::Busy,
                other => {
                    AudioGetError::Internal(medical_core::error::AppError::Other(other.to_string()))
                }
            })?;
        // Read all DB state (active row, recordings dir, finalized ciphertext
        // digest) on a single pooled connection and drop `conn` BEFORE any
        // disk I/O, SHA-256 hashing, or AES-GCM decryption. Reusing `&conn`
        // prevents re-entrant pool exhaustion under concurrent downloads.
        let (path, recordings_dir, artifact_state) = {
            let conn = db.conn().map_err(|e| AudioGetError::Internal(e.into()))?;
            // Reject trashed recordings: only active rows may serve audio bytes.
            let rec =
                RecordingsRepo::get_by_id_active(&conn, &uuid).map_err(AudioGetError::from)?;
            let recordings_dir =
                crate::commands::resolve_recordings_dir_with_conn(&conn, &data_dir)
                    .map_err(AudioGetError::Internal)?;
            // Verify persisted ciphertext evidence when the artifact is FINALIZED
            // and refuse silent plaintext downgrade (#23).
            let artifact_state =
                medical_db::audio_artifacts::AudioArtifactsRepo::state(&conn, &uuid)
                    .map_err(|e| AudioGetError::Internal(e.into()))?;
            (rec.audio_path, recordings_dir, artifact_state)
        };
        if path.as_os_str().is_empty() || !path.exists() {
            return Err(AudioGetError::FileNotFound);
        }
        // Containment check: verify the audio path is within the
        // recordings directory. This prevents a malicious DB value
        // from causing the server to decrypt/read arbitrary files.
        let canonical_path = path
            .canonicalize()
            .map_err(|e| AudioGetError::Internal(medical_core::error::AppError::Io(e)))?;
        let canonical_dir = recordings_dir
            .canonicalize()
            .map_err(|e| AudioGetError::Internal(medical_core::error::AppError::Io(e)))?;
        if !canonical_path.starts_with(&canonical_dir) {
            tracing::warn!(
                id_len,
                "content_audio: path outside recordings dir — rejected"
            );
            return Err(AudioGetError::PathNotAllowed);
        }
        let raw_bytes = medical_security::secure_fs::read_file_nofollow(&path)
            .map_err(|e| AudioGetError::Internal(medical_core::error::AppError::Io(e)))?;
        let is_finalized = artifact_state
            .as_ref()
            .is_some_and(|s| s.lifecycle == medical_db::audio_artifacts::AudioLifecycle::Finalized);
        if is_finalized
            && let Some(expected_sha) = artifact_state
                .as_ref()
                .and_then(|s| s.ciphertext_sha256.as_deref())
        {
            use sha2::Digest;
            let actual_sha = hex::encode(sha2::Sha256::digest(&raw_bytes));
            if !actual_sha.eq_ignore_ascii_case(expected_sha) {
                tracing::warn!(
                    id_len,
                    "content_audio: finalized ciphertext digest mismatch — rejected"
                );
                return Err(AudioGetError::Internal(
                    medical_core::error::AppError::security(
                        "audio integrity check failed: finalized ciphertext digest mismatch",
                    ),
                ));
            }
        }
        match file_crypto::decrypt_bytes(&raw_bytes) {
            Ok(plaintext) => Ok(plaintext),
            Err(file_crypto::FileCryptoError::NotEncrypted) if !is_finalized => {
                // Explicitly legacy or pending-encryption file — serve plaintext bytes.
                Ok(raw_bytes)
            }
            Err(file_crypto::FileCryptoError::NotEncrypted) => {
                tracing::warn!(
                    id_len,
                    "content_audio: refusing plaintext fallback for finalized artifact"
                );
                Err(AudioGetError::Internal(
                    medical_core::error::AppError::security(
                        "refusing plaintext fallback for finalized audio artifact",
                    ),
                ))
            }
            Err(e) => Err(AudioGetError::Internal(
                medical_core::error::AppError::security(format!("audio decrypt failed: {e}")),
            )),
        }
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|e| {
        warn!(id_len, status = ?e.status(), "content_audio: get failed");
        e.status()
    })?;

    let byte_count = bytes.len();
    info!(id_len, byte_count, "content_audio: get");
    Ok(bytes.into_response())
}

/// PUT /v1/content/audio/{recording_id} — upload audio bytes (first-write-wins).
///
/// Receives the raw audio bytes in the request body, writes them to a temp
/// file under the recordings dir, encrypts in place (atomic rename), then
/// updates the recording's `audio_path`. If a file already exists for this
/// recording, returns 409 Conflict (first-write-wins). Returns 201 Created
/// on success. Only the ID length and byte count are logged.
pub(super) async fn content_audio_put_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Path(recording_id): Path<String>,
    body: Bytes,
) -> Result<StatusCode, StatusCode> {
    let id_len = recording_id.len();
    let byte_count = body.len();

    // Reject empty uploads outright: a 0-byte audio file would permanently
    // occupy the first-write-wins slot with undecryptable nothing.
    if byte_count == 0 {
        warn!(id_len, "content_audio: put rejected, empty body (400)");
        return Err(StatusCode::BAD_REQUEST);
    }

    let db = Arc::clone(&state.db);
    let uuid = Uuid::parse_str(&recording_id).map_err(|_| StatusCode::BAD_REQUEST)?;

    // Encrypt in memory first, then write ciphertext directly to a unique temp
    // file, fsync it, and atomically rename. This avoids ever writing plaintext
    // PHI to disk — critical for HIPAA at-rest guarantees (H9 fix).
    //
    // Visibility check, durable `ServerPut` reservation, directory resolution,
    // 0-byte placeholder reclamation, exclusive `create_new` claim, synced
    // atomic rename, DB binding publication, and AEAD finalization ALL execute
    // inside a SINGLE `spawn_blocking` closure while holding the exclusive
    // `ArtifactAccess::Mutation` guard. Running visibility + `reserve` inside
    // the same blocking closure guarantees that a mid-request client disconnect
    // cannot cancel the handler between `reserve` and cleanup and leak a
    // `ServerPut` reservation.
    let db2 = Arc::clone(&db);
    let body_vec = body.to_vec();
    let guard_dir = state.data_dir.clone();
    let rec_id_for_blocking = recording_id.clone();
    let put_outcome = tokio::task::spawn_blocking(
        move || -> Result<(), (StatusCode, Option<medical_core::error::AppError>)> {
            let mut claimed_target: Option<std::path::PathBuf> = None;
            let mut reservation_generation: Option<String> = None;
            let mut published = false;
            let result = (|| -> Result<(), (StatusCode, Option<medical_core::error::AppError>)> {
                let _guard = try_acquire_artifact_guard(&guard_dir, ArtifactAccess::Mutation)
                    .map_err(|e| match e {
                        medical_db::ownership::ArtifactGuardError::Busy => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Some(medical_core::error::AppError::Other(
                                "artifact mutation guard busy".into(),
                            )),
                        ),
                        other => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Some(medical_core::error::AppError::Other(format!(
                                "artifact mutation guard unavailable: {other}"
                            ))),
                        ),
                    })?;

                // Stage02 B1a (ServerPut): durability starts BEFORE any file is
                // visible. Check row visibility, create the durable reservation,
                // and resolve the recordings dir on ONE connection, then drop
                // `conn` before disk/crypto work.
                let recordings_dir = {
                    let conn = db2.conn().map_err(|e| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Some(medical_core::error::AppError::from(e)),
                        )
                    })?;
                    let visible: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
                            [&uuid.to_string()],
                            |row| row.get(0),
                        )
                        .map_err(|e| {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Some(medical_core::error::AppError::from(
                                    medical_db::DbError::from(e),
                                )),
                            )
                        })?;
                    if visible == 0 {
                        return Err((StatusCode::NOT_FOUND, None));
                    }
                    let reservation = AudioArtifactsRepo::reserve(
                        &conn,
                        &uuid,
                        AudioObligation::Required,
                        AudioPlacement::RequiredHere,
                        EvidenceCategory::ServerPut,
                        None,
                    )
                    .map_err(|e| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Some(medical_core::error::AppError::from(e)),
                        )
                    })?;
                    reservation_generation = Some(reservation.generation);
                    crate::commands::resolve_recordings_dir_with_conn(&conn, &guard_dir)
                        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Some(e)))?
                };
                let target_path = recordings_dir.join(format!("{rec_id_for_blocking}.enc"));

                // First-write-wins: claim the target with an EXCLUSIVE create
                // under the mutation guard before any heavy work. A zero-length
                // target is a crashed predecessor's placeholder — reclaim it
                // safely while holding the exclusive mutation guard.
                if let Ok(meta) = std::fs::metadata(&target_path)
                    && meta.len() == 0
                {
                    let _ = std::fs::remove_file(&target_path);
                }
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target_path)
                {
                    Ok(_) => {
                        claimed_target = Some(target_path.clone());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Err((StatusCode::CONFLICT, None));
                    }
                    Err(e) => {
                        return Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Some(medical_core::error::AppError::Io(e)),
                        ));
                    }
                }

                // Encrypt the plaintext bytes in memory (no disk I/O).
                let ciphertext = file_crypto::encrypt_bytes_in_memory(&body_vec).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Some(medical_core::error::AppError::security(format!(
                            "audio encrypt failed: {e}"
                        ))),
                    )
                })?;

                // Write ciphertext to a unique temp file, flush/sync to stable
                // storage (`sync_file` handles F_FULLFSYNC -> fsync fallback on
                // macOS SMB/external volumes), then atomically rename over the
                // placeholder. A mid-write/sync/rename failure removes the tmp.
                let tmp_path =
                    target_path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
                let write_and_sync = (|| -> std::io::Result<()> {
                    use std::io::Write as _;
                    let mut tmp_file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&tmp_path)?;
                    tmp_file.write_all(&ciphertext)?;
                    medical_security::secure_fs::sync_file(&tmp_file)?;
                    Ok(())
                })();
                if let Err(e) = write_and_sync {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Some(medical_core::error::AppError::Io(e)),
                    ));
                }
                if let Err(e) = std::fs::rename(&tmp_path, &target_path) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Some(medical_core::error::AppError::Io(e)),
                    ));
                }

                // Stage02 B1a: bind location AND evidence atomically. The
                // guarded publication replaces the bare
                // `RecordingsRepo::update_audio_location` write: audio_path +
                // file_size + pending evidence state land in ONE transaction
                // (consuming our reservation), still without bumping
                // `updated_at` — a whole-row update would inflate the
                // per-field LWW wire stamps and silently overwrite concurrent
                // field edits on other machines.
                let conn = db2.conn().map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Some(medical_core::error::AppError::from(e)),
                    )
                })?;
                let res_gen = reservation_generation
                    .as_deref()
                    .expect("reservation created before publish");
                let generation = AudioArtifactsRepo::publish_binding(
                    &conn,
                    &uuid,
                    &target_path,
                    Some(body_vec.len() as u64),
                    res_gen,
                    EvidenceCategory::ServerPut,
                    None,
                )
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Some(medical_core::error::AppError::from(e)),
                    )
                })?;
                // Binding committed: from this point on `target_path` is
                // DB-owned and must NEVER be unlinked on a post-publication
                // verification/finalization failure (the binding stays honestly
                // PENDING rather than dangling).
                published = true;

                // Finalization requires FULL AEAD verification — decrypting
                // the written ciphertext authenticates every byte (never an
                // FE1 magic prefix). A failure leaves the binding honestly
                // PENDING and surfaces the error.
                let written = std::fs::read(&target_path).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Some(medical_core::error::AppError::Io(e)),
                    )
                })?;
                match file_crypto::decrypt_bytes(&written) {
                    Ok(plaintext) => {
                        let _scrub = zeroize::Zeroizing::new(plaintext);
                        let evidence =
                            VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&written);
                        AudioArtifactsRepo::finalize(
                            &conn,
                            &uuid,
                            &generation,
                            &evidence,
                            EvidenceCategory::ServerPut,
                        )
                        .map_err(|e| {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Some(medical_core::error::AppError::from(e)),
                            )
                        })?;
                        // Drain same-recording pending reservations: this
                        // recording's local audio obligation is now FINALIZED
                        // with verified evidence, so any pre-existing marker
                        // (e.g. the mobile-create `mobile_receive`
                        // reservation tracking "audio not yet uploaded") is
                        // fulfilled. Only THIS recording's markers are
                        // touched, and only after finalization succeeded.
                        for pending in
                            AudioArtifactsRepo::pending_reservations(&conn).unwrap_or_default()
                        {
                            if pending.recording_id == uuid {
                                let _ = AudioArtifactsRepo::cancel_reservation(
                                    &conn,
                                    &pending.generation,
                                );
                            }
                        }
                    }
                    Err(e) => {
                        return Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Some(medical_core::error::AppError::security(format!(
                                "uploaded audio failed full AEAD verification: {e}"
                            ))),
                        ));
                    }
                }
                Ok(())
            })();

            // Pre-publish failure cleanup: only unlink a target WE claimed and
            // only cancel our reservation when `publish_binding` did NOT commit.
            if result.is_err() && !published {
                if let Some(path) = claimed_target {
                    let _ = std::fs::remove_file(&path);
                }
                if let Some(ref res_gen) = reservation_generation
                    && let Ok(conn) = db2.conn()
                {
                    let _ = AudioArtifactsRepo::cancel_reservation(&conn, res_gen);
                }
            }
            result
        },
    )
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    if let Err((status, err)) = put_outcome {
        if status == StatusCode::CONFLICT {
            info!(id_len, "content_audio: put rejected, file exists (409)");
        } else if let Some(e) = err {
            warn!(
                id_len,
                error_kind = crate::phi_safe_log::app_error_kind(&e),
                sqlite_extended_code = crate::phi_safe_log::app_error_sqlite_code(&e).unwrap_or(0),
                "content_audio: put failed"
            );
        }
        return Err(status);
    }

    // Notify other clients (SSE) and THIS server's own webview that the
    // recording's audio landed. Recordings sync in two phases (metadata,
    // then audio); without this emit the server UI's audio state stays
    // stale after phase 2 until the next background refresh. Mirrors the
    // metadata push handler's notify pattern.
    let _ = state.content_changed_tx.send(recording_id.clone());
    let _ = state.app_handle.emit(
        "recording-updated",
        serde_json::json!({ "id": recording_id }),
    );

    info!(id_len, byte_count, "content_audio: put (201)");
    Ok(StatusCode::CREATED)
}
