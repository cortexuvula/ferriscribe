//! Tauri commands for the database recovery flow.
//!
//! These commands deliberately do NOT depend on `AppState` — when the boot
//! flow returns `InitError::DatabaseRecoveryNeeded`, no `AppState` is
//! managed, so the recovery commands operate directly on filesystem paths
//! and the keychain. `RecoveryState` is always managed (with `Some(reason)`
//! during recovery and `None` on normal boot) so the frontend can query the
//! recovery reason on mount instead of subscribing to a timing-race event.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use medical_core::error::{AppError, AppResult};
use medical_db::family_transition::{
    FamilyTransition, MemberRole, TransitionKind, TransitionSecretStore,
};
use medical_db::ownership::{LeaseMode, try_acquire_exclusive};

use tauri::Manager;

use crate::state::{
    AppState, FatalErrorState, KeychainSecretStore, PRIMARY_ACCOUNT, RecoveryInfo, RecoveryState,
};

/// D2: serializes recovery operations. `RecoveryState` reflects the BOOT
/// reason; this guard additionally refuses concurrent recovery commands in
/// the same process (AlreadyHeld shell) before any filesystem/key work.
static RECOVERY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// RAII that releases the recovery in-flight guard.
struct RecoveryInFlightGuard;
impl RecoveryInFlightGuard {
    fn try_acquire() -> Result<Self, AppError> {
        if RECOVERY_IN_FLIGHT.swap(true, Ordering::SeqCst) {
            return Err(AppError::Other(
                "a recovery operation is already in progress; wait for it to finish".into(),
            ));
        }
        Ok(RecoveryInFlightGuard)
    }
}
impl Drop for RecoveryInFlightGuard {
    fn drop(&mut self) {
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

/// Return the current recovery reason. The frontend invokes this on mount;
/// if `Some`, it renders the recovery dialog. Kept for backwards compatibility.
#[tauri::command]
pub fn get_database_recovery_state(state: tauri::State<'_, Arc<RecoveryState>>) -> Option<String> {
    state.get()
}

/// Return the typed recovery category + reason (`missing_key`,
/// `encryption_unavailable`, `already_held`).
#[tauri::command]
pub fn get_database_recovery_info(
    state: tauri::State<'_, Arc<RecoveryState>>,
) -> Option<RecoveryInfo> {
    state.get_info()
}

/// Atomically validate and reserve the shared recovery/exit gate so no
/// recovery/wipe/restore worker can start after an exit commits (closing the
/// check-then-exit TOCTOU race). Refuses when `AppState` is managed (normal
/// mode must use coordinated `restart_app` / quit) or when a recovery
/// operation already holds the gate.
fn reserve_recovery_exit_gate(app_state_managed: bool) -> AppResult<RecoveryInFlightGuard> {
    if app_state_managed {
        return Err(AppError::InvalidInput(
            "recovery restart/quit is only allowed outside normal app mode".into(),
        ));
    }
    RecoveryInFlightGuard::try_acquire()
}

/// Relaunch FerriScribe cleanly from recovery or fatal-error boot mode
/// (where `AppState` is unmanaged). Atomically reserves the shared recovery
/// gate and keeps it closed permanently through termination, flushing logs
/// and re-arming the ORT/knf exit guard before calling `app.restart()`.
#[tauri::command]
pub fn restart_app_from_recovery(app: tauri::AppHandle) -> AppResult<()> {
    let gate = reserve_recovery_exit_gate(app.try_state::<AppState>().is_some())?;
    tracing::info!("relaunching FerriScribe from recovery/fatal boot shell");
    crate::commands::restart::flush_log_buffer();
    crate::commands::restart::rearm_exit_guard();
    // Committed termination: keep the gate closed permanently so no late
    // recovery command can start before process exit.
    std::mem::forget(gate);
    app.restart()
}

/// Quit FerriScribe cleanly from recovery or fatal-error boot mode (where
/// `AppState` is unmanaged). Atomically reserves the shared recovery gate and
/// keeps it closed permanently even after asynchronous `app.exit(0)` returns.
#[tauri::command]
pub fn quit_app_from_recovery(app: tauri::AppHandle) -> AppResult<()> {
    let gate = reserve_recovery_exit_gate(app.try_state::<AppState>().is_some())?;
    tracing::info!("exiting FerriScribe from recovery/fatal boot shell");
    crate::commands::restart::flush_log_buffer();
    crate::commands::restart::rearm_exit_guard();
    // Keep the gate closed after `app.exit(0)` returns asynchronously.
    std::mem::forget(gate);
    app.exit(0);
    Ok(())
}

/// Return the fatal initialization error, if any. The frontend invokes this on
/// mount alongside `get_database_recovery_state`; if `Some`, it renders the
/// fatal-error dialog. This replaces the old `panic!` on `InitError::Other`,
/// which under `panic = "abort"` (release) was a silent hard exit.
#[tauri::command]
pub fn get_fatal_error(state: tauri::State<'_, Arc<FatalErrorState>>) -> Option<String> {
    state.get()
}

/// Restore from a user-picked plaintext backup. Copies the file into place,
/// generates a new keychain key, and runs the encryption migration.
///
/// HONEST RESTART CONTRACT: after `Ok`, a FULL application process restart
/// is required — window reload is NOT Rust reinitialization. The recovery
/// commands deliberately do not claim a ready pool.
///
/// Everything runs on the blocking pool: the backup copy can be hundreds of
/// MB, the keychain round trips go through OS IPC, and the encryption
/// migration rewrites the whole DB — none of that belongs on the runtime.
#[tauri::command]
pub async fn recover_database_from_path(backup_path: String) -> AppResult<()> {
    let backup = PathBuf::from(&backup_path);
    if !backup.exists() {
        return Err(AppError::Other(format!(
            "backup file not found: {backup_path}"
        )));
    }

    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let data_dir = data_dir()?;
        recover_database_from_path_at(&backup, &data_dir)
    })
    .await
    .map_err(|e| AppError::Other(format!("recovery task join: {e}")))?
}

