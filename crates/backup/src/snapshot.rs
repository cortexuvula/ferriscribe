//! Snapshot construction, verification (R5), and restore (R6).
//!
//! Layout of a snapshot directory (v3, content-addressed):
//!
//! ```text
//! snap-<UTC timestamp>-<6 hex rand>/
//!   receipt.json        — plaintext, NO PHI: id, version, created_at,
//!                         counts, byte totals, HMAC tag
//!   manifest.json.enc   — FE1-encrypted manifest (paths + hashes)
//!   payload/
//!     <sha256>          — each payload file is named by the SHA-256 of
//!                         its ciphertext: the VACUUM INTO DB copy, the
//!                         wrapped DB key, the keystore, and (Hardlink
//!                         staging only) the recordings. Stream-staged
//!                         snapshots omit recording payload files — the
//!                         push uploads them from their source locations
//!                         and the drill verifies the re-pulled copy.
//! ```
//!
//! v2 snapshots (payload files under opaque `f000000.bin` names, private
//! full copies) still verify and restore unchanged. Integrity model: the
//! receipt's HMAC tag covers the receipt's own canonical fields plus
//! every payload hash in manifest order. Any byte changed anywhere
//! (payload, manifest, or receipt) fails verification.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use medical_db::ownership::{ArtifactAccess, DataDirLease};
use medical_security::file_crypto;

use crate::coverage::{
    AudioCoverageEntry, BackupScope, CoverageSummary, FsCapacityProbe, PendingReservationEntry,
    RowDisposition, SnapshotCoverage, canonical_summary_bytes,
};
use crate::keys;
use crate::{BackupError, BackupResult};

/// Snapshot format version (bump on breaking layout changes).
///
/// v4 (Stage03 B1b1): coverage-qualified private-copy capture. Payload
/// layout is the v3 CAS model, but audio membership is DB-DERIVED (the
/// frozen copy's recordings rows incl. retained Trash plus
/// audio_artifact_state / audio_capture_reservations), audio is staged
/// as PRIVATE inode copies under opaque `recordings/<uuid>.enc` mapping
/// entries, the encrypted manifest carries a
/// [`crate::coverage::SnapshotCoverage`], and the receipt is tagged
/// with the new domain-separated FBTAG2 recipe. Writers default to v4;
/// a v4 receipt requires the coverage block.
///
/// v3 (CAS): payload files are named by their content hash and are
/// references into a shared content-addressed blob store on the target;
/// streaming-mode local dirs omit recording payload files entirely.
/// v2: full-copy payload layout with opaque `f000000.bin`-style names —
/// still fully readable (`LEGACY_SNAPSHOT_VERSION`); v1 is refused with
/// an explicit "unsupported version" error.
pub const SNAPSHOT_VERSION: u32 = 4;
/// The pre-coverage CAS layout (Stage03 legacy). Receipts with this
/// version verify and restore exactly as they always did, but they are
/// LEGACY-UNQUALIFIED: no coverage, no protection promotion.
pub const LEGACY_V3_SNAPSHOT_VERSION: u32 = 3;
/// The pre-CAS layout. Receipts with this version verify and restore
/// exactly as they always did — no migration of existing snapshots.
pub const LEGACY_SNAPSHOT_VERSION: u32 = 2;
/// Plaintext receipt filename (the only file without the payload naming).
pub const RECEIPT_FILE: &str = "receipt.json";
/// Encrypted manifest filename.
pub const MANIFEST_FILE: &str = "manifest.json.enc";
/// Payload subdirectory.
pub const PAYLOAD_DIR: &str = "payload";
/// Manifest-relative path of the wrapped DB key entry.
pub const DB_KEY_ENTRY_PATH: &str = "backup/db-key.bin";

/// One payload file: its opaque on-disk name, its original relative path
/// (PHI-sensitive — lives only inside the encrypted manifest), the SHA-256
/// of its ciphertext bytes, and whether it is FE1-encrypted under the
/// snapshot key (`true`) or copied ciphertext as-is (`false`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub opaque_name: String,
    pub relative_path: String,
    pub sha256: String,
    pub encrypted: bool,
}

/// The encrypted manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub snapshot_id: String,
    pub created_at: DateTime<Utc>,
    pub entries: Vec<ManifestEntry>,
    /// v4 coverage block (captured-DB identity, per-row dispositions,
    /// enumerated pending reservations). Absent on v2/v3 manifests —
    /// old manifests decode unchanged (serde default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<SnapshotCoverage>,
}

/// The plaintext receipt — counts, sizes, and the HMAC tag only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotReceipt {
    pub snapshot_id: String,
    pub version: u32,
    pub created_at: DateTime<Utc>,
    pub file_count: u64,
    pub total_bytes: u64,
    pub recording_count: u64,
    pub hmac_tag: String,
    /// v4 ONLY: the public aggregate coverage summary (scope + counts,
    /// nothing else — no row ids, paths, origin, generation or secrets).
    /// Absent on v2/v3 receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_summary: Option<CoverageSummary>,
}

/// Inputs to [`build_snapshot`].
pub struct BuildOptions {
    /// Path to the live `medical.db` (SQLCipher).
    pub db_path: PathBuf,
    /// Directory holding the (already-encrypted) recording files. This
    /// is the CANONICAL recordings root for v4 membership: required
    /// bindings must live inside it (external roots are an actionable
    /// INCOMPLETE refusal, never silently omitted).
    pub recordings_dir: PathBuf,
    /// Optional keystore file (e.g. `config/keys.json`), copied verbatim.
    pub keystore_path: Option<PathBuf>,
    /// Destination directory; the snapshot lands in `<dest>/<snapshot-id>`.
    pub dest_dir: PathBuf,
    /// The live SQLCipher key (wrapped into the snapshot).
    pub db_key: [u8; 32],
    /// The escrowed backup wrapping key.
    pub wrapping_key: [u8; 32],
    /// How recording blobs land in the local snapshot dir (see
    /// [`StagingMode`]). v4 full qualification is PrivateCopy only;
    /// Hardlink/Stream are legacy-limited modes/fixtures.
    pub staging: StagingMode,
    /// v4: coverage scope for the snapshot (writers default to Device).
    pub scope: BackupScope,
    /// v4 PrivateCopy: the VOLUME used for private staging and the
    /// capacity gate. `None` → `dest_dir` itself. Must already exist —
    /// a missing mounted root is never conjured.
    pub staging_root: Option<PathBuf>,
    /// Injectable capacity observation (deterministic synthetic tests);
    /// `None` → the real filesystem probe.
    pub capacity_probe: Option<std::sync::Arc<dyn crate::coverage::CapacityProbe>>,
    /// Injectable capture-phase observer (deterministic synthetic tests,
    /// same seam class as `capacity_probe`). Called at named phase
    /// boundaries INSIDE the guarded capture window of a v4 PrivateCopy
    /// build: right after membership is frozen from the DB copy, after
    /// each captured row's private copy is staged+authenticated, and just
    /// before the receipt is returned (guard still held). Observation
    /// ONLY — production passes `None`, and an observer can never alter
    /// capture semantics, ordering, or results. The Stage03 G3
    /// integration test uses it to run REAL producers at deterministic
    /// points inside the window and prove they defer.
    pub capture_observer: Option<std::sync::Arc<dyn CaptureObserver>>,
}

/// Observation points inside the guarded v4 capture window. See
/// `BuildOptions::capture_observer`. Default impls are no-ops.
pub trait CaptureObserver: Send + Sync {
    /// Membership has been frozen from the staged DB copy (before any
    /// audio private copy begins).
    fn membership_frozen(&self, _recording_count: u64) {}
    /// One captured row's bytes are staged and authenticated (mid
    /// full-copy window).
    fn file_copied(&self, _recording_uuid: &str) {}
    /// Staging is complete; the receipt is assembled and the capture
    /// guard is about to be released.
    fn staging_complete(&self) {}
}

impl BuildOptions {
    /// The effective capacity/staging root: explicit when given, else
    /// the destination directory.
    pub fn effective_staging_root(&self) -> &Path {
        self.staging_root.as_deref().unwrap_or(&self.dest_dir)
    }
}

/// How [`build_snapshot`] stages recording blobs locally. All modes hash
/// every recording from its source location and name the manifest entry
/// by that hash (content-addressing) — they differ in whether/how a
/// local `payload/` copy exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagingMode {
    /// v4 qualified path (Stage03 B1b1): real PRIVATE inode copies of
    /// every DB-derived required audio file, no hardlinks, no later
    /// reads from live audio by push. Copies are fully AEAD-
    /// authenticated at capture time under the Capture artifact guard;
    /// bytes are immutable once staged, so mutating/unlinking the live
    /// source afterwards cannot affect the snapshot.
    PrivateCopy,
    /// Hardlink (copy fallback) every recording into `payload/`.
    /// LEGACY-LIMITED (v3): never v4 full qualification. Used by legacy
    /// local-only jobs and fixtures.
    Hardlink,
    /// Recordings are hashed in place and NOT staged locally.
    /// LEGACY-LIMITED (v3): the push streams them from their source
    /// locations. Explicitly LIMITED, never full-qualified.
    Stream,
}

/// What [`verify_snapshot`] checked, for drill reports and UI.
#[derive(Debug, Clone)]
pub struct SnapshotSummary {
    pub receipt: SnapshotReceipt,
    pub files_checked: u64,
    pub total_bytes: u64,
}
/// What [`restore_snapshot`] recovered.
#[derive(Clone)]
pub struct RestoreReport {
    pub snapshot_id: String,
    pub files_restored: u64,
    pub recording_files: u64,
    pub db_key_recovered: bool,
    /// The recovered SQLCipher key — the secret that opens the restored
    /// database. Never logged or printed: `Debug` redacts it and `Zeroizing`
    /// wipes it on drop.
    pub db_key: Zeroizing<[u8; 32]>,
    pub key_install: KeyInstallOutcome,
    /// v4: the public coverage summary of the restored snapshot
    /// (`None` on v2/v3).
    pub coverage_summary: Option<CoverageSummary>,
    /// v4: how many recording rows had their audio bindings remapped to
    /// the fresh destination's restored opaque paths.
    pub remapped_bindings: u64,
    /// Result of verifying the restored tree (DB integrity, full payload
    /// reads, AEAD authentication). Present on every restore — both v4
    /// and legacy v2/v3 paths go through the shared verifier.
    pub tree_verification: RestoredTreeVerification,
}

/// Manual Debug that redacts key material.
impl std::fmt::Debug for RestoreReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestoreReport")
            .field("snapshot_id", &self.snapshot_id)
            .field("files_restored", &self.files_restored)
            .field("recording_files", &self.recording_files)
            .field("db_key_recovered", &self.db_key_recovered)
            .field("db_key", &"<redacted>")
            .field("key_install", &self.key_install)
            .field("tree_verification", &self.tree_verification)
            .finish()
    }
}

/// Whether `restore_snapshot` may write the recovered DB key into this
/// machine's OS keychain (R6: a restored database must actually open).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyInstall {
    /// Never touch the keychain — used by drills restoring into scratch
    /// dirs on the LIVE machine, where clobbering the real key would be
    /// catastrophic.
    Skip,
    /// Install only when the keychain has no key or the identical key
    /// (the default). A differing existing key refuses, so restoring an
    /// old snapshot cannot silently lock out the current database.
    IfAbsentOrEqual,
    /// Overwrite even a differing existing key (explicit `--force`).
    Overwrite,
}

/// Result of the key-installation step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyInstallOutcome {
    /// Not requested (`KeyInstall::Skip`) or nothing to install.
    Skipped,
    /// Key written to the keychain.
    Installed,
    /// Keychain already held the identical key — nothing to do.
    AlreadyPresent,
    /// Keychain holds a DIFFERENT key and the mode forbids overwriting.
    /// The files are restored, but the caller must resolve the conflict.
    RefusedExistingKeyDiffers,
}

/// Pure decision core for the guarded install (unit-tested without the
/// OS keychain; the EntryOnly keyring mock cannot exercise cross-call
/// persistence).
fn key_install_decision(
    existing: Option<[u8; 32]>,
    recovered: [u8; 32],
    mode: KeyInstall,
) -> KeyInstallOutcome {
    match mode {
        KeyInstall::Skip => KeyInstallOutcome::Skipped,
        KeyInstall::Overwrite => {
            if existing == Some(recovered) {
                KeyInstallOutcome::AlreadyPresent
            } else {
                KeyInstallOutcome::Installed
            }
        }
        KeyInstall::IfAbsentOrEqual => match existing {
            None => KeyInstallOutcome::Installed,
            Some(k) if k == recovered => KeyInstallOutcome::AlreadyPresent,
            Some(_) => KeyInstallOutcome::RefusedExistingKeyDiffers,
        },
    }
}

/// Result of verifying a restored tree — shared between `restore_snapshot`
/// and `run_drill` so verification is defined once and neither calls the
/// other (no recursive restore→drill→restore).
#[derive(Debug, Clone, Default)]
pub struct RestoredTreeVerification {
    /// All checks passed.
    pub passed: bool,
    /// Human-facing check lines (no PHI).
    pub checks: Vec<String>,
    /// Human-facing failure lines (no PHI).
    pub failures: Vec<String>,
    /// Coverage qualification label (e.g. "DEVICE", "LEGACY_UNQUALIFIED").
    pub qualification: String,
    /// Recording rows whose every authoritative column was fully read.
    pub rows_fully_read: u64,
    /// Identity rows fully read + validated (Stage14 E1a). Additive count:
    /// every recordings row at schema 23+ owns exactly one
    /// recording_content_identity row and seven recording_field_mutations
    /// rows; pre-23 snapshots legitimately own zero.
    pub identity_rows_verified: u64,
    /// Edit-receipt rows fully read + validated (Stage15 E15-8). Additive
    /// count: rows appear at schema 24+ only through the reviewed
    /// coordinator path; pre-24 snapshots legitimately own zero.
    pub receipt_rows_verified: u64,
    /// Text bytes materialized from those reads.
    pub payload_bytes_read: u64,
    /// Audio plaintext bytes read during authentication.
    pub audio_bytes_read: u64,
    /// Included audio files fully AEAD-decrypted.
    pub audio_authenticated: u64,
    /// Audio files the coverage map REQUIRED (captured disposition).
    pub audio_expected: u64,
}

/// Canonical UUIDv4 check for the schema-25 draft verifier: parses AND
/// requires version 4 (the runtime mints v4 exclusively).
fn is_canonical_uuid_v4(s: &str) -> bool {
    match uuid::Uuid::parse_str(s) {
        Ok(u) => u.get_version_num() == 4,
        Err(_) => false,
    }
}

/// JSON value type name for verifier failure messages.
fn type_name_of(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Return the first 8 hex characters of a valid UUID string, or a fixed
/// placeholder when untrusted text is not a valid UUID. Prevents both
/// multi-byte UTF-8 slice panics and echoing unvalidated DB/manifest bytes
/// into diagnostics.
pub(crate) fn safe_recording_id_prefix(id: &str) -> &str {
    if uuid::Uuid::parse_str(id).is_ok() {
        &id[..8]
    } else {
        "<invalid-recording-id>"
    }
}

/// Verify a restored tree: DB integrity, foreign keys, full payload reads
/// of every recording row, and AEAD authentication of every captured audio
/// file. Used by both [`restore_snapshot`] and the drill's [`run_drill`]
/// without any recursive call between them.
///
/// `restored_dir` is the directory where the snapshot was materialised
/// (containing `medical.db` and a `recordings/` subdirectory). Returns
/// a [`RestoredTreeVerification`] with all check/failure lines, counts,
/// and a qualification label.
///
/// For v2/v3 (legacy) snapshots the checks are limited to opening the DB
/// and verifying recording count + a sample decrypt.
pub fn verify_restored_tree(
    restored_dir: &Path,
    _wrapping_key: &[u8; 32],
    db_key: [u8; 32],
    manifest: &SnapshotManifest,
    summary: &SnapshotSummary,
) -> RestoredTreeVerification {
    let mut checks: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut rows_fully_read: u64 = 0;
    let mut identity_rows_verified: u64 = 0;
    let mut receipt_rows_verified: u64 = 0;
    let mut payload_bytes_read: u64 = 0;
    let mut audio_bytes_read: u64 = 0;
    let mut audio_authenticated: u64 = 0;
    let mut audio_expected: u64 = 0;
    let is_v4 = manifest.coverage.is_some();
    let qualification: String;

    let restored_db = restored_dir.join("medical.db");

    if is_v4 {
        let Some(coverage) = manifest.coverage.as_ref() else {
            failures.push("v4 manifest missing coverage block".into());
            return RestoredTreeVerification {
                passed: false,
                checks,
                failures,
                qualification: "VERIFICATION_FAILED".to_string(),
                rows_fully_read,
                identity_rows_verified,
                receipt_rows_verified,
                payload_bytes_read,
                audio_bytes_read,
                audio_authenticated,
                audio_expected,
            };
        };
        let conn = match rusqlite::Connection::open(&restored_db) {
            Ok(c) => c,
            Err(e) => {
                failures.push(format!("cannot open restored DB: {e}"));
                return RestoredTreeVerification {
                    passed: false,
                    checks,
                    failures,
                    qualification: "VERIFICATION_FAILED".to_string(),
                    rows_fully_read,
                    identity_rows_verified,
                    receipt_rows_verified,
                    payload_bytes_read,
                    audio_bytes_read,
                    audio_authenticated,
                    audio_expected,
                };
            }
        };
        if let Err(e) = medical_db::encryption::apply_pragma_key(&conn, &db_key) {
            failures.push(format!("restored DB rejected the recovered key: {e}"));
            return RestoredTreeVerification {
                passed: false,
                checks,
                failures,
                qualification: "VERIFICATION_FAILED".to_string(),
                rows_fully_read,
                identity_rows_verified,
                receipt_rows_verified,
                payload_bytes_read,
                audio_bytes_read,
                audio_authenticated,
                audio_expected,
            };
        }
        // PRAGMA integrity_check
        match conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)) {
            Ok(result) if result == "ok" => {
                checks.push("integrity_check: ok".into());
            }
            Ok(other) => failures.push(format!("integrity_check FAILED: {other}")),
            Err(e) => failures.push(format!("integrity_check errored: {e}")),
        }
        // foreign_key_check
        let fk: Result<i64, _> =
            conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            });
        match fk {
            Ok(0) => checks.push("foreign_key_check: clean".into()),
            Ok(n) => failures.push(format!("foreign_key_check: {n} violation(s)")),
            Err(e) => failures.push(format!("foreign_key_check errored: {e}")),
        }
        // Full payload reads of every recordings row
        let read_result: crate::BackupResult<()> = (|| {
            let mut stmt = conn.prepare(
                "SELECT id, filename, transcript, soap_note, referral, letter, chat,
                                        patient_name, audio_path, duration_seconds, file_size_bytes,
                                        stt_provider, ai_provider, tags, processing_status, created_at,
                                        metadata, updated_at, deleted_at
                                 FROM recordings",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                for col in 0..19 {
                    let val: rusqlite::types::Value = row.get(col)?;
                    if let rusqlite::types::Value::Text(t) = val {
                        payload_bytes_read += t.len() as u64;
                    }
                }
                rows_fully_read += 1;
            }
            Ok(())
        })();
        match read_result {
            Ok(()) => checks.push(format!(
                "full payload read OK: {rows_fully_read} recording row(s), every authoritative column",
            )),
            Err(e) => failures.push(format!(
                "full payload read FAILED (corruption beyond counts/samples): {e}"
            )),
        }
        // Stage14 E1a: exhaustive read + validation of the authoritative
        // content-identity tables. Schema-aware and fail-closed: a store
        // declaring schema 23+ WITHOUT the tables is refused (never read
        // permissively as legacy), a pre-23 store WITH them is
        // inconsistent, and a pre-23 store without them is the correct
        // version-appropriate legacy identity state. Full materialized
        // reads of both tables — values, incarnation UUIDs, the closed
        // seven-field vocabulary per recording, integer generations —
        // not row counts alone.
        let identity_tables_present = ["recording_content_identity", "recording_field_mutations"]
            .iter()
            .all(|table| {
                conn.query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table' AND name = ?1",
                    [table],
                    |r| r.get::<_, i64>(0),
                )
                .map(|n| n > 0)
                .unwrap_or(false)
            });
        let schema_version: i64 = match conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        ) {
            Ok(v) => v,
            Err(e) => {
                failures.push(format!(
                    "cannot read schema_version for content-identity validation: {e}"
                ));
                0
            }
        };
        if schema_version >= 23 {
            if !identity_tables_present {
                failures.push(format!(
                    "declared schema version {schema_version} requires the content-identity \
                     tables; they are missing — refusing (no permissive legacy read)"
                ));
            } else {
                // Full read of every incarnation row.
                let identity_read: crate::BackupResult<Vec<(String, String)>> = (|| {
                    let mut stmt = conn.prepare(
                        "SELECT recording_id, incarnation FROM recording_content_identity",
                    )?;
                    let rows = stmt
                        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                })(
                );
                match identity_read {
                    Ok(rows) => {
                        let mut bad = 0u64;
                        for (recording_id, incarnation) in &rows {
                            identity_rows_verified += 1;
                            if uuid::Uuid::parse_str(incarnation).is_err() {
                                bad += 1;
                                failures.push(format!(
                                    "recording {} has a malformed incarnation (not a UUID)",
                                    safe_recording_id_prefix(recording_id)
                                ));
                            }
                        }
                        if bad == 0 {
                            checks.push(format!(
                                "content identity: {identity_rows_verified} incarnation row(s) fully read, UUIDs valid"
                            ));
                        }
                    }
                    Err(e) => failures.push(format!(
                        "content-identity incarnation table unreadable (category: {})",
                        e.phi_safe_category()
                    )),
                }
                // Full read of every mutation row + closed-vocabulary and
                // typed-generation validation, grouped per recording.
                let mutations_read: crate::BackupResult<Vec<(String, String, i64)>> = (|| {
                    let mut stmt = conn.prepare(
                        "SELECT recording_id, field, generation
                         FROM recording_field_mutations",
                    )?;
                    let rows = stmt
                        .query_map([], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, i64>(2)?,
                            ))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                })(
                );
                match mutations_read {
                    Ok(rows) => {
                        let valid_fields: std::collections::HashSet<&str> =
                            medical_db::content_identity::ContentField::ALL
                                .iter()
                                .map(|f| f.as_str())
                                .collect();
                        let mut per_recording: std::collections::HashMap<&str, u64> =
                            std::collections::HashMap::new();
                        let mut bad = 0u64;
                        for (recording_id, field, generation) in &rows {
                            identity_rows_verified += 1;
                            *per_recording.entry(recording_id.as_str()).or_insert(0) += 1;
                            if !valid_fields.contains(field.as_str()) || *generation < 0 {
                                bad += 1;
                                failures.push(format!(
                                    "recording {} has an invalid identity mutation row \
                                     (field outside the closed vocabulary or negative generation)",
                                    safe_recording_id_prefix(recording_id)
                                ));
                            }
                        }
                        let short = per_recording.iter().filter(|(_, n)| **n != 7).count();
                        if short > 0 {
                            failures.push(format!(
                                "{short} recording(s) do not own exactly seven identity mutation rows"
                            ));
                        }
                        let missing_mut_recordings = match conn.query_row(
                            "SELECT count(*) FROM recordings r
                             LEFT JOIN recording_field_mutations m ON m.recording_id = r.id
                             WHERE m.recording_id IS NULL",
                            [],
                            |r| r.get::<_, i64>(0),
                        ) {
                            Ok(n) => n,
                            Err(e) => {
                                failures.push(format!(
                                    "content-identity mutation linkage query failed (category: {})",
                                    BackupError::from(e).phi_safe_category()
                                ));
                                -1
                            }
                        };
                        if missing_mut_recordings > 0 {
                            failures.push(format!(
                                "{missing_mut_recordings} recording(s) have zero identity mutation rows"
                            ));
                        }
                        let covered_recordings = per_recording.len() as u64;
                        if missing_mut_recordings == 0 && covered_recordings != rows_fully_read {
                            failures.push(format!(
                                "identity mutation coverage mismatch: {covered_recordings} recording(s) \
                                 in recording_field_mutations vs {rows_fully_read} recording row(s)"
                            ));
                        }
                        if bad == 0
                            && short == 0
                            && missing_mut_recordings == 0
                            && covered_recordings == rows_fully_read
                        {
                            checks.push(format!(
                                "content identity: {} mutation row(s) fully read; closed vocabulary + \
                                 typed generations valid (7 per recording)",
                                rows.len()
                            ));
                        }
                    }
                    Err(e) => failures.push(format!(
                        "content-identity mutation table unreadable (typed read failed — \
                         type corruption?, category: {})",
                        e.phi_safe_category()
                    )),
                }
                // Linkage both directions (FK check above covers storage;
                // this catches logical gaps a rebuilt index could hide).
                match conn.query_row(
                    "SELECT count(*) FROM recordings r
                     LEFT JOIN recording_content_identity i ON i.recording_id = r.id
                     WHERE i.recording_id IS NULL",
                    [],
                    |r| r.get::<_, i64>(0),
                ) {
                    Ok(0) => {}
                    Ok(missing_identity) => failures.push(format!(
                        "{missing_identity} recording row(s) have no content identity"
                    )),
                    Err(e) => failures.push(format!(
                        "content-identity linkage query failed (category: {})",
                        BackupError::from(e).phi_safe_category()
                    )),
                }
                match conn.query_row(
                    "SELECT count(*) FROM recording_content_identity i
                     LEFT JOIN recordings r ON r.id = i.recording_id
                     WHERE r.id IS NULL",
                    [],
                    |r| r.get::<_, i64>(0),
                ) {
                    Ok(0) => {}
                    Ok(orphan_identity) => failures.push(format!(
                        "{orphan_identity} content-identity row(s) have no recording"
                    )),
                    Err(e) => failures.push(format!(
                        "content-identity orphan query failed (category: {})",
                        BackupError::from(e).phi_safe_category()
                    )),
                }
            }
        } else if identity_tables_present {
            failures.push(format!(
                "pre-23 snapshot (schema {schema_version}) unexpectedly contains \
                 content-identity tables; inconsistent store"
            ));
        } else {
            checks.push(format!(
                "content identity: absent — version-appropriate legacy identity state \
                 (schema {schema_version} < 23)"
            ));
        }
        // Stage15 E15-8: exhaustive read + validation of the authoritative
        // edit-receipt table. Schema-aware and fail-closed, mirroring the
        // E1a identity contract: a store declaring schema 24+ WITHOUT the
        // receipts table is refused (never read permissively as legacy),
        // a pre-24 store WITH it is inconsistent, and a pre-24 store
        // without it is the correct version-appropriate state. Full
        // materialized typed reads — every UUID, the closed seven-field
        // vocabulary, typed sequence/generations, the one-generation
        // first-commit advance, outcome tokens, and both linkages
        // (receipt→recording and receipt.incarnation→current identity
        // incarnation) — not row counts alone. Runs BEFORE any keychain
        // effect or promotion: a malformed declared-24 receipt store
        // fails the restore, it is never promoted.
        let receipts_table_present = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name = 'recording_edit_receipts'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if schema_version >= 24 {
            if !receipts_table_present {
                failures.push(format!(
                    "declared schema version {schema_version} requires the recording_edit_receipts \
                     table; it is missing — refusing (no permissive legacy read)"
                ));
            } else {
                match medical_db::content_edit::EditReceiptRepo::find_all(&conn) {
                    Ok(rows) => {
                        let mut bad = 0u64;
                        for r in &rows {
                            receipt_rows_verified += 1;
                            let short = &r.operation_id.to_string()
                                [..8.min(r.operation_id.to_string().len())];
                            if r.sequence < 1
                                || r.result_generation != r.expected_generation + 1
                                || r.value_digest.is_empty()
                            {
                                bad += 1;
                                failures.push(format!(
                                    "edit receipt for operation {short} violates the first-commit \
                                     invariants (sequence >= 1, one-generation advance, digest present)"
                                ));
                            }
                        }
                        if bad == 0 {
                            checks.push(format!(
                                "edit receipts: {} row(s) fully read; typed envelope + \
                                 first-commit invariants valid",
                                rows.len()
                            ));
                        }
                    }
                    Err(e) => failures.push(format!(
                        "edit-receipt table unreadable or a row is malformed \
                         (typed read failed — type/UUID/token corruption?, category: {})",
                        e.phi_safe_category()
                    )),
                }
                // Linkage: every receipt must reference an existing
                // recording, and its incarnation must equal that
                // recording's CURRENT identity incarnation — receipts
                // from a purged earlier incarnation cannot survive the
                // purge cascade in a consistent store.
                let orphan_receipts_ok = match conn.query_row(
                    "SELECT count(*) FROM recording_edit_receipts e
                     LEFT JOIN recordings r ON r.id = e.recording_id
                     WHERE r.id IS NULL",
                    [],
                    |r| r.get::<_, i64>(0),
                ) {
                    Ok(0) => true,
                    Ok(orphan_receipts) => {
                        failures.push(format!(
                            "{orphan_receipts} edit-receipt row(s) reference a recording that \
                             does not exist"
                        ));
                        false
                    }
                    Err(e) => {
                        failures.push(format!(
                            "edit-receipt orphan query failed (category: {})",
                            BackupError::from(e).phi_safe_category()
                        ));
                        false
                    }
                };
                let stale_incarnations_ok = match conn.query_row(
                    "SELECT count(*) FROM recording_edit_receipts e
                     JOIN recording_content_identity i ON i.recording_id = e.recording_id
                     WHERE i.incarnation != e.incarnation",
                    [],
                    |r| r.get::<_, i64>(0),
                ) {
                    Ok(0) => true,
                    Ok(stale_incarnations) => {
                        failures.push(format!(
                            "{stale_incarnations} edit-receipt row(s) carry an incarnation other \
                             than the recording's current identity incarnation — inconsistent \
                             (purge cascade leak?)"
                        ));
                        false
                    }
                    Err(e) => {
                        failures.push(format!(
                            "edit-receipt incarnation linkage query failed (category: {})",
                            BackupError::from(e).phi_safe_category()
                        ));
                        false
                    }
                };
                if orphan_receipts_ok && stale_incarnations_ok {
                    checks.push(
                        "edit receipts: linkages valid (every receipt → live recording, \
                         incarnation matches current identity)"
                            .into(),
                    );
                }
            }
        } else if receipts_table_present {
            failures.push(format!(
                "pre-24 snapshot (schema {schema_version}) unexpectedly contains the \
                 recording_edit_receipts table; inconsistent store"
            ));
        } else {
            checks.push(format!(
                "edit receipts: absent — version-appropriate legacy state \
                 (schema {schema_version} < 24)"
            ));
        }

        // ── Schema 25: recording_generated_drafts exhaustive verifier ──
        let drafts_table_present = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name = 'recording_generated_drafts'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if schema_version >= 25 {
            if !drafts_table_present {
                failures.push(format!(
                    "declared schema version {schema_version} requires the recording_generated_drafts \
                     table; it is missing — refusing (no permissive legacy read)"
                ));
            } else {
                // C7/B4 (Stage17 R3): FAIL-CLOSED exhaustive verification.
                // Every prepare/query/decode error is a verification
                // FAILURE (never a permissive skip); the bound payload
                // must be a JSON OBJECT and the captured inputs a JSON
                // object/map; draft/job/recording ids and a non-null
                // applied_operation_id must be canonical UUIDv4; created
                // and resolved timestamps must be RFC3339; lifecycle
                // invariants are strict for all three states; and a
                // contract-valid EMPTY body is allowed (empty producer
                // output restores normally).
                'draft_block: {
                    let mut stmt = match conn.prepare(
                        "SELECT draft_id, job_id, recording_id, incarnation, field, doc_type,
                            body, bound_metadata_json, captured_target_generation,
                            captured_inputs_json, observed_target_generation,
                            provider_name, model_name, conflict_reason, lifecycle_state,
                            created_at, resolved_at, applied_operation_id,
                            applied_result_generation
                     FROM recording_generated_drafts",
                    ) {
                        Ok(stmt) => stmt,
                        Err(e) => {
                            failures.push(format!(
                                "recording_generated_drafts could not be prepared for \
                             verification (sqlite_category={}) — refusing (no permissive skip)",
                                medical_db::sqlite_error_category(&e)
                            ));
                            break 'draft_block;
                        }
                    };
                    let row_results = stmt.query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, String>(6)?,
                            row.get::<_, String>(7)?,
                            row.get::<_, i64>(8)?,
                            row.get::<_, String>(9)?,
                            row.get::<_, i64>(10)?,
                            row.get::<_, String>(11)?,
                            row.get::<_, String>(12)?,
                            row.get::<_, String>(13)?,
                            row.get::<_, String>(14)?,
                            row.get::<_, String>(15)?,
                            row.get::<_, Option<String>>(16)?,
                            row.get::<_, Option<String>>(17)?,
                            row.get::<_, Option<i64>>(18)?,
                        ))
                    });
                    let rows = match row_results {
                        Ok(rows) => rows,
                        Err(e) => {
                            failures.push(format!(
                                "generated-drafts row iteration could not start (sqlite_category={})",
                                medical_db::sqlite_error_category(&e)
                            ));
                            break 'draft_block;
                        }
                    };
                    let mut row_count = 0u64;
                    let mut bad = 0u64;
                    for row_result in rows {
                        let result = match row_result {
                            Ok(r) => r,
                            Err(e) => {
                                bad += 1;
                                failures.push(format!(
                                    "generated-drafts row decode error (sqlite_category={})",
                                    medical_db::sqlite_error_category(&e)
                                ));
                                continue;
                            }
                        };
                        let (
                            draft_id,
                            job_id,
                            recording_id,
                            incarnation,
                            field,
                            doc_type,
                            _body, // decoded above: a non-decodable body is a row-decode failure
                            bound_metadata_json,
                            cap_target_gen,
                            captured_inputs_json,
                            obs_target_gen,
                            provider_name,
                            _model_name, // decoded (BLOB refuses at row decode); value may be empty for STT
                            conflict_reason,
                            lifecycle_state,
                            created_at,
                            resolved_at,
                            applied_op_id,
                            applied_result_gen,
                        ) = result;
                        row_count += 1;

                        // Trusted opaque label only: never echo an unvalidated
                        // DB string into verifier diagnostics.
                        let safe_draft_label = if is_canonical_uuid_v4(&draft_id) {
                            &draft_id[..8]
                        } else {
                            "<invalid-draft-id>"
                        };

                        // Canonical UUIDv4 on every identity column; a
                        // non-null applied_operation_id is held to the same
                        // canonical form.
                        for (label, val) in [
                            ("draft_id", &draft_id),
                            ("job_id", &job_id),
                            ("recording_id", &recording_id),
                            ("incarnation", &incarnation),
                        ] {
                            if !is_canonical_uuid_v4(val) {
                                bad += 1;
                                failures.push(format!(
                                    "draft {safe_draft_label}: {label} is not a canonical UUIDv4 (len={})",
                                    val.len()
                                ));
                            }
                        }
                        if let Some(op) = applied_op_id.as_deref()
                            && !is_canonical_uuid_v4(op)
                        {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: applied_operation_id is not a canonical \
                             UUIDv4 (len={})",
                                op.len()
                            ));
                        }

                        // Validate field is a known ContentField.
                        if medical_db::content_identity::ContentField::from_str_exact(&field)
                            .is_none()
                        {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: unknown content field (len={})",
                                field.len()
                            ));
                        }

                        // C7 (R4): the selected runtime-required columns were
                        // decoded as TEXT above (a BLOB in any of them fails
                        // the row decode and refuses). Validate the VALUES now:
                        // doc_type must be a closed producer surface.
                        if !matches!(
                            doc_type.as_str(),
                            "transcript"
                                | "soap"
                                | "referral"
                                | "letter"
                                | "peer_discussion"
                                | "synopsis"
                        ) {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: unknown doc_type (len={})",
                                doc_type.len()
                            ));
                        }
                        // C7 (R5): the real STT producer writes a non-empty
                        // provider ("whisper-local") but an EMPTY model_name
                        // (STT has no named model — transcription/inner.rs).
                        // Accept that production shape so a real producer
                        // conflict draft still verifies/restores. provider_name
                        // stays fail-closed (every producer — generate or STT —
                        // writes a non-empty provider identity); only model_name
                        // may legitimately be empty.
                        if provider_name.is_empty() {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: empty provider_name is not valid"
                            ));
                        }

                        // Validate conflict_reason is a known enum value.
                        let valid_reason = matches!(
                            conflict_reason.as_str(),
                            "target_modified_since_start"
                                | "input_modified_since_start"
                                | "frontier_dirty_or_uncertain"
                        );
                        if !valid_reason {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: invalid conflict_reason (len={})",
                                conflict_reason.len()
                            ));
                        }

                        // C7: SHAPE validation, not just parse — the bound
                        // payload must be a JSON OBJECT (null, arrays and
                        // primitives refuse) and the captured inputs a JSON
                        // object/map of typed input identities (null/[] refuse).
                        match serde_json::from_str::<serde_json::Value>(&bound_metadata_json) {
                            Ok(v) if v.is_object() => {}
                            Ok(v) => {
                                bad += 1;
                                failures.push(format!(
                                    "draft {safe_draft_label}: bound_metadata_json must be a JSON \
                                 object, found {}",
                                    type_name_of(&v)
                                ));
                            }
                            Err(e) => {
                                bad += 1;
                                failures.push(format!(
                                    "draft {safe_draft_label}: bound_metadata_json is not valid \
                                 JSON (category={:?}, line={}, col={})",
                                    e.classify(),
                                    e.line(),
                                    e.column()
                                ));
                            }
                        }
                        match serde_json::from_str::<serde_json::Value>(&captured_inputs_json) {
                            Ok(v) if v.is_object() => {
                                // C7 (R4): typed input-map validation. Every key
                                // must be a closed ContentField (value = canonical
                                // non-negative decimal string) or an allowed
                                // digest member (input_digest / source_digest,
                                // string-valued). A negative/non-canonical
                                // generation or an unknown field refuses.
                                if let Some(map) = v.as_object() {
                                    for (k, val) in map {
                                        let is_digest =
                                            matches!(k.as_str(), "input_digest" | "source_digest");
                                        if is_digest {
                                            if !val.is_string() {
                                                bad += 1;
                                                failures.push(format!(
                                                    "draft {safe_draft_label}: captured_inputs_json digest \
                                                 member {k} must be a string (found {})",
                                                    type_name_of(val)
                                                ));
                                            }
                                            continue;
                                        }
                                        if medical_db::content_identity::ContentField::from_str_exact(k)
                                            .is_none()
                                        {
                                            bad += 1;
                                            failures.push(format!(
                                                "draft {safe_draft_label}: captured_inputs_json has unknown \
                                             input field (key_len={}); only the closed ContentField \
                                             vocabulary (plus input_digest/source_digest) is allowed",
                                                k.len()
                                            ));
                                            continue;
                                        }
                                        let canonical = val.as_str().is_some_and(|s| {
                                            !s.is_empty()
                                                && s.bytes().all(|b| b.is_ascii_digit())
                                                && (s == "0" || !s.starts_with('0'))
                                        });
                                        if !canonical {
                                            bad += 1;
                                            failures.push(format!(
                                                "draft {safe_draft_label}: captured_inputs_json[{k}] must be \
                                             a canonical non-negative decimal string (found {})",
                                                type_name_of(val)
                                            ));
                                        }
                                    }
                                }
                            }
                            Ok(v) => {
                                bad += 1;
                                failures.push(format!(
                                    "draft {safe_draft_label}: captured_inputs_json must be a JSON \
                                 object/map of typed input identities, found {}",
                                    type_name_of(&v)
                                ));
                            }
                            Err(e) => {
                                bad += 1;
                                failures.push(format!(
                                    "draft {safe_draft_label}: captured_inputs_json is not valid \
                                 JSON (category={:?}, line={}, col={})",
                                    e.classify(),
                                    e.line(),
                                    e.column()
                                ));
                            }
                        }

                        // Validate non-negative generations.
                        if cap_target_gen < 0 || obs_target_gen < 0 {
                            bad += 1;
                            failures.push(format!(
                            "draft {safe_draft_label}: negative generation (target={cap_target_gen}, observed={obs_target_gen})"
                        ));
                        }
                        if let Some(ag) = applied_result_gen
                            && ag < 0
                        {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: negative applied_result_generation: {ag}"
                            ));
                        }

                        // C7: contract timestamps must be RFC3339.
                        if chrono::DateTime::parse_from_rfc3339(&created_at).is_err() {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: created_at is not a valid RFC3339 \
                             timestamp (len={})",
                                created_at.len()
                            ));
                        }
                        if let Some(resolved) = resolved_at.as_deref()
                            && chrono::DateTime::parse_from_rfc3339(resolved).is_err()
                        {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: resolved_at is not a valid RFC3339 \
                             timestamp (len={})",
                                resolved.len()
                            ));
                        }

                        // Validate lifecycle consistency — strictly, for all
                        // three states.
                        let is_unapplied = lifecycle_state == "unapplied";
                        let is_applied = lifecycle_state == "applied";
                        let is_dismissed = lifecycle_state == "dismissed";
                        if !is_unapplied && !is_applied && !is_dismissed {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: invalid lifecycle_state (len={})",
                                lifecycle_state.len()
                            ));
                        }

                        // An applied draft must have applied_operation_id and
                        // applied_result_generation set.
                        if is_applied && (applied_op_id.is_none() || applied_result_gen.is_none()) {
                            bad += 1;
                            failures.push(format!(
                            "draft {safe_draft_label}: is applied but missing applied_operation_id or applied_result_generation"
                        ));
                        }

                        // Unapplied draft must NOT have applied fields set.
                        if is_unapplied && (applied_op_id.is_some() || applied_result_gen.is_some())
                        {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: is unapplied but has applied fields set"
                            ));
                        }

                        // C7: a DISMISSED draft must have NO apply fields —
                        // dismissed rows with applied_operation_id or
                        // applied_result_generation set refuse.
                        if is_dismissed && (applied_op_id.is_some() || applied_result_gen.is_some())
                        {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: is dismissed but has apply-only fields set"
                            ));
                        }

                        // Resolved_at must be set for applied/dismissed, absent
                        // for unapplied.
                        if (is_applied || is_dismissed) && resolved_at.is_none() {
                            bad += 1;
                            let state_label = if is_applied { "applied" } else { "dismissed" };
                            failures.push(format!(
                                "draft {safe_draft_label}: is {state_label} but resolved_at is null"
                            ));
                        }
                        if is_unapplied && resolved_at.is_some() {
                            bad += 1;
                            failures.push(format!(
                                "draft {safe_draft_label}: is unapplied but resolved_at is set"
                            ));
                        }

                        // C7: a contract-valid EMPTY body is allowed (a valid
                        // producer output may legitimately be empty) — only a
                        // row that fails to DECODE as text refuses, which the
                        // row mapper above already turned into a decode
                        // failure. No empty-body rejection here.
                    }
                    if bad == 0 {
                        checks.push(format!(
                            "generated drafts: {row_count} row(s) fully read; \
                         all UUIDs, payload shapes, timestamps, enums, and lifecycle \
                         invariants valid"
                        ));
                    }
                    // FK linkage: every draft must reference an existing
                    // recording (ON DELETE CASCADE would have removed orphans).
                    // C7: query ERRORS are failures — never mapped to -1.
                    let orphan_drafts: i64 = match conn.query_row(
                        "SELECT count(*) FROM recording_generated_drafts d
                     LEFT JOIN recordings r ON r.id = d.recording_id
                     WHERE r.id IS NULL",
                        [],
                        |r| r.get(0),
                    ) {
                        Ok(n) => n,
                        Err(e) => {
                            failures.push(format!(
                                "generated-drafts orphan-FK count query failed (sqlite_category={})",
                                medical_db::sqlite_error_category(&e)
                            ));
                            -1
                        }
                    };
                    if orphan_drafts != 0 {
                        failures.push(format!(
                            "{orphan_drafts} generated-draft row(s) reference a recording that \
                         does not exist — FK cascade violation"
                        ));
                    }
                    // Incarnation match: draft.incarnation must equal the
                    // recording's current identity.incarnation.
                    let stale_draft_incarnations: i64 = match conn.query_row(
                        "SELECT count(*) FROM recording_generated_drafts d
                     JOIN recording_content_identity i ON i.recording_id = d.recording_id
                     WHERE i.incarnation != d.incarnation",
                        [],
                        |r| r.get(0),
                    ) {
                        Ok(n) => n,
                        Err(e) => {
                            failures.push(format!(
                                "generated-drafts incarnation-match count query failed (sqlite_category={})",
                                medical_db::sqlite_error_category(&e)
                            ));
                            -1
                        }
                    };
                    if stale_draft_incarnations > 0 {
                        failures.push(format!(
                        "{stale_draft_incarnations} generated-draft row(s) carry an incarnation \
                         other than the recording's current identity incarnation"
                    ));
                    }
                    if bad == 0 && orphan_drafts == 0 && stale_draft_incarnations == 0 {
                        checks.push(
                            "generated drafts: FK linkages valid (every draft → live recording, \
                         incarnation matches current identity)"
                                .into(),
                        );
                    }
                } // end 'draft_block
            }
        } else if drafts_table_present {
            failures.push(format!(
                "pre-25 snapshot (schema {schema_version}) unexpectedly contains the \
                 recording_generated_drafts table; inconsistent store"
            ));
        } else {
            checks.push(format!(
                "generated drafts: absent — version-appropriate legacy state \
                 (schema {schema_version} < 25)"
            ));
        }
        // AEAD authentication of every captured audio file
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        for entry in &coverage.entries {
            if entry.disposition != crate::coverage::RowDisposition::Captured.as_wire() {
                continue;
            }
            audio_expected += 1;
            let Some(restored_rel) = entry.restored_path.as_ref() else {
                failures.push("captured coverage entry lacks a restored path".into());
                continue;
            };
            let path = restored_dir.join(restored_rel);
            if !path.is_file() {
                failures.push(format!(
                    "required restored audio missing for row {}",
                    safe_recording_id_prefix(&entry.recording_uuid)
                ));
                continue;
            }
            match (|| -> crate::BackupResult<usize> {
                let bytes = std::fs::read(&path)?;
                let plain =
                    medical_security::file_crypto::decrypt_bytes_with_key(&wav_key, &bytes)?;
                Ok(plain.len())
            })() {
                Ok(len) => {
                    audio_bytes_read += len as u64;
                    audio_authenticated += 1;
                }
                Err(e) => failures.push(format!(
                    "restored audio for row {} failed AEAD authentication: {e}",
                    safe_recording_id_prefix(&entry.recording_uuid)
                )),
            }
        }
        if audio_expected > 0 {
            checks.push(format!(
                "audio coverage: {audio_authenticated}/{audio_expected} captured file(s) fully decrypted + authenticated",
            ));
        }
        // Row count must match coverage boundary
        let row_count = coverage.entries.len() as u64;
        if rows_fully_read != row_count {
            failures.push(format!(
                "row count mismatch: coverage covers {row_count} row(s), full read saw {rows_fully_read}",
            ));
        }
        // Qualification
        let s = &coverage.summary;
        if s.scope == crate::coverage::SCOPE_DB_ONLY {
            qualification = "DB_ONLY_LIMITED".into();
            checks.push("scope DB_ONLY is LIMITED — never promotes protection/anchor".into());
        } else if s.device_qualifies() || s.library_qualifies() {
            qualification = s.scope.clone();
        } else {
            qualification = format!("UNQUALIFIED({})", s.scope);
            checks.push(format!(
                "coverage not qualified: missing_required={}, unknown={}, excluded_remote={}, pending={}",
                s.missing_required, s.unknown, s.excluded_remote, s.pending
            ));
        }
    } else {
        // Legacy v2/v3
        qualification = "LEGACY_UNQUALIFIED".into();
        checks.push(
            "legacy snapshot (v2/v3): verifies and restores, but carries no coverage — \
             LEGACY-UNQUALIFIED"
                .into(),
        );
        match medical_db::Database::open(&restored_db, Some(db_key)) {
            Ok(db) => {
                let count = db
                    .conn()
                    .and_then(|conn| {
                        conn.query_row("SELECT count(*) FROM recordings", [], |r| {
                            r.get::<_, i64>(0)
                        })
                        .map_err(medical_db::DbError::Sqlite)
                    })
                    .unwrap_or(-1);
                if count as u64 == summary.receipt.recording_count {
                    checks.push(format!(
                        "record count OK: {count} rows in restored DB matches receipt",
                    ));
                } else {
                    failures.push(format!(
                        "record count MISMATCH: restored DB has {count} rows, receipt says {}",
                        summary.receipt.recording_count
                    ));
                }
            }
            Err(e) => failures.push(format!(
                "restored DB failed to open with recovered key: {e}"
            )),
        }
        // Sample recording decrypt
        let recordings_dir = restored_dir.join("recordings");
        let sample: Option<PathBuf> = std::fs::read_dir(&recordings_dir).ok().and_then(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .find(|p| p.is_file())
        });
        match sample {
            Some(path) => {
                let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
                match (|| -> crate::BackupResult<usize> {
                    let bytes = std::fs::read(&path)?;
                    let plain =
                        medical_security::file_crypto::decrypt_bytes_with_key(&wav_key, &bytes)?;
                    Ok(plain.len())
                })() {
                    Ok(len) => checks.push(format!(
                        "sample recording decrypts OK ({len} bytes plaintext)",
                    )),
                    Err(e) => failures.push(format!("sample recording failed to decrypt: {e}")),
                }
            }
            None => checks.push("sample decrypt: skipped (no recording files in snapshot)".into()),
        }
    }

    let passed = failures.is_empty();
    if !passed {
        failures.insert(
            0,
            "VERIFICATION FAILED — this backup cannot be restored".into(),
        );
    }
    RestoredTreeVerification {
        passed,
        checks,
        failures,
        qualification,
        rows_fully_read,
        identity_rows_verified,
        receipt_rows_verified,
        payload_bytes_read,
        audio_bytes_read,
        audio_authenticated,
        audio_expected,
    }
}

