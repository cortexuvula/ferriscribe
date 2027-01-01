//! Shared close/menuquit/updater-restart edit barrier. Synthetic core tests
//! do not claim native execution. Edit uncertainty NEVER uses the pipeline
//! proceed-on-timeout policy. No frontier acquired in DB/artifact locks.
use crate::{
    edit_coordinator::{EditCoordinator, FrontierPhase},
    state::AppState,
};
use medical_core::error::{AppError, AppResult};
use std::{sync::Arc, time::Duration};
use tauri::{Emitter, Manager};
use uuid::Uuid;

/// Machine-readable refusal prefix when a file export is in flight at exit.
pub(crate) const EXPORT_IN_FLIGHT_REFUSAL: &str =
    "EDIT_FRONTIER_REFUSED: file export still writing";

/// Non-editor utility webview windows that never mount the clinical editor
/// or register edit-coordinator sessions. Excluding them from the frontier
/// webview check prevents screenshot OCR overlays/pills from blocking quit,
/// close, or restart.
const NON_EDITOR_UTILITY_WINDOWS: &[&str] = &["ocr-progress", "screen-region-overlay"];

fn editor_webview_labels(app: &tauri::AppHandle) -> Vec<String> {
    filter_editor_webview_labels(app.webview_windows().into_keys())
}

fn filter_editor_webview_labels<I, S>(labels: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    labels
        .into_iter()
        .map(Into::into)
        .filter(|label| !NON_EDITOR_UTILITY_WINDOWS.contains(&label.as_str()))
        .collect()
}

#[derive(Clone, serde::Serialize)]
struct AttemptEvent {
    attempt: String,
}

/// Holds input admission closed through the pipeline/sharing settle and
/// terminal action. Dropping for error/cancellation exact-resumes only this
/// attempt. Coordinator flush/save tasks remain coordinator-owned.
/// Own the entrypoint flag across every await, including before a UUID
/// exists. Cancellation cannot strand the app in an unowned closing state.
pub(crate) struct ExitGate;
impl Drop for ExitGate {
    fn drop(&mut self) {
        super::restart::clear_quitting();
    }
}

pub(crate) struct ClosingLease {
    gate: Option<ExitGate>,
    attempt: Uuid,
    coordinator: Arc<EditCoordinator>,
    app: Option<tauri::AppHandle>,
    resumed: bool,
}

async fn resume_frontier_attempt(
    coordinator: &EditCoordinator,
    attempt: Uuid,
    app: Option<&tauri::AppHandle>,
) {
    if coordinator.resume_frontier(attempt).await {
        #[cfg(feature = "synthetic-native")]
        rust_medical_assistant_lib::synthetic_native::shutdown::event(
            None,
            rust_medical_assistant_lib::synthetic_native::shutdown::Phase::Resume,
            Some(attempt),
        );
        if let Some(app) = app {
            let _ = app.emit(
                "edit-frontier-resume",
                AttemptEvent {
                    attempt: attempt.to_string(),
                },
            );
        }
    }
}

impl ClosingLease {
    /// Explicitly await `resume_frontier` and emit `edit-frontier-resume`
    /// BEFORE any caller drops `ExitGate` (which clears `QUITTING`). Prevents
    /// a post-refusal retry from racing an async resume task and hitting
    /// `EDIT_FRONTIER_BUSY`.
    pub(crate) async fn resume(mut self) {
        self.resumed = true;
        resume_frontier_attempt(&self.coordinator, self.attempt, self.app.as_ref()).await;
        // If `self.gate` is attached, it drops here AFTER `resume_frontier`
        // has completed and `edit-frontier-resume` has been emitted.
    }

    /// Commit to terminal exit without resuming the frontier or clearing
    /// `QUITTING`.
    pub(crate) fn commit_and_forget(mut self) {
        self.resumed = true;
        if let Some(gate) = self.gate.take() {
            std::mem::forget(gate);
        }
        std::mem::forget(self);
    }
}

impl Drop for ClosingLease {
    fn drop(&mut self) {
        if self.resumed {
            return;
        }
        // Safety net for external task cancellation / panic unwind where
        // `resume().await` was not awaited explicitly.
        let coordinator = Arc::clone(&self.coordinator);
        let attempt = self.attempt;
        let app = self.app.clone();
        tauri::async_runtime::spawn(async move {
            resume_frontier_attempt(&coordinator, attempt, app.as_ref()).await;
        });
    }
}

/// Bounded final retry-draft drain used by quit, window close, and update
/// restart after `settle_recoverable`. Returns `0` when no retry drafts or
/// active publish reservations remain; on timeout or remaining unpersisted
/// entries returns a non-zero count (failing closed without ever hanging
/// shutdown indefinitely).
pub(crate) async fn persist_retry_drafts_bounded(state: &AppState, timeout: Duration) -> usize {
    match tokio::time::timeout(timeout, state.edit_coordinator.persist_all_retry_drafts()).await {
        Ok(remaining) => remaining,
        Err(_) => {
            let live = state.edit_coordinator.retry_draft_count()
                + state.edit_coordinator.outstanding_publish_reservations();
            let count = live.max(1);
            tracing::warn!(
                timeout_secs = timeout.as_secs(),
                retry_draft_count = count,
                "post-settle retry-draft drain timed out — refusing exit to protect unsaved draft(s)"
            );
            count
        }
    }
}

