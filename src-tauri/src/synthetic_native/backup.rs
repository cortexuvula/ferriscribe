//! Actual native IPC -> encrypted capture/target drill -> purge -> restore.
//! Only fixed synthetic roots/keys/artifacts; no inference or live configuration.
#[path = "backup_qualification.rs"]
pub(crate) mod qualification;
use medical_db::audio_artifacts::{
    AudioArtifactsRepo, AudioObligation as Obl, AudioPlacement as Pl, EvidenceCategory as Ev,
    VerifiedAeadEvidence,
};
use medical_db::cleanup_intent::CleanupIntent;
use medical_db::recordings::RecordingsRepo;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tauri::Manager;
const DB_KEY: [u8; 32] = [31; 32];
const WRAP: [u8; 32] = [43; 32];
static QUALIFIED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
fn mark(bit: u8) {
    QUALIFIED.fetch_or(bit, std::sync::atomic::Ordering::SeqCst);
}
#[tauri::command]
pub(crate) fn stage19_backup_phase(
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
    phase: String,
    rendered: bool,
) -> Result<(), String> {
    scope(&webview)?;
    let runtime = super::launch::get();
    let required = match (runtime.config.case_id.as_str(), phase.as_str()) {
        ("backup_purge_restore", "backup_complete") => 1 | 2 | 16 | 32,
        ("backup_failed_target_anchor", "backup_complete") => 1 | 2 | 4,
        ("backup_unknown_pending_remote", "backup_complete") => 1 | 2 | 8,
        (
            "restore_skip" | "restore_forced_no_key_install" | "restore_key_failure_resume",
            "sidecar_fixture_ready",
        ) => 64,
        ("restore_skip" | "restore_forced_no_key_install", "sidecar_readback_complete") => 64 | 128,
        _ => return Err("STAGE19_BACKUP_PHASE_SCOPE".into()),
    };
    let observed = QUALIFIED.load(std::sync::atomic::Ordering::SeqCst);
    if observed & required != required
        || !rendered
        || medical_security::keychain::synthetic_os_attempts() != 0
    {
        return Err("STAGE19_BACKUP_CORE_OBSERVATIONS_MISSING".into());
    }
    let db = super::readback::observe(&state.db)?;
    let report = serde_json::json!({"schema_version":"stage19_native_backup/v1","case_id":runtime.config.case_id,"run_id":runtime.admission.run_id,"binary_sha256":runtime.admission.binary.sha256,"phase":phase,"rendered":rendered,"qualified_bits":observed,"required_bits":required,"database":db,"os_secret_attempts":0});
    std::fs::write(
        runtime
            .admission
            .owned_root
            .join(format!("backup-phase-{phase}-{}.json", std::process::id())),
        serde_json::to_vec(&report).map_err(|_| "STAGE19_BACKUP_REPORT_ENCODING")?,
    )
    .map_err(|_| "STAGE19_BACKUP_REPORT_WRITE".into())
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Capture {
    snapshot_id: String,
    logical_digest: String,
    draft_count: u64,
    receipt_count: u64,
}
static CAPTURE: OnceLock<Mutex<Option<Capture>>> = OnceLock::new();
fn saved() -> &'static Mutex<Option<Capture>> {
    CAPTURE.get_or_init(|| Mutex::new(None))
}
struct PurgeGate {
    entered: tokio::sync::Notify,
    intents: Mutex<Option<Vec<CleanupIntent>>>,
    release: std::sync::mpsc::SyncSender<()>,
    wait: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}