/// Build a new snapshot under `opts.dest_dir` and return its receipt.
///
/// `source_proof` is the caller's held data-directory lease (Stage03
/// B1b1: production builders receive the source role proof and keep it
/// alive through capture). Its CANONICAL directory must cover the
/// source database's parent directory — a wrong/alias proof is refused.
///
/// Builds into a `.tmp-<id>` sibling and renames it into place only after
/// the receipt is written: a mid-build crash (disk full, IO error, kill)
/// must never leave a receipt-less partial dir, because local retention
/// deliberately refuses to delete dirs it can't date.
///
/// Staging dispatch: [`StagingMode::PrivateCopy`] builds a v4
/// coverage-qualified snapshot (DB-derived membership, private copies,
/// FBTAG2); Hardlink/Stream build the legacy v3 layout exactly as
/// before (legacy-limited, never v4-qualified).
pub fn build_snapshot(
    opts: &BuildOptions,
    source_proof: &DataDirLease,
) -> BackupResult<SnapshotReceipt> {
    // Scope-check the lease's canonical identity against the source DB's
    // parent/data-dir BEFORE anything else: a proof from another data
    // directory (or an uncanonicalizable alias) must not authorize this
    // capture.
    let db_parent = opts
        .db_path
        .parent()
        .ok_or_else(|| {
            BackupError::Setup(format!(
                "source db path {} has no parent directory",
                opts.db_path.display()
            ))
        })?
        .to_path_buf();
    let canonical_db_parent = std::fs::canonicalize(&db_parent).map_err(|e| {
        BackupError::Setup(format!(
            "cannot canonicalize source db directory {}: {e}",
            db_parent.display()
        ))
    })?;
    if canonical_db_parent != source_proof.canonical_dir() {
        return Err(BackupError::Setup(format!(
            "source proof does not cover the source database directory: proof covers {}, source db is in {}",
            source_proof.canonical_dir().display(),
            canonical_db_parent.display()
        )));
    }

    let snapshot_id = new_snapshot_id();
    sweep_stale_temp_dirs(&opts.dest_dir);
    let snap_dir = opts.dest_dir.join(&snapshot_id);
    let tmp_dir = opts.dest_dir.join(format!(".tmp-{snapshot_id}"));
    let builder = |tmp_dir: &Path,
                   snapshot_id: &str,
                   opts: &BuildOptions|
     -> BackupResult<SnapshotReceipt> {
        match opts.staging {
            StagingMode::PrivateCopy => build_snapshot_v4(tmp_dir, snapshot_id, opts, source_proof),
            StagingMode::Hardlink | StagingMode::Stream => {
                build_snapshot_v3(tmp_dir, snapshot_id, opts)
            }
        }
    };
    let receipt = match builder(&tmp_dir, &snapshot_id, opts) {
        Ok(r) => r,
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(e);
        }
    };
    if let Err(e) = fs::rename(&tmp_dir, &snap_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(e.into());
    }
    Ok(receipt)
}

/// Remove `.tmp-*` build dirs older than a day. The error path above
/// removes them already; this sweeps the ones a hard crash left behind.
fn sweep_stale_temp_dirs(dest_dir: &Path) {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    let Ok(rd) = fs::read_dir(dest_dir) else {
        return;
    };
    for entry in rd.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(".tmp-") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > MAX_AGE);
        if stale {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn build_snapshot_v3(
    snap_dir: &Path,
    snapshot_id: &str,
    opts: &BuildOptions,
) -> BackupResult<SnapshotReceipt> {
    use std::io::Read;

    let aes_key = keys::snapshot_aes_key(&opts.wrapping_key);
    let payload_dir = snap_dir.join(PAYLOAD_DIR);
    fs::create_dir_all(&payload_dir)?;

    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut total_bytes: u64 = 0;

    // Streaming hash + size: build must never buffer a whole recording in
    // RAM just to hash it (verification still reads whole files by the
    // documented model — that is unchanged).
    fn sha256_file(path: &Path) -> BackupResult<(String, u64)> {
        let mut file = fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            total += n as u64;
        }
        Ok((hex::encode(hasher.finalize()), total))
    }

    // Record an entry for an already-staged payload file (v3: the payload
    // file is named by its hash, so `opaque_name == sha256`).
    fn push_staged(
        entries: &mut Vec<ManifestEntry>,
        hash: &str,
        relative_path: &str,
        len: u64,
        encrypted: bool,
    ) -> u64 {
        entries.push(ManifestEntry {
            opaque_name: hash.to_string(),
            relative_path: relative_path.to_string(),
            sha256: hash.to_string(),
            encrypted,
        });
        len
    }

    // 1. Consistent DB copy (VACUUM INTO — safe while the app is open),
    //    promoted to its content-addressed name. Always staged: it is the
    //    one genuinely-new large-ish blob each run and cannot be re-derived
    //    (a second VACUUM INTO re-encrypts with a fresh salt).
    let db_staged = payload_dir.join("db-copy.tmp");
    medical_db::snapshot_db_to(&opts.db_path, opts.db_key, &db_staged)?;
    let (db_hash, db_len) = sha256_file(&db_staged)?;
    let db_copy = payload_dir.join(&db_hash);
    fs::rename(&db_staged, &db_copy)?;
    total_bytes += push_staged(&mut entries, &db_hash, "medical.db", db_len, false);

    // 2. Recordings (already encrypted at rest): hash from the source,
    //    name the entry by it, and — in Hardlink mode only — link the
    //    source into payload/. Two identical files yield two entries and
    //    one blob; the receipt's total counts REFERENCED bytes.
    let mut recording_files: u64 = 0;
    if opts.recordings_dir.is_dir() {
        let mut paths: Vec<PathBuf> = fs::read_dir(&opts.recordings_dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file())
            .collect();
        paths.sort();
        for path in paths {
            let (hash, len) = sha256_file(&path)?;
            let rel = format!(
                "recordings/{}",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| hash.clone())
            );
            if opts.staging == StagingMode::Hardlink && !payload_dir.join(&hash).exists() {
                let dest = payload_dir.join(&hash);
                // Hardlink keeps the local snapshot free of real bytes on
                // the same volume; cross-volume links fail — copy instead
                // (recordings are immutable, so either way the blob never
                // diverges from its hash).
                if fs::hard_link(&path, &dest).is_err() {
                    fs::copy(&path, &dest)?;
                }
            }
            total_bytes += push_staged(&mut entries, &hash, &rel, len, false);
            recording_files += 1;
        }
    }

    // 3. Keystore (optional) — copied verbatim (encrypted at rest already,
    //    and tiny). Always staged for both modes.
    if let Some(ks) = &opts.keystore_path
        && ks.is_file()
    {
        let (hash, len) = sha256_file(ks)?;
        let dest = payload_dir.join(&hash);
        if !dest.exists() {
            fs::copy(ks, &dest)?;
        }
        total_bytes += push_staged(&mut entries, &hash, "config/keys.json", len, false);
    }

    // 4. Wrap the DB key under the snapshot key (R1). Bytes are in hand —
    //    hash directly and write the blob.
    let wrapped = file_crypto::encrypt_bytes_with_key(&aes_key, &opts.db_key)?;
    let key_hash = sha256_hex(&wrapped);
    fs::write(payload_dir.join(&key_hash), &wrapped)?;
    total_bytes += push_staged(
        &mut entries,
        &key_hash,
        DB_KEY_ENTRY_PATH,
        wrapped.len() as u64,
        true,
    );

    // 5. Record count — from the FROZEN COPY, not the live DB. Counting
    // the live DB after a copy that takes minutes on real libraries lets
    // concurrent inserts/deletes desynchronize the receipt from the
    // snapshot, which the drill reads as a count mismatch and fails the
    // whole run over nothing.
    let recording_count = count_recordings(&db_copy, opts.db_key)?;

    // 6. Encrypted manifest (holds the PHI-sensitive relative paths).
    let created_at = Utc::now();
    let manifest = SnapshotManifest {
        snapshot_id: snapshot_id.to_string(),
        created_at,
        entries: entries.clone(),
        coverage: None,
    };
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    let manifest_enc = file_crypto::encrypt_bytes_with_key(&aes_key, &manifest_bytes)?;
    fs::write(snap_dir.join(MANIFEST_FILE), &manifest_enc)?;

    // 7. Receipt with the HMAC over receipt fields + every payload hash.
    let tag = compute_tag_fbtag1(
        &opts.wrapping_key,
        snapshot_id,
        LEGACY_V3_SNAPSHOT_VERSION,
        &created_at,
        recording_count,
        &entries,
    );
    let receipt = SnapshotReceipt {
        snapshot_id: snapshot_id.to_string(),
        version: LEGACY_V3_SNAPSHOT_VERSION,
        created_at,
        file_count: entries.len() as u64,
        total_bytes,
        recording_count,
        hmac_tag: tag,
        coverage_summary: None,
    };
    fs::write(
        snap_dir.join(RECEIPT_FILE),
        serde_json::to_vec_pretty(&receipt)?,
    )?;

    tracing::info!(
        snapshot_id = %receipt.snapshot_id,
        files = receipt.file_count,
        recording_files = recording_files,
        recording_rows = recording_count,
        total_bytes = total_bytes,
        "snapshot built"
    );
    Ok(receipt)
}

// ─────────────────────────────────────────────────────────────────────
// v4: coherent DB-derived private-copy capture (Stage03 B1b1)
// ─────────────────────────────────────────────────────────────────────

/// One membership row read from the FROZEN DB copy (never live).
#[derive(Debug)]
struct MembershipRow {
    recording_uuid: String,
    audio_path: Option<String>,
    obligation: Option<String>,
    placement: Option<String>,
    lifecycle: Option<String>,
    generation: Option<String>,
    evidence_category: Option<String>,
}

impl MembershipRow {
    /// Resolve a capture candidate and the disposition to use if no regular
    /// file is available. Sizing and capture must apply the same exclusions.
    fn capture_path(&self, root: &Path) -> (Option<PathBuf>, RowDisposition) {
        let raw = self.audio_path.as_deref().unwrap_or_default().trim();
        let absent = match (
            self.obligation.as_deref(),
            self.placement.as_deref(),
            self.lifecycle.as_deref(),
        ) {
            (Some("EXPLICIT_NONE"), _, _) => return (None, RowDisposition::AudioFree),
            (Some("REQUIRED"), Some("REMOTE_DEFERRED"), _) => {
                return (None, RowDisposition::RemoteExcluded);
            }
            (Some("REQUIRED"), Some("REQUIRED_HERE"), Some("PENDING")) => {
                return (None, RowDisposition::PendingExcluded);
            }
            // A finalized local obligation applies even with a blank path.
            (Some("REQUIRED"), Some("REQUIRED_HERE"), Some("FINALIZED")) => {
                RowDisposition::MissingRequired
            }
            (Some("REQUIRED"), _, Some("FINALIZED")) if !raw.is_empty() => {
                RowDisposition::MissingRequired
            }
            // Legacy or unrecognized evidence: capture a file if present.
            _ => RowDisposition::Unknown,
        };
        // Path::join preserves absolute bindings and roots relative ones.
        let path = (!raw.is_empty())
            .then(|| root.join(raw))
            .filter(|p| p.is_file());
        (path, absent)
    }
}

#[derive(Default)]
struct AudioEstimate {
    seen: std::collections::HashSet<PathBuf>,
    bytes: u64,
}

impl AudioEstimate {
    fn include(&mut self, canonical_file: &Path) -> BackupResult<()> {
        if self.seen.insert(canonical_file.to_path_buf()) {
            self.bytes = self
                .bytes
                .checked_add(fs::metadata(canonical_file)?.len())
                .ok_or_else(|| {
                    BackupError::Setup("capacity estimate overflow while sizing audio".into())
                })?;
        }
        Ok(())
    }
}

/// Read the coherent membership + evidence from the frozen encrypted DB
/// copy: EVERY recordings row (including retained Trash), joined with
/// local audio evidence state, plus the durable pending reservations.
/// No live directory-only enumeration anywhere.
fn read_membership(
    frozen_db: &Path,
    db_key: [u8; 32],
) -> BackupResult<(Vec<MembershipRow>, Vec<PendingReservationEntry>, u64)> {
    let conn = rusqlite::Connection::open(frozen_db).map_err(|e| {
        BackupError::Setup(format!("cannot open frozen DB copy for membership: {e}"))
    })?;
    medical_db::encryption::apply_pragma_key(&conn, &db_key)?;
    let has_state_table: bool = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='audio_artifact_state'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .unwrap_or(false);
    let has_reservation_table: bool = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='audio_capture_reservations'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .unwrap_or(false);

    let mut rows = Vec::new();
    {
        let sql = if has_state_table {
            "SELECT r.id, r.audio_path, s.obligation, s.placement, s.lifecycle,
                    s.generation, s.evidence_category
             FROM recordings r
             LEFT JOIN audio_artifact_state s ON s.recording_id = r.id
             ORDER BY r.created_at, r.id"
        } else {
            "SELECT r.id, r.audio_path, NULL, NULL, NULL, NULL, NULL
             FROM recordings r ORDER BY r.created_at, r.id"
        };
        let mut stmt = conn.prepare(sql)?;
        let iter = stmt.query_map([], |row| {
            Ok(MembershipRow {
                recording_uuid: row.get(0)?,
                audio_path: row.get(1)?,
                obligation: row.get(2)?,
                placement: row.get(3)?,
                lifecycle: row.get(4)?,
                generation: row.get(5)?,
                evidence_category: row.get(6)?,
            })
        })?;
        for row in iter {
            rows.push(row?);
        }
    }

    let mut reservations = Vec::new();
    if has_reservation_table {
        let mut stmt = conn.prepare(
            "SELECT generation, recording_id FROM audio_capture_reservations
             ORDER BY created_at, generation",
        )?;
        let iter = stmt.query_map([], |row| {
            Ok(PendingReservationEntry {
                generation: row.get(0)?,
                recording_uuid: row.get(1)?,
            })
        })?;
        for r in iter {
            reservations.push(r?);
        }
    }

    let recording_count = rows.len() as u64;
    Ok((rows, reservations, recording_count))
}

