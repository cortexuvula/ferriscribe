//! Automated restore drill (R4; exhaustive form since Stage03 B1b1):
//! a backup only counts if a restore from it has actually been tested.
//! `run_drill` restores a snapshot into a throwaway directory and
//! verifies what actually matters after a disk dies:
//!
//! 1. integrity — the snapshot's tag (FBTAG2 for v4, FBTAG1 for v2/v3)
//!    and per-file hashes verify, plus v4 coverage consistency;
//! 2. the restored SQLCipher DB opens with the escrow-recoverable key;
//! 3. **v4 exhaustive**: full `integrity_check` + `foreign_key_check`,
//!    deliberate FULL reads of every authoritative recordings payload
//!    column of every row (fail on SQLite errors, never unwrap_or
//!    counts), and decrypt+authenticate EVERY included audio whose
//!    expectation is read from the restored coverage map — not from the
//!    presence of arbitrary files. Structured counts distinguish
//!    hashes, authentication and full payload reads.
//!
//! v2/v3 snapshots keep the legacy checks and are reported
//! `LEGACY_UNQUALIFIED`: they can pass integrity, but they never carry
//! coverage and never qualify for protection.
//!
//! The outcome carries short status lines only — counts and errors, no
//! clinical content (PHI rule). Any failure sets `passed = false`; the
//! CLI turns that into a loud non-zero exit.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
use medical_security::{file_crypto, secure_fs};

use crate::BackupResult;
use crate::coverage::{RowDisposition, SnapshotCoverage};
use crate::snapshot;
use crate::snapshot::RestoredTreeVerification;

/// Hidden private (`0700`) directory under `data_dir` that holds restore-drill
/// scratch trees so PHI never touches shared OS temp directories (`/tmp` / `%TEMP%`).
///
/// The `.drill-` prefix matches app-boot `cleanup_stale_staging_dirs`, which
/// automatically removes unlocked stale `.drill-*` directories under `data_dir`.
pub const DRILL_SCRATCH_DIR_NAME: &str = ".drill-scratch";

/// Default staleness threshold for sweeping crash-abandoned drill scratch
/// directories inside `.drill-scratch` (matches app-boot 10-minute threshold).
pub const STALE_DRILL_SCRATCH_MAX_AGE: Duration = Duration::from_secs(600);

const STAGING_LOCK_FILE: &str = ".staging.lock";
const DRILL_SUBDIR_PREFIXES: &[&str] = &["ferriscribe-drill-", "ferriscribe-job-staging-"];

/// Open (or create) an owner-only lock file without following symlinks.
fn open_private_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing symlinked lock file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    }
}

/// Return `true` if `err` from opening `.staging.lock` is a transient race with
/// concurrent stale-directory removal (e.g. app-boot `cleanup_stale_staging_dirs`).
fn is_retryable_lock_open_err(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(
            err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        )
    }
    #[cfg(not(windows))]
    {
        err.kind() == std::io::ErrorKind::NotFound
    }
}

/// Verify that `lock_file` still refers to the live `lock_path` inside `root`
/// rather than an unlinked or replaced orphan inode left by a concurrent
/// `cleanup_stale_staging_dirs` removal.
fn lock_file_matches_path(lock_file: &std::fs::File, lock_path: &Path, root: &Path) -> bool {
    if !root.is_dir() {
        return false;
    }
    let Ok(path_meta) = std::fs::symlink_metadata(lock_path) else {
        return false;
    };
    if path_meta.file_type().is_symlink() || !path_meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(fd_meta) = lock_file.metadata() else {
            return false;
        };
        fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = lock_file;
        true
    }
}

/// Private `0700` scratch root (`<data_dir>/.drill-scratch`) held across a
/// backup job or CLI drill.
///
/// Acquires a shared OS flock on `<root>/.staging.lock` so app-boot stale
/// staging cleanup skips `.drill-scratch` while a live drill is active, while
/// crash-abandoned leftovers are swept both on app boot and by
/// [`sweep_stale_drill_scratch`] when no concurrent `DrillScratchRoot` holder
/// is active.
pub struct DrillScratchRoot {
    root: PathBuf,
    _lock: std::fs::File,
}

