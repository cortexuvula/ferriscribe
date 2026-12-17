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

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
use medical_security::file_crypto;

use crate::BackupResult;
use crate::coverage::{RowDisposition, SnapshotCoverage};
use crate::snapshot;
use crate::snapshot::RestoredTreeVerification;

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

/// Run the restore drill against the snapshot at `snapshot_dir`.
pub fn run_drill(snapshot_dir: &Path, wrapping_key: &[u8; 32]) -> DrillOutcome {
    run_drill_with_hooks(snapshot_dir, wrapping_key, DrillHooks::none())
}

/// Run the drill with an EXPLICIT private scratch root (Stage06 B2b1
/// verifier): restore scratch NEVER resolves from the ambient default
/// temp/home. A unique mode-0700 directory is created below
/// `scratch_root` (which must already exist and be private to the
/// caller) and removed on exit/failure. Default callers keep
/// [`run_drill`] unchanged.
pub fn run_drill_with_scratch_root(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    scratch_root: &Path,
) -> DrillOutcome {
    run_drill_with_scratch(
        snapshot_dir,
        wrapping_key,
        DrillHooks::none(),
        Some(scratch_root),
    )
}

pub(crate) fn run_drill_with_hooks(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    hooks: DrillHooks,
) -> DrillOutcome {
    run_drill_with_scratch(snapshot_dir, wrapping_key, hooks, None)
}

fn run_drill_with_scratch(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    hooks: DrillHooks,
    scratch_root: Option<&Path>,
) -> DrillOutcome {
    let mut checks: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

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
    let scratch = match scratch_root {
        Some(root) => drill_scratch_dir_under(root, &snapshot_id),
        None => drill_scratch_dir(&snapshot_id),
    };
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

fn drill_scratch_dir(snapshot_id: &str) -> PathBuf {
    drill_scratch_dir_under(&std::env::temp_dir(), snapshot_id)
}

/// Unique mode-0700 scratch dir BELOW an explicit private root (B2b1
/// verifier) — never resolved from the ambient default temp/home.
fn drill_scratch_dir_under(root: &Path, snapshot_id: &str) -> PathBuf {
    let dir = root.join(format!(
        "ferriscribe-drill-{snapshot_id}-{}",
        Uuid::new_v4().simple()
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        let _ = builder.create(&dir);
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::create_dir_all(&dir);
    }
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
}
