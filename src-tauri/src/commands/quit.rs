//! Coordinated shutdown on quit (2026-09-23 quit-time SIGABRT fix, phase 2).
//!
//! # What this module does
//!
//! The crash itself is fixed by the atexit guard machinery
//! (`commands/restart.rs`): the guard terminates via `libc::_exit`, it
//! is re-armed after every diarization use AND immediately before the
//! exits initiated here, so the ORT/knf C++ static destructor — which
//! registers lazily at first inference and aborts over live worker
//! threads — never runs (2026-10-06: v0.77.12 proved a boot-time-only
//! guard loses that atexit LIFO walk; see restart.rs module docs).
//! Independently of the crash, a plain quit ALSO (a) orphaned the
//! whisper-server child process — a live PHI-processing process with
//! ports open — and (b) lost the non-blocking log tail. This module adds
//! a best-effort coordinated shutdown on the quit paths that can be
//! intercepted.
//!
//! # The interception mechanism (and why it is menu-shaped)
//!
//! **There is no Tauri event that fires on a macOS Cmd+Q.** AppKit's
//! `-[NSApplication terminate:]` calls `exit()` directly — control never
//! returns to the Rust run loop (the 2026-09-23 crash report's own stack
//! is the proof) — so `RunEvent::Exit`/`ExitRequested` cannot fire there,
//! and Apple documents that quitting does not invoke
//! `windowShouldClose:` (`CloseRequested`) on any window. The ONE
//! reliably interceptable surface is the Quit **menu item**: under
//! Tauri/muda the default Quit item is the predefined `terminate:`
//! selector, so [`build_app_menu`] replaces it with a custom item (same
//! label, same Cmd+Q key equivalent) whose selection reaches
//! [`on_quit_requested`]. The menu is installed for every boot —
//! including the recovery/fatal dialogs (no managed `AppState`), where
//! the handler skips the settle sequence entirely.
//!
//! # The window-close path
//!
//! Closing the main window (close button, Close Window menu item,
//! Cmd+W) destroys the last window, which makes the runtime request
//! exit — a close IS a quit. `lib.rs`'s CloseRequested handler
//! therefore routes through [`on_close_requested`], which runs this
//! same settle sequence: it REFUSES (window stays open, native dialog)
//! over a live recording or in-flight export, flushes the pending
//! debounced edit, stops sharing awaited, then destroys the window
//! through the same flush → re-arm terminal ordering (2026-10-14
//! close-while-recording fix; the old handler skipped the recording
//! refusal and the edit flush entirely).
//!
//! # The settle sequence
//!
//! 1. `try_state::<AppState>()` — never `state()`: recovery/fatal boots
//!    manage `RecoveryState`/`FatalErrorState` instead. `None` → skip
//!    the whole sequence and exit through the guard (nothing to flush).
//! 2. `mark_quitting()` BEFORE the settle (set in [`on_quit_requested`],
//!    before the task is even spawned) — `start_recording` refuses under
//!    the widened `exit_committed()` gate, closing the check→exit TOCTOU.
//! 3. Refuse-or-cancel, per settled policy:
//!    - **active recording / translation capture → REFUSE** (native
//!      dialog — the webview may be mid-teardown). Both share
//!      `recording_active`; a take is only registered/finalized in the
//!      stop path's task, so quitting over a live take loses it.
//!    - **in-flight file export → REFUSE**: `export_audio` decrypts PHI
//!      audio to a plaintext WAV written incrementally to a user-chosen
//!      path — not atomic and not cancellable mid-write; a quit under it
//!      would leave a truncated PHI file (see `file_export_in_flight`).
//!    - **in-flight pipeline / chat stream → CANCEL** the tokens and let
//!      the timeout bound the wait: cancelled work is marked `Failed` on
//!      next boot by `fail_stuck_processing_sweep` (sweeps.rs), a
//!      background WAV left mid-encryption is finished by
//!      `encryption_pending_sweep`, and a rowless WAV by
//!      `orphaned_wav_sweep`. Accept-and-recover, deliberately.
//! 4. Flush the pending debounced editor edit via
//!    `restart::ensure_safe_to_restart` (on failure the edit is put
//!    back and the quit is REFUSED — never exit with the only copy in a
//!    dying webview).
//! 5. `stop_sharing_inner` — AWAITED, never fire-and-forget (the
//!    window-close handler's spawn-and-forget shape is not acceptable
//!    here): it kills the whisper child via `.kill().await` and can
//!    contend with an in-flight `start_sharing_inner` on the lifecycle
//!    lock — which is exactly why step 7's timeout exists. Keeps the
//!    `sharing-server.json` auto-resume marker (only the explicit Stop
//!    sharing command clears it).
//! 6. Emit the final "exiting" log line, THEN flush the non-blocking
//!    log buffer (dropping the `WorkerGuard` from `crate::LOG_GUARD`),
//!    THEN re-arm the exit guard (newest atexit entry, by construction),
//!    THEN terminate. Inverted order loses the final line — the exact
//!    bug this step exists to fix. Lines logged by the runtime teardown
//!    after the flush reach the console only; the flushed "exiting"
//!    line is the durable end-of-session marker.
//! 7. The whole settle is bounded by [`QUIT_SETTLE_TIMEOUT`]; on expiry
//!    the quit proceeds to exit regardless (logging kinds/counts only).
//!
//! # Documented edge-path gaps (not papered over)
//!
//! **Dock-icon Quit and logout-driven termination send `terminate:`
//! directly and bypass the menu-item handler.** Those paths get the
//! phase-1 crash fix (no SIGABRT) but NOT this coordinated shutdown:
//! an orphaned whisper child is still possible there (as it always was),
//! and the log tail is lost. That is a strict improvement over the
//! pre-fix behavior — today those paths crash AND orphan — but it is not
//! full coordinated shutdown, and no Tauri/tao hook exists to close the
//! gap (tao 0.35.3 implements no `applicationShouldTerminate:` delegate
//! hook; upstream Cmd+Q → `ExitRequested` is a known-open bug).
//!
//! # Privacy
//!
//! The quit path logs booleans, counts, durations, and error KINDS
//! (`AppError::kind_str`) only — never recording/save/transcript
//! content, never a formatted `AppError` display (a DB error string can
//! embed PHI-adjacent text). Pinned structurally by
//! `quit_module_never_logs_content`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use medical_core::traits::TtsProvider;
use tauri::{Emitter, Manager};

use crate::state::AppState;

use super::restart;

/// Hard bound on the coordinated-shutdown settle (steps 3–5). Sharing
/// stop can block on the lifecycle lock against an in-flight start and
/// on reaping the whisper child; both are unbounded without this cap.
/// 8s: generous for a child kill (~2–3s) plus an edit flush, short
/// enough that a wedged quit still looks like a quit.
pub(crate) const QUIT_SETTLE_TIMEOUT: Duration = Duration::from_secs(8);

/// Bounded timeout for stopping initialized local TTS during coordinated
/// shutdown (`settle_recoverable`). Long enough for AVFoundation / WinRT /
/// Linux `spd-say -C` / `espeak-ng` cancellation, short enough that a wedged
/// OS speech engine cannot starve shutdown.
pub(crate) const TTS_SHUTDOWN_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounded timeout for the synchronous best-effort TTS stop fired from
/// Tauri's `RunEvent::Exit` callback (catches any exit path that bypassed
/// `settle_recoverable` or any utterance started during the settle window).
pub(crate) const TTS_EXIT_SYNC_STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Menu id of the custom Quit item. The default (predefined) Quit item
/// never surfaces an event to Rust — it drives NSApp `terminate:`
/// directly — so `build_app_menu` swaps in a `MenuItem` with this id.
pub(crate) const QUIT_ITEM_ID: &str = "ferriscribe-quit";

/// File exports currently writing to a user-chosen path (RAII-tracked
/// via [`track_file_export`]). `export_audio` decrypts PHI audio to a
/// PLAINTEXT WAV and writes it incrementally — not atomic, not
/// cancellable mid-write — so the quit path refuses while this is >0
/// instead of truncating a PHI file under `_exit`. The redacted
/// support-bundle export rides the same counter (not PHI-bearing, but
/// the same non-atomic shape).
static FILE_EXPORTS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Current in-flight file-export count (kinds/counts are PHI-safe to log).
pub(crate) fn file_export_in_flight() -> usize {
    FILE_EXPORTS_IN_FLIGHT.load(Ordering::SeqCst)
}

/// RAII marker: hold across an export's write window; Drop decrements
/// the counter on every exit path (including panics in the task).
pub(crate) struct FileExportTrack;

impl Drop for FileExportTrack {
    fn drop(&mut self) {
        FILE_EXPORTS_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Mark a file export as in flight. Call immediately before the work;
/// keep the returned guard alive until the write has finished.
pub(crate) fn track_file_export() -> FileExportTrack {
    FILE_EXPORTS_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
    FileExportTrack
}

/// Build the app menu: a mirror of tauri's `Menu::default` with exactly
/// ONE deviation — the predefined Quit item (muda's `terminate:`
/// selector) is replaced by a custom [`MenuItem`] with
/// [`QUIT_ITEM_ID`], so Cmd+Q and the Quit menu click reach
/// [`on_quit_requested`] instead of AppKit directly. Registered at
/// builder time in `lib.rs` (`.menu(...)` + `.on_menu_event(...)`).
///
/// The item lists below intentionally mirror `tauri::menu::Menu::default`
/// (tauri 2.11.5) entry for entry: losing a standard item (Edit's
/// copy/paste, Window menu) would break the webview text editing, so
/// this must not drift from the upstream default apart from the Quit
/// swap.
pub fn build_app_menu(app: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{AboutMetadata, Menu, PredefinedMenuItem, Submenu};

    let pkg_info = app.package_info();
    let config = app.config();
    let about_metadata = || AboutMetadata {
        name: Some(pkg_info.name.clone()),
        version: Some(pkg_info.version.to_string()),
        copyright: config.bundle.copyright.clone(),
        authors: config.bundle.publisher.clone().map(|p| vec![p]),
        ..Default::default()
    };

    // The one deviation from `Menu::default`: our Quit item instead of
    // `PredefinedMenuItem::quit`. Same Cmd+Q key equivalent the platform
    // expects; macOS label convention is "Quit <AppName>". Scoped use:
    // Linux/BSD builds have no Quit item at all (matching the default
    // menu) and must not warn about the unused import.
    #[cfg(not(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    let quit = {
        use tauri::menu::MenuItem;
        MenuItem::with_id(
            app,
            QUIT_ITEM_ID,
            if cfg!(target_os = "macos") {
                format!("Quit {}", pkg_info.name)
            } else {
                "Exit".to_string()
            },
            true,
            Some("CmdOrControl+Q"),
        )?
    };

    let edit_menu = Submenu::with_items(
        app,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(app, None)?,
            &PredefinedMenuItem::redo(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, None)?,
            &PredefinedMenuItem::copy(app, None)?,
            &PredefinedMenuItem::paste(app, None)?,
            &PredefinedMenuItem::select_all(app, None)?,
        ],
    )?;