impl DrillScratchRoot {
    /// Ensure `<data_dir>/.drill-scratch` exists as a private `0700` non-symlink
    /// directory, acquire a shared liveness lock on `.staging.lock`, and (only
    /// when an exclusive probe confirms no concurrent `DrillScratchRoot` holder
    /// exists) sweep any stale unlocked child scratch directories left by prior
    /// crashes.
    pub fn prepare(data_dir: &Path) -> BackupResult<Self> {
        let root = data_dir.join(DRILL_SCRATCH_DIR_NAME);
        let mut last_err = None;
        for _ in 0..8 {
            secure_fs::ensure_private_dir(&root)?;
            let lock_path = root.join(STAGING_LOCK_FILE);
            let lock_file = match open_private_lock_file(&lock_path) {
                Ok(f) => f,
                Err(e) if is_retryable_lock_open_err(&e) => {
                    // Concurrent boot cleanup may have removed an aged empty
                    // `.drill-scratch` between ensure_private_dir and open; retry.
                    last_err = Some(e);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };

            // Probe for exclusive ownership before sweeping: running
            // `sweep_stale_drill_scratch` under a shared lock could delete a
            // concurrent backup/drill's live unlocked staging subdir during a
            // >10-minute pull or reassembly. Only sweep when no other
            // `DrillScratchRoot` holder exists, then transition to `lock_shared`
            // and verify the open fd still matches the live `.staging.lock` inode.
            match fs2::FileExt::try_lock_exclusive(&lock_file) {
                Ok(()) => {
                    if !lock_file_matches_path(&lock_file, &lock_path, &root) {
                        let _ = fs2::FileExt::unlock(&lock_file);
                        drop(lock_file);
                        continue;
                    }
                    let swept = sweep_stale_drill_scratch(&root, STALE_DRILL_SCRATCH_MAX_AGE);
                    if swept > 0 {
                        tracing::info!(count = swept, "swept stale drill scratch directories");
                    }
                    // On Windows, `LockFileEx` cannot downgrade an exclusive
                    // lock in place on the same handle without unlocking first.
                    #[cfg(windows)]
                    {
                        let _ = fs2::FileExt::unlock(&lock_file);
                    }
                    fs2::FileExt::lock_shared(&lock_file)?;
                }
                Err(_) => {
                    fs2::FileExt::lock_shared(&lock_file)?;
                }
            }

            if lock_file_matches_path(&lock_file, &lock_path, &root) {
                return Ok(Self {
                    root,
                    _lock: lock_file,
                });
            }
            let _ = fs2::FileExt::unlock(&lock_file);
            drop(lock_file);
        }
        Err(last_err
            .unwrap_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "drill scratch root vanished during preparation",
                )
            })
            .into())
    }

    pub fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for DrillScratchRoot {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self._lock);
    }
}

/// Remove unlocked crash-abandoned drill/staging subdirectories inside
/// `scratch_root` whose newest modification time is at least `max_age` old.
///
/// Refuses symlinks and skips any directory whose `.ferriscribe.lock` lease is
/// currently held by a live drill (regardless of age). Returns the number of
/// directories removed (count only — zero PHI).
pub fn sweep_stale_drill_scratch(scratch_root: &Path, max_age: Duration) -> usize {
    let Ok(root_meta) = std::fs::symlink_metadata(scratch_root) else {
        return 0;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(scratch_root) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut swept = 0usize;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !DRILL_SUBDIR_PREFIXES
            .iter()
            .any(|prefix| name_str.starts_with(prefix))
        {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }

        // Check `.ferriscribe.lock` liveness: `run_drill_with_scratch_root`
        // holds an exclusive lease on each scratch dir for the drill's lifetime.
        let owner_lock = path.join(medical_db::ownership::LOCK_FILE_NAME);
        if let Ok(lock_meta) = std::fs::symlink_metadata(&owner_lock) {
            if lock_meta.file_type().is_symlink() {
                continue;
            }
            let Ok(lock_file) = open_private_lock_file(&owner_lock) else {
                continue;
            };
            match fs2::FileExt::try_lock_exclusive(&lock_file) {
                Ok(()) => {
                    let _ = fs2::FileExt::unlock(&lock_file);
                }
                Err(_) => {
                    // Actively locked by a live drill — never delete.
                    continue;
                }
            }
        }

        let is_stale = newest_entry_mtime(&path, &meta)
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= max_age);
        if is_stale && std::fs::remove_dir_all(&path).is_ok() {
            swept += 1;
        }
    }
    swept
}

fn newest_entry_mtime(dir: &Path, dir_meta: &std::fs::Metadata) -> Option<SystemTime> {
    let mut newest = dir_meta.modified().ok();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(children) = std::fs::read_dir(&current) else {
            continue;
        };
        for child in children.flatten() {
            let child_path = child.path();
            let Ok(child_meta) = std::fs::symlink_metadata(&child_path) else {
                continue;
            };
            if let Ok(mtime) = child_meta.modified() {
                newest = Some(match newest {
                    Some(prev) if prev >= mtime => prev,
                    _ => mtime,
                });
            }
            if !child_meta.file_type().is_symlink() && child_meta.is_dir() {
                stack.push(child_path);
            }
        }
    }
    newest
}

/// Result of a drill run. `checks`/`failures` are human-facing lines that
/// never contain PHI.
#[derive(Debug, Clone)]
pub struct DrillOutcome {
    pub passed: bool,
    pub snapshot_id: String,
    pub checks: Vec<String>,
    pub failures: Vec<String>,
    /// Coverage qualification label: "DEVICE" / "LIBRARY" when the
    /// snapshot's scope qualified, "DB_ONLY_LIMITED" for the limited
    /// scope, "LEGACY_UNQUALIFIED" for v2/v3, or "UNQUALIFIED(<scope>)"
    /// when a v4 snapshot's own coverage does not qualify.
    pub qualification: String,
    /// Structured counts (v4; zeros on legacy).
    pub counts: DrillCounts,
}

/// Structured drill counts — hashes, authentication, full payload reads
/// and intentional scope exclusions are distinguished, never conflated.
/// (Serde derives are additive, Stage06 B2b1: the verifier's private
/// evidence binds the ACTUAL counts.)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrillCounts {
    /// Recording rows whose every authoritative column was fully read.
    pub db_rows_fully_read: u64,
    /// Text bytes materialized from those reads (proves full-page
    /// reads, not count-only sampling).
    pub db_payload_bytes_read: u64,
    /// Audio plaintext bytes deliberately read during authentication.
    pub audio_plaintext_bytes_read: u64,
    /// Included audio files fully AEAD-decrypted (v4 expectations).
    pub audio_authenticated: u64,
    /// Audio files the coverage map REQUIRED (captured disposition).
    pub audio_expected: u64,
    /// Rows intentionally excluded by scope (remote/pending/missing/
    /// unknown), from the coverage summary.
    pub scope_excluded_rows: u64,
}

