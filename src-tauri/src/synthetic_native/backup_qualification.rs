//! Fixed fixture preparation and production coverage/sidecar postconditions.
use super::*;
use medical_backup::coverage::BackupScope;
use medical_backup::snapshot::{BuildOptions, StagingMode, build_snapshot};
use medical_core::types::Recording;
use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
use std::os::unix::fs::OpenOptionsExt;
fn options(data: &Path, out: &Path, key: [u8; 32], scope: BackupScope) -> BuildOptions {
    BuildOptions {
        db_path: data.join("medical.db"),
        recordings_dir: data.join("recordings"),
        keystore_path: None,
        dest_dir: out.into(),
        db_key: key,
        wrapping_key: WRAP,
        staging: StagingMode::PrivateCopy,
        scope,
        staging_root: None,
        capacity_probe: None,
        capture_observer: None,
    }
}
pub(super) fn coverage(
    db: &medical_db::Database,
    data: &Path,
    root: &Path,
    owner: &medical_db::ownership::DataDirLease,
) -> Result<serde_json::Value, String> {
    for name in [
        "coverage-device",
        "coverage-library",
        "coverage-unknown",
        "coverage-db-only",
    ] {
        std::fs::create_dir(root.join(name)).map_err(|_| "STAGE19_COVERAGE_OUTPUT_DIR")?;
    }
    let conn = db.conn().map_err(|_| "STAGE19_COVERAGE_CONNECTION")?;
    let remote = super::super::fixtures::RECORDINGS[1];
    AudioArtifactsRepo::apply_remote_declaration(
        &conn,
        &remote,
        Obl::Required,
        Some("SYNTHETIC_POSITIVE_REMOTE_DECLARATION".into()),
    )
    .map_err(|_| "STAGE19_REMOTE_EVIDENCE")?;
    let pending = Recording::new("SYNTHETIC_PENDING.wav", data.join("recordings/pending.enc"));
    RecordingsRepo::insert(&conn, &pending).map_err(|_| "STAGE19_PENDING_ROW")?;
    let reservation = AudioArtifactsRepo::reserve(
        &conn,
        &pending.id,
        Obl::Required,
        Pl::RequiredHere,
        Ev::MobileReceive,
        None,
    )
    .map_err(|_| "STAGE19_PENDING_RESERVATION")?;
    AudioArtifactsRepo::publish_binding(
        &conn,
        &pending.id,
        &pending.audio_path,
        None,
        &reservation.generation,
        Ev::MobileReceive,
        None,
    )
    .map_err(|_| "STAGE19_PENDING_BINDING")?;
    let ghost = uuid::Uuid::new_v4();
    AudioArtifactsRepo::reserve(
        &conn,
        &ghost,
        Obl::Required,
        Pl::RequiredHere,
        Ev::MobileReceive,
        None,
    )
    .map_err(|_| "STAGE19_ROWLESS_RESERVATION")?;
    drop(conn);
    let receipt = build_snapshot(
        &options(
            data,
            &root.join("coverage-device"),
            DB_KEY,
            BackupScope::Device,
        ),
        owner,
    )
    .map_err(|_| "STAGE19_DEVICE_CAPTURE")?;
    let summary = receipt
        .coverage_summary
        .ok_or("STAGE19_COVERAGE_REQUIRED")?;
    if !summary.device_qualifies()
        || summary.excluded_remote != 1
        || summary.pending != 1
        || summary.pending_reservations != 1
        || summary.unknown != 0
        || summary.missing_required != 0
    {
        return Err("STAGE19_COUNTED_EXCLUSIONS_ONLY_DEVICE_QUALIFICATION".into());
    }
    let library = build_snapshot(
        &options(
            data,
            &root.join("coverage-library"),
            DB_KEY,
            BackupScope::Library,
        ),
        owner,
    )
    .map_err(|_| "STAGE19_LIBRARY_CAPTURE")?;
    if library
        .coverage_summary
        .as_ref()
        .is_none_or(|s| s.device_qualifies() || s.diagnostic().is_none())
    {
        return Err("STAGE19_LIBRARY_MUST_REJECT_REMOTE_PENDING".into());
    }
    let unknown = Recording::new(
        "SYNTHETIC_UNDECLARED.wav",
        data.join("recordings/undeclared.enc"),
    );
    let conn = db.conn().map_err(|_| "STAGE19_UNKNOWN_CONNECTION")?;
    RecordingsRepo::insert(&conn, &unknown).map_err(|_| "STAGE19_UNKNOWN_ROW")?;
    drop(conn);
    let blocked = build_snapshot(
        &options(
            data,
            &root.join("coverage-unknown"),
            DB_KEY,
            BackupScope::Device,
        ),
        owner,
    )
    .map_err(|_| "STAGE19_UNKNOWN_CAPTURE")?;
    if blocked
        .coverage_summary
        .as_ref()
        .is_none_or(|s| s.device_qualifies() || s.unknown != 1 || s.diagnostic().is_none())
    {
        return Err("STAGE19_UNKNOWN_MUST_BLOCK_DEVICE".into());
    }
    let limited = build_snapshot(
        &options(
            data,
            &root.join("coverage-db-only"),
            DB_KEY,
            BackupScope::DbOnly,
        ),
        owner,
    )
    .map_err(|_| "STAGE19_LIMITED_CAPTURE")?;
    if limited
        .coverage_summary
        .as_ref()
        .is_none_or(|s| s.scope != "DB_ONLY" || s.device_qualifies())
    {
        return Err("STAGE19_DB_ONLY_MUST_REMAIN_LIMITED".into());
    }
    mark(8);
    Ok(
        serde_json::json!({"device":summary,"library_rejected":true,"unknown_blocks_device":true,"db_only_limited":true,"target_verification_inferred":false}),
    )
}
#[tauri::command]
pub(crate) async fn stage19_coverage_controls(
    app: tauri::AppHandle,
    webview: tauri::Webview,
) -> Result<serde_json::Value, String> {
    scope(&webview)?;
    let root = super::super::launch::get().admission.owned_root.clone();
    tokio::task::spawn_blocking(move || {
        let s = app.state::<crate::state::AppState>();
        coverage(&s.db, &s.data_dir, &root, &s._data_dir_ownership)
    })
    .await
    .map_err(|_| "STAGE19_COVERAGE_JOIN")?
}
fn prepare_sidecar(root: &Path) -> Result<(), String> {
    use std::io::Write;
    let source = root.join("sidecar-source");
    std::fs::create_dir(&source).map_err(|_| "STAGE19_SIDECAR_SOURCE")?;
    std::fs::create_dir(root.join("sidecar-build")).map_err(|_| "STAGE19_SIDECAR_BUILD_DIR")?;
    let lease = try_acquire_exclusive(&source, LeaseMode::AppOwner)
        .map_err(|_| "STAGE19_SIDECAR_SOURCE_OWNER")?;
    let db = medical_db::Database::open(&source.join("medical.db"), Some([42; 32]))
        .map_err(|_| "STAGE19_SIDECAR_SOURCE_DB")?;
    super::super::fixtures::seed(&db, &source)?;
    std::fs::create_dir(source.join("recordings")).map_err(|_| "STAGE19_SIDECAR_AUDIO_DIR")?;
    let conn = db.conn().map_err(|_| "STAGE19_SIDECAR_AUDIO_FREE_CONN")?;
    for id in super::super::fixtures::RECORDINGS {
        AudioArtifactsRepo::apply_remote_declaration(&conn, &id, Obl::ExplicitNone, None)
            .map_err(|_| "STAGE19_SIDECAR_AUDIO_FREE_DECLARATION")?;
    }
    drop(conn);
    let receipt = build_snapshot(
        &options(
            &source,
            &root.join("sidecar-build"),
            [42; 32],
            BackupScope::Device,
        ),
        &lease,
    )
    .map_err(|_| "STAGE19_SIDECAR_SNAPSHOT")?;
    std::fs::rename(
        root.join("sidecar-build").join(receipt.snapshot_id),
        root.join("snapshot"),
    )
    .map_err(|_| "STAGE19_SIDECAR_SNAPSHOT_PLACE")?;
    drop(db);
    drop(lease);
    let dest = root.join("alternate");
    std::fs::create_dir(&dest).map_err(|_| "STAGE19_SIDECAR_DEST")?;
    let dest_lease = try_acquire_exclusive(&dest, LeaseMode::AppOwner)
        .map_err(|_| "STAGE19_SIDECAR_DEST_OWNER")?;
    let old = medical_db::Database::open(&dest.join("medical.db"), Some([41; 32]))
        .map_err(|_| "STAGE19_SIDECAR_OLD_DB")?;
    super::super::fixtures::seed(&old, &dest)?;
    drop(old);
    drop(dest_lease);
    let mut f = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dest.join("protected-old-audio.enc"))
        .map_err(|_| "STAGE19_PROTECTED_OLD_AUDIO")?;
    let old_audio = medical_security::file_crypto::encrypt_bytes_with_key(
        &medical_security::file_crypto::derive_file_key(&[41; 32]),
        &wav()?,
    )
    .map_err(|_| "STAGE19_OLD_AUDIO_ENCRYPT")?;
    f.write_all(&old_audio)
        .and_then(|_| f.sync_all())
        .map_err(|_| "STAGE19_PROTECTED_AUDIO_SYNC")?;
    let mut escrow = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(root.join("escrow.txt"))
        .map_err(|_| "STAGE19_SYNTHETIC_ESCROW")?;
    let value = WRAP.iter().map(|b| format!("{b:02x}")).collect::<String>();
    escrow
        .write_all(value.as_bytes())
        .and_then(|_| escrow.sync_all())
        .map_err(|_| "STAGE19_ESCROW_SYNC")?;
    mark(64);
    Ok(())
}
#[tauri::command]
pub(crate) async fn stage19_prepare_sidecar(
    app: tauri::AppHandle,
    webview: tauri::Webview,
) -> Result<(), String> {
    scope(&webview)?;
    let root = super::super::launch::get().admission.owned_root.clone();
    tokio::task::spawn_blocking(move || {
        let _state = app.state::<crate::state::AppState>();
        prepare_sidecar(&root)
    })
    .await
    .map_err(|_| "STAGE19_SIDECAR_FIXTURE_JOIN")?
}
#[tauri::command]
pub(crate) fn stage19_sidecar_ready(webview: tauri::Webview) -> Result<bool, String> {
    scope(&webview)?;
    Ok(super::super::launch::get()
        .admission
        .owned_root
        .join("sidecar-placed.signal")
        .try_exists()
        .map_err(|_| "STAGE19_SIDECAR_SIGNAL")?)
}
#[tauri::command]
pub(crate) async fn stage19_sidecar_readback(webview: tauri::Webview) -> Result<(), String> {
    scope(&webview)?;
    let root = &super::super::launch::get().admission.owned_root;
    let dest = root.join("alternate");
    let db = medical_db::Database::open(&dest.join("medical.db"), Some([42; 32]))
        .map_err(|_| "STAGE19_SIDECAR_REAL_ENCRYPTED_RESTORE_REQUIRED")?;
    let preserved = if super::super::launch::get().config.case_id == "restore_skip" {
        root.join("alternate-preimage")
    } else {
        dest.clone()
    };
    let old_audio = std::fs::read(preserved.join("protected-old-audio.enc"))
        .map_err(|_| "STAGE19_PROTECTED_AUDIO_READ")?;
    let authenticated = medical_security::file_crypto::decrypt_bytes_with_key(
        &medical_security::file_crypto::derive_file_key(&[41; 32]),
        &old_audio,
    )
    .map_err(|_| "STAGE19_PROTECTED_OLD_AUDIO_AUTH")?;
    if super::super::readback::observe(&db)?.table_rows["recordings"] != 2
        || authenticated != wav()?
    {
        return Err("STAGE19_SIDECAR_ROWS_AND_OLD_AUDIO_REQUIRED".into());
    }
    mark(128);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage19_native_sidecar_fixture_has_different_source_and_destination_keys() {
        let root = tempfile::tempdir().unwrap();
        prepare_sidecar(root.path()).unwrap();
        assert!(
            medical_db::Database::open(&root.path().join("alternate/medical.db"), Some([41; 32]))
                .is_ok()
        );
        let check = medical_backup::drill::run_drill_with_scratch_root(
            &root.path().join("snapshot"),
            &WRAP,
            &root.path().join("drill"),
        );
        assert!(check.passed);
    }
}
