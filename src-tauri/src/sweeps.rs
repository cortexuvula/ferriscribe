//! Boot-time and periodic maintenance sweeps, extracted from
//! `AppState::initialize` so they are unit-testable against an in-memory
//! database.
//!
//! All sweeps are best-effort — a failure logs a warning and never blocks
//! boot — and PHI-safe: tracing carries counts and IDs only, never
//! transcript/SOAP content or file contents.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use medical_db::ContentSyncRepo;
use medical_db::Database;
use medical_db::audio_artifacts::{AudioArtifactsRepo, AudioLifecycle, VerifiedAeadEvidence};
use medical_db::cleanup_intent::CleanupTarget;
use medical_db::ownership::{
    ArtifactAccess, ArtifactGuardError, ArtifactLease, try_acquire_artifact_guard,
};
use medical_db::recordings::RecordingsRepo;
use tracing::info;
use uuid::Uuid;

use crate::phi_safe_log::{
    artifact_guard_error_kind, artifact_guard_io_kind, db_error_kind, db_error_sqlite_code,
    file_crypto_error_kind, file_crypto_io_kind, io_error_kind, join_error_kind,
    rusqlite_error_code, rusqlite_error_kind, tauri_error_kind,
};

/// Acquire the EXCLUSIVE artifact guard on the canonical data directory for
/// one artifact-mutating step (unlink/shred/replace/publish). Returns
/// `None` on Busy/unavailable — callers must DEFER (keep pending intent /
/// skip the file for the next tick), never block waiting and never hold an
/// open DB write transaction while acquiring (Stage02 B1a lock order:
/// guard first, then the short DB transaction).
fn artifact_mutation_guard(data_dir: &Path) -> Option<ArtifactLease> {
    try_mutation_guard(data_dir).ok()
}

fn try_mutation_guard(data_dir: &Path) -> Result<ArtifactLease, ArtifactGuardError> {
    try_acquire_artifact_guard(data_dir, ArtifactAccess::Mutation).inspect_err(|e| {
        tracing::info!(
            error_kind = artifact_guard_error_kind(e),
            io_kind = artifact_guard_io_kind(e),
            "sweep: artifact guard busy/unavailable — deferring this artifact step"
        );
    })
}

/// Retention window for `user_dictionary` soft-delete tombstones (365 days).
/// Shared across client boot/daily sweeps, post-merge client pruning, and
/// server `/sync` / `/sync-full` handlers so every machine converges on the
/// same expiration horizon.
pub const USER_DICT_TOMBSTONE_RETENTION_DAYS: i64 = 365;

/// ISO 8601 UTC cutoff timestamp for pruning expired `user_dictionary`
/// tombstones (`now - 365 days`).
pub fn user_dict_tombstone_cutoff_iso() -> String {
    (chrono::Utc::now() - chrono::Duration::days(USER_DICT_TOMBSTONE_RETENTION_DAYS))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// Sweep: permanently delete `user_dictionary` tombstones older than
/// [`USER_DICT_TOMBSTONE_RETENTION_DAYS`] (365 days).
///
/// Runs at boot and during the daily retention sweep on EVERY machine
/// (standalone and paired clients alike) so local tombstones do not grow
/// unboundedly and old clients do not re-upload >365d tombstones to the
/// office server. Best-effort and PHI-safe (logs counts and error kinds only).
pub fn user_dict_tombstone_sweep(db: &Database) -> usize {
    let conn = match db.conn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                "user_dict tombstone sweep: cannot open DB"
            );
            return 0;
        }
    };
    let cutoff = user_dict_tombstone_cutoff_iso();
    match medical_db::user_dictionary::UserDictionaryRepo::prune_tombstones(&conn, &cutoff) {
        Ok(0) => 0,
        Ok(removed) => {
            info!(
                count = removed,
                "Pruned expired user_dictionary tombstone(s)"
            );
            removed
        }
        Err(e) => {
            tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                "user_dict tombstone sweep failed"
            );
            0
        }
    }
}

/// Flip any recordings still marked Processing from the previous session
/// (crash, hard-quit, SIGKILL mid-pipeline) to Failed so the UI doesn't
/// show them spinning forever.
pub fn fail_stuck_processing_sweep(db: &Database) {
    if let Ok(conn) = db.conn() {
        match RecordingsRepo::fail_stuck_processing(
            &conn,
            "Processing interrupted — app was closed before the pipeline finished.",
        ) {
            Ok(0) => {}
            Ok(n) => info!("Marked {n} stuck Processing recording(s) as Failed on boot"),
            Err(e) => tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                "fail_stuck_processing on boot failed"
            ),
        }
    }
}

/// Sweep: encrypt any recordings left pending by a crash. A row is flagged
/// `encryption_pending=1` by `stop_recording` right before it spawns the
/// background encrypt task; the task clears the flag when done. If the app
/// died in between, the WAV is still plaintext at rest — finish the
/// encryption here so no PHI audio is left unencrypted.
/// Returns the number deferred specifically by a contended artifact lease.
pub fn encryption_pending_sweep(db: &Database, data_dir: &Path) -> usize {
    let mut busy = 0;
    if let Ok(conn) = db.conn() {
        let pending = match RecordingsRepo::list_encryption_pending(&conn) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    "encryption sweep: list_encryption_pending failed"
                );
                Vec::new()
            }
        };
        if pending.is_empty() {
            return 0;
        }
        info!(count = pending.len(), "Encrypting pending recordings");
        for (id, path) in &pending {
            // Stage02 B1a: each artifact mutation (in-place encrypt or the
            // finalize publication) runs under the exclusive artifact
            // guard; Busy defers this file to the next sweep.
            let _guard = match try_mutation_guard(data_dir) {
                Ok(guard) => guard,
                Err(ArtifactGuardError::Busy) => {
                    busy += 1;
                    continue;
                }
                Err(_) => continue, // Already classified by try_mutation_guard.
            };
            // Guard against the crash-after-encrypt-but-before-clear-flag
            // window: if the file is already encrypted on disk, do NOT
            // re-encrypt (ciphertext-in corrupts) — but Stage02 B1a also
            // removed the magic-only shortcut: the flag clears ONLY after
            // the existing ciphertext passes FULL AEAD verification.
            if medical_security::file_crypto::is_encrypted(Path::new(path)) {
                if verify_and_ensure_evidence(&conn, id, Path::new(path)) {
                    let _ = RecordingsRepo::set_encryption_done(&conn, id);
                    tracing::debug!(
                        recording_id = %id,
                        "Pending recording verified by full AEAD; cleared flag"
                    );
                } else {
                    tracing::warn!(
                        recording_id = %id,
                        "Pending recording carries magic-only/unverifiable ciphertext; keeping the flag"
                    );
                }
                continue;
            }
            match medical_security::file_crypto::encrypt_file_in_place(Path::new(path)) {
                Ok(()) => {
                    if verify_and_ensure_evidence(&conn, id, Path::new(path)) {
                        let _ = RecordingsRepo::set_encryption_done(&conn, id);
                        tracing::debug!(recording_id = %id, "Encrypted pending recording");
                    } else {
                        // Encryption succeeded but verification failed —
                        // deeply abnormal; keep the flag for re-examination.
                        tracing::warn!(
                            recording_id = %id,
                            "Fresh ciphertext failed full AEAD verification; keeping the flag"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        error_kind = file_crypto_error_kind(&e),
                        io_kind = file_crypto_io_kind(&e),
                        recording_id = %id,
                        "Failed to encrypt pending recording"
                    );
                }
            }
        }
    }
    busy
}

/// Stage02 B1a: FULL AEAD verification of one artifact's bytes, plus (when
/// a Stage02 evidence row exists in the PENDING lifecycle) finalization of
/// the verified evidence against that row's current generation. Rows with
/// NO evidence row (legacy, obligation UNKNOWN) stay UNKNOWN — the sweep
/// never guesses filesystem state into the evidence store — but the
/// caller may still clear the legacy `encryption_pending` flag because the
/// bytes were genuinely authenticated here.
///
/// Returns true only when the on-disk ciphertext passed complete AES-GCM
/// authentication AND (when a Stage02 `PENDING` evidence row exists)
/// `AudioArtifactsRepo::finalize` succeeded (#9.3). An FE1 magic prefix alone
/// can never satisfy this, and a transient DB error during state lookup or
/// finalize returns `false` so `encryption_pending = 1` stays set for retry.
fn verify_and_ensure_evidence(conn: &medical_db::Connection, id: &Uuid, path: &Path) -> bool {
    let ciphertext = match medical_security::secure_fs::read_file_nofollow(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(
                io_kind = io_error_kind(&e),
                recording_id = %id,
                "encryption sweep: cannot read artifact for verification"
            );
            return false;
        }
    };
    let _plaintext = match medical_security::file_crypto::decrypt_bytes(&ciphertext) {
        Ok(bytes) => zeroize::Zeroizing::new(bytes),
        Err(e) => {
            tracing::warn!(
                error_kind = file_crypto_error_kind(&e),
                recording_id = %id,
                "encryption sweep: full AEAD verification failed"
            );
            return false;
        }
    };
    // Evidence row present and pending (stop-path crash between encrypt
    // and finalize): close the window now with the verified bytes. Fail
    // closed (return `false`) on state-lookup or finalize errors so the
    // caller never clears `encryption_pending = 0` while stranding
    // `audio_artifact_state` in `PENDING`.
    match AudioArtifactsRepo::state(conn, id) {
        Ok(Some(state)) if state.lifecycle == AudioLifecycle::Pending => {
            let evidence = VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&ciphertext);
            if let Err(e) = AudioArtifactsRepo::finalize(
                conn,
                id,
                &state.generation,
                &evidence,
                state.evidence_category,
            ) {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    recording_id = %id,
                    "encryption sweep: evidence finalize refused; keeping encryption_pending"
                );
                return false;
            }
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                recording_id = %id,
                "encryption sweep: evidence state lookup failed; keeping encryption_pending"
            );
            return false;
        }
    }
    true
}

/// Sweep: delete stale utterance WAVs from the Translate tab's temp dir.
///
/// Translation utterances are throwaway by design — `capture_stop` deletes
/// the WAV the moment its samples are read — but a crash or hard-quit
/// mid-utterance leaves one behind forever. Unlike the recordings-dir
/// orphans (which get encrypted for possible recovery), these have no DB
/// row, no transcript, and no recovery value, so they are shredded and
/// unlinked (plaintext PHI — never a plain remove_file).
///
/// Standalone calls use a 10-minute age guard; boot and periodic sweeps that
/// supply `active_translation_wav` (protected by the process's exclusive
/// `AppOwner` lease) can pass `min_age = None` so crash leftovers from <10 min
/// ago are shredded immediately while any currently active capture is skipped.
/// PHI-safe: logs carry counts only.
#[allow(dead_code)]
pub fn translation_wav_sweep(translation_dir: &Path) {
    translation_wav_sweep_with_policy(translation_dir, Some(Duration::from_secs(600)), None);
}

/// Core implementation of [`translation_wav_sweep`] with configurable minimum
/// age guard and optional live-capture exclusion slot.
pub fn translation_wav_sweep_with_policy(
    translation_dir: &Path,
    min_age: Option<Duration>,
    active_translation_wav: Option<&std::sync::Mutex<Option<PathBuf>>>,
) {
    // Reject a symlinked translation directory before scanning (#4).
    match std::fs::symlink_metadata(translation_dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            tracing::warn!("translation wav sweep: refusing symlinked or non-directory root");
            return;
        }
        Ok(_) => {}
        Err(_) => return, // dir doesn't exist yet — nothing ever captured
    }
    let dir = match std::fs::read_dir(translation_dir) {
        Ok(d) => d,
        Err(_) => return,
    };

    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in dir.flatten() {
        let path = entry.path();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let name = match name {
            Some(n) => n,
            None => continue,
        };
        // Only our own utterance captures — never touch anything else a
        // user may have put in this directory.
        if !name.starts_with("utterance-")
            || path.extension().and_then(|e| e.to_str()) != Some("wav")
        {
            continue;
        }
        // Never shred the WAV belonging to an active in-process capture.
        if let Some(slot) = active_translation_wav {
            let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .as_ref()
                .and_then(|p| p.file_name())
                .is_some_and(|active_name| active_name.to_string_lossy() == name)
            {
                continue;
            }
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            tracing::warn!("translation wav sweep: skipping symlink or non-regular entry");
            continue;
        }
        if let Some(guard_age) = min_age {
            let mtime = meta.modified().ok();
            if let Some(t) = mtime
                && now.duration_since(t).unwrap_or(Duration::ZERO) < guard_age
            {
                continue;
            }
        }
        // Plaintext PHI — shred before unlink (a plain remove_file leaves
        // the audio recoverable on disk); a file raced away between the
        // directory read and here still counts as gone.
        match medical_security::file_crypto::shred_and_unlink(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => removed += 1,
            Err(e) => tracing::warn!(
                io_kind = io_error_kind(&e),
                "translation wav sweep: delete failed"
            ),
        }
    }
    if removed > 0 {
        info!(count = removed, "Deleted stale translation utterance WAVs");
    }
}

/// Record a known path (both its basename and its canonicalized path/basename
/// when resolvable) into the orphan-sweep exclusion sets.
fn insert_known_audio_path(
    path: &Path,
    known_names: &mut std::collections::HashSet<String>,
    known_canonical: &mut std::collections::HashSet<PathBuf>,
) {
    if let Some(name) = path.file_name() {
        known_names.insert(name.to_string_lossy().into_owned());
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        if let Some(name) = canon.file_name() {
            known_names.insert(name.to_string_lossy().into_owned());
        }
        known_canonical.insert(canon);
    }
}

/// Sweep: encrypt any WAV in the recordings dir with NO database row and NO
/// active cleanup intent.
///
/// The capture path creates the WAV the moment recording starts, but the
/// DB row (and its `encryption_pending` flag) only exists after
/// `stop_recording` — a crash or hard-quit mid-recording leaves a
/// plaintext PHI file that `encryption_pending_sweep` can never see (it
/// enumerates flagged ROWS). This sweep closes that window: every `.wav`
/// in the recordings dir whose filename doesn't match any row's stored
/// audio path or any queued cleanup intent gets encrypted in place.
///
/// Excludes `pending_file_removals` (#6-HIGH-2): if `pending_file_removals_sweep`
/// deferred a purged legacy plaintext WAV (busy guard, transient IO, or unbound
/// intent), encrypting it in place would replace its inode and bytes with FE1
/// ciphertext and permanently block its cleanup intent. Fails closed if the
/// pending-removals queue cannot be read.
///
/// Age guard: files modified in the last 10 minutes are skipped — they
/// may belong to a recording in progress (its row doesn't exist yet
/// either). They'll be picked up on the NEXT boot.
///
/// No row is ever created for these orphans: the recording was never
/// finalized, so there is no duration/transcript to show — encrypting
/// at rest (instead of deleting) preserves the audio for manual
/// recovery. PHI-safe: logs carry counts only.
pub fn orphaned_wav_sweep(db: &Database, recordings_dir: &Path, data_dir: &Path) {
    let dir = match std::fs::read_dir(recordings_dir) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(
                io_kind = io_error_kind(&e),
                "orphan wav sweep: cannot read recordings dir"
            );
            return;
        }
    };

    // Collect every audio path owned by a DB row OR by an active cleanup
    // intent (#6-HIGH-2). Compare both basenames and canonicalized paths so
    // lexical aliases (e.g. `/tmp` vs `/private/tmp`) never miss.
    let (known_names, known_canonical) = {
        let conn = match db.conn() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    "orphan wav sweep: cannot open DB"
                );
                return;
            }
        };
        let mut names = std::collections::HashSet::new();
        let mut canonicals = std::collections::HashSet::new();

        let query_res = conn
            .prepare("SELECT audio_path FROM recordings")
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                for row in rows {
                    let path = row?;
                    insert_known_audio_path(Path::new(&path), &mut names, &mut canonicals);
                }
                Ok(())
            });
        if let Err(e) = query_res {
            tracing::warn!(
                error_kind = rusqlite_error_kind(&e),
                sqlite_extended_code = rusqlite_error_code(&e),
                "orphan wav sweep: audio_path query failed"
            );
            return;
        }

        // #6-HIGH-2: include all queued `pending_file_removals` paths (and
        // canonicalized equivalents) so an in-flight/deferred cleanup intent
        // is never mutated into FE1 ciphertext by the orphan sweep. Fail closed
        // if the queue cannot be read.
        let pending = match ContentSyncRepo::get_pending_file_removals(&conn) {
            Ok(q) => q,
            Err(e) => {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    "orphan wav sweep: pending_file_removals read failed; skipping sweep"
                );
                return;
            }
        };
        for intent in &pending {
            insert_known_audio_path(Path::new(&intent.path), &mut names, &mut canonicals);
            match &intent.target {
                CleanupTarget::File(proof) => {
                    let target_path = Path::new(&proof.canonical_parent).join(&proof.entry_name);
                    insert_known_audio_path(&target_path, &mut names, &mut canonicals);
                }
                CleanupTarget::Missing {
                    canonical_parent,
                    entry_name,
                } => {
                    if !canonical_parent.is_empty() && !entry_name.is_empty() {
                        let target_path = Path::new(canonical_parent).join(entry_name);
                        insert_known_audio_path(&target_path, &mut names, &mut canonicals);
                    }
                }
                CleanupTarget::Unbound => {}
            }
        }
        (names, canonicals)
    };

    let now = std::time::SystemTime::now();
    let mut encrypted = 0usize;
    for entry in dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("wav") {
            continue;
        }
        let name = match path.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None => continue,
        };
        if known_names.contains(&name) {
            continue; // row or active cleanup intent owns it
        }
        if let Ok(canon) = std::fs::canonicalize(&path)
            && known_canonical.contains(&canon)
        {
            continue;
        }
        // Age guard: skip possibly-in-progress captures.
        let mtime = entry.metadata().and_then(|m| m.modified()).ok();
        if let Some(t) = mtime
            && now.duration_since(t).unwrap_or(Duration::ZERO) < Duration::from_secs(600)
        {
            continue;
        }
        // Already encrypted (FE1 magic)? Nothing to do.
        if medical_security::file_crypto::is_encrypted(&path) {
            continue;
        }
        // Stage02 B1a: the in-place encryption is an artifact mutation —
        // guard it; Busy defers this orphan to the next sweep.
        let Some(_guard) = artifact_mutation_guard(data_dir) else {
            continue;
        };
        match medical_security::file_crypto::encrypt_file_in_place(&path) {
            Ok(()) => encrypted += 1,
            Err(e) => tracing::warn!(
                error_kind = file_crypto_error_kind(&e),
                io_kind = file_crypto_io_kind(&e),
                "orphan wav sweep: encrypt failed"
            ),
        }
    }
    if encrypted > 0 {
        info!(count = encrypted, "Encrypted orphaned WAVs with no DB row");
    }
}

/// Remove legacy `data_dir/orphaned_transcripts/{id}.enc` (unlink) and
/// `{id}.txt` (shred + unlink) for confirmed permanently-purged recording IDs
/// (#6-MED-7). Never follows symlinks. PHI-safe: logs counts and static IO
/// error kinds only.
pub fn cleanup_orphaned_transcripts_for_ids(data_dir: &Path, ids: &[Uuid]) -> usize {
    if ids.is_empty() {
        return 0;
    }
    let dir = data_dir.join("orphaned_transcripts");
    if !dir.is_dir() {
        return 0;
    }
    let mut removed = 0usize;
    for id in ids {
        let enc_path = dir.join(format!("{id}.enc"));
        if let Ok(meta) = std::fs::symlink_metadata(&enc_path)
            && meta.is_file()
        {
            match std::fs::remove_file(&enc_path) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(
                    io_kind = io_error_kind(&e),
                    recording_id = %id,
                    "orphaned transcript cleanup: .enc unlink failed"
                ),
            }
        }
        let txt_path = dir.join(format!("{id}.txt"));
        if let Ok(meta) = std::fs::symlink_metadata(&txt_path)
            && meta.is_file()
        {
            match medical_security::file_crypto::shred_and_unlink(&txt_path) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(
                    io_kind = io_error_kind(&e),
                    recording_id = %id,
                    "orphaned transcript cleanup: .txt shred failed"
                ),
            }
        }
    }
    if removed > 0 {
        info!(
            count = removed,
            "Removed legacy orphaned transcript file(s) for purged recordings"
        );
    }
    removed
}

/// Boot sweep for legacy `data_dir/orphaned_transcripts/{uuid}.{enc,txt}`
/// files whose recording ID is in `purged_recordings` (and no longer in
/// `recordings`) (#6-MED-7). Encrypted `.enc` files are unlinked; plaintext
/// `.txt` files are shredded + unlinked. Symlinks are never followed.
/// PHI-safe: logs counts and static error kinds only.
pub fn orphaned_transcripts_sweep(db: &Database, data_dir: &Path) -> usize {
    let dir = data_dir.join("orphaned_transcripts");
    let entries = match std::fs::read_dir(&dir) {
        Ok(d) => d,
        Err(_) => return 0,
    };

    let mut candidates: Vec<(Uuid, PathBuf, bool)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue; // skip symlinks and subdirectories
        }
        let is_txt = match path.extension().and_then(|e| e.to_str()) {
            Some("enc") => false,
            Some("txt") => true,
            _ => continue,
        };
        let Some(id) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            continue;
        };
        candidates.push((id, path, is_txt));
    }
    if candidates.is_empty() {
        return 0;
    }

    let conn = match db.conn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                "orphaned transcripts sweep: cannot open DB"
            );
            return 0;
        }
    };

    let mut removed = 0usize;
    for (id, path, is_txt) in candidates {
        let id_str = id.to_string();
        let in_purged: bool = match conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM purged_recordings WHERE id = ?1)
             AND NOT EXISTS(SELECT 1 FROM recordings WHERE id = ?1)",
            [&id_str],
            |r| r.get(0),
        ) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    error_kind = rusqlite_error_kind(&e),
                    sqlite_extended_code = rusqlite_error_code(&e),
                    "orphaned transcripts sweep: purged_recordings lookup failed"
                );
                return removed;
            }
        };
        if !in_purged {
            continue;
        }
        let res = if is_txt {
            medical_security::file_crypto::shred_and_unlink(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match res {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                io_kind = io_error_kind(&e),
                recording_id = %id,
                "orphaned transcripts sweep: delete failed"
            ),
        }
    }
    if removed > 0 {
        info!(
            count = removed,
            "Cleaned up legacy orphaned transcript file(s) for purged recordings on boot"
        );
    }
    removed
}

/// Summary of one retention sweep tick (counts + purged/trashed IDs only; no PHI).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RetentionSweepOutcome {
    pub purged_ids: Vec<Uuid>,
    pub trashed_count: usize,
    pub trashed_ids: Vec<Uuid>,
}

/// Wire payload for the `"recordings-retention-updated"` Tauri event emitted
/// whenever a retention tick purges or trashes at least one recording.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecordingsRetentionUpdatedEvent {
    pub purged_count: usize,
    pub trashed_count: usize,
    pub purged_ids: Vec<String>,
    #[serde(default)]
    pub trashed_ids: Vec<String>,
}

/// One tick of the daily retention sweeper. Two idempotent, PHI-safe phases
/// (logs carry counts/ids only):
///
/// 1. Tombstone purge (EVERY machine, not just the server): permanently
///    delete recordings past the configured Trash undo window. PURGE-FIRST ordering:
///    the ledger purge transaction runs before any artifact cleanup, and
///    RAG vectors + audio files are removed ONLY for ids the transaction
///    confirmed purged — a restore landing between the listing and the
///    purge leaves its row active, so the purge skips it and its artifacts
///    survive (pinned by `restore_between_listing_and_purge_leaves_row_active_with_audio`).
///    Runs on clients too: standalone machines must honor their configured
///    window, and the `purged_recordings` ledger keeps paired machines
///    safe on every side (`merge_incoming` refuses stale copies).
/// 2. Retention sweep (per-machine): if the clinician configured a
///    retention window, move older visible recordings into the trash
///    (from which phase 1 will eventually purge them).
///
/// Emits `"recordings-retention-updated"` on `app_handle` whenever
/// `purged_count > 0 || trashed_count > 0`.
#[allow(dead_code)]
pub fn retention_sweep_tick(
    db: &Database,
    data_dir: &Path,
    app_handle: Option<&tauri::AppHandle>,
) -> RetentionSweepOutcome {
    retention_sweep_tick_with_hooks(db, data_dir, app_handle, None)
}