/// Test-only deterministic seams for the exhaustive drill. Production
/// code always uses [`DrillHooks::none`].
#[derive(Default)]
pub(crate) struct DrillHooks {
    /// Synthetic SQLite failure seam: after restore, truncate N bytes
    /// from the tail of the restored `medical.db` BEFORE the DB checks —
    /// reaching the intended full-read/integrity failure deterministically
    /// where a raw page fixture setup would not.
    pub(crate) truncate_restored_db_tail: Option<u64>,
}

impl DrillHooks {
    pub(crate) fn none() -> Self {
        Self::default()
    }
}

/// Test-only convenience wrapper that stages restore scratch in the ambient
/// OS temp dir. Production callers MUST use [`run_drill_with_scratch_root`]
/// with a private `0700` directory (e.g. [`DrillScratchRoot::prepare`]) so
/// restored PHI can never linger in shared `/tmp` or `%TEMP%`.
#[cfg(test)]
pub fn run_drill(snapshot_dir: &Path, wrapping_key: &[u8; 32]) -> DrillOutcome {
    run_drill_with_hooks(snapshot_dir, wrapping_key, DrillHooks::none())
}

/// Run the drill with an EXPLICIT private scratch root: restore scratch NEVER
/// resolves from the ambient default temp/home. A unique mode-0700 directory
/// is created below `scratch_root` (which must already exist, not be a
/// symlink, and be private to the caller) and removed on exit/failure.
pub fn run_drill_with_scratch_root(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    scratch_root: &Path,
) -> DrillOutcome {
    run_drill_with_scratch(snapshot_dir, wrapping_key, DrillHooks::none(), scratch_root)
}

#[cfg(test)]
pub(crate) fn run_drill_with_hooks(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    hooks: DrillHooks,
) -> DrillOutcome {
    let root = std::env::temp_dir();
    run_drill_with_scratch(snapshot_dir, wrapping_key, hooks, &root)
}

fn run_drill_with_scratch(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    hooks: DrillHooks,
    scratch_root: &Path,
) -> DrillOutcome {
    let mut checks: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    if std::fs::symlink_metadata(scratch_root)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        failures.push("drill scratch root must not be a symlink".into());
        return failed(snapshot_dir, checks, failures);
    }

    // 1. Integrity + authenticity (R5) + v4 coverage consistency.
    let (summary, manifest) =
        match snapshot::verify_snapshot_authenticated(snapshot_dir, wrapping_key) {
            Ok((s, m)) => {
                checks.push(format!(
                    "integrity OK: {} payload files, {} bytes, tag verified",
                    s.files_checked, s.total_bytes
                ));
                (s, m)
            }
            Err(e) => {
                failures.push(format!("verification failed: {e}"));
                return failed(snapshot_dir, checks, failures);
            }
        };
    let snapshot_id = summary.receipt.snapshot_id.clone();
    let is_v4 = summary.receipt.version == snapshot::SNAPSHOT_VERSION;

    // 2. Restore into a throwaway directory (R6 path, exercised for
    // real). KeyInstall::Skip — the drill runs on the LIVE machine and
    // must never touch the operator's real keychain (zero key-store
    // reads/writes, even when the live ring is empty or differs).
    let scratch = drill_scratch_dir_under(scratch_root, &snapshot_id);
    // RAII cleanup guard declared BEFORE `_scratch_lease` so that on any
    // early return (including lease acquisition failure), the lease drops
    // first and the scratch directory is unconditionally removed.
    struct ScratchGuard(PathBuf);
    impl Drop for ScratchGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _scratch_guard = ScratchGuard(scratch.clone());
    // D1/Q6: the shared restore API consumes an exclusive proof. The
    // drill is a closed-app context operating on its own private scratch,
    // so it acquires exclusive maintenance on the scratch root itself.
    let _scratch_lease = match try_acquire_exclusive(&scratch, LeaseMode::ExclusiveMaintenance) {
        Ok(lease) => lease,
        Err(e) => {
            failures.push(format!("cannot acquire scratch lease: {e}"));
            return failed(snapshot_dir, checks, failures);
        }
    };
    let report = match snapshot::restore_snapshot(
        snapshot_dir,
        wrapping_key,
        &scratch,
        snapshot::KeyInstall::Skip,
        // The scratch dir is freshly made — the non-empty guard is a
        // no-op here, but keep it enforced: a scratch dir with leftovers
        // would mean a drill bug worth failing on.
        false,
        &_scratch_lease,
    ) {
        Ok(r) => r,
        Err(e) => {
            failures.push(format!("restore failed: {e}"));
            return DrillOutcome {
                passed: false,
                snapshot_id,
                checks,
                failures,
                qualification: "RESTORE_FAILED".into(),
                counts: DrillCounts::default(),
            };
        }
    };
    if !report.db_key_recovered {
        failures.push("restored snapshot did not yield the DB key".into());
    } else {
        checks.push("restore OK: DB key recovered from escrow material".into());
    }
    if is_v4 && let Some(n) = hooks.truncate_restored_db_tail {
        let db = scratch.join("medical.db");
        let len = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
        let target = len.saturating_sub(n).max(1);
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&db) {
            let _ = f.set_len(target);
        }
    }

    let mut _db_key = report.db_key;
    let _restored_db = scratch.join("medical.db");

    // Synthetic hook: truncate the restored DB after restore but before
    // verification, to test that corruption past the copy is caught.
    let mut verification = report.tree_verification;
    if is_v4 && let Some(n) = hooks.truncate_restored_db_tail {
        let db = scratch.join("medical.db");
        let len = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
        let target = len.saturating_sub(n).max(1);
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&db) {
            let _ = f.set_len(target);
        }
        // Re-verify after the truncation so the synthetic corruption is
        // detected by the verifier.
        verification =
            snapshot::verify_restored_tree(&scratch, wrapping_key, *_db_key, &manifest, &summary);
    }

    // 3. Use the restored-tree verification (from the report when no hooks
    //    modified the restored tree, or from the re-run after synthetic
    //    truncation when hooks are active).
    let verification: &RestoredTreeVerification = &verification;
    checks.extend_from_slice(&verification.checks);
    failures.extend_from_slice(&verification.failures);
    let counts = DrillCounts {
        db_rows_fully_read: verification.rows_fully_read,
        db_payload_bytes_read: verification.payload_bytes_read,
        audio_plaintext_bytes_read: verification.audio_bytes_read,
        audio_authenticated: verification.audio_authenticated,
        audio_expected: verification.audio_expected,
        scope_excluded_rows: if let Some(coverage) = manifest.coverage.as_ref() {
            let s = &coverage.summary;
            s.excluded_remote + s.pending + s.missing_required + s.unknown
        } else {
            0u64
        },
    };

    // Coverage qualification: if the restored-tree verification labelled
    // this snapshot UNQUALIFIED (missing_required > 0, unknown > 0, or
    // device_qualifies() false), the drill must reflect that as a failure.
    // DB_ONLY_LIMITED is a valid limited state that does NOT fail the drill
    // — the snapshot restores correctly, it just can't promote to anchor.
    let qualification = verification.qualification.clone();
    if qualification.starts_with("UNQUALIFIED") {
        failures.push(format!("coverage not qualified: {qualification}"));
    }

    drop(_scratch_lease);
    drop(_scratch_guard);
    let passed = failures.is_empty();
    if !passed {
        failures.insert(0, "DRILL FAILED — this backup cannot be restored".into());
    }
    DrillOutcome {
        passed,
        snapshot_id,
        checks,
        failures,
        qualification,
        counts,
    }
}