pub(crate) async fn prepare_restart(
    app: &tauri::AppHandle,
    state: &AppState,
) -> AppResult<ClosingLease> {
    if super::restart::exit_committed() {
        return Err(AppError::InvalidInput(
            "EDIT_FRONTIER_BUSY: exit already settling".into(),
        ));
    }
    if !super::restart::try_mark_quitting() {
        return Err(AppError::InvalidInput(
            "EDIT_FRONTIER_BUSY: exit already settling".into(),
        ));
    }
    let gate = ExitGate;
    let mut lease = prepare_exit(app, state).await?;
    // Only recoverable work may proceed on timeout, never edit durability.
    if let Ok(Err(_)) = tokio::time::timeout(
        Duration::from_secs(8),
        super::quit::settle_recoverable(state),
    )
    .await
    {
        lease.resume().await;
        return Err(AppError::InvalidInput(
            "EDIT_FRONTIER_REFUSED: recording/export active".into(),
        ));
    }
    // C2 (Stage17 R3): FINAL live retry-draft check AFTER the recoverable
    // settle — cancellable pre-inference reservations are excluded from this
    // count (Decision #3), while any stored retry draft or active
    // post-inference publish holds the restart so completed work is never
    // lost.
    let remaining = persist_retry_drafts_bounded(state, super::quit::QUIT_SETTLE_TIMEOUT).await;
    if remaining > 0 {
        lease.resume().await;
        return Err(AppError::InvalidInput(format!(
            "{} ({remaining} retry draft(s) remain)",
            super::restart::refusal::RETRY_DRAFTS_UNPERSISTED,
        )));
    }
    lease.gate = Some(gate);
    Ok(lease)
}