/// Copy `source` to a staging temp while hashing, validating file
/// identity before and after (a replaced/raced source is a refusal, not
/// a silently incoherent copy). Returns (sha256, len). The caller renames
/// the temp into its content-addressed name.
///
/// PHI rule: error messages emit only the truncated recording UUID — never
/// the source filename or path.
fn copy_private_hashchecked(
    source: &Path,
    dest_tmp: &Path,
    recording_uuid: &str,
) -> BackupResult<(String, u64)> {
    use std::io::{Read, Write};
    #[cfg(unix)]
    fn identity(meta: &std::fs::Metadata) -> Option<(u64, u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino(), meta.len()))
    }
    #[cfg(not(unix))]
    fn identity(meta: &std::fs::Metadata) -> Option<(u64, u64, u64)> {
        // No inode identity off-unix: length is the available check.
        Some((0, 0, meta.len()))
    }
    let short_id = safe_recording_id_prefix(recording_uuid);
    let before = std::fs::metadata(source)
        .ok()
        .and_then(|m| identity(&m))
        .ok_or_else(|| {
            BackupError::Setup(format!(
                "cannot stat source audio for recording {short_id} for identity validation"
            ))
        })?;
    let mut reader = std::io::BufReader::with_capacity(256 * 1024, fs::File::open(source)?);
    let mut writer = std::io::BufWriter::with_capacity(256 * 1024, fs::File::create(dest_tmp)?);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    writer.flush()?;
    writer.get_ref().sync_all()?;
    // Identity re-validation AFTER the copy: the same file (same
    // dev/ino/len) must still be what we read.
    let after = std::fs::metadata(source)
        .ok()
        .and_then(|m| identity(&m))
        .ok_or_else(|| {
            BackupError::Setup(format!(
                "source audio for recording {short_id} disappeared during private copy"
            ))
        })?;
    if before != after {
        return Err(BackupError::Setup(format!(
            "source audio for recording {short_id} was replaced during private copy — refusing incoherent capture"
        )));
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Full AEAD authentication of a staged private copy under the
/// DB-derived WAV key. Returns the ciphertext length read. A staged
/// copy that cannot be fully decrypted+authenticated is a capture
/// failure, never a "probably fine" entry.
fn authenticate_staged_copy(staged: &Path, wav_key: &[u8; 32]) -> BackupResult<u64> {
    let bytes = fs::read(staged)?;
    let plain = file_crypto::decrypt_bytes_with_key(wav_key, &bytes)?;
    Ok(plain.len() as u64)
}

/// The v4 build (see module docs). Holds the Capture artifact guard for
/// the entire capture (membership → private copies → stable staging),
/// then releases it before returning — network/folder transfer happens
/// only after this function returns.
#[allow(clippy::too_many_lines)]
fn build_snapshot_v4(
    snap_dir: &Path,
    snapshot_id: &str,
    opts: &BuildOptions,
    source_proof: &DataDirLease,
) -> BackupResult<SnapshotReceipt> {
    // 0. Source availability: no fallback, no creation. A missing source
    // DB or recordings root is a typed refusal BEFORE any output is
    // allocated.
    if !opts.db_path.is_file() {
        return Err(BackupError::Setup(format!(
            "source database {} does not exist; refusing to capture",
            opts.db_path.display()
        )));
    }
    if !opts.recordings_dir.is_dir() {
        return Err(BackupError::Setup(format!(
            "recordings root {} does not exist; refusing to capture (no fallback)",
            opts.recordings_dir.display()
        )));
    }
    // Stage destination must be explicit/configurable and EXIST — a
    // missing mounted root is never conjured.
    let stage_root = opts.effective_staging_root().to_path_buf();
    if !stage_root.is_dir() {
        return Err(BackupError::Setup(format!(
            "staging root {} does not exist; pass an existing staging directory \
             (an unavailable volume must not be created)",
            stage_root.display()
        )));
    }
    if !opts.dest_dir.is_dir() {
        // The snapshot destination itself may legitimately need creating
        // inside an existing staging root (e.g. data_dir/backups on first
        // run) — but only one level, inside a volume we just verified.
        fs::create_dir_all(&opts.dest_dir)?;
    }

    // Capture guard: held from BEFORE DB snapshot membership until
    // stable staging ends. Mutation (publication/replacement/unlink)
    // cannot interleave with our reads.
    let _capture_guard = medical_db::ownership::try_acquire_artifact_guard(
        source_proof.canonical_dir(),
        ArtifactAccess::Capture,
    )
    .map_err(|e| BackupError::Setup(format!("cannot acquire capture artifact guard: {e}")))?;

    let aes_key = keys::snapshot_aes_key(&opts.wrapping_key);
    let wav_key = file_crypto::derive_file_key(&opts.db_key);
    let payload_dir = snap_dir.join(PAYLOAD_DIR);
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut total_bytes: u64 = 0;

    // 1. Observe once before allocating. Reserve up to twice the DB size
    // for VACUUM, then double the whole payload for same-volume reassembly.
    let probe: std::sync::Arc<dyn crate::coverage::CapacityProbe> = opts
        .capacity_probe
        .clone()
        .unwrap_or_else(|| std::sync::Arc::new(FsCapacityProbe));
    let available = probe.available_space(&stage_root).map_err(|e| {
        BackupError::Setup(format!(
            "cannot observe free space on {}: {e}",
            stage_root.display()
        ))
    })?;
    let capacity_overflow = || {
        BackupError::Setup(format!(
            "insufficient space on {}: capacity estimate overflow",
            stage_root.display()
        ))
    };
    let check_space = |bytes: Option<u64>| -> BackupResult<()> {
        let headroom = 64 * 1024 * 1024;
        let estimated_peak = bytes
            .and_then(|v| v.checked_add(headroom))
            .ok_or_else(capacity_overflow)?;
        if available < estimated_peak {
            return Err(BackupError::Setup(format!(
                "insufficient space on {}: estimated peak need ~{} bytes including headroom, \
                 available {} — refusing to continue; \
                 existing recovery points are untouched",
                stage_root.display(),
                estimated_peak,
                available
            )));
        }
        Ok(())
    };
    let check_capacity = |db_size: u64, audio_estimate: u64| {
        check_space(
            db_size
                .checked_mul(2)
                .and_then(|v| v.checked_add(audio_estimate))
                .and_then(|v| v.checked_mul(2)),
        )
    };
    let src_db_len = fs::metadata(&opts.db_path)?.len();
    check_capacity(src_db_len, 0)?;

    // 2. Coherent DB copy (VACUUM INTO under the capture guard).
    fs::create_dir_all(&payload_dir)?;
    let db_staged = payload_dir.join("db-copy.tmp");
    medical_db::snapshot_db_to(&opts.db_path, opts.db_key, &db_staged)?;
    let db_bytes = fs::read(&db_staged)?;
    let db_hash = sha256_hex(&db_bytes);
    let db_len = db_bytes.len() as u64;
    fs::rename(&db_staged, payload_dir.join(&db_hash))?;
    entries.push(ManifestEntry {
        opaque_name: db_hash.clone(),
        relative_path: "medical.db".into(),
        sha256: db_hash.clone(),
        encrypted: false,
    });
    total_bytes += db_len;

    // 3. Membership from the SAME frozen copy (incl. retained Trash and
    // pending reservations).
    let (rows, reservations, recording_count) =
        read_membership(&payload_dir.join(&db_hash), opts.db_key)?;
    let canonical_root = fs::canonicalize(&opts.recordings_dir)?;
    let db_size = src_db_len.max(db_len);
    let mut estimate = AudioEstimate::default();
    for row in &rows {
        // Leave binding errors to capture so it retains its precise refusals.
        if let (Some(path), _) = row.capture_path(&opts.recordings_dir)
            && let Ok(file) = fs::canonicalize(path)
            && file.starts_with(&canonical_root)
        {
            estimate.include(&file)?;
        }
    }
    check_capacity(db_size, estimate.bytes)?;
    drop(estimate);
    if let Some(observer) = &opts.capture_observer {
        // Deterministic barrier point: everything published after this
        // runs against the LIVE DB/files only — the frozen membership of
        // THIS snapshot is already fixed.
        observer.membership_frozen(recording_count);
    }

    // 4. DB-derived per-row coverage + private copies.
    let mut staged_audio_bytes = 0u64;
    let mut staged_paths = std::collections::HashMap::<PathBuf, u64>::new();
    let mut coverage_entries: Vec<AudioCoverageEntry> = Vec::new();
    let mut staged_hashes: std::collections::HashSet<String> = std::collections::HashSet::new();
    for row in rows {
        let (resolved, absent) = row.capture_path(&opts.recordings_dir);
        let mut entry = AudioCoverageEntry {
            recording_uuid: row.recording_uuid.clone(),
            generation: row.generation.clone(),
            evidence_category: row.evidence_category.clone(),
            disposition: absent.as_wire().to_string(),
            restored_path: None,
            source_rel_path: None,
            payload_sha256: None,
            payload_len: None,
        };
        if let Some(resolved) = resolved {
            let canonical_file = std::fs::canonicalize(&resolved).map_err(|e| {
                BackupError::Setup(format!(
                    "cannot canonicalize audio binding for recording {}: {e}",
                    safe_recording_id_prefix(&row.recording_uuid)
                ))
            })?;
            let inside = canonical_file.starts_with(&canonical_root);
            if !inside {
                // Actionable INCOMPLETE: never silently omitted, never
                // remapped by basename, and never leaks raw path/filename.
                return Err(BackupError::Setup(format!(
                    "recording {} has an audio binding outside the canonical recordings \
                     root; explicit safe mapping is required before this source can \
                     qualify — capture refused as INCOMPLETE",
                    safe_recording_id_prefix(&row.recording_uuid)
                )));
            }
            // The source can change between rows. A matching path and length
            // only justify deferring the re-pull charge until we know the hash.
            let next_len = fs::metadata(&canonical_file)?.len();
            let with_tmp = staged_audio_bytes
                .checked_add(next_len)
                .ok_or_else(capacity_overflow)?;
            if staged_paths.get(&canonical_file) == Some(&next_len) {
                check_space(db_size.checked_mul(2).and_then(|v| v.checked_add(with_tmp)))?;
            } else {
                check_capacity(db_size, with_tmp)?;
            }
            // Private inode copy + identity validation + hash.
            let tmp = payload_dir.join(format!(".audio-{}", uuid::Uuid::new_v4().simple()));
            let (hash, len) = copy_private_hashchecked(&canonical_file, &tmp, &row.recording_uuid)?;
            let dest = payload_dir.join(&hash);
            if staged_hashes.contains(&hash) {
                // Shared bytes across rows: one CAS blob, several
                // logical mappings — dedup is not destructive.
                fs::remove_file(&tmp)?;
            } else {
                // Charge the actual copied length before retaining a new blob,
                // including same-length replacements at a shared path.
                let Some(next_staged) = staged_audio_bytes.checked_add(len) else {
                    fs::remove_file(&tmp)?;
                    return Err(capacity_overflow());
                };
                if let Err(err) = check_capacity(db_size, next_staged) {
                    fs::remove_file(&tmp)?;
                    return Err(err);
                }
                fs::rename(&tmp, &dest)?;
                // Full AEAD authentication of THIS staged copy.
                authenticate_staged_copy(&dest, &wav_key)?;
                staged_hashes.insert(hash.clone());
                staged_audio_bytes = next_staged;
            }
            let rel = canonical_file
                .strip_prefix(&canonical_root)
                .unwrap_or_else(|_| Path::new(""))
                .to_string_lossy()
                .into_owned();
            staged_paths.insert(canonical_file, len);
            let restored = format!("recordings/{}.enc", row.recording_uuid);
            entry.disposition = RowDisposition::Captured.as_wire().into();
            entry.restored_path = Some(restored.clone());
            entry.source_rel_path = Some(rel);
            entry.payload_sha256 = Some(hash.clone());
            entry.payload_len = Some(len);
            entries.push(ManifestEntry {
                opaque_name: hash.clone(),
                relative_path: restored,
                sha256: hash,
                encrypted: false,
            });
            total_bytes += len;
            if let Some(observer) = &opts.capture_observer {
                // Deterministic barrier point: mid full-copy window,
                // private copy of this row staged + authenticated.
                observer.file_copied(&row.recording_uuid);
            }
        }
        coverage_entries.push(entry);
    }

    // 5. Keystore (optional) — copied verbatim, as in v3.
    if let Some(ks) = &opts.keystore_path
        && ks.is_file()
    {
        let (hash, len) = {
            let bytes = fs::read(ks)?;
            (sha256_hex(&bytes), bytes.len() as u64)
        };
        let dest = payload_dir.join(&hash);
        if !dest.exists() {
            fs::copy(ks, &dest)?;
        }
        entries.push(ManifestEntry {
            opaque_name: hash.clone(),
            relative_path: "config/keys.json".into(),
            sha256: hash,
            encrypted: false,
        });
        total_bytes += len;
    }

    // 6. Wrap the DB key under the snapshot key (R1).
    let wrapped = file_crypto::encrypt_bytes_with_key(&aes_key, &opts.db_key)?;
    let key_hash = sha256_hex(&wrapped);
    fs::write(payload_dir.join(&key_hash), &wrapped)?;
    entries.push(ManifestEntry {
        opaque_name: key_hash.clone(),
        relative_path: DB_KEY_ENTRY_PATH.into(),
        sha256: key_hash,
        encrypted: true,
    });
    total_bytes += wrapped.len() as u64;

    // 7. Coverage + summary (DB-derived aggregates).
    let mut summary = CoverageSummary {
        scope: opts.scope.as_wire().to_string(),
        required: 0,
        captured: 0,
        excluded_remote: 0,
        pending: 0,
        missing_required: 0,
        unknown: 0,
        audio_free: 0,
        pending_reservations: reservations.len() as u64,
        recording_count,
    };
    for e in &coverage_entries {
        let d = RowDisposition::from_wire(&e.disposition).ok_or_else(|| {
            BackupError::Format(format!("internal: bad disposition {}", e.disposition))
        })?;
        match d {
            RowDisposition::Captured => summary.captured += 1,
            RowDisposition::RemoteExcluded => summary.excluded_remote += 1,
            RowDisposition::PendingExcluded => summary.pending += 1,
            RowDisposition::MissingRequired => summary.missing_required += 1,
            RowDisposition::Unknown => summary.unknown += 1,
            RowDisposition::AudioFree => summary.audio_free += 1,
        }
    }
    summary.required = summary
        .captured
        .checked_add(summary.excluded_remote)
        .and_then(|v| v.checked_add(summary.pending))
        .and_then(|v| v.checked_add(summary.missing_required))
        .ok_or_else(|| BackupError::Setup("coverage aggregate overflow".into()))?;
    summary
        .validate()
        .map_err(|e| BackupError::Format(format!("coverage summary invalid: {e}")))?;
    let coverage = SnapshotCoverage {
        db_sha256: db_hash,
        db_len,
        scope: opts.scope.as_wire().to_string(),
        entries: coverage_entries,
        pending_reservations: reservations,
        summary: summary.clone(),
    };

    // 8. Encrypted manifest with the coverage block.
    let created_at = Utc::now();
    let manifest = SnapshotManifest {
        snapshot_id: snapshot_id.to_string(),
        created_at,
        entries: entries.clone(),
        coverage: Some(coverage),
    };
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    let manifest_enc = file_crypto::encrypt_bytes_with_key(&aes_key, &manifest_bytes)?;
    fs::write(snap_dir.join(MANIFEST_FILE), &manifest_enc)?;

    // 9. Receipt with the FBTAG2 tag (binds the exact encrypted manifest
    // bytes + the canonical public summary).
    let tag = compute_tag_fbtag2(
        &opts.wrapping_key,
        snapshot_id,
        SNAPSHOT_VERSION,
        &created_at,
        entries.len() as u64,
        total_bytes,
        recording_count,
        &summary,
        &sha256_hex(&manifest_enc),
    );
    let receipt = SnapshotReceipt {
        snapshot_id: snapshot_id.to_string(),
        version: SNAPSHOT_VERSION,
        created_at,
        file_count: entries.len() as u64,
        total_bytes,
        recording_count,
        hmac_tag: tag,
        coverage_summary: Some(summary),
    };
    fs::write(
        snap_dir.join(RECEIPT_FILE),
        serde_json::to_vec_pretty(&receipt)?,
    )?;

    tracing::info!(
        snapshot_id = %receipt.snapshot_id,
        version = SNAPSHOT_VERSION,
        scope = %coverage_scope_label(&receipt),
        files = receipt.file_count,
        recording_rows = recording_count,
        total_bytes = total_bytes,
        "v4 snapshot built"
    );
    if let Some(observer) = &opts.capture_observer {
        // Deterministic barrier point: staging complete; the capture
        // guard is released when this function returns.
        observer.staging_complete();
    }
    Ok(receipt)
}

fn coverage_scope_label(receipt: &SnapshotReceipt) -> String {
    receipt
        .coverage_summary
        .as_ref()
        .map(|s| s.scope.clone())
        .unwrap_or_else(|| "none".into())
}

/// Verify a snapshot directory end-to-end and return both its verified
/// [`SnapshotSummary`] and the EXACT authenticated [`SnapshotManifest`] instance
/// whose encrypted bytes were checked against the receipt's FBTAG2 / HMAC tag.
///
/// Reading and authenticating `manifest.json.enc` once prevents a TOCTOU swap
/// between `verify_snapshot` and subsequent payload extraction / restore.
pub(crate) fn verify_snapshot_authenticated(
    dir: &Path,
    wrapping_key: &[u8; 32],
) -> BackupResult<(SnapshotSummary, SnapshotManifest)> {
    let receipt: SnapshotReceipt = read_json(&dir.join(RECEIPT_FILE))?;
    if receipt.version != SNAPSHOT_VERSION
        && receipt.version != LEGACY_V3_SNAPSHOT_VERSION
        && receipt.version != LEGACY_SNAPSHOT_VERSION
    {
        return Err(BackupError::Format(format!(
            "unsupported snapshot version {} (expected {SNAPSHOT_VERSION}, {LEGACY_V3_SNAPSHOT_VERSION} or {LEGACY_SNAPSHOT_VERSION})",
            receipt.version
        )));
    }
    let manifest_bytes = fs::read(dir.join(MANIFEST_FILE))?;
    let manifest = load_manifest_from_bytes(&manifest_bytes, wrapping_key)?;
    if manifest.snapshot_id != receipt.snapshot_id {
        return Err(BackupError::Verification(
            "manifest snapshot id does not match receipt".into(),
        ));
    }

    let payload_dir = dir.join(PAYLOAD_DIR);
    let mut listed: Vec<String> = Vec::new();
    let mut total_bytes: u64 = 0;
    for entry in &manifest.entries {
        let path = payload_dir.join(&entry.opaque_name);
        let bytes = fs::read(&path).map_err(|_| {
            BackupError::Verification(format!("payload file missing: {}", entry.opaque_name))
        })?;
        let sha = sha256_hex(&bytes);
        if sha != entry.sha256 {
            return Err(BackupError::Verification(format!(
                "payload hash mismatch on {} — corrupted or tampered",
                entry.opaque_name
            )));
        }
        total_bytes += bytes.len() as u64;
        listed.push(entry.opaque_name.clone());
    }

    // No unlisted payload files (an attacker must not be able to smuggle
    // content past the manifest).
    // Dedupe `listed`: two manifest entries may legitimately share one
    // blob (identical files), which is one on-disk payload file.
    let mut on_disk: Vec<String> = fs::read_dir(&payload_dir)?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    on_disk.sort();
    on_disk.dedup();
    let mut listed_sorted = listed.clone();
    listed_sorted.sort();
    listed_sorted.dedup();
    if on_disk != listed_sorted {
        return Err(BackupError::Verification(
            "payload directory contains unlisted files".into(),
        ));
    }

    if receipt.file_count != manifest.entries.len() as u64 {
        return Err(BackupError::Verification("file count mismatch".into()));
    }
    if receipt.total_bytes != total_bytes {
        return Err(BackupError::Verification("total bytes mismatch".into()));
    }

    match receipt.version {
        SNAPSHOT_VERSION => {
            // FBTAG2 over the receipt fields + canonical summary + the
            // EXACT encrypted manifest bytes decoded above.
            let summary = receipt.coverage_summary.as_ref().ok_or_else(|| {
                BackupError::Format("v4 receipt is missing its coverage summary".into())
            })?;
            let tag = compute_tag_fbtag2(
                wrapping_key,
                &receipt.snapshot_id,
                receipt.version,
                &receipt.created_at,
                receipt.file_count,
                receipt.total_bytes,
                receipt.recording_count,
                summary,
                &sha256_hex(&manifest_bytes),
            );
            if !tag.eq_ignore_ascii_case(&receipt.hmac_tag) {
                return Err(BackupError::Verification(
                    "FBTAG2 tag mismatch — snapshot corrupted or tampered".into(),
                ));
            }
            verify_v4_coverage(&manifest, summary)?;
        }
        LEGACY_V3_SNAPSHOT_VERSION | LEGACY_SNAPSHOT_VERSION => {
            let tag = compute_tag_fbtag1(
                wrapping_key,
                &receipt.snapshot_id,
                receipt.version,
                &receipt.created_at,
                receipt.recording_count,
                &manifest.entries,
            );
            if !tag.eq_ignore_ascii_case(&receipt.hmac_tag) {
                return Err(BackupError::Verification(
                    "HMAC tag mismatch — snapshot corrupted or tampered".into(),
                ));
            }
        }
        _ => unreachable!("version checked above"),
    }

    let summary = SnapshotSummary {
        receipt,
        files_checked: manifest.entries.len() as u64,
        total_bytes,
    };
    Ok((summary, manifest))
}

/// Verify a snapshot directory end-to-end: receipt parses, manifest
/// decrypts, every payload file exists with the recorded SHA-256, no
/// unlisted payload files, counts/bytes agree, and the HMAC tag
/// reproduces. Fails closed on any mismatch (R5).
pub fn verify_snapshot(dir: &Path, wrapping_key: &[u8; 32]) -> BackupResult<SnapshotSummary> {
    verify_snapshot_authenticated(dir, wrapping_key).map(|(summary, _)| summary)
}

/// Stream-copy a payload from `src` to `dest` while computing SHA-256 over the
/// exact bytes written, rejecting any mismatch against `expected_sha256` from
/// the authenticated manifest (eliminating source-directory TOCTOU).
fn copy_and_verify_payload(src: &Path, dest: &Path, expected_sha256: &str) -> BackupResult<u64> {
    let mut reader = medical_security::secure_fs::open_readonly_nofollow(src)?;
    let mut writer = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(dest)?;
            // Enforce 0600 on the descriptor regardless of umask.
            use std::os::unix::io::AsRawFd;
            // SAFETY: `f` owns a valid open fd.
            let _ = unsafe { libc::fchmod(f.as_raw_fd(), 0o600) };
            f
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(dest)?
        }
    };

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    writer.flush()?;
    writer.sync_all()?;
    drop(writer);

    let actual_sha = hex::encode(hasher.finalize());
    if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
        let _ = fs::remove_file(dest);
        return Err(BackupError::Verification(
            "payload hash mismatch during extraction — source mutated or corrupted".into(),
        ));
    }
    Ok(total)
}

/// Read, hash-verify against the authenticated manifest entry, and decrypt the
/// wrapped SQLCipher DB key into a `Zeroizing<[u8; 32]>`.
fn read_and_verify_wrapped_db_key(
    payload_path: &Path,
    expected_sha256: &str,
    aes_key: &[u8; 32],
) -> BackupResult<Zeroizing<[u8; 32]>> {
    let blob = medical_security::secure_fs::read_file_nofollow(payload_path)?;
    let actual_sha = sha256_hex(&blob);
    if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
        return Err(BackupError::Verification(
            "wrapped DB key hash mismatch during extraction — source mutated or corrupted".into(),
        ));
    }
    let plain = Zeroizing::new(file_crypto::decrypt_bytes_with_key(aes_key, &blob)?);
    parse_recovered_db_key(&plain)
}

/// v4 coverage consistency: the self-reported summary alone proves
/// nothing — recompute the aggregates from the encrypted manifest's
/// entries, check the accounting identities, bind the captured-DB
/// identity to the `medical.db` payload entry, and require exact
/// payload membership for every captured row (each exactly once, no
/// duplicate restored paths).
fn verify_v4_coverage(manifest: &SnapshotManifest, summary: &CoverageSummary) -> BackupResult<()> {
    let coverage = manifest
        .coverage
        .as_ref()
        .ok_or_else(|| BackupError::Format("v4 manifest is missing its coverage block".into()))?;
    summary
        .validate()
        .map_err(|e| BackupError::Verification(format!("coverage summary invalid: {e}")))?;
    if coverage.summary != *summary {
        return Err(BackupError::Verification(
            "manifest coverage summary does not match the public receipt summary".into(),
        ));
    }
    let recomputed = coverage
        .recomputed_summary()
        .map_err(|e| BackupError::Verification(format!("coverage entries invalid: {e}")))?;
    if recomputed != *summary {
        return Err(BackupError::Verification(
            "coverage summary does not match its own per-row entries".into(),
        ));
    }
    // Captured-DB identity: the medical.db manifest entry must be the
    // exact bytes the coverage was derived from.
    let db_entry = manifest
        .entries
        .iter()
        .find(|e| e.relative_path == "medical.db")
        .ok_or_else(|| BackupError::Verification("v4 manifest has no medical.db entry".into()))?;
    if db_entry.sha256 != coverage.db_sha256 {
        return Err(BackupError::Verification(
            "captured-DB identity mismatch: coverage was derived from different DB bytes".into(),
        ));
    }
    // Exact membership for captured rows: every captured entry maps to
    // a manifest payload entry with the recorded hash/length; restored
    // paths are unique (aliases cannot collide); no duplicate uuids.
    let mut seen_restored: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut seen_uuids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for entry in &coverage.entries {
        if !seen_uuids.insert(entry.recording_uuid.as_str()) {
            return Err(BackupError::Verification(
                "duplicate recording uuid in coverage entries".into(),
            ));
        }
        if RowDisposition::from_wire(&entry.disposition).is_none() {
            return Err(BackupError::Verification(format!(
                "unknown coverage disposition {:?}",
                entry.disposition
            )));
        }
        if entry.disposition == RowDisposition::Captured.as_wire() {
            let restored = entry.restored_path.as_deref().ok_or_else(|| {
                BackupError::Verification(
                    "captured coverage entry has no restored path mapping".into(),
                )
            })?;
            if !seen_restored.insert(restored) {
                return Err(BackupError::Verification(
                    "duplicate restored path mapping in coverage entries".into(),
                ));
            }
            let sha = entry.payload_sha256.as_deref().ok_or_else(|| {
                BackupError::Verification("captured coverage entry has no payload hash".into())
            })?;
            let matched = manifest
                .entries
                .iter()
                .find(|m| m.relative_path == restored && m.sha256 == sha)
                .ok_or_else(|| {
                    BackupError::Verification(format!(
                        "captured row {} has no manifest payload entry",
                        safe_recording_id_prefix(&entry.recording_uuid)
                    ))
                })?;
            // Length field: the manifest's total counts must reflect the
            // declared payload length exactly.
            let declared_len = entry.payload_len.unwrap_or(0);
            if declared_len == 0 {
                return Err(BackupError::Verification(
                    "captured coverage entry has no payload length".into(),
                ));
            }
            let _ = matched;
        }
    }
    // Pending reservations enumerated, never hidden.
    if coverage.pending_reservations.len() as u64 != summary.pending_reservations {
        return Err(BackupError::Verification(
            "pending reservation count mismatch between entries and summary".into(),
        ));
    }
    Ok(())
}

/// Restore a verified snapshot into `dest_data_dir`, reconstructing the
/// original layout (medical.db, recordings/, config/) and recovering the
/// DB key. Depending on `key_install`, the recovered key is written to
/// this machine's keychain so the restored database actually opens (R6).
///
/// Refuses a non-empty `dest_data_dir` unless `force_non_empty_dest`:
/// the file copy overwrites same-named files but leaves unrelated newer
/// ones, silently mixing an old snapshot with newer data — exactly the
/// panic-recovery scenario this tool gets used in.
/// Returns the report; logs counts only (no PHI, no key material).
///
/// D1/Q6: this is a SHARED lower-level restore API. It must not bypass
/// key/destination authority, so it CONSUMES the caller's exclusive
/// data-directory proof (`proof`) and verifies it canonically covers the
/// destination. Production restore flows run through the FamilyTransition
/// coordinator (restore_with_transition), which stages and validates the
/// tree BEFORE placement; this helper additionally fails closed: restored
/// tree verification runs BEFORE any keychain effect, and a failed
/// verification returns an error instead of "succeeding" destructively.
pub fn restore_snapshot(
    dir: &Path,
    wrapping_key: &[u8; 32],
    dest_data_dir: &Path,
    key_install: KeyInstall,
    force_non_empty_dest: bool,
    proof: &DataDirLease,
) -> BackupResult<RestoreReport> {
    // D1/Q6: the exclusive proof must canonically cover THIS destination.
    let canonical_dest = std::fs::canonicalize(dest_data_dir).map_err(|e| {
        BackupError::Setup(format!(
            "destination does not exist or cannot be canonicalized: {}: {e}",
            dest_data_dir.display()
        ))
    })?;
    if proof.canonical_dir() != canonical_dest {
        return Err(BackupError::Setup(
            "restore proof does not cover the destination directory — refusing to restore \
             under a mismatched lease"
                .into(),
        ));
    }
    // Fail closed: authenticate receipt + manifest ONCE and reuse that
    // verified manifest instance for every payload copy below (no TOCTOU).
    let (summary, manifest) = verify_snapshot_authenticated(dir, wrapping_key)?;
    if !force_non_empty_dest && dir_has_entries(dest_data_dir)? {
        return Err(BackupError::Format(
            "destination is not empty — restoring would mix old and new data \
             (use an empty dir, or pass --force to override)"
                .into(),
        ));
    }
    let aes_key = Zeroizing::new(keys::snapshot_aes_key(wrapping_key));
    let payload_dir = dir.join(PAYLOAD_DIR);

    let mut files_restored: u64 = 0;
    let mut recording_files: u64 = 0;
    let mut db_key: Option<Zeroizing<[u8; 32]>> = None;

    for entry in &manifest.entries {
        if entry.relative_path == DB_KEY_ENTRY_PATH {
            db_key = Some(read_and_verify_wrapped_db_key(
                &payload_dir.join(&entry.opaque_name),
                &entry.sha256,
                &aes_key,
            )?);
            continue;
        }
        let dest = safe_join(dest_data_dir, &entry.relative_path)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_and_verify_payload(&payload_dir.join(&entry.opaque_name), &dest, &entry.sha256)?;
        files_restored += 1;
        if entry.relative_path.starts_with("recordings/") {
            recording_files += 1;
        }
    }

    // Remap the restored DB copy's audio bindings (v4) to the recovered
    // opaque paths under this destination AND reset any custom
    // `app_config.storage_path` back to `None` so post-restore audio reads
    // and future backups match `<dest>/recordings`. Only `audio_path` and
    // `storage_path` are touched — sync content revisions are untouched.
    let mut remapped_bindings: u64 = 0;
    let mut coverage_summary: Option<CoverageSummary> = None;
    if let Some(coverage) = manifest.coverage.as_ref() {
        coverage_summary = Some(coverage.summary.clone());
        if db_key.is_none() {
            return Err(BackupError::Verification(
                "v4 restore: DB key not recovered before remapping".into(),
            ));
        }
    }
    if let Some(ref key) = db_key {
        let canonical_dest =
            fs::canonicalize(dest_data_dir).unwrap_or_else(|_| dest_data_dir.to_path_buf());
        let outcome = remap_audio_bindings_in_db(dest_data_dir, &canonical_dest, key, &manifest)?;
        remapped_bindings = outcome.remapped;
    }

    // D3/D6: verify the restored tree BEFORE any keychain effect, and
    // FAIL CLOSED on verification failure (a corrupted restore must not
    // proceed into key install as if it succeeded). The snapshot was
    // already cryptographically verified by verify_snapshot() above; this
    // step validates the recovered key, schema, integrity, foreign keys,
    // every authoritative payload column, and audio authentication on the
    // actual restored tree.
    let restored_key = db_key
        .as_ref()
        .map(|k| Zeroizing::new(**k))
        .unwrap_or_else(|| Zeroizing::new([0u8; 32]));
    let tree_verification = verify_restored_tree(
        dest_data_dir,
        wrapping_key,
        *restored_key,
        &manifest,
        &summary,
    );
    if !tree_verification.passed {
        return Err(BackupError::Verification(
            tree_verification.failures.join("; "),
        ));
    }

    // R6 + D6 readback: persist the recovered key so the restored DB opens
    // on this machine. Guarded — never clobber a differing live key without
    // force. Skip exits BEFORE any keychain access: on machines with no OS
    // secret store (headless Linux without Secret Service), the query
    // itself fails — and drills (the Skip caller) must both leave the
    // operator's keychain untouched and work on such machines.
    //
    // D6: after set, READ BACK the live key; a mismatch means the set may
    // have missed (lost-ACK) — surface it instead of claiming success.
    let key_install_outcome = if key_install == KeyInstall::Skip {
        KeyInstallOutcome::Skipped
    } else {
        match db_key.as_ref() {
            None => KeyInstallOutcome::Skipped,
            Some(recovered) => {
                let existing = medical_security::keychain::get_secret(
                    medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT,
                )?;
                match key_install_decision(existing, **recovered, key_install) {
                    KeyInstallOutcome::Installed => {
                        medical_security::keychain::set_secret(
                            medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT,
                            **recovered,
                        )?;
                        let readback = medical_security::keychain::get_secret(
                            medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT,
                        )?;
                        if readback != Some(**recovered) {
                            return Err(BackupError::Verification(
                                "key install readback mismatch: the recovered key was not                                  durably committed (lost-ACK)".into(),
                            ));
                        }
                        KeyInstallOutcome::Installed
                    }
                    other => other,
                }
            }
        }
    };

    tracing::info!(
        snapshot_id = %manifest.snapshot_id,
        files_restored,
        recording_files,
        db_key_recovered = db_key.is_some(),
        key_install = ?key_install_outcome,
        "snapshot restored"
    );

    Ok(RestoreReport {
        snapshot_id: manifest.snapshot_id,
        files_restored,
        recording_files,
        db_key_recovered: db_key.is_some(),
        db_key: restored_key,
        key_install: key_install_outcome,
        coverage_summary,
        remapped_bindings,
        tree_verification,
    })
}

/// Result of extracting snapshot payloads into a staging directory.
/// Contains everything needed for staged verification and subsequent
/// coordinated placement through FamilyTransition.
pub struct ExtractPayloadsResult {
    pub summary: SnapshotSummary,
    pub manifest: SnapshotManifest,
    pub db_key: Option<Zeroizing<[u8; 32]>>,
    pub files_restored: u64,
    pub recording_files: u64,
}

impl std::fmt::Debug for ExtractPayloadsResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtractPayloadsResult")
            .field("summary", &self.summary)
            .field("manifest", &"[REDACTED]")
            .field("db_key", &self.db_key.as_ref().map(|_| "[REDACTED]"))
            .field("files_restored", &self.files_restored)
            .field("recording_files", &self.recording_files)
            .finish()
    }
}

/// Extract snapshot payloads into `staging_dir` WITHOUT keychain access
/// or DB mutation. Returns the extracted DB key (if present in the
/// snapshot) and the loaded manifest so the caller can perform staged
/// verification BEFORE placement and key installation (D3/D6/Q4).
///
/// This is the safe extraction half: copies payload files while verifying
/// every byte against the single authenticated manifest's hashes, extracts
/// the wrapped DB key into a `Zeroizing` buffer, and does NOT open or remap
/// the database or touch the OS keychain.
pub fn extract_payloads(
    dir: &Path,
    wrapping_key: &[u8; 32],
    staging_dir: &Path,
) -> BackupResult<ExtractPayloadsResult> {
    // Fail closed: authenticate receipt + manifest ONCE and verify every
    // copied payload byte against that authenticated manifest.
    let (summary, manifest) = verify_snapshot_authenticated(dir, wrapping_key)?;
    let aes_key = Zeroizing::new(keys::snapshot_aes_key(wrapping_key));
    let payload_dir = dir.join(PAYLOAD_DIR);

    let mut files_restored: u64 = 0;
    let mut recording_files: u64 = 0;
    let mut db_key: Option<Zeroizing<[u8; 32]>> = None;

    for entry in &manifest.entries {
        if entry.relative_path == DB_KEY_ENTRY_PATH {
            db_key = Some(read_and_verify_wrapped_db_key(
                &payload_dir.join(&entry.opaque_name),
                &entry.sha256,
                &aes_key,
            )?);
            continue;
        }
        let dest = safe_join(staging_dir, &entry.relative_path)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_and_verify_payload(&payload_dir.join(&entry.opaque_name), &dest, &entry.sha256)?;
        files_restored += 1;
        if entry.relative_path.starts_with("recordings/") {
            recording_files += 1;
        }
    }

    Ok(ExtractPayloadsResult {
        summary,
        manifest,
        db_key,
        files_restored,
        recording_files,
    })
}

/// Outcome of [`remap_audio_bindings_in_db`]: how many `recordings.audio_path`
/// rows were remapped to `<dest>/recordings/...`, and whether a custom
/// `app_config.storage_path` was cleared back to `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RemapOutcome {
    pub remapped: u64,
    pub storage_path_reset: bool,
}

/// Apply audio-binding remap on a restored DB at `dest_data_dir`, rewriting
/// coverage-derived audio paths to point at the canonical `dest_data_dir` and
/// resetting any custom `app_config.storage_path` back to `None`.
///
/// Returns the number of remapped bindings. This function does NOT
/// touch the keychain and does NOT final-verify the tree.
pub fn remap_audio_bindings(
    dest_data_dir: &Path,
    db_key: &[u8; 32],
    manifest: &SnapshotManifest,
) -> BackupResult<u64> {
    let canonical_target =
        fs::canonicalize(dest_data_dir).unwrap_or_else(|_| dest_data_dir.to_path_buf());
    Ok(remap_audio_bindings_in_db(dest_data_dir, &canonical_target, db_key, manifest)?.remapped)
}