/// Testable core of [`recover_database_from_path`] with the data dir
/// injected (the command resolves the real one; tests pass a tempdir so
/// they never touch the developer's actual DB or keychain state beyond the
/// keychain test mock).
///
/// D2 ordering contract (D1/D4/D7) — the ORIGINAL is never destroyed
/// before the replacement is safely preserved:
///
/// 1. AlreadyHeld shell: refuses a concurrent recovery command;
/// 2. acquire the ExclusiveMaintenance lease FIRST — Ready/AlreadyHeld
///    refuse before any filesystem/key work;
/// 3. park the original family (bind + preserve) via the FamilyTransition
///    coordinator so the previous DB/WAL/SHM association is retained;
/// 4. copy backup → `medical.db.recovery-tmp` in the data dir;
/// 5. fsync the copy (`File::sync_all`) so a crash right after the swap
///    never exposes a truncated DB;
/// 6. rename the tmp over `medical.db` (atomic on one filesystem);
/// 7. remove stale `db-shm`/`db-wal` sidecars — only AFTER the successful
///    rename, with explicit error propagation (never warn-only);
/// 8. run the encryption migration under the held lease.
///
/// On a copy/fsync/rename failure the tmp file is cleaned up and the error
/// returned with the existing DB untouched (the old code deleted the DB and
/// wiped the keychain BEFORE the copy — a failed copy destroyed the only
/// good copy of the data).
fn recover_database_from_path_at(
    backup: &std::path::Path,
    data_dir: &std::path::Path,
) -> AppResult<()> {
    // 1. AlreadyHeld shell.
    let _in_flight = RecoveryInFlightGuard::try_acquire()?;

    // 2. Lease FIRST — before any filesystem or key activity. Refuses when
    //    the app holds AppOwner (Ready) or another op holds maintenance.
    let maintenance = try_acquire_exclusive(data_dir, LeaseMode::ExclusiveMaintenance)
        .map_err(|e| AppError::Other(format!("acquire maintenance lease: {e}")))?;

    if !medical_db::encryption::is_plaintext_db(backup)
        .map_err(|e| AppError::Other(format!("inspect backup: {e}")))?
    {
        return Err(AppError::Other(
            "Selected file is not a plaintext SQLite database. Encrypted backups \
             cannot be restored without the original keychain entry."
                .into(),
        ));
    }

    // D6 key admission: read the primary account AFTER the secret-free
    // backup validation (invalid backups are refused with ZERO secret
    // access) but BEFORE the original family is parked or anything is
    // mutated. A pre-existing key here belongs to the original family
    // being replaced; it is preserved under the migration operation's
    // protected `old` account and the fresh candidate replaces it under
    // explicit recovery authority. The generation recheck inside
    // commit_keys still refuses if the primary changes between here and
    // the commit.
    let secrets = KeychainSecretStore;
    let admitted_primary = secrets
        .secret_get(PRIMARY_ACCOUNT)
        .map_err(|e| AppError::Other(format!("admit primary key: {e}")))?;

    std::fs::create_dir_all(data_dir)
        .map_err(|e| AppError::Other(format!("create data dir: {e}")))?;
    let db_path = data_dir.join("medical.db");
    let tmp_path = data_dir.join("medical.db.recovery-tmp");

    // 3. Park the original family BEFORE any swap (D7: never destroy the
    //    original before the replacement is safe; the coordinator retains an
    //    immutable byte copy under .ferriscribe-transitions/<uuid>/original/).
    let mut parked = FamilyTransition::begin(data_dir, TransitionKind::NativeRecovery)
        .map_err(|e| AppError::Other(format!("begin recovery transition: {e}")))?;
    let members: [(&str, MemberRole); 3] = [
        ("medical.db", MemberRole::Main),
        ("medical.db-wal", MemberRole::Wal),
        ("medical.db-shm", MemberRole::Shm),
    ];
    parked
        .bind_destination(&members)
        .map_err(|e| AppError::Other(format!("bind destination: {e}")))?;
    // Preserve whatever exists; absent members are recorded name-only.
    parked
        .preserve_original()
        .map_err(|e| AppError::Other(format!("preserve originals: {e}")))?;

    // 4-5. Copy to a tmp sibling and fsync it. Any failure here cleans the
    // tmp and leaves the existing DB (and keychain) untouched.
    if let Err(e) = std::fs::copy(backup, &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AppError::Other(format!("copy backup: {e}")));
    }
    if let Err(e) = std::fs::File::open(&tmp_path).and_then(|f| f.sync_all()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AppError::Other(format!("sync backup copy: {e}")));
    }

    // 6. Swap the replacement in.
    if let Err(e) = std::fs::rename(&tmp_path, &db_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AppError::Other(format!("install backup: {e}")));
    }

    // 7. D4: stale sidecars from the previous DB must not survive next to
    // the replaced file (SQLite would replay old frames against new pages),
    // and removal failures are PROPAGATED — never warn-only success.
    for sidecar in [
        db_path.with_extension("db-shm"),
        db_path.with_extension("db-wal"),
    ] {
        if let Err(e) = std::fs::remove_file(&sidecar)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(AppError::Other(format!(
                "remove sidecar {}: {e}",
                sidecar.display()
            )));
        }
    }

    // 8. Migrate the replacement to an encrypted DB under a fresh key
    // through the D2 family-transition coordinator (held lease), under
    // EXPLICIT RECOVERY AUTHORITY: the parked family's admitted key is
    // preserved under the protected `old` account and the fresh candidate
    // replaces the primary (generation recheck + readback still enforced).
    medical_db::encryption::migrate_plaintext_to_encrypted_with_authority(
        &db_path,
        &maintenance,
        &secrets,
        PRIMARY_ACCOUNT,
        medical_db::encryption::MigrationAuthority::Recovery { admitted_primary },
    )
    .map_err(|e| AppError::Other(format!("migration: {e}")))?;

    // Finalize the recovery transition journal (replacement placed + key
    // committed). Placement and key commitment above are durable and
    // verified (byte copies + readback + generation recheck inside the
    // migration), so a failure here can ONLY mean the journal could not
    // record `final-verified/committed` — the recovery itself did not
    // fail. Returning Err would report the RECOVERY as failed although the
    // recovered database is live, inviting a destructive re-run; silently
    // discarding (`let _ =`) would hide an unfinalized operation. Instead:
    // SURFACE the condition loudly and leave the operation resumable —
    // `FamilyTransition::resume()` re-verifies the actual on-disk members
    // (not the stage label) and `final_verify` is idempotent past
    // `replacement-placed`, so finalization completes on the next resume.
    if let Err(e) = parked.final_verify(&|_| Ok(())) {
        tracing::warn!(
            error = %e,
            operation_id = %parked.operation_id(),
            "recovery completed but the transition journal could not be finalized; \
             the operation stays resumable via FamilyTransition::resume"
        );
    }
    Ok(())
}