/// Runtime-generic core of [`retention_sweep_tick`], accepting optional
/// `AppHandle<R>` (for event emission, testable with `tauri::test::mock_app`)
/// and optional `EditCoordinator` (for immediate `retry_drafts` eviction on
/// purge — #6-MED-8).
pub fn retention_sweep_tick_with_hooks<R: tauri::Runtime>(
    db: &Database,
    data_dir: &Path,
    app_handle: Option<&tauri::AppHandle<R>>,
    edit_coordinator: Option<&crate::edit_coordinator::EditCoordinator>,
) -> RetentionSweepOutcome {
    retention_sweep_tick_full(db, data_dir, app_handle, edit_coordinator, None)
}

/// Full core of [`retention_sweep_tick`] including optional live translation
/// WAV exclusion so periodic ticks shred orphaned plaintext utterance WAVs
/// without ever racing an active capture.
pub fn retention_sweep_tick_full<R: tauri::Runtime>(
    db: &Database,
    data_dir: &Path,
    app_handle: Option<&tauri::AppHandle<R>>,
    edit_coordinator: Option<&crate::edit_coordinator::EditCoordinator>,
    active_translation_wav: Option<&std::sync::Mutex<Option<PathBuf>>>,
) -> RetentionSweepOutcome {
    // Neither crash recovery nor committed removals need retention policy
    // authorization. Run recovery before checking out the tick's connection.
    encryption_pending_sweep(db, data_dir);
    let min_age = if active_translation_wav.is_some() {
        None
    } else {
        Some(Duration::from_secs(600))
    };
    translation_wav_sweep_with_policy(
        &data_dir.join("translation"),
        min_age,
        active_translation_wav,
    );
    let mut tick_outcome = RetentionSweepOutcome::default();
    let Ok(conn) = db.conn() else {
        return tick_outcome;
    };

    // Previously committed purges need no new policy authorization. Drain
    // their safe retry queue even if reading the current settings fails.
    pending_file_removals_sweep(&conn, data_dir);

    // Load the policy ONCE, before authorizing any new purge, and bail out
    // if it cannot be read. Phase 1 permanently destroys rows,
    // transcripts, notes and audio: a failed load must never be interpreted as
    // "no policy" and must never fall through to a default purge.
    let cfg = match medical_db::settings::SettingsRepo::load_config(&conn) {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                "retention sweep: failed to load settings; skipping this tick"
            );
            return tick_outcome;
        }
    };
    // Fail closed on an unsupported window (0, 8, a value from a future build,
    // a hand-edited config): resolve to the 30-day default rather than act on a
    // window that could delete more than the user chose.
    let trash_days =
        medical_core::types::settings::effective_trash_retention_days(cfg.trash_retention_days);
    if trash_days != cfg.trash_retention_days {
        tracing::warn!(
            stored = cfg.trash_retention_days,
            effective = trash_days,
            "trash_retention_days is not an offered window; using the default"
        );
    }

    // ── Phase 1: tombstone purge (every machine) ─────────────────────
    let to_purge =
        match RecordingsRepo::list_soft_deleted_older_than(&conn, trash_days, chrono::Utc::now()) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    "tombstone sweeper: list failed"
                );
                Vec::new()
            }
        };
    if !to_purge.is_empty() {
        let purged_ids = purge_tombstone_batch(&conn, &to_purge, trash_days, data_dir);
        if !purged_ids.is_empty() {
            // #6-MED-8: immediately evict any in-memory retry drafts for
            // purged recordings so PHI does not linger in RAM and exit
            // barriers cannot deadlock.
            if let Some(co) = edit_coordinator {
                co.evict_purged_recordings(&purged_ids);
            }
            tick_outcome.purged_ids = purged_ids;
        }
    }

    // ── Phase 2: per-machine retention sweep ───────────────────────────
    // Runs on every machine — it only moves old visible recordings into
    // the trash. A row trashed here carries `deleted_at ≈ now`, so it cannot
    // be picked up by the phase-1 listing that already ran this tick.
    if let Some(days) = cfg.retention_days.filter(|d| *d > 0) {
        match RecordingsRepo::retention_soft_delete_older_than(&conn, days, chrono::Utc::now()) {
            Ok(trashed) if !trashed.is_empty() => {
                tick_outcome.trashed_count = trashed.len();
                tick_outcome.trashed_ids = trashed;
                tracing::info!(
                    count = tick_outcome.trashed_count,
                    "retention sweep: moved recordings to trash"
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                "retention sweep failed"
            ),
        }
    }

    // Cross-layer contract: notify frontend whenever rows were purged or
    // moved to Trash so TrashPanel, badges, and editLedger stay in sync.
    let purged_count = tick_outcome.purged_ids.len();
    let trashed_count = tick_outcome.trashed_count;
    if (purged_count > 0 || trashed_count > 0)
        && let Some(app) = app_handle
    {
        use tauri::{Emitter as _, Manager as _};
        let purged_id_strs: Vec<String> = tick_outcome
            .purged_ids
            .iter()
            .map(|id| id.to_string())
            .collect();
        let trashed_id_strs: Vec<String> = tick_outcome
            .trashed_ids
            .iter()
            .map(|id| id.to_string())
            .collect();
        // L6d + M9: cancel any in-flight pipelines/generations for newly
        // purged or auto-trashed recordings, and broadcast SSE content-change
        // notifications when this machine is acting as the Office Server.
        if let Some(state) = app.try_state::<crate::state::AppState>() {
            let mut affected_ids = Vec::with_capacity(purged_id_strs.len() + trashed_id_strs.len());
            affected_ids.extend(purged_id_strs.iter().cloned());
            affected_ids.extend(trashed_id_strs.iter().cloned());
            crate::commands::recordings::cancel_active_work_for_recordings(
                &state.pipeline_cancels,
                &state.generation_locks,
                &affected_ids,
            );
            state.notify_content_changed("*");
        }
        let payload = RecordingsRetentionUpdatedEvent {
            purged_count,
            trashed_count,
            purged_ids: purged_id_strs,
            trashed_ids: trashed_id_strs,
        };
        if let Err(e) = app.emit("recordings-retention-updated", &payload) {
            tracing::warn!(
                error_kind = tauri_error_kind(&e),
                "retention sweep: failed to emit recordings-retention-updated event"
            );
        }
    }

    // ── Phase 3: user_dictionary tombstone pruning (every machine) ─────
    // Release the tick's pooled connection BEFORE `user_dict_tombstone_sweep`
    // checks out its own connection — otherwise a 1-connection pool (e.g.
    // in-memory test DBs) deadlocks until the 30 s r2d2 timeout.
    drop(conn);
    // Prune expired (>365d) user_dictionary tombstones daily so standalone
    // machines and paired clients never accumulate tombstones indefinitely.
    let _ = user_dict_tombstone_sweep(db);

    tick_outcome
}

/// Build THIS invocation's drain batch: the intents the purge just
/// committed PLUS any PRE-EXISTING durable queue entry for one of those
/// same paths (a prior crash window / failed unlink must still be
/// attempted in this call — R-A), while unrelated entries stay for the
/// retry sweep. Outcome counts stay THIS-invocation-distinct.
fn drain_batch_with_prequeued(
    conn: &medical_db::Connection,
    enqueued: &[medical_db::cleanup_intent::CleanupIntent],
) -> Vec<medical_db::cleanup_intent::CleanupIntent> {
    let mut batch = enqueued.to_vec();
    let Ok(queue) = ContentSyncRepo::get_pending_file_removals(conn) else {
        return batch;
    };
    for entry in queue {
        if batch.iter().any(|b| b.intent_id == entry.intent_id) {
            continue;
        }
        if enqueued.iter().any(|b| b.path == entry.path) {
            // Same obligation path already owned by this invocation
            // (e.g. a pre-v2 legacy entry for a path this purge just
            // re-obligated): attempt it too — the drain's exact-intent
            // identity still governs every ack.
            batch.push(entry);
        }
    }
    batch
}

/// Purge the given aged-tombstone candidates and clean up their artifacts,
/// purge-first: the `purged_recordings`-ledger transaction runs BEFORE any
/// artifact deletion, and RAG vectors + audio cleanup intent are committed
/// IN the same transaction (Stage08 C1 / DB-02) for ONLY the rows the
/// transaction actually purged.
///
/// The candidates come from `list_soft_deleted_older_than` moments earlier;
/// a restore may land in that window. The purge transaction's age and
/// encryption guards skip restored, freshly re-deleted, or encrypting rows
/// (not confirmed → not purged). The CURRENT committed audio binding is
/// read inside the transaction and is the sole cleanup authority — the
/// stale listing's paths are never filtered as authority and never
/// reconstructed. Immediate artifact cleanup then runs ONLY on the
/// enqueued committed paths (which are already durable in
/// `pending_file_removals`); missing files are tolerated and any
/// failure — crash, unlink error, ack-write error — leaves the durable
/// intent in place for the boot/tick drain.
///
/// Separate from `retention_sweep_tick` so the restore-race test can drive
/// the exact production sequence with a stale listing.
fn purge_tombstone_batch(
    conn: &medical_db::Connection,
    candidates: &[(uuid::Uuid, String)],
    trash_days: u32,
    data_dir: &Path,
) -> Vec<uuid::Uuid> {
    let ids: Vec<uuid::Uuid> = candidates.iter().map(|(id, _)| *id).collect();
    // Stage10 C2 preflight: qualify the CURRENT candidates' file identity
    // while holding the artifact mutation guard, OUTSIDE any DB write
    // transaction. The purge transaction revalidates each proof against
    // the row's current binding before binding it to the immutable
    // intent; unqualified rows get explicit unbound intents.
    let qualified = crate::cleanup_drain::qualify_cleanup_proofs(conn, data_dir, &ids);
    // H2 / #6-LOW-12: defer legacy/non-finalized candidates that hit any
    // transient preflight failure (locked keychain, busy artifact guard,
    // unmounted parent directory, transient IO) so they stay in Trash for
    // retry on the next tick instead of downgrading permanently into
    // unrecoverable plain `Unbound` intents.
    let eligible_ids: Vec<uuid::Uuid> = if qualified.deferred_transient.is_empty() {
        ids
    } else {
        let deferred_ids: std::collections::HashSet<Uuid> = qualified
            .deferred_transient
            .iter()
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter(|id| !deferred_ids.contains(id))
            .collect()
    };
    if eligible_ids.is_empty() {
        return Vec::new();
    }
    // Permanently delete the rows FIRST. This must go through the repo: a
    // raw DELETE fires the FTS delete-trigger against rows that
    // soft_delete already de-indexed, which fails with SQLITE_CORRUPT.
    // The ledger variant records each purged id in `purged_recordings`
    // inside the same transaction, so `merge_incoming` can later refuse
    // stale copies of these recordings. Id + timestamp only — no PHI.
    // The richer outcome carries the CURRENT committed (id, audio_path)
    // pairs and the durable immutable cleanup intents — never the stale
    // listing. L5a: canonical-alias surviving owners discovered during
    // preflight are excluded so no stale Blocked intent is enqueued.
    let outcome =
        match RecordingsRepo::purge_soft_deleted_older_than_with_ledger_outcome_qualified_excluding(
            conn,
            &eligible_ids,
            trash_days,
            chrono::Utc::now(),
            &qualified.proofs,
            &qualified.alias_owned_paths,
        ) {
            Ok(outcome) => outcome,
            Err(e) => {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    "tombstone sweeper failed"
                );
                return Vec::new();
            }
        };

    let purged_ids: Vec<uuid::Uuid> = outcome.purged.iter().map(|(id, _)| *id).collect();
    // #6-MED-7: clean up legacy `orphaned_transcripts/{id}.{enc,txt}` for
    // confirmed purged IDs.
    cleanup_orphaned_transcripts_for_ids(data_dir, &purged_ids);

    // Immediate cleanup of exactly the committed intents — the SAME
    // intent-qualified drain the manual Purge Now path and the boot/tick
    // retry sweep use (Stage10 C2). Vectors are already deleted
    // transactionally and every intent here is DURABLE, so an unlink/ack
    // failure cannot strand audio. Busy/IO paths stay pending; blocked
    // categories (surviving owner, identity/generation conflict,
    // unbound-present) are counted, never reported as completed.
    let batch = drain_batch_with_prequeued(conn, &outcome.cleanup_enqueued);
    let summary = crate::cleanup_drain::drain_cleanup_intents(conn, data_dir, &batch);
    tracing::info!(
        purged = purged_ids.len(),
        audio_removed = summary.resolved,
        cleanup_pending = summary.pending > 0,
        cleanup_blocked = summary.blocked > 0,
        "tombstone sweeper purged soft-deleted recordings + RAG vectors + audio files"
    );
    purged_ids
}

/// Outcome of the manual, exact-set "Purge Now" purge: counts only —
/// ids/timestamps never carry PHI content.
#[derive(Debug)]
pub struct TrashPurgeOutcome {
    /// Actually purged (rows hard-deleted + ledgered).
    pub purged: Vec<Uuid>,
    /// Still trashed under the reviewed identity but mid-encryption —
    /// KEPT; the user should retry when encryption finishes.
    pub protected: Vec<Uuid>,
    /// Not trashed under the reviewed identity anymore (restored,
    /// re-trashed anew, or gone) — a new preview + confirmation is needed.
    pub changed: Vec<Uuid>,
    /// Some audio removals did not complete in this call but have DURABLE
    /// committed intent in `pending_file_removals` and remain RETRYABLE —
    /// the boot/tick drain will finish them (unlink/ack IO failures,
    /// crashes, busy guards). Strictly `summary.pending > 0` (#6-LOW-13).
    pub cleanup_pending: bool,
    /// Some cleanup intents are BLOCKED and not expected to complete
    /// automatically (Stage10 C2 honest bounded category): a surviving
    /// owner rebound the path, the file object/generation no longer
    /// matches the immutable proof, a replacement occupies the locator,
    /// or the obligation is legacy-unbound with a present file. Bounded
    /// categories/counts only — never paths, PHI, or error payloads.
    pub cleanup_blocked: bool,
    /// Authoritative count of mid-encryption trashed rows still in Trash
    /// immediately after the purge transaction commits (M4).
    pub remaining_protected: u32,
    /// PHI-safe per-category counts of blocked cleanup intents (Improvement 3).
    pub blocked_by_category: std::collections::BTreeMap<String, u32>,
}

/// Map a batch of transient preflight deferrals on legacy/non-finalized rows
/// to a single, actionable, PHI-safe error before any DB deletion runs (H2).
fn transient_preflight_error(
    deferred: &[(Uuid, crate::cleanup_drain::TransientDeferReason)],
) -> medical_core::error::AppError {
    use crate::cleanup_drain::TransientDeferReason;
    if deferred
        .iter()
        .any(|(_, r)| *r == TransientDeferReason::KeychainUnavailable)
    {
        return medical_core::error::AppError::security(
            "Keychain unavailable — cannot verify encrypted audio for purge. Please unlock your keychain and try again."
                .to_string(),
        );
    }
    if deferred
        .iter()
        .any(|(_, r)| *r == TransientDeferReason::ArtifactGuardBusy)
    {
        return medical_core::error::AppError::audio(
            "Audio files are temporarily busy with maintenance or backup — please try again in a moment."
                .to_string(),
        );
    }
    if deferred
        .iter()
        .any(|(_, r)| *r == TransientDeferReason::ParentUnavailable)
    {
        return medical_core::error::AppError::audio(
            "Audio storage folder is currently unavailable — reconnect the storage location and try again."
                .to_string(),
        );
    }
    medical_core::error::AppError::audio(
        "Could not read audio files to verify purge — please try again in a moment.".to_string(),
    )
}

/// Manual "Purge Now" (see the Trash panel): permanently delete the EXACT
/// reviewed snapshot with TRANSACTIONAL-OUTBOX cleanup recovery.
///
/// Preflight (Stage10 C2): while holding the artifact mutation guard and
/// OUTSIDE any DB write transaction, each CURRENT candidate's file
/// identity is qualified (full-AEAD ciphertext → finalizedAead proof;
/// plaintext → legacyPlaintext proof; absent → missing locator;
/// symlink/unverifiable → unqualified). Inside ONE DB transaction the
/// tombstone-identity recheck, row DELETE, RAG chunk deletion,
/// FTS-consistent de-indexing, ledger write, and the DURABLE immutable
/// cleanup intents commit together — each proof revalidated against the
/// row's CURRENT path + B generation before binding (stale proofs are
/// refused to unbound). Any queue read/parse/write failure rolls the
/// WHOLE purge back.
///
/// Only AFTER that commit does the immediate drain run — the SAME
/// intent-qualified drain the automatic retention purge and the boot/tick
/// retry sweep use. Any failure — crash, unlink error, ack-write error —
/// leaves the committed intent in place for idempotent retry. Logs carry
/// counts only (PHI).
pub fn purge_trash_snapshot(
    db: &Database,
    data_dir: &Path,
    snapshot: &[medical_db::recordings::TrashPurgeSnapshotCandidate],
) -> medical_core::error::AppResult<TrashPurgeOutcome> {
    let conn = db.conn()?;
    // Stage10 C2 + H2 qualified preflight (guarded, outside the purge tx,
    // filtered by exact snapshot tombstone eligibility).
    let qualified =
        crate::cleanup_drain::qualify_snapshot_cleanup_proofs(&conn, data_dir, snapshot);
    // H2 / #6-LOW-12: refuse to purge a legacy/non-finalized candidate when
    // preflight hit a transient failure (locked keychain, busy artifact guard,
    // unmounted parent directory, transient IO) rather than permanently
    // downgrading it to an unrecoverable plain `Unbound` intent.
    if !qualified.deferred_transient.is_empty() {
        return Err(transient_preflight_error(&qualified.deferred_transient));
    }
    // Vectors + rows + ledger + FTS + durable immutable cleanup intents:
    // one tx. L5a: canonical-alias surviving owners discovered during
    // preflight are excluded so no stale Blocked intent is enqueued.
    let outcome = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified_excluding(
        &conn,
        snapshot,
        &qualified.proofs,
        &qualified.alias_owned_paths,
    )?;
    let purged_ids: Vec<Uuid> = outcome.purged.iter().map(|(id, _)| *id).collect();
    // #6-MED-7: clean up legacy `orphaned_transcripts/{id}.{enc,txt}` for
    // confirmed purged IDs.
    cleanup_orphaned_transcripts_for_ids(data_dir, &purged_ids);

    // Immediate cleanup of exactly the committed intents (plus this
    // invocation's pre-queued same-path obligations) — the shared
    // intent-qualified drain (the committed queue entry is the source of
    // truth for recovery). `cleanup_pending` is strictly `summary.pending > 0`
    // (retryable work) while `cleanup_blocked` is `summary.blocked > 0`
    // (#6-LOW-13).
    #[cfg(feature = "synthetic-native")]
    rust_medical_assistant_lib::synthetic_native::backup::after_purge_commit(
        &outcome.cleanup_enqueued,
    )
    .map_err(medical_core::error::AppError::Other)?;
    let batch = drain_batch_with_prequeued(&conn, &outcome.cleanup_enqueued);
    let summary = crate::cleanup_drain::drain_cleanup_intents(&conn, data_dir, &batch);
    tracing::info!(
        purged = purged_ids.len(),
        protected = outcome.protected.len(),
        remaining_protected = outcome.remaining_protected,
        changed = outcome.changed.len(),
        cleanup_pending = summary.pending > 0,
        cleanup_blocked = summary.blocked > 0,
        "manual Trash purge completed (Purge Now)"
    );
    Ok(TrashPurgeOutcome {
        purged: purged_ids,
        protected: outcome.protected,
        changed: outcome.changed,
        cleanup_pending: summary.pending > 0,
        cleanup_blocked: summary.blocked > 0,
        remaining_protected: outcome.remaining_protected,
        blocked_by_category: summary.blocked_by_category,
    })
}

/// Retry the durable cleanup-intent queue (see [`purge_trash_snapshot`]
/// and `purge_tombstone_batch`) through the SAME intent-qualified drain
/// (Stage10 C2). The queue is read STRICTLY: a corrupt/unreadable queue
/// is left untouched (fail closed — it may hold unfulfilled deletion
/// intent); a valid legacy path-array decodes to unbound intents (no
/// destructive authority; present targets stay visible and blocked,
/// demonstrably absent ones settle). Runs at boot and at the top of every
/// retention tick. PHI-safe: logs carry counts only, never paths.
pub fn pending_file_removals_sweep(conn: &medical_db::Connection, data_dir: &Path) {
    let queue = match ContentSyncRepo::get_pending_file_removals(conn) {
        Ok(q) => q,
        Err(e) => {
            // Fail closed: a corrupt/unreadable queue is left untouched
            // (it may hold unfulfilled deletion intent).
            tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                "file removal retry sweep: queue read failed — skipping"
            );
            return;
        }
    };
    if queue.is_empty() {
        return;
    }
    let summary = crate::cleanup_drain::drain_cleanup_intents(conn, data_dir, &queue);
    if summary.resolved > 0 {
        info!(
            count = summary.resolved,
            "Removed previously-queued audio file(s)"
        );
    }
    if summary.blocked > 0 {
        info!(
            count = summary.blocked,
            "cleanup retry: blocked intents (surviving owner / identity conflict / unbound-present) — not expected to complete automatically"
        );
    }
}

/// Called under the mutation lease. Include tombstones, sync rows still
/// missing a path, aliases that resolve to the same file, AND any queued
/// `pending_file_removals` cleanup intents (M3 — fails closed on corrupt
/// queue so `orphaned_enc_sweep` can never bypass Stage10 C2 `Unbound` /
/// `Blocked` guards on `{uuid}.enc` artifacts).
fn enc_currently_owned(db: &Database, id: Uuid, path: &Path) -> medical_db::DbResult<bool> {
    let conn = db.conn()?;
    let canonical = path.canonicalize().ok();
    let matches_target = |candidate: &Path| -> bool {
        candidate == path
            || candidate.file_name() == path.file_name()
            || canonical
                .as_ref()
                .is_some_and(|target| candidate.canonicalize().as_ref().ok() == Some(target))
    };
    let mut stmt = conn.prepare("SELECT id, audio_path FROM recordings")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if Uuid::parse_str(&row.get::<_, String>(0)?).ok() == Some(id) {
            return Ok(true);
        }
        let Some(stored) = row.get::<_, Option<String>>(1)?.filter(|p| !p.is_empty()) else {
            continue;
        };
        if matches_target(Path::new(&stored)) {
            return Ok(true);
        }
    }
    // M3: fail closed if `pending_file_removals` is unreadable/corrupt, and
    // treat every queued cleanup intent (by recording_id, path, or target
    // proof path) as owning the artifact so `cleanup_drain` remains the sole
    // destructive authority over queued `{uuid}.enc` files.
    let pending = ContentSyncRepo::get_pending_file_removals(&conn)?;
    for intent in &pending {
        if intent.recording_id == Some(id) || matches_target(Path::new(&intent.path)) {
            return Ok(true);
        }
        match &intent.target {
            CleanupTarget::File(proof) => {
                let target_path = Path::new(&proof.canonical_parent).join(&proof.entry_name);
                if matches_target(&target_path) {
                    return Ok(true);
                }
            }
            CleanupTarget::Missing {
                canonical_parent,
                entry_name,
            } => {
                if !canonical_parent.is_empty() && !entry_name.is_empty() {
                    let target_path = Path::new(canonical_parent).join(entry_name);
                    if matches_target(&target_path) {
                        return Ok(true);
                    }
                }
            }
            CleanupTarget::Unbound => {}
        }
    }
    Ok(false)
}