static PURGE: OnceLock<PurgeGate> = OnceLock::new();
fn scope(webview: &tauri::Webview) -> Result<(), String> {
    if webview.label() != "main"
        || ![
            "backup_purge_restore",
            "backup_failed_target_anchor",
            "backup_unknown_pending_remote",
            "restore_skip",
            "restore_forced_no_key_install",
            "restore_key_failure_resume",
        ]
        .contains(&super::launch::get().config.case_id.as_str())
    {
        return Err("STAGE19_BACKUP_SCOPE".into());
    }
    Ok(())
}
fn audio_path(data: &Path) -> PathBuf {
    data.join("recordings/stage19-required.enc")
}
fn wav() -> Result<Vec<u8>, String> {
    let mut out = std::io::Cursor::new(Vec::new());
    {
        let mut w = hound::WavWriter::new(
            &mut out,
            hound::WavSpec {
                channels: 1,
                sample_rate: 16000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .map_err(|_| "STAGE19_WAV_HEADER")?;
        for n in [0_i16, 12, -12, 0, 0, 12, -12, 0] {
            w.write_sample(n).map_err(|_| "STAGE19_WAV_SAMPLE")?;
        }
        w.finalize().map_err(|_| "STAGE19_WAV_FINALIZE")?;
    }
    Ok(out.into_inner())
}
fn prepare_audio(db: &medical_db::Database, data: &Path) -> Result<(), String> {
    use medical_db::ownership::{ArtifactAccess, try_acquire_artifact_guard};
    let _guard = try_acquire_artifact_guard(data, ArtifactAccess::Mutation)
        .map_err(|_| "STAGE19_AUDIO_GUARD")?;
    let path = audio_path(data);
    if path.exists() {
        return Err("STAGE19_AUDIO_NO_RESEED".into());
    }
    std::fs::create_dir_all(path.parent().ok_or("STAGE19_AUDIO_PARENT")?)
        .map_err(|_| "STAGE19_AUDIO_DIR")?;
    let plain = wav()?;
    let key = medical_security::file_crypto::derive_file_key(&DB_KEY);
    let blob = medical_security::file_crypto::encrypt_bytes_with_key(&key, &plain)
        .map_err(|_| "STAGE19_AUDIO_ENCRYPT")?;
    if medical_security::file_crypto::decrypt_bytes_with_key(&key, &blob)
        .map_err(|_| "STAGE19_AUDIO_AUTH")?
        != plain
    {
        return Err("STAGE19_AUDIO_PLAINTEXT_EQUALITY_REQUIRED".into());
    }
    std::fs::write(&path, &blob).map_err(|_| "STAGE19_AUDIO_WRITE")?;
    let c = db.conn().map_err(|_| "STAGE19_AUDIO_CONNECTION")?;
    let rid = super::fixtures::RECORDINGS[0];
    let reservation = AudioArtifactsRepo::reserve(
        &c,
        &rid,
        Obl::Required,
        Pl::RequiredHere,
        Ev::LocalCapture,
        None,
    )
    .map_err(|_| "STAGE19_AUDIO_RESERVE")?;
    let generation = AudioArtifactsRepo::publish_binding(
        &c,
        &rid,
        &path,
        Some(blob.len() as u64),
        &reservation.generation,
        Ev::LocalCapture,
        None,
    )
    .map_err(|_| "STAGE19_AUDIO_PUBLISH")?;
    AudioArtifactsRepo::finalize(
        &c,
        &rid,
        &generation,
        &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&blob),
        Ev::LocalCapture,
    )
    .map_err(|_| "STAGE19_AUDIO_FINALIZE")?;
    AudioArtifactsRepo::apply_remote_declaration(
        &c,
        &super::fixtures::RECORDINGS[1],
        Obl::ExplicitNone,
        None,
    )
    .map_err(|_| "STAGE19_AUDIO_FREE_DECLARATION")?;
    Ok(())
}
fn config(data: &Path, root: &Path) -> medical_backup::job::JobConfig {
    medical_backup::job::JobConfig {
        data_dir: data.into(),
        db_path: data.join("medical.db"),
        recordings_dir: data.join("recordings"),
        keystore_path: None,
        target: Some(medical_backup::job::BackupTarget::Folder {
            path: root.join("target"),
        }),
        keep_local: 1,
        staging_root: None,
        source_expectation: None,
        transport_loopback_test: false,
    }
}
fn capture(
    db: &medical_db::Database,
    data: &Path,
    ownership: &medical_db::ownership::DataDirLease,
    root: &Path,
) -> Result<Capture, String> {
    std::fs::create_dir_all(root.join("target")).map_err(|_| "STAGE19_TARGET_CREATE")?;
    let before = super::readback::observe_logical(db)?;
    if before.table_rows["recording_generated_drafts"] == 0
        || before.table_rows["recording_edit_receipts"] == 0
    {
        return Err("STAGE19_CAPTURE_REQUIRES_REAL_DRAFT_AND_RECEIPT_PAYLOADS".into());
    }
    let mut local_config = config(data, root);
    local_config.target = None;
    let local = medical_backup::job::run_backup_job(&local_config, DB_KEY, WRAP, ownership);
    if !local.success() || local.status_write_failed.is_some() {
        return Err("STAGE19_REAL_LOCAL_STORED_POINT_VERIFICATION_REQUIRED".into());
    }
    let local_id = local
        .status
        .snapshot_id
        .ok_or("STAGE19_LOCAL_SNAPSHOT_ID_MISSING")?;
    let outcome = medical_backup::job::run_backup_job(&config(data, root), DB_KEY, WRAP, ownership);
    if !outcome.success() || outcome.status_write_failed.is_some() {
        return Err("STAGE19_REAL_SOURCE_AND_TARGET_VERIFICATION_REQUIRED".into());
    }
    let id = outcome
        .status
        .snapshot_id
        .ok_or("STAGE19_SNAPSHOT_ID_MISSING")?;
    let saved = Capture {
        snapshot_id: id,
        logical_digest: before.digest,
        draft_count: before.table_rows["recording_generated_drafts"],
        receipt_count: before.table_rows["recording_edit_receipts"],
    };
    medical_backup::escrow::write_usb_file(&root.join("escrow.txt"), &WRAP)
        .map_err(|_| "STAGE19_SYNTHETIC_ESCROW_WRITE")?;
    // Runtime snapshot is authenticated by the actual core, not pre-filled
    // fixtures or an admitted success receipt. Sidecar consumes this exact copy.
    copy_tree(
        &data.join("backups").join(&local_id),
        &root.join("snapshot"),
    )?;
    let body = serde_json::to_vec(&saved).map_err(|_| "STAGE19_CAPTURE_REPORT_ENCODING")?;
    std::fs::write(root.join("capture.json"), body).map_err(|_| "STAGE19_CAPTURE_REPORT_WRITE")?;
    Ok(saved)
}
fn copy_tree(src: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir(dest).map_err(|_| "STAGE19_SNAPSHOT_COPY_DEST")?;
    for entry in std::fs::read_dir(src).map_err(|_| "STAGE19_SNAPSHOT_COPY_SCAN")? {
        let entry = entry.map_err(|_| "STAGE19_SNAPSHOT_COPY_ENTRY")?;
        let ty = entry
            .file_type()
            .map_err(|_| "STAGE19_SNAPSHOT_COPY_TYPE")?;
        if ty.is_dir() {
            copy_tree(&entry.path(), &dest.join(entry.file_name()))?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), dest.join(entry.file_name()))
                .map_err(|_| "STAGE19_SNAPSHOT_COPY_FILE")?;
        } else {
            return Err("STAGE19_SNAPSHOT_COPY_ALIAS_REFUSED".into());
        }
    }
    Ok(())
}
#[tauri::command]
pub(crate) fn stage19_prepare_required_audio(
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
) -> Result<(), String> {
    scope(&webview)?;
    prepare_audio(&state.db, &state.data_dir)?;
    mark(1);
    Ok(())
}
#[tauri::command]
pub(crate) async fn stage19_capture_backup(
    app: tauri::AppHandle,
    webview: tauri::Webview,
) -> Result<(), String> {
    scope(&webview)?;
    let root = super::launch::get().admission.owned_root.clone();
    let report = tokio::task::spawn_blocking(move || {
        let state = app.state::<crate::state::AppState>();
        capture(
            &state.db,
            &state.data_dir,
            &state._data_dir_ownership,
            &root,
        )
    })
    .await
    .map_err(|_| "STAGE19_CAPTURE_JOIN")??;
    *saved().lock().map_err(|_| "STAGE19_CAPTURE_LOCK")? = Some(report);
    mark(2);
    Ok(())
}
#[tauri::command]
pub(crate) fn stage19_arm_purge(webview: tauri::Webview) -> Result<(), String> {
    scope(&webview)?;
    if saved()
        .lock()
        .map_err(|_| "STAGE19_CAPTURE_LOCK")?
        .is_none()
    {
        return Err("STAGE19_CAPTURE_MUST_PRECEDE_PURGE".into());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(0);
    PURGE
        .set(PurgeGate {
            entered: tokio::sync::Notify::new(),
            intents: Mutex::new(None),
            release: tx,
            wait: Mutex::new(Some(rx)),
        })
        .map_err(|_| "STAGE19_DUPLICATE_PURGE_GATE")?;
    Ok(())
}
/// Called after the REAL transaction returns, BEFORE immediate cleanup.
/// Ordinary tests/native cases with no explicit arm incur no state changes.
pub fn after_purge_commit(intents: &[CleanupIntent]) -> Result<(), String> {
    let Some(gate) = PURGE.get() else {
        return Ok(());
    };
    let receiver = gate
        .wait
        .lock()
        .map_err(|_| "STAGE19_PURGE_GATE_LOCK")?
        .take();
    let Some(receiver) = receiver else {
        return Ok(());
    };
    *gate.intents.lock().map_err(|_| "STAGE19_PURGE_GATE_LOCK")? = Some(intents.to_vec());
    gate.entered.notify_waiters();
    receiver
        .recv_timeout(std::time::Duration::from_secs(30))
        .map_err(|_| "STAGE19_PURGE_RELEASE_TIMEOUT".into())
}
#[tauri::command]
pub(crate) async fn stage19_inspect_purge_commit(
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
) -> Result<(), String> {
    scope(&webview)?;
    let gate = PURGE.get().ok_or("STAGE19_PURGE_NOT_ARMED")?;
    let wait = async {
        loop {
            let notify = gate.entered.notified();
            let value = gate
                .intents
                .lock()
                .map_err(|_| "STAGE19_PURGE_GATE_LOCK")?
                .clone();
            if let Some(value) = value {
                return Ok::<_, String>(value);
            }
            notify.await;
        }
    };
    let expected = tokio::time::timeout(std::time::Duration::from_secs(15), wait)
        .await
        .map_err(|_| "STAGE19_PURGE_COMMIT_TIMEOUT")??;
    let conn = state.db.conn().map_err(|_| "STAGE19_PURGE_INSPECT_CONN")?;
    let actual = medical_db::ContentSyncRepo::get_pending_file_removals(&conn)
        .map_err(|_| "STAGE19_PURGE_QUEUE_READ")?;
    if expected.len() != 1
        || actual != expected
        || actual[0].recording_id != Some(super::fixtures::RECORDINGS[0])
        || actual[0].generation.is_none()
        || Path::new(&actual[0].path) != audio_path(&state.data_dir)
        || !audio_path(&state.data_dir).exists()
    {
        return Err("STAGE19_EXACT_DURABLE_INTENT_BEFORE_UNLINK_REQUIRED".into());
    }
    for (table, col) in [
        ("recordings", "id"),
        ("recording_generated_drafts", "recording_id"),
        ("recording_edit_receipts", "recording_id"),
        ("recording_content_identity", "recording_id"),
        ("recording_field_mutations", "recording_id"),
    ] {
        let n: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE {col}=?1"),
                [super::fixtures::RECORDINGS[0].to_string()],
                |r| r.get(0),
            )
            .map_err(|_| "STAGE19_PURGE_CASCADE_READ")?;
        if n != 0 {
            return Err("STAGE19_PURGE_ROW_AND_HISTORY_ATOMIC_CASCADE_REQUIRED".into());
        }
    }
    let root = &super::launch::get().admission.owned_root;
    std::fs::write(
        root.join("purge-committed.json"),
        b"{\"exact_intent\":true,\"row_and_history_cascade\":true,\"audio_still_present\":true}",
    )
    .map_err(|_| "STAGE19_PURGE_COMMIT_REPORT")?;
    mark(16);
    Ok(())
}
#[tauri::command]
pub(crate) fn stage19_release_purge(webview: tauri::Webview) -> Result<(), String> {
    scope(&webview)?;
    PURGE
        .get()
        .ok_or("STAGE19_PURGE_NOT_ARMED")?
        .release
        .send(())
        .map_err(|_| "STAGE19_PURGE_RELEASE".into())
}
fn assert_restored(dest: &Path, expected: &Capture) -> Result<(), String> {
    let db = medical_db::Database::open(&dest.join("medical.db"), Some(DB_KEY))
        .map_err(|_| "STAGE19_RESTORED_DB")?;
    let found = super::readback::observe_logical(&db)?;
    if found.digest != expected.logical_digest
        || found.table_rows["recording_generated_drafts"] != expected.draft_count
        || found.table_rows["recording_edit_receipts"] != expected.receipt_count
    {
        return Err("STAGE19_RESTORED_ALL_PAYLOADS_RECEIPTS_DRAFTS_AND_IDENTITIES_REQUIRED".into());
    }
    let conn = db.conn().map_err(|_| "STAGE19_RESTORED_CONN")?;
    let row = RecordingsRepo::get_by_id(&conn, &super::fixtures::RECORDINGS[0])
        .map_err(|_| "STAGE19_RESTORED_AUDIO_PATH")?;
    let path = row.audio_path;
    if !path.starts_with(dest) {
        return Err("STAGE19_RESTORED_AUDIO_LOCATION_REQUIRED".into());
    }
    let blob = std::fs::read(path).map_err(|_| "STAGE19_RESTORED_AUDIO_READ")?;
    if medical_security::file_crypto::decrypt_bytes_with_key(
        &medical_security::file_crypto::derive_file_key(&DB_KEY),
        &blob,
    )
    .map_err(|_| "STAGE19_RESTORED_AUDIO_AUTH")?
        != wav()?
    {
        return Err("STAGE19_RESTORED_REQUIRED_AUDIO_EXACT_BYTES_REQUIRED".into());
    }
    Ok(())
}
#[tauri::command]
pub(crate) async fn stage19_restore_and_readback(
    app: tauri::AppHandle,
    webview: tauri::Webview,
) -> Result<(), String> {
    scope(&webview)?;
    let root = super::launch::get().admission.owned_root.clone();
    let expected = saved()
        .lock()
        .map_err(|_| "STAGE19_CAPTURE_LOCK")?
        .clone()
        .ok_or("STAGE19_CAPTURE_MISSING")?;
    {
        let state = app.state::<crate::state::AppState>();
        let c = state.db.conn().map_err(|_| "STAGE19_PURGED_CONN")?;
        if audio_path(&state.data_dir).exists()
            || !medical_db::ContentSyncRepo::get_pending_file_removals(&c)
                .map_err(|_| "STAGE19_PURGED_QUEUE")?
                .is_empty()
        {
            return Err("STAGE19_PURGE_UNLINK_AND_EXACT_ACK_REQUIRED".into());
        }
    }
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(|_| "STAGE19_RESTORE_RUNTIME")?
            .block_on(restore_roots(root, expected))
    })
    .await
    .map_err(|_| "STAGE19_RESTORE_JOIN")?
}
async fn restore_roots(root: PathBuf, expected: Capture) -> Result<(), String> {
    let local = root.join("restored-local");
    medical_backup::restore_flow::restore_with_transition(
        &root.join("snapshot"),
        &WRAP,
        &local,
        medical_backup::snapshot::KeyInstall::Skip,
        false,
        &|_| Err("no key installation authorized".into()),
    )
    .await
    .map_err(|_| "STAGE19_LOCAL_RESTORE")?;
    assert_restored(&local, &expected)?;
    let staged = root.join("target-reassembly");
    std::fs::create_dir(&staged).map_err(|_| "STAGE19_TARGET_REASSEMBLY_DIR")?;
    let assembled = medical_backup::store::assemble_from_folder(
        &root.join("target"),
        Some(&expected.snapshot_id),
        &staged,
        &WRAP,
    )
    .map_err(|_| "STAGE19_TARGET_REASSEMBLY")?;
    let target = root.join("restored-target");
    medical_backup::restore_flow::restore_with_transition(
        &assembled,
        &WRAP,
        &target,
        medical_backup::snapshot::KeyInstall::Skip,
        false,
        &|_| Err("no key installation authorized".into()),
    )
    .await
    .map_err(|_| "STAGE19_TARGET_RESTORE")?;
    assert_restored(&target, &expected)?;
    mark(32);
    Ok(())
}