/// Wipe the encrypted DB and the keychain entry.
///
/// HONEST RESTART CONTRACT: after `Ok`, a FULL application process restart
/// is required — window reload is NOT Rust reinitialization. The recovery
/// commands deliberately do not claim a ready pool.
///
/// Uses the FamilyTransition coordinator to park the original family
/// before key removal (D7: never key-first/warn-only cleanup). Acquires
/// ExclusiveMaintenance lease to prove no app is running.
///
/// Runs on the blocking pool (keychain OS IPC + file removal), matching
/// [`recover_database_from_path`].
#[tauri::command]
pub async fn recover_database_wipe() -> AppResult<()> {
    let _in_flight = RecoveryInFlightGuard::try_acquire()?;
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let data_dir = data_dir()?;
        recover_database_wipe_at(&data_dir)
    })
    .await
    .map_err(|e| AppError::Other(format!("recovery task join: {e}")))?
}

/// Synchronous core of [`recover_database_wipe`] operating on an explicit
/// data directory. Split out (mirroring `recover_database_from_path_at`)
/// so the D7 park-before-key-removal ordering is provable on isolated
/// synthetic fixtures instead of the operator's real data directory.
fn recover_database_wipe_at(data_dir: &std::path::Path) -> AppResult<()> {
    let db_path = data_dir.join("medical.db");

    // D7: acquire ExclusiveMaintenance lease — refuse if any app
    // or maintenance tool is active.
    let _lease = medical_db::ownership::try_acquire_exclusive(
        data_dir,
        medical_db::ownership::LeaseMode::ExclusiveMaintenance,
    )
    .map_err(|e| AppError::Other(format!("cannot acquire maintenance lease: {e}")))?;

    // Use FamilyTransition to park the original family before
    // removing the key (D7: never key-first/cleanup-only).
    let mut transition = FamilyTransition::begin(data_dir, TransitionKind::Wipe)
        .map_err(|e| AppError::Other(format!("cannot begin wipe transition: {e}")))?;

    // Bind and preserve the original family.
    let members: [(&str, MemberRole); 3] = [
        ("medical.db", MemberRole::Main),
        ("medical.db-wal", MemberRole::Wal),
        ("medical.db-shm", MemberRole::Shm),
    ];
    transition
        .bind_destination(&members)
        .map_err(|e| AppError::Other(format!("bind destination: {e}")))?;
    transition
        .preserve_original()
        .map_err(|e| AppError::Other(format!("preserve originals: {e}")))?;

    // Now that the family is preserved/parked, remove the files and key.
    if db_path.exists() {
        std::fs::remove_file(&db_path).map_err(|e| AppError::Other(format!("remove db: {e}")))?;
    }
    // D4: propagate sidecar removal failures — never warn-only cleanup.
    for sidecar in [
        db_path.with_extension("db-shm"),
        db_path.with_extension("db-wal"),
    ] {
        if let Err(e) = std::fs::remove_file(&sidecar)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(AppError::Other(format!(
                "remove sidecar {}: {e}",
                sidecar.display()
            )));
        }
    }

    // Clean the keychain entry (after parking).
    medical_security::keychain::wipe_db_key()
        .map_err(|e| AppError::Other(format!("wipe keychain: {e}")))?;

    Ok(())
}