/// Delete `.enc` sync artifacts in the recordings dir that no row's
/// `audio_path` and no queued `pending_file_removals` intent references.
///
/// `{uuid}.enc` files are written exclusively by the audio sync paths (the
/// server-side PUT handler and the client-side fetch), each of which sets
/// the row's `audio_path` immediately after — so a rowless `.enc` is a
/// crash leftover (process died between the atomic rename and the DB
/// update) whose row can never reference it again. Unlike the rowless-WAV
/// sweep, which ENCRYPTS for possible manual recovery, these are deleted:
/// they are decryptable PHI (the key is on this machine) that nothing else
/// would ever clean. The audio GET handler resolves via the row's
/// `audio_path`, so a rowless file is never servable — deleting it cannot
/// break a live recording; a live row whose fetch crashed mid-way simply
/// re-fetches.
///
/// Excludes `pending_file_removals` (M3, mirroring `orphaned_wav_sweep`'s
/// `#6-HIGH-2` guard) and fails closed if the queue is corrupt/unreadable so
/// `orphaned_enc_sweep` can never bypass `cleanup_drain`'s Stage10 C2
/// `Unbound`/`Blocked` safety guards. Uses `symlink_metadata()` and skips
/// symlinks and non-regular files.
///
/// Only files whose stem parses as a UUID (our naming convention — never a
/// user-named file) are touched, and only when modified more than 10
/// minutes ago (an in-flight fetch/upload legitimately writes the file
/// before its row update lands). PHI-safe: logs carry counts only.
pub fn orphaned_enc_sweep(db: &Database, recordings_dir: &Path, data_dir: &Path) {
    orphaned_enc_sweep_with_hook(db, recordings_dir, data_dir, || {});
}

fn orphaned_enc_sweep_with_hook(
    db: &Database,
    recordings_dir: &Path,
    data_dir: &Path,
    after_snapshot: impl FnOnce(),
) {
    let dir = match std::fs::read_dir(recordings_dir) {
        Ok(d) => d,
        Err(_) => return, // dir doesn't exist yet — nothing to sweep
    };

    // Basenames and canonical paths referenced by ANY DB row OR ANY queued
    // `pending_file_removals` intent (M3). Tombstoned rows count too: their
    // audio is the purge pipeline's business, not ours.
    let (known_names, known_canonical): (
        std::collections::HashSet<String>,
        std::collections::HashSet<PathBuf>,
    ) = {
        let conn = match db.conn() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    "orphan enc sweep: cannot open DB"
                );
                return;
            }
        };
        let mut names = std::collections::HashSet::new();
        let mut canonicals = std::collections::HashSet::new();
        // Read both ownership sources in one snapshot. Synced recordings can
        // have an empty audio_path until their separate audio fetch completes.
        // Any prepare/query/decode error makes ownership uncertain: fail closed,
        // never fall back to a partial set (and never flatten away row errors).
        let query_res = conn
            .prepare("SELECT id, audio_path FROM recordings")
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })?;
                for row in rows {
                    let (id, path) = row?;
                    names.insert(format!("{id}.enc"));
                    if let Some(p) = path.as_deref().filter(|p| !p.is_empty()) {
                        insert_known_audio_path(Path::new(p), &mut names, &mut canonicals);
                    }
                }
                Ok(())
            });
        if let Err(e) = query_res {
            tracing::warn!(
                error_kind = rusqlite_error_kind(&e),
                sqlite_extended_code = rusqlite_error_code(&e),
                "orphan enc sweep: ownership query failed; skipping sweep"
            );
            return;
        }
        // M3: fail closed if `pending_file_removals` is unreadable/corrupt,
        // and exclude every queued intent's recording ID, path, and proof path.
        let pending = match ContentSyncRepo::get_pending_file_removals(&conn) {
            Ok(q) => q,
            Err(e) => {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    "orphan enc sweep: pending_file_removals read failed; skipping sweep"
                );
                return;
            }
        };
        for intent in &pending {
            if let Some(rid) = intent.recording_id {
                names.insert(format!("{rid}.enc"));
            }
            insert_known_audio_path(Path::new(&intent.path), &mut names, &mut canonicals);
            match &intent.target {
                CleanupTarget::File(proof) => {
                    let target_path = Path::new(&proof.canonical_parent).join(&proof.entry_name);
                    insert_known_audio_path(&target_path, &mut names, &mut canonicals);
                }
                CleanupTarget::Missing {
                    canonical_parent,
                    entry_name,
                } => {
                    if !canonical_parent.is_empty() && !entry_name.is_empty() {
                        let target_path = Path::new(canonical_parent).join(entry_name);
                        insert_known_audio_path(&target_path, &mut names, &mut canonicals);
                    }
                }
                CleanupTarget::Unbound => {}
            }
        }
        (names, canonicals)
    };

    after_snapshot();
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in dir.flatten() {
        let path = entry.path();
        // M3: never follow symlinks or touch non-regular entries.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("enc") {
            continue;
        }
        // Only our own sync artifacts — `{uuid}.enc`. A user-named `.enc`
        // file is never touched.
        let Some(id) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            continue;
        };
        let name = match path.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None => continue,
        };
        if known_names.contains(&name) {
            continue; // a row (live or trashed) or cleanup intent references this file
        }
        if let Ok(canon) = std::fs::canonicalize(&path)
            && known_canonical.contains(&canon)
        {
            continue;
        }
        // Age guard: an in-flight fetch/upload may have written the file
        // before its row update landed.
        let mtime = meta.modified().ok();
        if let Some(t) = mtime
            && now.duration_since(t).unwrap_or(Duration::ZERO) < Duration::from_secs(600)
        {
            continue;
        }
        // Ciphertext at rest — a plain unlink is sufficient. Stage02 B1a:
        // guard the unlink; Busy defers this orphan to the next sweep.
        let Some(_guard) = artifact_mutation_guard(data_dir) else {
            continue;
        };
        // Sync can adopt an aged file without touching its mtime. The initial
        // snapshot is a filter, never authorization to unlink a candidate.
        match enc_currently_owned(db, id, &path) {
            Ok(true) => continue,
            Err(e) => {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    "orphan enc sweep: ownership recheck failed; preserving artifact"
                );
                continue;
            }
            Ok(false) => {}
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) => tracing::warn!(
                io_kind = io_error_kind(&e),
                "orphan enc sweep: delete failed"
            ),
        }
    }
    if removed > 0 {
        info!(
            count = removed,
            "Deleted orphaned .enc audio artifacts with no DB row"
        );
    }
}

/// Sweep: shred stale screenshot-OCR capture PNGs from the macOS private
/// capture dir (`data_dir/capture-tmp`).
///
/// macOS is the one platform where captured pixels transit disk (the
/// `screencapture` tool has no stdout mode); the capture path pre-creates
/// the file 0600 and shreds + unlinks it before OCR, but a process crash
/// mid-selection — or the capture-timeout error path — can strand one. The
/// PNG is patient data: it is shredded (never a plain unlink) and deleted;
/// there is no recovery value in keeping it.
///
/// Only files our own capture path names (`capture-*.png`) are touched, and
/// only when modified more than 10 minutes ago (an in-flight selection may
/// legitimately hold a fresh file). PHI-safe: logs carry counts only.
pub fn capture_tmp_sweep(data_dir: &Path) {
    let dir = data_dir.join("capture-tmp");
    let entries = match std::fs::read_dir(&dir) {
        Ok(d) => d,
        Err(_) => return, // dir doesn't exist yet — nothing ever captured
    };

    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let Some(name) = name else {
            continue;
        };
        // Only our own capture files — never anything else in the dir.
        if !name.starts_with("capture-") || path.extension().and_then(|e| e.to_str()) != Some("png")
        {
            continue;
        }
        // Age guard: an in-flight selection may hold a fresh file.
        let mtime = entry.metadata().and_then(|m| m.modified()).ok();
        if let Some(t) = mtime
            && now.duration_since(t).unwrap_or(Duration::ZERO) < Duration::from_secs(600)
        {
            continue;
        }
        // Plaintext PHI pixels — shred, never a plain unlink. NotFound (a
        // capture racing us) counts as gone.
        match medical_security::file_crypto::shred_and_unlink(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => removed += 1,
            Err(e) => tracing::warn!(
                io_kind = io_error_kind(&e),
                "capture tmp sweep: delete failed"
            ),
        }
    }
    if removed > 0 {
        info!(
            count = removed,
            "Shredded stale screenshot-OCR capture PNGs"
        );
    }
}

/// Outcome of the startup backup sidecar refresh sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupSidecarRefreshOutcome {
    /// No macOS launchd backup schedule is installed — nothing to stage.
    SkippedNoSchedule,
    /// Bundled sidecar binary is not present next to the app executable
    /// (e.g. `cargo test` or dev builds without `npm run build:sidecar`).
    SkippedNoBundledSidecar,
    /// Staged `<data_dir>/bin/ferriscribe-backup` already matches the bundled
    /// sidecar (regular file, executable, matching SHA-256).
    AlreadyCurrent,
    /// Staged `<data_dir>/bin/ferriscribe-backup` was missing, stale, or
    /// non-executable and was atomically refreshed.
    Refreshed,
    /// Refresh failed (I/O or permissions error); logged as warning and boot
    /// continues cleanly — manual "Update backup tool" remains as fallback.
    Failed,
}

/// Testable core of [`refresh_backup_sidecar_on_startup`].
///
/// Only runs when a backup schedule plist exists at `plist_path` so users who
/// never installed (or uninstalled) scheduled backups never get unnecessary
/// binary copies. Compares `<data_dir>/bin/ferriscribe-backup` against
/// `bundled_sidecar` (SHA-256 + executable bit) and atomically refreshes it
/// when stale, missing, or non-executable.
///
/// Best-effort and PHI-safe: never panics, never fails boot, and logs only
/// static statuses / error categories.
pub fn refresh_backup_sidecar_with(
    data_dir: &Path,
    plist_path: Option<&Path>,
    bundled_sidecar: Option<&Path>,
) -> BackupSidecarRefreshOutcome {
    let schedule_installed = plist_path.is_some_and(|p| p.exists());
    if !schedule_installed {
        tracing::debug!(
            schedule_installed = false,
            "backup sidecar refresh: no schedule installed; skipping"
        );
        return BackupSidecarRefreshOutcome::SkippedNoSchedule;
    }

    let Some(bundled) = bundled_sidecar.filter(|p| p.is_file()) else {
        tracing::debug!(
            schedule_installed = true,
            bundled_present = false,
            "backup sidecar refresh: bundled sidecar absent; skipping"
        );
        return BackupSidecarRefreshOutcome::SkippedNoBundledSidecar;
    };

    let bin_dir = data_dir.join("bin");
    match medical_backup::schedule::sync_binary_copy_from(bundled, &bin_dir) {
        Ok(medical_backup::schedule::BinaryCopyOutcome::AlreadyCurrent(_)) => {
            tracing::debug!(
                schedule_installed = true,
                status = "already_current",
                "backup sidecar refresh: staged copy already matches bundled binary"
            );
            BackupSidecarRefreshOutcome::AlreadyCurrent
        }
        Ok(medical_backup::schedule::BinaryCopyOutcome::Updated(_)) => {
            info!(
                schedule_installed = true,
                status = "refreshed",
                "Refreshed staged backup sidecar copy to match bundled app version"
            );
            BackupSidecarRefreshOutcome::Refreshed
        }
        Err(e) => {
            let io_kind = match &e {
                medical_backup::BackupError::Io(io_err) => io_error_kind(io_err),
                _ => "none",
            };
            tracing::warn!(
                error_kind = e.phi_safe_category(),
                io_kind,
                "backup sidecar refresh failed; manual Update backup tool remains available"
            );
            BackupSidecarRefreshOutcome::Failed
        }
    }
}

/// Production boot-time refresh of `<data_dir>/bin/ferriscribe-backup` for
/// macOS launchd schedules. No-op on non-macOS platforms, when no schedule
/// plist is installed, or when no bundled sidecar sits next to the executable.
pub fn refresh_backup_sidecar_on_startup(data_dir: &Path) -> BackupSidecarRefreshOutcome {
    if !cfg!(target_os = "macos") {
        return BackupSidecarRefreshOutcome::SkippedNoSchedule;
    }
    let plist = medical_backup::schedule::plist_path().ok();
    let bundled = medical_backup::schedule::bundled_binary_path();
    refresh_backup_sidecar_with(data_dir, plist.as_deref(), bundled.as_deref())
}

/// Spawn a non-blocking, best-effort startup task to refresh the staged
/// `<data_dir>/bin/ferriscribe-backup` sidecar copy after app updates.
///
/// Runs the comparison and atomic copy on Tokio's blocking pool so it never
/// blocks `AppState::initialize`, Tauri `setup`, or async worker threads.
pub fn spawn_backup_sidecar_refresh(data_dir: PathBuf) {
    tauri::async_runtime::spawn(async move {
        if let Err(e) =
            tokio::task::spawn_blocking(move || refresh_backup_sidecar_on_startup(&data_dir)).await
        {
            tracing::warn!(
                error_kind = join_error_kind(&e),
                "backup sidecar refresh task failed"
            );
        }
    });
}

/// Preserve recovery order: drain authorized removals before scanning for
/// orphans, and leave deferred WAVs untouched by the orphan encryptor.
/// Returns the busy count from encryption recovery for bounded retries.
#[allow(dead_code)]
pub fn run_boot_file_sweeps(db: &Database, data_dir: &Path) -> usize {
    run_boot_file_sweeps_with_active_wav(db, data_dir, None)
}

/// Boot file sweep core that accepts the process's live translation-WAV slot.
/// Because `lib.rs` holds the exclusive `AppOwner` data-dir lease before boot
/// sweeps run, no other FerriScribe process can hold an active capture — every
/// `utterance-*.wav` other than the active slot is a crash leftover and is
/// shredded immediately (no 10-minute blind spot).
pub fn run_boot_file_sweeps_with_active_wav(
    db: &Database,
    data_dir: &Path,
    active_translation_wav: Option<&std::sync::Mutex<Option<PathBuf>>>,
) -> usize {
    let busy = encryption_pending_sweep(db, data_dir);
    if let Ok(conn) = db.conn() {
        pending_file_removals_sweep(&conn, data_dir);
    }
    if let Ok(dir) = crate::commands::resolve_recordings_dir(db, data_dir) {
        orphaned_wav_sweep(db, &dir, data_dir);
        orphaned_enc_sweep(db, &dir, data_dir);
    }
    translation_wav_sweep_with_policy(&data_dir.join("translation"), None, active_translation_wav);
    capture_tmp_sweep(data_dir);
    orphaned_transcripts_sweep(db, data_dir);
    busy
}

/// Take this lock only on blocking workers, before any DB or artifact guard.
/// It protects scheduling, not data; a previous panic must not disable retries.
fn with_file_sweep_lock<T>(lock: Option<&std::sync::Mutex<()>>, sweep: impl FnOnce() -> T) -> T {
    let _guard = lock.map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
    sweep()
}

pub fn spawn_boot_file_sweeps(
    db: Arc<Database>,
    data_dir: PathBuf,
    sweep_lock: Arc<std::sync::Mutex<()>>,
    active_translation_wav: Option<Arc<std::sync::Mutex<Option<PathBuf>>>>,
) {
    tauri::async_runtime::spawn(spawn_boot_file_sweeps_with_retry_delay(
        db,
        data_dir,
        sweep_lock,
        active_translation_wav,
        tokio::time::sleep,
    ));
}

async fn spawn_boot_file_sweeps_with_retry_delay<F: std::future::Future<Output = ()>>(
    db: Arc<Database>,
    data_dir: PathBuf,
    sweep_lock: Arc<std::sync::Mutex<()>>,
    active_translation_wav: Option<Arc<std::sync::Mutex<Option<PathBuf>>>>,
    mut sleep: impl FnMut(Duration) -> F,
) {
    // Only the first pass scans directories. Retry contended encryption
    // without occupying a blocking worker or keeping any guard during sleep.
    for delay_secs in [0, 15, 30, 60] {
        if delay_secs != 0 {
            sleep(Duration::from_secs(delay_secs)).await;
        }
        let db = Arc::clone(&db);
        let data_dir = data_dir.clone();
        let lock = Arc::clone(&sweep_lock);
        let active_wav = active_translation_wav.clone();
        let result = tokio::task::spawn_blocking(move || {
            with_file_sweep_lock(Some(&lock), || {
                if delay_secs == 0 {
                    info!("boot file sweeps started");
                    let busy =
                        run_boot_file_sweeps_with_active_wav(&db, &data_dir, active_wav.as_deref());
                    info!(busy, "boot file sweeps completed");
                    busy
                } else {
                    encryption_pending_sweep(&db, &data_dir)
                }
            })
        })
        .await;
        match result {
            Ok(0) => return,
            Ok(_) => continue,
            Err(e) => {
                tracing::warn!(
                    error_kind = join_error_kind(&e),
                    "boot file sweep task failed"
                );
                return;
            }
        }
    }
    info!("boot encryption still busy; deferring to retention tick");
}

/// Async post-tick cleanup after a retention sweep permanently purges
/// recordings: evicts unsettled edit operations from the async
/// `EditCoordinator` registry (#28.1), clears any matching legacy
/// `pending_edit` (#6-MED-8), and pushes purged refs to the paired server
/// (#6-HIGH-4).
async fn post_retention_purge_cleanup(
    db: &Arc<Database>,
    edit_coordinator: Option<&Arc<crate::edit_coordinator::EditCoordinator>>,
    pending_edit: Option<&Arc<tokio::sync::Mutex<Option<crate::state::PendingEdit>>>>,
    http_client: Option<&Arc<reqwest::Client>>,
    purged_ids: Vec<Uuid>,
) {
    if purged_ids.is_empty() {
        return;
    }
    // #28.1: evict in-memory edit operations in the async registry for
    // permanently purged recordings so purged PHI is zeroized and exit
    // barriers cannot permanently deadlock.
    if let Some(co) = edit_coordinator {
        co.evict_purged_edit_operations(&purged_ids).await;
    }
    // #6-MED-8: clear legacy pending_edit if it matches a purged recording.
    if let Some(pe) = pending_edit {
        crate::state::clear_pending_edit_for_purged(pe, &purged_ids).await;
    }
    // #6-HIGH-4: best-effort push of purged refs to paired server so
    // auto-purges propagate promptly.
    if let Some(http) = http_client {
        crate::commands::content_sync::spawn_purged_push_if_paired(
            Arc::clone(db),
            Arc::clone(http),
            purged_ids,
        );
    }
}

/// Spawn the periodic sweeper: first tick 5 minutes after boot, then daily.
/// Machines that are powered off overnight (most clinician laptops) never
/// accumulate 24h of uptime, so sleeping a full day BEFORE the first tick
/// meant the retention sweep never fired on them at all; the short initial
/// delay catches every launch while keeping the daily cadence afterwards.
#[allow(clippy::too_many_arguments)]
pub fn spawn_retention_sweeper(
    db: Arc<Database>,
    data_dir: PathBuf,
    app_handle: Option<tauri::AppHandle>,
    edit_coordinator: Option<Arc<crate::edit_coordinator::EditCoordinator>>,
    pending_edit: Option<Arc<tokio::sync::Mutex<Option<crate::state::PendingEdit>>>>,
    http_client: Option<Arc<reqwest::Client>>,
    file_sweep_lock: Option<Arc<std::sync::Mutex<()>>>,
    active_translation_wav: Option<Arc<std::sync::Mutex<Option<PathBuf>>>>,
) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(300)).await;
        loop {
            tracing::info!("running tombstone sweeper");
            // The tick is SQLite + file shredding — blocking work. Run each
            // tick on the blocking pool, never on the async worker.
            let tick_db = Arc::clone(&db);
            let tick_dir = data_dir.clone();
            let tick_app = app_handle.clone();
            let tick_co = edit_coordinator.clone();
            let tick_lock = file_sweep_lock.clone();
            let tick_active_wav = active_translation_wav.clone();
            match tokio::task::spawn_blocking(move || {
                with_file_sweep_lock(tick_lock.as_deref(), || {
                    retention_sweep_tick_full(
                        &tick_db,
                        &tick_dir,
                        tick_app.as_ref(),
                        tick_co.as_deref(),
                        tick_active_wav.as_deref(),
                    )
                })
            })
            .await
            {
                Ok(outcome) => {
                    post_retention_purge_cleanup(
                        &db,
                        edit_coordinator.as_ref(),
                        pending_edit.as_ref(),
                        http_client.as_ref(),
                        outcome.purged_ids,
                    )
                    .await;
                }
                Err(e) => {
                    tracing::warn!(
                        error_kind = join_error_kind(&e),
                        "tombstone sweeper tick task failed"
                    );
                }
            }
            // Daily cadence between sweeps after the boot-time first tick
            // (the 30-day window dwarfs the interval).
            tokio::time::sleep(Duration::from_secs(86400)).await;
        }
    });
}

#[cfg(test)]
mod tests {

    /// Typed-queue helpers (Stage10 C2).
    fn queue_paths(queue: &[medical_db::cleanup_intent::CleanupIntent]) -> Vec<String> {
        queue.iter().map(|i| i.path.clone()).collect()
    }

    /// Seed the queue as a raw LEGACY path array (the pre-C2 on-disk
    /// shape a crash window or an older binary leaves behind).
    fn seed_legacy_queue(conn: &rusqlite::Connection, paths: &[&str]) {
        let json = serde_json::to_string(paths).expect("legacy json");
        conn.execute(
            "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_file_removals', ?1)",
            [&json],
        )
        .expect("seed legacy queue");
    }

    /// Seed a QUALIFIED typed file intent for a real on-disk file (the
    /// v2 shape the guarded preflight produces): pinned object identity
    /// + streaming hash + byte classification of the EXACT bound bytes.
    fn seed_qualified_file_intent(conn: &rusqlite::Connection, path: &std::path::Path) {
        use medical_db::cleanup_intent::{
            CleanupIntent, CleanupTarget, CryptoKind, FilePlatform, FileTarget,
        };
        use medical_db::file_identity::{ByteClass, PinnedFile};
        let mut pinned = PinnedFile::open(path).expect("pin fixture file");
        let identity = pinned.identity().expect("fixture identity");
        let (sha, len, class) = pinned.hash_and_classify().expect("fixture hash");
        let crypto_kind = match class {
            ByteClass::AeadCiphertext => CryptoKind::FinalizedAead,
            ByteClass::Plaintext => CryptoKind::LegacyPlaintext,
        };
        let intent = CleanupIntent {
            intent_id: CleanupIntent::mint_intent_id(),
            recording_id: None,
            path: path.to_string_lossy().into_owned(),
            generation: None,
            target: CleanupTarget::File(FileTarget {
                canonical_parent: pinned.canonical_parent().to_string_lossy().into_owned(),
                entry_name: pinned.entry_name().to_string(),
                platform: FilePlatform::current(),
                volume_id: identity.volume_id,
                file_id: identity.file_id,
                content_sha256: sha,
                content_len: len,
                crypto_kind,
            }),
            authorized_evidence: None,
        };
        let mut queue = ContentSyncRepo::get_pending_file_removals(conn).expect("queue read");
        queue.push(intent);
        ContentSyncRepo::set_pending_file_removals(conn, &queue).expect("seed qualified intent");
    }

    use super::*;
    use medical_core::types::recording::{ProcessingStatus, Recording};
    use medical_core::types::settings::AppConfig;
    use medical_db::audio_artifacts::EvidenceCategory;
    use medical_db::settings::SettingsRepo;
    use uuid::Uuid;