/// The v4 exhaustive pass: full structural checks, deliberate full reads
/// of every authoritative column of every row, and AEAD verification of
/// every captured audio expectation.
#[expect(dead_code)]
#[allow(clippy::too_many_lines)]
fn drill_v4_exhaustive(
    restored_db: &Path,
    db_key: [u8; 32],
    coverage: &SnapshotCoverage,
    scratch: &Path,
    checks: &mut Vec<String>,
    failures: &mut Vec<String>,
    counts: &mut DrillCounts,
) {
    // Open the restored copy WITHOUT migrating it, key applied.
    let conn = match rusqlite::Connection::open(restored_db) {
        Ok(c) => c,
        Err(e) => {
            failures.push(format!("cannot open restored DB: {e}"));
            return;
        }
    };
    if let Err(e) = medical_db::encryption::apply_pragma_key(&conn, &db_key) {
        failures.push(format!("restored DB rejected the recovered key: {e}"));
        return;
    }

    // Structural: full integrity_check must report ok, and no foreign
    // key violations. Fail on SQLite errors, not on count samples.
    match conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)) {
        Ok(result) if result == "ok" => {
            checks.push("integrity_check: ok".into());
        }
        Ok(other) => failures.push(format!("integrity_check FAILED: {other}")),
        Err(e) => failures.push(format!("integrity_check errored: {e}")),
    }
    let fk_violations: Result<i64, _> =
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        });
    match fk_violations {
        Ok(0) => checks.push("foreign_key_check: clean".into()),
        Ok(n) => failures.push(format!("foreign_key_check: {n} violation(s)")),
        Err(e) => failures.push(format!("foreign_key_check errored: {e}")),
    }

    // Deliberate FULL reads of every authoritative recordings payload
    // column of EVERY row (history tail included). Any SQLite error is
    // a drill failure — a sampled/count-only pass cannot qualify.
    let mut fully_read = 0u64;
    let mut db_text_bytes = 0u64;
    let read_result: BackupResult<()> = (|| {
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
                // Materialize each value fully (forces the actual page
                // reads; a count-only query would never touch them).
                // `Value` accepts every column type (TEXT/REAL/INTEGER/
                // NULL/BLOB) — typed getters would error on schema
                // variety, which is NOT corruption.
                let val: rusqlite::types::Value = row.get(col)?;
                if let rusqlite::types::Value::Text(t) = val {
                    db_text_bytes += t.len() as u64;
                }
            }
            fully_read += 1;
        }
        Ok(())
    })();
    match read_result {
        Ok(()) => checks.push(format!(
            "full payload read OK: {fully_read} recording row(s), every authoritative column",
        )),
        Err(e) => failures.push(format!(
            "full payload read FAILED (corruption beyond counts/samples): {e}"
        )),
    }
    counts.db_rows_fully_read = fully_read;
    counts.db_payload_bytes_read = db_text_bytes;

    // Expected audio coverage read from the RESTORED coverage map.
    let wav_key = file_crypto::derive_file_key(&db_key);
    let mut authenticated = 0u64;
    let mut expected = 0u64;
    for entry in &coverage.entries {
        if entry.disposition != RowDisposition::Captured.as_wire() {
            continue;
        }
        expected += 1;
        let Some(restored_rel) = entry.restored_path.as_deref() else {
            failures.push("captured coverage entry lacks a restored path".into());
            continue;
        };
        let path = scratch.join(restored_rel);
        if !path.is_file() {
            failures.push(format!(
                "required restored audio missing for row {}",
                snapshot::safe_recording_id_prefix(&entry.recording_uuid)
            ));
            continue;
        }
        match fs_read_and_decrypt(&path, &wav_key) {
            Ok(len) => {
                counts.audio_plaintext_bytes_read += len as u64;
                authenticated += 1;
            }
            Err(e) => failures.push(format!(
                "restored audio for row {} failed AEAD authentication: {e}",
                snapshot::safe_recording_id_prefix(&entry.recording_uuid)
            )),
        }
    }
    counts.audio_expected = expected;
    counts.audio_authenticated = authenticated;
    if expected > 0 {
        checks.push(format!(
            "audio coverage: {authenticated}/{expected} captured file(s) fully decrypted + authenticated",
        ));
    }

    // Restored rows must match the coverage boundary exactly.
    let row_count = coverage.entries.len() as u64;
    if fully_read != row_count {
        failures.push(format!(
            "row count mismatch: coverage covers {row_count} row(s), full read saw {fully_read}",
        ));
    }
}

