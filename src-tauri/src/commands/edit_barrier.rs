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
    app: tauri::AppHandle,
}
impl Drop for ClosingLease {
    fn drop(&mut self) {
        let coordinator = Arc::clone(&self.coordinator);
        let attempt = self.attempt;
        let app = self.app.clone();
        tauri::async_runtime::spawn(async move {
            if coordinator.resume_frontier(attempt).await {
                #[cfg(feature = "synthetic-native")]
                rust_medical_assistant_lib::synthetic_native::shutdown::event(
                    None,
                    rust_medical_assistant_lib::synthetic_native::shutdown::Phase::Resume,
                    Some(attempt),
                );
                let _ = app.emit(
                    "edit-frontier-resume",
                    AttemptEvent {
                        attempt: attempt.to_string(),
                    },
                );
            }
        });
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
        return Err(AppError::InvalidInput(
            "EDIT_FRONTIER_REFUSED: recording/export active".into(),
        ));
    }
    // C2 (Stage17 R3): FINAL live retry-draft check AFTER the recoverable
    // settle — cancellable pre-inference reservations are excluded from this
    // count (Decision #3), while any stored retry draft or active
    // post-inference publish holds the restart so completed work is never
    // lost.
    let remaining = state.edit_coordinator.persist_all_retry_drafts().await;
    if remaining > 0 {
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
        app: app.clone(),
    };
    #[cfg(feature = "synthetic-native")]
    rust_medical_assistant_lib::synthetic_native::shutdown::event(
        None,
        rust_medical_assistant_lib::synthetic_native::shutdown::Phase::Freeze,
        Some(attempt),
    );
    app.emit(
        "edit-frontier-freeze",
        AttemptEvent {
            attempt: attempt.to_string(),
        },
    )
    .map_err(|_| AppError::InvalidInput("EDIT_FRONTIER_REFUSED: freeze delivery failed".into()))?;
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
    tokio::time::timeout(Duration::from_secs(8), edit_settle).await.map_err(|_| AppError::InvalidInput("EDIT_FRONTIER_REFUSED: editor acknowledgment/durability timed out; work retained, retry after saving".into()))??;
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
}