/// Returns the current encryption state of the on-disk database.
/// Frontend uses this to display the Settings → Database security panel.
#[tauri::command]
pub async fn database_encryption_status() -> AppResult<serde_json::Value> {
    // Resolve data_dir the same way AppState::initialize does (NOT via
    // tauri::AppHandle::path() which uses the bundle id). canonical_data_dir
    // is the single source of truth (A/DB07 canonical-identity rule).
    let data_dir = crate::state::canonical_data_dir();
    let db_path = data_dir.join("medical.db");

    if !db_path.exists() {
        return Ok(serde_json::json!({ "state": "no-database" }));
    }

    // Header read + keychain round trip are blocking — off the async worker.
    let (plaintext, key_present) = tokio::task::spawn_blocking({
        let db_path = db_path.clone();
        move || -> AppResult<(bool, bool)> {
            let plaintext = medical_db::encryption::is_plaintext_db(&db_path)
                .map_err(|e| AppError::Other(format!("inspect: {e}")))?;
            let key_present = medical_security::keychain::get_db_key()
                .map(|opt| opt.is_some())
                .unwrap_or(false);
            Ok((plaintext, key_present))
        }
    })
    .await
    .map_err(|e| AppError::Other(format!("status task join: {e}")))??;

    Ok(serde_json::json!({
        "state": if plaintext { "plaintext" } else { "encrypted" },
        "key_present": key_present,
    }))
}