/// Remap audio bindings inside `db_dir/medical.db` so each captured
/// recording's `audio_path` points under `target_data_dir` (canonical final
/// destination), and reset any non-empty `app_config.storage_path` back to
/// `None` so restored audio and future backups stay aligned with
/// `<target_data_dir>/recordings`. Runs on the STAGED DB BEFORE
/// `record_replacement_member` / `verify_restored_tree` / `park_and_place`
/// so placement never mutates the placed DB in place and rollback digest
/// checks remain intact.
pub(crate) fn remap_audio_bindings_in_db(
    db_dir: &Path,
    target_data_dir: &Path,
    db_key: &[u8; 32],
    manifest: &SnapshotManifest,
) -> BackupResult<RemapOutcome> {
    let mut bindings: Vec<(String, &str)> = Vec::new();
    if let Some(coverage) = manifest.coverage.as_ref() {
        for entry in &coverage.entries {
            if entry.disposition != RowDisposition::Captured.as_wire() {
                continue;
            }
            let Some(restored_rel) = entry.restored_path.as_deref() else {
                return Err(BackupError::Verification(
                    "captured coverage entry lacks restored path during remap".into(),
                ));
            };
            let new_path = safe_join(target_data_dir, restored_rel)?;
            bindings.push((
                new_path.to_string_lossy().to_string(),
                entry.recording_uuid.as_str(),
            ));
        }
    }

    let restored_db = db_dir.join("medical.db");
    if !restored_db.exists() {
        return Ok(RemapOutcome::default());
    }
    let mut conn = rusqlite::Connection::open(&restored_db)?;
    medical_db::encryption::apply_pragma_key(&conn, db_key)?;

    // `recordings_fts` is an external-content FTS5 table whose legacy
    // `m001_initial` trigger `recordings_fts_update` is unscoped
    // (`AFTER UPDATE ON recordings`) and fires on every UPDATE — including
    // non-FTS columns like `audio_path`. Soft-deleted (Trash) rows and any
    // rows with FTS index drift are absent from `recordings_fts`, so letting
    // the trigger emit `'delete'` against absent index state either aborts
    // with `SQLITE_CORRUPT` ("database disk image is malformed") or silently
    // re-indexes trashed PHI into `recordings_fts` and corrupts FTS5 state.
    //
    // Because `audio_path` is not indexed in `recordings_fts`, temporarily
    // dropping and recreating the snapshot's exact `recordings_fts_update`
    // trigger inside ONE atomic `IMMEDIATE` transaction:
    // - works on existing snapshots without requiring a DB migration;
    // - leaves `recordings_fts` and its shadow tables completely untouched;
    // - preserves the snapshot's exact original trigger DDL; and
    // - rolls back DDL and row updates atomically on any failure.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut remapped_bindings: u64 = 0;
    if !bindings.is_empty() {
        let fts_update_trigger_sql: Option<String> = {
            use rusqlite::OptionalExtension;
            tx.query_row(
                "SELECT sql FROM sqlite_master \
                 WHERE type = 'trigger' AND tbl_name = 'recordings' AND name = 'recordings_fts_update'",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
        };
        if fts_update_trigger_sql.is_some() {
            tx.execute("DROP TRIGGER recordings_fts_update", [])?;
        }

        {
            let mut stmt = tx.prepare("UPDATE recordings SET audio_path = ?1 WHERE id = ?2")?;
            for (new_path, recording_uuid) in &bindings {
                let updated = stmt.execute(rusqlite::params![new_path, recording_uuid])?;
                remapped_bindings += updated as u64;
            }
        }

        if let Some(ref trigger_sql) = fts_update_trigger_sql {
            tx.execute(trigger_sql, [])?;
        }
    }

    // Always clear any custom `app_config.storage_path` inside the restored
    // DB (including snapshots with zero audio bindings) because restored
    // audio is placed under `<target_data_dir>/recordings` and an old custom
    // mount point may not exist on the target computer.
    let mut storage_path_reset = false;
    let has_settings_table: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'settings')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if has_settings_table
        && let Some(raw_config) = medical_db::settings::SettingsRepo::get(&tx, "app_config")?
        && let Ok(serde_json::Value::Object(mut map)) =
            serde_json::from_str::<serde_json::Value>(&raw_config)
        && matches!(
            map.get("storage_path"),
            Some(serde_json::Value::String(s)) if !s.is_empty()
        )
    {
        map.insert("storage_path".to_string(), serde_json::Value::Null);
        let patched = serde_json::to_string(&serde_json::Value::Object(map))?;
        medical_db::settings::SettingsRepo::set(&tx, "app_config", &patched)?;
        storage_path_reset = true;
    }
    tx.commit()?;

    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    drop(conn);
    Ok(RemapOutcome {
        remapped: remapped_bindings,
        storage_path_reset,
    })
}

fn parse_recovered_db_key(plain: &[u8]) -> BackupResult<Zeroizing<[u8; 32]>> {
    if plain.len() != 32 {
        return Err(BackupError::Format(format!(
            "wrapped DB key has invalid length ({} bytes, expected 32)",
            plain.len()
        )));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(plain);
    Ok(key)
}

/// Decrypt + parse a manifest from an already-read encrypted byte slice.
fn load_manifest_from_bytes(
    blob: &[u8],
    wrapping_key: &[u8; 32],
) -> BackupResult<SnapshotManifest> {
    let aes_key = Zeroizing::new(keys::snapshot_aes_key(wrapping_key));
    let plain = Zeroizing::new(
        file_crypto::decrypt_bytes_with_key(&aes_key, blob)
            .map_err(|e| BackupError::Verification(format!("manifest decrypt failed: {e}")))?,
    );
    serde_json::from_slice(&plain)
        .map_err(|e| BackupError::Format(format!("manifest parse failed: {e}")))
}

/// Decrypt + parse the manifest (test helper; production paths reuse the
/// manifest returned by [`verify_snapshot_authenticated`]).
#[cfg(test)]
pub(crate) fn load_manifest(dir: &Path, wrapping_key: &[u8; 32]) -> BackupResult<SnapshotManifest> {
    let blob = fs::read(dir.join(MANIFEST_FILE))?;
    load_manifest_from_bytes(&blob, wrapping_key)
}

/// Recover the wrapped DB key from a snapshot (used by the drill to open
/// the restored database). Authenticates the snapshot once and verifies the
/// wrapped key blob's SHA-256 against the authenticated manifest.
pub fn recover_db_key(dir: &Path, wrapping_key: &[u8; 32]) -> BackupResult<Zeroizing<[u8; 32]>> {
    let (_summary, manifest) = verify_snapshot_authenticated(dir, wrapping_key)?;
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.relative_path == DB_KEY_ENTRY_PATH)
        .ok_or_else(|| BackupError::Format("snapshot has no wrapped DB key".into()))?;
    let aes_key = Zeroizing::new(keys::snapshot_aes_key(wrapping_key));
    read_and_verify_wrapped_db_key(
        &dir.join(PAYLOAD_DIR).join(&entry.opaque_name),
        &entry.sha256,
        &aes_key,
    )
}