#[expect(dead_code)]
fn fs_read_and_decrypt(path: &Path, key: &[u8; 32]) -> BackupResult<usize> {
    let bytes = std::fs::read(path)?;
    let plain = file_crypto::decrypt_bytes_with_key(key, &bytes)?;
    Ok(plain.len())
}

fn failed(dir: &Path, checks: Vec<String>, failures: Vec<String>) -> DrillOutcome {
    // Best-effort snapshot id from the directory name for the report.
    let id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut failures = failures;
    failures.insert(0, "DRILL FAILED — this backup cannot be restored".into());
    DrillOutcome {
        passed: false,
        snapshot_id: id,
        checks,
        failures,
        qualification: "VERIFICATION_FAILED".into(),
        counts: DrillCounts::default(),
    }
}

#[cfg(test)]
fn drill_scratch_dir(snapshot_id: &str) -> PathBuf {
    drill_scratch_dir_under(&std::env::temp_dir(), snapshot_id)
}

/// Unique mode-0700 scratch dir BELOW an explicit private root — never
/// resolved from the ambient default temp/home.
fn drill_scratch_dir_under(root: &Path, snapshot_id: &str) -> PathBuf {
    let dir = root.join(format!(
        "ferriscribe-drill-{snapshot_id}-{}",
        Uuid::new_v4().simple()
    ));
    let _ = secure_fs::ensure_private_dir(&dir);
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{BuildOptions, StagingMode, build_snapshot};
    use medical_core::types::recording::Recording;
    use medical_db::recordings::RecordingsRepo;

    fn fixture(
        dir: &std::path::Path,
        db_key: [u8; 32],
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let db_path = dir.join("medical.db");
        let database = medical_db::Database::open(&db_path, Some(db_key)).expect("db");
        {
            let conn = database.conn().expect("conn");
            for i in 0..2 {
                RecordingsRepo::insert(
                    &conn,
                    &Recording::new(format!("r{i}.enc"), dir.join(format!("r{i}.enc"))),
                )
                .expect("insert");
            }
        }
        drop(database);
        let recordings = dir.join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = file_crypto::derive_file_key(&db_key);
        let blob =
            file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF patient audio PHI").unwrap();
        std::fs::write(recordings.join("r0.enc"), blob).unwrap();
        (db_path, recordings)
    }

    fn opts(
        dest: &std::path::Path,
        db_key: [u8; 32],
        wrapping: [u8; 32],
        recordings: std::path::PathBuf,
        db_path: std::path::PathBuf,
    ) -> BuildOptions {
        BuildOptions {
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            dest_dir: dest.to_path_buf(),
            db_key,
            wrapping_key: wrapping,
            staging: StagingMode::Hardlink,
            scope: crate::coverage::BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        }
    }

    #[test]
    fn drill_passes_on_healthy_snapshot() {
        let src = tempfile::tempdir().unwrap();
        let db_key = [0x7Cu8; 32];
        let wrapping = [0x8Du8; 32];
        let (db_path, recordings) = fixture(src.path(), db_key);
        let dest = tempfile::tempdir().unwrap();
        let lease =
            medical_db::ownership::try_acquire_shared(src.path()).expect("fixture source lease");
        let receipt = build_snapshot(
            &opts(dest.path(), db_key, wrapping, recordings, db_path),
            &lease,
        )
        .expect("build");

        let outcome = run_drill(&dest.path().join(&receipt.snapshot_id), &wrapping);
        assert!(outcome.passed, "failures: {:?}", outcome.failures);
        assert!(outcome.checks.iter().any(|c| c.contains("record count OK")));
        assert!(outcome.checks.iter().any(|c| c.contains("decrypts OK")));
        assert_eq!(outcome.qualification, "LEGACY_UNQUALIFIED");
    }

    #[test]
    fn drill_fails_on_deliberate_corruption() {
        // The acceptance-criteria corruption injection: flip one payload
        // byte and the drill must fail LOUDLY.
        let src = tempfile::tempdir().unwrap();
        let db_key = [0x9Eu8; 32];
        let wrapping = [0xAFu8; 32];
        let (db_path, recordings) = fixture(src.path(), db_key);
        let dest = tempfile::tempdir().unwrap();
        let lease =
            medical_db::ownership::try_acquire_shared(src.path()).expect("fixture source lease");
        let receipt = build_snapshot(
            &opts(dest.path(), db_key, wrapping, recordings, db_path),
            &lease,
        )
        .expect("build");
        let dir = dest.path().join(&receipt.snapshot_id);

        let payload = {
            let mut names: Vec<_> = std::fs::read_dir(dir.join("payload"))
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            names.sort();
            names[0].clone()
        };
        let mut bytes = std::fs::read(&payload).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        std::fs::write(&payload, bytes).unwrap();

        let outcome = run_drill(&dir, &wrapping);
        assert!(!outcome.passed);
        assert!(outcome.failures[0].contains("DRILL FAILED"));
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("verification failed"))
        );
    }

    #[test]
    #[cfg(unix)]
    fn drill_scratch_dir_is_0700_and_cleaned_up_on_lease_failure() {
        use std::os::unix::fs::PermissionsExt;
        let d = drill_scratch_dir("snap-perm-test");
        let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(mode, 0o700, "drill_scratch_dir must be owner-only 0700");

        // Build a healthy snapshot, then point scratch_root at a read-only dir
        // so lease acquisition fails and verify no scratch dir is left behind.
        let src = tempfile::tempdir().unwrap();
        let db_key = [0x6Bu8; 32];
        let wrapping = [0x7Au8; 32];
        let (db_path, recordings) = fixture(src.path(), db_key);
        let dest = tempfile::tempdir().unwrap();
        let lease =
            medical_db::ownership::try_acquire_shared(src.path()).expect("fixture source lease");
        let receipt = build_snapshot(
            &opts(dest.path(), db_key, wrapping, recordings, db_path),
            &lease,
        )
        .expect("build");
        let ro_root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(ro_root.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let outcome = run_drill_with_scratch_root(
            &dest.path().join(&receipt.snapshot_id),
            &wrapping,
            ro_root.path(),
        );
        std::fs::set_permissions(ro_root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!outcome.passed);
        assert!(
            std::fs::read_dir(ro_root.path()).unwrap().next().is_none(),
            "failed drill must not leak scratch dirs"
        );
    }

    #[test]
    fn p2_11_drill_reuses_authenticated_manifest_with_truncation_hook() {
        // Exercises both the truncation-hook path and the main post-restore
        // summary path without any secondary load_manifest().expect() call.
        let src = tempfile::tempdir().unwrap();
        let db_key = [0x6Cu8; 32];
        let wrapping = [0x7Bu8; 32];
        let (db_path, recordings) = fixture(src.path(), db_key);
        let dest = tempfile::tempdir().unwrap();
        let lease =
            medical_db::ownership::try_acquire_shared(src.path()).expect("fixture source lease");
        let mut build_opts = opts(dest.path(), db_key, wrapping, recordings, db_path);
        build_opts.staging = StagingMode::PrivateCopy;
        build_opts.scope = crate::coverage::BackupScope::DbOnly;
        let receipt = build_snapshot(&build_opts, &lease).expect("build");
        let snap_dir = dest.path().join(&receipt.snapshot_id);
        let outcome = run_drill_with_hooks(
            &snap_dir,
            &wrapping,
            DrillHooks {
                truncate_restored_db_tail: Some(512),
            },
        );
        assert!(!outcome.passed, "truncated DB must fail drill cleanly");
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("integrity_check") || f.contains("full payload read")),
            "expected DB integrity/read failure after truncation, got: {:?}",
            outcome.failures
        );
    }

    #[test]
    fn drill_scratch_root_stages_inside_private_data_dir_not_temp_dir() {
        let data = tempfile::tempdir().unwrap();
        let scratch = DrillScratchRoot::prepare(data.path()).expect("prepare drill scratch root");
        assert_eq!(scratch.path(), data.path().join(DRILL_SCRATCH_DIR_NAME));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(scratch.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, ".drill-scratch must be owner-only 0700");
        }

        // While DrillScratchRoot is held, `.staging.lock` must be shared-locked so
        // app-boot `cleanup_stale_staging_dirs`'s exclusive try_lock skips it.
        let lock_path = scratch.path().join(STAGING_LOCK_FILE);
        assert!(lock_path.is_file(), ".staging.lock must exist");
        {
            let probe = open_private_lock_file(&lock_path).unwrap();
            assert!(
                fs2::FileExt::try_lock_exclusive(&probe).is_err(),
                "exclusive lock must contend while DrillScratchRoot is held"
            );
        }

        // Subdir created by drill_scratch_dir_under lands inside `.drill-scratch`
        // (never ambient std::env::temp_dir() directly) and has 0700 mode.
        let sub = drill_scratch_dir_under(scratch.path(), "snap-private-check");
        assert_eq!(sub.parent(), Some(scratch.path()));
        assert_ne!(sub.parent(), Some(std::env::temp_dir().as_path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&sub).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "per-run drill scratch dir must be 0700");
        }
        let _ = std::fs::remove_dir_all(&sub);

        // Run a full restore drill under the private root and verify it succeeds
        // and leaves neither private scratch residue nor ambient /tmp dirs.
        let src = tempfile::tempdir().unwrap();
        let db_key = [0x6Du8; 32];
        let wrapping = [0x7Cu8; 32];
        let (db_path, recordings) = fixture(src.path(), db_key);
        let dest = tempfile::tempdir().unwrap();
        let lease =
            medical_db::ownership::try_acquire_shared(src.path()).expect("fixture source lease");
        let receipt = build_snapshot(
            &opts(dest.path(), db_key, wrapping, recordings, db_path),
            &lease,
        )
        .expect("build");
        let snap_dir = dest.path().join(&receipt.snapshot_id);
        let outcome = run_drill_with_scratch_root(&snap_dir, &wrapping, scratch.path());
        assert!(outcome.passed, "failures: {:?}", outcome.failures);

        let private_leftovers: Vec<_> = std::fs::read_dir(scratch.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("ferriscribe-drill-")
            })
            .collect();
        assert!(
            private_leftovers.is_empty(),
            "completed drill must remove its scratch dir: {private_leftovers:?}"
        );

        let temp_prefix = format!("ferriscribe-drill-{}-", receipt.snapshot_id);
        let temp_leaks: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&temp_prefix))
            .collect();
        assert!(
            temp_leaks.is_empty(),
            "run_drill_with_scratch_root must never stage in std::env::temp_dir(): {temp_leaks:?}"
        );

        // Dropping DrillScratchRoot releases `.staging.lock` so app-boot cleanup
        // can reclaim an aged `.drill-scratch`.
        drop(scratch);
        let probe = open_private_lock_file(&lock_path).unwrap();
        fs2::FileExt::try_lock_exclusive(&probe)
            .expect("exclusive lock must succeed once DrillScratchRoot drops");
        let _ = fs2::FileExt::unlock(&probe);
    }

    #[test]
    fn sweep_stale_drill_scratch_cleans_abandoned_and_keeps_live_or_fresh() {
        let data = tempfile::tempdir().unwrap();
        let scratch_root = data.path().join(DRILL_SCRATCH_DIR_NAME);
        secure_fs::ensure_private_dir(&scratch_root).unwrap();

        let old_time = SystemTime::now() - Duration::from_secs(3600);
        let old_times = std::fs::FileTimes::new().set_modified(old_time);

        // 1. Crashed drill dir with restored DB inside, aged > 10m -> MUST be swept.
        let crashed_drill = scratch_root.join("ferriscribe-drill-snap-old-1");
        std::fs::create_dir_all(&crashed_drill).unwrap();
        let crashed_db = crashed_drill.join("medical.db");
        std::fs::write(&crashed_db, b"crashed-restored-db").unwrap();
        std::fs::set_times(&crashed_db, old_times).unwrap();
        std::fs::set_times(&crashed_drill, old_times).unwrap();

        // 2. Crashed job staging dir, aged > 10m -> MUST be swept.
        let crashed_staging = scratch_root.join("ferriscribe-job-staging-old-2");
        std::fs::create_dir_all(&crashed_staging).unwrap();
        std::fs::set_times(&crashed_staging, old_times).unwrap();

        // 3. Live drill holding `.ferriscribe.lock`, even aged > 10m -> MUST survive.
        let live_drill = scratch_root.join("ferriscribe-drill-live-3");
        std::fs::create_dir_all(&live_drill).unwrap();
        let _live_lease = try_acquire_exclusive(&live_drill, LeaseMode::ExclusiveMaintenance)
            .expect("live drill lease");
        let live_lock = live_drill.join(medical_db::ownership::LOCK_FILE_NAME);
        std::fs::set_times(&live_lock, old_times).unwrap();
        std::fs::set_times(&live_drill, old_times).unwrap();

        // 4. Fresh unlocked drill dir (mtime = now) -> MUST survive.
        let fresh_drill = scratch_root.join("ferriscribe-drill-fresh-4");
        std::fs::create_dir_all(&fresh_drill).unwrap();

        // 5. Unrelated directory aged > 10m -> MUST survive.
        let unrelated = scratch_root.join("keep-me");
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::set_times(&unrelated, old_times).unwrap();

        // 6. Symlink with drill prefix -> MUST NOT be followed; target survives.
        #[cfg(unix)]
        let symlink_target = {
            let outside = tempfile::tempdir().unwrap();
            let target_file = outside.path().join("sentinel");
            std::fs::write(&target_file, b"do-not-delete").unwrap();
            let link = scratch_root.join("ferriscribe-drill-symlink");
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            (outside, target_file)
        };

        // DrillScratchRoot::prepare triggers sweep_stale_drill_scratch automatically.
        let _root = DrillScratchRoot::prepare(data.path()).expect("prepare sweeps stale dirs");

        assert!(
            !crashed_drill.exists(),
            "stale unlocked drill dir must be swept"
        );
        assert!(
            !crashed_staging.exists(),
            "stale unlocked job staging dir must be swept"
        );
        assert!(
            live_drill.exists(),
            "actively locked drill dir must survive sweep regardless of age"
        );
        assert!(fresh_drill.exists(), "fresh drill dir must survive sweep");
        assert!(unrelated.exists(), "unrelated dir must survive sweep");

        #[cfg(unix)]
        {
            assert!(
                symlink_target.1.exists(),
                "symlink target outside scratch root must never be deleted"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn drill_scratch_rejects_symlinked_root() {
        let data = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), data.path().join(DRILL_SCRATCH_DIR_NAME))
            .unwrap();

        let err = DrillScratchRoot::prepare(data.path())
            .err()
            .expect("symlinked .drill-scratch must be refused");
        assert!(
            err.to_string().contains("symlink"),
            "expected symlink refusal error, got: {err}"
        );

        // run_drill_with_scratch_root also refuses a symlinked scratch_root directly.
        let outcome = run_drill_with_scratch_root(
            data.path(),
            &[0x11u8; 32],
            &data.path().join(DRILL_SCRATCH_DIR_NAME),
        );
        assert!(!outcome.passed);
        assert!(
            outcome.failures.iter().any(|f| f.contains("symlink")),
            "expected symlink refusal failure, got: {:?}",
            outcome.failures
        );
    }

    #[test]
    fn concurrent_prepare_preserves_live_unlocked_staging_dirs_until_sole_holder() {
        let data = tempfile::tempdir().unwrap();
        let first = DrillScratchRoot::prepare(data.path()).expect("first prepare");

        let old_time = SystemTime::now() - Duration::from_secs(3600);
        let old_times = std::fs::FileTimes::new().set_modified(old_time);

        // Simulate long (>10 min) unlocked staging subdirs created by `job.rs`
        // and `cmd_drill` (`--store-dir` / `--url`) while `first` is active.
        let job_staging = first.path().join("ferriscribe-job-staging-live-1");
        let store_staging = first.path().join("ferriscribe-drill-store-live-2");
        let pull_staging = first.path().join("ferriscribe-drill-pull-live-3");
        for dir in [&job_staging, &store_staging, &pull_staging] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::set_times(dir, old_times).unwrap();
        }

        // A concurrent DrillScratchRoot::prepare MUST NOT sweep while `first`
        // holds the shared `.staging.lock`.
        let second = DrillScratchRoot::prepare(data.path()).expect("concurrent prepare");
        for dir in [&job_staging, &store_staging, &pull_staging] {
            assert!(
                dir.exists(),
                "concurrent prepare must not delete live staging dir {}",
                dir.display()
            );
        }

        // Once both holders drop (e.g. after a crash leaving those dirs behind),
        // the next sole DrillScratchRoot::prepare acquires the exclusive probe
        // and sweeps all three aged leftovers.
        drop(second);
        drop(first);
        let _third = DrillScratchRoot::prepare(data.path()).expect("sole prepare sweeps");
        for dir in [&job_staging, &store_staging, &pull_staging] {
            assert!(
                !dir.exists(),
                "sole prepare must sweep abandoned staging dir {}",
                dir.display()
            );
        }
    }

    #[test]
    fn newest_entry_mtime_recurses_into_deep_nested_staging_writes() {
        let data = tempfile::tempdir().unwrap();
        let scratch_root = data.path().join(DRILL_SCRATCH_DIR_NAME);
        secure_fs::ensure_private_dir(&scratch_root).unwrap();

        let old_time = SystemTime::now() - Duration::from_secs(3600);
        let old_times = std::fs::FileTimes::new().set_modified(old_time);

        // Depth 0 -> 1 -> 2 -> 3 (`<staging>/.tmp-assemble-1/payload/blob.bin`).
        let staging = scratch_root.join("ferriscribe-drill-pull-deep");
        let assemble = staging.join(".tmp-assemble-1");
        let payload = assemble.join("payload");
        std::fs::create_dir_all(&payload).unwrap();
        let blob = payload.join("blob.bin");
        std::fs::write(&blob, b"fresh-deep-write").unwrap();

        // Age depth 0, 1, 2 while keeping depth-3 `blob.bin` fresh.
        std::fs::set_times(&payload, old_times).unwrap();
        std::fs::set_times(&assemble, old_times).unwrap();
        std::fs::set_times(&staging, old_times).unwrap();

        assert_eq!(
            sweep_stale_drill_scratch(&scratch_root, STALE_DRILL_SCRATCH_MAX_AGE),
            0,
            "fresh depth-3 write must protect staging dir from sweep"
        );
        assert!(staging.exists());

        // Age depth-3 file too -> now genuinely stale and swept.
        std::fs::set_times(&blob, old_times).unwrap();
        std::fs::set_times(&payload, old_times).unwrap();
        std::fs::set_times(&assemble, old_times).unwrap();
        std::fs::set_times(&staging, old_times).unwrap();
        assert_eq!(
            sweep_stale_drill_scratch(&scratch_root, STALE_DRILL_SCRATCH_MAX_AGE),
            1,
            "fully aged nested staging dir must be swept"
        );
        assert!(!staging.exists());
    }

    #[test]
    #[cfg(unix)]
    fn lock_file_matches_path_detects_unlinked_or_replaced_inode() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join(DRILL_SCRATCH_DIR_NAME);
        secure_fs::ensure_private_dir(&root).unwrap();
        let lock_path = root.join(STAGING_LOCK_FILE);

        let old_fd = open_private_lock_file(&lock_path).unwrap();
        assert!(lock_file_matches_path(&old_fd, &lock_path, &root));

        // Simulate concurrent boot cleanup deleting `.drill-scratch` and another
        // process recreating it with a fresh `.staging.lock` inode.
        std::fs::remove_dir_all(&root).unwrap();
        assert!(
            !lock_file_matches_path(&old_fd, &lock_path, &root),
            "unlinked root/lock must fail inode match"
        );

        secure_fs::ensure_private_dir(&root).unwrap();
        let new_fd = open_private_lock_file(&lock_path).unwrap();
        assert!(
            !lock_file_matches_path(&old_fd, &lock_path, &root),
            "orphan fd must not match replaced .staging.lock inode"
        );
        assert!(
            lock_file_matches_path(&new_fd, &lock_path, &root),
            "fresh fd must match live .staging.lock inode"
        );
    }
}
