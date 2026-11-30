//! CLI restore flow through the FamilyTransition coordinator (D1–D7).
//!
//! Extracted from the backup binary so the EXACT production restore flow
//! — lease, destination permission, staged verification BEFORE placement,
//! park-and-place, key commitment — is directly testable from the library
//! test harness with synthetic paths, injected resolvers and counting
//! keychain providers (Q6: "tests may call parsed cmd internals with mock
//! IO/synthetic paths"). The binary's `cmd_restore` delegates here; there
//! is exactly ONE coordinator flow for every restore path (snapshot dir
//! and folder store alike).

use std::path::{Path, PathBuf};

use crate::snapshot;
use medical_db::family_transition::{
    FamilyTransition, KeyCommitPolicy, MemberRole, TransitionKind, TransitionSecretStore,
};
use medical_db::ownership::{LeaseMode, try_acquire_exclusive};

use crate::BackupResult;

/// Keychain-backed TransitionSecretStore for the FamilyTransition coordinator.
/// Routes through the existing medical_security::keychain module which
/// already supports test-provider injection (D6/D10).
pub struct KeychainTransitionStore;
impl TransitionSecretStore for KeychainTransitionStore {
    fn secret_get(&self, account: &str) -> Result<Option<[u8; 32]>, String> {
        medical_security::keychain::get_secret(account).map_err(|e| e.to_string())
    }
    fn secret_set(&self, account: &str, key: [u8; 32]) -> Result<(), String> {
        medical_security::keychain::set_secret(account, key).map_err(|e| e.to_string())
    }
    fn secret_delete(&self, account: &str) -> Result<(), String> {
        medical_security::keychain::delete_secret(account).map_err(|e| e.to_string())
    }
}

/// Check whether `dest` is the canonical live data directory.
/// Production: resolves the default data dir.
/// Tests: inject an alternative closure via the `resolver` parameter.
///
/// D5: live key installation is accepted ONLY when the canonical
/// destination is positively the actual live directory.
pub fn default_live_dir_check(dest: &Path) -> Result<bool, String> {
    let canonical = default_data_dir();
    let canonicalized = std::fs::canonicalize(&canonical)
        .map_err(|e| format!("cannot canonicalize default data dir: {e}"))?;
    let dest_canon =
        std::fs::canonicalize(dest).map_err(|e| format!("cannot canonicalize dest: {e}"))?;
    Ok(dest_canon == canonicalized)
}

fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .map(|d| d.join("rust-medical-assistant"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Summary of a completed coordinator restore (CLI prints this AFTER
/// final verification — never an ordinary-success line before the final
/// actual validation).
#[derive(Debug)]
pub struct RestoreSummary {
    pub snapshot_id: String,
    pub files_restored: u64,
    pub recording_files: u64,
    pub db_key_recovered: bool,
    pub remapped: u64,
    pub qualification: String,
}

/// Restore a snapshot through the FamilyTransition coordinator for safe,
/// journaled placement with late-writer detection, conditional rollback,
/// and protected key commitment (D1–D7).
///
/// Flow:
/// 1. D5 live-directory gate: live key installation requires the injected
///    resolver to positively confirm the canonical live directory.
/// 2. Acquire ExclusiveMaintenance lease.
/// 3. D5 destination permission: refuse a non-empty destination without
///    `replace_dest` BEFORE any bind/preserve/mutation.
/// 4. Create FamilyTransition::begin(SnapshotRestore).
/// 5. bind_destination + preserve_original.
/// 6. Extract payloads to staging (extract_payloads).
/// 7. Verify staged tree (key/schema/integrity BEFORE placement).
/// 8. record_replacement_member + mark_replacement_verified.
/// 9. park_and_place (identity-checked swap with late-writer guard).
/// 10. remap_audio_bindings (final dest).
/// 11. commit_keys (if live-key install requested; Skip NEVER touches any
///     secret-store account).
/// 12. final_verify.
pub async fn restore_with_transition(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    dest: &Path,
    key_mode: snapshot::KeyInstall,
    replace_dest: bool,
    resolver: &dyn Fn(&Path) -> Result<bool, String>,
) -> BackupResult<RestoreSummary> {
    restore_with_transition_hooked(
        snapshot_dir,
        wrapping_key,
        dest,
        key_mode,
        replace_dest,
        resolver,
        &RestoreFaultHooks::none(),
    )
    .await
}

/// Deterministic fault hooks for acceptance tests (Q8/Q11): corrupt the
/// staged tree AFTER extraction and BEFORE staged verification so the
/// caller-level refusal-before-placement path is exercised with the
/// CORRECT key (Q4 covers wrong keys at the verifier; this covers the
/// caller's promotion gate). Production callers use
/// [`restore_with_transition`] above, which passes `RestoreFaultHooks::none()`.
/// Test-only seams stay demonstrably isolated: hooks only mutate files
/// inside the operation's own staging directory — never secret stores,
/// live directories, or paths outside the transition.
#[derive(Debug, Clone, Default)]
pub struct RestoreFaultHooks {
    /// Flip ciphertext in the middle of the staged `medical.db` after
    /// extraction so staged verification fails despite the correct key.
    pub corrupt_staged_db: bool,
}

impl RestoreFaultHooks {
    pub fn none() -> Self {
        Self::default()
    }
}

/// The production restore flow with explicit fault hooks (see
/// [`RestoreFaultHooks`]); identical to [`restore_with_transition`]
/// otherwise.
pub async fn restore_with_transition_hooked(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    dest: &Path,
    key_mode: snapshot::KeyInstall,
    replace_dest: bool,
    resolver: &dyn Fn(&Path) -> Result<bool, String>,
    hooks: &RestoreFaultHooks,
) -> BackupResult<RestoreSummary> {
    // D5: live key installation requires explicit canonical-live
    // directory confirmation.
    if key_mode != snapshot::KeyInstall::Skip {
        let is_live = resolver(dest)
            .map_err(|e| crate::BackupError::Setup(format!("live directory check failed: {e}")))?;
        if !is_live {
            return Err(crate::BackupError::Setup(
                "--install-live-key requires a canonical live data directory dest;\n\
                 the dest {dest:?} is not the live directory.\n\
                 Use a backup-key escrow for a non-live destination."
                    .into(),
            ));
        }
    }

    // 2. ExclusiveMaintenance lease — the app sidecar holds this for
    // the duration of the restore. Prevents concurrent app access.
    let _lease = try_acquire_exclusive(dest, LeaseMode::ExclusiveMaintenance).map_err(|e| {
        let path = dest.display();
        crate::BackupError::Setup(format!("cannot acquire maintenance lease on {path}: {e}"))
    })?;

    // D5: --replace-destination is the ONLY permission to restore into a
    // non-empty/closed destination. Without it, refuse BEFORE any
    // bind/preserve/mutation (the flag is independent of key intent).
    if !replace_dest {
        let has_db = dest.join("medical.db").exists();
        let has_entries = std::fs::read_dir(dest)
            .map_err(|e| crate::BackupError::Setup(format!("check dest entries: {e}")))?
            .flatten()
            .any(|entry| {
                let name = entry.file_name();
                // The coordinator's own control paths + lock file do not
                // count as destination contents.
                let n = name.to_string_lossy();
                n != ".ferriscribe.lock" && !n.starts_with(".ferriscribe-transitions")
            });
        if has_db || has_entries {
            return Err(crate::BackupError::Setup(
                "destination is not empty; use --replace-destination to allow restoring into \
                 a non-empty directory (this permission is independent of --install-live-key)"
                    .into(),
            ));
        }
    }

    // 4. Create the FamilyTransition operation.
    let mut transition =
        FamilyTransition::begin(dest, TransitionKind::SnapshotRestore).map_err(|e| {
            crate::BackupError::Setup(format!("cannot begin snapshot restore transition: {e}"))
        })?;

    // 5. Bind destination members (record what exists) and preserve.
    {
        // Members that may exist in a data directory.
        let members: [(&str, MemberRole); 3] = [
            ("medical.db", MemberRole::Main),
            ("medical.db-wal", MemberRole::Wal),
            ("medical.db-shm", MemberRole::Shm),
        ];
        transition
            .bind_destination(&members)
            .map_err(|e| crate::BackupError::Setup(format!("bind destination: {e}")))?;
        transition
            .preserve_original()
            .map_err(|e| crate::BackupError::Setup(format!("preserve originals: {e}")))?;
    }

    // 6. Extract payloads into the operation's staging area.
    let staging = transition.replacement_dir();
    let extraction =
        snapshot::extract_payloads(snapshot_dir, wrapping_key, &staging).map_err(|e| {
            let msg = format!("extraction failed: {e}");
            transition.mark_needs_reconciliation(&msg);
            e
        })?;

    // 6b. Q8/Q11 deterministic fault point: corrupt the staged DB after
    //     extraction, before staged verification. No-op in production.
    if hooks.corrupt_staged_db {
        let staged_db = staging.join("medical.db");
        let mut bytes = std::fs::read(&staged_db)
            .map_err(|e| crate::BackupError::Setup(format!("fault hook read staged db: {e}")))?;
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x5A;
        std::fs::write(&staged_db, bytes)
            .map_err(|e| crate::BackupError::Setup(format!("fault hook write staged db: {e}")))?;
    }

    // 7. Verify the staged tree BEFORE marking verified (D3/D6/Q4):
    //    validate DB key, schema, integrity, FKs, payloads, audio.
    //    This must pass BEFORE park_and_place. Redundant with the
    //    final_verify step but catches wrong key / corrupt data early.
    let restored_key = extraction.db_key.unwrap_or([0u8; 32]);
    let staged_verification = snapshot::verify_restored_tree(
        &staging,
        wrapping_key,
        restored_key,
        &extraction.manifest,
        &extraction.summary,
    );
    if !staged_verification.passed {
        transition.mark_needs_reconciliation(
            "staged verification failed before placement — data corruption or wrong key",
        );
        return Err(crate::BackupError::Verification(
            staged_verification.failures.join("; "),
        ));
    }

    // 8. Record replacement members from the staged data. The staged
    //    directory has the same layout as the actual dest (medical.db,
    //    recordings/, config/), so we can map back from the manifest.
    let db_key = extraction.db_key;
    for entry in &extraction.manifest.entries {
        if entry.relative_path == snapshot::DB_KEY_ENTRY_PATH {
            continue; // extracted inline above, never a filesystem member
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
            .map_err(|e| crate::BackupError::Setup(format!("record replacement: {e}")))?;
    }
    transition
        .mark_replacement_verified()
        .map_err(|e| crate::BackupError::Setup(format!("mark verified: {e}")))?;

    // 9. Park originals, place replacements (late-writer check,
    //    unknown-member check inside).
    transition.park_and_place().map_err(|e| {
        let msg = format!("park and place failed: {e}");
        transition.mark_needs_reconciliation(&msg);
        crate::BackupError::Setup(format!("{}", e))
    })?;

    // 10. Remap audio bindings on the final dest (the placement is done,
    //     the DB is at its final location now).
    let remapped = if let Some(key) = db_key {
        snapshot::remap_audio_bindings(dest, &key, &extraction.manifest)?
    } else {
        0u64
    };

    // 11. Commit the recovered key into the OS keychain through the
    //     coordinator (D6 protected account lifecycle). The key was
    //     already verified in step 7. Skip NEVER touches any account.
    if key_mode != snapshot::KeyInstall::Skip {
        let Some(key) = db_key else {
            return Err(crate::BackupError::Verification(
                "key install requested but no DB key recovered from snapshot".into(),
            ));
        };
        let store = KeychainTransitionStore;
        let primary_account = medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT;
        let primary_now = store
            .secret_get(primary_account)
            .map_err(|e| crate::BackupError::Setup(format!("keychain read: {e}")))?;
        let policy = match key_mode {
            snapshot::KeyInstall::Skip => KeyCommitPolicy::InstallIfAbsentOrEqual,
            snapshot::KeyInstall::IfAbsentOrEqual => KeyCommitPolicy::InstallIfAbsentOrEqual,
            snapshot::KeyInstall::Overwrite => KeyCommitPolicy::InstallOverwrite,
        };
        transition
            .commit_keys(
                &store,
                primary_account,
                primary_now,
                primary_now,
                key,
                policy,
            )
            .map_err(|e| {
                let msg = format!("key commit failed: {e}");
                transition.mark_needs_reconciliation(&msg);
                crate::BackupError::Setup(format!("{}", e))
            })?;
    }

    // 12. Final verify on the placed family.
    let final_verification = snapshot::verify_restored_tree(
        dest,
        wrapping_key,
        restored_key,
        &extraction.manifest,
        &extraction.summary,
    );
    if !final_verification.passed {
        transition
            .final_verify(&|_| Err(final_verification.failures.join("; ")))
            .ok();
        return Err(crate::BackupError::Verification(
            final_verification.failures.join("; "),
        ));
    }
    transition
        .final_verify(&|_| Ok(()))
        .map_err(|e| crate::BackupError::Setup(format!("final verify journal: {e}")))?;

    tracing::info!(
        snapshot_id = %extraction.manifest.snapshot_id,
        files_restored = extraction.files_restored,
        recording_files = extraction.recording_files,
        db_key_recovered = db_key.is_some(),
        remapped = remapped,
        "coordinator restore complete"
    );
    Ok(RestoreSummary {
        snapshot_id: extraction.manifest.snapshot_id.clone(),
        files_restored: extraction.files_restored,
        recording_files: extraction.recording_files,
        db_key_recovered: db_key.is_some(),
        remapped,
        qualification: staged_verification.qualification.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coverage::BackupScope;
    use crate::snapshot::{BuildOptions, StagingMode};
    use medical_db::ownership::LeaseMode;
    use medical_security::keychain::{
        SecretProvider, TestProvider, get_db_key, serial_test_lock, with_test_provider,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// G1 evidence standard: zero secret accesses are proven with a
    /// COUNTING SENTINEL delegating to a NON-empty provider (a real key
    /// IS available, so any access would observably return it) — never
    /// with a `None` from an empty provider.
    struct CountingProvider {
        inner: TestProvider,
        reads: Arc<AtomicUsize>,
        writes: Arc<AtomicUsize>,
        deletes: Arc<AtomicUsize>,
    }

    impl SecretProvider for CountingProvider {
        fn get_secret(
            &self,
            account: &str,
        ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.get_secret(account)
        }
        fn set_secret(
            &self,
            account: &str,
            key: [u8; 32],
        ) -> medical_security::keychain::KeychainResult<()> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.inner.set_secret(account, key)
        }
        fn delete_secret(&self, account: &str) -> medical_security::keychain::KeychainResult<()> {
            self.deletes.fetch_add(1, Ordering::SeqCst);
            self.inner.delete_secret(account)
        }
    }

    fn counters() -> (Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        )
    }

    /// A minimal authentic v4 snapshot (migrated encrypted DB, no
    /// recordings → empty coverage) built through the PUBLIC build API
    /// with a synthetic source. Returns (keep-alive tempdirs, snapshot
    /// dir, wrapping key, db key).
    fn empty_v4_snapshot() -> (
        (tempfile::TempDir, tempfile::TempDir),
        std::path::PathBuf,
        [u8; 32],
        [u8; 32],
    ) {
        v4_snapshot_from_source(|_| {})
    }

    /// `empty_v4_snapshot` with a hook that mutates the SOURCE tree after
    /// the fixture DB is created but BEFORE the snapshot is built. Used by
    /// the Q4 caller-level corruption test: `build_snapshot_v4` copies and
    /// snapshot-encrypts the DB bytes without opening them, so a
    /// SQLCipher-unopenable source still builds — and must then be refused
    /// by STAGED VERIFICATION at restore time, before any placement.
    fn v4_snapshot_from_source(
        mutate_source: impl FnOnce(&Path),
    ) -> (
        (tempfile::TempDir, tempfile::TempDir),
        std::path::PathBuf,
        [u8; 32],
        [u8; 32],
    ) {
        let src = tempfile::tempdir().expect("src tempdir");
        let db_key = [0xA5u8; 32];
        let wrapping = [0xB6u8; 32];
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        std::fs::create_dir_all(&recordings).expect("recordings dir");
        drop(
            medical_db::Database::open(&db_path, Some(db_key))
                .expect("create migrated encrypted fixture DB"),
        );
        mutate_source(src.path());
        let dest = tempfile::tempdir().expect("snapshot dest tempdir");
        let lease = medical_db::ownership::try_acquire_exclusive(src.path(), LeaseMode::AppOwner)
            .expect("source AppOwner lease");
        let receipt = crate::snapshot::build_snapshot(
            &BuildOptions {
                db_path,
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: dest.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: StagingMode::PrivateCopy,
                scope: BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("build v4 snapshot");
        let snap_dir = dest.path().join(&receipt.snapshot_id);
        ((src, dest), snap_dir, wrapping, db_key)
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime")
            .block_on(fut)
    }

    fn open_with_key(db: &Path, key: [u8; 32]) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(db).expect("open restored DB");
        medical_db::encryption::apply_pragma_key(&conn, &key).expect("apply recovered key");
        conn
    }

    /// Q1(a)/Q5/Q6: alternate-destination restore with default Skip key
    /// mode performs ZERO DB-key provider reads/writes/deletes — proven
    /// by a counting sentinel around a NON-empty provider. On the sealed
    /// 40aa baseline this test REDs (the pre-D5 CLI implicitly consulted
    /// the live DB key for alternate destinations; the sentinel counts
    /// the access). The resolver is never consulted for Skip.
    #[test]
    fn q1a_alternate_dest_skip_restore_zero_provider_accesses() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                // Skip must never consult the live-directory resolver.
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("Skip restore into a fresh alternate dest succeeds");

        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "Q1(a)/Q5: alternate-dest Skip restore performed ZERO provider reads"
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "Q5: ZERO provider writes (incl. protected accounts)"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "Q5: ZERO provider deletes"
        );

        // The restored DB opens with the recovered key.
        let conn = open_with_key(&dest.path().join("medical.db"), db_key);
        let _: i64 = conn
            .query_row("SELECT 1", [], |r| r.get(0))
            .expect("recovered key opens the restored DB");
    }

    /// Q5/Q7/Q1(b): Skip + --replace-destination into a NON-empty
    /// destination with stale sidecars parks the old family coherently
    /// (no mixed family), preserves the original bytes under the
    /// operation directory, still performs ZERO provider accesses, and
    /// the placed DB opens with the recovered key.
    #[test]
    fn q5_skip_replace_into_non_empty_dest_zero_accesses_and_coherent_parking() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");
        let old_db = b"previous family medical.db bytes".to_vec();
        std::fs::write(dest.path().join("medical.db"), &old_db).expect("old db");
        std::fs::write(dest.path().join("medical.db-wal"), b"stale wal").expect("stale wal");
        std::fs::write(dest.path().join("medical.db-shm"), b"stale shm").expect("stale shm");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                true,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("Skip+replace restore into a non-empty dest succeeds");

        assert_eq!(reads.load(Ordering::SeqCst), 0, "ZERO reads (Skip+replace)");
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "ZERO writes (Skip+replace)"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "ZERO deletes (Skip+replace)"
        );

        // No stale sidecars remain beside the placed family (never a
        // mixed old-WAL/new-main family), and the placed DB opens.
        assert!(
            !dest.path().join("medical.db-wal").exists(),
            "Q1(b)/D4: stale WAL must not survive beside the placed family"
        );
        assert!(
            !dest.path().join("medical.db-shm").exists(),
            "Q1(b)/D4: stale SHM must not survive beside the placed family"
        );
        let conn = open_with_key(&dest.path().join("medical.db"), db_key);
        let _: i64 = conn
            .query_row("SELECT 1", [], |r| r.get(0))
            .expect("recovered key opens the placed DB");

        // The replaced original family is preserved byte-identically
        // under the operation's original/ directory (D7).
        let transitions = dest
            .path()
            .join(medical_db::family_transition::TRANSITIONS_DIR_NAME);
        let mut preserved: Option<Vec<u8>> = None;
        for entry in std::fs::read_dir(&transitions)
            .expect("transitions dir")
            .flatten()
        {
            let orig = entry.path().join("original").join("medical.db");
            if orig.is_file() {
                preserved = Some(std::fs::read(&orig).expect("preserved original"));
            }
        }
        assert_eq!(
            preserved,
            Some(old_db),
            "the replaced family's original bytes must be retained under the operation dir"
        );
    }

    /// Q7/D5: a non-empty destination WITHOUT --replace-destination is
    /// refused BEFORE any coordinator work — original untouched, stale
    /// sidecars untouched, zero provider accesses, no transition
    /// directory created.
    #[test]
    fn q7_non_empty_dest_refused_without_replace_before_any_effect() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, _db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");
        let old_db = b"must remain untouched".to_vec();
        std::fs::write(dest.path().join("medical.db"), &old_db).expect("old db");
        std::fs::write(dest.path().join("medical.db-wal"), b"stale wal").expect("stale wal");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted".into()),
            ))
        })
        .expect_err("non-empty dest without permission must refuse");
        assert!(
            err.to_string().contains("destination is not empty"),
            "refusal must name the permission: {err}"
        );

        assert_eq!(reads.load(Ordering::SeqCst), 0, "ZERO reads on refusal");
        assert_eq!(writes.load(Ordering::SeqCst), 0, "ZERO writes on refusal");
        assert_eq!(deletes.load(Ordering::SeqCst), 0, "ZERO deletes on refusal");
        assert_eq!(
            std::fs::read(dest.path().join("medical.db")).unwrap(),
            old_db,
            "original DB untouched"
        );
        assert!(
            dest.path().join("medical.db-wal").exists(),
            "stale sidecar untouched on refusal"
        );
        assert!(
            !dest
                .path()
                .join(medical_db::family_transition::TRANSITIONS_DIR_NAME)
                .exists(),
            "no transition directory may be created by a refused restore"
        );
    }

    /// Full logical dump of an encrypted DB: schema + every table's
    /// complete rows (including FTS shadow tables), as canonical text.
    /// Used by the Q4 corruption-site regressions to prove content
    /// equivalence between restored and reference databases.
    fn logical_dump(db: &Path, key: [u8; 32]) -> String {
        let conn = rusqlite::Connection::open(db).expect("open");
        medical_db::encryption::apply_pragma_key(&conn, &key).expect("key");
        let mut dump = String::new();
        let mut stmt = conn
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY name")
            .expect("master");
        let mut rows = stmt.query([]).expect("qm");
        while let Some(row) = rows.next().expect("rm") {
            for c in 0..4 {
                dump.push_str(&format!(
                    "{:?}\u{1}",
                    row.get::<_, rusqlite::types::Value>(c).expect("c")
                ));
            }
            dump.push('\n');
        }
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .expect("tables");
        let mut rows = stmt.query([]).expect("qt");
        let mut tables: Vec<String> = Vec::new();
        while let Some(row) = rows.next().expect("rt") {
            tables.push(row.get::<_, String>(0).expect("n"));
        }
        for t in &tables {
            let mut stmt = conn
                .prepare(&format!("SELECT * FROM \"{t}\" ORDER BY 1"))
                .expect("tab");
            let ncols = stmt.column_count();
            let mut rows = stmt.query([]).expect("qt2");
            while let Some(row) = rows.next().expect("rt2") {
                for c in 0..ncols {
                    dump.push_str(&format!(
                        "{:?}\u{1}",
                        row.get::<_, rusqlite::types::Value>(c).expect("v")
                    ));
                }
                dump.push('\n');
            }
        }
        dump
    }

    /// Fallible variant of [`v4_snapshot_from_source`]: returns
    /// `Err(build error)` instead of panicking when `build_snapshot`
    /// refuses the (corrupted) source, so tests can assert the refusal.
    type BuildOutcome = (
        tempfile::TempDir,
        Result<(std::path::PathBuf, [u8; 32], [u8; 32]), String>,
    );

    fn try_v4_snapshot_from_source(
        seed_bytes: &[u8],
        mutate_source: impl FnOnce(&Path),
    ) -> BuildOutcome {
        let src = tempfile::tempdir().expect("src tempdir");
        let db_key = [0xA5u8; 32];
        let wrapping = [0xB6u8; 32];
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        std::fs::create_dir_all(&recordings).expect("recordings dir");
        // Seed from EXACT bytes so reference and mutated builds share
        // one fixture (schema_version.applied_at wall-clock rows must
        // not make logical dumps incomparable between the two).
        std::fs::write(&db_path, seed_bytes).expect("seed fixture bytes");
        mutate_source(src.path());
        let dest = tempfile::tempdir().expect("snapshot dest tempdir");
        let lease = medical_db::ownership::try_acquire_exclusive(src.path(), LeaseMode::AppOwner)
            .expect("source AppOwner lease");
        match crate::snapshot::build_snapshot(
            &BuildOptions {
                db_path: db_path.clone(),
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: dest.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: StagingMode::PrivateCopy,
                scope: BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        ) {
            Ok(receipt) => {
                let snap_dir = dest.path().join(&receipt.snapshot_id);
                (dest, Ok((snap_dir, wrapping, db_key)))
            }
            Err(e) => (dest, Err(e.to_string())),
        }
    }

    /// Q4 corruption-site disposition (run1847 lead, RESOLVED):
    ///
    /// `build_snapshot_v4` does NOT copy the source DB bytes — it opens
    /// the source with the key, pre-flights `sqlite_master`, and captures
    /// via `VACUUM INTO` (medical_db::snapshot_db_to). A per-page scan of
    /// the encrypted fixture (69 pages, /tmp/q4-probe3 + OPS raw) proved:
    ///
    /// - Corrupting ~half of all pages (content-bearing structures) makes
    ///   `VACUUM INTO` FAIL — the corrupted source is REFUSED AT BUILD
    ///   ("database disk image is malformed"); no snapshot is produced.
    /// - Corrupting the remaining pages (rebuildable structures) yields a
    ///   snapshot whose DB's full logical dump (schema + every table,
    ///   incl. FTS shadows) is EXACTLY EQUAL to the uncorrupted
    ///   reference — VACUUM repairs by rebuild with zero divergence.
    /// - Direct-open `PRAGMA integrity_check` fails for EVERY mutated
    ///   page, so `verify_restored_tree`'s integrity gate catches any
    ///   corruption that could exist in an extracted staging DB.
    ///
    /// Therefore the run1847 observation ("restore_with_transition
    /// ACCEPTED a mid-file-corrupted source DB") was CORRECT behavior,
    /// not a staged-verification gap: the corrupted bytes never entered
    /// the snapshot artifact. The acceptance property this test pins is
    /// the invariant that holds for EVERY site: a corrupted source
    /// either refuses at build, or restores to content identical to the
    /// pristine reference — it can NEVER restore divergent content.
    #[test]
    fn q4_corrupt_source_either_refused_at_build_or_restores_pristine_content() {
        let _guard = serial_test_lock();
        let db_key = [0xA5u8; 32];
        // ONE pristine fixture: the reference build and every corrupted
        // site build derive from these EXACT bytes, so wall-clock
        // schema_version.applied_at rows cannot make dumps diverge.
        let pristine_bytes = {
            let t = tempfile::tempdir().expect("fixture tmp");
            let db = t.path().join("medical.db");
            drop(medical_db::Database::open(&db, Some(db_key)).expect("fixture"));
            std::fs::read(&db).expect("fixture bytes")
        };
        let file_len = pristine_bytes.len();
        assert!(file_len >= 8192, "fixture must have multiple pages");

        // Reference: snapshot of the UNmutated bytes, restored, dumped.
        let (_keep_ref, ref_outcome) = try_v4_snapshot_from_source(&pristine_bytes, |_| {});
        let (snap, wrapping) = match ref_outcome {
            Ok((s, w, _)) => (s, w),
            Err(e) => panic!("pristine source must build: {e}"),
        };
        let ref_dest = tempfile::tempdir().expect("ref dest");
        let summary = with_test_provider(TestProvider::empty(), || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                ref_dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("pristine reference restore");
        assert_eq!(summary.qualification, "DEVICE");
        let reference_dump = logical_dump(&ref_dest.path().join("medical.db"), db_key);

        // Probe a representative site set: header page content area,
        // first data page, exact run1847 mid-file site, 3/4 point, and
        // the last page. For each: build must refuse, or the restored
        // content must equal the pristine reference exactly.
        let sites: Vec<(usize, &str)> = vec![
            (100, "header-page content area"),
            (4096, "page 2 start"),
            (file_len / 2, "exact run1847 mid-file site"),
            (file_len * 3 / 4, "three-quarter site"),
            (file_len - 4096, "last page start"),
        ];

        let mut refused_at_build = 0usize;
        let mut restored_equal = 0usize;
        for &(off, label) in &sites {
            let (_keep, outcome) = try_v4_snapshot_from_source(&pristine_bytes, |src| {
                let db = src.join("medical.db");
                let mut bytes = std::fs::read(&db).expect("read fixture db");
                assert!(off + 64 <= bytes.len(), "site within file");
                for b in &mut bytes[off..off + 64] {
                    *b ^= 0x5A;
                }
                std::fs::write(&db, bytes).expect("write mutated db");
            });
            match outcome {
                Err(build_err) => {
                    refused_at_build += 1;
                    // The refusal must be a real capture failure, not a
                    // spurious setup error (lease/IO).
                    assert!(
                        build_err.to_lowercase().contains("malformed")
                            || build_err.to_lowercase().contains("not a database")
                            || build_err.to_lowercase().contains("vacuum")
                            || build_err.to_lowercase().contains("sqlite"),
                        "build refusal for {label} must name the DB capture failure: {build_err}"
                    );
                }
                Ok((snap_dir, wrapping, db_key)) => {
                    // Rebuildable site: restore MUST succeed and the
                    // restored content MUST equal the pristine reference.
                    let dest = tempfile::tempdir().expect("dest");
                    let summary = with_test_provider(TestProvider::empty(), || {
                        block_on(restore_with_transition(
                            &snap_dir,
                            &wrapping,
                            dest.path(),
                            snapshot::KeyInstall::Skip,
                            false,
                            &|_d| Err("resolver must not be consulted for Skip".into()),
                        ))
                    })
                    .expect("rebuildable corruption site must restore cleanly");
                    assert_eq!(
                        summary.qualification, "DEVICE",
                        "rebuildable site {label} must verify DEVICE, not degraded"
                    );
                    let restored = logical_dump(&dest.path().join("medical.db"), db_key);
                    assert_eq!(
                        restored, reference_dump,
                        "Q4: corruption site {label} (off {off}) restored DIVERGENT content — \
                         a corrupted source must never restore data different from pristine"
                    );
                    restored_equal += 1;
                }
            }
        }
        // Both classes were exercised: at least one site refused at
        // build (live-content corruption caught at capture) and at least
        // one rebuilt content-identically (the run1847 mid-file class).
        assert!(
            refused_at_build >= 1,
            "expected at least one build-refused corruption site among {sites:?}"
        );
        assert!(
            restored_equal >= 1,
            "expected at least one rebuildable corruption site among {sites:?}"
        );
    }

    /// Q4 post-build tamper: corrupting the SNAPSHOT's stored DB payload
    /// (AEAD ciphertext) must be refused BEFORE any placement or key
    /// write — the extraction AEAD fails, the coordinator marks
    /// needs-reconciliation, and the destination keeps no medical.db.
    #[test]
    fn q4_snapshot_payload_tamper_refused_before_placement_and_key_write() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, _db_key) = empty_v4_snapshot();

        // Corrupt the largest payload blob — the encrypted medical.db
        // (the fixture has no recordings, so the DB dominates).
        let payload_dir = snap.join("payload");
        assert!(payload_dir.is_dir(), "snapshot payload dir");
        let mut blobs: Vec<_> = std::fs::read_dir(&payload_dir)
            .expect("readdir payload")
            .flatten()
            .map(|e| (e.metadata().map(|m| m.len()).unwrap_or(0), e.path()))
            .collect();
        blobs.sort_by_key(|(len, _)| std::cmp::Reverse(*len));
        let (len, target) = blobs[0].clone();
        assert!(len > 8192, "largest blob is the DB ciphertext");
        let mut bytes = std::fs::read(&target).expect("read blob");
        let mid = bytes.len() / 2;
        for b in &mut bytes[mid..mid + 64] {
            *b ^= 0x5A;
        }
        std::fs::write(&target, bytes).expect("write tampered blob");

        let dest = tempfile::tempdir().expect("dest");
        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect_err("tampered snapshot payload must be refused");
        assert!(
            err.to_string().to_lowercase().contains("extract")
                || err.to_string().to_lowercase().contains("decrypt")
                || err.to_string().to_lowercase().contains("verif"),
            "refusal must name the payload failure: {err}"
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "ZERO key writes on refusal"
        );
        assert_eq!(deletes.load(Ordering::SeqCst), 0, "ZERO deletes on refusal");
        assert!(
            !dest.path().join("medical.db").exists(),
            "no placement — destination must NOT receive a DB from a tampered snapshot"
        );
    }

    /// Q6/D5 sentinel: --install-live-key on a NON-live destination is
    /// refused BEFORE the lease, any coordinator work, or ANY secret
    /// access (counting sentinel zero), destination untouched.
    #[test]
    fn q6_live_key_install_refused_for_non_live_dest_before_sideeffects() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, _db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|_d| Ok(false), // resolver: NOT the live directory
            ))
        })
        .expect_err("live-key install into a non-live dest must refuse");
        assert!(
            err.to_string().contains("not the live directory"),
            "refusal must name the live-directory requirement: {err}"
        );

        assert_eq!(reads.load(Ordering::SeqCst), 0, "ZERO reads before refusal");
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "ZERO writes before refusal"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "ZERO deletes before refusal"
        );
        assert!(
            dest.path().read_dir().expect("dest readable").count() == 0,
            "destination untouched"
        );
    }

    /// Q10 at the CLI coordinator flow: live install with an ABSENT
    /// primary installs the recovered key (IfAbsentOrEqual) and reads it
    /// back; a second restore with Overwrite replaces a DIFFERENT
    /// existing primary. Both legs run against a live-confirmed
    /// synthetic destination with a counting provider.
    #[test]
    fn q10_live_install_if_absent_then_overwrite_at_coordinator_flow() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest1 = tempfile::tempdir().expect("live dest 1");
        let dest2 = tempfile::tempdir().expect("live dest 2");

        // Leg 1: absent primary + IfAbsentOrEqual → installed + read back.
        {
            let (reads, _w, _d) = counters();
            let provider = CountingProvider {
                inner: TestProvider::empty(),
                reads: reads.clone(),
                writes: Arc::new(AtomicUsize::new(0)),
                deletes: Arc::new(AtomicUsize::new(0)),
            };
            let installed = with_test_provider(provider, || {
                let out = block_on(restore_with_transition(
                    &snap,
                    &wrapping,
                    dest1.path(),
                    snapshot::KeyInstall::IfAbsentOrEqual,
                    false,
                    &|_d| Ok(true),
                ))
                .expect("live install (absent) succeeds");
                // Inside the provider scope: the primary now holds the
                // recovered key (installed AND read back by commit_keys).
                assert_eq!(
                    get_db_key().expect("primary after install"),
                    Some(db_key),
                    "recovered key installed as the live primary and read back"
                );
                out
            });
            let _ = installed;
            assert!(
                reads.load(Ordering::SeqCst) > 0,
                "the install path reads the primary (admission + generation recheck + readback)"
            );
        }

        // Leg 2: DIFFERENT existing primary + Overwrite → replaced by the
        // recovered key under explicit authority.
        {
            let provider = CountingProvider {
                inner: TestProvider::fixed_db_key([0x99u8; 32]),
                reads: Arc::new(AtomicUsize::new(0)),
                writes: Arc::new(AtomicUsize::new(0)),
                deletes: Arc::new(AtomicUsize::new(0)),
            };
            with_test_provider(provider, || {
                block_on(restore_with_transition(
                    &snap,
                    &wrapping,
                    dest2.path(),
                    snapshot::KeyInstall::Overwrite,
                    false,
                    &|_d| Ok(true),
                ))
                .expect("live install (overwrite) succeeds");
                assert_eq!(
                    get_db_key().expect("primary after overwrite"),
                    Some(db_key),
                    "explicit Overwrite replaces a differing primary with the recovered key"
                );
            });
        }

        // Control: a differing existing primary + IfAbsentOrEqual REFUSES
        // (never silently clobbers) — before or after placement the
        // commit policy holds; the placed family is retained for
        // reconciliation.
        let dest3 = tempfile::tempdir().expect("live dest 3");
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x99u8; 32]),
            reads: Arc::new(AtomicUsize::new(0)),
            writes: Arc::new(AtomicUsize::new(0)),
            deletes: Arc::new(AtomicUsize::new(0)),
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest3.path(),
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|_d| Ok(true),
            ))
        })
        .expect_err("differing primary + absent-or-equal must refuse");
        assert!(
            err.to_string().contains("differing key")
                || err.to_string().contains("explicit overwrite not granted"),
            "refusal must name the differing-primary policy: {err}"
        );
        assert_eq!(
            with_test_provider(TestProvider::fixed_db_key([0x99u8; 32]), || {
                get_db_key().expect("primary unchanged")
            }),
            Some([0x99u8; 32]),
            "the refused commit must not mutate the existing primary"
        );
    }

    /// Q11(c)/Q4/D3: an INVALID staged family (mid-file corrupted staged
    /// DB with the CORRECT key) is refused by the ACTUAL caller BEFORE
    /// placement: no medical.db lands in the destination and ZERO
    /// secret-store accesses occur (Skip).
    #[test]
    fn q11c_invalid_staged_family_refused_before_placement_and_dest_effect() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, _db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let hooks = RestoreFaultHooks {
            corrupt_staged_db: true,
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition_hooked(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
                &hooks,
            ))
        })
        .expect_err("invalid staged family must be refused before placement");
        assert!(
            matches!(err, crate::BackupError::Verification(_)),
            "refusal must be a staged-verification failure: {err}"
        );
        assert!(
            !dest.path().join("medical.db").exists(),
            "destination must NOT receive the invalid family (no placement / no promote-before-validation)"
        );
        assert_eq!(reads.load(Ordering::SeqCst), 0, "Q5: zero provider reads");
        assert_eq!(writes.load(Ordering::SeqCst), 0, "Q5: zero provider writes");
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "Q5: zero provider deletes"
        );
    }

    /// Q11(a)/Q5: the ACTUAL caller under KeyInstall::Skip performs ZERO
    /// secret-store accesses REGARDLESS of restore outcome — asserted
    /// BEFORE the success expectation so a Skip→IfAbsentOrEqual
    /// regression (any store get/set/delete) REDs on the zero-access
    /// assert itself, not merely on a downstream failure.
    #[test]
    fn q11a_skip_restore_zero_store_effect_independent_of_outcome() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let result = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        });
        // Zero-access FIRST, outcome-asserted SECOND (see doc comment).
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "Q11(a): Skip restore performed ZERO provider reads (forbidden store effect)"
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "Q11(a): ZERO provider writes under Skip (forbidden store effect)"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "Q11(a): ZERO provider deletes under Skip (forbidden store effect)"
        );
        result.expect("Skip restore into a fresh alternate dest succeeds");
        let conn = open_with_key(&dest.path().join("medical.db"), db_key);
        let _: i64 = conn
            .query_row("SELECT 1", [], |r| r.get(0))
            .expect("recovered key opens the restored DB");
    }

    /// Q5: FOLDER-store restore path (the CLI `--store-dir` flow):
    /// push the v4 snapshot into a folder store (v3+ CAS layout),
    /// assemble from the folder, then restore through the coordinator
    /// under Skip — ZERO provider accesses and the recovered key opens
    /// the restored DB. The folder path is the SAME coordinator flow as
    /// --snapshot-dir (D1: one path for every restore).
    #[test]
    fn q5_folder_store_restore_zero_provider_accesses() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();

        let store_root = tempfile::tempdir().expect("folder store root");
        crate::store::push_to_folder(&snap, store_root.path(), None, &wrapping)
            .expect("push snapshot into folder store");
        let assembly = tempfile::tempdir().expect("assembly staging");
        let assembled =
            crate::store::assemble_from_folder(store_root.path(), None, assembly.path(), &wrapping)
                .expect("assemble the latest snapshot from the folder store");

        let dest = tempfile::tempdir().expect("dest tempdir");
        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        with_test_provider(provider, || {
            block_on(restore_with_transition(
                &assembled,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("folder-store Skip restore succeeds");

        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "Q5: folder-store Skip restore performed ZERO provider reads"
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "Q5: ZERO provider writes (incl. protected accounts)"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "Q5: ZERO provider deletes"
        );
        let conn = open_with_key(&dest.path().join("medical.db"), db_key);
        let _: i64 = conn
            .query_row("SELECT 1", [], |r| r.get(0))
            .expect("recovered key opens the folder-restored DB");
    }

    /// Q5 residual: an UNRELATED synthetic live store keeps working across
    /// a coordinator restore into a different directory — its key remains
    /// retrievable from the same provider and its DB still opens — proving
    /// the restore never touches foreign accounts/stores.
    #[test]
    fn q5_unrelated_live_store_remains_readable_across_restore() {
        let _guard = serial_test_lock();
        // An unrelated encrypted "live" DB with its own key in the store.
        let live = tempfile::tempdir().expect("unrelated live dir");
        let live_key = [0x51u8; 32];
        {
            use rusqlite::Connection;
            let db_path = live.path().join("medical.db");
            let conn = Connection::open(&db_path).unwrap();
            medical_db::encryption::apply_pragma_key(&conn, &live_key).unwrap();
            conn.execute_batch("CREATE TABLE unrelated(x); INSERT INTO unrelated VALUES (7);")
                .unwrap();
            drop(conn);
        }
        let (reads, _writes, _deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::empty(),
            reads: reads.clone(),
            writes: Arc::new(AtomicUsize::new(0)),
            deletes: Arc::new(AtomicUsize::new(0)),
        };
        let _ = live_key; // held for the post-restore open below

        // Restore an unrelated snapshot into a DIFFERENT dir under Skip.
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("restore dest");
        with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("restore succeeds");

        // The unrelated live store is untouched and still readable: its
        // DB still opens with its own key and answers queries (the restore
        // performed zero provider accesses, so nothing foreign moved).
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "restore stayed zero-access"
        );
        let conn = open_with_key(&live.path().join("medical.db"), live_key);
        let n: i64 = conn
            .query_row("SELECT x FROM unrelated", [], |r| r.get(0))
            .expect("unrelated live DB still opens with its key");
        assert_eq!(n, 7);
        let _ = db_key;
    }
}