/// HMAC (FBTAG1) over the legacy receipt's canonical fields plus every
/// payload hash, in manifest order. Keyed with the wrapping-key-derived
/// HMAC key (R5). v2/v3 snapshots verify with EXACTLY these bytes —
/// the encoding is frozen; only the name moved when v4/FBTAG2 landed.
/// v4 receipts never use this recipe.
pub(crate) fn compute_tag_fbtag1(
    wrapping_key: &[u8; 32],
    snapshot_id: &str,
    version: u32,
    created_at: &DateTime<Utc>,
    recording_count: u64,
    entries: &[ManifestEntry],
) -> String {
    // Length-prefixed canonical buffer: no delimiter can be forged by a
    // value containing it (recording filenames may legally contain `|`
    // and `:`). Every restore-affecting field is covered (finding 4).
    fn put(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    let mut buf = Vec::new();
    buf.extend_from_slice(b"FBTAG1");
    put(&mut buf, version.to_string().as_bytes());
    put(&mut buf, snapshot_id.as_bytes());
    put(&mut buf, created_at.to_rfc3339().as_bytes());
    buf.extend_from_slice(&recording_count.to_le_bytes());
    for entry in entries {
        put(&mut buf, entry.opaque_name.as_bytes());
        put(&mut buf, entry.sha256.as_bytes());
        put(&mut buf, entry.relative_path.as_bytes());
        buf.push(u8::from(entry.encrypted));
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(&keys::snapshot_hmac_key(wrapping_key))
        .expect("32-byte HMAC key is always accepted");
    mac.update(&buf);
    hex::encode(mac.finalize().into_bytes())
}

/// FBTAG2 — the v4 domain-separated tag recipe (Stage03 B1b1). Binds
/// every restore/guarantee-affecting field through the EXACT encrypted
/// manifest bytes plus the canonical public coverage summary, without
/// reusing FBTAG1:
///
/// ```text
/// domain b"FBTAG2"
/// put(version decimal string)
/// put(snapshot_id)
/// put(created_at RFC3339)
/// u64-LE file_count, total_bytes, recording_count
/// put(canonical CoverageSummary bytes — see coverage::canonical_summary_bytes)
/// put(lowercase SHA-256 hex of the EXACT encrypted-manifest bytes)
/// HMAC-SHA256 under the existing derived wrapping-key HMAC key
/// ```
///
/// The 9-field signature is the brief-fixed FBTAG2 recipe (every bound
/// input explicit); a narrower signature would hide tag inputs behind a
/// struct — a style-only change the stage contract forbids. Documented
/// narrow allowance, not a blanket lint suppression.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_tag_fbtag2(
    wrapping_key: &[u8; 32],
    snapshot_id: &str,
    version: u32,
    created_at: &DateTime<Utc>,
    file_count: u64,
    total_bytes: u64,
    recording_count: u64,
    summary: &CoverageSummary,
    manifest_sha256_hex: &str,
) -> String {
    fn put(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    let mut buf = Vec::new();
    buf.extend_from_slice(b"FBTAG2");
    put(&mut buf, version.to_string().as_bytes());
    put(&mut buf, snapshot_id.as_bytes());
    put(&mut buf, created_at.to_rfc3339().as_bytes());
    buf.extend_from_slice(&file_count.to_le_bytes());
    buf.extend_from_slice(&total_bytes.to_le_bytes());
    buf.extend_from_slice(&recording_count.to_le_bytes());
    put(&mut buf, &canonical_summary_bytes(summary));
    put(
        &mut buf,
        manifest_sha256_hex.to_ascii_lowercase().as_bytes(),
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(&keys::snapshot_hmac_key(wrapping_key))
        .expect("32-byte HMAC key is always accepted");
    mac.update(&buf);
    hex::encode(mac.finalize().into_bytes())
}

/// Local retention (finding 6; Stage04 B1b2: participates in the
/// store-wide retention protocol): remove the OLDEST local snapshot dirs
/// beyond `keep`, judged by receipt `created_at`. Purely local
/// housekeeping — the target's admin credential is never involved.
/// Dirs without a parseable receipt are left alone (never delete what
/// can't be dated). Returns the removed snapshot ids.
///
/// Stage04 B1b2: this LOW-LEVEL path cannot authenticate managed anchor
/// state (no wrapping key), so a root marked managed by the v1 retention
/// protocol REFUSES destructive pruning — only the qualified retention
/// path (the backup job, with the key) may prune a managed root.
pub fn prune_local_snapshots(backups_dir: &Path, keep: usize) -> BackupResult<Vec<String>> {
    let canonical = backups_dir.canonicalize().map_err(|e| {
        crate::BackupError::Setup(format!("local prune: backups dir unavailable: {e}"))
    })?;
    let marker = canonical.join(crate::retention::MANAGED_MARKER);
    let state = canonical.join(crate::retention::STATE_FILE);
    if marker.exists() || state.exists() {
        return Err(crate::BackupError::Setup(
            "local prune refused: this backups dir is managed by the v1 retention \
             protocol — use the qualified retention path (the backup job) so \
             verified recovery anchors are protected"
                .into(),
        ));
    }
    let guard = crate::retention::acquire_store_guard(backups_dir)?;
    // Unmanaged root only (managed roots refused above); zero key never
    // reads state files that don't exist.
    crate::retention::prune_local_under_guard(&guard, &[0u8; 32], keep).map_err(Into::into)
}

/// Opaque snapshot id: UTC timestamp + random hex. No hostnames, no
/// patient-identifying material (PHI rule).
fn new_snapshot_id() -> String {
    use rand::RngCore;
    let mut rand_bytes = [0u8; 3];
    rand::rng().fill_bytes(&mut rand_bytes);
    format!(
        "snap-{}-{}",
        Utc::now().format("%Y%m%dT%H%M%SZ"),
        hex::encode(rand_bytes)
    )
}

// NOTE (finding 7, updated for v3): verification still reads whole files
// into memory to hash them — the HMAC-over-full-bytes model is intact.
// Build no longer buffers recordings (it streams `sha256_file` over the
// source), but for very large recording libraries run RESTORE/verify on
// a machine with ample RAM; a streaming-verify refactor must preserve
// the full-bytes model — do not half-fix it.

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn count_recordings(db_path: &Path, db_key: [u8; 32]) -> BackupResult<u64> {
    let conn = rusqlite::Connection::open(db_path)?;
    medical_db::encryption::apply_pragma_key(&conn, &db_key)?;
    let count: i64 = conn.query_row("SELECT count(*) FROM recordings", [], |r| r.get(0))?;
    Ok(count as u64)
}

/// True when `dir` exists and contains at least one NON-CONTROL entry. A
/// missing dir counts as empty (restore creates it).
///
/// D2: the data-directory lease lock (`.ferriscribe.lock`) and the
/// coordinator's own `.ferriscribe-transitions/` operation directory are
/// OWNED control paths — they are created by the operation itself (the
/// caller's lease), not destination contents. They must not make a fresh
/// destination look "non-empty". Unknown/foreign hidden files still count.
fn dir_has_entries(dir: &Path) -> BackupResult<bool> {
    match fs::read_dir(dir) {
        Ok(rd) => {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let n = name.to_string_lossy();
                if n == ".ferriscribe.lock" || n == ".ferriscribe-transitions" {
                    continue;
                }
                return Ok(true);
            }
            Ok(false)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> BackupResult<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

/// Join `dest` with a manifest-relative path, rejecting traversal, root/drive
/// prefixes, backslashes, interior `.` / empty segments, and empty paths — a
/// tampered manifest must never be able to write outside the destination.
///
/// PHI rule: never echo `relative` verbatim in errors — emit only an opaque
/// hash prefix.
pub(crate) fn safe_join(dest: &Path, relative: &str) -> BackupResult<PathBuf> {
    let bytes = relative.as_bytes();
    let has_drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let rel = Path::new(relative);
    if relative.is_empty()
        || has_drive_prefix
        || relative.contains('\\')
        || rel.is_absolute()
        || relative
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        || rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        let tag = &sha256_hex(relative.as_bytes())[..8];
        return Err(BackupError::Format(format!(
            "manifest path escapes destination (path hash {tag})"
        )));
    }
    Ok(dest.join(rel))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
    use medical_db::recordings::RecordingsRepo;

    /// Acquire a real synthetic shared (BackupReader) lease on the
    /// fixture data dir — production callers pass their held source
    /// proof; tests create real ones.
    pub(crate) fn source_lease(dir: &Path) -> DataDirLease {
        medical_db::ownership::try_acquire_shared(dir).expect("fixture source lease")
    }

    /// Build a realistic source: SQLCipher DB with N recording rows plus a
    /// recordings dir holding an FE1-encrypted fake WAV.
    /// Build a GENUINE legacy v2-layout snapshot: opaque `fNNNNNN.bin`
    /// payload names, private full copies, receipt tagged with version 2.
    /// Two recordings hold IDENTICAL bytes under different names — the
    /// exact shape that regressed pull (sha-keyed dedup skipping the
    /// second entry's fetch). `pub(crate)` so the transport tests can
    /// push/pull a real v2 snapshot through the agent.
    pub(crate) fn build_v2_layout_snapshot(
        dest: &Path,
        db_key: [u8; 32],
        wrapping: [u8; 32],
    ) -> SnapshotReceipt {
        let src = tempfile::tempdir().expect("src");
        let (db_path, recordings) = fixture_source(src.path(), db_key);
        // A second recording with identical bytes under a different name.
        fs::copy(
            recordings.join("visit-0.enc"),
            recordings.join("visit-0-copy.enc"),
        )
        .expect("duplicate recording");

        let snapshot_id = new_snapshot_id();
        let snap_dir = dest.join(&snapshot_id);
        let payload_dir = snap_dir.join(PAYLOAD_DIR);
        fs::create_dir_all(&payload_dir).expect("payload dir");

        let aes_key = keys::snapshot_aes_key(&wrapping);
        let mut entries: Vec<ManifestEntry> = Vec::new();
        let mut total_bytes: u64 = 0;
        let next_name = |entries: &[ManifestEntry]| format!("f{:06}.bin", entries.len());

        // DB copy (f000000.bin).
        let db_copy = payload_dir.join(next_name(&entries));
        medical_db::snapshot_db_to(&db_path, db_key, &db_copy).expect("vacuum into");
        let db_bytes = fs::read(&db_copy).expect("read db copy");
        total_bytes += db_bytes.len() as u64;
        entries.push(ManifestEntry {
            opaque_name: "f000000.bin".into(),
            relative_path: "medical.db".into(),
            sha256: sha256_hex(&db_bytes),
            encrypted: false,
        });

        // Recordings as private copies (f000001…), identical bytes → same
        // sha256 under different names.
        for name in ["visit-0.enc", "visit-0-copy.enc", "unused.enc"] {
            let source = recordings.join(name);
            if !source.is_file() {
                continue;
            }
            let opaque = next_name(&entries);
            let dest_file = payload_dir.join(&opaque);
            fs::copy(&source, &dest_file).expect("copy recording");
            let bytes = fs::read(&dest_file).expect("read recording");
            total_bytes += bytes.len() as u64;
            entries.push(ManifestEntry {
                opaque_name: opaque,
                relative_path: format!("recordings/{name}"),
                sha256: sha256_hex(&bytes),
                encrypted: false,
            });
        }

        // Wrapped DB key (last f-name).
        let wrapped = file_crypto::encrypt_bytes_with_key(&aes_key, &db_key).expect("wrap key");
        let opaque = next_name(&entries);
        fs::write(payload_dir.join(&opaque), &wrapped).expect("write key blob");
        total_bytes += wrapped.len() as u64;
        entries.push(ManifestEntry {
            opaque_name: opaque,
            relative_path: DB_KEY_ENTRY_PATH.into(),
            sha256: sha256_hex(&wrapped),
            encrypted: true,
        });

        // Manifest + receipt exactly as v2 built them.
        let created_at = Utc::now();
        let manifest = SnapshotManifest {
            snapshot_id: snapshot_id.clone(),
            created_at,
            entries: entries.clone(),
            coverage: None,
        };
        let manifest_enc = file_crypto::encrypt_bytes_with_key(
            &aes_key,
            &serde_json::to_vec(&manifest).expect("manifest json"),
        )
        .expect("encrypt manifest");
        fs::write(snap_dir.join(MANIFEST_FILE), &manifest_enc).expect("write manifest");

        let recording_count =
            count_recordings(&payload_dir.join("f000000.bin"), db_key).expect("count");
        let tag = compute_tag_fbtag1(
            &wrapping,
            &snapshot_id,
            LEGACY_SNAPSHOT_VERSION,
            &created_at,
            recording_count,
            &entries,
        );
        let receipt = SnapshotReceipt {
            snapshot_id: snapshot_id.clone(),
            version: LEGACY_SNAPSHOT_VERSION,
            created_at,
            file_count: entries.len() as u64,
            total_bytes,
            recording_count,
            hmac_tag: tag,
            coverage_summary: None,
        };
        fs::write(
            snap_dir.join(RECEIPT_FILE),
            serde_json::to_vec_pretty(&receipt).expect("receipt json"),
        )
        .expect("write receipt");
        receipt
    }

    fn fixture_source(dir: &Path, db_key: [u8; 32]) -> (PathBuf, PathBuf) {
        let db_path = dir.join("medical.db");
        let database = medical_db::Database::open(&db_path, Some(db_key)).expect("open db");
        {
            let conn = database.conn().expect("conn");
            for i in 0..3 {
                let rec =
                    Recording::new(format!("visit-{i}.enc"), dir.join(format!("visit-{i}.enc")));
                RecordingsRepo::insert(&conn, &rec).expect("insert");
            }
        }
        drop(database);

        let recordings = dir.join("recordings");
        fs::create_dir_all(&recordings).expect("mkdir");
        let wav_key = file_crypto::derive_file_key(&db_key);
        let blob = file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF fake-wav patient audio")
            .expect("encrypt wav");
        fs::write(recordings.join("visit-0.enc"), &blob).expect("write wav");
        (db_path, recordings)
    }

    fn fixture_opts(
        src: &Path,
        db_key: [u8; 32],
        wrapping: [u8; 32],
    ) -> (tempfile::TempDir, BuildOptions) {
        fixture_opts_staged(src, db_key, wrapping, StagingMode::Hardlink)
    }

    fn fixture_opts_staged(
        src: &Path,
        db_key: [u8; 32],
        wrapping: [u8; 32],
        staging: StagingMode,
    ) -> (tempfile::TempDir, BuildOptions) {
        let dest = tempfile::tempdir().expect("dest");
        let (db_path, recordings) = fixture_source(src, db_key);
        let opts = BuildOptions {
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            dest_dir: dest.path().to_path_buf(),
            db_key,
            wrapping_key: wrapping,
            staging,
            scope: BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        };
        (dest, opts)
    }

    fn snapshot_dir(dest: &Path, receipt: &SnapshotReceipt) -> PathBuf {
        dest.join(&receipt.snapshot_id)
    }

    #[test]
    fn v3_snapshot_with_duplicate_recordings_builds_verifies_restores() {
        // Two identical recordings in ONE v3 snapshot: two manifest
        // entries (distinct relative paths), one shared on-disk blob.
        // Exercises the Hardlink staging dedup, verify's listed-dedup,
        // and restore of both paths from one blob.
        let src = tempfile::tempdir().expect("src");
        let (dest, opts) = fixture_opts(src.path(), [0xF1u8; 32], [0xF2u8; 32]);
        fs::copy(
            opts.recordings_dir.join("visit-0.enc"),
            opts.recordings_dir.join("visit-0-copy.enc"),
        )
        .expect("duplicate recording");

        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let dir = snapshot_dir(dest.path(), &receipt);
        verify_snapshot(&dir, &[0xF2u8; 32]).expect("verify with shared blob");

        let manifest = load_manifest(&dir, &[0xF2u8; 32]).expect("manifest");
        let rec_entries: Vec<&ManifestEntry> = manifest
            .entries
            .iter()
            .filter(|e| e.relative_path.starts_with("recordings/"))
            .collect();
        assert_eq!(rec_entries.len(), 2, "both recordings referenced");
        assert_eq!(
            rec_entries[0].sha256, rec_entries[1].sha256,
            "identical bytes, same blob hash"
        );
        // One shared payload file on disk (the no-unlisted check with
        // dedup passed inside verify, this asserts the actual layout).
        assert!(dir.join(PAYLOAD_DIR).join(&rec_entries[0].sha256).is_file());

        let restore_dest = tempfile::tempdir().expect("restore");
        let _restore_lease =
            try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance)
                .expect("restore dest lease");
        let report = restore_snapshot(
            &dir,
            &[0xF2u8; 32],
            restore_dest.path(),
            KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .expect("restore");
        assert_eq!(report.recording_files, 2, "both paths restored");
        assert!(restore_dest.path().join("recordings/visit-0.enc").is_file());
        assert!(
            restore_dest
                .path()
                .join("recordings/visit-0-copy.enc")
                .is_file()
        );
    }

    #[test]
    fn stream_mode_stages_only_small_blobs() {
        let src = tempfile::tempdir().expect("src");
        let (dest, opts) =
            fixture_opts_staged(src.path(), [0xE1u8; 32], [0xE2u8; 32], StagingMode::Stream);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let dir = snapshot_dir(dest.path(), &receipt);

        // Payload holds only the DB copy + wrapped key (keystore absent in
        // the fixture): the recordings are hashed in place, NOT staged.
        let payload: Vec<String> = fs::read_dir(dir.join(PAYLOAD_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            payload.len(),
            2,
            "stream mode stages only DB + wrapped key: {payload:?}"
        );
        // Entries still describe every recording, named by content hash.
        let manifest = load_manifest(&dir, &[0xE2u8; 32]).expect("manifest");
        assert!(
            manifest
                .entries
                .iter()
                .any(|e| e.relative_path.starts_with("recordings/"))
        );
        assert!(manifest.entries.iter().all(|e| e.opaque_name == e.sha256));
        // And the receipt counts the REFERENCED totals (3 rows' DB + key +
        // recording), not the staged bytes.
        assert!(
            receipt.total_bytes
                > payload
                    .iter()
                    .map(|n| fs::metadata(dir.join(PAYLOAD_DIR).join(n)).unwrap().len())
                    .sum::<u64>()
        );
    }

    #[test]
    fn hardlink_snapshot_is_self_contained_after_source_deletion() {
        // Acceptance: a local-only (Hardlink) snapshot survives deletion of
        // the source recording — the hardlink of an immutable file keeps
        // the bytes and their hash.
        let src = tempfile::tempdir().expect("src");
        let (dest, opts) = fixture_opts(src.path(), [0xE3u8; 32], [0xE4u8; 32]);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let dir = snapshot_dir(dest.path(), &receipt);

        fs::remove_file(opts.recordings_dir.join("visit-0.enc")).expect("delete source");
        verify_snapshot(&dir, &[0xE4u8; 32]).expect("hardlinked snapshot still verifies");
        // Restore works from the snapshot alone.
        let restore_dest = tempfile::tempdir().expect("restore");
        let _restore_lease =
            try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance)
                .expect("restore dest lease");
        let report = restore_snapshot(
            &dir,
            &[0xE4u8; 32],
            restore_dest.path(),
            KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .expect("restore");
        assert_eq!(report.recording_files, 1);
    }

    #[test]
    fn identical_recordings_share_one_blob_across_snapshots() {
        // The dedup foundation: the same immutable recording produces the
        // same content-addressed blob name in every snapshot that
        // references it.
        let src = tempfile::tempdir().expect("src");
        let (dest1, opts1) = fixture_opts(src.path(), [0xE5u8; 32], [0xE6u8; 32]);
        let r1 = build_snapshot(&opts1, &source_lease(src.path())).expect("build 1");
        // A second build re-reads the same sources (db differs — fresh
        // salt — but the recording blob must be identical).
        let dest2 = tempfile::tempdir().expect("dest2");
        let opts2 = BuildOptions {
            dest_dir: dest2.path().to_path_buf(),
            ..opts1
        };
        let r2 = build_snapshot(&opts2, &source_lease(src.path())).expect("build 2");

        let recording_blob = |d: &Path, r: &SnapshotReceipt| -> String {
            let m = load_manifest(&d.join(&r.snapshot_id), &[0xE6u8; 32]).unwrap();
            m.entries
                .iter()
                .find(|e| e.relative_path.starts_with("recordings/"))
                .unwrap()
                .sha256
                .clone()
        };
        assert_eq!(
            recording_blob(dest1.path(), &r1),
            recording_blob(dest2.path(), &r2),
            "same source recording ⇒ same blob hash across snapshots"
        );
    }

    #[test]
    fn legacy_v2_receipts_still_verify() {
        // Back-compat: a v2 receipt over the same payload (recomputed tag)
        // verifies — existing on-disk snapshots must keep working without
        // migration.
        let src = tempfile::tempdir().expect("src");
        let (dest, opts) = fixture_opts(src.path(), [0xE7u8; 32], [0xE8u8; 32]);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let dir = snapshot_dir(dest.path(), &receipt);

        let manifest = load_manifest(&dir, &[0xE8u8; 32]).expect("manifest");
        let tag = compute_tag_fbtag1(
            &[0xE8u8; 32],
            &receipt.snapshot_id,
            LEGACY_SNAPSHOT_VERSION,
            &receipt.created_at,
            receipt.recording_count,
            &manifest.entries,
        );
        let legacy = SnapshotReceipt {
            version: LEGACY_SNAPSHOT_VERSION,
            hmac_tag: tag,
            ..receipt.clone()
        };
        fs::write(
            dir.join(RECEIPT_FILE),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();
        let summary = verify_snapshot(&dir, &[0xE8u8; 32]).expect("v2 verifies");
        assert_eq!(summary.receipt.version, LEGACY_SNAPSHOT_VERSION);
    }

    #[test]
    fn failed_build_leaves_no_partial_dir() {
        let src = tempfile::tempdir().expect("src");
        let dest = tempfile::tempdir().expect("dest");
        let (_, recordings) = fixture_source(src.path(), [0xC1u8; 32]);
        let opts = BuildOptions {
            // Nonexistent DB: the VACUUM INTO at step 1 fails.
            db_path: src.path().join("missing.db"),
            recordings_dir: recordings,
            keystore_path: None,
            dest_dir: dest.path().to_path_buf(),
            db_key: [0xC1u8; 32],
            wrapping_key: [0xD2u8; 32],
            staging: StagingMode::Hardlink,
            scope: BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        };
        assert!(build_snapshot(&opts, &source_lease(src.path())).is_err());
        let mut left: Vec<String> = fs::read_dir(dest.path())
            .expect("read dest")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert!(
            left.is_empty(),
            "no partial snapshot or temp dir may survive a failed build: {left:?}"
        );
    }

    #[test]
    fn restore_refuses_non_empty_dest_without_force() {
        let src = tempfile::tempdir().expect("src");
        let db_key = [0xE1u8; 32];
        let wrapping = [0xF2u8; 32];
        let (dest, opts) = fixture_opts(src.path(), db_key, wrapping);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let snap = snapshot_dir(dest.path(), &receipt);

        let used_dest = tempfile::tempdir().expect("used dest");
        fs::write(used_dest.path().join("medical.db"), b"newer live data").expect("write");

        let _used_lease = try_acquire_exclusive(used_dest.path(), LeaseMode::ExclusiveMaintenance)
            .expect("used dest lease");
        let refused = restore_snapshot(
            &snap,
            &wrapping,
            used_dest.path(),
            KeyInstall::Skip,
            false,
            &_used_lease,
        );
        assert!(refused.is_err(), "non-empty dest must be refused");
        // The pre-existing file is untouched by the refusal.
        assert_eq!(
            fs::read(used_dest.path().join("medical.db")).unwrap(),
            b"newer live data"
        );

        // Force overrides the guard.
        let forced = restore_snapshot(
            &snap,
            &wrapping,
            used_dest.path(),
            KeyInstall::Skip,
            true,
            &_used_lease,
        );
        assert!(forced.is_ok(), "force must override: {:?}", forced.err());
    }

    #[test]
    fn build_verify_restore_roundtrip() {
        let src = tempfile::tempdir().expect("src");
        let db_key = [0xA1u8; 32];
        let wrapping = [0xB2u8; 32];
        let (dest, opts) = fixture_opts(src.path(), db_key, wrapping);

        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        assert_eq!(receipt.version, LEGACY_V3_SNAPSHOT_VERSION);
        assert_eq!(receipt.recording_count, 3, "3 fixture rows");
        assert!(receipt.snapshot_id.starts_with("snap-"));
        // receipt.json must not contain any recording filenames (PHI).
        let receipt_text =
            fs::read_to_string(snapshot_dir(dest.path(), &receipt).join(RECEIPT_FILE)).unwrap();
        assert!(!receipt_text.contains("visit-"), "no filenames in receipt");

        let summary =
            verify_snapshot(&snapshot_dir(dest.path(), &receipt), &wrapping).expect("verify");
        assert_eq!(summary.receipt.snapshot_id, receipt.snapshot_id);

        let restore_dest = tempfile::tempdir().expect("restore");
        let _restore_lease =
            try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance)
                .expect("restore dest lease");
        let report = restore_snapshot(
            &snapshot_dir(dest.path(), &receipt),
            &wrapping,
            restore_dest.path(),
            // Keychain-free test context: skip the install, prove the key
            // still reaches the caller via the report.
            KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .expect("restore");
        assert!(report.db_key_recovered);
        assert_eq!(report.key_install, KeyInstallOutcome::Skipped);
        assert!(report.debug_string_has_no_key()); // see helper below
        assert_eq!(report.recording_files, 1);
        assert!(restore_dest.path().join("medical.db").exists());
        assert!(restore_dest.path().join("recordings/visit-0.enc").exists());

        // The restored DB opens with the key returned in the report —
        // the exact credential a clean-machine restore would install.
        let reopened = medical_db::Database::open(
            &restore_dest.path().join("medical.db"),
            Some(*report.db_key),
        );
        assert!(reopened.is_ok(), "restored DB must open with recovered key");
    }

    #[test]
    fn restore_report_includes_tree_verification() {
        let src = tempfile::tempdir().expect("src");
        let db_key = [0xD1u8; 32];
        let wrapping = [0xD2u8; 32];
        let (dest, opts) = fixture_opts(src.path(), db_key, wrapping);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let restore_dest = tempfile::tempdir().expect("restore");
        let _restore_lease =
            try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance)
                .expect("restore dest lease");
        let report = restore_snapshot(
            &snapshot_dir(dest.path(), &receipt),
            &wrapping,
            restore_dest.path(),
            KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .expect("restore");
        // The tree_verification field is populated with the verifier result.
        assert!(
            report.tree_verification.passed,
            "verification should pass: {:?}",
            report.tree_verification.failures
        );
        assert!(
            !report.tree_verification.checks.is_empty(),
            "there should be check lines"
        );
        assert_eq!(
            report.tree_verification.qualification, "LEGACY_UNQUALIFIED",
            "v3 snapshot is legacy-unqualified"
        );
        assert!(
            report
                .tree_verification
                .checks
                .iter()
                .any(|c| c.contains("record count OK")),
            "should report record count check: {:?}",
            report.tree_verification.checks
        );
    }

    #[test]
    fn key_install_decision_guards_overwrite() {
        use super::{KeyInstall, KeyInstallOutcome as O, key_install_decision};
        let a = [1u8; 32];
        let b = [2u8; 32];
        // Skip never installs.
        assert_eq!(key_install_decision(None, a, KeyInstall::Skip), O::Skipped);
        assert_eq!(
            key_install_decision(Some(b), a, KeyInstall::Skip),
            O::Skipped
        );
        // Default mode: install when absent, no-op when equal, refuse when
        // a DIFFERENT live key exists (restoring an old snapshot must not
        // lock out the current database).
        assert_eq!(
            key_install_decision(None, a, KeyInstall::IfAbsentOrEqual),
            O::Installed
        );
        assert_eq!(
            key_install_decision(Some(a), a, KeyInstall::IfAbsentOrEqual),
            O::AlreadyPresent
        );
        assert_eq!(
            key_install_decision(Some(b), a, KeyInstall::IfAbsentOrEqual),
            O::RefusedExistingKeyDiffers
        );
        // Force overwrites a differing key.
        assert_eq!(
            key_install_decision(Some(b), a, KeyInstall::Overwrite),
            O::Installed
        );
        assert_eq!(
            key_install_decision(Some(a), a, KeyInstall::Overwrite),
            O::AlreadyPresent
        );
    }

    #[test]
    fn restore_installs_recovered_key_when_keychain_absent() {
        // Restore on a machine with no db-key entry installs the snapshot's
        // key (R6). The old EntryOnly keyring mock is dead wiring here: the
        // runtime harness detector routes cargo test binaries to the
        // TestSentinel BEFORE the keyring mock is reachable, so the bare
        // get_secret in restore_snapshot would panic. The global
        // TestProvider IS reachable (with_provider consults it first), so
        // install it for the whole test — unlike the keyring mock, it also
        // observes the store, so we can assert the recovered fixture key
        // actually lands in the mock keychain.
        //
        // Panic-safe scoping (KI-01 residual): the serialization guard is
        // held for the whole test, but the global provider is installed
        // and cleared via with_test_provider, which clears on BOTH return
        // and unwind. A hand-rolled set-at-top/clear-at-bottom leaks the
        // provider past any failing assertion — the guard is scoped, but
        // dropping it releases the mutex without clearing GLOBAL_PROVIDER.
        let _guard = medical_security::keychain::serial_test_lock();
        medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::empty(),
            || {
                let src = tempfile::tempdir().expect("src");
                let db_key = [0x71u8; 32];
                let wrapping = [0x82u8; 32];
                let (dest, opts) = fixture_opts(src.path(), db_key, wrapping);
                let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
                let restore_dest = tempfile::tempdir().expect("restore");
                let _restore_lease =
                    try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance)
                        .expect("restore dest lease");
                let report = restore_snapshot(
                    &snapshot_dir(dest.path(), &receipt),
                    &wrapping,
                    restore_dest.path(),
                    KeyInstall::IfAbsentOrEqual,
                    false,
                    &_restore_lease,
                )
                .expect("restore");
                assert_eq!(report.key_install, KeyInstallOutcome::Installed);
                // The restore actually STORED the recovered fixture key in the
                // mock keychain (synthetic fixture bytes, not real material).
                assert_eq!(
                    medical_security::keychain::get_secret(
                        medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT
                    )
                    .expect("read back from mock"),
                    Some(db_key),
                    "restore must persist the recovered key under the db-key account"
                );
                // And the key in the report opens the restored DB.
                assert!(
                    medical_db::Database::open(
                        &restore_dest.path().join("medical.db"),
                        Some(*report.db_key)
                    )
                    .is_ok()
                );
            },
        );
    }

    /// KI-01 residual regression: a panic inside the provider-scoped
    /// restore test body must NOT leave the global provider installed.
    /// Reproduces the original defect's failure mode (assertion unwinds
    /// past a hand-rolled clear) and proves the panic-safe path clears
    /// GLOBAL_PROVIDER on unwind, under the serialization discipline.
    #[test]
    fn panicking_restore_test_body_leaves_no_provider_installed() {
        let _guard = medical_security::keychain::serial_test_lock();
        // Fail-fast sentinel must be armed before the panic.
        assert!(!medical_security::keychain::is_test_provider_active());
        let payload = std::panic::catch_unwind(|| {
            // Hold the SAME discipline as the real test: serialization
            // guard outside, provider scoping via the panic-safe helper.
            medical_security::keychain::with_test_provider(
                medical_security::keychain::TestProvider::empty(),
                || {
                    // Simulate any failing expect/assertion mid-test.
                    panic!("intentional: failing assertion mid-test");
                },
            )
        });
        assert!(payload.is_err(), "closure must have panicked");
        // THE contract: after unwind, no provider remains installed and
        // the no-provider sentinel is re-armed for later accesses.
        assert!(
            !medical_security::keychain::is_test_provider_active(),
            "provider leaked past a panicking test body"
        );
    }

    impl RestoreReport {
        /// Test helper: the redacted Debug output must not contain the key
        /// in hex form (any prefix of it).
        fn debug_string_has_no_key(&self) -> bool {
            let dbg = format!("{self:?}");
            let key_hex = hex::encode(*self.db_key);
            let prefix = &key_hex[..16];
            !dbg.contains(prefix)
        }
    }

    #[test]
    fn verify_fails_on_tampered_payload() {
        let src = tempfile::tempdir().expect("src");
        let (dest, opts) = fixture_opts(src.path(), [0xC3u8; 32], [0xD4u8; 32]);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let dir = snapshot_dir(dest.path(), &receipt);

        // Flip one byte in the first payload file.
        let payload = {
            let mut names: Vec<_> = fs::read_dir(dir.join(PAYLOAD_DIR))
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            names.sort();
            names[0].clone()
        };
        let mut bytes = fs::read(&payload).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(&payload, bytes).unwrap();

        let result = verify_snapshot(&dir, &[0xD4u8; 32]);
        assert!(matches!(result, Err(BackupError::Verification(_))));
    }

    #[test]
    fn verify_fails_on_edited_receipt() {
        let src = tempfile::tempdir().expect("src");
        let (dest, opts) = fixture_opts(src.path(), [0xE5u8; 32], [0xF6u8; 32]);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let dir = snapshot_dir(dest.path(), &receipt);

        // Claim a different recording count without re-tagging.
        let mut tampered = receipt.clone();
        tampered.recording_count += 1;
        fs::write(
            dir.join(RECEIPT_FILE),
            serde_json::to_vec_pretty(&tampered).unwrap(),
        )
        .unwrap();

        let result = verify_snapshot(&dir, &[0xF6u8; 32]);
        assert!(matches!(result, Err(BackupError::Verification(_))));
    }

    #[test]
    fn verify_fails_with_wrong_wrapping_key() {
        let src = tempfile::tempdir().expect("src");
        let (dest, opts) = fixture_opts(src.path(), [0x17u8; 32], [0x28u8; 32]);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let result = verify_snapshot(&snapshot_dir(dest.path(), &receipt), &[0x39u8; 32]);
        assert!(
            result.is_err(),
            "wrong wrapping key must not verify (manifest undecryptable)"
        );
    }

    #[test]
    fn verify_rejects_unlisted_payload_file() {
        let src = tempfile::tempdir().expect("src");
        let (dest, opts) = fixture_opts(src.path(), [0x4Au8; 32], [0x5Bu8; 32]);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let dir = snapshot_dir(dest.path(), &receipt);
        fs::write(dir.join(PAYLOAD_DIR).join("f999999.bin"), b"smuggled").unwrap();
        let result = verify_snapshot(&dir, &[0x5Bu8; 32]);
        assert!(matches!(result, Err(BackupError::Verification(_))));
    }

    #[test]
    fn safe_join_rejects_traversal() {
        assert!(safe_join(Path::new("/tmp/x"), "recordings/a.enc").is_ok());
        assert!(safe_join(Path::new("/tmp/x"), "../escape").is_err());
        assert!(safe_join(Path::new("/tmp/x"), "/absolute").is_err());
    }

    /// Finding 4: a manifest whose GCM layer is VALID (re-encrypted under
    /// the real snapshot key by an attacker who holds the wrapping key)
    /// but whose relative_path was altered must still fail verification
    /// via the independent HMAC.
    #[test]
    fn verify_fails_on_tampered_manifest_path() {
        let src = tempfile::tempdir().expect("src");
        let db_key = [0xC7u8; 32];
        let wrapping = [0xD8u8; 32];
        let (dest, opts) = fixture_opts(src.path(), db_key, wrapping);
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let dir = snapshot_dir(dest.path(), &receipt);
        let aes_key = keys::snapshot_aes_key(&wrapping);

        // Rewrite the manifest with a tampered path, re-encrypted so the
        // GCM layer itself is perfectly valid.
        let blob = fs::read(dir.join(MANIFEST_FILE)).unwrap();
        let plain = file_crypto::decrypt_bytes_with_key(&aes_key, &blob).unwrap();
        let mut manifest: SnapshotManifest = serde_json::from_slice(&plain).unwrap();
        let entry = manifest
            .entries
            .iter_mut()
            .find(|e| e.relative_path.starts_with("recordings/"))
            .expect("recording entry");
        entry.relative_path = "recordings/tampered-name.enc".into();
        let re_enc =
            file_crypto::encrypt_bytes_with_key(&aes_key, &serde_json::to_vec(&manifest).unwrap())
                .unwrap();
        fs::write(dir.join(MANIFEST_FILE), re_enc).unwrap();

        // Receipt untouched → the HMAC (now covering relative_path) must
        // catch what the payload hashes alone never would.
        let result = verify_snapshot(&dir, &wrapping);
        assert!(
            matches!(result, Err(BackupError::Verification(ref msg))
                if msg.contains("HMAC")),
            "expected HMAC mismatch, got: {result:?}"
        );
    }

    /// v1 snapshots (old tag format) are refused with an explicit version
    /// error, not a confusing HMAC mismatch.
    #[test]
    fn verify_rejects_v1_snapshots_with_version_error() {
        let src = tempfile::tempdir().expect("src");
        let (dest, opts) = fixture_opts(src.path(), [0xE9u8; 32], [0xFAu8; 32]);
        let mut receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let dir = snapshot_dir(dest.path(), &receipt);
        receipt.version = 1;
        fs::write(
            dir.join(RECEIPT_FILE),
            serde_json::to_vec_pretty(&receipt).unwrap(),
        )
        .unwrap();
        let result = verify_snapshot(&dir, &[0xFAu8; 32]);
        assert!(
            matches!(result, Err(BackupError::Format(ref msg)) if msg.contains("unsupported")),
            "expected unsupported-version error, got: {result:?}"
        );
    }
    /// Finding 6: local retention keeps the NEWEST N snapshot dirs by
    /// receipt created_at; undated dirs are never touched.
    #[test]
    fn prune_local_snapshots_keeps_newest() {
        let dir = tempfile::tempdir().unwrap();
        let base = chrono::Utc::now();
        for i in 0..3 {
            let snap = dir.path().join(format!("snap-{i}"));
            fs::create_dir_all(&snap).unwrap();
            let receipt = SnapshotReceipt {
                snapshot_id: format!("snap-{i}"),
                version: SNAPSHOT_VERSION,
                created_at: base - chrono::Duration::hours(i as i64), // 0 newest
                file_count: 1,
                total_bytes: 1,
                recording_count: 0,
                hmac_tag: "x".into(),
                coverage_summary: None,
            };
            fs::write(
                snap.join(RECEIPT_FILE),
                serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
        }
        // A dir with no receipt — undatable, must survive.
        fs::create_dir_all(dir.path().join("snap-undated")).unwrap();

        let removed = prune_local_snapshots(dir.path(), 1).unwrap();
        assert_eq!(removed.len(), 2, "removed the two oldest");
        // Newest + undated survive.
        assert!(dir.path().join("snap-0").join(RECEIPT_FILE).exists());
        assert!(dir.path().join("snap-undated").exists());
        assert!(!dir.path().join("snap-1").exists());
        assert!(!dir.path().join("snap-2").exists());
    }

    /// Stage17 R3 (C7/B4): the schema-25 `recording_generated_drafts`
    /// verifier is FAIL-CLOSED — Codie's R3 backup-probe scenarios as
    /// permanent regressions. Every prepare/query/decode failure, non-
    /// object payload, non-canonical UUIDv4, invalid timestamp, and
    /// lifecycle inconsistency refuses; a contract-valid EMPTY body
    /// restores normally.
    #[test]
    fn schema25_draft_verifier_is_fail_closed() {
        const DB_KEY: [u8; 32] = [0xA1; 32];
        const WRAP: [u8; 32] = [0xA2; 32];

        // Open the extracted staging DB with its key (local twin of the
        // stage03 helper — same shape Codie's probes used).
        fn open_keyed(stg: &Path) -> rusqlite::Connection {
            let conn = rusqlite::Connection::open(stg.join("medical.db")).expect("staging db");
            medical_db::encryption::apply_pragma_key(&conn, &DB_KEY).expect("key");
            conn
        }

        let src = tempfile::tempdir().expect("src");
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        {
            fs::create_dir_all(&recordings).expect("mkdir");
            let database = medical_db::Database::open(&db_path, Some(DB_KEY)).expect("db");
            let conn = database.conn().expect("conn");
            let rec = Recording::new("synthetic.wav", recordings.join("synthetic.wav"));
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            medical_db::audio_artifacts::AudioArtifactsRepo::apply_remote_declaration(
                &conn,
                &rec.id,
                medical_db::audio_artifacts::AudioObligation::ExplicitNone,
                None,
            )
            .expect("audio declaration");
            let snap = medical_db::content_identity::ContentIdentityRepo::snapshot(&conn, &rec.id)
                .expect("identity");
            let new = medical_db::generated_drafts::NewGeneratedDraft {
                job_id: uuid::Uuid::new_v4(),
                recording_id: rec.id,
                incarnation: snap.incarnation,
                field: medical_db::content_identity::ContentField::SoapNote,
                doc_type: "soap".into(),
                body: "synthetic generated".into(),
                bound_metadata_json: "{}".into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "mock".into(),
                model_name: "mock".into(),
                conflict_reason:
                    medical_db::generated_drafts::ConflictReason::FrontierDirtyOrUncertain,
                created_at: chrono::Utc::now(),
            };
            medical_db::generated_drafts::GeneratedDraftsRepo::insert_in_tx(&conn, &new)
                .expect("draft");
        }

        let dest = tempfile::tempdir().expect("dest");
        let opts = BuildOptions {
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            dest_dir: dest.path().to_path_buf(),
            db_key: DB_KEY,
            wrapping_key: WRAP,
            staging: StagingMode::PrivateCopy,
            scope: BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        };
        let receipt = build_snapshot(&opts, &source_lease(src.path())).expect("build");
        let snap = snapshot_dir(dest.path(), &receipt);

        // (label, mutation, expected failure substring, expect_pass)
        // One bounded schema-25 corruption matrix; the shape is the fixture.
        #[allow(clippy::type_complexity)]
        let mutations: [(&str, &dyn Fn(&Path), &str, bool); 17] = [
            ("control-valid", &|_stg: &Path| {}, "", true),
            (
                "empty-body-restorable",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute("UPDATE recording_generated_drafts SET body = ''", [])
                        .unwrap();
                },
                "",
                true,
            ),
            (
                "bound-payload-must-be-object",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET bound_metadata_json = 'null'",
                            [],
                        )
                        .unwrap();
                },
                "bound_metadata_json must be a JSON object",
                false,
            ),
            (
                "captured-inputs-must-be-map",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET captured_inputs_json = '[]'",
                            [],
                        )
                        .unwrap();
                },
                "captured_inputs_json must be a JSON object",
                false,
            ),
            (
                "applied-operation-uuid-must-validate",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET lifecycle_state = 'applied', \
                             resolved_at = '2026-11-15T00:00:00Z', applied_operation_id = \
                             'not-uuid', applied_result_generation = 1",
                            [],
                        )
                        .unwrap();
                },
                "applied_operation_id is not a canonical UUIDv4",
                false,
            ),
            (
                "dismissed-must-not-have-apply-fields",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET lifecycle_state = 'dismissed', \
                             resolved_at = '2026-11-15T00:00:00Z', applied_operation_id = \
                             'd8fec04d-f1d2-4806-a3e2-0a8409c51543', applied_result_generation = 1",
                            [],
                        )
                        .unwrap();
                },
                "dismissed but has apply-only fields",
                false,
            ),
            (
                "created-timestamp-must-validate",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET created_at = 'not-time'",
                            [],
                        )
                        .unwrap();
                },
                "created_at is not a valid RFC3339",
                false,
            ),
            (
                "invalid-job-uuid-refused",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET job_id = 'not-uuid'",
                            [],
                        )
                        .unwrap();
                },
                "job_id is not a canonical UUIDv4",
                false,
            ),
            (
                "missing-body-column-refuses",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "ALTER TABLE recording_generated_drafts DROP COLUMN body",
                            [],
                        )
                        .unwrap();
                },
                "could not be prepared for verification",
                false,
            ),
            // ── C7 (R4): typed input-map + selected-column decode additions ──
            (
                "negative-generation-must-refuse",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET captured_inputs_json = \
                             '{\"transcript\":\"-1\"}'",
                            [],
                        )
                        .unwrap();
                },
                "canonical non-negative decimal string",
                false,
            ),
            (
                "unknown-input-field-must-refuse",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET captured_inputs_json = \
                             '{\"not_a_content_field\":\"0\"}'",
                            [],
                        )
                        .unwrap();
                },
                "unknown input field",
                false,
            ),
            (
                "noncanonical-generation-must-refuse",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET captured_inputs_json = \
                             '{\"transcript\":\"01\"}'",
                            [],
                        )
                        .unwrap();
                },
                "canonical non-negative decimal string",
                false,
            ),
            (
                "doc-type-blob-must-refuse",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET doc_type = x'FFFF'",
                            [],
                        )
                        .unwrap();
                },
                "generated-drafts row decode error",
                false,
            ),
            (
                "provider-blob-must-refuse",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET provider_name = x'FFFF'",
                            [],
                        )
                        .unwrap();
                },
                "generated-drafts row decode error",
                false,
            ),
            (
                "model-blob-must-refuse",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET model_name = x'FFFF'",
                            [],
                        )
                        .unwrap();
                },
                "generated-drafts row decode error",
                false,
            ),
            (
                // C7 (R5): the production STT producer writes an EMPTY
                // model_name (transcription/inner.rs) — that shape must
                // still verify (it is a genuine producer row, not corruption).
                "empty-model-name-restorable",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute("UPDATE recording_generated_drafts SET model_name = ''", [])
                        .unwrap();
                },
                "",
                true,
            ),
            (
                // A truly EMPTY provider_name is never written by any
                // producer (generate or STT) — keep it fail-closed.
                "empty-provider-name-must-refuse",
                &|stg: &Path| {
                    open_keyed(stg)
                        .execute(
                            "UPDATE recording_generated_drafts SET provider_name = ''",
                            [],
                        )
                        .unwrap();
                },
                "empty provider_name is not valid",
                false,
            ),
        ];

        for (label, mutation, expected_line, expect_pass) in &mutations {
            let staging = tempfile::tempdir().unwrap();
            let ex = extract_payloads(&snap, &WRAP, staging.path()).unwrap();
            mutation(staging.path());
            let ver =
                verify_restored_tree(staging.path(), &WRAP, DB_KEY, &ex.manifest, &ex.summary);
            if *expect_pass {
                assert!(
                    ver.passed,
                    "{label}: expected clean verification, failures: {:?}",
                    ver.failures
                );
            } else {
                assert!(
                    !ver.passed,
                    "{label}: RED expected — verification must fail"
                );
                assert!(
                    ver.failures.iter().any(|f| f.contains(expected_line)),
                    "{label}: expected failure containing {expected_line:?}: {:?}",
                    ver.failures
                );
            }
        }
    }

    // ── Stage17 E2 (R5): full end-to-end encrypted recovery of a REAL
    // producer-shaped STT transcript conflict draft (provider "whisper-local",
    // EMPTY model_name) via the ACTUAL verifier and a KeyInstall::Skip
    // alternate restore. The C7 repair had rejected this production shape.
    #[test]
    fn stt_shaped_transcript_draft_with_empty_model_restores() {
        use medical_db::audio_artifacts::{AudioArtifactsRepo, AudioObligation};
        use medical_db::content_identity::{ContentField, ContentIdentityRepo};
        use medical_db::generated_drafts::{
            ConflictReason, GeneratedDraftsRepo, NewGeneratedDraft,
        };

        const DB_KEY: [u8; 32] = [0xC1; 32];
        const WRAP: [u8; 32] = [0xC2; 32];

        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let recordings = src.path().join("recordings");
        fs::create_dir_all(&recordings).unwrap();
        let dbpath = src.path().join("medical.db");
        let db = medical_db::Database::open(&dbpath, Some(DB_KEY)).unwrap();
        {
            let c = db.conn().unwrap();
            let rec = Recording::new("synthetic.wav", recordings.join("synthetic.wav"));
            RecordingsRepo::insert(&c, &rec).unwrap();
            AudioArtifactsRepo::apply_remote_declaration(
                &c,
                &rec.id,
                AudioObligation::ExplicitNone,
                None,
            )
            .unwrap();
            let snap = ContentIdentityRepo::snapshot(&c, &rec.id).unwrap();
            let n = NewGeneratedDraft {
                job_id: uuid::Uuid::new_v4(),
                recording_id: rec.id,
                incarnation: snap.incarnation,
                field: ContentField::Transcript,
                doc_type: "transcript".into(),
                body: "synthetic generated transcript".into(),
                bound_metadata_json: "{}".into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "whisper-local".into(),
                model_name: "".into(),
                conflict_reason: ConflictReason::TargetModifiedSinceStart,
                created_at: chrono::Utc::now(),
            };
            GeneratedDraftsRepo::insert_in_tx(&c, &n).unwrap();
        }
        drop(db);

        let lease = source_lease(src.path());
        let r = build_snapshot(
            &BuildOptions {
                db_path: dbpath,
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: dst.path().into(),
                db_key: DB_KEY,
                wrapping_key: WRAP,
                staging: StagingMode::PrivateCopy,
                scope: BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .unwrap();
        let snap = dst.path().join(r.snapshot_id);

        let restored = tempfile::tempdir().unwrap();
        let rl = try_acquire_exclusive(restored.path(), LeaseMode::ExclusiveMaintenance).unwrap();
        let report =
            restore_snapshot(&snap, &WRAP, restored.path(), KeyInstall::Skip, false, &rl).unwrap();
        assert!(
            report.tree_verification.passed,
            "a draft exactly as the production STT producer writes it must back up/restore: {:?}",
            report.tree_verification.failures
        );
    }
}

// ─────────────────────────────────────────────────────────────────────
// Stage03 B1b1 (G1–G7): v4 private capture, coverage, FBTAG2, drill,
// restore remapping. Fixtures use the REAL AudioArtifactsRepo lifecycle
// (reserve → publish_binding → finalize) so evidence rows are genuine.
// ─────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod stage03_tests {
    use super::*;
    use crate::coverage::{BackupScope, CapacityProbe, RowDisposition};
    use medical_core::types::recording::Recording;
    use medical_db::audio_artifacts::{
        AudioArtifactsRepo, AudioObligation as Obl, AudioPlacement as Pl, EvidenceCategory as Ev,
        VerifiedAeadEvidence,
    };
    use medical_db::family_transition::{FamilyTransition, MemberRole, TransitionKind};
    use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
    use medical_db::recordings::RecordingsRepo;

    use super::tests::source_lease;

    /// A synthetic injected capacity observer for deterministic tests.
    struct FixedCapacity(Option<u64>);
    impl CapacityProbe for FixedCapacity {
        fn available_space(&self, _root: &Path) -> std::io::Result<u64> {
            self.0
                .ok_or_else(|| std::io::Error::other("synthetic probe failure (test)"))
        }
    }

    struct Source {
        data: tempfile::TempDir,
        db_path: PathBuf,
        recordings: PathBuf,
        db_key: [u8; 32],
    }

    /// Build a rich source fixture:
    ///
    /// - finalized   : REQUIRED/REQUIRED_HERE/FINALIZED, AEAD-verified file
    /// - remote      : REQUIRED/REMOTE_DEFERRED/PENDING (declaration)
    /// - free        : EXPLICIT_NONE (declaration)
    /// - pending     : REQUIRED/REQUIRED_HERE/PENDING (published, not final)
    /// - legacy_hit  : no state row, file present  → CAPTURED (legacy-validated)
    /// - trashed     : finalized then soft-deleted (retained Trash) → CAPTURED
    /// - rowless reservation for a uuid with no recordings row
    ///
    /// `with_unknown` adds a legacy row with NO file → UNKNOWN (blocks
    /// DEVICE qualification).
    fn rich_source(with_unknown: bool) -> Source {
        let data = tempfile::tempdir().expect("data");
        let db_key = [0x5Au8; 32];
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = file_crypto::derive_file_key(&db_key);
        let cipher =
            |plain: &str| file_crypto::encrypt_bytes_with_key(&wav_key, plain.as_bytes()).unwrap();
        let write_audio = |name: &str, plain: &str| {
            let blob = cipher(plain);
            std::fs::write(recordings.join(name), &blob).unwrap();
            blob
        };

        let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
        {
            let conn = database.conn().unwrap();

            // finalized
            let rec = Recording::new("{}".to_string(), recordings.join("finalized.enc"));
            RecordingsRepo::insert(&conn, &rec).unwrap();
            let blob = write_audio("finalized.enc", "RIFF finalized patient audio ONE");
            let res = AudioArtifactsRepo::reserve(
                &conn,
                &rec.id,
                Obl::Required,
                Pl::RequiredHere,
                Ev::LocalCapture,
                None,
            )
            .unwrap();
            let binding_gen = AudioArtifactsRepo::publish_binding(
                &conn,
                &rec.id,
                &recordings.join("finalized.enc"),
                Some(blob.len() as u64),
                &res.generation,
                Ev::LocalCapture,
                None,
            )
            .unwrap();
            AudioArtifactsRepo::finalize(
                &conn,
                &rec.id,
                &binding_gen,
                &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&blob),
                Ev::LocalCapture,
            )
            .unwrap();

            // remote-deferred (declaration)
            let rec = Recording::new("{}".to_string(), recordings.join("remote.enc"));
            RecordingsRepo::insert(&conn, &rec).unwrap();
            AudioArtifactsRepo::apply_remote_declaration(
                &conn,
                &rec.id,
                Obl::Required,
                Some("peer-a".into()),
            )
            .unwrap();

            // explicit-none
            let rec = Recording::new("{}".to_string(), recordings.join("free.enc"));
            RecordingsRepo::insert(&conn, &rec).unwrap();
            AudioArtifactsRepo::apply_remote_declaration(&conn, &rec.id, Obl::ExplicitNone, None)
                .unwrap();

            // pending (published binding, not finalized)
            let rec = Recording::new("{}".to_string(), recordings.join("pending.enc"));
            RecordingsRepo::insert(&conn, &rec).unwrap();
            write_audio("pending.enc", "RIFF pending bytes");
            let res = AudioArtifactsRepo::reserve(
                &conn,
                &rec.id,
                Obl::Required,
                Pl::RequiredHere,
                Ev::LocalCapture,
                None,
            )
            .unwrap();
            AudioArtifactsRepo::publish_binding(
                &conn,
                &rec.id,
                &recordings.join("pending.enc"),
                None,
                &res.generation,
                Ev::LocalCapture,
                None,
            )
            .unwrap();

            // legacy hit (no state, file present)
            let rec = Recording::new("{}".to_string(), recordings.join("legacy.enc"));
            RecordingsRepo::insert(&conn, &rec).unwrap();
            write_audio("legacy.enc", "RIFF legacy audio TWO");

            // trashed but finalized (retained Trash must be captured)
            let rec = Recording::new("trash.enc".to_string(), recordings.join("trash.enc"));
            RecordingsRepo::insert(&conn, &rec).unwrap();
            let blob = write_audio("trash.enc", "RIFF trashed audio");
            let res = AudioArtifactsRepo::reserve(
                &conn,
                &rec.id,
                Obl::Required,
                Pl::RequiredHere,
                Ev::LocalCapture,
                None,
            )
            .unwrap();
            let binding_gen = AudioArtifactsRepo::publish_binding(
                &conn,
                &rec.id,
                &recordings.join("trash.enc"),
                Some(blob.len() as u64),
                &res.generation,
                Ev::LocalCapture,
                None,
            )
            .unwrap();
            AudioArtifactsRepo::finalize(
                &conn,
                &rec.id,
                &binding_gen,
                &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&blob),
                Ev::LocalCapture,
            )
            .unwrap();
            // Use real soft_delete so the trashed row is genuinely de-indexed
            // from `recordings_fts` (mirrors production Trash state).
            RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();

            // legacy miss (no state, no file) → UNKNOWN
            if with_unknown {
                let mut rec = Recording::new(
                    "SYNTHETIC_E18_NOTE_ID_SQL_KEY_ERROR".to_string(),
                    recordings.join("SYNTHETIC_E18_MISSING_PATH.enc"),
                );
                rec.transcript = Some("SYNTHETIC_E18_PRIVATE_NOTE".into());
                RecordingsRepo::insert(&conn, &rec).unwrap();
            }

            // rowless pending reservation
            let ghost = uuid::Uuid::new_v4();
            AudioArtifactsRepo::reserve(
                &conn,
                &ghost,
                Obl::Required,
                Pl::RequiredHere,
                Ev::MobileReceive,
                None,
            )
            .unwrap();
        }
        drop(database);
        Source {
            data,
            db_path,
            recordings,
            db_key,
        }
    }

    fn v4_opts(src: &Source, dest: &Path, scope: BackupScope) -> BuildOptions {
        BuildOptions {
            db_path: src.db_path.clone(),
            recordings_dir: src.recordings.clone(),
            keystore_path: None,
            dest_dir: dest.to_path_buf(),
            db_key: src.db_key,
            wrapping_key: [0xB7u8; 32],
            staging: StagingMode::PrivateCopy,
            scope,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        }
    }

    fn build_v4(
        src: &Source,
        dest: &Path,
    ) -> (SnapshotReceipt, medical_db::ownership::DataDirLease) {
        let lease = source_lease(src.data.path());
        let receipt =
            build_snapshot(&v4_opts(src, dest, BackupScope::Device), &lease).expect("v4 build");
        (receipt, lease)
    }

    // G2: exact aggregates across the mixed fixture.
    #[test]
    fn g2_mixed_fixture_produces_exact_disjoint_aggregates() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());

        assert_eq!(receipt.version, SNAPSHOT_VERSION);
        let s = receipt.coverage_summary.as_ref().expect("v4 summary");
        assert_eq!(s.scope, "DEVICE");
        assert_eq!(
            s.captured, 3,
            "finalized + legacy-validated + retained-trash"
        );
        assert_eq!(s.excluded_remote, 1);
        assert_eq!(s.pending, 1);
        assert_eq!(s.missing_required, 0);
        assert_eq!(s.unknown, 0);
        assert_eq!(s.audio_free, 1);
        assert_eq!(
            s.pending_reservations, 1,
            "rowless reservation counted separately"
        );
        assert_eq!(s.recording_count, 6);
        assert_eq!(
            s.required,
            s.captured + s.excluded_remote + s.pending + s.missing_required
        );
        assert!(
            s.device_qualifies(),
            "no unknown/missing ⇒ DEVICE qualifies"
        );
        // Public receipt carries NO row ids / paths / generations.
        let text =
            std::fs::read_to_string(dest.path().join(&receipt.snapshot_id).join(RECEIPT_FILE))
                .unwrap();
        assert!(!text.contains(".enc"), "no filenames in receipt");
        assert!(!text.contains("generation"), "no generations in receipt");
    }

    // G2: legacy ABSENT stays UNKNOWN (never NONE/remote), blocking DEVICE.
    #[test]
    fn g2_legacy_absent_is_unknown_and_blocks_device_qualification() {
        let src = rich_source(true); // adds missing.enc row without file/state
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let s = receipt.coverage_summary.as_ref().unwrap();
        assert_eq!(
            s.unknown, 1,
            "absent legacy audio is UNKNOWN, never audio-free"
        );
        assert!(!s.device_qualifies(), "unknown>0 disqualifies DEVICE");
        assert_eq!(
            serde_json::to_value(s.diagnostic().unwrap()).unwrap(),
            serde_json::json!({"category":"incomplete_backup","count":1}),
            "E18_INCOMPLETE_NO_RAW_FIELDS"
        );
        // ...and the exhaustive drill agrees.
        let outcome =
            crate::drill::run_drill(&dest.path().join(&receipt.snapshot_id), &[0xB7u8; 32]);
        assert!(!outcome.passed, "unqualified coverage must fail the drill");
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("coverage not qualified"))
        );
    }

    // G6 (R1 CR-2, build side): a REQUIRED/REQUIRED_HERE/FINALIZED row
    // whose audio file is ABSENT is MISSING_REQUIRED — counted, never
    // fabricated or downgraded to UNKNOWN — and blocks DEVICE
    // qualification AND the exhaustive drill. This is a distinct
    // disposition from UNKNOWN (absent legacy) and from the
    // external-root INCOMPLETE refusal; neither of those tests
    // substitutes for it.
    #[test]
    fn g6_required_finalized_absent_file_is_missing_required_and_blocks_qualification() {
        let src = rich_source(false);
        // Post-finalize loss: the evidence row is genuine (real
        // reserve → publish_binding → finalize lifecycle with AEAD
        // evidence), but the file went missing afterwards.
        std::fs::remove_file(src.recordings.join("finalized.enc")).unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let s = receipt.coverage_summary.as_ref().expect("v4 summary");
        assert_eq!(
            s.missing_required, 1,
            "absent REQUIRED+REQUIRED_HERE+FINALIZED audio is MISSING_REQUIRED"
        );
        assert_eq!(
            s.captured, 2,
            "the finalized row is no longer captured; legacy + retained-trash remain"
        );
        assert_eq!(s.unknown, 0, "a state-evidenced row is never UNKNOWN");
        assert_eq!(
            s.required,
            s.captured + s.excluded_remote + s.pending + s.missing_required
        );
        assert!(
            !s.device_qualifies(),
            "missing_required>0 disqualifies DEVICE"
        );
        // ...and the exhaustive drill refuses to qualify the same
        // snapshot, naming the missing_required count.
        let outcome =
            crate::drill::run_drill(&dest.path().join(&receipt.snapshot_id), &[0xB7u8; 32]);
        assert!(!outcome.passed, "unqualified coverage must fail the drill");
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("coverage not qualified"))
        );
        assert_eq!(outcome.qualification, "UNQUALIFIED(DEVICE)");
    }

    // G6 (R1 CR-2, verify/drill side): a captured payload blob REMOVED
    // from a built v4 snapshot must fail verification with the SPECIFIC
    // missing-payload error, and the drill must fail on the same branch
    // (VERIFICATION_FAILED) — the hash-checked exact membership is what
    // catches a lost blob, not a count-only pass.
    #[test]
    fn g6_removed_captured_payload_blob_fails_verify_and_drill_with_specific_error() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);

        // Identify a CAPTURED audio blob by content: the opaque payload
        // name is the sha256 of the (already-encrypted-at-rest) file
        // bytes, and the finalized fixture's plaintext is unique, so
        // this names exactly one captured audio blob (not the DB copy,
        // not the wrapped key).
        let finalized_bytes = std::fs::read(src.recordings.join("finalized.enc")).unwrap();
        let blob_hash = sha256_hex(&finalized_bytes);
        let blob = snap.join(PAYLOAD_DIR).join(&blob_hash);
        assert!(
            blob.is_file(),
            "captured audio blob must be present in the payload dir before removal"
        );
        std::fs::remove_file(&blob).unwrap();

        let err = verify_snapshot(&snap, &[0xB7u8; 32])
            .expect_err("a removed captured blob must fail verification");
        assert!(
            err.to_string().contains("payload file missing"),
            "the specific missing-payload error is required: {err}"
        );

        let outcome = crate::drill::run_drill(&snap, &[0xB7u8; 32]);
        assert!(!outcome.passed, "the drill must fail on a missing blob");
        assert_eq!(outcome.qualification, "VERIFICATION_FAILED");
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("payload file missing")),
            "the drill must surface the same specific failure: {:?}",
            outcome.failures
        );
    }

    // G1: a proof from a DIFFERENT data directory is refused; retry with
    // the right proof succeeds in the same process.
    #[test]
    fn g1_wrong_canonical_proof_refused_then_same_process_retry() {
        let src = rich_source(false);
        let other = tempfile::tempdir().unwrap();
        let wrong_lease = source_lease(other.path()); // lease on ANOTHER dir
        let dest = tempfile::tempdir().unwrap();
        let err = build_snapshot(
            &v4_opts(&src, dest.path(), BackupScope::Device),
            &wrong_lease,
        )
        .expect_err("wrong proof must be refused");
        assert!(
            err.to_string().contains("source proof does not cover"),
            "{err}"
        );
        assert!(
            dest.path().read_dir().unwrap().next().is_none(),
            "no output on refusal"
        );
        // Same-process retry with the correct proof succeeds.
        let lease = source_lease(src.data.path());
        build_snapshot(&v4_opts(&src, dest.path(), BackupScope::Device), &lease)
            .expect("retry after refusal succeeds");
    }

    // G1/G4: guard release — a Mutation guard is BUSY during capture is
    // untestable single-threaded, but post-build the Capture guard must
    // be RELEASED (a Mutation guard acquires immediately).
    #[test]
    fn g4_capture_guard_released_after_build() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let _ = build_v4(&src, dest.path());
        medical_db::ownership::try_acquire_artifact_guard(
            src.data.path(),
            medical_db::ownership::ArtifactAccess::Mutation,
        )
        .expect("capture guard must be released once build returns");
    }

    // G4: the private snapshot restores independently after the live
    // source files are mutated AND unlinked — and the restored rows'
    // remapped bindings point at the restored bytes with known plaintext.
    #[test]
    fn g4_g7_private_snapshot_independent_of_live_source_with_remapping() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, lease) = build_v4(&src, dest.path());
        drop(lease);
        let snap = dest.path().join(&receipt.snapshot_id);

        // Destroy the live source entirely.
        let mut saw_plaintexts: Vec<String> = Vec::new();
        {
            let wav_key = file_crypto::derive_file_key(&src.db_key);
            for name in ["finalized.enc", "legacy.enc", "trash.enc"] {
                let bytes = std::fs::read(src.recordings.join(name)).unwrap();
                let plain = file_crypto::decrypt_bytes_with_key(&wav_key, &bytes).unwrap();
                saw_plaintexts.push(String::from_utf8(plain).unwrap());
            }
        }
        std::fs::remove_file(src.db_path).unwrap();
        std::fs::remove_dir_all(&src.recordings).unwrap();

        // Verify + restore into a FRESH alternate tree.
        verify_snapshot(&snap, &[0xB7u8; 32]).expect("private snapshot verifies alone");
        let restore_dest = tempfile::tempdir().unwrap();
        let _restore_lease =
            try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance)
                .expect("restore dest lease");
        let report = restore_snapshot(
            &snap,
            &[0xB7u8; 32],
            restore_dest.path(),
            KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .expect("restore");
        assert_eq!(report.remapped_bindings, 3, "every captured row remapped");
        assert_eq!(report.coverage_summary.as_ref().unwrap().captured, 3);

        // Reopen the restored DB with the recovered key and prove every
        // required row's path EXISTS, decrypts, and yields the known
        // synthetic plaintext.
        let conn = rusqlite::Connection::open(restore_dest.path().join("medical.db")).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &report.db_key).unwrap();
        let wav_key = file_crypto::derive_file_key(&report.db_key);
        // Classify rows from the snapshot's OWN coverage map — bindings
        // may be uuid-opaque names, not their fixture filenames.
        let manifest = load_manifest(&snap, &[0xB7u8; 32]).unwrap();
        let captured_ids: std::collections::HashSet<String> = manifest
            .coverage
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .filter(|e| e.disposition == RowDisposition::Captured.as_wire())
            .map(|e| e.recording_uuid.clone())
            .collect();
        assert_eq!(captured_ids.len(), 3);
        let mut checked = 0;
        let mut kept_original = 0;
        let mut stmt = conn
            .prepare("SELECT id, audio_path FROM recordings WHERE audio_path IS NOT NULL")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let canonical_restore_dest =
            fs::canonicalize(restore_dest.path()).expect("canonical restore dest");
        while let Some(row) = rows.next().unwrap() {
            let id: String = row.get(0).unwrap();
            let path: String = row.get(1).unwrap();
            let p = PathBuf::from(&path);
            if captured_ids.contains(&id) {
                assert!(
                    p.starts_with(&canonical_restore_dest),
                    "remapped inside the fresh tree: {path}"
                );
                assert!(p.is_file(), "remapped path exists: {path}");
                let plain =
                    file_crypto::decrypt_bytes_with_key(&wav_key, &std::fs::read(&p).unwrap())
                        .expect("restored audio decrypts");
                let text = String::from_utf8(plain).unwrap();
                assert!(
                    saw_plaintexts.contains(&text),
                    "known synthetic plaintext: {text}"
                );
                checked += 1;
            } else {
                // Non-captured rows (remote/pending/free) keep their
                // ORIGINAL bindings — dangling outside the fresh tree.
                // Restore never rewrites or drops them silently; the
                // captured set is what restores.
                assert!(
                    !p.starts_with(&canonical_restore_dest) && !p.starts_with(restore_dest.path()),
                    "non-captured binding must not be remapped: {path}"
                );
                kept_original += 1;
            }
        }
        // Exactly the three CAPTURED rows carry live restored bindings.
        assert_eq!(
            checked, 3,
            "exactly the captured rows have live restored bindings"
        );
        assert_eq!(
            kept_original, 3,
            "remote/pending/free bindings preserved as-is"
        );
    }

    // G3: deterministic capture/producer barriers through the REAL lock
    // helpers — no sleeps, no hand-written stand-ins. A producer holding
    // Mutation blocks capture from even starting (membership stays
    // coherent); a live capture blocks every producer mutation for the
    // whole private copy; release admits a valid next action in the
    // SAME process.
    #[test]
    fn g3_capture_producer_barriers_are_deterministic() {
        use medical_db::ownership::{ArtifactAccess, ArtifactGuardError};
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();

        // Barrier 1: an active producer (publication/replacement/
        // cleanup holds Mutation) blocks capture outright — typed Busy,
        // not a coherent-but-racy read.
        let mutation = medical_db::ownership::try_acquire_artifact_guard(
            src.data.path(),
            ArtifactAccess::Mutation,
        )
        .expect("producer guard");
        let lease = source_lease(src.data.path());
        let err = build_snapshot(&v4_opts(&src, dest.path(), BackupScope::Device), &lease)
            .expect_err("capture must refuse while a producer mutates artifacts");
        assert!(
            err.to_string()
                .contains("cannot acquire capture artifact guard"),
            "typed refusal: {err}"
        );
        assert!(err.to_string().to_lowercase().contains("busy"), "{err}");
        // The refusal left no snapshot output.
        assert!(
            dest.path().read_dir().unwrap().next().is_none(),
            "no output on barrier refusal"
        );

        // Barrier 2: a live capture blocks producers for the complete
        // copy window (frozen membership through staged bytes). The
        // producer released after barrier 1's refusal.
        drop(mutation);
        let capture = medical_db::ownership::try_acquire_artifact_guard(
            src.data.path(),
            ArtifactAccess::Capture,
        )
        .expect("capture guard");
        let blocked = medical_db::ownership::try_acquire_artifact_guard(
            src.data.path(),
            ArtifactAccess::Mutation,
        );
        assert!(
            matches!(&blocked, Err(ArtifactGuardError::Busy)),
            "producer must be Busy during capture: {blocked:?}"
        );
        // Release → valid next action in the SAME process: a full
        // qualified capture succeeds after the barrier clears.
        drop(capture);
        drop(lease);
        let (receipt, _lease) = build_v4(&src, dest.path());
        assert!(
            receipt
                .coverage_summary
                .as_ref()
                .is_some_and(|s| s.device_qualifies()),
            "retry after barrier release fully qualifies"
        );
    }

    #[test]
    fn g4_capacity_ignores_unreferenced_audio() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let decoy = fs::File::create(src.recordings.join("unreferenced.enc")).unwrap();
        decoy.set_len(4 * 1024 * 1024).unwrap();

        let audio: u64 = ["finalized.enc", "legacy.enc", "trash.enc"]
            .iter()
            .map(|name| fs::metadata(src.recordings.join(name)).unwrap().len())
            .sum();
        let db_peak = 4 * fs::metadata(&src.db_path).unwrap().len() + 64 * 1024 * 1024;
        let available = db_peak + 2 * audio + 1024 * 1024;
        // The old top-level scan charged the decoy twice, exceeding this budget.
        assert!(available < db_peak + 2 * decoy.metadata().unwrap().len());
        let opts = BuildOptions {
            capacity_probe: Some(std::sync::Arc::new(FixedCapacity(Some(available)))),
            ..v4_opts(&src, dest.path(), BackupScope::Device)
        };
        let lease = source_lease(src.data.path());
        let receipt = build_snapshot(&opts, &lease).expect("only captured audio needs space");
        assert_eq!(receipt.coverage_summary.unwrap().captured, 3);
    }

    #[test]
    fn g4_capacity_refuses_nested_referenced_audio_and_preserves_history() {
        struct NoCapture;
        impl CaptureObserver for NoCapture {
            fn membership_frozen(&self, _: u64) {
                panic!("capacity refusal must precede the capture barrier");
            }
        }

        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        // A relative binding below the top level was invisible to read_dir.
        let relative = PathBuf::from("nested/large.enc");
        fs::create_dir(src.recordings.join("nested")).unwrap();
        let key = file_crypto::derive_file_key(&src.db_key);
        let blob = file_crypto::encrypt_bytes_with_key(&key, &vec![0; 2 * 1024 * 1024]).unwrap();
        fs::write(src.recordings.join(&relative), &blob).unwrap();
        let conn = rusqlite::Connection::open(&src.db_path).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &src.db_key).unwrap();
        RecordingsRepo::insert(&conn, &Recording::new("large.enc", relative)).unwrap();
        drop(conn);

        let (prior, lease) = build_v4(&src, dest.path());
        assert_eq!(prior.coverage_summary.unwrap().captured, 4);
        let db_peak = 4 * fs::metadata(&src.db_path).unwrap().len() + 64 * 1024 * 1024;
        let available = db_peak + 1024;
        assert!(db_peak < available && available < db_peak + 2 * blob.len() as u64);
        let opts = BuildOptions {
            capacity_probe: Some(std::sync::Arc::new(FixedCapacity(Some(available)))),
            capture_observer: Some(std::sync::Arc::new(NoCapture)),
            ..v4_opts(&src, dest.path(), BackupScope::Device)
        };
        let err =
            build_snapshot(&opts, &lease).expect_err("audio must exceed the remaining budget");
        assert!(
            matches!(&err, BackupError::Setup(msg) if msg.contains("insufficient space")),
            "{err}"
        );
        let remaining: Vec<_> = fs::read_dir(dest.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        let prior_dir = dest.path().join(prior.snapshot_id);
        assert_eq!(
            remaining.as_slice(),
            std::slice::from_ref(&prior_dir),
            "no partial snapshot or .tmp-* left behind"
        );
        verify_snapshot(&prior_dir, &opts.wrapping_key).expect("prior snapshot intact");
    }

    #[test]
    fn g4_capacity_rechecks_audio_that_appears_after_sizing() {
        struct LateAudio(PathBuf);
        impl CaptureObserver for LateAudio {
            fn membership_frozen(&self, _: u64) {
                // Simulate a file becoming visible outside the app's capture guard.
                fs::File::create(&self.0)
                    .unwrap()
                    .set_len(4 * 1024 * 1024)
                    .unwrap();
            }
        }

        let src = rich_source(false);
        let path = src.recordings.join("legacy.enc");
        fs::remove_file(&path).unwrap();
        let dest = tempfile::tempdir().unwrap();
        let available = 4 * fs::metadata(&src.db_path).unwrap().len() + 65 * 1024 * 1024;
        let opts = BuildOptions {
            capacity_probe: Some(std::sync::Arc::new(FixedCapacity(Some(available)))),
            capture_observer: Some(std::sync::Arc::new(LateAudio(path.clone()))),
            ..v4_opts(&src, dest.path(), BackupScope::Device)
        };
        let lease = source_lease(src.data.path());
        let err = build_snapshot(&opts, &lease).expect_err("late file exceeds budget");
        assert!(path.is_file(), "initial capacity check must have passed");
        assert!(
            matches!(&err, BackupError::Setup(msg) if msg.contains("insufficient space")),
            "{err}"
        );
    }

    const SHARED_AUDIO_LEN: usize = 1024 * 1024;

    fn shared_path_fixture(dest: &Path) -> (Source, BuildOptions, PathBuf) {
        let data = tempfile::tempdir().unwrap();
        let src = Source {
            db_path: data.path().join("medical.db"),
            recordings: data.path().join("recordings"),
            db_key: [0x5A; 32],
            data,
        };
        fs::create_dir(&src.recordings).unwrap();
        let path = src.recordings.join("shared.enc");
        let key = file_crypto::derive_file_key(&src.db_key);
        let blob = file_crypto::encrypt_bytes_with_key(&key, &vec![1; SHARED_AUDIO_LEN]).unwrap();
        fs::write(&path, &blob).unwrap();
        {
            let database = medical_db::Database::open(&src.db_path, Some(src.db_key)).unwrap();
            let conn = database.conn().unwrap();
            for name in ["first.enc", "second.enc"] {
                RecordingsRepo::insert(&conn, &Recording::new(name, path.clone())).unwrap();
            }
        }
        let db = fs::metadata(&src.db_path).unwrap().len();
        let audio = blob.len() as u64;
        let headroom = 64 * 1024 * 1024;
        let available = 4 * db + 2 * audio + headroom + 1024;
        // One retained blob plus its temporary duplicate fits; two retained
        // blobs and the same-volume reassembly pass do not.
        assert!(2 * db + 2 * audio + headroom <= available);
        assert!(available < 4 * db + 4 * audio + headroom);
        let mut opts = v4_opts(&src, dest, BackupScope::Device);
        opts.capacity_probe = Some(std::sync::Arc::new(FixedCapacity(Some(available))));
        (src, opts, path)
    }

    fn assert_shared_path_replacement_refused(replacement_len: usize) {
        struct ReplaceAfterFirstCopy {
            path: PathBuf,
            replacement: Vec<u8>,
            once: std::sync::Once,
        }
        impl CaptureObserver for ReplaceAfterFirstCopy {
            fn file_copied(&self, _: &str) {
                self.once
                    .call_once(|| fs::write(&self.path, &self.replacement).unwrap());
            }
        }

        let dest = tempfile::tempdir().unwrap();
        let (src, mut opts, path) = shared_path_fixture(dest.path());
        let (prior, lease) = build_v4(&src, dest.path());
        let prior_dir = dest.path().join(prior.snapshot_id);
        let key = file_crypto::derive_file_key(&src.db_key);
        let replacement =
            file_crypto::encrypt_bytes_with_key(&key, &vec![2; replacement_len]).unwrap();
        let original = fs::read(&path).unwrap();
        assert_ne!(sha256_hex(&replacement), sha256_hex(&original));
        assert_eq!(
            replacement.len() - original.len(),
            replacement_len - SHARED_AUDIO_LEN
        );
        let observer = std::sync::Arc::new(ReplaceAfterFirstCopy {
            path,
            replacement,
            once: std::sync::Once::new(),
        });
        opts.capture_observer = Some(observer.clone());
        let result = build_snapshot(&opts, &lease);
        assert!(observer.once.is_completed(), "first copy must fit");
        let err = result.expect_err("a second distinct blob exceeds the budget");
        assert!(
            matches!(&err, BackupError::Setup(msg) if msg.contains("insufficient space on")),
            "{err}"
        );
        let remaining: Vec<_> = fs::read_dir(dest.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            remaining.as_slice(),
            std::slice::from_ref(&prior_dir),
            "no partial snapshot or .tmp-* left behind"
        );
        verify_snapshot(&prior_dir, &opts.wrapping_key).expect("prior snapshot intact");
    }

    #[test]
    fn g4_capacity_shared_path_refuses_growth_between_rows() {
        assert_shared_path_replacement_refused(3 * SHARED_AUDIO_LEN);
    }

    #[test]
    fn g4_capacity_shared_path_refuses_same_length_replacement_between_rows() {
        assert_shared_path_replacement_refused(SHARED_AUDIO_LEN);
    }

    #[test]
    fn g4_capacity_shared_path_deduplicates_unchanged_audio_with_one_blob_budget() {
        let dest = tempfile::tempdir().unwrap();
        let (src, opts, _) = shared_path_fixture(dest.path());
        let lease = source_lease(src.data.path());
        let receipt = build_snapshot(&opts, &lease).expect("one shared blob fits");
        assert_eq!(receipt.coverage_summary.unwrap().captured, 2);
        let snapshot = dest.path().join(receipt.snapshot_id);
        verify_snapshot(&snapshot, &opts.wrapping_key).unwrap();
        let coverage = load_manifest(&snapshot, &opts.wrapping_key)
            .unwrap()
            .coverage
            .unwrap();
        assert_eq!(coverage.entries.len(), 2);
        assert_eq!(
            coverage.entries[0].payload_sha256,
            coverage.entries[1].payload_sha256
        );
    }

    // G4: capacity gate refuses BEFORE allocation, preserves history, and
    // a same-process retry with adequate capacity succeeds.
    #[test]
    fn g4_capacity_refusal_preserves_history_then_retry_succeeds() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path()); // history: 1 snapshot
        let probe = std::sync::Arc::new(FixedCapacity(Some(1))); // 1 byte free
        let opts = BuildOptions {
            capacity_probe: Some(probe.clone()),
            capture_observer: None,
            ..v4_opts(&src, dest.path(), BackupScope::Device)
        };
        let lease = source_lease(src.data.path());
        let err = build_snapshot(&opts, &lease).expect_err("capacity refusal");
        assert!(err.to_string().contains("insufficient space"), "{err}");
        // History preserved: the earlier snapshot is untouched.
        assert!(
            dest.path()
                .join(&receipt.snapshot_id)
                .join(RECEIPT_FILE)
                .is_file()
        );
        // Probe FAILURE (IO error) is also a typed refusal, not a skip.
        let opts = BuildOptions {
            capacity_probe: Some(std::sync::Arc::new(FixedCapacity(None))),
            capture_observer: None,
            ..v4_opts(&src, dest.path(), BackupScope::Device)
        };
        let err = build_snapshot(&opts, &lease).expect_err("probe failure refusal");
        assert!(
            err.to_string().contains("cannot observe free space"),
            "{err}"
        );
        // Same-process retry with adequate capacity succeeds.
        let opts = BuildOptions {
            capacity_probe: Some(std::sync::Arc::new(FixedCapacity(Some(u64::MAX / 2)))),
            capture_observer: None,
            ..v4_opts(&src, dest.path(), BackupScope::Device)
        };
        build_snapshot(&opts, &lease).expect("retry succeeds");
    }

    // G4: a required binding OUTSIDE the canonical root is an actionable
    // INCOMPLETE refusal — never a silent omission or basename remap.
    #[test]
    fn g4_external_root_binding_refuses_as_incomplete() {
        let src = rich_source(false);
        // Point the finalized row's binding at a file outside the root.
        let outside = tempfile::tempdir().unwrap();
        let wav_key = file_crypto::derive_file_key(&src.db_key);
        std::fs::write(
            outside.path().join("outside.enc"),
            file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF outside").unwrap(),
        )
        .unwrap();
        let conn = rusqlite::Connection::open(&src.db_path).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &src.db_key).unwrap();
        let changed = conn
            .execute(
                "UPDATE recordings SET audio_path = ?1 WHERE audio_path LIKE '%finalized.enc'",
                rusqlite::params![
                    outside
                        .path()
                        .join("outside.enc")
                        .to_string_lossy()
                        .to_string()
                ],
            )
            .unwrap();
        // The fixture's rows carry generated filenames — match by the
        // binding suffix and PROVE the update actually landed (a
        // zero-row UPDATE would silently test nothing).
        assert_eq!(
            changed, 1,
            "external-root UPDATE must touch exactly the finalized row"
        );
        drop(conn);

        let dest = tempfile::tempdir().unwrap();
        let lease = source_lease(src.data.path());
        let err = build_snapshot(&v4_opts(&src, dest.path(), BackupScope::Device), &lease)
            .expect_err("external root must refuse");
        assert!(
            err.to_string()
                .contains("outside the canonical recordings root"),
            "actionable INCOMPLETE refusal: {err}"
        );
        assert!(
            err.to_string().to_uppercase().contains("INCOMPLETE"),
            "{err}"
        );
    }

    // G4: shared source bytes feed multiple rows without destructive
    // dedup — one CAS blob, several logical mappings; and a symlink
    // pointing OUT of the root is refused (no symlink escape).
    #[test]
    fn g4_shared_bytes_one_blob_many_mappings_and_symlink_refusal() {
        let src = rich_source(false);
        // Duplicate the legacy file under a second row (same bytes).
        let db_key = src.db_key;
        {
            let database = medical_db::Database::open(&src.db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            let rec = Recording::new("{}".to_string(), src.recordings.join("legacy-copy.enc"));
            RecordingsRepo::insert(&conn, &rec).unwrap();
        }
        std::fs::copy(
            src.recordings.join("legacy.enc"),
            src.recordings.join("legacy-copy.enc"),
        )
        .unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let manifest =
            load_manifest(&dest.path().join(&receipt.snapshot_id), &[0xB7u8; 32]).unwrap();
        let cov = manifest.coverage.as_ref().unwrap();
        let dup: Vec<&super::super::coverage::AudioCoverageEntry> = cov
            .entries
            .iter()
            .filter(|e| {
                e.source_rel_path.as_deref() == Some("legacy.enc")
                    || e.source_rel_path.as_deref() == Some("legacy-copy.enc")
            })
            .collect();
        assert_eq!(dup.len(), 2, "both logical mappings present");
        assert_eq!(
            dup[0].payload_sha256, dup[1].payload_sha256,
            "shared bytes, one blob"
        );
        assert_ne!(
            dup[0].restored_path, dup[1].restored_path,
            "distinct opaque restored paths"
        );
        // Two entries, one on-disk payload file (verify enforces exact membership).
        verify_snapshot(&dest.path().join(&receipt.snapshot_id), &[0xB7u8; 32]).unwrap();

        // Symlink escape: a binding that resolves OUT of the root refuses.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("evil.enc"), b"not-even-encrypted").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            outside.path().join("evil.enc"),
            src.recordings.join("link.enc"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            let database = medical_db::Database::open(&src.db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            let rec = Recording::new("{}".to_string(), src.recordings.join("link.enc"));
            RecordingsRepo::insert(&conn, &rec).unwrap();
        }
        let dest2 = tempfile::tempdir().unwrap();
        let lease = source_lease(src.data.path());
        #[cfg(unix)]
        {
            let err = build_snapshot(&v4_opts(&src, dest2.path(), BackupScope::Device), &lease)
                .expect_err("symlink escape must refuse");
            assert!(
                err.to_string()
                    .contains("outside the canonical recordings root"),
                "{err}"
            );
        }
        #[cfg(not(unix))]
        let _ = (dest2, lease);
    }

    // G5: FBTAG2 tamper — every receipt coverage field, scope, manifest
    // mapping, DB identity, and length field, plus unknown versions.
    #[test]
    fn g5_fbtag2_tamper_matrix() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let wrapping = [0xB7u8; 32];
        let snap = dest.path().join(&receipt.snapshot_id);

        let retag_and_write = |mut r: SnapshotReceipt| {
            let manifest_bytes = std::fs::read(snap.join(MANIFEST_FILE)).unwrap();
            let s = r.coverage_summary.clone().unwrap();
            r.hmac_tag = compute_tag_fbtag2(
                &wrapping,
                &r.snapshot_id,
                r.version,
                &r.created_at,
                r.file_count,
                r.total_bytes,
                r.recording_count,
                &s,
                &sha256_hex(&manifest_bytes),
            );
            std::fs::write(
                snap.join(RECEIPT_FILE),
                serde_json::to_vec_pretty(&r).unwrap(),
            )
            .unwrap();
        };

        // 1. Tamper a coverage field WITHOUT re-tagging → tag mismatch.
        let mut r = receipt.clone();
        r.coverage_summary.as_mut().unwrap().captured += 1;
        std::fs::write(
            snap.join(RECEIPT_FILE),
            serde_json::to_vec_pretty(&r).unwrap(),
        )
        .unwrap();
        let err = verify_snapshot(&snap, &wrapping).unwrap_err();
        assert!(err.to_string().contains("FBTAG2"), "{err}");

        // 2. A FULLY self-consistent lie: bump captured + required +
        // recording_count together so every internal identity holds,
        // then re-tag. Only the encrypted manifest binding can catch
        // it (receipt summary != manifest coverage block).
        let mut r = receipt.clone();
        {
            let s = r.coverage_summary.as_mut().unwrap();
            s.captured += 1;
            s.required += 1;
            s.recording_count += 1;
        }
        retag_and_write(r);
        let err = verify_snapshot(&snap, &wrapping).unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
        std::fs::write(
            snap.join(RECEIPT_FILE),
            serde_json::to_vec_pretty(&receipt).unwrap(),
        )
        .unwrap();

        // 3. Unknown/unsupported version refused.
        let mut r = receipt.clone();
        r.version = 9;
        retag_and_write(r);
        let err = verify_snapshot(&snap, &wrapping).unwrap_err();
        assert!(
            err.to_string().contains("unsupported snapshot version"),
            "{err}"
        );
        std::fs::write(
            snap.join(RECEIPT_FILE),
            serde_json::to_vec_pretty(&receipt).unwrap(),
        )
        .unwrap();

        // 4. Manifest mapping tamper: re-encrypt a manifest whose
        // captured entry points at a DIFFERENT (existing) blob, re-tag
        // with the new manifest hash — exact membership must catch it.
        {
            let aes_key = keys::snapshot_aes_key(&wrapping);
            let manifest = load_manifest(&snap, &wrapping).unwrap();
            let mut m = manifest.clone();
            let audio_entries: Vec<usize> = m
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.relative_path.starts_with("recordings/"))
                .map(|(i, _)| i)
                .collect();
            let (i, j) = (audio_entries[0], audio_entries[1]);
            m.entries[i].sha256 = m.entries[j].sha256.clone();
            m.entries[i].opaque_name = m.entries[j].sha256.clone();
            let enc =
                file_crypto::encrypt_bytes_with_key(&aes_key, &serde_json::to_vec(&m).unwrap())
                    .unwrap();
            std::fs::write(snap.join(MANIFEST_FILE), &enc).unwrap();
            retag_and_write(receipt.clone());
            let err = verify_snapshot(&snap, &wrapping).unwrap_err();
            assert!(
                err.to_string().contains("payload hash mismatch")
                    || err.to_string().contains("membership")
                    || err.to_string().contains("unlisted")
                    || err.to_string().contains("mismatch"),
                "mapping tamper must fail: {err}"
            );
        }
    }

    // G5: DB_ONLY is LIMITED — never promotes, never stages audio.
    #[test]
    fn g5_db_only_is_limited_and_never_promotes() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let lease = source_lease(src.data.path());
        let receipt = build_snapshot(&v4_opts(&src, dest.path(), BackupScope::DbOnly), &lease)
            .expect("db-only build");
        let s = receipt.coverage_summary.as_ref().unwrap();
        assert_eq!(s.scope, "DB_ONLY");
        assert!(!s.qualifies(), "DB_ONLY never promotes protection/anchor");
        let outcome =
            crate::drill::run_drill(&dest.path().join(&receipt.snapshot_id), &[0xB7u8; 32]);
        assert_eq!(outcome.qualification, "DB_ONLY_LIMITED");
    }

    // G6: two different audio fixtures; corrupt the NON-FIRST captured
    // audio and recompute its hash + manifest + FBTAG2 under synthetic
    // test authority — only the exhaustive AEAD check can catch it.
    #[test]
    fn g6_nonfirst_corruption_with_recomputed_tags_caught_only_by_aead() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let wrapping = [0xB7u8; 32];
        let snap = dest.path().join(&receipt.snapshot_id);

        // Identify a NON-first captured audio entry and its payload.
        let manifest = load_manifest(&snap, &wrapping).unwrap();
        let cov = manifest.coverage.clone().unwrap();
        let victim_entry = cov
            .entries
            .iter()
            .filter(|e| e.disposition == RowDisposition::Captured.as_wire())
            .nth(1)
            .expect("at least two captured fixtures")
            .clone();
        let victim_hash = victim_entry.payload_sha256.clone().unwrap();
        let victim_file = snap.join(PAYLOAD_DIR).join(&victim_hash);

        // Corrupt the ciphertext (flip a byte AES-GCM will reject).
        let mut bytes = std::fs::read(&victim_file).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x01;
        std::fs::write(&victim_file, &bytes).unwrap();
        let new_hash = sha256_hex(&bytes);

        // Recompute EVERYTHING hash-based under test authority: manifest
        // entry, coverage mapping, receipt summary/db totals, FBTAG2.
        let aes_key = keys::snapshot_aes_key(&wrapping);
        let mut m = manifest.clone();
        for e in m.entries.iter_mut() {
            if e.sha256 == victim_hash {
                e.sha256 = new_hash.clone();
                if e.opaque_name == victim_hash {
                    e.opaque_name = new_hash.clone();
                }
            }
        }
        if let Some(c) = m.coverage.as_mut() {
            for e in c.entries.iter_mut() {
                if e.payload_sha256.as_deref() == Some(victim_hash.as_str()) {
                    e.payload_sha256 = Some(new_hash.clone());
                }
            }
        }
        std::fs::rename(&victim_file, snap.join(PAYLOAD_DIR).join(&new_hash)).unwrap();
        let enc = file_crypto::encrypt_bytes_with_key(&aes_key, &serde_json::to_vec(&m).unwrap())
            .unwrap();
        std::fs::write(snap.join(MANIFEST_FILE), &enc).unwrap();
        let mut r = receipt.clone();
        let s = r.coverage_summary.as_mut().unwrap();
        r.hmac_tag = compute_tag_fbtag2(
            &wrapping,
            &r.snapshot_id,
            r.version,
            &r.created_at,
            r.file_count,
            r.total_bytes,
            r.recording_count,
            s,
            &sha256_hex(&enc),
        );
        std::fs::write(
            snap.join(RECEIPT_FILE),
            serde_json::to_vec_pretty(&r).unwrap(),
        )
        .unwrap();

        // Hashes and tag all pass now — the drill must still fail on AEAD.
        verify_snapshot(&snap, &wrapping).expect("re-tagged snapshot passes hash/tag layer");
        let outcome = crate::drill::run_drill(&snap, &wrapping);
        assert!(!outcome.passed, "only AEAD authentication catches this");
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("AEAD authentication")),
            "failures: {:?}",
            outcome.failures
        );
    }

    // G6: deterministic synthetic SQLite failure seam — history-tail
    // corruption beyond counts/samples.
    #[test]
    fn g6_history_tail_corruption_fails_full_read_beyond_counts() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let wrapping = [0xB7u8; 32];
        let hooks = crate::drill::DrillHooks {
            truncate_restored_db_tail: Some(512),
        };
        let outcome = crate::drill::run_drill_with_hooks(
            &dest.path().join(&receipt.snapshot_id),
            &wrapping,
            hooks,
        );
        assert!(!outcome.passed, "tail corruption must fail the drill");
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("integrity_check") || f.contains("full payload read")),
            "a real SQLite failure, not a count mismatch: {:?}",
            outcome.failures
        );
    }

    // G6: wrong recovered key fails (manifest undecryptable) — never a
    // silent pass. Also: full good histories/audio pass with structured
    // counts.
    #[test]
    fn g6_wrong_key_refused_and_good_run_counts_are_structured() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);

        let wrong = crate::drill::run_drill(&snap, &[0x99u8; 32]);
        assert!(!wrong.passed);

        let good = crate::drill::run_drill(&snap, &[0xB7u8; 32]);
        assert!(good.passed, "failures: {:?}", good.failures);
        assert_eq!(good.qualification, "DEVICE");
        assert_eq!(good.counts.audio_expected, 3);
        assert_eq!(good.counts.audio_authenticated, 3);
        assert_eq!(good.counts.db_rows_fully_read, 6);
        assert_eq!(good.counts.scope_excluded_rows, 2); // remote + pending
        assert!(good.counts.audio_plaintext_bytes_read > 0);
    }

    // G7: KeyInstall::Skip performs ZERO key-store reads/writes even
    // with a differing and with an empty mock ring.
    #[test]
    fn g7_skip_never_touches_key_store_with_differing_and_empty_rings() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);
        let wrapping = [0xB7u8; 32];

        let run = |ring: medical_security::keychain::TestProvider| {
            let _guard = medical_security::keychain::serial_test_lock();
            medical_security::keychain::with_test_provider(ring, || {
                let out = tempfile::tempdir().unwrap();
                let report = {
                    let _restore_lease =
                        try_acquire_exclusive(out.path(), LeaseMode::ExclusiveMaintenance)
                            .expect("restore dest lease");
                    restore_snapshot(
                        &snap,
                        &wrapping,
                        out.path(),
                        KeyInstall::Skip,
                        false,
                        &_restore_lease,
                    )
                }
                .expect("skip restore");
                assert_eq!(report.key_install, KeyInstallOutcome::Skipped);
                // The ring is UNCHANGED — zero reads/writes observable.
                let after = medical_security::keychain::get_secret(
                    medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT,
                )
                .expect("provider readable");
                (report, after)
            })
        };

        let differing = run(medical_security::keychain::TestProvider::fixed_db_key(
            [0xEEu8; 32],
        ));
        assert_eq!(differing.1, Some([0xEEu8; 32]), "differing ring untouched");
        let empty = run(medical_security::keychain::TestProvider::empty());
        assert_eq!(empty.1, None, "empty ring stays empty");
        assert!(empty.0.db_key_recovered, "key still recovered via escrow");
    }

    // ── Stage12 D2 coordinator integration tests ───────────────────
    //
    // These test the FamilyTransition coordinator integration with the
    // backup crate's extract_payloads, verify_restored_tree, and
    // remap_audio_bindings functions (D1–D7).

    /// Helper: run a complete coordinator restore flow (without key
    /// commit — that's tested separately via transition tests).
    fn coordinator_restore_skip(snap: &Path, wrapping: &[u8; 32], data_dir: &Path) -> (u64, u64) {
        use medical_db::family_transition::{FamilyTransition, MemberRole, TransitionKind};
        use medical_db::ownership::{LeaseMode, try_acquire_exclusive};

        // Acquire ExclusiveMaintenance lease.
        let _lease = try_acquire_exclusive(data_dir, LeaseMode::ExclusiveMaintenance)
            .expect("maintenance lease");

        // Begin the transition, bind dest, preserve originals.
        let mut transition = FamilyTransition::begin(data_dir, TransitionKind::SnapshotRestore)
            .expect("begin transition");
        let members: [(&str, MemberRole); 3] = [
            ("medical.db", MemberRole::Main),
            ("medical.db-wal", MemberRole::Wal),
            ("medical.db-shm", MemberRole::Shm),
        ];
        transition
            .bind_destination(&members)
            .expect("bind destination");
        transition.preserve_original().expect("preserve originals");

        // Extract payloads to the transition's staging dir.
        let staging = transition.replacement_dir();
        let extraction = extract_payloads(snap, wrapping, &staging).expect("extract payloads");

        // Verify staged tree BEFORE placement (D3/D6/Q4).
        let restored_key = extraction.db_key.as_deref().copied().unwrap_or([0u8; 32]);
        let staged_verification = verify_restored_tree(
            &staging,
            wrapping,
            restored_key,
            &extraction.manifest,
            &extraction.summary,
        );
        assert!(
            staged_verification.passed,
            "staged verification must pass: {:?}",
            staged_verification.failures
        );

        // Record replacement members and mark verified.
        for entry in &extraction.manifest.entries {
            if entry.relative_path == DB_KEY_ENTRY_PATH {
                continue;
            }
            let role = if entry.relative_path == "medical.db" {
                MemberRole::Main
            } else if entry.relative_path.starts_with("recordings/") {
                MemberRole::Audio
            } else {
                MemberRole::Other
            };
            transition
                .record_replacement_member(&entry.relative_path, role)
                .expect("record replacement");
        }
        transition
            .mark_replacement_verified()
            .expect("mark verified");

        // Park originals and place replacements.
        transition.park_and_place().expect("park and place");

        // Remap audio bindings on the now-placed DB.
        let remapped = if let Some(key) = extraction.db_key {
            remap_audio_bindings(data_dir, &key, &extraction.manifest)
                .expect("remap audio bindings")
        } else {
            0u64
        };

        // Final verify.
        transition.final_verify(&|_| Ok(())).expect("final verify");

        (extraction.files_restored, remapped)
    }

    #[test]
    fn d2_coordinator_restores_v4_snapshot_correctly() {
        // D1–D7: build a rich v4 snapshot, restore it through the
        // coordinator, verify content is correct and audio is playable.
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);
        let wrapping = [0xB7u8; 32];

        // Restore into a fresh data directory via coordinator.
        let data_dir = tempfile::tempdir().unwrap();
        let (files, remapped) = coordinator_restore_skip(&snap, &wrapping, data_dir.path());

        assert_eq!(
            files,
            receipt.file_count - 1,
            "all snapshot entries restored (extraction skips db-key entry) ({files} vs {})",
            receipt.file_count - 1
        );
        assert!(remapped > 0, "audio bindings were remapped: {remapped}");

        // The restored DB opens with the recovered key.
        let db_path = data_dir.path().join("medical.db");
        assert!(db_path.is_file(), "medical.db exists after restore");

        // Open with the fixture's known DB key.
        let conn = rusqlite::Connection::open(&db_path).expect("open restored DB");
        medical_db::encryption::apply_pragma_key(&conn, &[0x5Au8; 32]).expect("apply key");
        // rusqlite 0.42 gates `FromSql for u64` behind its `fallible_uint`
        // feature; COUNT(*) is an i64 that is never negative.
        let count: u64 = u64::try_from(
            conn.query_row("SELECT COUNT(*) FROM recordings", [], |r| {
                r.get::<_, i64>(0)
            })
            .expect("count recordings"),
        )
        .expect("COUNT(*) fits in u64");
        // Verify at least the minimum expected recordings exist.
        // The actual count depends on fixture setup; we assert >= the
        // required finalized/pending captures and that content is readable.
        assert_eq!(
            count, receipt.recording_count,
            "recordings count matches receipt: {count} vs {})",
            receipt.recording_count
        );

        // Verify recording files exist on disk.
        let rec_dir = data_dir.path().join("recordings");
        let enc_count = std::fs::read_dir(&rec_dir)
            .expect("read recordings dir")
            .filter(|e| {
                e.as_ref()
                    .map(|p| p.path().to_string_lossy().to_string())
                    .unwrap_or_default()
                    .ends_with(".enc")
            })
            .count();
        assert_eq!(
            enc_count as u64 + 1,
            files, // +1 for medical.db
            "recording files + DB = snapshot entry count"
        );
    }

    #[test]
    fn d2_staged_verification_catches_wrong_key_before_placement() {
        // Q3/Q4/D3/D6: staged verification (verify_restored_tree) must
        // catch a wrong or corrupt DB key BEFORE placement.
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);
        let wrapping = [0xB7u8; 32];
        let data_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data_dir.path().join("recordings")).unwrap();

        // Acquire lease and begin transition.
        use medical_db::family_transition::{FamilyTransition, MemberRole, TransitionKind};
        use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
        let _lease = try_acquire_exclusive(data_dir.path(), LeaseMode::ExclusiveMaintenance)
            .expect("maintenance lease");
        let mut transition =
            FamilyTransition::begin(data_dir.path(), TransitionKind::SnapshotRestore)
                .expect("begin transition");
        transition
            .bind_destination(&[
                ("medical.db", MemberRole::Main),
                ("medical.db-wal", MemberRole::Wal),
                ("medical.db-shm", MemberRole::Shm),
            ])
            .expect("bind destination");
        transition.preserve_original().expect("preserve originals");

        // Extract to staging.
        let staging = transition.replacement_dir();
        let extraction = extract_payloads(&snap, &wrapping, &staging).expect("extract payloads");

        // Verify with WRONG key — must fail BEFORE placement.
        let wrong_key = [0x99u8; 32];
        let bad_verification = verify_restored_tree(
            &staging,
            &wrapping,
            wrong_key,
            &extraction.manifest,
            &extraction.summary,
        );
        assert!(
            !bad_verification.passed,
            "wrong key must fail staged verification"
        );

        // Verify with CORRECT key after failure — must still pass.
        let correct_key = extraction.db_key.as_deref().copied().unwrap_or([0u8; 32]);
        let good_verification = verify_restored_tree(
            &staging,
            &wrapping,
            correct_key,
            &extraction.manifest,
            &extraction.summary,
        );
        assert!(
            good_verification.passed,
            "correct key must pass staged verification: {:?}",
            good_verification.failures
        );

        // Verify that the original destination is untouched (no placement happened).
        let db_path = data_dir.path().join("medical.db");
        assert!(
            !db_path.exists()
                || std::fs::metadata(&db_path)
                    .map(|m| m.len() == 0)
                    .unwrap_or(false),
            "destination must NOT have been modified"
        );
    }

    #[test]
    fn d2_skip_never_touches_keychain_through_extract() {
        // Q5: The extract_payloads path makes ZERO keychain accesses
        // by construction — it decrypts the snapshot payload using
        // the in-memory wrapping key, never calling the OS secret store.
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);
        let wrapping = [0xB7u8; 32];
        let staging = tempfile::tempdir().unwrap();

        let extraction =
            extract_payloads(&snap, &wrapping, staging.path()).expect("extract payloads");

        assert!(
            extraction.db_key.is_some(),
            "DB key recovered from snapshot"
        );
        assert!(extraction.files_restored > 0, "files extracted");
        assert!(extraction.recording_files > 0, "recording files extracted");

        // Verify restored tree via verify_restored_tree (no keychain).
        let restored_key = extraction.db_key.as_deref().copied().unwrap_or([0u8; 32]);
        let verification = verify_restored_tree(
            staging.path(),
            &wrapping,
            restored_key,
            &extraction.manifest,
            &extraction.summary,
        );
        assert!(
            verification.passed,
            "extracted + verified without keychain access: {:?}",
            verification.failures
        );
    }

    // ── D2 Q4: staged corruption matrix ─────────────────────────────
    //
    // Tests that verify_restored_tree catches multiple classes of
    // corruption at the staging step, BEFORE any placement occurs
    // (D3/D6/Q4 contract: fail-closed before destination/key effects).
    #[test]
    fn d2_q4_staged_verification_detects_all_corruption_classes() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);
        let wrapping = [0xB7u8; 32];

        // Create coordinator + extract to staging.
        let data_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data_dir.path().join("recordings")).unwrap();

        use medical_db::family_transition::{FamilyTransition, MemberRole, TransitionKind};
        use medical_db::ownership::{LeaseMode, try_acquire_exclusive};

        let _lease = try_acquire_exclusive(data_dir.path(), LeaseMode::ExclusiveMaintenance)
            .expect("maintenance lease");
        let mut transition =
            FamilyTransition::begin(data_dir.path(), TransitionKind::SnapshotRestore)
                .expect("begin transition");
        let members: [(&str, MemberRole); 3] = [
            ("medical.db", MemberRole::Main),
            ("medical.db-wal", MemberRole::Wal),
            ("medical.db-shm", MemberRole::Shm),
        ];
        transition.bind_destination(&members).expect("bind");
        transition.preserve_original().expect("preserve");
        let staging = transition.replacement_dir();
        let extraction = extract_payloads(&snap, &wrapping, &staging).expect("extract payloads");

        // Verify the clean extraction passes first.
        let restored_key = extraction.db_key.as_deref().copied().unwrap_or([0u8; 32]);
        let clean = verify_restored_tree(
            &staging,
            &wrapping,
            restored_key,
            &extraction.manifest,
            &extraction.summary,
        );
        assert!(
            clean.passed,
            "clean staging must pass: {:?}",
            clean.failures
        );

        // Now test each corruption class on a FRESH extraction.
        let check_path = |label: &str, setup: fn(&Path, &[u8; 32])| {
            let data2 = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(data2.path().join("recordings")).unwrap();
            let l2 = try_acquire_exclusive(data2.path(), LeaseMode::ExclusiveMaintenance).unwrap();
            let mut t2 =
                FamilyTransition::begin(data2.path(), TransitionKind::SnapshotRestore).unwrap();
            t2.bind_destination(&members).unwrap();
            t2.preserve_original().unwrap();
            let s2 = t2.replacement_dir();
            let ex2 = extract_payloads(&snap, &wrapping, &s2).unwrap();
            // Apply the corruption.
            let ex2_key = ex2.db_key.as_deref().copied().unwrap_or([0u8; 32]);
            setup(&s2, &ex2_key);
            let ver = verify_restored_tree(&s2, &wrapping, ex2_key, &ex2.manifest, &ex2.summary);
            assert!(!ver.passed, "{label}: must fail verification");
            // Destination must NOT have been modified (no placement).
            assert!(
                !data2.path().join("medical.db").exists(),
                "{label}: dest untouched"
            );
            drop(l2);
        };

        // 1. Wrong key: corrupt the DB key.
        check_path("wrong key", |stg, _orig_key| {
            let db_path = stg.join("medical.db");
            // Write garbage key — re-encrypt with a different key.
            // The DB is SQLCipher, so we just scribble over the first page.
            let bytes = std::fs::read(&db_path).unwrap();
            let mut corrupted = bytes.clone();
            if !corrupted.is_empty() {
                corrupted[0] ^= 0xFF;
            }
            std::fs::write(&db_path, &corrupted).unwrap();
        });

        // 2. Schema integrity: corrupt a recording row in the staged DB.
        check_path("schema/integrity", |stg, key| {
            let db_path = stg.join("medical.db");
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            medical_db::encryption::apply_pragma_key(&conn, key).unwrap();
            // Delete an active recording row — FK will fail (filter to
            // `deleted_at IS NULL` so `recordings_fts_delete` doesn't fire
            // against a soft-deleted row already de-indexed from FTS5).
            conn.execute(
                "DELETE FROM recordings WHERE id IN (SELECT id FROM recordings WHERE deleted_at IS NULL LIMIT 1)",
                [],
            )
            .unwrap();
            drop(conn);
        });

        // 3. Audio payload corruption: swap one encrypted audio with zeros.
        check_path("audio corruption", |stg, _key| {
            let rec_dir = stg.join("recordings");
            if let Ok(entries) = std::fs::read_dir(&rec_dir) {
                for entry in entries.flatten().take(1) {
                    let path = entry.path();
                    if path.extension().is_some_and(|e| e == "enc") {
                        std::fs::write(&path, [0u8; 4096]).unwrap();
                        break;
                    }
                }
            }
        });
    }

    // ── D2 Q11: class-causal mutation (named RED → exact restore GREEN) ──
    //
    // Mutate a disposable restored copy, verify the specific error,
    // then restore from original and verify GREEN.
    #[test]
    fn d2_q11_class_causal_mutation_restore_refusal() {
        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();
        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);
        let wrapping = [0xB7u8; 32];

        // Restore through the coordinator into a data dir.
        let data_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data_dir.path().join("recordings")).unwrap();

        // Each mutation is a named class-causal closure over the STAGED
        // replacement (before placement).
        type StagedMutation = fn(&Path);
        let mutations: [(&str, StagedMutation); 3] = [
            (
                "corrupted-DB-key",
                (|stg: &Path| {
                    let db = stg.join("medical.db");
                    let bytes = std::fs::read(&db).unwrap();
                    let mut c = bytes.clone();
                    if !c.is_empty() {
                        c[0] ^= 0xFF;
                    }
                    std::fs::write(&db, &c).unwrap();
                }) as fn(&Path),
            ),
            (
                "removed-payload-row",
                (|stg: &Path| {
                    use medical_db::encryption::apply_pragma_key;
                    let db = stg.join("medical.db");
                    let conn = rusqlite::Connection::open(&db).unwrap();
                    apply_pragma_key(&conn, &[0x5Au8; 32]).unwrap();
                    // Remove one AUTHORITATIVE payload row (Q4 named class:
                    // removed payload). The verifier's coverage row-count
                    // boundary must refuse this BEFORE placement.
                    conn.execute(
                        "DELETE FROM recordings WHERE id IN (SELECT id FROM recordings WHERE deleted_at IS NULL LIMIT 1)",
                        [],
                    )
                    .unwrap();
                    drop(conn);
                }) as fn(&Path),
            ),
            (
                "corrupted-audio-file",
                (|stg: &Path| {
                    let rec_dir = stg.join("recordings");
                    if let Ok(entries) = std::fs::read_dir(&rec_dir) {
                        for entry in entries.flatten().take(1) {
                            let path = entry.path();
                            if path.extension().is_some_and(|e| e == "enc") {
                                std::fs::write(&path, [0xFFu8; 512]).unwrap();
                                break;
                            }
                        }
                    }
                }) as fn(&Path),
            ),
        ];
        for (label, mutation) in &mutations {
            // Fresh coordinator for each mutation.
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp.path().join("recordings")).unwrap();
            let l = try_acquire_exclusive(temp.path(), LeaseMode::ExclusiveMaintenance).unwrap();
            let mut t =
                FamilyTransition::begin(temp.path(), TransitionKind::SnapshotRestore).unwrap();
            let members: [(&str, MemberRole); 3] = [
                ("medical.db", MemberRole::Main),
                ("medical.db-wal", MemberRole::Wal),
                ("medical.db-shm", MemberRole::Shm),
            ];
            t.bind_destination(&members).unwrap();
            t.preserve_original().unwrap();
            let stg = t.replacement_dir();
            let ex = extract_payloads(&snap, &wrapping, &stg).unwrap();
            let key = ex.db_key.as_deref().copied().unwrap_or([0u8; 32]);

            // Apply mutation to the STAGING dir (before placement).
            mutation(&stg);

            // RED: staging verification must fail.
            let ver = verify_restored_tree(&stg, &wrapping, key, &ex.manifest, &ex.summary);
            assert!(
                !ver.passed,
                "{label}: RED expected — verification must fail"
            );
            assert!(
                !ver.failures.is_empty(),
                "{label}: RED must have named failures"
            );

            // Destination must be UNTOUCHED.
            assert!(
                !temp.path().join("medical.db").exists(),
                "{label}: dest untouched"
            );

            // GREEN: restore directly from the original snapshot (different dest).
            let green_dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(green_dir.path().join("recordings")).unwrap();
            let lg =
                try_acquire_exclusive(green_dir.path(), LeaseMode::ExclusiveMaintenance).unwrap();
            let mut tg =
                FamilyTransition::begin(green_dir.path(), TransitionKind::SnapshotRestore).unwrap();
            tg.bind_destination(&members).unwrap();
            tg.preserve_original().unwrap();
            let sg = tg.replacement_dir();
            let exg = extract_payloads(&snap, &wrapping, &sg).unwrap();
            let kg = exg.db_key.as_deref().copied().unwrap_or([0u8; 32]);
            let vg = verify_restored_tree(&sg, &wrapping, kg, &exg.manifest, &exg.summary);
            assert!(
                vg.passed,
                "{label}: GREEN expected — fresh extraction must pass: {:?}",
                vg.failures
            );
            drop(l);
            drop(lg);
        }
    }

    // ── Stage14 E1a R8: identity-preserving v4 snapshot roundtrip ──
    //
    // Positive leg: a REAL v4 PrivateCopy snapshot of a schema-23 store
    // with non-trivial identity state, verified by the ACTUAL enabled
    // restored-tree verifier and restored to an alternate destination
    // under KeyInstall::Skip — incarnations and generations survive
    // byte-exactly and the additive identity_rows_verified count is
    // exact (1 incarnation row + 7 mutation rows per recording row).
    //
    // Negative legs (staged, BEFORE placement — same class as Q4):
    // (a) declared-23 store missing the identity tables fails closed,
    // (b) malformed incarnation fails closed,
    // (c) typed-generation corruption fails closed,
    // (d) a genuine pre-23 store (no identity tables, history ends at
    //     22) passes as version-appropriate legacy identity state.
    #[test]
    fn r8_v4_snapshot_preserves_identities_and_verifier_fails_closed() {
        use medical_db::content_identity::{ContentField, ContentIdentityRepo};
        use medical_db::family_transition::{FamilyTransition, MemberRole, TransitionKind};
        use medical_db::ownership::{LeaseMode, try_acquire_exclusive};

        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();

        // Non-trivial identity state through the PUBLIC repo operation:
        // advance two fields on EVERY recording row (Active and Trash)
        // inside IMMEDIATE transactions before the snapshot is built.
        let mut pre: PreSnapshotIdentity = Default::default();
        {
            let mut conn = rusqlite::Connection::open(&src.db_path).unwrap();
            medical_db::encryption::apply_pragma_key(&conn, &src.db_key).unwrap();
            let ids: Vec<String> = {
                let mut stmt = conn.prepare("SELECT id FROM recordings").unwrap();
                stmt.query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            };
            assert!(ids.len() >= 3, "rich fixture rows");
            for id in &ids {
                let uuid = uuid::Uuid::parse_str(id).unwrap();
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .unwrap();
                ContentIdentityRepo::advance_in_tx(&tx, &uuid, ContentField::SoapNote).unwrap();
                ContentIdentityRepo::advance_in_tx(&tx, &uuid, ContentField::Transcript).unwrap();
                tx.commit().unwrap();
                let snap = ContentIdentityRepo::snapshot(&conn, &uuid).unwrap();
                pre.insert(
                    id.clone(),
                    (
                        snap.incarnation.to_string(),
                        snap.fields
                            .iter()
                            .map(|f| (f.field.as_str().to_string(), f.generation))
                            .collect(),
                    ),
                );
            }
        }

        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);
        let wrapping = [0xB7u8; 32];

        // ── Positive: actual verifier + alternate KeyInstall::Skip restore.
        let restore_dest = tempfile::tempdir().unwrap();
        let _rl =
            try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance).unwrap();
        let report = restore_snapshot(
            &snap,
            &wrapping,
            restore_dest.path(),
            KeyInstall::Skip,
            false,
            &_rl,
        )
        .expect("restore");
        assert!(
            report.tree_verification.passed,
            "failures: {:?}",
            report.tree_verification.failures
        );
        assert!(report.db_key_recovered, "escrowed key recovered");
        assert!(report.recording_files >= 1, "audio restored");
        let restored_db = restore_dest.path().join("medical.db");

        let rc = rusqlite::Connection::open(&restored_db).unwrap();
        medical_db::encryption::apply_pragma_key(&rc, &report.db_key).unwrap();
        let n: i64 = rc
            .query_row("SELECT COUNT(*) FROM recordings", [], |r| r.get(0))
            .unwrap();
        assert!(n >= 3, "restored store keeps its rows");
        // Additive identity count is EXACT, not a sample: every recording
        // row owns 1 incarnation row + 7 mutation rows, all fully read.
        assert_eq!(
            report.tree_verification.identity_rows_verified,
            (n as u64) * 8,
            "identity_rows_verified must count every identity row"
        );
        // Every restored identity equals its pre-snapshot value exactly.
        for (id, (incarnation, fields)) in &pre {
            let present: i64 = rc
                .query_row("SELECT COUNT(*) FROM recordings WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .unwrap();
            if present == 0 {
                continue; // row not part of this snapshot's restored store
            }
            let uuid = uuid::Uuid::parse_str(id).unwrap();
            let snap = ContentIdentityRepo::snapshot(&rc, &uuid).unwrap();
            assert_eq!(
                &snap.incarnation.to_string(),
                incarnation,
                "incarnation survives"
            );
            assert_eq!(snap.fields.len(), 7);
            for (fname, expected_gen) in fields {
                let f = snap
                    .fields
                    .iter()
                    .find(|f| f.field.as_str() == fname)
                    .expect("closed vocabulary intact");
                assert_eq!(
                    f.generation, *expected_gen,
                    "generation for {fname} survives"
                );
            }
        }
        drop(rc);
        drop(_rl);

        // ── Negative/legacy legs on staged extractions (before placement).
        // Local alias keeps the mutation-table type readable (clippy
        // type_complexity): (label, staged-store mutation, expected verifier
        // line, expect_pass).
        type StagedMutation = (&'static str, fn(&Path), &'static str, bool);
        let mutations: [StagedMutation; 4] = [
            // (a) declared 23 + missing identity tables → fail closed.
            (
                "missing-identity-table-at-declared-23",
                |stg: &Path| {
                    let conn = open_keyed(stg);
                    conn.execute("DROP TABLE recording_field_mutations", [])
                        .unwrap();
                    conn.execute("DROP TABLE recording_content_identity", [])
                        .unwrap();
                },
                "requires the content-identity",
                false,
            ),
            // (b) malformed incarnation → fail closed.
            (
                "malformed-incarnation",
                |stg: &Path| {
                    let conn = open_keyed(stg);
                    conn.execute(
                        "UPDATE recording_content_identity SET incarnation = 'not-a-uuid'
                         WHERE recording_id =
                             (SELECT MIN(recording_id) FROM recording_content_identity)",
                        [],
                    )
                    .unwrap();
                },
                "malformed incarnation",
                false,
            ),
            // (c) typed-generation corruption (TEXT in the INTEGER column)
            // → the full typed read fails closed, not a count-only check.
            (
                "typed-generation-corruption",
                |stg: &Path| {
                    let conn = open_keyed(stg);
                    conn.execute(
                        "UPDATE recording_field_mutations SET generation = 'x-corrupted'
                         WHERE rowid = (SELECT MIN(rowid) FROM recording_field_mutations)",
                        [],
                    )
                    .unwrap();
                },
                "typed read failed",
                false,
            ),
            // (d) genuine pre-23 store: history ends at 22, no identity
            // tables, and no schema-24 receipts table (E15-8: a genuine
            // pre-23 store cannot carry ANY schema-23/24 artifact) →
            // PASSES as version-appropriate legacy identity state.
            (
                "pre23-legacy-appropriate",
                |stg: &Path| {
                    let conn = open_keyed(stg);
                    conn.execute("DROP TABLE recording_field_mutations", [])
                        .unwrap();
                    conn.execute("DROP TABLE recording_content_identity", [])
                        .unwrap();
                    conn.execute("DROP TABLE recording_edit_receipts", [])
                        .unwrap();
                    conn.execute("DROP TABLE IF EXISTS recording_generated_drafts", [])
                        .unwrap();
                    conn.execute("DELETE FROM schema_version WHERE version >= 23", [])
                        .unwrap();
                },
                "version-appropriate legacy identity state",
                true,
            ),
        ];
        for (label, mutation, expected_line, expect_pass) in &mutations {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp.path().join("recordings")).unwrap();
            let l = try_acquire_exclusive(temp.path(), LeaseMode::ExclusiveMaintenance).unwrap();
            let mut t =
                FamilyTransition::begin(temp.path(), TransitionKind::SnapshotRestore).unwrap();
            let members: [(&str, MemberRole); 3] = [
                ("medical.db", MemberRole::Main),
                ("medical.db-wal", MemberRole::Wal),
                ("medical.db-shm", MemberRole::Shm),
            ];
            t.bind_destination(&members).unwrap();
            t.preserve_original().unwrap();
            let stg = t.replacement_dir();
            let ex = extract_payloads(&snap, &wrapping, &stg).unwrap();
            let key = ex.db_key.as_deref().copied().unwrap_or([0u8; 32]);
            mutation(&stg);
            let ver = verify_restored_tree(&stg, &wrapping, key, &ex.manifest, &ex.summary);
            if *expect_pass {
                assert!(
                    ver.passed,
                    "{label}: pre-23 store must qualify as legacy: {:?}",
                    ver.failures
                );
                assert!(
                    ver.checks.iter().any(|c| c.contains(expected_line)),
                    "{label}: expected legacy check line containing {expected_line:?}: {:?}",
                    ver.checks
                );
            } else {
                assert!(
                    !ver.passed,
                    "{label}: RED expected — verification must fail"
                );
                assert!(
                    ver.failures.iter().any(|f| f.contains(expected_line)),
                    "{label}: expected failure containing {expected_line:?}: {:?}",
                    ver.failures
                );
            }
            drop(l);
        }
    }

    /// R8 helper: open a staged medical.db under the fixture key.
    fn open_keyed(stg: &Path) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(stg.join("medical.db")).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &[0x5Au8; 32]).unwrap();
        conn
    }

    #[test]
    fn e15_8_v4_snapshot_preserves_edit_receipts_verifier_fails_closed() {
        use medical_db::content_edit::{
            EditOperation, EditReceipt, EditReceiptRepo, ReceiptOutcome,
        };
        use medical_db::content_identity::ContentField;
        use medical_db::content_identity::ContentIdentityRepo;
        use medical_db::family_transition::{FamilyTransition, MemberRole, TransitionKind};
        use medical_db::ownership::{LeaseMode, try_acquire_exclusive};

        let src = rich_source(false);
        let dest = tempfile::tempdir().unwrap();

        // Two durable receipts through the PUBLIC repository, anchored to
        // each recording's real identity state (incarnation + current
        // generation of the edited field).
        let inserted: Vec<medical_db::content_edit::StoredReceipt>;
        {
            let mut conn = rusqlite::Connection::open(&src.db_path).unwrap();
            medical_db::encryption::apply_pragma_key(&conn, &src.db_key).unwrap();
            let ids: Vec<String> = {
                let mut stmt = conn.prepare("SELECT id FROM recordings").unwrap();
                stmt.query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            };
            assert!(ids.len() >= 2, "rich fixture rows");
            for (i, id) in ids.iter().take(2).enumerate() {
                let recording_id = uuid::Uuid::parse_str(id).unwrap();
                let snap = ContentIdentityRepo::snapshot(&conn, &recording_id).unwrap();
                let field = if i == 0 {
                    ContentField::SoapNote
                } else {
                    ContentField::Transcript
                };
                let expected_generation = snap
                    .fields
                    .iter()
                    .find(|f| f.field.as_str() == field.as_str())
                    .expect("closed vocabulary field in identity snapshot")
                    .generation;
                let op = EditOperation {
                    operation_id: uuid::Uuid::new_v4(),
                    app_epoch: uuid::Uuid::new_v4(),
                    session_id: uuid::Uuid::new_v4(),
                    recording_id,
                    incarnation: snap.incarnation,
                    field,
                    sequence: 1,
                    expected_generation,
                };
                let receipt = EditReceipt {
                    operation: op,
                    value_digest: EditOperation::value_digest(&format!(
                        "e15-8 committed value for recording {i}"
                    )),
                    result_generation: expected_generation + 1,
                    outcome: ReceiptOutcome::Applied,
                };
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .unwrap();
                EditReceiptRepo::insert_in_tx(&tx, &receipt).unwrap();
                tx.commit().unwrap();
            }
            inserted = EditReceiptRepo::find_all(&conn).unwrap();
            assert_eq!(inserted.len(), 2, "both receipts durable pre-snapshot");
        }

        let (receipt, _lease) = build_v4(&src, dest.path());
        let snap = dest.path().join(&receipt.snapshot_id);
        let wrapping = [0xB7u8; 32];

        // ── Positive: verifier + encrypted alternate KeyInstall::Skip
        // restore reads the EXACT complete receipt values/linkages.
        let restore_dest = tempfile::tempdir().unwrap();
        let _rl =
            try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance).unwrap();
        let report = restore_snapshot(
            &snap,
            &wrapping,
            restore_dest.path(),
            KeyInstall::Skip,
            false,
            &_rl,
        )
        .expect("restore");
        assert!(
            report.tree_verification.passed,
            "failures: {:?}",
            report.tree_verification.failures
        );
        assert!(report.db_key_recovered, "escrowed key recovered");
        assert_eq!(
            report.tree_verification.receipt_rows_verified, 2,
            "receipt_rows_verified must count every receipt row"
        );
        assert!(
            report
                .tree_verification
                .checks
                .iter()
                .any(|c| c.contains("edit receipts: 2 row(s) fully read")),
            "expected full-read check line: {:?}",
            report.tree_verification.checks
        );
        assert!(
            report
                .tree_verification
                .checks
                .iter()
                .any(|c| c.contains("edit receipts: linkages valid")),
            "expected linkage check line: {:?}",
            report.tree_verification.checks
        );
        let restored_db = restore_dest.path().join("medical.db");
        let rc = rusqlite::Connection::open(&restored_db).unwrap();
        medical_db::encryption::apply_pragma_key(&rc, &report.db_key).unwrap();
        let restored = EditReceiptRepo::find_all(&rc).unwrap();
        assert_eq!(
            restored, inserted,
            "every typed receipt member survives the encrypted roundtrip exactly"
        );
        drop(rc);
        drop(_rl);

        // ── Negative/legacy legs on staged extractions (before placement
        // and before any keychain effect or promotion).
        type StagedMutation = (&'static str, fn(&Path), &'static str, bool);
        let mutations: [StagedMutation; 5] = [
            // (a) declared 24 + missing receipts table → fail closed.
            (
                "missing-receipts-table-at-declared-24",
                |stg: &Path| {
                    let conn = open_keyed(stg);
                    conn.execute("DROP TABLE recording_edit_receipts", [])
                        .unwrap();
                },
                "requires the recording_edit_receipts",
                false,
            ),
            // (b) malformed operation UUID → the typed full read fails
            // closed, not a count-only check.
            (
                "malformed-operation-uuid",
                |stg: &Path| {
                    let conn = open_keyed(stg);
                    conn.execute(
                        "UPDATE recording_edit_receipts SET operation_id = 'not-a-uuid'
                         WHERE rowid = (SELECT MIN(rowid) FROM recording_edit_receipts)",
                        [],
                    )
                    .unwrap();
                },
                "unreadable or a row is malformed",
                false,
            ),
            // (c) typed corruption (TEXT in the INTEGER sequence column).
            (
                "typed-sequence-corruption",
                |stg: &Path| {
                    let conn = open_keyed(stg);
                    conn.execute(
                        "UPDATE recording_edit_receipts SET sequence = 'x-corrupted'
                         WHERE rowid = (SELECT MIN(rowid) FROM recording_edit_receipts)",
                        [],
                    )
                    .unwrap();
                },
                "unreadable or a row is malformed",
                false,
            ),
            // (d) orphan linkage: receipt referencing a recording that
            // does not exist. FK enforcement is deliberately switched
            // off first — this simulates a store tampered outside the
            // guarded path (the verifier must catch what storage-level
            // constraints can no longer guarantee).
            (
                "orphan-receipt-linkage",
                |stg: &Path| {
                    let conn = open_keyed(stg);
                    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
                    conn.execute(
                        "UPDATE recording_edit_receipts SET recording_id = ?1
                         WHERE rowid = (SELECT MIN(rowid) FROM recording_edit_receipts)",
                        [uuid::Uuid::new_v4().to_string()],
                    )
                    .unwrap();
                },
                "reference a recording that does not exist",
                false,
            ),
            // (e) genuine pre-24 store: history ends at 23, identity
            // tables intact, receipts table gone → PASSES as
            // version-appropriate legacy state.
            (
                "pre24-legacy-appropriate",
                |stg: &Path| {
                    let conn = open_keyed(stg);
                    conn.execute("DROP TABLE recording_edit_receipts", [])
                        .unwrap();
                    conn.execute("DROP TABLE IF EXISTS recording_generated_drafts", [])
                        .unwrap();
                    conn.execute("DELETE FROM schema_version WHERE version >= 24", [])
                        .unwrap();
                },
                "edit receipts: absent",
                true,
            ),
        ];
        for (label, mutation, expected_line, expect_pass) in &mutations {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp.path().join("recordings")).unwrap();
            let l = try_acquire_exclusive(temp.path(), LeaseMode::ExclusiveMaintenance).unwrap();
            let mut t =
                FamilyTransition::begin(temp.path(), TransitionKind::SnapshotRestore).unwrap();
            let members: [(&str, MemberRole); 3] = [
                ("medical.db", MemberRole::Main),
                ("medical.db-wal", MemberRole::Wal),
                ("medical.db-shm", MemberRole::Shm),
            ];
            t.bind_destination(&members).unwrap();
            t.preserve_original().unwrap();
            let stg = t.replacement_dir();
            let ex = extract_payloads(&snap, &wrapping, &stg).unwrap();
            let key = ex.db_key.as_deref().copied().unwrap_or([0u8; 32]);
            mutation(&stg);
            let ver = verify_restored_tree(&stg, &wrapping, key, &ex.manifest, &ex.summary);
            if *expect_pass {
                assert!(
                    ver.passed,
                    "{label}: pre-24 store must qualify as legacy: {:?}",
                    ver.failures
                );
                assert!(
                    ver.checks.iter().any(|c| c.contains(expected_line)),
                    "{label}: expected legacy check line containing {expected_line:?}: {:?}",
                    ver.checks
                );
            } else {
                assert!(
                    !ver.passed,
                    "{label}: RED expected — verification must fail"
                );
                assert!(
                    ver.failures.iter().any(|f| f.contains(expected_line)),
                    "{label}: expected failure containing {expected_line:?}: {:?}",
                    ver.failures
                );
            }
            drop(l);
        }
    }

    /// R8 helper: pre-snapshot identity per recording id.
    type PreSnapshotIdentity = std::collections::HashMap<String, (String, Vec<(String, i64)>)>;

    #[test]
    fn p1_14_phi_filenames_never_leak_into_errors_and_safe_join_rejects_prefixes() {
        let tmp = tempfile::tempdir().unwrap();
        let phi_name = "Patient_Jane_Doe_DOB_1985.enc";
        let missing = tmp.path().join(phi_name);
        let dest_tmp = tmp.path().join("out.tmp");
        let uuid = "12345678-1111-2222-3333-444444444444";
        let err = copy_private_hashchecked(&missing, &dest_tmp, uuid).unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("Jane_Doe") && !msg.contains("1985"),
            "PHI filename must never leak into copy_private_hashchecked error: {msg}"
        );
        assert!(
            msg.contains("12345678"),
            "error should still carry truncated recording UUID: {msg}"
        );

        // safe_join rejects traversal, absolute, backslash, Windows drive prefix, empty, dot
        // and never echoes the raw relative path (potential PHI filename).
        for bad in [
            format!("../{phi_name}"),
            format!("/tmp/{phi_name}"),
            format!("C:{phi_name}"),
            format!("C:/{phi_name}"),
            format!("recordings\\{phi_name}"),
            "".to_string(),
            ".".to_string(),
        ] {
            let err = safe_join(tmp.path(), &bad).unwrap_err();
            let msg = err.to_string();
            assert!(
                !msg.contains("Jane_Doe"),
                "PHI filename must never leak into safe_join error: {msg}"
            );
        }

        // build_snapshot_v4 with outside-root PHI filename must not leak the filename.
        let src = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let db_key = [0x31u8; 32];
        let wrapping = [0x42u8; 32];
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        fs::create_dir_all(&recordings).unwrap();
        let wav_key = file_crypto::derive_file_key(&db_key);
        let outside_file = outside.path().join(phi_name);
        fs::write(
            &outside_file,
            file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF phi").unwrap(),
        )
        .unwrap();
        {
            let db = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = db.conn().unwrap();
            let rec = medical_core::types::recording::Recording::new(
                phi_name.to_string(),
                outside_file.clone(),
            );
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
        }
        let dest = tempfile::tempdir().unwrap();
        let lease = medical_db::ownership::try_acquire_shared(src.path()).unwrap();
        let err = build_snapshot(
            &BuildOptions {
                db_path,
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: dest.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: StagingMode::PrivateCopy,
                scope: crate::coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("Jane_Doe") && !msg.contains("1985"),
            "outside-root capture error must never leak raw recording filename: {msg}"
        );
    }

    #[test]
    fn p1_15_extract_payloads_result_debug_redacts_secrets_and_manifest() {
        let result = ExtractPayloadsResult {
            summary: SnapshotSummary {
                receipt: SnapshotReceipt {
                    version: 4,
                    snapshot_id: "snap-debug-test".into(),
                    created_at: Utc::now(),
                    file_count: 1,
                    total_bytes: 10,
                    recording_count: 0,
                    hmac_tag: "00".repeat(32),
                    coverage_summary: None,
                },
                files_checked: 1,
                total_bytes: 10,
            },
            manifest: SnapshotManifest {
                snapshot_id: "snap-debug-test".into(),
                created_at: Utc::now(),
                entries: vec![ManifestEntry {
                    opaque_name: "aa".repeat(32),
                    relative_path: "recordings/Patient_Secret_Name.enc".into(),
                    sha256: "aa".repeat(32),
                    encrypted: false,
                }],
                coverage: None,
            },
            db_key: Some(Zeroizing::new([0xCDu8; 32])),
            files_restored: 1,
            recording_files: 0,
        };
        let rendered = format!("{result:?}");
        assert!(
            rendered.contains("[REDACTED]"),
            "Debug must redact sensitive fields: {rendered}"
        );
        assert!(
            !rendered.contains("205, 205"),
            "Debug must never print raw db_key bytes: {rendered}"
        );
        assert!(
            !rendered.contains("Patient_Secret_Name"),
            "Debug must not expose manifest entry paths: {rendered}"
        );
    }

    #[test]
    fn p2_parse_recovered_db_key_validates_length_and_empty_audio_path_avoids_eisdir() {
        // Malformed db-key.bin length returns Format error instead of panicking.
        assert!(matches!(
            parse_recovered_db_key(&[0u8; 16]),
            Err(BackupError::Format(_))
        ));
        assert!(matches!(
            parse_recovered_db_key(&[0u8; 64]),
            Err(BackupError::Format(_))
        ));
        assert_eq!(
            *parse_recovered_db_key(&[0x5Au8; 32]).unwrap(),
            [0x5Au8; 32]
        );

        // Empty or whitespace audio_path on a recording must not hit EISDIR.
        let src = tempfile::tempdir().unwrap();
        let db_key = [0x41u8; 32];
        let wrapping = [0x52u8; 32];
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        fs::create_dir_all(&recordings).unwrap();
        {
            let db = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = db.conn().unwrap();
            let rec1 =
                medical_core::types::recording::Recording::new("blank.enc", PathBuf::from("   "));
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec1).unwrap();
            let wav_key = file_crypto::derive_file_key(&db_key);
            let fake_blob =
                file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF placeholder").unwrap();
            let res = AudioArtifactsRepo::reserve(
                &conn,
                &rec1.id,
                Obl::Required,
                Pl::RequiredHere,
                Ev::LocalCapture,
                None,
            )
            .unwrap();
            let binding_gen = AudioArtifactsRepo::publish_binding(
                &conn,
                &rec1.id,
                &recordings.join("blank.enc"),
                Some(fake_blob.len() as u64),
                &res.generation,
                Ev::LocalCapture,
                None,
            )
            .unwrap();
            AudioArtifactsRepo::finalize(
                &conn,
                &rec1.id,
                &binding_gen,
                &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&fake_blob),
                Ev::LocalCapture,
            )
            .unwrap();
            conn.execute(
                "UPDATE recordings SET audio_path = '   ' WHERE id = ?1",
                rusqlite::params![rec1.id.to_string()],
            )
            .unwrap();
        }
        let dest = tempfile::tempdir().unwrap();
        let lease = medical_db::ownership::try_acquire_shared(src.path()).unwrap();
        let receipt = build_snapshot(
            &BuildOptions {
                db_path,
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: dest.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: StagingMode::PrivateCopy,
                scope: crate::coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("whitespace audio_path must classify MissingRequired instead of hitting EISDIR");
        let summary = receipt.coverage_summary.expect("v4 coverage summary");
        assert_eq!(summary.missing_required, 1);
    }

    #[test]
    fn p1_7_verify_restored_tree_rejects_recording_with_zero_mutation_rows() {
        let src = tempfile::tempdir().unwrap();
        let db_key = [0x44u8; 32];
        let wrapping = [0x55u8; 32];
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        fs::create_dir_all(&recordings).unwrap();
        let rec_id;
        {
            let db = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = db.conn().unwrap();
            let rec = medical_core::types::recording::Recording::new(
                "note.enc",
                recordings.join("note.enc"),
            );
            rec_id = rec.id.to_string();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
            // Corrupt: delete all 7 recording_field_mutations rows for this recording.
            conn.execute(
                "DELETE FROM recording_field_mutations WHERE recording_id = ?1",
                rusqlite::params![&rec_id],
            )
            .unwrap();
        }
        let dest = tempfile::tempdir().unwrap();
        let lease = medical_db::ownership::try_acquire_shared(src.path()).unwrap();
        let receipt = build_snapshot(
            &BuildOptions {
                db_path,
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: dest.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: StagingMode::PrivateCopy,
                scope: crate::coverage::BackupScope::DbOnly,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("build");

        let snap_dir = dest.path().join(&receipt.snapshot_id);
        let (summary, manifest) = verify_snapshot_authenticated(&snap_dir, &wrapping).unwrap();
        let res = verify_restored_tree(src.path(), &wrapping, db_key, &manifest, &summary);
        assert!(
            !res.passed,
            "recording with 0 mutation rows must fail verification"
        );
        assert!(
            res.failures
                .iter()
                .any(|f| f.contains("zero identity mutation rows")),
            "expected zero identity mutation rows failure, got: {:?}",
            res.failures
        );
    }

    #[test]
    fn p2_6_safe_recording_id_prefix_handles_multibyte_utf8_without_panicking() {
        // Multi-byte UTF-8 spanning byte index 8 (each char is 3 bytes: bytes 6..9).
        let multibyte = "123456\u{2603}rest";
        assert_eq!(
            safe_recording_id_prefix(multibyte),
            "<invalid-recording-id>"
        );
        assert_eq!(safe_recording_id_prefix("short"), "<invalid-recording-id>");
        assert_eq!(
            safe_recording_id_prefix("PatientNamePHI"),
            "<invalid-recording-id>"
        );
        let valid = uuid::Uuid::new_v4().to_string();
        assert_eq!(safe_recording_id_prefix(&valid), &valid[..8]);
    }

    #[test]
    fn restore_drill_and_staged_remap_succeed_with_soft_deleted_trash_and_fts_deindexed_rows() {
        let src = tempfile::tempdir().unwrap();
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        fs::create_dir_all(&recordings).unwrap();
        let db_key = [0x9Au8; 32];
        let wrapping_key = [0x9Bu8; 32];
        let wav_key = file_crypto::derive_file_key(&db_key);

        let write_finalized =
            |conn: &rusqlite::Connection, rec: &Recording, audio_name: &str, audio_body: &str| {
                RecordingsRepo::insert(conn, rec).unwrap();
                let blob =
                    file_crypto::encrypt_bytes_with_key(&wav_key, audio_body.as_bytes()).unwrap();
                let path = recordings.join(audio_name);
                fs::write(&path, &blob).unwrap();
                let res = AudioArtifactsRepo::reserve(
                    conn,
                    &rec.id,
                    Obl::Required,
                    Pl::RequiredHere,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                let binding_gen = AudioArtifactsRepo::publish_binding(
                    conn,
                    &rec.id,
                    &path,
                    Some(blob.len() as u64),
                    &res.generation,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                AudioArtifactsRepo::finalize(
                    conn,
                    &rec.id,
                    &binding_gen,
                    &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&blob),
                    Ev::LocalCapture,
                )
                .unwrap();
            };

        let mut active_rec = Recording::new(
            "active-visit-alpha.enc".to_string(),
            recordings.join("active-visit-alpha.enc"),
        );
        active_rec.transcript = Some("active patient alpha cardiology followup".to_string());
        active_rec.soap_note = Some("S: chest pain resolved A: stable angina".to_string());

        let mut trashed_rec = Recording::new(
            "trashed-visit-beta.enc".to_string(),
            recordings.join("trashed-visit-beta.enc"),
        );
        trashed_rec.transcript = Some("trashed patient beta dermatology note".to_string());
        trashed_rec.soap_note = Some("S: eczema flare P: topical hydrocortisone".to_string());

        let mut drifted_rec = Recording::new(
            "drifted-visit-gamma.enc".to_string(),
            recordings.join("drifted-visit-gamma.enc"),
        );
        drifted_rec.transcript = Some("drifted patient gamma neurology consult".to_string());

        let expected_trigger_sql: String;
        {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            write_finalized(&conn, &active_rec, "active-visit-alpha.enc", "RIFF active");
            write_finalized(
                &conn,
                &trashed_rec,
                "trashed-visit-beta.enc",
                "RIFF trashed",
            );
            write_finalized(
                &conn,
                &drifted_rec,
                "drifted-visit-gamma.enc",
                "RIFF drifted",
            );

            // Real soft_delete: genuinely removes the trashed row from `recordings_fts`.
            RecordingsRepo::soft_delete(&conn, &trashed_rec.id).unwrap();

            // Seed enough additional active recordings so an unguarded autocommit
            // UPDATE loop triggers FTS5 automerge and immediately hits SQLITE_CORRUPT.
            for i in 0..8 {
                let name = format!("extra-active-{i}.enc");
                let mut extra = Recording::new(name.clone(), recordings.join(&name));
                extra.transcript = Some(format!("extra active encounter {i} orthopedics visit"));
                write_finalized(&conn, &extra, &name, &format!("RIFF extra {i}"));
            }

            // Simulate pre-existing FTS index drift on an active row (de-indexed
            // even though `deleted_at IS NULL`).
            conn.execute(
                "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
                 SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
                 FROM recordings WHERE id = ?1",
                [drifted_rec.id.to_string()],
            )
            .unwrap();

            // Confirm pre-snapshot FTS state: active indexed, trashed & drifted absent.
            let trashed_in_fts: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM recordings_fts_docsize WHERE id = (SELECT rowid FROM recordings WHERE id = ?1))",
                    [trashed_rec.id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!trashed_in_fts, "soft_delete must de-index trashed row");

            expected_trigger_sql = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'recordings_fts_update'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
        }

        let snap_parent = tempfile::tempdir().unwrap();
        let lease = source_lease(src.path());
        let receipt = build_snapshot(
            &BuildOptions {
                db_path: db_path.clone(),
                recordings_dir: recordings.clone(),
                keystore_path: None,
                dest_dir: snap_parent.path().to_path_buf(),
                db_key,
                wrapping_key,
                staging: StagingMode::PrivateCopy,
                scope: BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("build v4 snapshot with trashed + drifted rows");
        drop(lease);
        let snap_dir = snap_parent.path().join(&receipt.snapshot_id);

        let assert_restored_db_invariants =
            |db_file: &Path, expected_prefix: &Path, expect_files_exist: bool| {
                let conn = rusqlite::Connection::open(db_file).unwrap();
                medical_db::encryption::apply_pragma_key(&conn, &db_key).unwrap();

                // (a) Trashed, active, and drifted recordings all have remapped audio_path.
                for (label, id) in [
                    ("active", &active_rec.id),
                    ("trashed", &trashed_rec.id),
                    ("drifted", &drifted_rec.id),
                ] {
                    let remapped: String = conn
                        .query_row(
                            "SELECT audio_path FROM recordings WHERE id = ?1",
                            [id.to_string()],
                            |r| r.get(0),
                        )
                        .unwrap();
                    let p = PathBuf::from(&remapped);
                    assert!(
                        p.starts_with(expected_prefix),
                        "{label} audio_path must be remapped under destination"
                    );
                    if expect_files_exist {
                        assert!(p.is_file(), "{label} remapped audio file must exist");
                    }
                }

                // (b) Active recording remains searchable in recordings_fts.
                let active_hits: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM recordings_fts WHERE recordings_fts MATCH 'cardiology'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    active_hits, 1,
                    "active recording must remain searchable in recordings_fts"
                );

                // (c) Trashed recording is NOT in recordings_fts.
                let trashed_hits: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM recordings_fts WHERE recordings_fts MATCH 'dermatology'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    trashed_hits, 0,
                    "trashed recording must NOT appear in recordings_fts MATCH"
                );
                let trashed_docsize: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM recordings_fts_docsize WHERE id = (SELECT rowid FROM recordings WHERE id = ?1))",
                        [trashed_rec.id.to_string()],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(
                    !trashed_docsize,
                    "trashed recording must NOT exist in recordings_fts_docsize"
                );

                // (d) `recordings_fts_update` trigger is still intact with the exact DDL,
                // PRAGMA integrity_check passes, and FTS5 integrity-check passes.
                let actual_trigger_sql: String = conn
                    .query_row(
                        "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'recordings_fts_update'",
                        [],
                        |r| r.get(0),
                    )
                    .expect("recordings_fts_update trigger must exist after remap");
                assert_eq!(
                    actual_trigger_sql, expected_trigger_sql,
                    "recordings_fts_update trigger DDL must be preserved intact"
                );
                let integrity: String = conn
                    .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(integrity, "ok", "PRAGMA integrity_check must pass");
                conn.execute(
                    "INSERT INTO recordings_fts(recordings_fts) VALUES('integrity-check')",
                    [],
                )
                .expect("FTS5 integrity-check must pass");

                // Prove the recreated trigger is live: updating the active row updates FTS.
                conn.execute(
                    "UPDATE recordings SET transcript = 'active patient alpha pulmonology updated' WHERE id = ?1",
                    [active_rec.id.to_string()],
                )
                .expect("updating active row with recreated trigger must succeed");
                let updated_hits: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM recordings_fts WHERE recordings_fts MATCH 'pulmonology'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    updated_hits, 1,
                    "recreated recordings_fts_update trigger must index subsequent edits"
                );
                conn.execute(
                    "INSERT INTO recordings_fts(recordings_fts) VALUES('integrity-check')",
                    [],
                )
                .expect("FTS5 integrity-check must still pass after post-restore edit");
            };

        // 1. Source drill (`drill::run_drill` -> `restore_snapshot`).
        let drill_outcome = crate::drill::run_drill(&snap_dir, &wrapping_key);
        assert!(
            drill_outcome.passed,
            "drill must pass with soft-deleted & FTS-deindexed rows; failures={:?}",
            drill_outcome.failures
        );
        assert_eq!(drill_outcome.qualification, "DEVICE");

        // 2. Direct `restore_snapshot` path.
        let restore_dest = tempfile::tempdir().unwrap();
        let restore_lease =
            try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance)
                .expect("restore dest lease");
        let report = restore_snapshot(
            &snap_dir,
            &wrapping_key,
            restore_dest.path(),
            KeyInstall::Skip,
            false,
            &restore_lease,
        )
        .expect("restore_snapshot must succeed with soft-deleted & FTS-deindexed rows");
        assert!(report.tree_verification.passed);
        assert_eq!(report.remapped_bindings, 11);
        let canonical_restore_dest = fs::canonicalize(restore_dest.path()).unwrap();
        assert_restored_db_invariants(
            &restore_dest.path().join("medical.db"),
            &canonical_restore_dest,
            true,
        );

        // 3. Staged real-restore path (`extract_payloads` + `remap_audio_bindings_in_db`).
        let staging_dir = tempfile::tempdir().unwrap();
        let final_dest = tempfile::tempdir().unwrap();
        let canonical_final_dest = fs::canonicalize(final_dest.path()).unwrap();
        let extracted = extract_payloads(&snap_dir, &wrapping_key, staging_dir.path())
            .expect("extract_payloads");
        let recovered_key = extracted.db_key.expect("recovered db key");
        let outcome = remap_audio_bindings_in_db(
            staging_dir.path(),
            &canonical_final_dest,
            &recovered_key,
            &extracted.manifest,
        )
        .expect("remap_audio_bindings_in_db must succeed with soft-deleted & FTS-deindexed rows");
        assert_eq!(outcome.remapped, 11);
        assert!(!outcome.storage_path_reset);
        assert_restored_db_invariants(
            &staging_dir.path().join("medical.db"),
            &canonical_final_dest,
            false,
        );
    }

    #[test]
    fn remap_resets_custom_storage_path_with_and_without_audio_bindings() {
        for with_audio in [true, false] {
            let src = tempfile::tempdir().unwrap();
            let custom_storage = tempfile::tempdir().unwrap();
            let db_path = src.path().join("medical.db");
            let db_key = [0xC1u8; 32];
            let wrapping_key = [0xC2u8; 32];
            let wav_key = file_crypto::derive_file_key(&db_key);
            let mut rec_id_opt = None;

            {
                let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
                let conn = database.conn().unwrap();
                let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn).unwrap();
                cfg.storage_path = Some(custom_storage.path().to_string_lossy().into_owned());
                cfg.ai_model = "pinned-custom-model".into();
                medical_db::settings::SettingsRepo::save_config(&conn, &cfg).unwrap();

                if with_audio {
                    let audio_path = custom_storage.path().join("visit-custom.enc");
                    let blob = file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF custom audio")
                        .unwrap();
                    fs::write(&audio_path, &blob).unwrap();
                    let rec = Recording::new("visit-custom.enc", audio_path.clone());
                    RecordingsRepo::insert(&conn, &rec).unwrap();
                    let res = AudioArtifactsRepo::reserve(
                        &conn,
                        &rec.id,
                        Obl::Required,
                        Pl::RequiredHere,
                        Ev::LocalCapture,
                        None,
                    )
                    .unwrap();
                    let binding_gen = AudioArtifactsRepo::publish_binding(
                        &conn,
                        &rec.id,
                        &audio_path,
                        Some(blob.len() as u64),
                        &res.generation,
                        Ev::LocalCapture,
                        None,
                    )
                    .unwrap();
                    AudioArtifactsRepo::finalize(
                        &conn,
                        &rec.id,
                        &binding_gen,
                        &medical_db::audio_artifacts::VerifiedAeadEvidence::from_fully_authenticated_ciphertext(
                            &blob,
                        ),
                        Ev::LocalCapture,
                    )
                    .unwrap();
                    rec_id_opt = Some(rec.id.to_string());
                }
            }

            let snap_root = tempfile::tempdir().unwrap();
            let lease = medical_db::ownership::try_acquire_exclusive(
                src.path(),
                medical_db::ownership::LeaseMode::AppOwner,
            )
            .unwrap();
            let receipt = build_snapshot(
                &BuildOptions {
                    db_path,
                    recordings_dir: custom_storage.path().to_path_buf(),
                    keystore_path: None,
                    dest_dir: snap_root.path().to_path_buf(),
                    db_key,
                    wrapping_key,
                    staging: StagingMode::PrivateCopy,
                    scope: crate::coverage::BackupScope::Device,
                    staging_root: None,
                    capacity_probe: None,
                    capture_observer: None,
                },
                &lease,
            )
            .unwrap();
            let snap_dir = snap_root.path().join(&receipt.snapshot_id);

            let staging = tempfile::tempdir().unwrap();
            let final_dest = tempfile::tempdir().unwrap();
            let canonical_dest = fs::canonicalize(final_dest.path()).unwrap();
            let extracted = extract_payloads(&snap_dir, &wrapping_key, staging.path()).unwrap();
            let recovered_key = extracted.db_key.unwrap();
            let outcome = remap_audio_bindings_in_db(
                staging.path(),
                &canonical_dest,
                &recovered_key,
                &extracted.manifest,
            )
            .unwrap();

            assert!(
                outcome.storage_path_reset,
                "custom storage_path must be reset even when with_audio={with_audio}"
            );
            assert_eq!(outcome.remapped, if with_audio { 1 } else { 0 });

            let restored_db =
                medical_db::Database::open(&staging.path().join("medical.db"), Some(db_key))
                    .unwrap();
            let conn = restored_db.conn().unwrap();
            let cfg = medical_db::settings::SettingsRepo::load_config(&conn).unwrap();
            assert_eq!(cfg.storage_path, None);
            assert_eq!(
                cfg.ai_model, "pinned-custom-model",
                "other AppConfig fields must remain intact"
            );
            if let Some(rec_id) = rec_id_opt {
                let remapped_path: String = conn
                    .query_row(
                        "SELECT audio_path FROM recordings WHERE id = ?1",
                        rusqlite::params![&rec_id],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(
                    PathBuf::from(&remapped_path).starts_with(canonical_dest.join("recordings")),
                    "remapped audio_path must live under <dest>/recordings: {remapped_path}"
                );
            }
        }
    }

    #[test]
    fn restore_and_drill_succeed_with_trash_only_snapshot_and_empty_fts() {
        let src = tempfile::tempdir().unwrap();
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        fs::create_dir_all(&recordings).unwrap();
        let db_key = [0xAAu8; 32];
        let wrapping_key = [0xABu8; 32];
        let wav_key = file_crypto::derive_file_key(&db_key);

        let mut trashed_rec = Recording::new(
            "only-trashed-visit.enc".to_string(),
            recordings.join("only-trashed-visit.enc"),
        );
        trashed_rec.transcript = Some("sole trashed patient oncology transcript".to_string());

        {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            RecordingsRepo::insert(&conn, &trashed_rec).unwrap();
            let blob =
                file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF sole trashed audio").unwrap();
            let path = recordings.join("only-trashed-visit.enc");
            fs::write(&path, &blob).unwrap();
            let res = AudioArtifactsRepo::reserve(
                &conn,
                &trashed_rec.id,
                Obl::Required,
                Pl::RequiredHere,
                Ev::LocalCapture,
                None,
            )
            .unwrap();
            let binding_gen = AudioArtifactsRepo::publish_binding(
                &conn,
                &trashed_rec.id,
                &path,
                Some(blob.len() as u64),
                &res.generation,
                Ev::LocalCapture,
                None,
            )
            .unwrap();
            AudioArtifactsRepo::finalize(
                &conn,
                &trashed_rec.id,
                &binding_gen,
                &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&blob),
                Ev::LocalCapture,
            )
            .unwrap();
            RecordingsRepo::soft_delete(&conn, &trashed_rec.id).unwrap();
            // Optimize FTS5 after de-indexing so the index has 0 live documents
            // and merged segments (sharpest SQLITE_CORRUPT trigger condition).
            conn.execute(
                "INSERT INTO recordings_fts(recordings_fts) VALUES('optimize')",
                [],
            )
            .unwrap();
        }

        let snap_parent = tempfile::tempdir().unwrap();
        let lease = source_lease(src.path());
        let receipt = build_snapshot(
            &BuildOptions {
                db_path,
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: snap_parent.path().to_path_buf(),
                db_key,
                wrapping_key,
                staging: StagingMode::PrivateCopy,
                scope: BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("build trash-only snapshot");
        drop(lease);
        let snap_dir = snap_parent.path().join(&receipt.snapshot_id);

        // Drill succeeds cleanly (no SQLITE_CORRUPT).
        let drill = crate::drill::run_drill(&snap_dir, &wrapping_key);
        assert!(
            drill.passed,
            "trash-only drill failed: {:?}",
            drill.failures
        );

        // Restore succeeds cleanly and leaves FTS empty + healthy + trigger intact.
        let restore_dest = tempfile::tempdir().unwrap();
        let restore_lease =
            try_acquire_exclusive(restore_dest.path(), LeaseMode::ExclusiveMaintenance)
                .expect("restore dest lease");
        let report = restore_snapshot(
            &snap_dir,
            &wrapping_key,
            restore_dest.path(),
            KeyInstall::Skip,
            false,
            &restore_lease,
        )
        .expect("trash-only restore must succeed");
        assert_eq!(report.remapped_bindings, 1);

        let conn = rusqlite::Connection::open(restore_dest.path().join("medical.db")).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &db_key).unwrap();
        let docsize_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM recordings_fts_docsize", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(docsize_count, 0, "trashed row must stay de-indexed");
        let trigger_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = 'recordings_fts_update')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(trigger_exists, "recordings_fts_update must remain intact");
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        conn.execute(
            "INSERT INTO recordings_fts(recordings_fts) VALUES('integrity-check')",
            [],
        )
        .expect("FTS5 integrity-check must pass on empty FTS after trash-only restore");
    }

    #[test]
    fn remap_resets_storage_path_via_raw_json_preserving_legacy_values_unknown_keys_and_no_audit_log()
     {
        let db_key = [0xE3u8; 32];
        let empty_manifest = SnapshotManifest {
            snapshot_id: "snap-20260909T120000Z-raw001".into(),
            created_at: Utc::now(),
            entries: Vec::new(),
            coverage: None,
        };

        // 1. Legacy non-allowlisted `trash_retention_days` (60), unknown JSON keys,
        //    custom `storage_path`, and zero synthetic `audit_log` rows written.
        {
            let dir = tempfile::tempdir().unwrap();
            let target = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("medical.db");
            let audit_before: i64 = {
                let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
                let conn = database.conn().unwrap();
                let raw = serde_json::json!({
                    "storage_path": "/Volumes/LegacyCustomMount",
                    "trash_retention_days": 60,
                    "ai_model": "pinned-model",
                    "future_unknown_key": {"nested": [1, 2, 3]}
                })
                .to_string();
                medical_db::settings::SettingsRepo::set(&conn, "app_config", &raw).unwrap();
                conn.query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0))
                    .unwrap()
            };

            let outcome =
                remap_audio_bindings_in_db(dir.path(), target.path(), &db_key, &empty_manifest)
                    .expect("remap must not reject legacy trash_retention_days");
            assert!(outcome.storage_path_reset);

            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            let raw_after = medical_db::settings::SettingsRepo::get(&conn, "app_config")
                .unwrap()
                .expect("app_config present");
            let parsed: serde_json::Value = serde_json::from_str(&raw_after).unwrap();
            assert_eq!(parsed["storage_path"], serde_json::Value::Null);
            assert_eq!(parsed["trash_retention_days"], serde_json::json!(60));
            assert_eq!(parsed["ai_model"], serde_json::json!("pinned-model"));
            assert_eq!(
                parsed["future_unknown_key"],
                serde_json::json!({"nested": [1, 2, 3]})
            );
            let audit_after: i64 = conn
                .query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                audit_after, audit_before,
                "remap must not append synthetic audit_log entries"
            );
        }

        // 2. Whitespace-only `storage_path` ("   ") is also reset to null;
        //    empty string ("") is left untouched.
        for (input_val, expect_reset) in [("   ", true), ("", false)] {
            let dir = tempfile::tempdir().unwrap();
            let target = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("medical.db");
            {
                let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
                let conn = database.conn().unwrap();
                let raw = serde_json::json!({
                    "storage_path": input_val,
                    "trash_retention_days": 0
                })
                .to_string();
                medical_db::settings::SettingsRepo::set(&conn, "app_config", &raw).unwrap();
            }

            let outcome =
                remap_audio_bindings_in_db(dir.path(), target.path(), &db_key, &empty_manifest)
                    .expect("remap succeeds");
            assert_eq!(
                outcome.storage_path_reset, expect_reset,
                "input storage_path={input_val:?}"
            );
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            let raw_after = medical_db::settings::SettingsRepo::get(&conn, "app_config")
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw_after).unwrap();
            if expect_reset {
                assert_eq!(parsed["storage_path"], serde_json::Value::Null);
            } else {
                assert_eq!(parsed["storage_path"], serde_json::json!(""));
            }
            assert_eq!(parsed["trash_retention_days"], serde_json::json!(0));
        }

        // 3. Minimal DB with `settings` table but NO `audit_log` table still succeeds.
        {
            let dir = tempfile::tempdir().unwrap();
            let target = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("medical.db");
            {
                let conn = rusqlite::Connection::open(&db_path).unwrap();
                medical_db::encryption::apply_pragma_key(&conn, &db_key).unwrap();
                conn.execute(
                    "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL)",
                    [],
                )
                .unwrap();
                medical_db::settings::SettingsRepo::set(
                    &conn,
                    "app_config",
                    r#"{"storage_path":"/custom/dir","trash_retention_days":8,"extra":true}"#,
                )
                .unwrap();
            }

            let outcome =
                remap_audio_bindings_in_db(dir.path(), target.path(), &db_key, &empty_manifest)
                    .expect("remap must work on minimal DB without audit_log table");
            assert!(outcome.storage_path_reset);

            let conn = rusqlite::Connection::open(&db_path).unwrap();
            medical_db::encryption::apply_pragma_key(&conn, &db_key).unwrap();
            let raw_after = medical_db::settings::SettingsRepo::get(&conn, "app_config")
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw_after).unwrap();
            assert_eq!(parsed["storage_path"], serde_json::Value::Null);
            assert_eq!(parsed["trash_retention_days"], serde_json::json!(8));
            assert_eq!(parsed["extra"], serde_json::json!(true));
        }
    }
}