/// Resolve the same data directory used by `AppState::initialize` so the
/// recovery commands operate on the file the boot flow will read on the
/// next launch. Do NOT use `tauri::AppHandle::path().app_data_dir()` —
/// that resolves via the bundle identifier and would point at a different
/// directory.
fn data_dir() -> AppResult<PathBuf> {
    Ok(crate::state::canonical_data_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The production code serializes recovery commands through the global
    /// `RECOVERY_IN_FLIGHT` guard; concurrent tests would trip it in each
    /// other nondeterministically. Serialize these tests the same way the
    /// keychain mock does (static mutex), without adding a dependency.
    static RECOVERY_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Fixture: a real plaintext SQLite file (valid header, one table) —
    /// what `is_plaintext_db` expects a user-picked backup to look like.
    fn plaintext_sqlite_file(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("backup.db");
        let conn = rusqlite::Connection::open(&path).expect("create plaintext db");
        conn.execute_batch("CREATE TABLE probe(x); INSERT INTO probe VALUES (42);")
            .expect("seed backup");
        drop(conn);
        assert!(
            medical_db::encryption::is_plaintext_db(&path).expect("inspect"),
            "fixture must pass the is_plaintext gate"
        );
        path
    }

    /// A failed copy must leave the existing DB untouched and no tmp file
    /// behind. The failure is driven deterministically by making the data
    /// dir read-only (the backup still passes the is_plaintext check — it
    /// only needs read permission). Unix-only: the chmod trick does not
    /// apply on Windows filesystems.
    #[cfg(unix)]
    #[test]
    fn failed_copy_leaves_existing_db_intact_and_no_tmp() {
        use std::os::unix::fs::PermissionsExt;

        // Serialize against the other recovery tests (global in-flight
        // guard) and isolate the D6 key-admission read from whatever mock
        // another concurrent test happens to hold.
        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _mock = crate::testutil::KeychainMockGuard::empty();

        let tmp = tempfile::tempdir().expect("tempdir");
        let backup = plaintext_sqlite_file(tmp.path());
        let db_path = tmp.path().join("medical.db");
        std::fs::write(&db_path, b"pre-existing encrypted-ish bytes").expect("seed live db");

        // Read-only data dir: create_dir_all no-ops on the existing dir,
        // the tmp-file copy fails with EACCES (deterministic for non-root).
        let original_mode = std::fs::metadata(tmp.path())
            .expect("data dir metadata")
            .permissions()
            .mode();
        let mut perms = std::fs::metadata(tmp.path())
            .expect("data dir metadata")
            .permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(tmp.path(), perms).expect("chmod read-only");

        let result = recover_database_from_path_at(&backup, tmp.path());

        // Restore writability so the tempdir can clean itself up.
        let mut perms = std::fs::metadata(tmp.path())
            .expect("data dir metadata")
            .permissions();
        perms.set_mode(original_mode);
        std::fs::set_permissions(tmp.path(), perms).expect("chmod restore");

        assert!(result.is_err(), "copy into a read-only dir must fail");
        assert_eq!(
            std::fs::read(&db_path).expect("original still readable"),
            b"pre-existing encrypted-ish bytes",
            "a failed copy must leave the existing DB untouched"
        );
        assert!(
            !tmp.path().join("medical.db.recovery-tmp").exists(),
            "failed copy must clean up its tmp file"
        );
    }

    /// The success path: the backup is swapped in (tmp gone), stale
    /// sidecars are removed, and the result is migrated to an encrypted DB
    /// under the keychain mock's fresh key.
    #[test]
    fn successful_recovery_swaps_db_and_migrates_to_encrypted() {
        // Serialize against the other recovery tests (global in-flight
        // guard — a concurrent holder makes this test's admission refuse).
        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Keychain isolation: the admit + get_or_create round trips route
        // through the mock, never the developer's real keychain.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0x99u8; 32]);

        let tmp = tempfile::tempdir().expect("tempdir");
        let backup = plaintext_sqlite_file(tmp.path());
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).expect("data dir");
        // A stale "previous" DB + sidecar — both replaced/cleared by the
        // recovery.
        std::fs::write(data.join("medical.db"), b"old").expect("old db");
        std::fs::write(data.join("medical.db-wal"), b"stale wal").expect("stale wal");

        recover_database_from_path_at(&backup, &data).expect("recovery succeeds");

        assert!(
            !data.join("medical.db.recovery-tmp").exists(),
            "tmp copy renamed into place"
        );
        assert!(
            !data.join("medical.db-wal").exists(),
            "stale sidecar removed after the swap"
        );
        assert!(
            !medical_db::encryption::is_plaintext_db(&data.join("medical.db"))
                .expect("inspect result"),
            "the swapped-in DB must be migrated to encrypted"
        );

        // D6 replacement semantics: the parked family's pre-existing key
        // (the fixed 0x99.. mock value) must NOT remain the live primary —
        // a fresh candidate was installed under explicit recovery
        // authority, and the old key is retained only under the migration
        // operation's protected account (not the primary account).
        let installed = medical_security::keychain::get_db_key()
            .expect("read primary after recovery")
            .expect("a primary key must exist after recovery");
        assert_ne!(
            installed, [0x99u8; 32],
            "recovery must install a fresh candidate key, not keep the parked family's key"
        );
    }

    /// The non-plaintext guard still rejects encrypted/garbage backups
    /// before anything is touched.
    #[test]
    fn non_plaintext_backup_is_rejected_up_front() {
        // Serialize against the other recovery tests (this test also takes
        // the global in-flight guard before refusing). No keychain mock:
        // the refusal must happen with ZERO secret access.
        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp = tempfile::tempdir().expect("tempdir");
        let backup = tmp.path().join("ciphertext.db");
        std::fs::write(&backup, b"ciphertext bytes without the sqlite magic").expect("write");
        let data = tmp.path().join("data");

        let result = recover_database_from_path_at(&backup, &data);
        assert!(result.is_err());
        assert!(
            !data.join("medical.db").exists(),
            "nothing is installed for a rejected backup"
        );
    }

    /// D7 park-first wipe ordering guard (Q11 ordering-class target):
    /// the db-key entry may only be deleted AFTER the original family has
    /// been preserved under the private transition directory. The probe
    /// provider asserts, at `delete_secret("db-key")` time, that the parked
    /// original already exists byte-identically — a key-first wipe fails
    /// this assertion even though every other step would succeed.
    #[test]
    fn wipe_parks_original_before_key_removal() {
        use medical_security::keychain::{
            self, KeychainResult, SecretProvider, serial_test_lock, with_test_provider,
        };

        struct ParkOrderProbe {
            data_dir: PathBuf,
            original: std::sync::Arc<Vec<u8>>,
            key_deleted: std::sync::Arc<AtomicBool>,
        }
        impl SecretProvider for ParkOrderProbe {
            fn get_secret(&self, _account: &str) -> KeychainResult<Option<[u8; 32]>> {
                Ok(Some([0x44u8; 32]))
            }
            fn set_secret(&self, _account: &str, _key: [u8; 32]) -> KeychainResult<()> {
                Ok(())
            }
            fn delete_secret(&self, account: &str) -> KeychainResult<()> {
                if account == keychain::KEYCHAIN_DB_KEY_ACCOUNT {
                    let root = self
                        .data_dir
                        .join(medical_db::family_transition::TRANSITIONS_DIR_NAME);
                    let parked = std::fs::read_dir(&root)
                        .expect("transitions dir exists at key-removal time")
                        .filter_map(|e| e.ok())
                        .find(|e| {
                            let p = e.path().join("original").join("medical.db");
                            p.is_file()
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "db-key deleted BEFORE the original family was parked \
                                 (key-first wipe): no */original/medical.db under {}",
                                root.display()
                            )
                        })
                        .path()
                        .join("original")
                        .join("medical.db");
                    let bytes = std::fs::read(&parked).expect("read parked original");
                    assert_eq!(
                        bytes, *self.original,
                        "parked original must be byte-identical at key-removal time"
                    );
                    self.key_deleted.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).expect("mkdir data");
        let original: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(data.join("medical.db"), &original).expect("write db");

        let probe = ParkOrderProbe {
            data_dir: data.clone(),
            original: std::sync::Arc::new(original.clone()),
            key_deleted: std::sync::Arc::new(AtomicBool::new(false)),
        };
        let key_deleted = probe.key_deleted.clone();

        // Provider-scope discipline: hold the canonical serial lock across
        // the whole bracket (same pattern as the backup-crate tests).
        let _serial = serial_test_lock();
        with_test_provider(probe, || {
            recover_database_wipe_at(&data).expect("wipe succeeds")
        });

        assert!(
            key_deleted.load(Ordering::SeqCst),
            "wipe must delete the db-key entry"
        );
        assert!(
            !data.join("medical.db").exists(),
            "wipe removes the live database file"
        );
        // The parked original remains recoverable under the private
        // transition directory after the wipe completes.
        let root = data.join(medical_db::family_transition::TRANSITIONS_DIR_NAME);
        let parked_path = std::fs::read_dir(&root)
            .expect("transitions root")
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("original").join("medical.db"))
            .find(|p| p.is_file())
            .expect("parked original retained after wipe");
        let parked = std::fs::read(&parked_path).expect("read parked original after wipe");
        assert_eq!(parked, original, "parked original bytes survive the wipe");
    }

    /// Q2: both managed recovery commands refuse — AlreadyHeld (a recovery
    /// is already in flight) and Ready (the running app holds AppOwner) —
    /// BEFORE any filesystem or secret effect: ZERO provider get/set/delete,
    /// no private transition directory created, live DB bytes untouched.
    /// After release, the same-process retry works (valid positive).
    #[test]
    fn ready_or_already_held_recovery_refuses_before_any_secret_or_file_effect() {
        use medical_security::keychain::{
            KeychainResult, SecretProvider, TestProvider, serial_test_lock, with_test_provider,
        };
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        struct CountingProbe {
            gets: Arc<AtomicUsize>,
            sets: Arc<AtomicUsize>,
            deletes: Arc<AtomicUsize>,
        }
        impl SecretProvider for CountingProbe {
            fn get_secret(&self, _account: &str) -> KeychainResult<Option<[u8; 32]>> {
                self.gets.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            }
            fn set_secret(&self, _account: &str, _key: [u8; 32]) -> KeychainResult<()> {
                self.sets.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn delete_secret(&self, _account: &str) -> KeychainResult<()> {
                self.deletes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp = tempfile::tempdir().expect("tempdir");
        let backup = plaintext_sqlite_file(tmp.path());
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).expect("mkdir data");
        let original = b"live encrypted-ish bytes".to_vec();
        std::fs::write(data.join("medical.db"), &original).expect("write live db");

        let probe = CountingProbe {
            gets: Arc::new(AtomicUsize::new(0)),
            sets: Arc::new(AtomicUsize::new(0)),
            deletes: Arc::new(AtomicUsize::new(0)),
        };
        let (gets, sets, deletes) = (
            probe.gets.clone(),
            probe.sets.clone(),
            probe.deletes.clone(),
        );

        let assert_zero_effect = |phase: &str| {
            assert_eq!(gets.load(Ordering::SeqCst), 0, "{phase}: zero gets");
            assert_eq!(sets.load(Ordering::SeqCst), 0, "{phase}: zero sets");
            assert_eq!(deletes.load(Ordering::SeqCst), 0, "{phase}: zero deletes");
            assert!(
                !data
                    .join(medical_db::family_transition::TRANSITIONS_DIR_NAME)
                    .exists(),
                "{phase}: a refused command must not create a transition directory"
            );
            assert_eq!(
                std::fs::read(data.join("medical.db")).expect("live db readable"),
                original,
                "{phase}: live DB bytes must be untouched by a refused command"
            );
        };

        // Provider-scope discipline: hold the canonical serial lock across
        // the whole bracket (same pattern as the backup-crate tests).
        let _provider_serial = serial_test_lock();

        // — AlreadyHeld: the in-flight shell refuses the from-path command
        //   (the guard sits inside `recover_database_from_path_at`; the
        //   wipe seam is guarded by its public wrapper, so the AlreadyHeld
        //   leg exercises from-path here and BOTH commands on the Ready
        //   lease leg below). —
        RECOVERY_IN_FLIGHT.store(true, Ordering::SeqCst);
        with_test_provider(probe, || {
            let err = recover_database_from_path_at(&backup, &data)
                .expect_err("from-path: AlreadyHeld must refuse");
            assert!(
                err.to_string().contains("already in progress"),
                "from-path: AlreadyHeld refusal must name the cause, got: {err}"
            );
        });
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);
        assert_zero_effect("AlreadyHeld");

        // — Ready: the running app holds AppOwner; ExclusiveMaintenance
        //   acquisition must refuse BOTH commands before any work. —
        {
            let _app_owner = medical_db::ownership::try_acquire_exclusive(
                &data,
                medical_db::ownership::LeaseMode::AppOwner,
            )
            .expect("hold AppOwner in test");
            with_test_provider(
                CountingProbe {
                    gets: gets.clone(),
                    sets: sets.clone(),
                    deletes: deletes.clone(),
                },
                || {
                    for (name, result) in [
                        ("from-path", recover_database_from_path_at(&backup, &data)),
                        ("wipe", recover_database_wipe_at(&data)),
                    ] {
                        let err = result.expect_err("{name}: Ready must refuse");
                        assert!(
                            err.to_string().contains("lease"),
                            "{name}: Ready refusal must name the lease conflict, got: {err}"
                        );
                    }
                },
            );
        }
        assert_zero_effect("Ready");

        // — Release-then-valid-positive: with the lease released and no
        //   recovery in flight, the SAME caller succeeds in-process. —
        with_test_provider(TestProvider::fixed_db_key([0x55u8; 32]), || {
            recover_database_from_path_at(&backup, &data)
                .expect("retry after release must succeed");
        });
        assert!(
            !medical_db::encryption::is_plaintext_db(&data.join("medical.db")).expect("inspect"),
            "retry after release swaps in and migrates the backup"
        );
    }

    #[test]
    fn recovery_exit_gate_refuses_managed_app_state_and_serializes_both_orders() {
        let _guard = medical_security::keychain::serial_test_lock();
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);

        // 1. Managed AppState is always refused without touching the gate.
        let err = reserve_recovery_exit_gate(true)
            .err()
            .expect("managed AppState must be refused");
        assert!(
            err.to_string()
                .contains("only allowed outside normal app mode")
        );
        assert!(!RECOVERY_IN_FLIGHT.load(Ordering::SeqCst));

        // 2. Order A: recovery operation holds the gate → exit/restart refused.
        {
            let _recovery_gate = RecoveryInFlightGuard::try_acquire().expect("acquire recovery");
            let err = reserve_recovery_exit_gate(false)
                .err()
                .expect("exit must be refused while recovery holds gate");
            assert!(err.to_string().contains("already in progress"));
        }
        assert!(!RECOVERY_IN_FLIGHT.load(Ordering::SeqCst));

        // 3. Order B: exit reserves and forgets the gate → late recovery refused.
        let exit_gate = reserve_recovery_exit_gate(false).expect("exit acquires gate");
        std::mem::forget(exit_gate);
        assert!(RECOVERY_IN_FLIGHT.load(Ordering::SeqCst));
        let err = RecoveryInFlightGuard::try_acquire()
            .err()
            .expect("recovery must be refused once exit owns the closed gate");
        assert!(err.to_string().contains("already in progress"));

        // Reset static gate for subsequent tests in the same binary.
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}