    #[test]
    fn boot_file_sweeps_recover_and_clean_without_mutating_deferred_wav() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xA7; 32]);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let db = Database::open_in_memory().unwrap();
        let recordings = crate::commands::resolve_recordings_dir(&db, root).unwrap();
        let pending = write_aged_wav(&recordings, "pending.wav");
        let orphan = write_aged_wav(&recordings, "orphan.wav");
        let queued = write_aged_wav(&recordings, "queued.wav");
        let deferred = write_aged_wav(&recordings, "deferred.wav");
        let original = std::fs::read(&deferred).unwrap();
        let purged_id = Uuid::new_v4();
        let stale = [
            recordings.join(format!("{}.enc", Uuid::new_v4())),
            root.join("translation/utterance-stale.wav"),
            root.join("capture-tmp/capture-stale.png"),
            root.join(format!("orphaned_transcripts/{purged_id}.enc")),
        ];
        for path in &stale {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"synthetic").unwrap();
            backdate(path);
        }
        let fresh = root.join("capture-tmp/capture-fresh.png");
        std::fs::write(&fresh, b"fresh").unwrap();
        {
            let conn = db.conn().unwrap();
            let rec = seed_days_old(&conn, 0, "pending.wav", pending.clone());
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                [rec.id.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO purged_recordings (id, purged_at) VALUES (?1, ?2)",
                [purged_id.to_string(), chrono::Utc::now().to_rfc3339()],
            )
            .unwrap();
            // An unbound legacy intent cannot authorize removal. It must still
            // exclude these bytes from orphan encryption (#6-HIGH-2).
            seed_legacy_queue(&conn, &[deferred.to_str().unwrap()]);
            seed_qualified_file_intent(&conn, &queued);
        }

        run_boot_file_sweeps(&db, root);

        let conn = db.conn().unwrap();
        assert!(
            RecordingsRepo::list_encryption_pending(&conn)
                .unwrap()
                .is_empty()
        );
        for path in [pending, orphan] {
            let encrypted = std::fs::read(path).unwrap();
            assert_eq!(
                medical_security::file_crypto::decrypt_bytes(&encrypted).unwrap(),
                original
            );
        }
        assert!(!queued.try_exists().unwrap());
        let remaining = ContentSyncRepo::get_pending_file_removals(&conn).unwrap();
        assert_eq!(queue_paths(&remaining), [deferred.to_str().unwrap()]);
        assert_eq!(std::fs::read(deferred).unwrap(), original);
        for path in stale {
            assert!(
                !path.try_exists().unwrap(),
                "stale fixture not removed: {path:?}"
            );
        }
        assert!(fresh.is_file());
    }

    #[test]
    fn file_sweep_lock_serializes_boot_and_retention_after_poison() {
        use std::sync::{Mutex, TryLockError, mpsc};

        let lock = Mutex::new(());
        let poisoned = std::panic::catch_unwind(|| {
            let _guard = lock.lock().unwrap();
            panic!("synthetic previous sweep failure");
        });
        assert!(poisoned.is_err() && lock.is_poisoned());
        let db = Database::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let (started, ready) = mpsc::channel();
        let (contended, observed) = mpsc::channel();
        std::thread::scope(|scope| {
            let tick_lock = &lock;
            let tick_db = &db;
            let dir = tmp.path();
            let tick = scope.spawn(move || {
                ready.recv_timeout(Duration::from_secs(5)).unwrap();
                // Prove contention before letting boot proceed, not by sleeping.
                assert!(matches!(
                    tick_lock.try_lock(),
                    Err(TryLockError::WouldBlock)
                ));
                contended.send(()).unwrap();
                with_file_sweep_lock(Some(tick_lock), || {
                    assert!(matches!(
                        tick_lock.try_lock(),
                        Err(TryLockError::WouldBlock)
                    ));
                    retention_sweep_tick(tick_db, dir, None);
                });
            });
            with_file_sweep_lock(Some(&lock), || {
                started.send(()).unwrap();
                observed.recv_timeout(Duration::from_secs(5)).unwrap();
                run_boot_file_sweeps(&db, dir);
            });
            tick.join().unwrap();
        });
    }

    /// Insert a recording whose `created_at` is `days` days in the past.
    /// The connection must be scoped and dropped by the caller before any
    /// sweep runs: the in-memory pool is `max_size=1`, so a second
    /// concurrent checkout (the sweep's own `db.conn()`) would block until
    /// timeout and the sweep would silently no-op.
    fn seed_days_old(
        conn: &rusqlite::Connection,
        days: i64,
        filename: &str,
        audio_path: std::path::PathBuf,
    ) -> Recording {
        let mut rec = Recording::new(filename, audio_path);
        rec.created_at = chrono::Utc::now() - chrono::TimeDelta::days(days);
        RecordingsRepo::insert(conn, &rec).expect("insert fixture recording");
        rec
    }

    fn set_retention_days(conn: &rusqlite::Connection, days: Option<u32>) {
        let mut cfg = AppConfig::default();
        cfg.retention_days = days;
        SettingsRepo::save_config(conn, &cfg).expect("save config");
    }

    fn deleted_at_raw(conn: &rusqlite::Connection, id: Uuid) -> Option<String> {
        conn.query_row(
            "SELECT deleted_at FROM recordings WHERE id = ?1",
            [id.to_string()],
            |row| row.get::<_, Option<String>>(0),
        )
        .expect("query deleted_at")
    }

    fn row_exists(conn: &rusqlite::Connection, id: Uuid) -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM recordings WHERE id = ?1",
            [id.to_string()],
            |row| row.get::<_, i64>(0),
        )
        .expect("count rows")
            > 0
    }

    /// Seed an AGED tombstone (deleted_at `days` ago) on a still-visible
    /// row with a single raw UPDATE — the same statement shape
    /// `soft_delete` uses. Updating `deleted_at` again AFTER soft_delete
    /// would fire the FTS trigger against an already de-indexed row and
    /// fail with SQLITE_CORRUPT.
    fn seed_aged_tombstone(conn: &rusqlite::Connection, rec: &Recording, days: i64) {
        let past = (chrono::Utc::now() - chrono::TimeDelta::days(days))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        conn.execute(
            "UPDATE recordings SET deleted_at = ?1, updated_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            rusqlite::params![past, rec.id.to_string()],
        )
        .expect("seed aged tombstone");
    }

    /// INVERTED (trash-restore D7): the purge now runs on EVERY machine.
    /// A client tick purges aged tombstones — row gone, audio file
    /// removed, ledger entry written — while the retention phase still
    /// only TRASHES old visible recordings (a just-trashed row is not yet
    /// purge-eligible, so it survives as a row).
    #[test]
    fn retention_sweep_client_purges_aged_tombstones_and_trashes_old_visible() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tombstone_audio = tmp.path().join("aged-tombstone.wav");
        std::fs::write(&tombstone_audio, b"RIFF fake wav bytes").expect("write audio");

        let db = Database::open_in_memory().expect("db");
        let (aged, old, fresh) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, Some(90));
            let aged = seed_days_old(&conn, 100, "aged.wav", tombstone_audio.clone());
            let old = seed_days_old(&conn, 100, "old-visit.wav", "/audio/old.wav".into());
            let fresh = seed_days_old(&conn, 10, "fresh-visit.wav", "/audio/fresh.wav".into());
            seed_aged_tombstone(&conn, &aged, 40);
            (aged, old, fresh)
        };

        // Client tick — no server anywhere; the purge runs regardless.
        retention_sweep_tick(&db, tmp.path(), None);

        let conn = db.conn().expect("conn");
        assert!(
            !row_exists(&conn, aged.id),
            "aged tombstone purged on a client"
        );
        assert!(
            !tombstone_audio.exists(),
            "audio file removed with the purged row"
        );
        let ledger_at: Option<String> = conn
            .query_row(
                "SELECT purged_at FROM purged_recordings WHERE id = ?1",
                [aged.id.to_string()],
                |row| row.get(0),
            )
            .expect("query ledger");
        assert!(ledger_at.is_some(), "client purge writes the ledger");
        assert!(
            deleted_at_raw(&conn, old.id).is_some(),
            "old visible recording trashed by the retention phase"
        );
        assert!(
            row_exists(&conn, old.id),
            "a just-trashed row is not purge-eligible — it survives"
        );
        assert!(
            deleted_at_raw(&conn, fresh.id).is_none(),
            "fresh recording untouched"
        );
    }

    #[test]
    fn retention_sweep_server_purges_old_tombstones_and_audio() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio_path = tmp.path().join("purged-visit.wav");
        std::fs::write(&audio_path, b"RIFF fake wav bytes").expect("write audio");

        let db = Database::open_in_memory().expect("db");
        let (rec, visible) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None); // phase 2 disabled; phase 1 only
            let rec = seed_days_old(&conn, 100, "purged-visit.wav", audio_path.clone());
            let visible = seed_days_old(&conn, 100, "kept-visit.wav", "/audio/kept.wav".into());
            seed_aged_tombstone(&conn, &rec, 40);
            (rec, visible)
        };

        retention_sweep_tick(&db, tmp.path(), None);

        let conn = db.conn().expect("conn");
        assert!(!row_exists(&conn, rec.id), "old tombstone purged");
        assert!(
            !audio_path.exists(),
            "audio file removed with the purged row"
        );
        assert!(row_exists(&conn, visible.id), "visible row kept");
        // The purge was ledgered so a stale peer copy can't resurrect it;
        // the kept visible row must NOT be ledgered.
        let ledger_at: Option<String> = conn
            .query_row(
                "SELECT purged_at FROM purged_recordings WHERE id = ?1",
                [rec.id.to_string()],
                |row| row.get(0),
            )
            .expect("query ledger");
        assert!(ledger_at.is_some(), "server purge must write the ledger");
        let ledgered_visible: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                [visible.id.to_string()],
                |row| row.get(0),
            )
            .expect("count ledger for kept row");
        assert_eq!(ledgered_visible, 0, "kept rows are never ledgered");
    }

    /// PURGE-FIRST race (trash-restore D7, Codie gate 1): a restore
    /// landing between the sweeper's listing and its purge must leave the
    /// row ACTIVE with its audio file intact on disk. Drives the exact
    /// production sequence: the stale candidate listing from
    /// `list_soft_deleted_older_than`, a restore, then
    /// `purge_tombstone_batch` on the stale listing.
    #[test]
    fn restore_between_listing_and_purge_leaves_row_active_with_audio() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio_path = tmp.path().join("raced-visit.wav");
        std::fs::write(&audio_path, b"RIFF fake wav bytes").expect("write audio");

        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let rec = seed_days_old(&conn, 100, "raced-visit.wav", audio_path.clone());
            seed_aged_tombstone(&conn, &rec, 40);
            rec
        };

        // The sweeper's listing runs FIRST…
        let stale_listing = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_older_than(&conn, 30, chrono::Utc::now())
                .expect("list candidates")
        };
        assert_eq!(stale_listing.len(), 1, "fixture: one purge candidate");

        // …then the user's restore lands inside the race window…
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::restore(&conn, &rec.id).expect("restore lands mid-sweep");
        }

        // …and the purge proceeds with the STALE listing.
        let confirmed = {
            let conn = db.conn().expect("conn");
            purge_tombstone_batch(&conn, &stale_listing, 30, tmp.path())
        };

        assert!(confirmed.is_empty(), "the restored row is not purged");
        let conn = db.conn().expect("conn");
        assert!(row_exists(&conn, rec.id), "row survived");
        assert!(
            deleted_at_raw(&conn, rec.id).is_none(),
            "row is ACTIVE, not trashed"
        );
        assert!(
            audio_path.exists(),
            "restored row's audio must still be on disk"
        );
        let ledgered: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                [rec.id.to_string()],
                |row| row.get(0),
            )
            .expect("count ledger");
        assert_eq!(
            ledgered, 0,
            "no ledger entry for a row that was never purged"
        );
    }

    #[test]
    fn stale_listing_preserves_redeleted_or_encrypting_rows_and_audio() {
        // Stage10 C2 preflight full-AEAD-verifies FE1-prefixed candidates
        // (decrypt_bytes derives its key from the keychain). Install the
        // synthetic key so this test is self-contained instead of relying
        // on another test having installed a global provider (order
        // dependence); AEAD still fails on junk under any key, so every
        // assertion below is unchanged.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCCu8; 32]);
        for encrypting in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let audio = tmp.path().join("synthetic.wav");
            std::fs::write(&audio, b"FE1 synthetic ciphertext").unwrap();
            let db = Database::open_in_memory().unwrap();
            let conn = db.conn().unwrap();
            let rec = seed_days_old(&conn, 100, "synthetic.wav", audio.clone());
            seed_aged_tombstone(&conn, &rec, 40);
            let stale = RecordingsRepo::list_soft_deleted_older_than(&conn, 30, chrono::Utc::now())
                .unwrap();
            assert_eq!(stale.len(), 1);
            RecordingsRepo::restore(&conn, &rec.id).unwrap();
            if encrypting {
                conn.execute(
                    "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                    [rec.id.to_string()],
                )
                .unwrap();
                seed_aged_tombstone(&conn, &rec, 40);
            } else {
                RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
            }
            assert!(purge_tombstone_batch(&conn, &stale, 30, tmp.path()).is_empty());
            assert!(row_exists(&conn, rec.id));
            assert!(audio.exists());
            let ledger: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                    [rec.id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(ledger, 0);
        }
    }

    #[test]
    fn configured_trash_windows_and_fail_closed_defaults_drive_purge() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (json, effective) in [
            (r#"{"trash_retention_days":2}"#, 2),
            (r#"{"trash_retention_days":7}"#, 7),
            (r#"{"trash_retention_days":14}"#, 14),
            (r#"{"trash_retention_days":21}"#, 21),
            (r#"{"trash_retention_days":30}"#, 30),
            (r#"{}"#, 30),
            (r#"{"trash_retention_days":null}"#, 30),
            (r#"{"trash_retention_days":0}"#, 30),
            (r#"{"trash_retention_days":8}"#, 30),
        ] {
            let db = Database::open_in_memory().unwrap();
            let (expired, protected) = {
                let conn = db.conn().unwrap();
                SettingsRepo::set(&conn, "app_config", json).unwrap();
                let expired = seed_days_old(&conn, 100, "expired.wav", "".into());
                let protected = seed_days_old(&conn, 100, "protected.wav", "".into());
                seed_aged_tombstone(&conn, &expired, effective + 1);
                seed_aged_tombstone(&conn, &protected, effective - 1);
                (expired, protected)
            };
            retention_sweep_tick(&db, tmp.path(), None);
            let conn = db.conn().unwrap();
            assert!(!row_exists(&conn, expired.id), "expired with {json}");
            assert!(row_exists(&conn, protected.id), "protected with {json}");
        }
    }

    #[test]
    fn retention_sweep_without_window_trashes_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        let old = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_days_old(&conn, 400, "ancient-visit.wav", "/audio/ancient.wav".into())
        };

        retention_sweep_tick(&db, tmp.path(), None);

        let conn = db.conn().expect("conn");
        assert!(
            deleted_at_raw(&conn, old.id).is_none(),
            "no retention window configured — nothing trashed"
        );
    }

    #[test]
    fn stuck_processing_recording_is_marked_failed() {
        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = seed_days_old(&conn, 0, "stuck.wav", "/audio/stuck.wav".into());
            // Seed a Processing status directly into the JSON column (the
            // same shape `fail_stuck_processing` matches on).
            let status_json = serde_json::to_string(&ProcessingStatus::Processing {
                started_at: chrono::Utc::now(),
            })
            .expect("serialize status");
            conn.execute(
                "UPDATE recordings SET processing_status = ?1 WHERE id = ?2",
                rusqlite::params![status_json, rec.id.to_string()],
            )
            .expect("set Processing");
            rec
        };

        fail_stuck_processing_sweep(&db);

        let conn = db.conn().expect("conn");
        let after = RecordingsRepo::get_by_id(&conn, &rec.id).expect("reload");
        assert!(
            matches!(after.status, ProcessingStatus::Failed { .. }),
            "stuck recording flipped to Failed, got {:?}",
            after.status
        );
    }

    fn publish_fixture_binding(
        conn: &medical_db::Connection,
        rec: &Recording,
        category: EvidenceCategory,
    ) -> String {
        use medical_db::audio_artifacts::{AudioObligation, AudioPlacement};
        let reservation = AudioArtifactsRepo::reserve(
            conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            category,
            None,
        )
        .unwrap();
        AudioArtifactsRepo::publish_binding(
            conn,
            &rec.id,
            &rec.audio_path,
            Some(rec.audio_path.metadata().unwrap().len()),
            &reservation.generation,
            category,
            None,
        )
        .unwrap()
    }

    #[test]
    fn orphaned_enc_sweep_preserves_sync_adoption_after_snapshot() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xA6; 32]);
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        let path = tmp.path().join(format!("{id}.enc"));
        let bytes =
            medical_security::file_crypto::encrypt_bytes_in_memory(b"synthetic audio").unwrap();
        std::fs::write(&path, &bytes).unwrap();
        backdate(&path);
        let modified = path.metadata().unwrap().modified().unwrap();
        let mut adopted = None;
        orphaned_enc_sweep_with_hook(&db, tmp.path(), tmp.path(), || {
            let _mutation =
                try_acquire_artifact_guard(tmp.path(), ArtifactAccess::Mutation).unwrap();
            let conn = db.conn().unwrap();
            let mut rec = Recording::new("sync.wav", path.clone());
            rec.id = id;
            RecordingsRepo::insert(&conn, &rec).unwrap();
            let generation = publish_fixture_binding(&conn, &rec, EvidenceCategory::Download);
            assert!(crate::commands::audio::verify_and_finalize_local(
                &conn,
                id,
                &path,
                &generation,
                EvidenceCategory::Download,
            ));
            adopted = AudioArtifactsRepo::state(&conn, &id).unwrap();
        });
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
        let conn = db.conn().unwrap();
        let state = AudioArtifactsRepo::state(&conn, &id).unwrap().unwrap();
        assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
        assert_eq!(Some(state), adopted);
        assert_eq!(
            RecordingsRepo::get_by_id(&conn, &id).unwrap().audio_path,
            path
        );
    }

    #[test]
    fn orphaned_enc_sweep_preserves_file_on_recheck_error() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let path = tmp.path().join(format!("{}.enc", Uuid::new_v4()));
        std::fs::write(&path, b"synthetic").unwrap();
        backdate(&path);
        orphaned_enc_sweep_with_hook(&db, tmp.path(), tmp.path(), || {
            db.conn()
                .unwrap()
                .execute_batch("ALTER TABLE recordings RENAME TO unavailable")
                .unwrap();
        });
        assert_eq!(std::fs::read(path).unwrap(), b"synthetic");
    }

    fn pending_capture(db: &Database, dir: &Path) -> (Recording, Vec<u8>) {
        let recordings = crate::commands::resolve_recordings_dir(db, dir).unwrap();
        let path = write_aged_wav(&recordings, "pending.wav");
        let original = std::fs::read(&path).unwrap();
        let conn = db.conn().unwrap();
        let rec = seed_days_old(&conn, 0, "pending.wav", path);
        conn.execute(
            "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
            [rec.id.to_string()],
        )
        .unwrap();
        publish_fixture_binding(&conn, &rec, EvidenceCategory::LocalCapture);
        (rec, original)
    }

    fn assert_deferred(db: &Database, rec: &Recording, original: &[u8]) {
        let conn = db.conn().unwrap();
        assert_eq!(
            RecordingsRepo::list_encryption_pending(&conn).unwrap(),
            [(rec.id, rec.audio_path.clone())]
        );
        assert_eq!(
            AudioArtifactsRepo::state(&conn, &rec.id)
                .unwrap()
                .unwrap()
                .lifecycle,
            AudioLifecycle::Pending
        );
        assert_eq!(std::fs::read(&rec.audio_path).unwrap(), original);
    }

    fn assert_recovered(db: &Database, rec: &Recording, original: &[u8]) {
        use sha2::{Digest, Sha256};
        let bytes = std::fs::read(&rec.audio_path).unwrap();
        assert_eq!(
            medical_security::file_crypto::decrypt_bytes(&bytes).unwrap(),
            original
        );
        let conn = db.conn().unwrap();
        let state = AudioArtifactsRepo::state(&conn, &rec.id).unwrap().unwrap();
        assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
        assert_eq!(state.ciphertext_len, Some(bytes.len() as u64));
        assert_eq!(
            state.ciphertext_sha256,
            Some(hex::encode(Sha256::digest(&bytes)))
        );
        assert!(
            RecordingsRepo::list_encryption_pending(&conn)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn boot_retry_encrypts_after_capture_release_without_holding_sweep_lock() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xAA; 32]);
        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (rec, original) = pending_capture(&db, tmp.path());
        let mut capture =
            Some(try_acquire_artifact_guard(tmp.path(), ArtifactAccess::Capture).unwrap());
        let lock = Arc::new(std::sync::Mutex::new(()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(spawn_boot_file_sweeps_with_retry_delay(
            Arc::clone(&db),
            tmp.path().to_owned(),
            Arc::clone(&lock),
            None,
            |delay| {
                // The injected timer is the exact boundary after the first worker joins.
                assert_eq!(delay, Duration::from_secs(15));
                assert!(lock.try_lock().is_ok());
                assert_deferred(&db, &rec, &original);
                drop(capture.take().unwrap());
                tokio::time::sleep(Duration::from_millis(1))
            },
        ));
        assert!(capture.is_none());
        assert_recovered(&db, &rec, &original);
    }

    #[test]
    fn retention_retries_busy_boot_encryption_before_policy_load() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xA5; 32]);
        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (rec, original) = pending_capture(&db, tmp.path());
        let capture = try_acquire_artifact_guard(tmp.path(), ArtifactAccess::Capture).unwrap();
        let mut delays = Vec::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(spawn_boot_file_sweeps_with_retry_delay(
            Arc::clone(&db),
            tmp.path().to_owned(),
            Arc::default(),
            None,
            |delay| {
                delays.push(delay.as_secs());
                assert!(delays.len() <= 3);
                std::future::ready(())
            },
        ));
        assert_eq!(delays, [15, 30, 60]);
        assert_deferred(&db, &rec, &original);
        drop(capture);
        db.conn()
            .unwrap()
            .execute_batch("DROP TABLE settings")
            .unwrap();
        retention_sweep_tick(&db, tmp.path(), None);
        assert_recovered(&db, &rec, &original);
    }

    #[test]
    fn encryption_sweep_magic_only_ciphertext_cannot_clear_flag() {
        // Own keychain isolation (Stage08 C1/L7 — test-only determinism):
        // `encryption_pending_sweep` reaches `decrypt_bytes` whenever the
        // artifact looks encrypted (FE1 magic), which requires a provider.
        // Without a guard this test only passed when a CONCURRENT test's
        // KeychainMockGuard happened to cover the read window — a race,
        // not a guarantee. With the fixed synthetic key the AEAD
        // verification still fails on magic-only junk (any key fails),
        // so the assertion below is unchanged.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xAAu8; 32]);
        let tmp = tempfile::tempdir().expect("tempdir");
        // FE1 magic + junk: `is_encrypted` only inspects the prefix, but
        // Stage02 B1a requires FULL AEAD verification before the flag
        // clears — magic alone must NOT certify the artifact.
        let audio_path = tmp.path().join("already-enc.wav");
        std::fs::write(&audio_path, b"FE1\x00\x01\x02ciphertext-bytes").expect("write fake enc");

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            let rec = seed_days_old(&conn, 0, "pending.wav", audio_path.clone());
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                rusqlite::params![rec.id.to_string()],
            )
            .expect("flag pending");
        }

        encryption_pending_sweep(&db, tmp.path());

        let conn = db.conn().expect("conn");
        let pending = RecordingsRepo::list_encryption_pending(&conn).expect("list pending");
        assert_eq!(
            pending.len(),
            1,
            "magic-only ciphertext failed full AEAD verification; the flag MUST stay set"
        );
        // The bytes are untouched (no re-encrypt corruption either).
        assert_eq!(
            std::fs::read(&audio_path).expect("read back"),
            b"FE1\x00\x01\x02ciphertext-bytes",
            "unverifiable ciphertext is never re-encrypted"
        );
    }

    /// Build a WAV fixture with a backdated mtime so the age guard lets
    /// the sweep see it.
    fn write_aged_wav(dir: &Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"RIFF fake plaintext wav bytes").expect("write wav");
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let times = std::fs::FileTimes::new().set_modified(past);
        std::fs::set_times(&path, times).expect("backdate mtime");
        path
    }

    // Mid-recording crash: the WAV exists, no DB row does — the file is
    // plaintext PHI invisible to encryption_pending_sweep (which only
    // enumerates flagged rows).
    //
    // The encryption assertion is conditional on crypto being AVAILABLE:
    // headless CI has no OS keyring, so `encrypt_file_in_place` fails with
    // a keychain error and the sweep (best-effort by design, like
    // encryption_pending_sweep in the same environment) leaves the file
    // plaintext. There we assert the weaker invariant — the sweep ran
    // without panicking and didn't delete or corrupt the orphan.
    #[test]
    fn orphaned_wav_sweep_encrypts_rowless_wavs() {
        // Keychain isolation: RAII guard with a synthetic key —
        // `encrypt_file_in_place` inside the sweep resolves through the
        // global mock on any thread, never the OS keychain. Pairing: the
        // DB is in-memory, the orphan WAV is a tempdir fixture.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xBBu8; 32]);

        let tmp = tempfile::tempdir().expect("tempdir");
        let orphan = write_aged_wav(tmp.path(), "crash-mid-recording.wav");

        let db = Database::open_in_memory().expect("db");

        // Crypto is always available via the synthetic provider — no need
        // for the probe-and-bail fallback.
        orphaned_wav_sweep(&db, tmp.path(), tmp.path());

        assert!(
            medical_security::file_crypto::is_encrypted(&orphan),
            "row-less WAV must be encrypted at rest"
        );
    }

    #[test]
    fn orphaned_wav_sweep_leaves_known_and_fresh_files_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Known: a row references this file (encryption_pending_sweep owns it).
        let known = tmp.path().join("has-row.wav");
        std::fs::write(&known, b"RIFF plaintext but owned").expect("write known");

        // Fresh: modified "just now" — could be an in-progress capture.
        let fresh = tmp.path().join("in-progress.wav");
        std::fs::write(&fresh, b"RIFF possibly still recording").expect("write fresh");

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            seed_days_old(&conn, 0, "has-row.wav", known.clone());
        }

        orphaned_wav_sweep(&db, tmp.path(), tmp.path());

        assert!(
            !medical_security::file_crypto::is_encrypted(&known),
            "row-backed WAV is the pending-sweep's business, not ours"
        );
        assert!(
            !medical_security::file_crypto::is_encrypted(&fresh),
            "recently-modified WAV may be an active capture — skip it"
        );
    }

    #[test]
    fn translation_wav_sweep_deletes_stale_utterances_only() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Stale utterance (mtime an hour old) — crash leftover, delete it.
        let stale = write_aged_wav(tmp.path(), "utterance-deadbeef.wav");
        // Fresh utterance — could belong to an in-progress capture after a
        // very fast restart; must survive.
        let fresh = tmp.path().join("utterance-live.wav");
        std::fs::write(&fresh, b"RIFF in flight").expect("write fresh");
        // Aged file that is NOT one of ours — never touch it.
        let foreign = write_aged_wav(tmp.path(), "user-notes.wav");

        translation_wav_sweep(tmp.path());

        assert!(!stale.exists(), "stale utterance WAV must be deleted");
        assert!(fresh.exists(), "fresh utterance WAV must be kept");
        assert!(
            foreign.exists(),
            "non-utterance files must never be touched"
        );

        // Missing directory is a no-op, not an error (nothing ever captured).
        translation_wav_sweep(&tmp.path().join("does-not-exist"));
    }

    #[test]
    fn boot_and_retention_sweeps_shred_recent_crash_utterances_while_preserving_active_capture() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        let tr_dir = tmp.path().join("translation");
        std::fs::create_dir_all(&tr_dir).expect("create translation dir");

        // Fresh (0 s old) crash leftover + live active capture.
        let crashed = tr_dir.join("utterance-crashed.wav");
        let active = tr_dir.join("utterance-active.wav");
        let foreign = tr_dir.join("notes.wav");
        std::fs::write(&crashed, b"RIFF crashed phi").expect("write crashed");
        std::fs::write(&active, b"RIFF live capture").expect("write active");
        std::fs::write(&foreign, b"RIFF foreign").expect("write foreign");

        let active_slot = std::sync::Mutex::new(Some(active.clone()));

        // Boot sweep shreds even a brand-new crash leftover immediately, while
        // keeping the live capture and foreign files intact.
        run_boot_file_sweeps_with_active_wav(&db, tmp.path(), Some(&active_slot));
        assert!(
            !crashed.exists(),
            "recent crash leftover must be shredded on boot without a 10-minute blind spot"
        );
        assert!(active.exists(), "active capture WAV must be preserved");
        assert!(foreign.exists(), "foreign files must never be touched");

        // Periodic retention tick also shreds any later orphaned utterance WAV
        // while still protecting the active capture.
        let later_orphan = tr_dir.join("utterance-later-orphan.wav");
        std::fs::write(&later_orphan, b"RIFF later orphan").expect("write later orphan");
        retention_sweep_tick_full::<tauri::Wry>(&db, tmp.path(), None, None, Some(&active_slot));
        assert!(
            !later_orphan.exists(),
            "periodic retention sweep must shred orphaned translation WAVs in-session"
        );
        assert!(active.exists(), "active capture WAV must still survive");

        // Once the capture finishes (slot cleared), the next sweep cleans it if
        // anything was left behind.
        *active_slot.lock().unwrap() = None;
        retention_sweep_tick_full::<tauri::Wry>(&db, tmp.path(), None, None, Some(&active_slot));
        assert!(!active.exists(), "unowned utterance WAV must be shredded");
    }

    /// Screenshot-OCR capture leftovers (macOS is the one platform where
    /// pixels transit disk): aged `capture-*.png` files are shredded, fresh
    /// ones (possible in-flight selection) and foreign files are kept.
    #[test]
    fn capture_tmp_sweep_shreds_stale_capture_pngs_only() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Stale capture (mtime an hour old) — crash/timeout leftover.
        let stale = tmp.path().join("capture-tmp").join("capture-deadbeef.png");
        std::fs::create_dir_all(stale.parent().unwrap()).expect("capture dir");
        std::fs::write(&stale, b"\x89PNG pixels").expect("write stale capture");
        backdate(&stale);
        // Fresh capture — an in-flight selection may hold it.
        let fresh = stale.parent().unwrap().join("capture-live.png");
        std::fs::write(&fresh, b"\x89PNG in flight").expect("write fresh");
        // Aged but NOT one of ours — never touch it.
        let foreign = stale.parent().unwrap().join("user-screenshot.png");
        std::fs::write(&foreign, b"\x89PNG user file").expect("write foreign");
        backdate(&foreign);

        capture_tmp_sweep(tmp.path());

        assert!(!stale.exists(), "stale capture PNG must be shredded");
        assert!(fresh.exists(), "fresh capture may be in flight — kept");
        assert!(
            foreign.exists(),
            "non-capture files are never ours to delete"
        );

        // Missing directory is a no-op, not an error (macOS-only feature;
        // other platforms never create it).
        capture_tmp_sweep(&tmp.path().join("nowhere"));
    }

    /// Backdate a file's mtime by an hour so the age guards let the sweeps
    /// see it (shared fixture helper for the newer sweeps).
    fn backdate(path: &Path) {
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let times = std::fs::FileTimes::new().set_modified(past);
        std::fs::set_times(path, times).expect("backdate mtime");
    }

    /// A purge whose audio removal FAILS (here: the path is a directory, so
    /// unlink errors with something other than NotFound) must enqueue the
    /// path for retry — the row is already gone, so the queue is the only
    /// thing that can ever finish the deletion.
    #[test]
    fn purge_removal_failure_queues_path_and_retry_sweep_completes_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // A directory where the audio file should be: remove_file fails
        // (EISDIR-class), never NotFound.
        let stubborn = tmp.path().join("locked-visit.wav");
        std::fs::create_dir(&stubborn).expect("create dir-as-audio-path");

        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let rec = seed_days_old(&conn, 100, "locked.wav", stubborn.clone());
            seed_aged_tombstone(&conn, &rec, 40);
            rec
        };

        // First tick: row purged, removal fails, path enqueued.
        retention_sweep_tick(&db, tmp.path(), None);
        {
            let conn = db.conn().expect("conn");
            assert!(
                !row_exists(&conn, rec.id),
                "row purged despite file failure"
            );
        }
        let queue = {
            let conn = db.conn().expect("conn");
            ContentSyncRepo::get_pending_file_removals(&conn).expect("queue read")
        };
        assert_eq!(
            queue_paths(&queue),
            vec![stubborn.to_string_lossy().into_owned()],
            "failed removal path must be queued for retry"
        );
        assert!(stubborn.exists(), "the stubborn path itself is untouched");

        // Retry while still failing: the path stays queued.
        {
            let conn = db.conn().expect("conn");
            pending_file_removals_sweep(&conn, tmp.path());
            let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue read");
            assert_eq!(queue.len(), 1, "still-failing removal stays queued");
        }

        // Obstacle removed (e.g. the lock released / user cleared it): the
        // next retry sweep finishes the job and empties the queue.
        std::fs::remove_dir(&stubborn).expect("clear the obstacle");
        {
            let conn = db.conn().expect("conn");
            pending_file_removals_sweep(&conn, tmp.path());
            let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue read");
            assert!(queue.is_empty(), "completed removal leaves the queue");
        }
    }

    /// The retry sweep drops a path on success AND on NotFound (cleaned up
    /// by other means) — only real errors keep it. The present file is a
    /// QUALIFIED typed intent (the v2 shape the guarded preflight
    /// produces); a legacy unbound-present entry is NEVER destroyed (its
    /// honest hold is covered by
    /// `pending_removals_legacy_unbound_present_is_held_not_destroyed`).
    #[test]
    fn pending_file_removals_sweep_removes_files_and_drops_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("queued-visit.wav");
        std::fs::write(&file, b"RIFF queued").expect("write file");
        let missing = tmp.path().join("already-gone.wav");

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            seed_qualified_file_intent(&conn, &file);
            seed_legacy_queue_extra(&conn, &[&missing.to_string_lossy()]);
            pending_file_removals_sweep(&conn, tmp.path());

            assert!(!file.exists(), "queued file must be removed");
            let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue read");
            assert!(
                queue.is_empty(),
                "success and NotFound both drop their paths"
            );
        }
    }

    /// Seed ADDITIONAL legacy path-only entries alongside whatever the
    /// queue already holds (merging, not replacing, typed entries).
    fn seed_legacy_queue_extra(conn: &rusqlite::Connection, paths: &[&str]) {
        let mut queue = ContentSyncRepo::get_pending_file_removals(conn).expect("queue read");
        for path in paths {
            queue.push(medical_db::cleanup_intent::CleanupIntent {
                intent_id: medical_db::cleanup_intent::CleanupIntent::legacy_intent_id(path),
                recording_id: None,
                path: path.to_string(),
                generation: None,
                target: medical_db::cleanup_intent::CleanupTarget::Unbound,
                authorized_evidence: None,
            });
        }
        ContentSyncRepo::set_pending_file_removals(conn, &queue).expect("seed legacy extra");
    }

    #[test]
    fn orphaned_enc_sweep_fails_closed_on_id_query_failure() {
        for broken_id in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let artifact = tmp.path().join(format!("{}.enc", Uuid::new_v4()));
            std::fs::write(&artifact, b"FE1 synthetic").unwrap();
            backdate(&artifact);
            let db = Database::open_in_memory().unwrap();
            {
                let conn = db.conn().unwrap();
                conn.execute_batch("ALTER TABLE recordings RENAME TO original_recordings;")
                    .unwrap();
                if broken_id {
                    // Preparing succeeds, but decoding ownership fails.
                    conn.execute_batch("CREATE TABLE recordings (id BLOB, audio_path TEXT); INSERT INTO recordings VALUES (X'ff', '');").unwrap();
                } else {
                    // audio_path query succeeds, preparing the id query fails.
                    conn.execute_batch("CREATE TABLE recordings (audio_path TEXT);")
                        .unwrap();
                }
            }
            orphaned_enc_sweep(&db, tmp.path(), tmp.path());
            assert!(
                artifact.exists(),
                "uncertain ownership must never authorize unlink"
            );
        }
    }

    #[test]
    fn pending_removals_retry_even_when_policy_read_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("queued.wav");
        std::fs::write(&audio, b"FE1 synthetic").unwrap();
        let db = Database::open_in_memory().unwrap();
        {
            let conn = db.conn().unwrap();
            seed_qualified_file_intent(&conn, &audio);
            // The queue uses a separate table; only policy reads fail.
            conn.execute_batch("DROP TABLE settings;").unwrap();
        }
        retention_sweep_tick(&db, tmp.path(), None);
        assert!(!audio.exists());
        let conn = db.conn().unwrap();
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .unwrap()
                .is_empty()
        );
    }

    /// Stage10 C2 contract: a LEGACY unbound-present entry (a pre-v2
    /// path-only obligation whose file still exists) is HELD — durable,
    /// visible, never destroyed and never blessed with today's file
    /// identity. No false completion, no destructive shortcut.
    #[test]
    fn pending_removals_legacy_unbound_present_is_held_not_destroyed() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("legacy-held.wav");
        std::fs::write(&audio, b"RIFF legacy hold").unwrap();
        let db = Database::open_in_memory().unwrap();
        {
            let conn = db.conn().unwrap();
            seed_legacy_queue(&conn, &[&audio.to_string_lossy()]);
            pending_file_removals_sweep(&conn, tmp.path());
            assert!(
                audio.exists(),
                "legacy unbound-present file is never destroyed"
            );
            let queue = ContentSyncRepo::get_pending_file_removals(&conn).unwrap();
            assert_eq!(queue.len(), 1, "the obligation stays durable and visible");
            assert_eq!(
                queue[0].target,
                medical_db::cleanup_intent::CleanupTarget::Unbound
            );
        }
        // Once the file is gone by other means, the same sweep settles it.
        std::fs::remove_file(&audio).unwrap();
        {
            let conn = db.conn().unwrap();
            pending_file_removals_sweep(&conn, tmp.path());
            assert!(
                ContentSyncRepo::get_pending_file_removals(&conn)
                    .unwrap()
                    .is_empty(),
                "absent legacy obligation settles idempotently"
            );
        }
    }

    /// N1 semantic anchor (Stage10 fixed behavior): a queued LEGACY
    /// path-only obligation has NO object identity, so a REPLACEMENT
    /// object at the same locator — installed after the original was
    /// already removed, with no surviving owner row — must SURVIVE the
    /// retry sweep. The Stage09 path-only drainer unlinked whatever
    /// occupied the queued path (replacement audio lost); the Stage10
    /// drain holds the unbound obligation blocked instead. This is the
    /// fixed-GREEN twin of the baseline-RED control run on the frozen
    /// Stage09 bytes (ops/stage10/controls).
    #[test]
    fn n1_replacement_at_legacy_queued_path_survives() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio = tmp.path().join("n1-replacement.wav");
        std::fs::write(&audio, b"RIFF n1 authorized original").expect("write");
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        seed_legacy_queue(&conn, &[&audio.to_string_lossy()]);
        // The authorized original is gone by other means; a REPLACEMENT
        // object (different bytes, no owner row) occupies the locator.
        std::fs::remove_file(&audio).unwrap();
        std::fs::write(&audio, b"RIFF N1 REPLACEMENT BYTES").expect("replacement");
        pending_file_removals_sweep(&conn, tmp.path());
        assert!(
            audio.exists(),
            "N1: replacement at a legacy queued path must survive — path alone is no destructive authority"
        );
        assert_eq!(
            std::fs::read(&audio).unwrap(),
            b"RIFF N1 REPLACEMENT BYTES",
            "N1: replacement bytes intact"
        );
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).unwrap();
        assert_eq!(
            queue.len(),
            1,
            "N1: the unresolved obligation stays durable and visible"
        );
    }

    /// Rowless `.enc` sync artifacts are deleted; row-backed, fresh,
    /// non-UUID-named, and non-`.enc` files are never touched.
    #[test]
    fn orphaned_enc_sweep_deletes_only_aged_rowless_uuid_enc() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Aged + rowless + UUID stem — the crash-leftover this sweep exists
        // for.
        let orphan = tmp.path().join(format!("{}.enc", Uuid::new_v4()));
        std::fs::write(&orphan, b"FE1\x00\x01ciphertext").expect("write orphan");
        backdate(&orphan);

        // Row-backed: a row's audio_path references it — kept (its row's
        // 30-day purge owns it, live or trashed).
        let owned = tmp.path().join(format!("{}.enc", Uuid::new_v4()));
        std::fs::write(&owned, b"FE1\x00\x01ciphertext").expect("write owned");
        backdate(&owned);

        // Fresh rowless — may belong to an in-flight fetch/upload.
        let fresh = tmp.path().join(format!("{}.enc", Uuid::new_v4()));
        std::fs::write(&fresh, b"FE1\x00\x01ciphertext").expect("write fresh");

        // Aged rowless but NOT UUID-named — could be a user file.
        let foreign = tmp.path().join("notes.enc");
        std::fs::write(&foreign, b"user data").expect("write foreign");
        backdate(&foreign);

        // Aged rowless WAV — the wav sweep's business, never ours.
        let wav = tmp.path().join("crash.wav");
        std::fs::write(&wav, b"RIFF plaintext").expect("write wav");
        backdate(&wav);

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            seed_days_old(&conn, 0, "owned.wav", owned.clone());
        }

        orphaned_enc_sweep(&db, tmp.path(), tmp.path());

        assert!(
            !orphan.exists(),
            "aged rowless uuid-stem .enc must be deleted"
        );
        assert!(owned.exists(), "row-backed .enc must be kept");
        assert!(fresh.exists(), "fresh .enc may be in flight — kept");
        assert!(foreign.exists(), "non-UUID .enc is never ours to delete");
        assert!(wav.exists(), "wav files are the other sweep's business");
    }

    // ── Manual "Purge Now" orchestration (exact-set, purge-first) ────────

    /// N4: a CURRENT legacy-PLAINTEXT deletion candidate is qualified by
    /// the guarded preflight into a `legacyPlaintext` FILE proof (single
    /// link → shred + unlink) and destroyed through the shared drain —
    /// DISTINCT from the HISTORICAL legacy-unbound present refusal
    /// (`pending_removals_legacy_unbound_present_is_held_not_destroyed`):
    /// the CURRENT binding earns real destructive authority via guarded
    /// qualification; a historical path-only obligation never does.
    #[test]
    fn manual_purge_current_legacy_plaintext_candidate_qualified_and_destroyed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio = tmp.path().join("legacy-current.wav");
        std::fs::write(&audio, b"RIFF current legacy plaintext candidate").expect("write");
        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            seed_purge_now_row(&conn, "legacy-current.wav", audio.clone(), 3);
        }
        // Drop the pooled connection BEFORE the purge: the in-memory pool is
        // max_size=1, and purge_trash_snapshot checks out its own connection
        // (holding one here is a deterministic self-deadlock, not purge logic).
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("trash list")
        };
        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge now");
        {
            let conn = db.conn().expect("conn");
            assert_eq!(outcome.purged.len(), 1, "current legacy candidate purged");
            assert!(
                !audio.exists(),
                "plaintext shred+unlink through the qualified proof"
            );
            assert!(
                !outcome.cleanup_pending,
                "fully drained — no leftover obligation"
            );
            assert!(!outcome.cleanup_blocked);
            assert!(
                ContentSyncRepo::get_pending_file_removals(&conn)
                    .expect("queue")
                    .is_empty(),
                "N4: proof-qualified destruction leaves NO queue residue (contrast: historical unbound stays held)"
            );
        }
    }

    /// Seed a trashed row of ANY tombstone age with a REAL audio file.
    fn seed_purge_now_row(
        conn: &rusqlite::Connection,
        filename: &str,
        audio: std::path::PathBuf,
        deleted_days_ago: i64,
    ) -> Recording {
        let rec = seed_days_old(conn, 100, filename, audio);
        let past = (chrono::Utc::now() - chrono::TimeDelta::days(deleted_days_ago))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        conn.execute(
            "UPDATE recordings SET deleted_at = ?1, updated_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            rusqlite::params![past, rec.id.to_string()],
        )
        .expect("seed tombstone");
        rec
    }

    #[test]
    fn manual_purge_removes_rows_and_audio_only_for_confirmed_ids() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio_a = tmp.path().join("a-visit.wav");
        let audio_b = tmp.path().join("b-visit.wav");
        std::fs::write(&audio_a, b"RIFF a").expect("write a");
        std::fs::write(&audio_b, b"RIFF b").expect("write b");

        let db = Database::open_in_memory().expect("db");
        let (a, b) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            // Freshest possible tombstones — age must NOT matter here.
            let a = seed_purge_now_row(&conn, "a.wav", audio_a.clone(), 0);
            let b = seed_purge_now_row(&conn, "b.wav", audio_b.clone(), 1);
            (a, b)
        };

        let (snapshot, _protected) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };
        assert_eq!(snapshot.len(), 2, "fixture: both rows eligible");

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("manual purge");

        assert_eq!(outcome.purged.len(), 2, "both reviewed rows purged");
        assert!(outcome.protected.is_empty());
        assert!(outcome.changed.is_empty());
        assert!(!outcome.cleanup_pending, "both files removed cleanly");

        let conn = db.conn().expect("conn");
        assert!(!row_exists(&conn, a.id) && !row_exists(&conn, b.id));
        assert!(!audio_a.exists() && !audio_b.exists());
        for id in [&a.id, &b.id] {
            let ledgered: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(ledgered, 1, "purged id ledgered");
        }
    }

    #[test]
    fn manual_purge_with_stale_identity_deletes_no_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio = tmp.path().join("raced.wav");
        std::fs::write(&audio, b"RIFF raced").expect("write");

        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "raced.wav", audio.clone(), 0)
        };

        let snapshot = {
            let conn = db.conn().expect("conn");
            let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview");
            // The user restores AFTER the preview — the exact set changed.
            RecordingsRepo::restore(&conn, &rec.id).expect("restore");
            snapshot
        };

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge runs");

        assert!(outcome.purged.is_empty(), "nothing confirmed");
        assert_eq!(outcome.changed, vec![rec.id]);
        assert!(!outcome.cleanup_pending);
        let conn = db.conn().expect("conn");
        assert!(row_exists(&conn, rec.id), "restored row survived");
        assert!(
            audio.exists(),
            "no destructive artifact cleanup without a confirmed purge"
        );
    }

    #[test]
    fn manual_purge_tolerates_missing_audio_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "ghost.wav", tmp.path().join("never-existed.wav"), 0);
        }
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge");
        assert_eq!(outcome.purged.len(), 1);
        assert!(!outcome.cleanup_pending, "missing file is not a failure");
        let conn = db.conn().expect("conn");
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .expect("queue")
                .is_empty(),
            "nothing queued for a missing file"
        );
    }

    #[test]
    fn manual_purge_stubborn_path_queues_retry_and_reports_pending() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let stubborn = tmp.path().join("locked.wav");
        std::fs::create_dir(&stubborn).expect("dir-as-audio");

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "locked.wav", stubborn.clone(), 0);
        }
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge");

        assert_eq!(outcome.purged.len(), 1, "row purged despite file failure");
        assert!(
            outcome.cleanup_blocked,
            "directory-as-audio is blocked, not fully removed"
        );
        assert!(
            !outcome.cleanup_pending,
            "blocked-only outcome must not claim retryable cleanup_pending (#6-LOW-13)"
        );
        let conn = db.conn().expect("conn");
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
        assert_eq!(
            queue_paths(&queue),
            vec![stubborn.to_string_lossy().into_owned()],
            "failed removal durably queued"
        );
    }

    /// DB failure ⇒ NO destructive artifact cleanup. The in-memory pool is
    /// max_size=1: holding the only connection makes the purge's own
    /// `db.conn()` fail — the purge must return Err before touching files.
    #[test]
    fn manual_purge_db_unreachable_errors_without_deleting_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio = tmp.path().join("unreachable.wav");
        std::fs::write(&audio, b"RIFF unreachable").expect("write");

        let db = Database::open_in_memory().expect("db");
        let (snapshot, _conn_held) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "unreachable.wav", audio.clone(), 0);
            let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview");
            // Return the connection WITH the snapshot so it stays checked
            // out: the max_size=1 pool cannot serve purge_trash_snapshot.
            (snapshot, conn)
        };

        let result = purge_trash_snapshot(&db, tmp.path(), &snapshot);
        assert!(result.is_err(), "an unreachable DB must surface an error");
        assert!(
            audio.exists(),
            "DB failure must never trigger artifact cleanup"
        );
    }

    // ── Rework C1/W1: in-transaction vector deletion + honest queue
    // persistence (Codie review REQUEST CHANGES) ─────────────────────────

    fn chunk_count(conn: &rusqlite::Connection, doc: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM document_chunks WHERE document_id = ?1",
            [doc.to_string()],
            |r| r.get(0),
        )
        .expect("count chunks")
    }

    fn seed_chunks(conn: &rusqlite::Connection, doc: &str, n: usize) {
        use medical_db::vectors::VectorsRepo;
        for i in 0..n {
            VectorsRepo::insert_chunk(
                conn,
                &format!("{doc}-c{i}"),
                doc,
                "phi chunk",
                None,
                i as i64,
                "{}",
            )
            .expect("seed chunk");
        }
    }

    /// C1/P1: a vector-store failure must ROLL BACK the manual purge — the
    /// recording, its RAG chunks, the ledger, and the audio file all
    /// survive; the error surfaces (sanitized upstream). Drives the real
    /// production orchestration `purge_trash_snapshot` (no copies).
    #[test]
    fn manual_purge_vector_failure_rolls_back_row_chunks_ledger_and_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio = tmp.path().join("vectorfail.wav");
        std::fs::write(&audio, b"RIFF vectorfail").expect("write");

        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let rec = seed_purge_now_row(&conn, "vectorfail.wav", audio.clone(), 0);
            seed_chunks(&conn, &rec.id.to_string(), 2);
            rec
        };
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };
        {
            let conn = db.conn().expect("conn");
            conn.execute(
                "CREATE TRIGGER block_chunk_delete BEFORE DELETE ON document_chunks
                 BEGIN SELECT RAISE(ABORT, 'chunk store down'); END",
                [],
            )
            .expect("inject failure trigger");
        }

        let result = purge_trash_snapshot(&db, tmp.path(), &snapshot);
        assert!(result.is_err(), "vector-store failure must fail the purge");

        let conn = db.conn().expect("conn");
        assert!(row_exists(&conn, rec.id), "row rolled back — still present");
        assert_eq!(
            chunk_count(&conn, &rec.id.to_string()),
            2,
            "PHI chunks rolled back with the row"
        );
        let ledgered: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                [rec.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ledgered, 0, "no ledger entry without a committed purge");
        assert!(audio.exists(), "no artifact cleanup after a failed purge");
    }

    /// C1/S2 happy path: the manual purge actually deletes the purged
    /// document's chunks (and ONLY those).
    #[test]
    fn manual_purge_deletes_document_chunks_and_spares_other_docs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        let (rec, other) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let rec = seed_purge_now_row(&conn, "chunks.wav", tmp.path().join("audio.wav"), 0);
            let other = seed_purge_now_row(&conn, "other.wav", tmp.path().join("other.wav"), 0);
            seed_chunks(&conn, &rec.id.to_string(), 2);
            seed_chunks(&conn, &other.id.to_string(), 1);
            (rec, other)
        };
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };

        // Purge ONLY the first candidate — the other doc's chunks survive.
        let subset: Vec<_> = snapshot.iter().take(1).cloned().collect();
        let outcome = purge_trash_snapshot(&db, tmp.path(), &subset).expect("purge");

        assert_eq!(outcome.purged.len(), 1);
        let conn = db.conn().expect("conn");
        assert_eq!(
            chunk_count(&conn, &rec.id.to_string()),
            0,
            "purged doc chunks deleted"
        );
        assert_eq!(
            chunk_count(&conn, &other.id.to_string()),
            1,
            "other doc chunks kept"
        );
    }

    /// Drift regression (installed v0.85.0 "Couldn't purge Trash: unexpected
    /// error"): a `document_chunks` row whose `chunks_fts` entry is MISSING —
    /// the residue any historical chunk de-index-without-row-delete leaves.
    /// The external-content FTS5 delete trigger then aborts with
    /// SQLITE_CORRUPT ("database disk image is malformed"), rolling back the
    /// WHOLE purge transaction and surfacing as the generic sanitized toast.
    /// `chunks_fts` is a DERIVED index over the authoritative
    /// `document_chunks` rows: the purge must rebuild the missing entry from
    /// the authoritative row (same guarded re-index discipline the
    /// recordings side already uses) and still succeed.
    #[test]
    fn manual_purge_survives_missing_chunks_fts_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let rec = seed_purge_now_row(&conn, "drift.wav", tmp.path().join("drift.wav"), 0);
            seed_chunks(&conn, &rec.id.to_string(), 2);
            // Inject the drift with the LEGITIMATE FTS 'delete' command (the
            // exact state a historical de-index leaves): the chunk row
            // survives, its index entry is gone.
            conn.execute(
                "INSERT INTO chunks_fts(chunks_fts, rowid, content)
                 SELECT 'delete', rowid, content FROM document_chunks
                  WHERE id = ?1",
                [format!("{}-c0", rec.id)],
            )
            .expect("de-index one chunk");
            rec
        };
        {
            // Fixture proof: the chunk row exists but has NO index entry.
            let conn = db.conn().expect("conn");
            let indexed: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM chunks_fts_docsize d
                      JOIN document_chunks c ON c.rowid = d.rowid
                      WHERE c.id = ?1",
                    [format!("{}-c0", rec.id)],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(indexed, 0, "fixture: chunk row present but unindexed");
            assert_eq!(
                chunk_count(&conn, &rec.id.to_string()),
                2,
                "fixture: both chunk rows present"
            );
        }
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot)
            .expect("purge must survive derived-index drift");

        assert_eq!(outcome.purged.len(), 1, "the drifted row still purges");
        let conn = db.conn().expect("conn");
        assert_eq!(
            chunk_count(&conn, &rec.id.to_string()),
            0,
            "all chunks deleted with the row"
        );
        let ledgered: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                [rec.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ledgered, 1, "purge ledgered");
    }

    /// C1: skipped candidates (restored / encryption-flipped after the
    /// preview) keep both their rows and their chunks.
    #[test]
    fn manual_purge_skips_retain_rows_and_chunks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        let (restored, encrypting) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let restored = seed_purge_now_row(&conn, "restored.wav", "/never/r.wav".into(), 0);
            let encrypting = seed_purge_now_row(&conn, "enc.wav", "/never/e.wav".into(), 0);
            seed_chunks(&conn, &restored.id.to_string(), 1);
            seed_chunks(&conn, &encrypting.id.to_string(), 1);
            (restored, encrypting)
        };
        let snapshot = {
            let conn = db.conn().expect("conn");
            let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview");
            RecordingsRepo::restore(&conn, &restored.id).expect("restore after preview");
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                rusqlite::params![encrypting.id.to_string()],
            )
            .unwrap();
            snapshot
        };

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge runs");

        assert!(outcome.purged.is_empty());
        assert_eq!(outcome.changed, vec![restored.id]);
        assert_eq!(outcome.protected, vec![encrypting.id]);
        let conn = db.conn().expect("conn");
        assert_eq!(chunk_count(&conn, &restored.id.to_string()), 1);
        assert_eq!(chunk_count(&conn, &encrypting.id.to_string()), 1);
    }

    /// Owner round 3 (#1): a queue-write failure BEFORE the purge commits
    /// must roll back the WHOLE manual purge — rows, transcript/FTS, RAG
    /// chunks, ledger, and queue — with the audio file untouched. Proven
    /// for a fresh (absent) queue key AND an existing queue with unrelated
    /// entries that must survive verbatim. The sync_state trigger aborts
    /// the outbox intent write inside the purge transaction.
    #[test]
    fn manual_purge_queue_write_failure_rolls_back_everything() {
        for queue_preexisting in [false, true] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let audio = tmp.path().join("outbox.wav");
            std::fs::write(&audio, b"RIFF outbox").expect("write");

            let db = Database::open_in_memory().expect("db");
            let rec = {
                let conn = db.conn().expect("conn");
                set_retention_days(&conn, None);
                let rec = seed_purge_now_row(&conn, "outbox.wav", audio.clone(), 0);
                seed_chunks(&conn, &rec.id.to_string(), 1);
                if queue_preexisting {
                    seed_legacy_queue(&conn, &["/unrelated/leftover.enc"]);
                }
                rec
            };
            let (snapshot, _) = {
                let conn = db.conn().expect("conn");
                RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
            };
            {
                let conn = db.conn().expect("conn");
                conn.execute(
                    "CREATE TRIGGER block_queue_write BEFORE INSERT ON sync_state
                     BEGIN SELECT RAISE(ABORT, 'sync_state down'); END",
                    [],
                )
                .expect("inject queue-write failure");
            }

            let result = purge_trash_snapshot(&db, tmp.path(), &snapshot);
            assert!(
                result.is_err(),
                "queue-intent write failure must abort the whole purge (preexisting={queue_preexisting})"
            );

            let conn = db.conn().expect("conn");
            assert!(row_exists(&conn, rec.id), "row rolled back");
            assert_eq!(
                chunk_count(&conn, &rec.id.to_string()),
                1,
                "chunks rolled back"
            );
            let ledgered: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                    [rec.id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(ledgered, 0, "no ledger entry");
            // The queue is byte-identical to its pre-purge state — no
            // reset, no partial merge.
            let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
            if queue_preexisting {
                assert_eq!(
                    queue_paths(&queue),
                    vec!["/unrelated/leftover.enc".to_string()]
                );
            } else {
                assert!(queue.is_empty());
            }
            assert!(
                audio.exists(),
                "no artifact touch without a committed purge"
            );
        }
    }

    /// Owner round 3 (#1, parse leg): a CORRUPT queue must fail the purge
    /// closed — never reset, never overwritten.
    #[test]
    fn manual_purge_corrupt_queue_fails_closed_and_is_preserved() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "corrupt.wav", tmp.path().join("corrupt.wav"), 0);
            conn.execute(
                "INSERT OR REPLACE INTO sync_state (key, value)
                 VALUES ('pending_file_removals', '{not json')",
                [],
            )
            .expect("seed corrupt queue");
        }
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };

        let result = purge_trash_snapshot(&db, tmp.path(), &snapshot);
        assert!(result.is_err(), "corrupt queue must fail the purge closed");

        let conn = db.conn().expect("conn");
        let raw: String = conn
            .query_row(
                "SELECT value FROM sync_state WHERE key = 'pending_file_removals'",
                [],
                |r| r.get(0),
            )
            .expect("queue row survives");
        assert_eq!(raw, "{not json", "corrupt queue preserved byte-for-byte");
    }

    /// Owner round 3 (#2): commit-success/crash window. The production
    /// purge TRANSACTION (repo layer, no post-commit cleanup — as if the
    /// process died the instant after COMMIT) leaves durable cleanup
    /// intent in an ENCRYPTED on-disk DB. Reopening that DB proves the
    /// intent survived, and the production retry drain later removes the
    /// file and acknowledges it — recovery, not just a flag.
    #[test]
    fn manual_purge_crash_window_recovery_on_encrypted_db() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("crash-proof.db");
        let audio = tmp.path().join("crash.wav");
        std::fs::write(&audio, b"RIFF crash").expect("write");
        let key = [0x5au8; 32];

        let rec = {
            let db = Database::open(&db_path, Some(key)).expect("open encrypted");
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let rec = seed_purge_now_row(&conn, "crash.wav", audio.clone(), 0);
            let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview");
            // Stage10 C2 crash window: the REAL production orchestration —
            // guarded preflight qualifies the file, the purge transaction
            // commits the durable immutable intent — then the process
            // "dies" the instant after COMMIT, before any drain runs.
            let qualified = crate::cleanup_drain::qualify_cleanup_proofs(
                &conn,
                tmp.path(),
                &snapshot.iter().map(|c| c.id).collect::<Vec<_>>(),
            );
            let outcome = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(
                &conn,
                &snapshot,
                &qualified.proofs,
            )
            .expect("purge tx commits");
            assert_eq!(outcome.purged.len(), 1);
            assert!(
                outcome
                    .cleanup_enqueued
                    .iter()
                    .any(|i| i.path == audio.to_string_lossy().into_owned()),
                "qualified durable intent committed"
            );
            rec
        };
        // `db` and `conn` are dropped here — the process is "dead".

        // Reopen the encrypted DB: the intent survived the restart.
        {
            let db = Database::open(&db_path, Some(key)).expect("reopen encrypted");
            let conn = db.conn().expect("conn");
            assert!(!row_exists(&conn, rec.id), "row is gone (committed)");
            let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
            assert_eq!(
                queue_paths(&queue),
                vec![audio.to_string_lossy().into_owned()],
                "durable cleanup intent persisted across the crash"
            );
            assert!(audio.exists(), "file still on disk (cleanup never ran)");

            // The production retry drain finishes the job and acks.
            pending_file_removals_sweep(&conn, tmp.path());
            assert!(!audio.exists(), "drain removed the file");
            let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
            assert!(queue.is_empty(), "drain acknowledged the completed removal");
        }
    }

    /// Owner round 3 (#3): unlink failure after commit leaves DURABLE
    /// intent (cleanup_pending truthful); once the filesystem is fixed,
    /// the production drain completes. Duplicate paths dedup to one
    /// intent; unrelated queue entries survive; a missing file is
    /// idempotently acknowledged (no intent left behind).
    #[test]
    fn manual_purge_unlink_failure_durable_intent_then_drains() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let stubborn = tmp.path().join("stubborn.wav");
        std::fs::create_dir(&stubborn).expect("dir-as-audio");
        let ghost = tmp.path().join("ghost.wav"); // never exists

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            // TWO purged rows sharing one path: one durable intent, not two.
            seed_purge_now_row(&conn, "s1.wav", stubborn.clone(), 0);
            seed_purge_now_row(&conn, "s2.wav", stubborn.clone(), 0);
            // A row whose audio file is missing: acknowledged idempotently.
            seed_purge_now_row(&conn, "ghost.wav", ghost.clone(), 0);
            seed_legacy_queue(&conn, &["/unrelated/keep.enc"]);
        }
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge");
        assert_eq!(outcome.purged.len(), 3, "all three rows purged");
        assert!(
            outcome.cleanup_blocked,
            "stubborn directory target is durably blocked"
        );
        assert!(
            !outcome.cleanup_pending,
            "blocked-only outcome must not claim retryable cleanup_pending (#6-LOW-13)"
        );

        let conn = db.conn().expect("conn");
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
        assert!(queue.iter().any(|i| i.path == stubborn.to_string_lossy()));
        assert_eq!(
            queue
                .iter()
                .filter(|i| i.path == stubborn.to_string_lossy())
                .count(),
            1,
            "duplicate path deduped to one intent"
        );
        assert!(
            queue.iter().any(|i| i.path == "/unrelated/keep.enc"),
            "unrelated entries survive the purge's queue merge"
        );
        assert!(
            !queue.iter().any(|i| i.path.ends_with("ghost.wav")),
            "missing file acknowledged idempotently — no intent left behind"
        );

        // Filesystem fixed: the production drain completes the job. The
        // phantom unrelated path also drains (NotFound ⇒ fulfilled,
        // idempotent) — what matters is the purge's merge kept it and the
        // stubborn intent was completed.
        std::fs::remove_dir(&stubborn).expect("clear the obstacle");
        pending_file_removals_sweep(&conn, tmp.path());
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
        assert!(!stubborn.exists(), "file removed by the retry drain");
        assert!(
            !queue.iter().any(|i| i.path == stubborn.to_string_lossy()),
            "drain removed the fulfilled stubborn intent"
        );
    }

    /// Owner round 3 (#4): ack-write failure AFTER a successful unlink
    /// leaves the durable entry in place; a later drain treats NotFound
    /// idempotently. If the path is REBOUND to a live recording before
    /// that drain, the ownership revalidation preserves the live file and
    /// keeps the intent pending (never silently discarded).
    #[test]
    fn manual_purge_ack_failure_survives_and_rebind_is_safe() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio = tmp.path().join("ackfail.wav");
        std::fs::write(&audio, b"RIFF ackfail").expect("write");

        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "ackfail.wav", audio.clone(), 0)
        };
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };
        // Abort ONLY writes that no longer mention the path (the ack);
        // the outbox intent write (which contains the path) passes.
        {
            let conn = db.conn().expect("conn");
            conn.execute(
                "CREATE TRIGGER block_ack BEFORE INSERT ON sync_state
                 WHEN NEW.key = 'pending_file_removals' AND NEW.value NOT LIKE '%ackfail.wav%'
                 BEGIN SELECT RAISE(ABORT, 'ack down'); END",
                [],
            )
            .expect("inject ack failure");
        }

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge");
        assert_eq!(outcome.purged.len(), 1);

        let conn = db.conn().expect("conn");
        assert!(!audio.exists(), "unlink itself succeeded");
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
        assert_eq!(
            queue_paths(&queue),
            vec![audio.to_string_lossy().into_owned()],
            "durable intent SURVIVES the failed ack (crash-safe)"
        );
        assert!(
            outcome.cleanup_pending,
            "result truthfully reports pending cleanup"
        );

        // REBIND: a new live recording now references the same path (the
        // old file is gone; a new one is written there).
        std::fs::write(&audio, b"RIFF rebound").expect("rebound file");
        {
            let rec = Recording::new("rebound.wav", audio.clone());
            RecordingsRepo::insert(&conn, &rec).expect("insert rebound row");
        }

        // The drain must NOT unlink the live owner's file, and must keep
        // the intent pending (no silent discard).
        pending_file_removals_sweep(&conn, tmp.path());
        assert!(audio.exists(), "live owner's file preserved");
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
        assert_eq!(
            queue_paths(&queue),
            vec![audio.to_string_lossy().into_owned()],
            "conflicting intent kept pending, not discarded"
        );

        let _ = rec;
    }

    /// Owner round 3 (#5): shared-path collision — a candidate whose
    /// audio_path is also owned by a NON-purged recording is purged from
    /// the DB but its audio is NEVER enqueued or unlinked (the live owner
    /// keeps the file). Protected/restored candidates are never queued.
    #[test]
    fn manual_purge_shared_path_and_protected_never_touched() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let shared = tmp.path().join("shared.wav");
        std::fs::write(&shared, b"RIFF shared").expect("write");

        let db = Database::open_in_memory().expect("db");
        let (protected, candidate) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            // The purge candidate (trashed).
            let candidate = seed_purge_now_row(&conn, "cand.wav", shared.clone(), 0);
            // An ACTIVE row sharing the SAME audio_path.
            let owner = Recording::new("owner.wav", shared.clone());
            RecordingsRepo::insert(&conn, &owner).expect("insert owner");
            // A protected (encryption-pending) trashed row with real audio.
            let protected = seed_purge_now_row(&conn, "prot.wav", tmp.path().join("prot.wav"), 0);
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                rusqlite::params![protected.id.to_string()],
            )
            .unwrap();
            (protected, candidate)
        };
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };
        // The snapshot contains ONLY the shared-path candidate (the owner
        // is active; the protected row is excluded by the preview).
        assert_eq!(snapshot.len(), 1);

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge");
        assert_eq!(outcome.purged.len(), 1, "candidate row purged");

        let conn = db.conn().expect("conn");
        assert!(
            shared.exists(),
            "shared audio preserved — a live row still owns it"
        );
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
        assert!(
            !queue.iter().any(|i| i.path.ends_with("shared.wav")),
            "no cleanup intent for a live-owned path"
        );
        assert!(row_exists(&conn, protected.id), "protected row survives");
        assert!(
            !queue.iter().any(|i| i.path.ends_with("prot.wav")),
            "protected row's audio never enqueued"
        );
        let _ = &candidate;
    }

    // ── Recovery closeout (Codie round-3): R-A pre-queued paths ─────────

    /// R-A(1): a path ALREADY in the durable queue at purge time (a prior
    /// failed unlink / crash window) must still be ATTEMPTED and reported
    /// pending when it fails — never silently skipped while the result
    /// claims completion.
    #[test]
    fn manual_purge_prequeued_stubborn_path_reports_pending() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let stubborn = tmp.path().join("prequeued-stubborn.wav");
        std::fs::create_dir(&stubborn).expect("dir-as-audio");

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "pq.wav", stubborn.clone(), 0);
            // The path is ALREADY queued (prior crash window) alongside an
            // unrelated entry.
            seed_legacy_queue(&conn, &[&stubborn.to_string_lossy(), "/unrelated/keep.enc"]);
        }
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge");

        assert_eq!(outcome.purged.len(), 1);
        assert!(
            outcome.cleanup_blocked,
            "pre-queued directory target must be reported blocked — no false completion"
        );
        assert!(
            !outcome.cleanup_pending,
            "blocked-only outcome must not claim retryable cleanup_pending (#6-LOW-13)"
        );
        assert!(stubborn.exists(), "stubborn file still on disk");
        let conn = db.conn().expect("conn");
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
        let stubborn_str = stubborn.to_string_lossy().into_owned();
        assert_eq!(
            queue.iter().filter(|i| i.path == stubborn_str).count(),
            1,
            "exactly ONE queue entry for the path (no duplicate)"
        );
        assert!(
            queue.iter().any(|i| i.path == "/unrelated/keep.enc"),
            "unrelated entries preserved"
        );
    }

    /// R-A(2): a pre-queued NORMAL file is unlinked immediately and the
    /// single queue entry is acknowledged — truthful completion.
    #[test]
    fn manual_purge_prequeued_normal_file_unlinks_and_acks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio = tmp.path().join("prequeued.wav");
        std::fs::write(&audio, b"RIFF prequeued").expect("write");

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "pq.wav", audio.clone(), 0);
            seed_legacy_queue(&conn, &[&audio.to_string_lossy(), "/unrelated/keep.enc"]);
        }
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge");

        assert_eq!(outcome.purged.len(), 1);
        assert!(
            !outcome.cleanup_pending,
            "the pre-queued file was removed and acked in this call"
        );
        assert!(!audio.exists(), "file unlinked immediately");
        let conn = db.conn().expect("conn");
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
        assert_eq!(
            queue_paths(&queue),
            vec!["/unrelated/keep.enc".to_string()],
            "only the fulfilled entry was acked"
        );
    }

    /// R-A(3): a pre-queued MISSING path is acknowledged idempotently —
    /// no intent left behind, truthful completion.
    #[test]
    fn manual_purge_prequeued_missing_path_acks_idempotently() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ghost = tmp.path().join("prequeued-ghost.wav"); // never exists

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "pqg.wav", ghost.clone(), 0);
            seed_legacy_queue(&conn, &[&ghost.to_string_lossy()]);
        }
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview")
        };

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge");

        assert_eq!(outcome.purged.len(), 1);
        assert!(!outcome.cleanup_pending, "missing file = fulfilled");
        let conn = db.conn().expect("conn");
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .expect("queue")
                .is_empty(),
            "stale intent acknowledged, none left behind"
        );
    }

    // ------------------------------------------------------------------
    // Stage08 C1 — DB-02: the AUTOMATIC caller consumes the CURRENT
    // committed binding and the transactional intent, never the stale
    // listing's path.
    // ------------------------------------------------------------------

    /// L4 current-binding adoption at the actual production caller: the
    /// listing is taken, the row's audio binding is REBOUND to a different
    /// synthetic file via the production update path, and
    /// `purge_tombstone_batch` runs on the STALE listing. The transaction
    /// captures the CURRENT binding: the old listing's file must remain
    /// untouched and the new binding is what gets unlinked (+ its durable
    /// intent acknowledged). RED on the Stage07 baseline, where the
    /// confirmed stale-listing path is what gets removed.
    #[test]
    fn c1_auto_purge_uses_current_committed_binding_not_stale_listing_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let old_audio = tmp.path().join("c1-old-path.wav");
        let new_audio = tmp.path().join("c1-new-path.wav");
        std::fs::write(&old_audio, b"RIFF old bytes").expect("write old");
        std::fs::write(&new_audio, b"RIFF new bytes").expect("write new");

        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let rec = seed_days_old(&conn, 100, "c1-rebind.wav", old_audio.clone());
            seed_aged_tombstone(&conn, &rec, 40);
            seed_chunks(&conn, &rec.id.to_string(), 1);
            rec
        };

        // The sweeper's listing runs FIRST (stale path baked in).
        let stale_listing = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_older_than(&conn, 30, chrono::Utc::now())
                .expect("list candidates")
        };
        assert_eq!(stale_listing.len(), 1);
        assert_eq!(stale_listing[0].1, old_audio.to_string_lossy());

        // The sync publisher rebinds the row to the NEW file (production
        // audio_path update) before the purge executes.
        {
            let conn = db.conn().expect("conn");
            conn.execute(
                "UPDATE recordings SET audio_path = ?1 WHERE id = ?2",
                rusqlite::params![new_audio.to_string_lossy().as_ref(), rec.id.to_string()],
            )
            .expect("rebind audio binding");
        }

        let confirmed = {
            let conn = db.conn().expect("conn");
            purge_tombstone_batch(&conn, &stale_listing, 30, tmp.path())
        };

        assert_eq!(confirmed, vec![rec.id], "the rebind row is still purged");
        let conn = db.conn().expect("conn");
        assert!(!row_exists(&conn, rec.id), "row purged");
        assert_eq!(
            chunk_count(&conn, &rec.id.to_string()),
            0,
            "chunks followed the row transactionally"
        );
        assert!(
            old_audio.exists(),
            "CURRENT binding wins: the stale listing's file is NEVER touched"
        );
        assert!(
            !new_audio.exists(),
            "the CURRENT committed binding was removed"
        );
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .expect("queue")
                .is_empty(),
            "successful removal acknowledged; no leftover intent"
        );
    }

    /// L5 at the automatic caller: an unlink failure leaves DURABLE
    /// committed intent (not a post-hoc reconstruction), and the boot/tick
    /// drain completes it once the filesystem is fixed. Same recovery on
    /// baseline and candidate — preserved positive behavior, plus the
    /// durable-intent assertion is satisfied on the candidate before the
    /// drain runs.
    #[test]
    fn c1_auto_purge_unlink_failure_durable_intent_then_drain_completes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // A DIRECTORY with the target name makes the guarded removal fail
        // (IsADirectory) — the stubborn-path pattern the manual tests use.
        let stubborn = tmp.path().join("c1-stubborn.wav");
        std::fs::create_dir(&stubborn).expect("stubborn dir");

        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let rec = seed_days_old(&conn, 100, "c1-stubborn.wav", stubborn.clone());
            seed_aged_tombstone(&conn, &rec, 40);
            let listing =
                RecordingsRepo::list_soft_deleted_older_than(&conn, 30, chrono::Utc::now())
                    .expect("list");
            purge_tombstone_batch(&conn, &listing, 30, tmp.path());
            rec
        };

        let conn = db.conn().expect("conn");
        assert!(!row_exists(&conn, rec.id), "row committed");
        assert_eq!(
            queue_paths(&ContentSyncRepo::get_pending_file_removals(&conn).expect("queue")),
            vec![stubborn.to_string_lossy().into_owned()],
            "unlink failure leaves DURABLE committed intent"
        );
        assert!(stubborn.exists(), "stubborn file still on disk");

        // Fix the filesystem, then the production drain completes + acks.
        std::fs::remove_dir(&stubborn).expect("fix fs");
        pending_file_removals_sweep(&conn, tmp.path());
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .expect("queue")
                .is_empty(),
            "drain acknowledged the completed removal"
        );
    }

    // ── Trash deletion pipeline audit fixes (#6-HIGH-2, #6-HIGH-5, #6-MED-7, #6-MED-8, #6-LOW-12, Contract #9) ──

    /// #6-HIGH-2: If `pending_file_removals_sweep` defers a purged legacy
    /// plaintext WAV (e.g., busy guard), `orphaned_wav_sweep` must NOT
    /// encrypt it in place — encrypting would replace the inode & bytes with
    /// FE1 ciphertext and permanently block the cleanup intent.
    #[test]
    fn boot_sweep_race_orphaned_wav_sweep_skips_pending_file_removals() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xA5u8; 32]);
        let tmp = tempfile::tempdir().expect("tempdir");
        let recordings_dir = tmp.path().join("recordings");
        std::fs::create_dir_all(&recordings_dir).expect("recordings dir");

        let queued_wav = recordings_dir.join("purged-deferred.wav");
        let orphan_wav = recordings_dir.join("true-orphan.wav");
        std::fs::write(&queued_wav, b"RIFF deferred purged plaintext").expect("write queued");
        std::fs::write(&orphan_wav, b"RIFF genuine crash orphan").expect("write orphan");

        // Age both WAVs past the 10-minute orphan sweep guard.
        let one_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let times = std::fs::FileTimes::new().set_modified(one_hour_ago);
        std::fs::set_times(&queued_wav, times).expect("age queued");
        std::fs::set_times(&orphan_wav, times).expect("age orphan");

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            seed_qualified_file_intent(&conn, &queued_wav);
        }

        // Run orphan sweep while the purged WAV has an active cleanup intent.
        orphaned_wav_sweep(&db, &recordings_dir, tmp.path());

        assert!(
            !medical_security::file_crypto::is_encrypted(&queued_wav),
            "queued purged WAV must NOT be encrypted by orphaned_wav_sweep"
        );
        assert!(
            medical_security::file_crypto::is_encrypted(&orphan_wav),
            "genuine rowless orphan WAV must still be encrypted"
        );

        // Now the deferred cleanup drain runs and succeeds cleanly!
        let conn = db.conn().expect("conn");
        pending_file_removals_sweep(&conn, tmp.path());
        assert!(
            !queued_wav.exists(),
            "deferred cleanup intent completes cleanly because proof was not mutated"
        );
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .expect("queue")
                .is_empty()
        );
    }

    /// #6-HIGH-2 fail-closed: if `pending_file_removals` is corrupt/unreadable,
    /// `orphaned_wav_sweep` skips encrypting rather than mutating unknown queued
    /// files.
    #[test]
    fn orphaned_wav_sweep_fails_closed_on_corrupt_pending_file_removals() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xA6u8; 32]);
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav = tmp.path().join("maybe-queued.wav");
        std::fs::write(&wav, b"RIFF plaintext").expect("write");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::set_times(&wav, std::fs::FileTimes::new().set_modified(old)).expect("age");

        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            conn.execute(
                "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_file_removals', '{corrupt')",
                [],
            )
            .expect("seed corrupt");
        }

        orphaned_wav_sweep(&db, tmp.path(), tmp.path());
        assert!(
            !medical_security::file_crypto::is_encrypted(&wav),
            "corrupt queue must fail closed without encrypting candidates"
        );
    }

    /// #6-MED-7: Permanent purge (`purge_trash_snapshot` and
    /// `purge_tombstone_batch`) removes matching `orphaned_transcripts/{id}.enc`
    /// and shreds+unlinks `{id}.txt`, and boot sweep `orphaned_transcripts_sweep`
    /// cleans up legacy orphaned transcripts whose IDs are in `purged_recordings`.
    #[test]
    fn purge_and_boot_sweep_clean_up_orphaned_transcripts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let orphan_dir = tmp.path().join("orphaned_transcripts");
        std::fs::create_dir_all(&orphan_dir).expect("orphan dir");

        let db = Database::open_in_memory().expect("db");
        let (manual_rec, auto_rec, keep_rec) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let manual_rec = seed_purge_now_row(&conn, "m.wav", tmp.path().join("m.wav"), 0);
            let auto_rec = seed_days_old(&conn, 100, "a.wav", tmp.path().join("a.wav"));
            seed_aged_tombstone(&conn, &auto_rec, 40);
            let keep_rec = seed_days_old(&conn, 1, "k.wav", tmp.path().join("k.wav"));
            (manual_rec, auto_rec, keep_rec)
        };

        // Seed orphaned_transcripts for all three recordings.
        for id in [manual_rec.id, auto_rec.id, keep_rec.id] {
            std::fs::write(orphan_dir.join(format!("{id}.enc")), b"FE1 enc transcript")
                .expect("write enc");
            std::fs::write(
                orphan_dir.join(format!("{id}.txt")),
                b"plaintext PHI transcript",
            )
            .expect("write txt");
        }
        // Plus a pre-existing purged recording's orphaned transcripts for boot sweep.
        let boot_purged_id = Uuid::new_v4();
        std::fs::write(
            orphan_dir.join(format!("{boot_purged_id}.enc")),
            b"FE1 boot enc",
        )
        .expect("write boot enc");
        std::fs::write(
            orphan_dir.join(format!("{boot_purged_id}.txt")),
            b"boot plaintext PHI",
        )
        .expect("write boot txt");
        // Non-UUID user file must be left alone.
        let non_uuid = orphan_dir.join("notes.txt");
        std::fs::write(&non_uuid, b"user note").expect("write non-uuid");

        // 1. Manual purge cleans manual_rec's orphaned transcripts only.
        let manual_snap = {
            let conn = db.conn().expect("conn");
            let (all, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap");
            all.into_iter()
                .filter(|c| c.id == manual_rec.id)
                .collect::<Vec<_>>()
        };
        let outcome = purge_trash_snapshot(&db, tmp.path(), &manual_snap).expect("manual purge");
        assert_eq!(outcome.purged, vec![manual_rec.id]);
        assert!(!orphan_dir.join(format!("{}.enc", manual_rec.id)).exists());
        assert!(!orphan_dir.join(format!("{}.txt", manual_rec.id)).exists());
        assert!(orphan_dir.join(format!("{}.txt", keep_rec.id)).exists());

        // 2. Auto-purge batch cleans auto_rec's orphaned transcripts.
        {
            let conn = db.conn().expect("conn");
            let listing =
                RecordingsRepo::list_soft_deleted_older_than(&conn, 30, chrono::Utc::now())
                    .expect("list");
            let purged = purge_tombstone_batch(&conn, &listing, 30, tmp.path());
            assert_eq!(purged, vec![auto_rec.id]);
        }
        assert!(!orphan_dir.join(format!("{}.enc", auto_rec.id)).exists());
        assert!(!orphan_dir.join(format!("{}.txt", auto_rec.id)).exists());

        // 3. Boot sweep cleans boot_purged_id (in purged_recordings), keeps
        //    keep_rec (live) and non-UUID files.
        {
            let conn = db.conn().expect("conn");
            conn.execute(
                "INSERT INTO purged_recordings (id, purged_at) VALUES (?1, ?2)",
                rusqlite::params![boot_purged_id.to_string(), chrono::Utc::now().to_rfc3339()],
            )
            .expect("seed purged_recordings");
        }
        let swept = orphaned_transcripts_sweep(&db, tmp.path());
        assert_eq!(swept, 2, "both .enc and .txt for purged id cleaned");
        assert!(!orphan_dir.join(format!("{boot_purged_id}.enc")).exists());
        assert!(!orphan_dir.join(format!("{boot_purged_id}.txt")).exists());
        assert!(orphan_dir.join(format!("{}.enc", keep_rec.id)).exists());
        assert!(orphan_dir.join(format!("{}.txt", keep_rec.id)).exists());
        assert!(non_uuid.exists());
    }

    /// #6-MED-8 + Contract #9: `retention_sweep_tick_with_hooks` evicts purged
    /// recordings' retry drafts from `EditCoordinator` AND emits the
    /// `"recordings-retention-updated"` Tauri event with camelCase payload
    /// `{ purgedCount, trashedCount, purgedIds }`.
    #[test]
    fn retention_sweep_tick_evicts_retry_drafts_and_emits_event() {
        use std::sync::{Arc, Mutex};
        use tauri::Listener as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Database::open_in_memory().expect("db"));
        let co = crate::edit_coordinator::EditCoordinator::new(Arc::clone(&db));

        let (aged_trashed, old_active, fresh_active) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, Some(30));
            let aged_trashed = seed_days_old(&conn, 100, "purged.wav", tmp.path().join("p.wav"));
            seed_aged_tombstone(&conn, &aged_trashed, 40);
            let old_active = seed_days_old(&conn, 60, "old.wav", tmp.path().join("o.wav"));
            let fresh_active = seed_days_old(&conn, 1, "fresh.wav", tmp.path().join("f.wav"));
            (aged_trashed, old_active, fresh_active)
        };

        // Store retry drafts for aged_trashed (will be purged) and fresh_active (kept).
        let inc = Uuid::new_v4();
        co.store_retry_draft(
            Uuid::new_v4(),
            aged_trashed.id,
            inc,
            medical_db::content_identity::ContentField::SoapNote,
            "soap",
            "purged draft PHI",
            "{}",
            0,
            "{}",
            "ollama",
            "llama",
            "target_modified_since_start",
            "err",
        )
        .unwrap();
        co.store_retry_draft(
            Uuid::new_v4(),
            fresh_active.id,
            inc,
            medical_db::content_identity::ContentField::SoapNote,
            "soap",
            "active draft PHI",
            "{}",
            0,
            "{}",
            "ollama",
            "llama",
            "target_modified_since_start",
            "err",
        )
        .unwrap();
        assert_eq!(co.retry_draft_count(), 2);

        let app = tauri::test::mock_app();
        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        app.listen("recordings-retention-updated", move |event| {
            let val: serde_json::Value =
                serde_json::from_str(event.payload()).expect("valid json payload");
            captured_clone.lock().unwrap().push(val);
        });

        let outcome =
            retention_sweep_tick_with_hooks(&db, tmp.path(), Some(app.handle()), Some(&co));
        assert_eq!(outcome.purged_ids, vec![aged_trashed.id]);
        assert_eq!(outcome.trashed_count, 1);
        assert_eq!(outcome.trashed_ids, vec![old_active.id]);

        // Retry draft for purged recording evicted; active recording's draft kept.
        assert_eq!(co.retry_draft_count(), 1);
        assert_eq!(co.list_retry_drafts()[0].recording_id, fresh_active.id);

        // Event payload matches cross-layer camelCase contract.
        let events = captured.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["purgedCount"], 1);
        assert_eq!(events[0]["trashedCount"], 1);
        assert_eq!(
            events[0]["purgedIds"],
            serde_json::json!([aged_trashed.id.to_string()])
        );
        assert_eq!(
            events[0]["trashedIds"],
            serde_json::json!([old_active.id.to_string()])
        );

        // Second tick with zero purged & zero trashed emits NO event.
        let outcome2 =
            retention_sweep_tick_with_hooks(&db, tmp.path(), Some(app.handle()), Some(&co));
        assert!(outcome2.purged_ids.is_empty());
        assert_eq!(outcome2.trashed_count, 0);
        assert!(outcome2.trashed_ids.is_empty());
        assert_eq!(captured.lock().unwrap().len(), 1);
    }

    /// #6-LOW-12: Transient `FileCryptoError::Keychain` during `qualify_one`
    /// must NOT permanently downgrade a legacy FE1 WAV (no `audio_artifact_state`)
    /// into an unrecoverable plain `Unbound` intent.
    #[test]
    fn transient_keychain_error_defers_legacy_fe1_instead_of_stranding_unbound() {
        struct DenyAllKeychain;
        impl medical_security::keychain::SecretProvider for DenyAllKeychain {
            fn get_secret(
                &self,
                account: &str,
            ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
                Err(medical_security::keychain::KeychainError::Access(format!(
                    "keychain locked: {account}"
                )))
            }
            fn set_secret(
                &self,
                account: &str,
                _key: [u8; 32],
            ) -> medical_security::keychain::KeychainResult<()> {
                Err(medical_security::keychain::KeychainError::Access(format!(
                    "keychain locked: {account}"
                )))
            }
            fn delete_secret(
                &self,
                account: &str,
            ) -> medical_security::keychain::KeychainResult<()> {
                Err(medical_security::keychain::KeychainError::Access(format!(
                    "keychain locked: {account}"
                )))
            }
        }

        let _lock = medical_security::keychain::serial_test_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let fe1_audio = tmp.path().join("legacy-fe1.wav");
        let plain_audio = tmp.path().join("sibling-plain.wav");

        // Encrypt fe1_audio with a real key first, then lock the keychain.
        medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::fixed_db_key([0x77u8; 32]),
            || {
                medical_security::file_crypto::encrypt_file(&fe1_audio, b"RIFF encrypted PHI")
                    .expect("encrypt legacy fe1");
            },
        );
        std::fs::write(&plain_audio, b"RIFF sibling plaintext").expect("write plain");

        let db = Database::open_in_memory().expect("db");
        let (fe1_rec, plain_rec) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let fe1_rec = seed_days_old(&conn, 100, "legacy-fe1.wav", fe1_audio.clone());
            seed_aged_tombstone(&conn, &fe1_rec, 40);
            let plain_rec = seed_days_old(&conn, 100, "sibling-plain.wav", plain_audio.clone());
            seed_aged_tombstone(&conn, &plain_rec, 40);
            (fe1_rec, plain_rec)
        };

        // Under a locked/denied keychain:
        medical_security::keychain::with_test_provider(DenyAllKeychain, || {
            // 1. Manual purge_trash_snapshot aborts with Security error and
            //    leaves the legacy FE1 row untouched (no Unbound intent!).
            let fe1_snap = {
                let conn = db.conn().expect("conn");
                let (all, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap");
                all.into_iter()
                    .filter(|c| c.id == fe1_rec.id)
                    .collect::<Vec<_>>()
            };
            let err = purge_trash_snapshot(&db, tmp.path(), &fe1_snap)
                .expect_err("keychain-locked legacy FE1 must abort manual purge");
            assert_eq!(err.kind_str(), "Security");

            let conn = db.conn().expect("conn");
            assert!(row_exists(&conn, fe1_rec.id), "FE1 row stayed in Trash");
            assert!(fe1_audio.exists(), "FE1 audio untouched");
            assert!(
                ContentSyncRepo::get_pending_file_removals(&conn)
                    .expect("queue")
                    .is_empty(),
                "zero unrecoverable Unbound intents enqueued"
            );

            // 2. Auto-purge batch defers FE1 candidate while still purging
            //    sibling plaintext WAV cleanly.
            let listing =
                RecordingsRepo::list_soft_deleted_older_than(&conn, 30, chrono::Utc::now())
                    .expect("list");
            let purged = purge_tombstone_batch(&conn, &listing, 30, tmp.path());
            assert_eq!(purged, vec![plain_rec.id]);
            assert!(row_exists(&conn, fe1_rec.id), "FE1 row deferred in Trash");
            assert!(!row_exists(&conn, plain_rec.id), "sibling plaintext purged");
            assert!(!plain_audio.exists(), "sibling plaintext removed");
            assert!(
                ContentSyncRepo::get_pending_file_removals(&conn)
                    .expect("queue")
                    .is_empty(),
                "still zero Unbound intents for deferred FE1"
            );
        });

        // 3. Once keychain unlocks, manual purge succeeds and deletes FE1 cleanly!
        medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::fixed_db_key([0x77u8; 32]),
            || {
                let (snap, _) = {
                    let conn = db.conn().expect("conn");
                    RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap")
                };
                let outcome = purge_trash_snapshot(&db, tmp.path(), &snap).expect("purge unlocked");
                assert_eq!(outcome.purged, vec![fe1_rec.id]);
                assert!(!outcome.cleanup_pending);
                assert!(!outcome.cleanup_blocked);
                assert!(
                    !fe1_audio.exists(),
                    "FE1 audio cleanly unlinked once unlocked"
                );
            },
        );
    }

    /// #6-HIGH-5: `sweeps.rs` must never emit raw `DbError` / SQLite messages,
    /// `ArtifactGuardError` paths, or imported filenames into tracing logs.
    #[test]
    fn sweeps_phi_safe_logging_emits_no_raw_db_error_or_paths() {
        use std::sync::{Arc, Mutex};

        const PHI_SENTINEL: &str = "PHI-SWEEP-MARKER-JohnSmith-Cardiology";

        #[derive(Clone)]
        struct BufWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer_buf = Arc::clone(&buf);
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || BufWriter(Arc::clone(&writer_buf)))
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);

        let tmp = tempfile::tempdir().expect("tempdir");
        let phi_data_dir = tmp.path().join(format!("{PHI_SENTINEL}-dir"));
        let db = Database::open_in_memory().expect("db");
        {
            let conn = db.conn().expect("conn");
            // Corrupt settings value containing PHI_SENTINEL so load_config
            // fails with a DbError embedding PHI_SENTINEL.
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('app_config', ?1)",
                [format!("not-json-{PHI_SENTINEL}")],
            )
            .expect("seed corrupt config");
            // Corrupt pending_file_removals containing PHI_SENTINEL.
            conn.execute(
                "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_file_removals', ?1)",
                [format!("bad-json-{PHI_SENTINEL}")],
            )
            .expect("seed corrupt queue");
        }

        tracing::dispatcher::with_default(&dispatch, || {
            let _ = artifact_mutation_guard(&phi_data_dir);
            retention_sweep_tick(&db, tmp.path(), None);
            orphaned_wav_sweep(&db, tmp.path(), tmp.path());
        });

        let captured = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
        assert!(
            !captured.contains(PHI_SENTINEL),
            "sweeps.rs logs must NEVER emit PHI markers or raw error payloads, got:\n{captured}"
        );
        assert!(
            captured.contains("error_kind="),
            "PHI-safe error_kind discriminant must still be emitted, got:\n{captured}"
        );
    }

    #[test]
    fn user_dict_tombstone_sweep_prunes_only_expired_tombstones() {
        use medical_core::types::user_dict_entry::{UserDictEntry, deterministic_id};
        use medical_db::user_dictionary::UserDictionaryRepo;

        let db = Database::open_in_memory().expect("in-memory db");
        let expired_ts = (chrono::Utc::now() - chrono::Duration::days(400))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let recent_ts = (chrono::Utc::now() - chrono::Duration::days(10))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();

        {
            let conn = db.conn().expect("conn");
            UserDictionaryRepo::upsert(
                &conn,
                &UserDictEntry {
                    id: deterministic_id("olddeleted"),
                    word: "olddeleted".into(),
                    updated_at: expired_ts.clone(),
                    deleted_at: Some(expired_ts),
                },
            )
            .unwrap();
            UserDictionaryRepo::upsert(
                &conn,
                &UserDictEntry {
                    id: deterministic_id("recentdeleted"),
                    word: "recentdeleted".into(),
                    updated_at: recent_ts.clone(),
                    deleted_at: Some(recent_ts.clone()),
                },
            )
            .unwrap();
            UserDictionaryRepo::upsert(
                &conn,
                &UserDictEntry {
                    id: deterministic_id("activeword"),
                    word: "activeword".into(),
                    updated_at: recent_ts,
                    deleted_at: None,
                },
            )
            .unwrap();
        }

        let removed = user_dict_tombstone_sweep(&db);
        assert_eq!(removed, 1, "only the >365d tombstone should be pruned");

        let conn = db.conn().expect("conn");
        let remaining = UserDictionaryRepo::list_all(&conn).unwrap();
        let words: Vec<&str> = remaining.iter().map(|e| e.word.as_str()).collect();
        assert_eq!(words, vec!["activeword", "recentdeleted"]);
    }

    #[test]
    fn backup_sidecar_refresh_updates_stale_copy_when_schedule_installed() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let bin_dir = data_dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let plist = dir.path().join("com.cortexuvula.ferriscribe.backup.plist");
        std::fs::write(&plist, b"<plist/>").unwrap();

        let bundled = dir.path().join("bundled-ferriscribe-backup");
        std::fs::write(&bundled, b"sidecar-v2-bytes").unwrap();

        let staged = bin_dir.join("ferriscribe-backup");
        std::fs::write(&staged, b"sidecar-v1-stale").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let outcome = refresh_backup_sidecar_with(&data_dir, Some(&plist), Some(&bundled));
        assert_eq!(outcome, BackupSidecarRefreshOutcome::Refreshed);
        assert_eq!(std::fs::read(&staged).unwrap(), b"sidecar-v2-bytes");
        assert!(medical_backup::schedule::binary_copy_matches(
            &bundled, &staged
        ));

        // No temporary files left behind in bin/.
        let bin_entries: Vec<String> = std::fs::read_dir(&bin_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(bin_entries, vec!["ferriscribe-backup".to_string()]);
    }

    #[test]
    fn backup_sidecar_refresh_stages_missing_copy_when_schedule_installed() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let plist = dir.path().join("com.cortexuvula.ferriscribe.backup.plist");
        std::fs::write(&plist, b"<plist/>").unwrap();

        let bundled = dir.path().join("bundled-ferriscribe-backup");
        std::fs::write(&bundled, b"sidecar-v2-bytes").unwrap();

        let outcome = refresh_backup_sidecar_with(&data_dir, Some(&plist), Some(&bundled));
        assert_eq!(outcome, BackupSidecarRefreshOutcome::Refreshed);

        let staged = data_dir.join("bin").join("ferriscribe-backup");
        assert!(staged.is_file());
        assert_eq!(std::fs::read(&staged).unwrap(), b"sidecar-v2-bytes");
        assert!(medical_backup::schedule::binary_copy_matches(
            &bundled, &staged
        ));
    }

    #[test]
    fn backup_sidecar_refresh_skips_when_already_matching() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let bin_dir = data_dir.join("bin");

        let plist = dir.path().join("com.cortexuvula.ferriscribe.backup.plist");
        std::fs::write(&plist, b"<plist/>").unwrap();

        let bundled = dir.path().join("bundled-ferriscribe-backup");
        std::fs::write(&bundled, b"sidecar-v2-bytes").unwrap();

        let staged = medical_backup::schedule::sync_binary_copy_from(&bundled, &bin_dir)
            .unwrap()
            .into_path();
        #[cfg(unix)]
        let ino_before = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&staged).unwrap().ino()
        };

        let outcome = refresh_backup_sidecar_with(&data_dir, Some(&plist), Some(&bundled));
        assert_eq!(outcome, BackupSidecarRefreshOutcome::AlreadyCurrent);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                std::fs::metadata(&staged).unwrap().ino(),
                ino_before,
                "already-matching staged copy must not be rewritten"
            );
        }
    }

    #[test]
    fn backup_sidecar_refresh_skips_when_no_schedule_installed() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let missing_plist = dir.path().join("missing.plist");
        let bundled = dir.path().join("bundled-ferriscribe-backup");
        std::fs::write(&bundled, b"sidecar-v2-bytes").unwrap();

        // Case 1: neither plist nor bin/ exists -> skip without creating bin/.
        assert_eq!(
            refresh_backup_sidecar_with(&data_dir, Some(&missing_plist), Some(&bundled)),
            BackupSidecarRefreshOutcome::SkippedNoSchedule
        );
        assert_eq!(
            refresh_backup_sidecar_with(&data_dir, None, Some(&bundled)),
            BackupSidecarRefreshOutcome::SkippedNoSchedule
        );
        assert!(
            !data_dir.join("bin").exists(),
            "must not create bin/ when no backup schedule is installed"
        );

        // Case 2: leftover stale copy from a previously uninstalled schedule ->
        // still skip when no plist is installed.
        let bin_dir = data_dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let staged = bin_dir.join("ferriscribe-backup");
        std::fs::write(&staged, b"sidecar-v1-leftover").unwrap();
        assert_eq!(
            refresh_backup_sidecar_with(&data_dir, Some(&missing_plist), Some(&bundled)),
            BackupSidecarRefreshOutcome::SkippedNoSchedule
        );
        assert_eq!(std::fs::read(&staged).unwrap(), b"sidecar-v1-leftover");
    }

    #[test]
    fn backup_sidecar_refresh_graceful_noop_when_bundled_sidecar_missing() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let bin_dir = data_dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let plist = dir.path().join("com.cortexuvula.ferriscribe.backup.plist");
        std::fs::write(&plist, b"<plist/>").unwrap();

        let staged = bin_dir.join("ferriscribe-backup");
        std::fs::write(&staged, b"sidecar-v1-existing").unwrap();

        assert_eq!(
            refresh_backup_sidecar_with(&data_dir, Some(&plist), None),
            BackupSidecarRefreshOutcome::SkippedNoBundledSidecar
        );

        let absent_bundled = dir.path().join("nonexistent-sidecar");
        assert_eq!(
            refresh_backup_sidecar_with(&data_dir, Some(&plist), Some(&absent_bundled)),
            BackupSidecarRefreshOutcome::SkippedNoBundledSidecar
        );

        // Existing staged copy remains untouched.
        assert_eq!(std::fs::read(&staged).unwrap(), b"sidecar-v1-existing");
    }

    #[test]
    fn backup_sidecar_refresh_handles_io_error_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let plist = dir.path().join("com.cortexuvula.ferriscribe.backup.plist");
        std::fs::write(&plist, b"<plist/>").unwrap();

        let bundled = dir.path().join("bundled-ferriscribe-backup");
        std::fs::write(&bundled, b"sidecar-v2-bytes").unwrap();

        // Block `<data_dir>/bin` with a regular file so `create_dir_all` fails
        // deterministically on every OS (even if tests run as root).
        std::fs::write(data_dir.join("bin"), b"not-a-directory").unwrap();

        let outcome = refresh_backup_sidecar_with(&data_dir, Some(&plist), Some(&bundled));
        assert_eq!(outcome, BackupSidecarRefreshOutcome::Failed);
    }

    /// #28.1 regression: the async post-retention-purge cleanup block in
    /// `sweeps.rs` must evict unsettled edit operations from `EditCoordinator`
    /// alongside clearing legacy `pending_edit`, unblocking the closing
    /// frontier after the background retention sweeper purges a recording.
    #[tokio::test]
    async fn post_retention_purge_cleanup_evicts_edit_operations_and_unblocks_frontier() {
        use crate::edit_coordinator::{EditCoordinator, RegisterRequest, TrustedContext};
        use medical_db::content_identity::{ContentField, ContentIdentityRepo};

        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let co = Arc::new(EditCoordinator::new(Arc::clone(&db)));

        let rec = Recording::new("aged-trash.wav", tmp.path().join("aged-trash.wav"));
        let inc = {
            let conn = db.conn().unwrap();
            RecordingsRepo::insert(&conn, &rec).unwrap();
            let inc = ContentIdentityRepo::snapshot(&conn, &rec.id)
                .unwrap()
                .incarnation;
            seed_aged_tombstone(&conn, &rec, 45);
            inc
        };

        let ctx = TrustedContext {
            webview_label: "main".into(),
        };
        let session = co.begin_session(&ctx).await.unwrap();
        co.ready_frontier(&ctx, session.session_id).await.unwrap();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: Uuid::new_v4(),
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation: inc,
                field: ContentField::SoapNote,
                sequence: "1".into(),
                expected_generation: "0".into(),
                value: "unsettled edit PHI on aged trashed recording".into(),
            },
        )
        .await
        .unwrap();

        let pending_edit = Arc::new(tokio::sync::Mutex::new(Some(crate::state::PendingEdit {
            recording_id: rec.id.to_string(),
            field: "soap_note".into(),
            value: "legacy pending PHI".into(),
        })));

        // Sync retention tick purges the aged tombstone.
        let outcome =
            retention_sweep_tick_with_hooks::<tauri::Wry>(&db, tmp.path(), None, Some(co.as_ref()));
        assert_eq!(outcome.purged_ids, vec![rec.id]);

        // Async post-tick cleanup evicts edit operations + legacy pending_edit.
        post_retention_purge_cleanup(
            &db,
            Some(&co),
            Some(&pending_edit),
            None,
            outcome.purged_ids,
        )
        .await;

        assert!(pending_edit.lock().await.is_none());

        // Closing frontier must now flush and commit cleanly.
        let (attempt, owner) = co.begin_frontier().await.unwrap();
        assert!(owner);
        co.acknowledge_frontier(&ctx, attempt).await.unwrap();
        let mut flush_rx = co.start_frontier_flush(attempt).await.unwrap();
        let settled = flush_rx.wait_for(|v| v.is_some()).await.unwrap().unwrap();
        assert!(settled, "frontier flush must report settled after cleanup");
        co.commit_frontier(attempt)
            .await
            .expect("commit_frontier must succeed after retention purge cleanup");
    }

    /// #9.3: when `AudioArtifactsRepo::finalize` fails for a `PENDING` row,
    /// `verify_and_ensure_evidence` must return `false` so
    /// `encryption_pending_sweep` keeps `encryption_pending = 1` for retry
    /// instead of permanently stranding `audio_artifact_state` in `PENDING`.
    #[test]
    fn encryption_pending_sweep_keeps_flag_when_artifact_finalize_fails() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0x55u8; 32]);
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("pending-finalize-fail.wav");
        medical_security::file_crypto::encrypt_file(&wav_path, b"RIFFfakewavbytes").unwrap();

        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new("pending-finalize-fail.wav", wav_path.clone());
            RecordingsRepo::insert(&conn, &rec).unwrap();
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                [rec.id.to_string()],
            )
            .unwrap();
            let reservation = AudioArtifactsRepo::reserve(
                &conn,
                &rec.id,
                medical_db::audio_artifacts::AudioObligation::Required,
                medical_db::audio_artifacts::AudioPlacement::RequiredHere,
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            AudioArtifactsRepo::publish_binding(
                &conn,
                &rec.id,
                &rec.audio_path,
                Some(rec.audio_path.metadata().unwrap().len()),
                &reservation.generation,
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            // Simulate a transient DB failure during `AudioArtifactsRepo::finalize`.
            conn.execute_batch(
                "CREATE TRIGGER fail_artifact_finalize
                 BEFORE UPDATE ON audio_artifact_state
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated finalize failure');
                 END;",
            )
            .unwrap();
            rec
        };

        // Sweep must NOT clear `encryption_pending = 0` while finalize fails.
        encryption_pending_sweep(&db, tmp.path());
        {
            let conn = db.conn().expect("conn");
            let pending = RecordingsRepo::list_encryption_pending(&conn).unwrap();
            assert!(
                pending.iter().any(|(id, _)| *id == rec.id),
                "encryption_pending must stay 1 when AudioArtifactsRepo::finalize fails"
            );
            let st = AudioArtifactsRepo::state(&conn, &rec.id).unwrap().unwrap();
            assert_eq!(st.lifecycle, AudioLifecycle::Pending);

            // Drop the fault trigger — next sweep must finalize AND clear flag.
            conn.execute_batch("DROP TRIGGER fail_artifact_finalize;")
                .unwrap();
        }

        encryption_pending_sweep(&db, tmp.path());
        {
            let conn = db.conn().expect("conn");
            let pending = RecordingsRepo::list_encryption_pending(&conn).unwrap();
            assert!(
                !pending.iter().any(|(id, _)| *id == rec.id),
                "encryption_pending must clear once finalize succeeds"
            );
            let st = AudioArtifactsRepo::state(&conn, &rec.id).unwrap().unwrap();
            assert_eq!(st.lifecycle, AudioLifecycle::Finalized);
            assert!(st.ciphertext_sha256.is_some());
        }
    }

    /// H1 end-to-end backend test: when `shred_and_unlink` fails on unlink
    /// (e.g., read-only parent directory `EACCES`), the original bytes stay
    /// intact (`cleanup_pending == true`, `cleanup_blocked == false`), and
    /// once permissions recover `pending_file_removals_sweep` succeeds cleanly.
    #[cfg(unix)]
    #[test]
    fn h1_shred_unlink_failure_recovers_via_pending_file_removals_sweep() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let rec_dir = tmp.path().join("readonly_parent");
        std::fs::create_dir(&rec_dir).unwrap();
        let audio = rec_dir.join("visit-ro.wav");
        let orig_bytes = b"RIFF plaintext audio under read-only parent";
        std::fs::write(&audio, orig_bytes).unwrap();

        let db = Database::open_in_memory().expect("db");
        let rec = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            seed_purge_now_row(&conn, "visit-ro.wav", audio.clone(), 0)
        };
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap")
        };

        // Make parent directory read+execute only (0o500): file itself is
        // readable/writable, so preflight qualifies it, while `unlinkat` fails
        // with EACCES.
        std::fs::set_permissions(&rec_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let restore_guard = RestorePerms(rec_dir.clone());

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge commits");
        assert_eq!(outcome.purged, vec![rec.id]);
        assert!(
            outcome.cleanup_pending,
            "EACCES on unlink must leave cleanup pending"
        );
        assert!(
            !outcome.cleanup_blocked,
            "EACCES on unlink must NOT permanently block"
        );
        assert!(
            audio.exists(),
            "file remains on disk while parent is read-only"
        );
        assert_eq!(
            std::fs::read(&audio).unwrap(),
            orig_bytes,
            "H1: failed unlink must preserve original bytes so retry SHA-256 matches"
        );

        // Restore write permission on parent directory and retry drain.
        drop(restore_guard);
        let conn = db.conn().expect("conn");
        pending_file_removals_sweep(&conn, tmp.path());
        assert!(!audio.exists(), "retry drain must unlink and shred cleanly");
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .expect("queue")
                .is_empty(),
            "retry drain must ack the intent"
        );
    }

    /// H2: Legacy (non-finalized) recordings defer on `Busy` artifact guard
    /// and `ParentNotFound` (unmounted dir) rather than silently downgrading
    /// into permanently-blocked plain `Unbound` intents.
    #[test]
    fn h2_legacy_rows_defer_on_busy_guard_and_unmounted_parent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let legacy_audio = tmp.path().join("legacy-busy.wav");
        std::fs::write(&legacy_audio, b"RIFF legacy busy test").unwrap();
        let unmounted_audio = tmp
            .path()
            .join("unmounted-drive")
            .join("legacy-unmounted.wav");

        let db = Database::open_in_memory().expect("db");
        let (busy_rec, unmounted_rec) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let busy_rec = seed_days_old(&conn, 100, "legacy-busy.wav", legacy_audio.clone());
            seed_aged_tombstone(&conn, &busy_rec, 40);
            let unmounted_rec =
                seed_days_old(&conn, 100, "legacy-unmounted.wav", unmounted_audio.clone());
            seed_aged_tombstone(&conn, &unmounted_rec, 40);
            (busy_rec, unmounted_rec)
        };

        // 1. Busy artifact guard (e.g. concurrent backup holding Capture):
        //    manual purge aborts cleanly BEFORE DB deletion; auto-purge skips it.
        {
            let _capture = try_acquire_artifact_guard(tmp.path(), ArtifactAccess::Capture)
                .expect("capture guard");
            let busy_snap = {
                let conn = db.conn().expect("conn");
                let (all, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap");
                all.into_iter()
                    .filter(|c| c.id == busy_rec.id)
                    .collect::<Vec<_>>()
            };
            let err = purge_trash_snapshot(&db, tmp.path(), &busy_snap)
                .expect_err("busy guard on legacy row must abort manual purge");
            assert_eq!(err.kind_str(), "Audio");

            let conn = db.conn().expect("conn");
            assert!(row_exists(&conn, busy_rec.id), "row kept in Trash");
            assert!(legacy_audio.exists(), "audio untouched");
            assert!(
                ContentSyncRepo::get_pending_file_removals(&conn)
                    .expect("queue")
                    .is_empty(),
                "zero plain Unbound intents enqueued"
            );

            // Auto-purge defers legacy candidate under Busy guard too.
            let listing =
                RecordingsRepo::list_soft_deleted_older_than(&conn, 30, chrono::Utc::now())
                    .expect("list");
            let purged = purge_tombstone_batch(&conn, &listing, 30, tmp.path());
            assert!(
                purged.is_empty(),
                "legacy rows deferred while busy/unmounted"
            );
            assert!(
                ContentSyncRepo::get_pending_file_removals(&conn)
                    .expect("queue")
                    .is_empty()
            );
        }

        // 2. Unmounted parent dir (`ParentNotFound`) on legacy row:
        //    manual purge aborts cleanly BEFORE DB deletion.
        let unmounted_snap = {
            let conn = db.conn().expect("conn");
            let (all, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap");
            all.into_iter()
                .filter(|c| c.id == unmounted_rec.id)
                .collect::<Vec<_>>()
        };
        let err = purge_trash_snapshot(&db, tmp.path(), &unmounted_snap)
            .expect_err("unmounted parent on legacy row must abort manual purge");
        assert_eq!(err.kind_str(), "Audio");
        {
            let conn = db.conn().expect("conn");
            assert!(row_exists(&conn, unmounted_rec.id));
            assert!(
                ContentSyncRepo::get_pending_file_removals(&conn)
                    .expect("queue")
                    .is_empty()
            );
        }
    }

    /// H2 eligibility filter: an already-restored legacy FE1 row still present
    /// in a stale snapshot must NEVER be opened/decrypted or abort purging
    /// other eligible Trash rows when the keychain is locked.
    #[test]
    fn h2_restored_legacy_fe1_under_locked_keychain_does_not_abort_eligible_rows() {
        struct DenyAllKeychain;
        impl medical_security::keychain::SecretProvider for DenyAllKeychain {
            fn get_secret(
                &self,
                account: &str,
            ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
                Err(medical_security::keychain::KeychainError::Access(format!(
                    "locked: {account}"
                )))
            }
            fn set_secret(
                &self,
                account: &str,
                _secret: [u8; 32],
            ) -> medical_security::keychain::KeychainResult<()> {
                Err(medical_security::keychain::KeychainError::Access(format!(
                    "locked: {account}"
                )))
            }
            fn delete_secret(
                &self,
                account: &str,
            ) -> medical_security::keychain::KeychainResult<()> {
                Err(medical_security::keychain::KeychainError::Access(format!(
                    "locked: {account}"
                )))
            }
        }

        let _lock = medical_security::keychain::serial_test_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let restored_fe1 = tmp.path().join("restored-fe1.wav");
        let eligible_plain = tmp.path().join("eligible-plain.wav");

        medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::fixed_db_key([0x66u8; 32]),
            || {
                medical_security::file_crypto::encrypt_file(&restored_fe1, b"RIFF restored FE1")
                    .expect("encrypt");
            },
        );
        std::fs::write(&eligible_plain, b"RIFF eligible plain").unwrap();

        let db = Database::open_in_memory().expect("db");
        let (restored_rec, eligible_rec) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            let r1 = seed_purge_now_row(&conn, "restored-fe1.wav", restored_fe1.clone(), 0);
            let r2 = seed_purge_now_row(&conn, "eligible-plain.wav", eligible_plain.clone(), 0);
            (r1, r2)
        };

        // Preview snapshot contains BOTH rows.
        let (snapshot, _) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap")
        };
        assert_eq!(snapshot.len(), 2);

        // User restores the legacy FE1 row before clicking Confirm.
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::restore(&conn, &restored_rec.id).expect("restore");
        }

        // Under a locked keychain, purging the stale snapshot must succeed:
        // restored_rec is reported as `changed` (never touched by preflight),
        // while eligible_rec is purged cleanly!
        medical_security::keychain::with_test_provider(DenyAllKeychain, || {
            let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot)
                .expect("restored legacy FE1 must not abort purge of eligible rows");
            assert_eq!(outcome.purged, vec![eligible_rec.id]);
            assert_eq!(outcome.changed, vec![restored_rec.id]);
            assert!(!eligible_plain.exists(), "eligible audio removed");
            assert!(restored_fe1.exists(), "restored audio untouched");
        });
    }

    /// L5a + M4: canonical-alias surviving owner excludes the aliased path
    /// from `pending_file_removals` during `purge_trash_snapshot` (zero
    /// `cleanup_blocked`, surviving file intact), and `remaining_protected`
    /// reports pre-existing mid-encryption trashed rows honestly.
    #[test]
    fn l5a_alias_owner_excluded_and_m4_remaining_protected_reported() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(tmp.path().join("dot")).unwrap();
        let real_audio = tmp.path().join("shared-alias.wav");
        let alias_audio = tmp.path().join("dot/../shared-alias.wav");
        std::fs::write(&real_audio, b"RIFF shared canonical audio").unwrap();

        let db = Database::open_in_memory().expect("db");
        let (purged_rec, active_owner, encrypting_trashed) = {
            let conn = db.conn().expect("conn");
            set_retention_days(&conn, None);
            // Trashed row uses real path; surviving active owner uses canonical alias.
            let p = seed_purge_now_row(&conn, "shared-alias.wav", real_audio.clone(), 0);
            let active = seed_days_old(&conn, 1, "shared-alias-2.wav", alias_audio);
            let enc = seed_purge_now_row(
                &conn,
                "still-encrypting.wav",
                tmp.path().join("still-encrypting.wav"),
                0,
            );
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                [enc.id.to_string()],
            )
            .unwrap();
            (p, active, enc)
        };

        let (snapshot, preview_protected) = {
            let conn = db.conn().expect("conn");
            RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap")
        };
        assert_eq!(preview_protected, 1);
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].id, purged_rec.id);

        let outcome = purge_trash_snapshot(&db, tmp.path(), &snapshot).expect("purge ok");
        assert_eq!(outcome.purged, vec![purged_rec.id]);
        assert!(!outcome.cleanup_pending);
        assert!(
            !outcome.cleanup_blocked,
            "alias-owned path must not enqueue blocked intent"
        );
        assert!(outcome.blocked_by_category.is_empty());
        assert_eq!(
            outcome.remaining_protected, 1,
            "M4: pre-existing encrypting trashed row must be reported in remaining_protected"
        );
        assert!(
            real_audio.exists(),
            "surviving alias owner's audio preserved"
        );

        let conn = db.conn().expect("conn");
        assert!(row_exists(&conn, active_owner.id));
        assert!(row_exists(&conn, encrypting_trashed.id));
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .expect("queue")
                .is_empty(),
            "L5a: no stale Blocked intent enqueued for alias-owned path"
        );
    }

    /// M3: `orphaned_enc_sweep` must preserve `{uuid}.enc` artifacts queued in
    /// `pending_file_removals` (including blocked legacy/unbound intents),
    /// skip symlinks, and fail closed when `pending_file_removals` is corrupt.
    #[test]
    fn m3_orphaned_enc_sweep_protects_queued_intents_symlinks_and_corrupt_queue() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let recordings_dir = tmp.path().join("recordings");
        std::fs::create_dir(&recordings_dir).unwrap();

        let queued_id = Uuid::new_v4();
        let queued_enc = recordings_dir.join(format!("{queued_id}.enc"));
        std::fs::write(&queued_enc, b"FE1 queued unbound enc").unwrap();
        backdate(&queued_enc);

        let true_orphan_id = Uuid::new_v4();
        let true_orphan_enc = recordings_dir.join(format!("{true_orphan_id}.enc"));
        std::fs::write(&true_orphan_enc, b"FE1 genuine orphan enc").unwrap();
        backdate(&true_orphan_enc);

        #[cfg(unix)]
        let (symlink_target, symlink_enc) = {
            let target = tmp.path().join("external-target.enc");
            std::fs::write(&target, b"FE1 do not touch").unwrap();
            let link = recordings_dir.join(format!("{}.enc", Uuid::new_v4()));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            (target, link)
        };

        let db = Database::open_in_memory().expect("db");

        // 1. Corrupt queue -> fail closed (even true_orphan_enc must survive).
        {
            let conn = db.conn().expect("conn");
            conn.execute(
                "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_file_removals', '{corrupt')",
                [],
            )
            .unwrap();
        }
        orphaned_enc_sweep(&db, &recordings_dir, tmp.path());
        assert!(
            true_orphan_enc.exists(),
            "corrupt pending_file_removals must fail closed"
        );
        assert!(queued_enc.exists());

        // 2. Valid legacy unbound intent for `queued_enc` -> `queued_enc` and
        //    symlink survive while genuine rowless orphan is cleaned up.
        {
            let conn = db.conn().expect("conn");
            seed_legacy_queue(&conn, &[queued_enc.to_str().unwrap()]);
        }
        orphaned_enc_sweep(&db, &recordings_dir, tmp.path());
        assert!(
            queued_enc.exists(),
            "M3: queued {{uuid}}.enc must never be deleted by orphaned_enc_sweep"
        );
        assert!(
            !true_orphan_enc.exists(),
            "genuine rowless unqueued .enc orphan is still cleaned"
        );
        #[cfg(unix)]
        {
            assert!(
                std::fs::symlink_metadata(&symlink_enc).is_ok(),
                "M3: symlink .enc must be skipped"
            );
            assert!(symlink_target.exists(), "symlink target untouched");
        }
    }
}