pub(crate) async fn prepare_exit(
    app: &tauri::AppHandle,
    state: &AppState,
) -> AppResult<ClosingLease> {
    // Refuse before freezing: finalization belongs to recording/export owner.
    if *state.recording_active.lock().await {
        return Err(AppError::InvalidInput(
            super::restart::refusal::RECORDING_ACTIVE.into(),
        ));
    }
    if super::quit::file_export_in_flight() > 0 {
        return Err(AppError::InvalidInput(EXPORT_IN_FLIGHT_REFUSAL.into()));
    }
    let coordinator = Arc::clone(&state.edit_coordinator);
    let labels = editor_webview_labels(app);
    coordinator
        .check_frontier_webviews(&labels)
        .await
        .map_err(AppError::from)?;
    let (attempt, owner) = coordinator.begin_frontier().await.map_err(AppError::from)?;
    if !owner {
        return Err(AppError::InvalidInput(format!(
            "EDIT_FRONTIER_BUSY: {attempt}"
        )));
    }
    // C2 (R4): seal new producer admission once the closing frontier is
    // owned. A producer can no longer start mid-close; any reservation still
    // outstanding when the retry-draft barrier runs will hold the exit.
    coordinator.seal_producer_admission();
    let lease = ClosingLease {
        gate: None,
        attempt,
        coordinator: Arc::clone(&coordinator),
        app: Some(app.clone()),
        resumed: false,
    };
    #[cfg(feature = "synthetic-native")]
    rust_medical_assistant_lib::synthetic_native::shutdown::event(
        None,
        rust_medical_assistant_lib::synthetic_native::shutdown::Phase::Freeze,
        Some(attempt),
    );
    if app
        .emit(
            "edit-frontier-freeze",
            AttemptEvent {
                attempt: attempt.to_string(),
            },
        )
        .is_err()
    {
        lease.resume().await;
        return Err(AppError::InvalidInput(
            "EDIT_FRONTIER_REFUSED: freeze delivery failed".into(),
        ));
    }
    let edit_settle = async {
        loop {
            match coordinator.frontier_phase(attempt).await {
                FrontierPhase::Sealed => break,
                FrontierPhase::Invalidated => {
                    return Err(AppError::InvalidInput(
                        "EDIT_FRONTIER_REFUSED: participant changed; reconcile and retry".into(),
                    ));
                }
                FrontierPhase::Waiting => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        let mut flush = coordinator
            .start_frontier_flush(attempt)
            .await
            .map_err(AppError::from)?;
        loop {
            let result = *flush.borrow_and_update();
            if let Some(settled) = result {
                if !settled {
                    return Err(AppError::InvalidInput(
                        "EDIT_FRONTIER_REFUSED: edits retained; save/reconcile then retry".into(),
                    ));
                }
                break;
            }
            flush.changed().await.map_err(|_| {
                AppError::InvalidInput("EDIT_FRONTIER_REFUSED: flush uncertain".into())
            })?;
        }
        // Legacy compatibility flush is outside the recoverable pipeline
        // timeout. Actual editor migration removes this remaining caller.
        super::restart::ensure_safe_to_restart(state).await?;
        coordinator
            .check_frontier_webviews(&editor_webview_labels(app))
            .await
            .map_err(AppError::from)?;
        coordinator
            .commit_frontier(attempt)
            .await
            .map_err(AppError::from)
    };
    let settle_res = tokio::time::timeout(Duration::from_secs(8), edit_settle)
        .await
        .map_err(|_| {
            AppError::InvalidInput(
                "EDIT_FRONTIER_REFUSED: editor acknowledgment/durability timed out; work retained, retry after saving"
                    .into(),
            )
        })
        .and_then(|inner| inner);
    if let Err(err) = settle_res {
        lease.resume().await;
        return Err(err);
    }
    Ok(lease)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_editor_webview_labels_excludes_ocr_utility_windows() {
        let filtered = filter_editor_webview_labels([
            "main",
            "ocr-progress",
            "screen-region-overlay",
            "secondary-editor",
        ]);
        assert_eq!(filtered, vec!["main", "secondary-editor"]);
    }

    #[test]
    fn closing_lease_resume_completes_before_exit_gate_clears_quitting() {
        let _serial = medical_security::keychain::serial_test_lock();
        struct ClearQuittingGuard;
        impl Drop for ClearQuittingGuard {
            fn drop(&mut self) {
                super::super::restart::clear_quitting();
            }
        }
        let _clear = ClearQuittingGuard;
        super::super::restart::clear_quitting();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let db = Arc::new(medical_db::Database::open_in_memory().expect("db"));
            let coordinator = Arc::new(EditCoordinator::new(db));
            let ctx = crate::edit_coordinator::TrustedContext {
                webview_label: "main".into(),
            };
            let session = coordinator.begin_session(&ctx).await.expect("session");
            coordinator
                .ready_frontier(&ctx, session.session_id)
                .await
                .expect("ready");

            assert!(super::super::restart::try_mark_quitting());
            let gate = ExitGate;
            let (attempt, owner) = coordinator.begin_frontier().await.expect("begin frontier");
            assert!(owner);
            coordinator.seal_producer_admission();

            let lease = ClosingLease {
                gate: Some(gate),
                attempt,
                coordinator: Arc::clone(&coordinator),
                app: None,
                resumed: false,
            };

            assert!(super::super::restart::exit_committed());
            let (_same, second_owner) = coordinator.begin_frontier().await.expect("busy check");
            assert!(!second_owner, "frontier must stay owned until resume");

            // Explicitly awaiting `resume()` must finish `resume_frontier` AND
            // unseal producer admission BEFORE `ExitGate` drops and clears `QUITTING`.
            lease.resume().await;
            assert!(
                !super::super::restart::exit_committed(),
                "QUITTING must be cleared once ClosingLease::resume() returns"
            );
            let (_next_attempt, retry_owner) = coordinator
                .begin_frontier()
                .await
                .expect("immediate retry after resume must succeed");
            assert!(
                retry_owner,
                "immediate post-refusal retry must own a fresh frontier without EDIT_FRONTIER_BUSY race"
            );
            // Producer admission must also be unsealed immediately.
            assert!(
                coordinator.reserve_retry_capacity().is_ok(),
                "producer admission must be unsealed once resume() finishes"
            );
        });
    }

    #[tokio::test]
    async fn persist_retry_drafts_bounded_unblocks_after_discard_and_blocks_while_held() {
        let (state, rec_id_str) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                medical_core::types::settings::AppConfig::default(),
                "Patient reports cough.",
            )
            .await;
        let rec_id = Uuid::parse_str(&rec_id_str).expect("uuid");
        let inc = {
            let conn = state.db.conn().expect("conn");
            conn.execute_batch(
                "CREATE TRIGGER barrier_block_insert \
                 BEFORE INSERT ON recording_generated_drafts \
                 BEGIN SELECT RAISE(FAIL, 'blocked'); END;",
            )
            .expect("trigger");
            medical_db::content_identity::ContentIdentityRepo::snapshot(&conn, &rec_id)
                .expect("snap")
                .incarnation
        };
        let job_id = Uuid::new_v4();
        state
            .edit_coordinator
            .store_retry_draft(
                job_id,
                rec_id,
                inc,
                medical_db::content_identity::ContentField::SoapNote,
                "soap",
                "Unsaved note",
                "{}",
                0,
                "{}",
                "ollama",
                "llama3",
                "db_pool",
                "blocked",
            )
            .expect("store");

        assert_eq!(
            persist_retry_drafts_bounded(&state, Duration::from_secs(2)).await,
            1,
            "unpersistable retry draft must remain refused while held"
        );

        assert!(state.edit_coordinator.discard_retry_draft(job_id));
        assert_eq!(
            persist_retry_drafts_bounded(&state, Duration::from_secs(2)).await,
            0,
            "bounded retry drain must return 0 immediately after discard"
        );
    }
}
