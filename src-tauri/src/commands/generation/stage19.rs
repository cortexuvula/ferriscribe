//! Fixed inference output, real production start/frontier/admission/CAS/draft.
use super::e2_publish::{ProducerPublishOutcome, ProducerStartSnapshot, capture_start_snapshot};
use crate::edit_coordinator::RetryReservation;
use medical_db::content_identity::ContentField;
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;
const BODY: &str = "SYNTHETIC_STAGE19_FULL_GENERATED_OUTPUT";
type Job = (ProducerStartSnapshot, RetryReservation);
fn jobs() -> &'static Mutex<std::collections::HashMap<Uuid, Job>> {
    static JOBS: OnceLock<Mutex<std::collections::HashMap<Uuid, Job>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}
fn scope(webview: &tauri::Webview, recording: Uuid) -> Result<(), String> {
    if webview.label() != "main"
        || ![
            "mobile_put_frontier",
            "backup_purge_restore",
            "backup_failed_target_anchor",
            "backup_unknown_pending_remote",
            "restore_skip",
            "restore_forced_no_key_install",
            "restore_key_failure_resume",
        ]
        .contains(
            &rust_medical_assistant_lib::synthetic_native::launch::get()
                .config
                .case_id
                .as_str(),
        )
        || recording != rust_medical_assistant_lib::synthetic_native::fixtures::RECORDINGS[0]
    {
        return Err("STAGE19_PRODUCER_SCOPE".into());
    }
    Ok(())
}
#[tauri::command]
pub(crate) fn stage19_capture_producer(
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
    recording_id: Uuid,
) -> Result<Uuid, String> {
    scope(&webview, recording_id)?;
    let reservation = state
        .edit_coordinator
        .reserve_retry_capacity()
        .map_err(|_| "STAGE19_PRODUCER_CAPACITY")?;
    let start = capture_start_snapshot(
        &state.db,
        &recording_id,
        ContentField::SoapNote,
        &[ContentField::Transcript],
        "synthetic-fixed",
        "no-inference",
        "soap",
    )
    .map_err(|_| "STAGE19_PRODUCER_START")?;
    let id = start.job_id;
    jobs()
        .lock()
        .map_err(|_| "STAGE19_PRODUCER_JOB_LOCK")?
        .insert(id, (start, reservation));
    Ok(id)
}
#[tauri::command]
pub(crate) async fn stage19_finish_producer(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
    job_id: Uuid,
) -> Result<Uuid, String> {
    scope(
        &webview,
        rust_medical_assistant_lib::synthetic_native::fixtures::RECORDINGS[0],
    )?;
    let (start, reservation) = jobs()
        .lock()
        .map_err(|_| "STAGE19_PRODUCER_JOB_LOCK")?
        .remove(&job_id)
        .ok_or("STAGE19_PRODUCER_JOB_MISSING")?;
    scope(&webview, start.recording_id)?;
    let result = super::helpers::run_producer_publish(
        &state,
        Some(&app),
        start,
        BODY.into(),
        "{}".into(),
        vec![],
        vec![],
        reservation,
    )
    .await;
    let draft_id = match result {
        ProducerPublishOutcome::DraftRetained { draft_id, .. } => draft_id,
        _ => return Err("STAGE19_NATIVE_FULL_DRAFT_PRESERVATION_REQUIRED".into()),
    };
    let conn = state.db.conn().map_err(|_| "STAGE19_DRAFT_READ_CONN")?;
    let draft =
        medical_db::generated_drafts::GeneratedDraftsRepo::find_by_draft_id(&conn, &draft_id)
            .map_err(|_| "STAGE19_DRAFT_READ")?
            .ok_or("STAGE19_DRAFT_MISSING")?;
    if draft.body != BODY
        || draft.job_id != job_id
        || draft.lifecycle_state != medical_db::generated_drafts::DraftLifecycle::Unapplied
    {
        return Err("STAGE19_NATIVE_FULL_DRAFT_BODY_AND_IDENTITY_REQUIRED".into());
    }
    Ok(draft_id)
}