    let window_menu = Submenu::with_id_and_items(
        app,
        tauri::menu::WINDOW_SUBMENU_ID,
        "Window",
        true,
        &[
            &PredefinedMenuItem::minimize(app, None)?,
            &PredefinedMenuItem::maximize(app, None)?,
            #[cfg(target_os = "macos")]
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::close_window(app, None)?,
        ],
    )?;

    let help_menu = Submenu::with_id_and_items(
        app,
        tauri::menu::HELP_SUBMENU_ID,
        "Help",
        true,
        &[
            #[cfg(not(target_os = "macos"))]
            &PredefinedMenuItem::about(app, None, Some(about_metadata()))?,
        ],
    )?;

    Menu::with_items(
        app,
        &[
            #[cfg(target_os = "macos")]
            &Submenu::with_items(
                app,
                pkg_info.name.clone(),
                true,
                &[
                    &PredefinedMenuItem::about(app, None, Some(about_metadata()))?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::services(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::hide(app, None)?,
                    &PredefinedMenuItem::hide_others(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &quit,
                ],
            )?,
            #[cfg(not(any(
                target_os = "linux",
                target_os = "dragonfly",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd"
            )))]
            &Submenu::with_items(
                app,
                "File",
                true,
                &[
                    &PredefinedMenuItem::close_window(app, None)?,
                    #[cfg(not(target_os = "macos"))]
                    &quit,
                ],
            )?,
            &edit_menu,
            #[cfg(target_os = "macos")]
            &Submenu::with_items(
                app,
                "View",
                true,
                &[&PredefinedMenuItem::fullscreen(app, None)?],
            )?,
            &window_menu,
            &help_menu,
        ],
    )
}

/// Why a quit was refused (step 3/4 of the settle). The dialog text is
/// user-facing and PHI-free; `RetryDraftsUnpersisted` includes a count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuitRefusal {
    /// A recording or translation capture is in flight.
    RecordingActive,
    /// A file export is writing to a user-chosen path.
    ExportInFlight,
    /// A permanent Trash purge is still finishing (M2).
    PurgeInFlight,
    /// The pending editor edit could not be flushed.
    SaveFailed,
    /// Generated retry drafts could not be persisted before quit.
    RetryDraftsUnpersisted { count: usize },
}

impl QuitRefusal {
    fn dialog_title(&self) -> String {
        match self {
            QuitRefusal::RecordingActive => "Recording in progress".into(),
            QuitRefusal::ExportInFlight => "Export in progress".into(),
            QuitRefusal::PurgeInFlight => "Trash purge in progress".into(),
            QuitRefusal::SaveFailed => "Could not save your last edit".into(),
            QuitRefusal::RetryDraftsUnpersisted { .. } => "Generated draft(s) not saved".into(),
        }
    }

    fn dialog_body(&self) -> String {
        match self {
            QuitRefusal::RecordingActive => {
                "A recording is in progress. Stop it first, then quit FerriScribe.".into()
            }
            QuitRefusal::ExportInFlight => {
                "A file export is still writing. Try quitting again in a moment.".into()
            }
            QuitRefusal::PurgeInFlight => {
                "A permanent Trash purge is still finishing. Try quitting again in a moment.".into()
            }
            QuitRefusal::SaveFailed => {
                "Your latest edit could not be saved and is still open in the editor. \
                 Check the editor and try quitting again."
                    .into()
            }
            QuitRefusal::RetryDraftsUnpersisted { count } => {
                format!(
                    "Generated draft(s) for {} recording(s) could not be persisted \
                     to the database. Resolve them in the editor and try quitting again.",
                    count,
                )
            }
        }
    }
}

/// Side-effect summary returned by [`settle_recoverable_with_report`] so a
/// subsequent rollback (`ClosingLease::resume`) knows whether Office Sharing
/// was stopped and should log/emit a rollback notice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SettleReport {
    pub sharing_was_stopped: bool,
}

/// If `restart::exit_committed()` is true ONLY because an un-exited Windows
/// external-install `ClosingLease` is still held (and `!restart::is_restarting()`),
/// atomically take over that lease so Quit/Close can complete exit instead of
/// silently wedging the app (#138.1). Returns `None` when a normal quit or
/// committed restart owns exit.
pub(crate) fn try_take_over_prepared_external_install() -> Option<super::edit_barrier::ClosingLease>
{
    if restart::is_restarting() {
        return None;
    }
    restart::take_prepared_external_install()
}

/// Entry point from the menu event. Idempotent: a second Cmd+Q during
/// the settle window is ignored (the first request owns the sequence),
/// and a quit request during a committed update relaunch is swallowed.
/// If an un-exited Windows external-install lease is held, takes over
/// that lease and exits cleanly instead of leaving Quit unresponsive.
pub fn on_quit_requested(app: &tauri::AppHandle) {
    if restart::exit_committed() {
        if let Some(lease) = try_take_over_prepared_external_install() {
            tracing::info!(
                "quit requested while un-exited external-install lease was held — taking over exit"
            );
            let handle = app.clone();
            let _shutdown_task = tauri::async_runtime::spawn(async move {
                lease.commit_and_forget();
                exit_through_guard(&handle).await;
            });
            #[cfg(feature = "synthetic-native")]
            rust_medical_assistant_lib::synthetic_native::shutdown::track(
                rust_medical_assistant_lib::synthetic_native::shutdown::Surface::Menu,
                _shutdown_task.inner().abort_handle(),
            );
            return;
        }
        tracing::info!("quit requested while an exit is already committed — ignoring");
        return;
    }
    // Flag BEFORE spawning (step 2): from this instant `start_recording`
    // refuses, so no new take can open inside the settle window.
    if !restart::try_mark_quitting() {
        return;
    }
    let gate = super::edit_barrier::ExitGate;
    let handle = app.clone();
    let _shutdown_task = tauri::async_runtime::spawn(async move {
        quit_sequence(handle, gate).await;
    });
    #[cfg(feature = "synthetic-native")]
    rust_medical_assistant_lib::synthetic_native::shutdown::track(
        rust_medical_assistant_lib::synthetic_native::shutdown::Surface::Menu,
        _shutdown_task.inner().abort_handle(),
    );
}

/// Coordinated window-CLOSE: the close-button / Close Window / Cmd+W
/// path (`lib.rs`'s CloseRequested handler). Destroying the LAST window
/// makes the runtime request exit, so a close IS a quit for
/// data-safety purposes — this routes it through the SAME settle
/// sequence as [`quit_sequence`] (recording refusal, export refusal,
/// pipeline/chat cancel, pending-edit flush, awaited sharing stop)
/// instead of the old best-effort stop-sharing-then-destroy, which
/// skipped the recording refusal and the edit flush entirely
/// (2026-10-14 close-while-recording fix: a mid-take close quit the
/// app without finalizing the take).
///
/// Differences from quit: the terminal action destroys the WINDOW (the
/// runtime's last-window exit then walks the atexit table through the
/// re-armed guard), and a refusal KEEPS the window open — the take or
/// edit keep running. The tray stays consistent on a refusal because
/// the window was never hidden or destroyed. Idempotent against a
/// concurrent quit/restart the same way [`on_quit_requested`] is:
/// while any exit is committed, the close is ignored — the running
/// sequence owns the exit. Deliberately NOT an `ExitRequested`
/// handler: `app.exit(0)` and `app.restart()` send that same event
/// with a code, and a blanket block there would break both.
pub(crate) async fn on_close_requested(app: &tauri::AppHandle, window: &tauri::WebviewWindow) {
    if restart::exit_committed() {
        if let Some(lease) = try_take_over_prepared_external_install() {
            tracing::info!(
                "window close took over un-exited external-install lease — proceeding to close"
            );
            if close_through_guard(window).await {
                lease.commit_and_forget();
            } else {
                lease.resume().await;
            }
            return;
        }
        tracing::info!("window close while an exit is already committed — ignoring");
        return;
    }
    // Flag BEFORE settling (quit step 2's TOCTOU gate, same rationale):
    // from this instant `start_recording` refuses, so no new take can
    // open between the settle checks and the destroy. Withdrawn below
    // on refusal.
    if !restart::try_mark_quitting() {
        return;
    }
    let gate = super::edit_barrier::ExitGate;

    // Step 1 — try_state, never state(): recovery/fatal/restore boots manage
    // no AppState. Still acquire the shared `RecoveryInFlightGuard` exit gate
    // so native window close can never terminate an active restore/wipe/recovery.
    let mut frontier = None;
    let mut recovery_gate = None;
    let refusal = match app.try_state::<AppState>() {
        None => match super::recovery::RecoveryInFlightGuard::try_acquire() {
            Ok(g) => {
                tracing::info!(
                    "window close with no app state (recovery/fatal/restore boot) — closing"
                );
                recovery_gate = Some(g);
                None
            }
            Err(_) => {
                tracing::info!(
                    "window close blocked: recovery/restore operation is currently in progress"
                );
                let _ = app.emit(
                    "recovery-exit-blocked",
                    "Wait for restore to finish before closing FerriScribe.",
                );
                return;
            }
        },
        Some(state) => {
            match prepare_quit_frontier(app, &state).await {
                Ok(lease) => frontier = Some(lease),
                Err(reason) => {
                    show_refusal_dialog(app, reason);
                    return;
                }
            }

            // Cancel in-flight pipelines/chat and stop sharing FIRST
            // (accept-and-recover quit policy), then enforce the final
            // retry-draft / active-publish barrier so only actual unpersisted
            // drafts or post-inference publishes block close (never
            // cancellable pre-inference pipelines).
            let sharing_was_running = state.sharing.read().await.is_some();
            let settle_refusal = match tokio::time::timeout(
                QUIT_SETTLE_TIMEOUT,
                settle_recoverable_with_report(&state),
            )
            .await
            {
                Ok(Ok(report)) => {
                    if report.sharing_was_stopped
                        && let Some(lease) = frontier.as_mut()
                    {
                        lease.mark_sharing_stopped();
                    }
                    None
                }
                Ok(Err(reason)) => Some(reason),
                Err(_) => {
                    if sharing_was_running
                        && state.sharing.read().await.is_none()
                        && let Some(lease) = frontier.as_mut()
                    {
                        lease.mark_sharing_stopped();
                    }
                    // Kinds/counts only (PHI); recovery mirrors quit.
                    tracing::warn!(
                        timeout_secs = QUIT_SETTLE_TIMEOUT.as_secs(),
                        "window-close settle timed out — proceeding to close"
                    );
                    None
                }
            };
            // C2 (Stage17 R3): FINAL live retry-draft check AFTER the
            // pipeline/sharing settle — any stored retry draft or active
            // post-inference publish blocks close so completed work is never
            // lost.
            match settle_refusal {
                Some(reason) => Some(reason),
                None => {
                    let remaining = super::edit_barrier::persist_retry_drafts_bounded(
                        &state,
                        QUIT_SETTLE_TIMEOUT,
                    )
                    .await;
                    if remaining > 0 {
                        tracing::info!(
                            retry_draft_count = remaining,
                            "close refused after settle: {remaining} retry draft(s) unpersisted"
                        );
                        Some(QuitRefusal::RetryDraftsUnpersisted { count: remaining })
                    } else {
                        None
                    }
                }
            }
        }
    };

    if let Some(reason) = refusal {
        // Await frontier resume BEFORE `gate` drops and clears `QUITTING` so
        // an immediate retry cannot race an async resume task.
        if let Some(lease) = frontier.take() {
            lease.resume().await;
        }
        drop(recovery_gate);
        tracing::info!(
            reason = ?reason,
            "window close refused — window stays open (flag withdrawn)"
        );
        show_refusal_dialog(app, reason);
        return;
    }

    if close_through_guard(window).await {
        if let Some(lease) = frontier {
            lease.commit_and_forget();
        }
        if let Some(rg) = recovery_gate {
            std::mem::forget(rg);
        }
        std::mem::forget(gate);
    } else if let Some(lease) = frontier {
        // `window.destroy()` failed — the app stays alive, so explicitly await
        // frontier resume before `gate` drops and clears `QUITTING`.
        lease.resume().await;
    }
}

