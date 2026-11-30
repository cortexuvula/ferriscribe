//! Owned, nonclinical migration/refusal inputs and actual recovery readback.
//! Fixture preparation is not a recovery result; the real command does repair.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::Manager;
static BUSY_READER: Mutex<Option<rusqlite::Connection>> = Mutex::new(None);
const ID: &str = "19000000-0000-4000-8000-000000000005";
const TEXT: &str = "SYNTHETIC_STAGE19_RECOVERY_PAYLOAD";
pub(crate) fn is_case(case: &str) -> bool {
    [
        "migration_busy_retry",
        "migration_wrong_key",
        "migration_corrupt",
        "migration_future_history",
    ]
    .contains(&case)
}
fn seed(path: &Path, key: Option<[u8; 32]>) -> Result<(), String> {
    use medical_db::recordings::RecordingsRepo;
    let db = medical_db::Database::open(path, key).map_err(|_| "STAGE19_RECOVERY_SEED_DB")?;
    let mut rec = medical_core::types::recording::Recording::new(
        "synthetic-recovery.wav",
        path.parent()
            .ok_or("STAGE19_RECOVERY_PARENT")?
            .join("recordings/synthetic-recovery.wav"),
    );
    rec.id = uuid::Uuid::parse_str(ID).map_err(|_| "STAGE19_RECOVERY_ID")?;
    rec.transcript = Some(TEXT.into());
    let conn = db.conn().map_err(|_| "STAGE19_RECOVERY_SEED_CONN")?;
    RecordingsRepo::insert(&conn, &rec).map_err(|_| "STAGE19_RECOVERY_SEED_ROW")?;
    drop(conn);
    drop(db);
    Ok(())
}
fn family(dir: &Path) -> Result<std::collections::BTreeMap<String, String>, String> {
    let mut out = std::collections::BTreeMap::new();
    for name in ["medical.db", "medical.db-wal", "medical.db-shm"] {
        let p = dir.join(name);
        if p.try_exists().map_err(|_| "STAGE19_RECOVERY_FAMILY_STAT")? {
            out.insert(
                name.into(),
                hex::encode(Sha256::digest(
                    std::fs::read(p).map_err(|_| "STAGE19_RECOVERY_FAMILY_READ")?,
                )),
            );
        }
    }
    Ok(out)
}
fn prepare_at(root: &Path, case: &str) -> Result<Option<rusqlite::Connection>, String> {
    if !is_case(case) {
        return Ok(None);
    }
    let marker = root.join("recovery-fixture.json");
    if marker.exists() {
        return Ok(None);
    }
    let data = root.join("data");
    std::fs::create_dir_all(&data).map_err(|_| "STAGE19_RECOVERY_DIR")?;
    let _maintenance = medical_db::ownership::try_acquire_exclusive(
        &data,
        medical_db::ownership::LeaseMode::ExclusiveMaintenance,
    )
    .map_err(|_| "STAGE19_RECOVERY_FIXTURE_MAINTENANCE")?;
    let db = data.join("medical.db");
    if db.exists() {
        return Err("STAGE19_RECOVERY_FIXTURE_NO_CLOBBER".into());
    }
    seed(&root.join("recovery-backup.db"), None)?;
    seed(
        &db,
        if case == "migration_busy_retry" {
            None
        } else if case == "migration_wrong_key" {
            Some([42; 32])
        } else {
            Some([31; 32])
        },
    )?;
    let reader = if case == "migration_busy_retry" {
        let writer = rusqlite::Connection::open(&db).map_err(|_| "STAGE19_BUSY_WRITER")?;
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .map_err(|_| "STAGE19_BUSY_WAL")?;
        let reader = rusqlite::Connection::open(&db).map_err(|_| "STAGE19_BUSY_READER")?;
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM recordings;")
            .map_err(|_| "STAGE19_BUSY_READ_TRANSACTION")?;
        writer
            .execute(
                "UPDATE recordings SET filename='synthetic-committed-wal.wav' WHERE id=?1",
                [ID],
            )
            .map_err(|_| "STAGE19_BUSY_WAL_COMMIT")?;
        drop(writer);
        Some(reader)
    } else {
        if case != "migration_wrong_key" {
            let c = rusqlite::Connection::open(&db).map_err(|_| "STAGE19_RECOVERY_SCHEMA_OPEN")?;
            medical_db::encryption::apply_pragma_key(&c, &[31; 32])
                .map_err(|_| "STAGE19_RECOVERY_SCHEMA_KEY")?;
            if case == "migration_corrupt" {
                c.execute_batch(
                    "DROP TABLE schema_version; CREATE TABLE schema_version(version INTEGER);",
                )
                .map_err(|_| "STAGE19_RECOVERY_CORRUPT_HISTORY")?;
            } else {
                c.execute(
                    "INSERT INTO schema_version(version,name) VALUES(999,'stage19_future')",
                    [],
                )
                .map_err(|_| "STAGE19_RECOVERY_FUTURE_HISTORY")?;
            }
        }
        None
    };
    let protected = root.join("protected-recovery-input");
    std::fs::create_dir(&protected).map_err(|_| "STAGE19_RECOVERY_PROTECT_DIR")?;
    let hashes = family(&data)?;
    for name in hashes.keys() {
        std::fs::copy(data.join(name), protected.join(name))
            .map_err(|_| "STAGE19_RECOVERY_PRESERVE")?;
    }
    let marker_body = serde_json::to_vec(&hashes).map_err(|_| "STAGE19_RECOVERY_BINDING")?;
    std::fs::write(marker, marker_body).map_err(|_| "STAGE19_RECOVERY_MARKER")?;
    if family(&protected)? != hashes {
        return Err("STAGE19_RECOVERY_PRESERVATION_MISMATCH".into());
    }
    Ok(reader)
}
pub(crate) fn prepare() -> Result<(), String> {
    let r = super::launch::get();
    let reader = prepare_at(&r.admission.owned_root, &r.config.case_id)?;
    *BUSY_READER.lock().map_err(|_| "STAGE19_BUSY_LOCK")? = reader;
    Ok(())
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Plan {
    pub backup_path: PathBuf,
    pub completed_before_boot: bool,
}
#[tauri::command]
pub(crate) fn stage19_recovery_plan(webview: tauri::Webview) -> Result<Plan, String> {
    let r = super::launch::get();
    if webview.label() != "main" || !is_case(&r.config.case_id) {
        return Err("STAGE19_RECOVERY_SCOPE".into());
    }
    Ok(Plan {
        backup_path: r.admission.owned_root.join("recovery-backup.db"),
        completed_before_boot: r
            .admission
            .owned_root
            .join("recovery-complete.json")
            .exists(),
    })
}
#[tauri::command]
pub(crate) fn stage19_recovery_refusal(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    rendered: bool,
    ipc_refused: bool,
) -> Result<(), String> {
    use std::io::Write;
    let r = super::launch::get();
    if webview.label() != "main"
        || !rendered
        || !ipc_refused
        || !is_case(&r.config.case_id)
        || app.try_state::<crate::state::AppState>().is_some()
        || medical_security::keychain::synthetic_os_attempts() != 0
    {
        return Err("STAGE19_RECOVERY_NATIVE_REFUSAL_REQUIRED".into());
    }
    let recovery = app
        .state::<std::sync::Arc<crate::state::RecoveryState>>()
        .get()
        .is_some();
    let fatal = app
        .state::<std::sync::Arc<crate::state::FatalErrorState>>()
        .get()
        .is_some();
    if recovery != (r.config.case_id == "migration_busy_retry") || fatal == recovery {
        return Err("STAGE19_ACTUAL_RECOVERY_OR_FATAL_SURFACE_REQUIRED".into());
    }
    let key = if r.config.case_id == "migration_busy_retry" {
        None
    } else if r.config.case_id == "migration_wrong_key" {
        Some([42; 32])
    } else {
        Some([31; 32])
    };
    let c = rusqlite::Connection::open_with_flags(
        super::launch::data_dir().join("medical.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|_| "STAGE19_REFUSED_FAMILY_OPEN")?;
    if let Some(key) = key {
        medical_db::encryption::apply_pragma_key(&c, &key)
            .map_err(|_| "STAGE19_REFUSED_FAMILY_KEY")?;
    }
    let value: String = c
        .query_row(
            "SELECT transcript FROM recordings WHERE id=?1",
            [ID],
            |row| row.get(0),
        )
        .map_err(|_| "STAGE19_REFUSED_FAMILY_PAYLOAD")?;
    if value != TEXT {
        return Err("STAGE19_REFUSED_FAMILY_COMMITTED_PAYLOAD_REQUIRED".into());
    }
    if r.config.case_id == "migration_busy_retry" {
        let filename: String = c
            .query_row("SELECT filename FROM recordings WHERE id=?1", [ID], |row| {
                row.get(0)
            })
            .map_err(|_| "STAGE19_REFUSED_WAL_COMMIT_READ")?;
        if filename != "synthetic-committed-wal.wav" {
            return Err("STAGE19_BUSY_COMMITTED_WAL_SURVIVES".into());
        }
    }
    let row = serde_json::json!({"schema_version":"stage19_native_recovery_refusal/v1","case_id":r.config.case_id,"run_id":r.admission.run_id,"recovery_surface":recovery,"fatal_surface":fatal,"committed_payload_preserved":true,"ipc_refused":ipc_refused,"rendered":rendered,"os_secret_attempts":0});
    let mut f = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(r.admission.owned_root.join("recovery-refusal.json"))
        .map_err(|_| "STAGE19_RECOVERY_REFUSAL_REPORT")?;
    f.write_all(&serde_json::to_vec(&row).map_err(|_| "STAGE19_RECOVERY_REFUSAL_ENCODING")?)
        .and_then(|_| f.sync_all())
        .map_err(|_| "STAGE19_RECOVERY_REFUSAL_SYNC")?;
    Ok(())
}
#[tauri::command]
pub(crate) fn stage19_release_busy(webview: tauri::Webview) -> Result<(), String> {
    if webview.label() != "main" || !is_case(&super::launch::get().config.case_id) {
        return Err("STAGE19_RECOVERY_SCOPE".into());
    }
    let reader = BUSY_READER.lock().map_err(|_| "STAGE19_BUSY_LOCK")?.take();
    if let Some(reader) = reader {
        reader
            .execute_batch("ROLLBACK")
            .map_err(|_| "STAGE19_BUSY_RELEASE")?;
        drop(reader);
    }
    Ok(())
}
fn read_recovered(root: &Path, key: [u8; 32]) -> Result<bool, String> {
    let path = root.join("data/medical.db");
    let mut header = [0_u8; 16];
    use std::io::Read;
    std::fs::File::open(&path)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(|_| "STAGE19_RECOVERY_HEADER")?;
    if header == *b"SQLite format 3\0" {
        return Err("STAGE19_RECOVERY_ENCRYPTION_REQUIRED".into());
    }
    let c =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| "STAGE19_RECOVERY_READONLY_OPEN")?;
    medical_db::encryption::apply_pragma_key(&c, &key).map_err(|_| "STAGE19_RECOVERY_READ_KEY")?;
    let value: String = c
        .query_row("SELECT transcript FROM recordings WHERE id=?1", [ID], |r| {
            r.get(0)
        })
        .map_err(|_| "STAGE19_RECOVERY_READ_PAYLOAD")?;
    Ok(value == TEXT)
}
#[tauri::command]
pub(crate) fn stage19_recovery_complete(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    rendered: bool,
) -> Result<(), String> {
    use std::io::Write;
    let r = super::launch::get();
    if webview.label() != "main" || !rendered || !is_case(&r.config.case_id) {
        return Err("STAGE19_RECOVERY_SCOPE".into());
    }
    let key = r
        .secrets
        .lock()
        .map_err(|_| "STAGE19_RECOVERY_KEY_LOCK")?
        .get(medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT)
        .copied()
        .ok_or("STAGE19_RECOVERY_KEY_MISSING")?;
    if !read_recovered(&r.admission.owned_root, key)? {
        return Err("STAGE19_RECOVERY_FULL_PAYLOAD_REQUIRED".into());
    }
    let before: std::collections::BTreeMap<String, String> = serde_json::from_slice(
        &std::fs::read(r.admission.owned_root.join("recovery-fixture.json"))
            .map_err(|_| "STAGE19_RECOVERY_BINDING_READ")?,
    )
    .map_err(|_| "STAGE19_RECOVERY_BINDING_SHAPE")?;
    if family(&r.admission.owned_root.join("protected-recovery-input"))? != before
        || medical_security::keychain::synthetic_os_attempts() != 0
    {
        return Err("STAGE19_RECOVERY_PROTECTED_INPUT_REQUIRED".into());
    }
    let ready = app.try_state::<crate::state::AppState>().is_some();
    let name = if ready {
        format!("recovery-reboot-{}.json", std::process::id())
    } else {
        "recovery-complete.json".into()
    };
    let row = serde_json::json!({"schema_version":"stage19_native_recovery/v1","case_id":r.config.case_id,"run_id":r.admission.run_id,"ready_after_full_process_boot":ready,"encrypted_payload_read":true,"protected_family_exact":true,"os_secret_attempts":0,"rendered":rendered});
    let mut f = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(r.admission.owned_root.join(name))
        .map_err(|_| "STAGE19_RECOVERY_REPORT_CREATE")?;
    f.write_all(&serde_json::to_vec(&row).map_err(|_| "STAGE19_RECOVERY_REPORT_ENCODE")?)
        .and_then(|_| f.sync_all())
        .map_err(|_| "STAGE19_RECOVERY_REPORT_SYNC")?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage19_recovery_fixture_is_nonreseeding_and_protected() {
        for case in [
            "migration_busy_retry",
            "migration_wrong_key",
            "migration_corrupt",
            "migration_future_history",
        ] {
            let root = tempfile::tempdir().unwrap();
            let reader = prepare_at(root.path(), case).unwrap();
            let protected = family(&root.path().join("protected-recovery-input")).unwrap();
            assert!(!protected.is_empty());
            assert!(prepare_at(root.path(), case).unwrap().is_none());
            assert_eq!(
                family(&root.path().join("protected-recovery-input")).unwrap(),
                protected
            );
            drop(reader);
        }
    }
}