fn failed_target(
    data: &Path,
    root: &Path,
    owner: &medical_db::ownership::DataDirLease,
    expected: &Capture,
) -> Result<(), String> {
    use medical_backup::retention::{AnchorState, read_anchor_state};
    let before = match read_anchor_state(&root.join("target"), &WRAP) {
        AnchorState::Managed(s) => s,
        _ => return Err("STAGE19_PRIOR_TARGET_ANCHOR_REQUIRED".into()),
    };
    let local_before = match read_anchor_state(&data.join("backups"), &WRAP) {
        AnchorState::Managed(s) => s,
        _ => return Err("STAGE19_PRIOR_LOCAL_ANCHOR_REQUIRED".into()),
    };
    let hits = medical_backup::synthetic_native::target_drill_hits();
    medical_backup::synthetic_native::arm_target_drill_fault(root)?;
    let out = medical_backup::job::run_backup_job(&config(data, root), DB_KEY, WRAP, owner);
    if out.success()
        || medical_backup::synthetic_native::target_drill_hits() != hits + 1
        || !out
            .status
            .failure
            .as_deref()
            .is_some_and(|s| s.starts_with("target drill failed (prior recovery points retained):"))
    {
        return Err("STAGE19_ACTUAL_POST_ASSEMBLY_TARGET_DRILL_FAILURE_REQUIRED".into());
    }
    let after = match read_anchor_state(&root.join("target"), &WRAP) {
        AnchorState::Managed(s) => s,
        _ => return Err("STAGE19_TARGET_ANCHOR_READBACK_REQUIRED".into()),
    };
    let local_after = match read_anchor_state(&data.join("backups"), &WRAP) {
        AnchorState::Managed(s) => s,
        _ => return Err("STAGE19_LOCAL_ANCHOR_READBACK_REQUIRED".into()),
    };
    if before.anchors != after.anchors
        || before.anchor_generation != after.anchor_generation
        || local_before.anchors != local_after.anchors
        || local_before.anchor_generation != local_after.anchor_generation
    {
        return Err("STAGE19_FAILED_TARGET_MUST_PRESERVE_BOTH_VERIFIED_ANCHORS".into());
    }
    let staged = root.join("prior-target-reassembly");
    std::fs::create_dir(&staged).map_err(|_| "STAGE19_PRIOR_REASSEMBLY_DIR")?;
    let assembled = medical_backup::store::assemble_from_folder(
        &root.join("target"),
        Some(&expected.snapshot_id),
        &staged,
        &WRAP,
    )
    .map_err(|_| "STAGE19_PRIOR_ANCHOR_REASSEMBLY")?;
    let drill = medical_backup::drill::run_drill_with_scratch_root(
        &assembled,
        &WRAP,
        &root.join("prior-drill-scratch"),
    );
    if !drill.passed {
        return Err("STAGE19_PRIOR_VERIFIED_POINT_MUST_STILL_DRILL".into());
    }
    mark(4);
    Ok(())
}
#[tauri::command]
pub(crate) async fn stage19_failed_target(
    app: tauri::AppHandle,
    webview: tauri::Webview,
) -> Result<(), String> {
    scope(&webview)?;
    let root = super::launch::get().admission.owned_root.clone();
    let expected = saved()
        .lock()
        .map_err(|_| "STAGE19_CAPTURE_LOCK")?
        .clone()
        .ok_or("STAGE19_CAPTURE_MISSING")?;
    tokio::task::spawn_blocking(move || {
        let state = app.state::<crate::state::AppState>();
        failed_target(
            &state.data_dir,
            &root,
            &state._data_dir_ownership,
            &expected,
        )
    })
    .await
    .map_err(|_| "STAGE19_FAILED_TARGET_JOIN")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::generation::e2_publish::{
        ProducerPublishOutcome, capture_start_snapshot, publish_or_create_draft,
    };
    use crate::edit_coordinator::{EditCoordinator, RegisterRequest, TrustedContext};
    use medical_db::content_identity::{ContentField, ContentIdentityRepo};
    use std::sync::Arc;
    #[test]
    fn stage19_required_audio_receipts_drafts_capture_purge_restore_roundtrip() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key(DB_KEY);
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let ownership = medical_db::ownership::try_acquire_exclusive(
            &data,
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .unwrap();
        let db =
            Arc::new(medical_db::Database::open(&data.join("medical.db"), Some(DB_KEY)).unwrap());
        super::super::fixtures::seed(&db, &data).unwrap();
        let rid = super::super::fixtures::RECORDINGS[0];
        let start = capture_start_snapshot(
            &db,
            &rid,
            ContentField::SoapNote,
            &[ContentField::Transcript],
            "synthetic",
            "fixed",
            "soap",
        )
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let coordinator = EditCoordinator::new(db.clone());
            let ctx = TrustedContext {
                webview_label: "main".into(),
            };
            let session = coordinator.begin_session(&ctx).await.unwrap();
            let identity = ContentIdentityRepo::snapshot(&db.conn().unwrap(), &rid).unwrap();
            let req = RegisterRequest {
                operation_id: uuid::Uuid::new_v4(),
                app_epoch: coordinator.app_epoch(),
                session_id: session.session_id,
                recording_id: rid,
                incarnation: identity.incarnation,
                field: ContentField::SoapNote,
                sequence: "1".into(),
                expected_generation: "0".into(),
                value: "SYNTHETIC_NATIVE_BACKED_EDIT".into(),
            };
            let (operation, _) = coordinator.register_operation(&ctx, req).await.unwrap();
            let result = coordinator
                .save_operation(&ctx, &operation.operation_id)
                .await
                .unwrap();
            assert!(matches!(
                result,
                crate::edit_coordinator::SaveOutcome::Applied(_)
            ));
        });
        let outcome = publish_or_create_draft(
            &db,
            &start,
            "SYNTHETIC_FULL_GENERATED_BODY",
            "{}",
            vec![],
            vec![],
            true,
            "2026-01-01T00:00:00Z",
        );
        assert!(matches!(
            outcome,
            ProducerPublishOutcome::DraftRetained { .. }
        ));
        prepare_audio(&db, &data).unwrap();
        let expected = capture(&db, &data, &ownership, root.path()).unwrap();
        assert_eq!(expected.draft_count, 1);
        assert_eq!(expected.receipt_count, 1);
        failed_target(&data, root.path(), &ownership, &expected).unwrap();
        qualification::coverage(&db, &data, root.path(), &ownership).unwrap();
        let conn = db.conn().unwrap();
        RecordingsRepo::soft_delete(&conn, &rid).unwrap();
        let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
        drop(conn);
        let purged = crate::sweeps::purge_trash_snapshot(&db, &data, &snapshot).unwrap();
        assert_eq!(purged.purged, vec![rid]);
        assert!(!purged.cleanup_pending);
        assert!(!audio_path(&data).exists());
        rt.block_on(restore_roots(root.path().to_path_buf(), expected.clone()))
            .unwrap();
        // Location remapping is allowed; changing a stored body at equal row
        // counts is NOT. The same restore oracle must reject that mutation.
        let restored = root.path().join("restored-local");
        let copy = medical_db::Database::open(&restored.join("medical.db"), Some(DB_KEY)).unwrap();
        copy.conn()
            .unwrap()
            .execute(
                "UPDATE recording_generated_drafts SET body='SYNTHETIC_MUTATED_BODY'",
                [],
            )
            .unwrap();
        drop(copy);
        assert!(
            assert_restored(&restored, &expected).is_err(),
            "STAGE19_EQUAL_COUNTS_CHANGED_DRAFT_BODY_MUST_REFUSE"
        );
    }
}