/// Terminal step of a successful window close: final log line, THEN
/// guard re-arm, THEN fallible `destroy()`, and ONLY once `destroy()`
/// succeeds (terminal exit committed) flush/drop `LOG_GUARD`. Dropping
/// `LOG_GUARD` before a fallible `destroy()` would permanently kill file
/// logging if `destroy()` failed and the app remained open. `rearm_exit_guard`
/// stays before `destroy()` so the runtime's last-window exit walks our
/// newest atexit entry even if teardown runs immediately. `destroy()` (not
/// `close()`) closes without re-firing CloseRequested, so this cannot
/// re-enter.
async fn close_through_guard(window: &tauri::WebviewWindow) -> bool {
    #[cfg(feature = "synthetic-native")]
    rust_medical_assistant_lib::synthetic_native::shutdown::terminal(
        window.app_handle(),
        rust_medical_assistant_lib::synthetic_native::shutdown::Surface::Close,
    )
    .unwrap_or_else(|_| std::process::exit(4));
    tracing::info!(
        exit_kind = ?restart::ExitKind::NormalQuit,
        "FerriScribe exiting (window close)"
    );
    restart::rearm_exit_guard();
    if window.destroy().is_err() {
        tracing::warn!("window close destroy failed — keeping app running");
        return false;
    }
    restart::flush_log_buffer();
    true
}

/// Decide whether a recovery/restore-shell native exit (menu Quit or window
/// close when `AppState` is absent) may proceed. Acquires the shared atomic
/// `RecoveryInFlightGuard` gate — refusing if a restore/recovery holds it.
pub(crate) fn try_reserve_native_recovery_exit()
-> Result<super::recovery::RecoveryInFlightGuard, &'static str> {
    super::recovery::RecoveryInFlightGuard::try_acquire()
        .map_err(|_| "Wait for restore to finish before quitting FerriScribe.")
}

/// The full quit sequence (module docs, steps 1–7). Never blocks the
/// main thread: menu events fire on the run loop, so the body is
/// spawned by [`on_quit_requested`] and only fast, send-safe calls
/// happen there.
async fn quit_sequence(app: tauri::AppHandle, gate: super::edit_barrier::ExitGate) {
    // Step 1 — try_state, never state(): recovery/fatal/restore boots manage
    // RecoveryState/FatalErrorState/RestoreModeState instead. Still acquire
    // the shared `RecoveryInFlightGuard` exit gate so Cmd+Q / menu Quit can
    // never kill an active restore or recovery operation.
    let Some(state) = app.try_state::<AppState>() else {
        match try_reserve_native_recovery_exit() {
            Ok(recovery_gate) => {
                tracing::info!(
                    "quit requested with no app state (recovery/fatal/restore boot) — exiting"
                );
                std::mem::forget(recovery_gate);
                std::mem::forget(gate);
                exit_through_guard(&app).await;
            }
            Err(msg) => {
                tracing::info!("quit blocked: recovery/restore operation is currently in progress");
                let _ = app.emit("recovery-exit-blocked", msg);
            }
        }
        return;
    };

    // Edits have their OWN refusal-on-timeout barrier; only recoverable
    // pipeline/sharing work runs under the historical proceed-on-timeout.
    let mut frontier = match prepare_quit_frontier(&app, &state).await {
        Ok(lease) => lease,
        Err(reason) => {
            show_refusal_dialog(&app, reason);
            return;
        }
    };

    // Step 3b/5: cancel in-flight pre-inference pipelines/chat and stop
    // sharing FIRST (accept-and-recover quit policy), then enforce the
    // retry-draft / active-publish barrier so only actual stored retry drafts
    // or active post-inference publishes block exit — never cancellable
    // pre-inference pipelines.
    let sharing_was_running = state.sharing.read().await.is_some();
    let refusal =
        match tokio::time::timeout(QUIT_SETTLE_TIMEOUT, settle_recoverable_with_report(&state))
            .await
        {
            Ok(Ok(report)) => {
                if report.sharing_was_stopped {
                    frontier.mark_sharing_stopped();
                }
                None
            }
            Ok(Err(reason)) => Some(reason),
            Err(_) => {
                if sharing_was_running && state.sharing.read().await.is_none() {
                    frontier.mark_sharing_stopped();
                }
                // Kinds/counts only (PHI): what was still settling is
                // recoverable by the boot sweeps named in the module docs.
                tracing::warn!(
                    timeout_secs = QUIT_SETTLE_TIMEOUT.as_secs(),
                    pipelines_cancelled = cancelled_pipeline_count(&state),
                    "quit settle timed out — proceeding to exit"
                );
                None
            }
        };
    // C2 (Stage17 R3): FINAL live retry-draft check AFTER the settle — any
    // stored retry draft or active post-inference publish must block the exit,
    // never losing completed output.
    let refusal = match refusal {
        Some(reason) => Some(reason),
        None => {
            let remaining =
                super::edit_barrier::persist_retry_drafts_bounded(&state, QUIT_SETTLE_TIMEOUT)
                    .await;
            if remaining > 0 {
                tracing::info!(
                    retry_draft_count = remaining,
                    "quit refused after settle: {remaining} retry draft(s) unpersisted"
                );
                Some(QuitRefusal::RetryDraftsUnpersisted { count: remaining })
            } else {
                None
            }
        }
    };

    if let Some(reason) = refusal {
        // Await frontier resume BEFORE `gate` drops and clears `QUITTING` so
        // post-refusal retries cannot race an async resume task.
        frontier.resume().await;
        tracing::info!(
            reason = ?reason,
            "quit refused — app keeps running (flag withdrawn)"
        );
        show_refusal_dialog(&app, reason);
        return;
    }

    frontier.commit_and_forget(); // Keep admission sealed until terminal exit.
    std::mem::forget(gate);
    exit_through_guard(&app).await;
}

/// Steps 3–5 of the settle: refuse-or-cancel in-flight work, flush the
/// pending edit, stop sharing (awaited). Factored out so the timeout
/// wiring in [`quit_sequence`] is exercised by tests against the same
/// function production runs.
/// Map an error from `edit_barrier::prepare_exit` or
/// `restart::ensure_safe_to_restart` to the specific `QuitRefusal` so
/// unpersisted retry drafts, late recordings, and in-flight file exports
/// surface their accurate refusal dialog instead of a generic `SaveFailed`.
fn map_exit_refusal(err: &medical_core::error::AppError) -> QuitRefusal {
    if let medical_core::error::AppError::InvalidInput(msg) = err {
        if msg.starts_with(restart::refusal::RECORDING_ACTIVE) {
            return QuitRefusal::RecordingActive;
        }
        if msg.starts_with(super::edit_barrier::EXPORT_IN_FLIGHT_REFUSAL) {
            return QuitRefusal::ExportInFlight;
        }
        if msg.starts_with(super::edit_barrier::PURGE_IN_FLIGHT_REFUSAL)
            || msg.starts_with(restart::refusal::PURGE_IN_FLIGHT)
        {
            return QuitRefusal::PurgeInFlight;
        }
        if let Some(rest) = msg.strip_prefix(restart::refusal::RETRY_DRAFTS_UNPERSISTED) {
            let count = rest
                .trim_start()
                .strip_prefix('(')
                .and_then(|s| s.split_whitespace().next())
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|&n| n > 0)
                .unwrap_or(1);
            return QuitRefusal::RetryDraftsUnpersisted { count };
        }
    }
    QuitRefusal::SaveFailed
}

#[cfg(test)]
async fn settle_for_quit(state: &AppState) -> Result<(), QuitRefusal> {
    preflight_for_quit(state).await?;
    restart::ensure_safe_to_restart(state)
        .await
        .map_err(|e| map_exit_refusal(&e))?;
    settle_recoverable(state).await
}

async fn prepare_quit_frontier(
    app: &tauri::AppHandle,
    state: &AppState,
) -> Result<super::edit_barrier::ClosingLease, QuitRefusal> {
    // M2: give any in-flight `purge_trash_now` a brief bounded window to finish
    // shredding/evicting before checking preflight so quick purges exit
    // smoothly while long purges refuse cleanly.
    crate::state::wait_for_active_purges_bounded(state, Duration::from_secs(2)).await;
    preflight_for_quit(state).await?;
    super::edit_barrier::prepare_exit(app, state)
        .await
        .map_err(|e| map_exit_refusal(&e))
}

pub(crate) async fn preflight_for_quit(state: &AppState) -> Result<(), QuitRefusal> {
    if *state.recording_active.lock().await {
        return Err(QuitRefusal::RecordingActive);
    }
    if file_export_in_flight() > 0 {
        return Err(QuitRefusal::ExportInFlight);
    }
    if state.active_purges.load(Ordering::SeqCst) > 0 {
        return Err(QuitRefusal::PurgeInFlight);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn settle_recoverable(state: &AppState) -> Result<(), QuitRefusal> {
    settle_recoverable_with_report(state).await.map(|_| ())
}

pub(crate) async fn settle_recoverable_with_report(
    state: &AppState,
) -> Result<SettleReport, QuitRefusal> {
    // Step 3a — REFUSE over live capture. Medical recordings and
    // translation captures share `recording_active`; finalization lives
    // in the stop path's task, not under our control.
    if *state.recording_active.lock().await {
        return Err(QuitRefusal::RecordingActive);
    }

    // Step 3a' — REFUSE over an in-flight file export (plaintext PHI
    // WAV mid-write; see `file_export_in_flight`).
    let exports = file_export_in_flight();
    if exports > 0 {
        return Err(QuitRefusal::ExportInFlight);
    }

    // Step 3a'' — REFUSE over an in-flight permanent Trash purge (M2).
    if state.active_purges.load(Ordering::SeqCst) > 0 {
        return Err(QuitRefusal::PurgeInFlight);
    }

    // Step 3b — CANCEL pipelines, standalone generations, chat streams,
    // active OCR batches, screenshot OCR (and drain its subprocess / temp
    // PNG / overlay / pill cleanup), model downloads, and the standalone
    // letter writer BEFORE `stop_sharing_inner` (accept-and-recover: boot
    // sweeps pick up any partial artifacts on next launch, and cancelling
    // model downloads prevents long transfers from starving shutdown).
    let pipelines = cancel_inflight_pipelines(state);
    let generations = cancel_inflight_generations(state);
    let chat = cancel_active_chat_stream(state);
    let ocr_batches = super::ocr::cancel_active_ocr_batches();
    let model_downloads = super::models::cancel_all_model_downloads();
    let letter_writer = super::generation::letter_writer::cancel_letter_writer_inner(state)
        .unwrap_or_else(|e| {
            tracing::warn!(
                error_kind = e.kind_str(),
                "letter writer cancel failed during quit — continuing"
            );
            false
        });
    let screenshot_ocr = super::screenshot_ocr::cancel_and_drain_for_shutdown(
        super::screenshot_ocr::SCREENSHOT_OCR_SHUTDOWN_DRAIN_TIMEOUT,
    )
    .await;
    // Stop any initialized local TTS read-aloud BEFORE `stop_sharing_inner` so
    // confidential patient audio is silenced immediately (even if sharing stop
    // blocks until `QUIT_SETTLE_TIMEOUT`). Keeps the singleton provider in
    // `state.tts` so a subsequent post-settle refusal (e.g. unpersisted retry
    // drafts) leaves TTS usable without re-registering macOS's single-use
    // ObjC delegate class.
    let tts_stopped = stop_tts_for_shutdown(state).await;
    // Shred any retained Translate-tab `StoppedPendingRetry` plaintext WAV and
    // arm cancellation on an in-flight `Processing` utterance so no unencrypted
    // utterance audio survives quit/close/restart.
    let translation_retry_cleaned =
        super::translation::shred_pending_retry_for_shutdown(state).await;
    if pipelines > 0
        || generations > 0
        || chat
        || ocr_batches > 0
        || screenshot_ocr.cancelled
        || model_downloads > 0
        || letter_writer
        || tts_stopped
        || translation_retry_cleaned
    {
        tracing::info!(
            pipelines_cancelled = pipelines,
            generations_cancelled = generations,
            chat_cancelled = chat,
            ocr_batches_cancelled = ocr_batches,
            screenshot_ocr_cancelled = screenshot_ocr.cancelled,
            screenshot_ocr_drained = screenshot_ocr.drained,
            model_downloads_cancelled = model_downloads,
            letter_writer_cancelled = letter_writer,
            tts_stopped = tts_stopped,
            translation_retry_cleaned = translation_retry_cleaned,
            "cancelled in-flight work before quit"
        );
    }
    if screenshot_ocr.cancelled && !screenshot_ocr.drained {
        tracing::warn!(
            timeout_ms =
                super::screenshot_ocr::SCREENSHOT_OCR_SHUTDOWN_DRAIN_TIMEOUT.as_millis() as u64,
            "screenshot OCR cleanup drain timed out during quit — continuing"
        );
    }

    // Step 3c — cancel any lingering live-diarization worker and drop cached
    // precomputed turns so no background thread or RAM survives quit.
    {
        let live_diar = std::sync::Arc::clone(&state.live_diarization);
        let _ = tokio::task::spawn_blocking(move || live_diar.shutdown()).await;
    }

    // Edit durability already proved before entering this independently
    // bounded recoverable pipeline/sharing phase.

    // Step 5 — stop office sharing, AWAITED (kills the whisper child).
    // A failure here must not block the quit: the alternative (keeping
    // the app alive on a stop failure) orphans the child on the happy
    // path's error twin. Kind only. The persisted server config
    // (`sharing-server.json`) is deliberately NOT cleared — quit stops
    // keep the marker so office-server mode auto-resumes on next launch;
    // only the explicit Stop sharing command clears it.
    let sharing_was_running = state.sharing.read().await.is_some();
    if let Err(e) = super::sharing::stop_sharing_inner(state).await {
        tracing::warn!(
            error_kind = e.kind_str(),
            "sharing stop failed during quit — continuing"
        );
    }
    let sharing_was_stopped = sharing_was_running && state.sharing.read().await.is_none();

    Ok(SettleReport {
        sharing_was_stopped,
    })
}

/// Best-effort bounded stop of any initialized local TTS playback during
/// coordinated quit / close / restart. Never spawns the OS speech engine if
/// `state.tts` is `None`, and bounds both mutex acquisition (in case
/// `get_or_init_tts` is mid-init) and `tts.stop()` so a wedged OS speech
/// engine cannot hang shutdown.
async fn stop_tts_for_shutdown(state: &AppState) -> bool {
    stop_tts_for_shutdown_with_timeout(state, TTS_SHUTDOWN_STOP_TIMEOUT).await
}

async fn stop_tts_for_shutdown_with_timeout(state: &AppState, timeout: Duration) -> bool {
    let result = tokio::time::timeout(timeout, async {
        let tts = state.tts.lock().await.clone();
        let Some(tts) = tts else {
            return Ok(false);
        };
        tts.stop().await.map(|()| true)
    })
    .await;

    match result {
        Ok(Ok(stopped)) => stopped,
        Ok(Err(e)) => {
            tracing::warn!(
                error_kind = e.kind_str(),
                "local TTS stop failed during quit — continuing"
            );
            false
        }
        Err(_) => {
            tracing::warn!(
                timeout_ms = timeout.as_millis() as u64,
                "local TTS stop timed out during quit — continuing"
            );
            false
        }
    }
}

/// Best-effort synchronous local TTS stop and seal for Tauri's `RunEvent::Exit`
/// callback (cannot `.await`, and catches any exit path that bypassed
/// `settle_recoverable` or any speech started during teardown). Sealing
/// ensures no racing Tokio task can enqueue new TTS speech between
/// `RunEvent::Exit` and process termination. Uses `try_state` (safe on
/// recovery/fatal/restore boots) and `try_lock` (never blocks if
/// `get_or_init_tts` holds the mutex).
pub(crate) fn stop_tts_sync_on_exit(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    stop_tts_sync_if_initialized(&state, TTS_EXIT_SYNC_STOP_TIMEOUT);
}

pub(crate) fn stop_tts_sync_if_initialized(state: &AppState, timeout: Duration) -> bool {
    let Ok(guard) = state.tts.try_lock() else {
        tracing::warn!(
            contended = true,
            "local TTS mutex contended at exit — skipping sync stop"
        );
        return false;
    };
    let Some(tts) = guard.clone() else {
        return false;
    };
    drop(guard);
    if let Err(e) = tts.stop_and_seal_blocking(timeout) {
        tracing::warn!(
            error_kind = e.kind_str(),
            "local TTS sync stop failed during exit — continuing"
        );
        return false;
    }
    true
}

/// Fire every registered pipeline cancel token; returns how many. Uses
/// `cancel_pipeline`'s exact mechanism (token `.cancel()`), so in-flight
/// stages bail at their poll points.
fn cancel_inflight_pipelines(state: &AppState) -> usize {
    match state.pipeline_cancels.lock() {
        Ok(tokens) => {
            let count = tokens.len();
            for token in tokens.values() {
                token.cancel();
            }
            count
        }
        Err(_) => {
            tracing::warn!(poisoned = true, "pipeline cancel registry poisoned at quit");
            0
        }
    }
}

/// Fire every active standalone-generation cancel token; returns how many were
/// signalled. Uses `cancel_generation`'s exact mechanism (token `.cancel()`),
/// skipping tokens that are already cancelled (e.g. runs already committed to
/// durable publication, which are governed by the exit barrier).
fn cancel_inflight_generations(state: &AppState) -> usize {
    match state.generation_locks.lock() {
        Ok(tokens) => {
            let mut count = 0;
            for token in tokens.values() {
                if !token.is_cancelled() {
                    token.cancel();
                    count += 1;
                }
            }
            count
        }
        Err(_) => {
            tracing::warn!(
                poisoned = true,
                "generation cancel registry poisoned at quit"
            );
            0
        }
    }
}

fn cancelled_pipeline_count(state: &AppState) -> usize {
    state
        .pipeline_cancels
        .lock()
        .map(|tokens| tokens.len())
        .unwrap_or(0)
}

/// Cancel the active chat stream and any in-flight agent runs (same mechanism
/// as `chat_cancel_stream`). Returns whether any chat work was active.
/// Recovers from poisoned cancel mutexes so cancellation still propagates
/// after an unrelated panic.
fn cancel_active_chat_stream(state: &AppState) -> bool {
    let stream_cancelled = {
        let slot = state.chat_stream_cancel.lock().unwrap_or_else(|e| {
            tracing::warn!(poisoned = true, "chat stream cancel slot poisoned at quit");
            e.into_inner()
        });
        match slot.as_ref() {
            Some((_slot_id, _stream_id, token)) => {
                token.cancel();
                true
            }
            None => false,
        }
    };
    let agent_cancelled = {
        let tokens = state.chat_agent_cancels.lock().unwrap_or_else(|e| {
            tracing::warn!(
                poisoned = true,
                "chat agent cancel registry poisoned at quit"
            );
            e.into_inner()
        });
        let any = !tokens.is_empty();
        for token in tokens.values() {
            token.cancel();
        }
        any
    };
    stream_cancelled || agent_cancelled
}

/// Step 6 + termination: final log line, then flush the non-blocking
/// buffer (dropping the worker guard flushes everything buffered before
/// it), then a LAST-LINE re-arm of the exit guard, then exit through
/// tauri — whose exit chain ends in the library `exit` the (re-armed,
/// therefore newest) atexit guard converts to `_exit(0)`. The re-arm is
/// the 2026-10-06 fix's layer 3: the boot-time guard alone loses the
/// LIFO walk to the ORT/knf destructors that register lazily at first
/// diarization inference, which is exactly how v0.77.12 still crashed.
async fn exit_through_guard(app: &tauri::AppHandle) {
    #[cfg(feature = "synthetic-native")]
    rust_medical_assistant_lib::synthetic_native::shutdown::terminal(
        app,
        rust_medical_assistant_lib::synthetic_native::shutdown::Surface::Menu,
    )
    .unwrap_or_else(|_| std::process::exit(4));
    // The exit kind on the final line mirrors restart_app's — log
    // forensics for "which deliberate exit fired" (what the 2026-09-23
    // investigation had to reconstruct from a crash report).
    tracing::info!(exit_kind = ?restart::ExitKind::RequestedExit, "FerriScribe exiting");
    restart::flush_log_buffer();
    // Our entry must be the newest in the atexit table when the library
    // exit walks it (module docs, restart.rs layer 3).
    restart::rearm_exit_guard();
    app.exit(0);
}

/// Surface a refusal natively — the webview is dying, so the dialog
/// plugin (registered for every boot) is the correct surface.
fn show_refusal_dialog(app: &tauri::AppHandle, reason: QuitRefusal) {
    #[cfg(feature = "synthetic-native")]
    rust_medical_assistant_lib::synthetic_native::shutdown::event(
        None,
        rust_medical_assistant_lib::synthetic_native::shutdown::Phase::Refused,
        None,
    );
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    app.dialog()
        .message(reason.dialog_body())
        .title(reason.dialog_title())
        .kind(MessageDialogKind::Warning)
        .show(|_| {});
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    /// PHI structural pin (mirror of `guard_defaults_and_exit_choice_are_pinned`):
    /// no tracing macro in this module may reference edit content or
    /// format an error Display into a log line. Comment-stripped source;
    /// the forbidden literals are assembled at runtime so this test's own
    /// text cannot match.
    #[test]
    fn quit_module_never_logs_content() {
        let code: String = include_str!("quit.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///")
                    || t.starts_with("//!")
                    || t.starts_with("//")
                    || t.starts_with('*'))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let edit_pat = ["edit", ".", "value"].concat();
        assert!(
            !code.contains(&edit_pat),
            "the quit path must never log edit content"
        );
        let value_field_pat = ["val", "ue ="].concat();
        assert!(
            !code.contains(&value_field_pat),
            "the quit path must never log values into tracing fields"
        );
        // The Display-formatting idiom is banned here: an AppError
        // Display can embed PHI-adjacent DB text. kind_str() is the
        // sanctioned spelling.
        let display_fmt = [" = ", "%"].concat();
        assert!(
            !code.contains(&display_fmt),
            "quit logs carry error kinds (kind_str), never formatted Display"
        );
    }

    /// The refusal dialog texts must be non-empty for all variants
    /// (static literals or formatted; `RetryDraftsUnpersisted` includes
    /// a count, so its message is dynamic but non-empty).
    #[test]
    fn refusal_dialogs_are_nonempty() {
        for reason in [
            QuitRefusal::RecordingActive,
            QuitRefusal::ExportInFlight,
            QuitRefusal::PurgeInFlight,
            QuitRefusal::SaveFailed,
            QuitRefusal::RetryDraftsUnpersisted { count: 1 },
        ] {
            assert!(!reason.dialog_title().is_empty());
            assert!(!reason.dialog_body().is_empty());
        }
    }

    /// 2026-10-06 fix pin: the terminal step must re-arm the exit guard
    /// AFTER flushing the log and BEFORE `app.exit(0)`'s library exit
    /// walks the atexit table — the boot-time guard alone lost that walk
    /// (v0.77.12 field crash). Comment-stripped source, ordering by
    /// byte position, per the restart.rs pin style.
    #[test]
    fn exit_path_rearms_after_flush_before_exit() {
        let code: String = include_str!("quit.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let body = code
            .split("async fn exit_through_guard(")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("exit_through_guard must exist");
        let flush = body
            .find("restart::flush_log_buffer();")
            .expect("exit path must flush the log buffer");
        let rearm = body
            .find("restart::rearm_exit_guard();")
            .expect("exit path must re-arm the exit guard");
        let exit = body
            .find("app.exit(0);")
            .expect("exit path must terminate through tauri");
        assert!(
            flush < rearm && rearm < exit,
            "exit_through_guard must flush → re-arm → exit, in that order"
        );
    }

    /// The in-flight export counter round-trips and the RAII guard
    /// decrements on early drop — the quit gate depends on it reaching
    /// zero exactly when the export's write window ends.
    #[test]
    fn file_export_counter_tracks_raii_guard() {
        let _serial = medical_security::keychain::serial_test_lock();
        let before = file_export_in_flight();
        {
            let _t = track_file_export();
            assert_eq!(file_export_in_flight(), before + 1);
            let _t2 = track_file_export();
            assert_eq!(file_export_in_flight(), before + 2);
        }
        assert_eq!(file_export_in_flight(), before);
    }

    /// Run an async settle test under `serial_test_lock()` on a dedicated
    /// current-thread Tokio runtime so the `std::sync::MutexGuard` is never
    /// held across an async worker yield and process-global shutdown statics
    /// (`QUITTING`, `FILE_EXPORT_IN_FLIGHT`, `SCREENSHOT_OCR_TRACKER`,
    /// `ACTIVE_OCR_BATCHES`) cannot race across parallel tests.
    fn run_serialized_quit_test<F, Fut>(f: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _serial = medical_security::keychain::serial_test_lock();
        struct ClearQuittingGuard;
        impl Drop for ClearQuittingGuard {
            fn drop(&mut self) {
                restart::clear_quitting();
            }
        }
        let _clear = ClearQuittingGuard;
        restart::clear_quitting();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(f());
    }

    // ── settle_for_quit (steps 3–5) against a real AppState ────────────

    async fn quit_test_state() -> AppState {
        // Same construction shape as generation::test_helpers (in-memory
        // DB, no keychain), trimmed to what the settle touches. The
        // provider registry stays empty: the settle path never resolves
        // a provider (sharing stop with an empty slot is a no-op).
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().expect("db"));
        let tool_registry = medical_agents::tools::ToolRegistry::with_offline_clinical_tools();
        let orchestrator = std::sync::Arc::new(
            medical_agents::orchestrator::AgentOrchestrator::new(tool_registry),
        );
        let tmp = tempfile::tempdir().expect("tempdir");
        let keys = medical_security::key_storage::KeyStorage::open(&tmp.path().join("config"))
            .expect("keys");
        std::mem::forget(tmp);
        AppState {
            _data_dir_ownership: crate::state::AppState::test_data_dir_lease(),
            edit_coordinator: std::sync::Arc::new(crate::edit_coordinator::EditCoordinator::new(
                std::sync::Arc::clone(&db),
            )),
            db,
            keys: std::sync::Arc::new(keys),
            data_dir: std::path::PathBuf::from("/tmp/quit-test-data"),
            file_sweep_lock: Default::default(),
            active_purges: Default::default(),
            purge_done_notify: Default::default(),
            recording_active: std::sync::Arc::new(tokio::sync::Mutex::new(false)),
            pending_edit: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
            ai_providers: std::sync::Arc::new(tokio::sync::Mutex::new(
                medical_ai_providers::ProviderRegistry::new(),
            )),
            stt_providers: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
            stt_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ai_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            orchestrator,
            chat_doc_index: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
            capture_handle: std::sync::Arc::new(std::sync::Mutex::new(
                crate::state::SendCaptureHandle(None, None),
            )),
            current_recording: std::sync::Arc::new(std::sync::Mutex::new(None)),
            translation: std::sync::Arc::new(tokio::sync::Mutex::new(Default::default())),
            active_translation_wav: std::sync::Arc::new(std::sync::Mutex::new(None)),
            tts: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
            pipeline_cancels: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
            generation_locks: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
            sharing: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            sharing_lifecycle: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            vocab_api: tokio::sync::RwLock::new(None),
            ollama_provider: tokio::sync::RwLock::new(None),
            lmstudio_provider: tokio::sync::RwLock::new(None),
            omlx_provider: tokio::sync::RwLock::new(None),
            remote_stt_provider: tokio::sync::RwLock::new(None),
            local_stt_provider: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            http_client: std::sync::Arc::new(reqwest::Client::new()),
            content_sync_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            chat_stream_cancel: std::sync::Arc::new(std::sync::Mutex::new(None)),
            chat_agent_cancels: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
            letter_writer_cancel: std::sync::Arc::new(std::sync::Mutex::new(None)),
            content_sse_cancel: std::sync::Arc::new(std::sync::Mutex::new(None)),
            condition_sse_cancel: std::sync::Arc::new(std::sync::Mutex::new(None)),
            dict_sse_cancel: std::sync::Arc::new(std::sync::Mutex::new(None)),
            pairing_cache: std::sync::Arc::new(crate::state::PairingCache::new()),
            live_diarization: std::sync::Arc::new(
                crate::live_diarization::LiveDiarizationManager::new(),
            ),
        }
    }

    #[test]
    fn settle_refuses_over_live_recording() {
        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            *state.recording_active.lock().await = true;
            assert_eq!(
                settle_for_quit(&state).await,
                Err(QuitRefusal::RecordingActive)
            );
        });
    }

    #[test]
    fn settle_refuses_over_in_flight_export() {
        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            let _export = track_file_export();
            assert_eq!(
                settle_for_quit(&state).await,
                Err(QuitRefusal::ExportInFlight)
            );
        });
    }

    #[test]
    fn settle_cancels_pipelines_and_chat_then_settles() {
        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            let pipeline_token = CancellationToken::new();
            let chat_token = CancellationToken::new();
            let agent_token = CancellationToken::new();
            let ocr_token = CancellationToken::new();
            let _ocr_guard = super::super::ocr::register_test_ocr_batch(ocr_token.clone());
            let model_slot = super::super::models::model_download_registry()
                .try_acquire("test-quit-model-download")
                .expect("acquire test model download slot");
            let model_token = model_slot.token();
            let letter_writer_token = CancellationToken::new();
            *state.letter_writer_cancel.lock().unwrap() = Some(letter_writer_token.clone());
            state
                .pipeline_cancels
                .lock()
                .unwrap()
                .insert("r1".to_string(), pipeline_token.clone());
            *state.chat_stream_cancel.lock().unwrap() =
                Some((1, "s1".to_string(), chat_token.clone()));
            state
                .chat_agent_cancels
                .lock()
                .unwrap()
                .insert(1, agent_token.clone());

            // Empty sharing slot + no pending edit: the settle runs to Ok and
            // `stop_sharing_inner` completes (writes to the cfg(test) app-data
            // tempdir, never the developer's real one).
            settle_for_quit(&state)
                .await
                .expect("idle state must settle cleanly");
            assert!(pipeline_token.is_cancelled());
            assert!(chat_token.is_cancelled());
            assert!(agent_token.is_cancelled());
            assert!(ocr_token.is_cancelled());
            assert!(
                model_token.is_cancelled(),
                "settle_recoverable must cancel active model downloads before stopping sharing"
            );
            assert!(
                letter_writer_token.is_cancelled(),
                "settle_recoverable must cancel active letter writer runs before stopping sharing"
            );
            drop(model_slot);
        });
    }

    #[test]
    fn settle_cancels_and_drains_active_screenshot_ocr_and_shreds_temp_file() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            let slot = match super::super::screenshot_ocr::try_acquire_global_test_slot() {
                super::super::screenshot_ocr::AcquireOutcome::Acquired(s) => s,
                _ => panic!("screenshot OCR global slot must be idle"),
            };
            let token = slot.cancel_token();
            let tmp = tempfile::tempdir().unwrap();
            let temp_png = tmp.path().join("capture-quit.png");
            std::fs::write(&temp_png, b"synthetic-screenshot-phi").unwrap();
            let temp_png_task = temp_png.clone();
            let cleaned_up = Arc::new(AtomicBool::new(false));
            let cleaned_up_task = Arc::clone(&cleaned_up);

            let worker = tokio::spawn(async move {
                token.cancelled().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = medical_security::file_crypto::shred_and_unlink(&temp_png_task);
                cleaned_up_task.store(true, Ordering::SeqCst);
                drop(slot);
            });

            settle_for_quit(&state)
                .await
                .expect("settle_for_quit must cancel and drain active screenshot OCR");

            // Assert BEFORE awaiting `worker` so a broken drain that returns
            // early cannot pass vacuously by waiting on `worker.await`.
            assert!(
                cleaned_up.load(Ordering::SeqCst),
                "quit settle must wait for screenshot OCR cleanup before returning"
            );
            assert!(
                !temp_png.exists(),
                "screenshot temp PNG must be shredded and unlinked before quit proceeds"
            );
            assert!(
                !super::super::screenshot_ocr::is_global_in_flight(),
                "screenshot OCR in-flight slot must be released after quit settle"
            );

            worker.await.expect("screenshot OCR worker must finish");
        });
    }

    #[test]
    fn settle_cancels_active_generation_locks() {
        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            let gen_token_1 = CancellationToken::new();
            let gen_token_2 = CancellationToken::new();
            let disarmed_token = CancellationToken::new();
            disarmed_token.cancel();
            {
                let mut locks = state.generation_locks.lock().unwrap();
                locks.insert("rec-a".to_string(), gen_token_1.clone());
                locks.insert("rec-b".to_string(), gen_token_2.clone());
                locks.insert("rec-publishing".to_string(), disarmed_token.clone());
            }

            settle_for_quit(&state)
                .await
                .expect("active generations must cancel cleanly on quit");
            assert!(
                gen_token_1.is_cancelled(),
                "first standalone generation token must be cancelled by settle_recoverable"
            );
            assert!(
                gen_token_2.is_cancelled(),
                "second standalone generation token must be cancelled by settle_recoverable"
            );
            assert!(disarmed_token.is_cancelled());
        });
    }

    /// High #10-2 / Decision #3 regression: a pre-inference reservation held
    /// by an in-flight transcription/SOAP run must NOT block quit with a bogus
    /// `RetryDraftsUnpersisted` refusal — quit must cancel the pipeline and
    /// settle cleanly. Once the reservation promotes to active publication
    /// (`enter_publication`), quit MUST refuse with `RetryDraftsUnpersisted`.
    #[test]
    fn settle_cancels_pre_inference_pipeline_and_blocks_active_publish() {
        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            let pipeline_token = CancellationToken::new();
            state
                .pipeline_cancels
                .lock()
                .unwrap()
                .insert("r-pre".to_string(), pipeline_token.clone());

            let mut reservation = state
                .edit_coordinator
                .reserve_retry_capacity()
                .expect("reserve");
            reservation.mark_pre_inference();

            // Pre-inference: quit cancels the pipeline and settles cleanly.
            settle_for_quit(&state)
                .await
                .expect("pre-inference pipeline must cancel cleanly on quit");
            assert!(
                pipeline_token.is_cancelled(),
                "quit must fire the pipeline cancel token"
            );
            assert_eq!(
                state.edit_coordinator.persist_all_retry_drafts().await,
                0,
                "pre-inference reservation must not trigger RetryDraftsUnpersisted"
            );

            // Post-inference active publish: quit must refuse.
            reservation.enter_publication();
            assert_eq!(
                settle_for_quit(&state).await,
                Err(QuitRefusal::RetryDraftsUnpersisted { count: 1 }),
                "active post-inference publication must block quit"
            );
            drop(reservation);
            assert_eq!(state.edit_coordinator.persist_all_retry_drafts().await, 0);
        });
    }

    /// The hard bound (step 7): `stop_sharing_inner` waits out the
    /// sharing lifecycle lock against an in-flight start, which can be
    /// unbounded — the production timeout in `quit_sequence` exists for
    /// exactly this shape. Drives the SAME settle function under the
    /// SAME `tokio::time::timeout` wrapper, with the lock wedged.
    #[test]
    fn settle_is_bounded_when_sharing_stop_blocks() {
        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            // Wedge the lifecycle lock the way a slow `start_sharing_inner`
            // would: a task holds it (almost) forever.
            let lock = std::sync::Arc::clone(&state.sharing_lifecycle);
            let wedger = tokio::spawn(async move {
                let _guard = lock.lock().await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
            });
            tokio::time::sleep(Duration::from_millis(50)).await; // let it acquire

            let result =
                tokio::time::timeout(Duration::from_millis(400), settle_for_quit(&state)).await;
            assert!(
                result.is_err(),
                "settle must be time-bounded when the sharing stop blocks"
            );
            wedger.abort();
        });
    }

    // ── window-close path (2026-10-14 close-while-recording fix) ───────

    /// Behavioral pin for the close refusal's no-lost-edit half: the
    /// shared settle the close path runs must refuse (SaveFailed) when
    /// the pending debounced edit cannot be flushed — on close that
    /// refusal KEEPS the window open — AND the edit must be put back,
    /// never carried into a dying webview. A pending edit against a
    /// recording id with no DB row is the deterministic flush failure.
    #[test]
    fn close_settle_refuses_and_keeps_pending_edit_when_flush_fails() {
        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            *state.pending_edit.lock().await = Some(crate::state::PendingEdit {
                recording_id: "no-such-row".to_string(),
                field: "soap".to_string(),
                value: "x".to_string(),
            });
            assert_eq!(settle_for_quit(&state).await, Err(QuitRefusal::SaveFailed));
            assert!(
                state.pending_edit.lock().await.is_some(),
                "a refused close must put the pending edit back — never lose it"
            );
        });
    }

    /// Structural pin on the close entry point (needs a live
    /// WebviewWindow, so behavior is pinned by byte order on the
    /// comment-stripped source, per the restart.rs pin style): the quit
    /// flag is set BEFORE the settle runs (TOCTOU gate), the refusal
    /// branch shows the dialog and withdraws the flag WITHOUT touching
    /// the window, and the terminal destroys only after flush → re-arm.
    #[test]
    fn close_path_check_then_keep_ordering_is_pinned() {
        let code: String = include_str!("quit.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let body = code
            .split("pub(crate) async fn on_close_requested(")
            .nth(1)
            .and_then(|rest| rest.split("async fn close_through_guard").next())
            .expect("on_close_requested must exist");
        // Gate before flag, flag before settle.
        let gate = body
            .find("restart::exit_committed()")
            .expect("close must honor the shared exit gate");
        let mark = body
            .find("restart::try_mark_quitting()")
            .expect("close must mark the quit flag (TOCTOU gate)");
        let settle = body
            .find("prepare_quit_frontier(app, &state)")
            .expect("close must run the shared settle");
        assert!(
            gate < mark && mark < settle,
            "close must check the gate → mark the flag → settle, in that order"
        );
        // Refusal keeps the window: resume frontier + dialog + flag withdrawal, no destroy.
        let refusal = body
            .split("if let Some(reason) = refusal")
            .nth(1)
            .and_then(|rest| rest.split("if close_through_guard").next())
            .expect("refusal branch must exist");
        assert!(
            refusal.contains("lease.resume().await"),
            "a refused close must await ClosingLease::resume() before dropping ExitGate"
        );
        assert!(
            refusal.contains("show_refusal_dialog"),
            "a refused close must surface the native dialog"
        );
        assert!(
            body.contains("let gate = super::edit_barrier::ExitGate;")
                && refusal.contains("return;"),
            "a refused close must drop its RAII exit gate (also on cancellation)"
        );
        let destroy_pat = ["dest", "roy()"].concat();
        assert!(
            !refusal.contains(&destroy_pat),
            "a refused close must NOT destroy the window"
        );
        // Terminal ordering: re-arm → destroy → flush (flush_log_buffer drops
        // LOG_GUARD only once `window.destroy()` succeeds and terminal exit is
        // committed, so a failed destroy never permanently kills file logging).
        let terminal = code
            .split("async fn close_through_guard(")
            .nth(1)
            .and_then(|rest| rest.split("\npub(crate) fn ").next())
            .expect("close_through_guard must exist");
        let rearm = terminal
            .find("restart::rearm_exit_guard();")
            .expect("close terminal must re-arm the exit guard");
        let destroy = terminal
            .find(&destroy_pat)
            .expect("close terminal must destroy the window");
        let flush = terminal
            .find("restart::flush_log_buffer();")
            .expect("close terminal must flush the log buffer after destroy succeeds");
        assert!(
            rearm < destroy && destroy < flush,
            "close_through_guard must re-arm → destroy → flush (only after destroy succeeds)"
        );
    }

    /// Cross-file wiring pin (same style as
    /// `run_registers_the_diarization_rearm_hook`): the CloseRequested
    /// handler in lib.rs must route through the coordinated close, and
    /// the old best-effort inline sharing stop must be GONE from lib.rs
    /// (the shared settle owns stopping now — the inline call is the
    /// close-while-recording bug's shape).
    #[test]
    fn lib_close_handler_routes_through_coordinated_close() {
        let lib: String = include_str!("../lib.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            lib.contains("crate::commands::quit::on_close_requested("),
            "the CloseRequested handler must route through the coordinated close"
        );
        let inline_stop = ["stop_sharing", "_inner"].concat();
        assert!(
            !lib.contains(&inline_stop),
            "lib.rs must not stop sharing inline on close — the shared settle owns it"
        );
    }

    #[test]
    fn native_recovery_exit_blocks_while_restore_holds_gate_and_blocks_late_restore_when_exit_wins()
    {
        let _serial = medical_security::keychain::serial_test_lock();
        // Order A: active restore/recovery holds gate -> native Quit / CloseRequested refused.
        {
            let _restore = super::super::recovery::RecoveryInFlightGuard::try_acquire()
                .expect("restore acquires gate");
            let err = try_reserve_native_recovery_exit()
                .err()
                .expect("native quit/close must refuse while restore holds gate");
            assert!(err.contains("Wait for restore to finish"), "{err}");
        }

        // Order B: native exit reserves gate first -> late restore refused.
        {
            let _exit = try_reserve_native_recovery_exit().expect("idle native exit acquires gate");
            let err = super::super::recovery::RecoveryInFlightGuard::try_acquire()
                .err()
                .expect("restore must be refused once native exit owns gate");
            assert!(err.to_string().contains("already in progress"), "{err}");
        }
    }

    #[test]
    fn map_exit_refusal_distinguishes_retry_drafts_recording_export_purge_and_save_failed() {
        use medical_core::error::AppError;

        let retry_err = AppError::InvalidInput(format!(
            "{} (3 retry draft(s) remain)",
            restart::refusal::RETRY_DRAFTS_UNPERSISTED,
        ));
        assert_eq!(
            map_exit_refusal(&retry_err),
            QuitRefusal::RetryDraftsUnpersisted { count: 3 }
        );

        let recording_err = AppError::InvalidInput(restart::refusal::RECORDING_ACTIVE.into());
        assert_eq!(
            map_exit_refusal(&recording_err),
            QuitRefusal::RecordingActive
        );

        let export_err =
            AppError::InvalidInput(super::super::edit_barrier::EXPORT_IN_FLIGHT_REFUSAL.into());
        assert_eq!(map_exit_refusal(&export_err), QuitRefusal::ExportInFlight);

        let frontier_purge_err =
            AppError::InvalidInput(super::super::edit_barrier::PURGE_IN_FLIGHT_REFUSAL.into());
        assert_eq!(
            map_exit_refusal(&frontier_purge_err),
            QuitRefusal::PurgeInFlight
        );

        let restart_purge_err = AppError::InvalidInput(restart::refusal::PURGE_IN_FLIGHT.into());
        assert_eq!(
            map_exit_refusal(&restart_purge_err),
            QuitRefusal::PurgeInFlight
        );

        let save_err = AppError::InvalidInput(
            "EDIT_FRONTIER_REFUSED: edits retained; save/reconcile then retry".into(),
        );
        assert_eq!(map_exit_refusal(&save_err), QuitRefusal::SaveFailed);
    }

    #[test]
    fn settle_stops_initialized_tts_and_preserves_singleton() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            let stop_calls = Arc::new(AtomicUsize::new(0));
            let stop_calls_hook = Arc::clone(&stop_calls);
            let tts = medical_tts_providers::local_tts::LocalTtsProvider::new_stop_hook_for_test(
                move || {
                    stop_calls_hook.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .expect("test hook TTS provider");
            *state.tts.lock().await = Some(Arc::new(tts));

            settle_for_quit(&state)
                .await
                .expect("settle_for_quit must stop initialized TTS cleanly");
            assert_eq!(
                stop_calls.load(Ordering::SeqCst),
                1,
                "settle_recoverable must stop initialized local TTS"
            );
            assert!(
                state.tts.lock().await.is_some(),
                "settle_recoverable must keep the TTS singleton intact in case a post-settle check refuses quit"
            );
        });
    }

    #[test]
    fn settle_is_noop_when_tts_is_uninitialized() {
        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            assert!(state.tts.lock().await.is_none());

            settle_for_quit(&state)
                .await
                .expect("settle_for_quit must succeed when TTS is uninitialized");
            assert!(
                state.tts.lock().await.is_none(),
                "settle_recoverable must never initialize TTS during quit"
            );
        });
    }

    #[test]
    fn stop_tts_for_shutdown_is_bounded_when_mutex_contended_or_engine_wedged() {
        use std::sync::Arc;
        use std::sync::mpsc;
        use std::time::Instant;

        run_serialized_quit_test(|| async {
            // 1. Contended `state.tts` mutex (simulates slow `get_or_init_tts`).
            let state = quit_test_state().await;
            let tts_lock = Arc::clone(&state.tts);
            let holder = tokio::spawn(async move {
                let _guard = tts_lock.lock().await;
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
            tokio::time::sleep(Duration::from_millis(20)).await;

            let start = Instant::now();
            let stopped =
                stop_tts_for_shutdown_with_timeout(&state, Duration::from_millis(80)).await;
            assert!(!stopped, "contended TTS lock must time out cleanly");
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "shutdown TTS stop must be bounded when state.tts mutex is held"
            );
            holder.abort();
            let _ = holder.await;

            // 2. Wedged OS TTS engine (`stop()` blocks longer than timeout).
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let wedged_tts =
                medical_tts_providers::local_tts::LocalTtsProvider::new_stop_hook_for_test(
                    move || {
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                        Ok(())
                    },
                )
                .expect("wedged test hook TTS provider");
            *state.tts.lock().await = Some(Arc::new(wedged_tts));

            let start2 = Instant::now();
            let stopped2 =
                stop_tts_for_shutdown_with_timeout(&state, Duration::from_millis(80)).await;
            assert!(!stopped2, "wedged TTS stop must time out cleanly");
            assert!(
                start2.elapsed() < Duration::from_secs(1),
                "shutdown TTS stop must be bounded when OS speech engine hangs"
            );
            let _ = release_tx.send(());
        });
    }

    #[test]
    fn stop_tts_sync_if_initialized_handles_none_contended_and_active() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;

            // Uninitialized -> false, no panic, stays None.
            assert!(!stop_tts_sync_if_initialized(
                &state,
                Duration::from_millis(200)
            ));

            // Initialized -> stops synchronously and returns true.
            let stop_calls = Arc::new(AtomicUsize::new(0));
            let stop_calls_hook = Arc::clone(&stop_calls);
            let tts = medical_tts_providers::local_tts::LocalTtsProvider::new_stop_hook_for_test(
                move || {
                    stop_calls_hook.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .expect("test hook TTS provider");
            *state.tts.lock().await = Some(Arc::new(tts));

            assert!(stop_tts_sync_if_initialized(&state, Duration::from_secs(1)));
            assert_eq!(stop_calls.load(Ordering::SeqCst), 1);

            // Contended mutex -> try_lock skips immediately without blocking.
            let _held = state.tts.lock().await;
            assert!(!stop_tts_sync_if_initialized(
                &state,
                Duration::from_secs(1)
            ));
            assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn stop_tts_sync_seals_on_exit_while_settle_keeps_tts_usable() {
        use medical_core::types::tts::TtsConfig;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            let stop_calls = Arc::new(AtomicUsize::new(0));
            let stop_calls_hook = Arc::clone(&stop_calls);
            let tts = Arc::new(
                medical_tts_providers::local_tts::LocalTtsProvider::new_stop_hook_for_test(
                    move || {
                        stop_calls_hook.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .expect("test hook TTS provider"),
            );
            *state.tts.lock().await = Some(Arc::clone(&tts));

            // 1. `settle_recoverable` (`stop_tts_for_shutdown`) stops WITHOUT
            //    sealing so a post-settle refusal (e.g. unpersisted retry
            //    drafts) leaves TTS usable.
            settle_recoverable(&state)
                .await
                .expect("settle_recoverable must succeed");
            assert_eq!(
                stop_calls.load(Ordering::SeqCst),
                1,
                "settle_recoverable must stop initialized local TTS"
            );
            tts.synthesize("Still usable after refused quit", TtsConfig::default())
                .await
                .expect("settle_recoverable must not seal TTS");

            // 2. `stop_tts_sync_if_initialized` (called by `RunEvent::Exit`)
            //    both stops AND seals the provider so no racing task can
            //    enqueue speech before process exit.
            assert!(stop_tts_sync_if_initialized(&state, Duration::from_secs(1)));
            assert_eq!(
                stop_calls.load(Ordering::SeqCst),
                2,
                "stop_tts_sync_if_initialized must stop initialized local TTS"
            );
            let err = tts
                .synthesize("Blocked after RunEvent::Exit seal", TtsConfig::default())
                .await
                .expect_err("synthesize after stop_tts_sync_if_initialized must fail");
            assert!(
                err.to_string().contains("shutting down"),
                "expected shutting-down error after exit seal, got: {err}"
            );
        });
    }

    #[test]
    fn lib_exit_event_wires_sync_tts_stop() {
        let lib: String = include_str!("../lib.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            lib.contains("tauri::RunEvent::Exit")
                && lib.contains("crate::commands::quit::stop_tts_sync_on_exit("),
            "lib.rs RunEvent::Exit must invoke stop_tts_sync_on_exit as a best-effort exit backstop"
        );
    }

    #[test]
    fn settle_does_not_refuse_stopped_pending_retry_and_shreds_wav_on_shutdown() {
        run_serialized_quit_test(|| async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let wav_path = tmp.path().join("utterance-quit-retry.wav");
            std::fs::write(&wav_path, b"RIFF0000WAVEfake-phi-audio").expect("write wav");

            let state = quit_test_state().await;
            *state.active_translation_wav.lock().unwrap() = Some(wav_path.clone());
            state.translation.lock().await.capture =
                crate::state::TranslationCaptureSlot::StoppedPendingRetry(
                    crate::state::StoppedTranslationCapture {
                        wav_path: wav_path.clone(),
                        speaker: medical_translation::session::Speaker::Patient,
                        capture_secs: 3.0,
                        started_at_ms: 1_700_000_000_000,
                        no_speech_signal: false,
                        stream_error: None,
                    },
                );

            // `recording_active` is false for StoppedPendingRetry, so quit MUST
            // NOT refuse with RecordingActive and MUST shred the plaintext WAV.
            settle_for_quit(&state)
                .await
                .expect("StoppedPendingRetry must not block quit");
            assert!(
                !wav_path.exists(),
                "settle_recoverable must shred StoppedPendingRetry WAV on shutdown"
            );
            assert!(state.translation.lock().await.capture.is_idle());
            assert!(state.active_translation_wav.lock().unwrap().is_none());

            // Also verify in-flight Processing gets `cancel_requested = true`
            // during settle_for_quit (and does not block quit).
            let proc_wav = tmp.path().join("utterance-quit-processing.wav");
            state.translation.lock().await.capture =
                crate::state::TranslationCaptureSlot::Processing {
                    speaker: medical_translation::session::Speaker::Provider,
                    wav_path: proc_wav,
                    cancel_requested: false,
                    mic_stopping: false,
                };
            settle_for_quit(&state)
                .await
                .expect("post-mic Processing must not block quit");
            assert!(matches!(
                state.translation.lock().await.capture,
                crate::state::TranslationCaptureSlot::Processing {
                    cancel_requested: true,
                    ..
                }
            ));
        });
    }

    #[test]
    fn settle_unblocks_cleanly_after_discarding_unpersistable_retry_draft() {
        run_serialized_quit_test(|| async {
            let state = quit_test_state().await;
            let rec = medical_core::types::recording::Recording::new(
                "draft-discard-quit.wav",
                std::path::PathBuf::from("/tmp/draft-discard-quit.wav"),
            );
            let inc = {
                let conn = state.db.conn().expect("conn");
                medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("insert");
                conn.execute_batch(
                    "CREATE TRIGGER quit_block_draft_insert \
                     BEFORE INSERT ON recording_generated_drafts \
                     BEGIN SELECT RAISE(FAIL, 'synthetic db fault'); END;",
                )
                .expect("trigger");
                medical_db::content_identity::ContentIdentityRepo::snapshot(&conn, &rec.id)
                    .expect("snapshot")
                    .incarnation
            };

            let job_id = uuid::Uuid::new_v4();
            state
                .edit_coordinator
                .store_retry_draft(
                    job_id,
                    rec.id,
                    inc,
                    medical_db::content_identity::ContentField::SoapNote,
                    "soap",
                    "Held generated note body",
                    "{}",
                    0,
                    "{}",
                    "ollama",
                    "llama3",
                    "frontier_dirty_or_uncertain",
                    "synthetic db fault",
                )
                .expect("store retry draft");

            // While the unpersisted draft is kept, quit MUST refuse (data-loss
            // protection remains intact).
            assert_eq!(
                settle_for_quit(&state).await,
                Err(QuitRefusal::RetryDraftsUnpersisted { count: 1 }),
                "unpersisted retry draft must refuse quit until saved or discarded"
            );

            // Discarding the draft removes it from retry memory; quit settle
            // and the bounded post-settle drain must then complete immediately.
            let removed = super::super::generated_drafts::discard_retry_generated_draft_inner(
                &state,
                super::super::generated_drafts::RetryDraftRequest {
                    job_id: job_id.to_string(),
                },
            )
            .expect("discard succeeds");
            assert!(removed);

            tokio::time::timeout(Duration::from_secs(2), settle_for_quit(&state))
                .await
                .expect("settle_for_quit must not hang after discarding retry draft")
                .expect("settle_for_quit must succeed after discarding retry draft");
            assert_eq!(
                super::super::edit_barrier::persist_retry_drafts_bounded(
                    &state,
                    QUIT_SETTLE_TIMEOUT
                )
                .await,
                0
            );
        });
    }

    /// #138.1 regression: when `exit_committed()` is true ONLY because an
    /// un-exited `PREPARED_EXTERNAL_INSTALL` lease is held, Quit/Close must
    /// atomically take over that lease instead of silently ignoring the user.
    /// When `QUITTING` is held by a normal quit (no external-install lease),
    /// takeover returns `None` so duplicate Quit/Close remains idempotent.
    #[test]
    fn quit_and_close_take_over_unexited_prepared_external_install_lease() {
        run_serialized_quit_test(|| async {
            struct SlotCleanup;
            impl Drop for SlotCleanup {
                fn drop(&mut self) {
                    if let Some(lease) = restart::take_prepared_external_install_for_test() {
                        lease.commit_and_forget();
                    }
                    restart::clear_quitting();
                }
            }
            let _cleanup = SlotCleanup;

            // Case 1: Normal quit owns QUITTING (no external-install lease) ->
            // takeover returns None (duplicate quit/close stays ignored).
            assert!(restart::try_mark_quitting());
            assert!(restart::exit_committed());
            assert!(
                try_take_over_prepared_external_install().is_none(),
                "normal quit must not be taken over as an external-install lease"
            );
            restart::clear_quitting();

            // Case 2: PREPARED_EXTERNAL_INSTALL holds ClosingLease ->
            // first Quit/Close takes over ownership; second sees None.
            let db = std::sync::Arc::new(medical_db::Database::open_in_memory().expect("db"));
            let coordinator =
                std::sync::Arc::new(crate::edit_coordinator::EditCoordinator::new(db));
            let live_diar =
                std::sync::Arc::new(crate::live_diarization::LiveDiarizationManager::new());
            let ctx = crate::edit_coordinator::TrustedContext {
                webview_label: "main".into(),
            };
            let session = coordinator.begin_session(&ctx).await.expect("session");
            coordinator
                .ready_frontier(&ctx, session.session_id)
                .await
                .expect("ready");
            assert!(restart::try_mark_quitting());
            let gate = super::super::edit_barrier::ExitGate;
            let (attempt, owner) = coordinator.begin_frontier().await.expect("frontier");
            assert!(owner);
            coordinator.seal_producer_admission();
            live_diar.shutdown();

            restart::store_prepared_external_install_for_test(
                super::super::edit_barrier::ClosingLease::new_for_test(
                    Some(gate),
                    attempt,
                    std::sync::Arc::clone(&coordinator),
                    Some(std::sync::Arc::clone(&live_diar)),
                    false,
                ),
            );
            assert!(restart::exit_committed());
            assert!(restart::has_prepared_external_install());

            let taken = try_take_over_prepared_external_install()
                .expect("Quit/Close must take over un-exited external-install lease");
            assert!(
                !restart::has_prepared_external_install(),
                "slot must be empty after takeover"
            );
            assert!(
                restart::exit_committed(),
                "QUITTING must stay held by the taken lease with no TOCTOU gap"
            );
            assert!(
                try_take_over_prepared_external_install().is_none(),
                "second Quit/Close after takeover must be ignored"
            );

            // If close fails (`window.destroy()` error), resuming the taken
            // lease cleanly unwinds QUITTING, frontier, and live diarization.
            taken.resume().await;
            assert!(!restart::exit_committed());
            assert!(live_diar.insert_cached(
                uuid::Uuid::new_v4(),
                medical_core::types::PrecomputedDiarization {
                    turns: vec![],
                    exclusive_turns: None,
                    engine: "community-1".into(),
                },
            ));
        });
    }

    /// Structural pin (#138.1): both `on_quit_requested` and
    /// `on_close_requested` must attempt `try_take_over_prepared_external_install`
    /// when `restart::exit_committed()` is true rather than silently ignoring.
    #[test]
    fn quit_and_close_wire_prepared_external_install_takeover() {
        let code: String = include_str!("quit.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let quit_body = code
            .split("pub fn on_quit_requested(")
            .nth(1)
            .and_then(|rest| rest.split("pub(crate) async fn on_close_requested(").next())
            .expect("on_quit_requested must exist");
        assert!(
            quit_body.contains("try_take_over_prepared_external_install()"),
            "on_quit_requested must take over an un-exited external-install lease"
        );
        let close_body = code
            .split("pub(crate) async fn on_close_requested(")
            .nth(1)
            .and_then(|rest| rest.split("async fn close_through_guard(").next())
            .expect("on_close_requested must exist");
        assert!(
            close_body.contains("try_take_over_prepared_external_install()"),
            "on_close_requested must take over an un-exited external-install lease"
        );
    }
}
