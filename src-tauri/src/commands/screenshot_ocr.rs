//! Screenshot-region → OCR → clipboard (v0.75).
//!
//! The feature mirrors Omarchy's `SUPER+CTRL+PRINT` flow: trigger →
//! drag-select a screen region → OCR through the configured **local** vision
//! model → extracted text lands on the clipboard. Triggers:
//!
//! - the global hotkey (default `CmdOrCtrl+Alt+O`; Wayland users bind the
//!   compositor instead — see Settings),
//! - the `--capture-ocr` CLI flag, delegated to the running instance via
//!   `tauri-plugin-single-instance`,
//! - an in-app button / in-app shortcut.
//!
//! All triggers converge on [`run_capture_ocr`]. Expected non-outcomes
//! (cancelled selection, empty extraction) come back as typed outcomes, not
//! errors — matching the translate capture pattern.

use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use medical_core::error::{AppError, AppResult};
use medical_core::types::settings::AppConfig;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

/// Default hotkey: Cmd+Option+O on macOS, Ctrl+Alt+O elsewhere.
pub const DEFAULT_HOTKEY: &str = "CmdOrCtrl+Alt+O";

/// Event channel the frontend toasts on (headless triggers can't return a
/// command result). Payload carries counts only — never extracted text.
pub const OCR_EVENT: &str = "screenshot-ocr";

/// Bounded drain wait for cancelling and cleaning up an active screenshot OCR
/// run during coordinated shutdown (`commands/quit.rs`). Sized well inside
/// `QUIT_SETTLE_TIMEOUT` (8s) so a wedged capture/OCR never starves sharing
/// shutdown or blocks app exit.
pub(crate) const SCREENSHOT_OCR_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Outcome of attempting to acquire the single-flight screenshot OCR slot.
pub(crate) enum AcquireOutcome<'a> {
    /// Slot claimed; hold the guard until every capture/OCR/cleanup step ends.
    Acquired(CaptureSlotGuard<'a>),
    /// Another screenshot OCR run is already active.
    InProgress,
    /// Coordinated shutdown has started; new screenshot OCR runs are refused.
    ShuttingDown,
}

/// Summary returned by [`ScreenshotOcrTracker::cancel_and_drain`].
/// Booleans only — safe to log in coordinated shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScreenshotOcrShutdownReport {
    /// True if an active screenshot OCR run was signalled to cancel.
    pub cancelled: bool,
    /// True if the cancelled run finished tearing down within the drain
    /// timeout (always `true` when `cancelled` is `false`).
    pub drained: bool,
}

struct ActiveCapture {
    id: u64,
    cancel: CancellationToken,
    done_rx: watch::Receiver<bool>,
}

#[derive(Default)]
struct TrackerInner {
    active: Option<ActiveCapture>,
    next_id: u64,
    /// Active shutdown-drain holds: while > 0, new acquires are rejected even
    /// if the global exit gate wasn't toggled (e.g. direct settle calls).
    shutdown_holds: usize,
    /// Sticky explicit shutdown flag (primarily for isolated tests).
    #[cfg(test)]
    shutting_down: bool,
}

/// Single-flight + shutdown-tracked registry for screenshot OCR runs.
///
/// Replaces the bare `AtomicBool` in-flight guard so coordinated shutdown
/// (`commands/quit.rs`) can:
/// - reject new triggers (hotkey, CLI `--capture-ocr`, or IPC command) once
///   shutdown begins (`restart::exit_committed()` or an active drain hold),
/// - signal cancellation into every phase of an active capture (config/preflight,
///   platform capture subprocess/overlay, `ocr_image_bytes_cancellable`, progress
///   pill, clipboard write), and
/// - await cleanup completion (subprocess kill+reap, macOS temp PNG shred,
///   overlay/pill dismissal, slot release) within a bounded timeout.
pub(crate) struct ScreenshotOcrTracker {
    inner: Mutex<TrackerInner>,
    /// Consult `crate::commands::restart::exit_committed()` on the production
    /// singleton; `false` on isolated unit-test instances so parallel tests do
    /// not contend with `restart::QUITTING`.
    consult_global_exit_gate: bool,
}

impl ScreenshotOcrTracker {
    fn new_with_global_exit_gate() -> Self {
        Self {
            inner: Mutex::new(TrackerInner::default()),
            consult_global_exit_gate: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_isolated() -> Self {
        Self {
            inner: Mutex::new(TrackerInner::default()),
            consult_global_exit_gate: false,
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, TrackerInner> {
        self.inner.lock().unwrap_or_else(|poisoned| {
            tracing::warn!(
                poisoned = true,
                "screenshot OCR tracker mutex poisoned; recovering"
            );
            poisoned.into_inner()
        })
    }

    fn is_shutting_down_locked(&self, inner: &TrackerInner) -> bool {
        #[cfg(test)]
        if inner.shutting_down {
            return true;
        }
        inner.shutdown_holds > 0
            || (self.consult_global_exit_gate && crate::commands::restart::exit_committed())
    }

    /// Claim the single-flight screenshot OCR slot, rejecting triggers once
    /// shutdown has started or while another capture is already running.
    pub(crate) fn try_acquire(&self) -> AcquireOutcome<'_> {
        let mut inner = self.lock_inner();
        if self.is_shutting_down_locked(&inner) {
            return AcquireOutcome::ShuttingDown;
        }
        if inner.active.is_some() {
            return AcquireOutcome::InProgress;
        }
        inner.next_id = inner.next_id.wrapping_add(1);
        let id = inner.next_id;
        let cancel = CancellationToken::new();
        let (done_tx, done_rx) = watch::channel(false);
        inner.active = Some(ActiveCapture {
            id,
            cancel: cancel.clone(),
            done_rx,
        });
        AcquireOutcome::Acquired(CaptureSlotGuard {
            tracker: self,
            id,
            cancel,
            done_tx,
        })
    }

    /// True while a screenshot OCR run currently holds the single-flight slot.
    #[cfg(test)]
    pub(crate) fn is_in_flight(&self) -> bool {
        self.lock_inner().active.is_some()
    }

    /// Cancel any active screenshot OCR run and await its cleanup/slot release
    /// up to `drain_timeout`. Returns immediately when idle.
    pub(crate) async fn cancel_and_drain(
        &self,
        drain_timeout: Duration,
    ) -> ScreenshotOcrShutdownReport {
        let (cancel, mut done_rx) = {
            let mut inner = self.lock_inner();
            let Some((cancel, done_rx)) = inner
                .active
                .as_ref()
                .map(|active| (active.cancel.clone(), active.done_rx.clone()))
            else {
                return ScreenshotOcrShutdownReport {
                    cancelled: false,
                    drained: true,
                };
            };
            inner.shutdown_holds = inner.shutdown_holds.saturating_add(1);
            (cancel, done_rx)
        };
        let _hold = ShutdownHoldGuard { tracker: self };
        cancel.cancel();
        let drained = tokio::time::timeout(drain_timeout, async move {
            let _ = done_rx.wait_for(|&done| done).await;
        })
        .await
        .is_ok();
        ScreenshotOcrShutdownReport {
            cancelled: true,
            drained,
        }
    }

    #[cfg(test)]
    pub(crate) fn begin_shutdown(&self) {
        self.lock_inner().shutting_down = true;
    }

    #[cfg(test)]
    pub(crate) fn end_shutdown(&self) {
        self.lock_inner().shutting_down = false;
    }
}

/// RAII guard for an active screenshot OCR run. Dropping releases the
/// single-flight slot and notifies any awaiting shutdown drain — on every exit
/// path (success, cancel, error, or panic unwind).
pub(crate) struct CaptureSlotGuard<'a> {
    tracker: &'a ScreenshotOcrTracker,
    id: u64,
    cancel: CancellationToken,
    done_tx: watch::Sender<bool>,
}

impl CaptureSlotGuard<'_> {
    pub(crate) fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }
}

impl Drop for CaptureSlotGuard<'_> {
    fn drop(&mut self) {
        {
            let mut inner = self.tracker.lock_inner();
            if inner.active.as_ref().is_some_and(|run| run.id == self.id) {
                inner.active = None;
            }
        }
        // Notify AFTER releasing the tracker mutex so waiters waking up
        // immediately observe an idle slot.
        let _ = self.done_tx.send(true);
    }
}

struct ShutdownHoldGuard<'a> {
    tracker: &'a ScreenshotOcrTracker,
}

impl Drop for ShutdownHoldGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.tracker.lock_inner();
        inner.shutdown_holds = inner.shutdown_holds.saturating_sub(1);
    }
}

static SCREENSHOT_OCR_TRACKER: LazyLock<ScreenshotOcrTracker> =
    LazyLock::new(ScreenshotOcrTracker::new_with_global_exit_gate);

fn global_tracker() -> &'static ScreenshotOcrTracker {
    &SCREENSHOT_OCR_TRACKER
}

/// Cancel any active screenshot OCR capture/OCR run and wait up to `timeout`
/// for its cleanup (subprocess kill+reap, temp PNG shred, overlay/pill
/// dismissal, slot release) to finish. Safe no-op when idle.
pub(crate) async fn cancel_and_drain_for_shutdown(
    timeout: Duration,
) -> ScreenshotOcrShutdownReport {
    global_tracker().cancel_and_drain(timeout).await
}

#[cfg(test)]
pub(crate) fn try_acquire_global_test_slot() -> AcquireOutcome<'static> {
    global_tracker().try_acquire()
}

#[cfg(test)]
pub(crate) fn is_global_in_flight() -> bool {
    global_tracker().is_in_flight()
}

/// Label of the always-on-top "recognizing text…" pill shown while the
/// vision model runs. Frontend mounts `OcrProgressIndicator.svelte` for this
/// hash route (see main.ts) — no invoke calls, so no capability entry.
const PROGRESS_LABEL: &str = "ocr-progress";
const PROGRESS_URL_FRAGMENT: &str = "ocr-progress";
const PROGRESS_WIDTH: f64 = 220.0;
const PROGRESS_HEIGHT: f64 = 44.0;

/// Top-center position (logical px) of the progress pill on a monitor with
/// the given physical origin/width and scale factor. Pure + unit-tested.
fn indicator_position(mon_x: i32, mon_y: i32, mon_width: u32, scale: f64) -> (f64, f64) {
    let scale = if scale < 0.01 { 0.01 } else { scale };
    let phys_w = PROGRESS_WIDTH * scale;
    let logical_x = (mon_x as f64 + (mon_width as f64 - phys_w) / 2.0) / scale;
    let logical_y = mon_y as f64 / scale + 24.0;
    (logical_x, logical_y)
}

/// RAII handle for the progress pill: created once the region capture is in
/// hand, dropped on every exit path (copied / empty / error) so the pill can
/// never outlive the OCR run. Window creation is best-effort — a failure to
/// show it degrades to today's behavior (completion toasts only), never to a
/// capture failure. Tauri window builders are thread-safe: creation from the
/// async worker is dispatched to the main-thread event loop internally.
pub(crate) struct ProgressIndicator {
    app: tauri::AppHandle,
    shown: bool,
}
impl ProgressIndicator {
    /// Smoke-test hook behind `--pill-selftest`: create the pill through
    /// the EXACT production path and leak the RAII handle so the window
    /// stays on screen until the selftest process exits on its own timer.
    /// Row 11 of the smoke matrix (pill readable during OCR) — its tool.
    pub fn selftest_show(app: &tauri::AppHandle) {
        std::mem::forget(Self::show(app));
    }

    fn show(app: &tauri::AppHandle) -> Self {
        let mut indicator = Self {
            app: app.clone(),
            shown: false,
        };
        if let Err(e) = indicator.build_window() {
            tracing::debug!(error = %e, "OCR progress pill unavailable");
        }
        indicator
    }

    fn build_window(&mut self) -> Result<(), String> {
        use tauri::Manager;
        // A stale pill from a previous abnormal exit would make the build
        // fail on the duplicate label — clear it first.
        if let Some(old) = self.app.get_webview_window(PROGRESS_LABEL) {
            let _ = old.destroy();
        }

        // The WINDOW is the pill: opaque dark, rounded by the OS on macOS.
        // (Webview `transparent` needs the macos-private-api feature — not
        // worth it for a status display.)
        let mut builder = tauri::WebviewWindowBuilder::new(
            &self.app,
            PROGRESS_LABEL,
            tauri::WebviewUrl::App(format!("index.html#{PROGRESS_URL_FRAGMENT}").into()),
        )
        .title("FerriScribe OCR")
        .decorations(false)
        .background_color(tauri::window::Color(20, 20, 24, 255))
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .focused(false)
        .inner_size(PROGRESS_WIDTH, PROGRESS_HEIGHT);

        // Top-center of the primary monitor; fall back to the OS position
        // when no primary is reported.
        if let Ok(Some(monitor)) = self.app.primary_monitor() {
            let pos = monitor.position();
            let size = monitor.size();
            let (x, y) = indicator_position(pos.x, pos.y, size.width, monitor.scale_factor());
            builder = builder.position(x, y);
        }

        let window = builder
            .build()
            .map_err(|e| format!("build progress window: {e}"))?;
        // The pill is pure status display — pointer input passes through.
        let _ = window.set_ignore_cursor_events(true);
        self.shown = true;
        Ok(())
    }
}

impl Drop for ProgressIndicator {
    fn drop(&mut self) {
        if self.shown {
            use tauri::Manager;
            if let Some(window) = self.app.get_webview_window(PROGRESS_LABEL) {
                let _ = window.destroy();
            }
        }
    }
}

/// Outcome of a capture run, returned to the invoking UI.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CaptureOcrOutcome {
    /// `"copied"` — text is on the clipboard; `"cancelled"` — user dismissed
    /// the selection; `"empty"` — the model found no text; `"in_progress"` —
    /// the single-flight guard rejected a concurrent trigger (a typed
    /// no-op, not an error, so UIs branch on the discriminator instead of
    /// prose-matching an error message).
    pub status: &'static str,
    /// Extracted character count (0 unless `copied`).
    pub chars: usize,
}

/// Event payload for headless-triggered runs (global hotkey / CLI delegation).
/// Counts and error text only — no PHI.
#[derive(Debug, Clone, serde::Serialize)]
struct ScreenshotOcrEvent {
    status: String,
    chars: usize,
    error: Option<String>,
}

/// Parse a second-instance argv for the headless capture request.
pub fn wants_capture_ocr(argv: &[String]) -> bool {
    argv.iter().any(|a| a == "--capture-ocr")
}

/// Fire a capture from a non-command context (global hotkey handler,
/// single-instance callback). Claims the shutdown-tracked slot synchronously
/// BEFORE spawning so shutdown can never miss an in-flight background task,
/// and rejects immediately once coordinated shutdown has started. Results /
/// errors surface as [`OCR_EVENT`] events the frontend toasts on.
pub fn trigger_capture(app: &tauri::AppHandle) {
    use tauri::Manager;
    if crate::commands::restart::exit_committed() {
        tracing::debug!("screenshot OCR trigger ignored: shutdown in progress");
        return;
    }
    if app.try_state::<AppState>().is_none() {
        emit_event(
            app,
            &ScreenshotOcrEvent {
                status: "failed".into(),
                chars: 0,
                error: Some("Screenshot OCR is unavailable — the app is in recovery mode.".into()),
            },
        );
        return;
    }
    let slot = match global_tracker().try_acquire() {
        AcquireOutcome::Acquired(slot) => slot,
        AcquireOutcome::InProgress => {
            tracing::debug!("screenshot OCR trigger ignored: capture already running");
            return;
        }
        AcquireOutcome::ShuttingDown => {
            tracing::debug!("screenshot OCR trigger ignored: shutdown in progress");
            return;
        }
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<AppState>() else {
            drop(slot);
            emit_event(
                &app,
                &ScreenshotOcrEvent {
                    status: "failed".into(),
                    chars: 0,
                    error: Some(
                        "Screenshot OCR is unavailable — the app is in recovery mode.".into(),
                    ),
                },
            );
            return;
        };
        match run_capture_ocr_with_slot(&app, &state, slot).await {
            Ok(outcome) => {
                // A second trigger while a capture is running (double hotkey
                // press, hotkey + CLI) is a typed no-op — no event, no toast.
                if outcome.status == "in_progress" {
                    return;
                }
                emit_event(
                    &app,
                    &ScreenshotOcrEvent {
                        status: outcome.status.to_string(),
                        chars: outcome.chars,
                        error: None,
                    },
                );
            }
            Err(AppError::Cancelled) => {
                tracing::debug!("screenshot OCR cancelled by shutdown");
            }
            Err(e) => {
                tracing::warn!(error_kind = e.kind_str(), "screenshot OCR failed");
                emit_event(
                    &app,
                    &ScreenshotOcrEvent {
                        status: "failed".into(),
                        chars: 0,
                        error: Some(e.to_string()),
                    },
                );
            }
        }
    });
}

fn emit_event(app: &tauri::AppHandle, payload: &ScreenshotOcrEvent) {
    use tauri::Emitter;
    if let Err(e) = app.emit(OCR_EVENT, payload) {
        tracing::debug!(error = %e, "screenshot OCR event emit failed");
    }
}

/// Region-capture → OCR → clipboard, callable from the frontend (Settings
/// button, in-app shortcut).
#[tauri::command]
pub async fn capture_region_ocr(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> AppResult<CaptureOcrOutcome> {
    // The hotkey path (trigger_capture) logs its own failures; log here too
    // so command-path failures (provider down, model errors) are never
    // silent in the app log — the frontend toast alone isn't diagnosable
    // after the fact.
    match run_capture_ocr(&app, &state).await {
        Ok(outcome) => Ok(outcome),
        Err(AppError::Cancelled) => {
            tracing::debug!("screenshot OCR command cancelled");
            Err(AppError::Cancelled)
        }
        Err(e) => {
            tracing::warn!(error_kind = e.kind_str(), "screenshot OCR command failed");
            Err(e)
        }
    }
}

/// The shared flow behind every trigger (command invoke, global hotkey,
/// CLI delegation — the latter two wrap it in [`trigger_capture`], which
/// emits the outcome as an event because they have no caller to return to).
///
/// A trigger while a capture is already running is a TYPED no-op outcome
/// (`status: "in_progress"`), never an error — the Rust hotkey path and
/// every frontend consumer branch on the status instead of matching the
/// error prose. Once coordinated shutdown has begun, new triggers are
/// rejected cleanly with [`AppError::Cancelled`].
pub async fn run_capture_ocr(
    app: &tauri::AppHandle,
    state: &AppState,
) -> AppResult<CaptureOcrOutcome> {
    // The guard releases the slot and notifies shutdown drain waiters on drop —
    // including on cancellation or a panic unwind inside the inner call.
    let slot = match global_tracker().try_acquire() {
        AcquireOutcome::Acquired(slot) => slot,
        AcquireOutcome::InProgress => {
            tracing::debug!("screenshot OCR trigger ignored: capture already running");
            return Ok(CaptureOcrOutcome {
                status: "in_progress",
                chars: 0,
            });
        }
        AcquireOutcome::ShuttingDown => {
            tracing::debug!("screenshot OCR trigger refused: shutdown in progress");
            return Err(AppError::Cancelled);
        }
    };
    run_capture_ocr_with_slot(app, state, slot).await
}

async fn run_capture_ocr_with_slot(
    app: &tauri::AppHandle,
    state: &AppState,
    slot: CaptureSlotGuard<'static>,
) -> AppResult<CaptureOcrOutcome> {
    let cancel = slot.cancel_token();
    let result = capture_ocr_inner(app, state, &cancel).await;
    // Explicitly drop AFTER `capture_ocr_inner` has unwound every resource
    // (subprocess, temp PNG, overlay, progress pill) so shutdown drain only
    // unblocks once cleanup is complete.
    drop(slot);
    result
}

async fn capture_ocr_inner(
    app: &tauri::AppHandle,
    state: &AppState,
    cancel: &CancellationToken,
) -> AppResult<CaptureOcrOutcome> {
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // Resolve config/model BEFORE showing any picker: a missing model must
    // fail fast with an actionable message, not after the user selects.
    let config = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::load_app_config(&state.db, "screenshot OCR") => res?,
    };
    let ocr_model =
        crate::commands::feature_model_or_global(config.ocr_model.as_deref(), &config.ai_model);
    if ocr_model.is_empty() {
        return Err(AppError::InvalidInput(
            "No OCR model configured. Set an OCR model (or a default AI model) in Settings → Models.".into(),
        ));
    }
    let dispatch = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::capture_ai_dispatch(state, &config.ai_provider) => res?,
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::preflight_ai_dispatch(
            state,
            medical_core::preflight::CommandKind::Chat,
            &config,
            &dispatch,
        ) => res?,
    };
    let provider = dispatch.provider;

    // Interactive region selection. User cancel (Esc) is an expected outcome,
    // not an error; shutdown cancellation propagates `AppError::Cancelled`.
    let png = match crate::screen_capture::capture_region_png_cancellable(
        app,
        &state.data_dir,
        Some(cancel),
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(crate::screen_capture::RegionCaptureError::Cancelled) => {
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            return Ok(CaptureOcrOutcome {
                status: "cancelled",
                chars: 0,
            });
        }
        Err(e) => {
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            return Err(AppError::Other(format!("Screen capture failed: {e}")));
        }
    };

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // Selection UIs have their own feedback, but the vision-model call is a
    // silent multi-second (up to minutes) stretch with the app in the
    // background — show the always-on-top pill until this function exits
    // (RAII drop closes it on every path, including shutdown cancellation).
    let _progress = ProgressIndicator::show(app);

    // Local vision model only — `ocr_image_bytes_cancellable` routes through
    // the same provider stack as document OCR, runs the shared echo cleaner
    // (`clean_ocr_text`), and aborts promptly when shutdown cancels `cancel`.
    let provider_name = provider.name().to_string();
    let app_for_wait = app.clone();
    let observer = std::sync::Arc::new(move |_ev: medical_ai_providers::http_client::WaitEvent| {
        crate::commands::generation::stream::emit_ai_server_busy(
            Some(&app_for_wait),
            &provider_name,
            "busy_retry",
        );
    });
    let text = medical_ai_providers::http_client::with_wait_observer(
        observer,
        medical_processing::ocr::ocr_image_bytes_cancellable(
            &png,
            "png",
            &ocr_model,
            &provider,
            Some(cancel),
        ),
    )
    .await
    .map_err(|e| match e {
        medical_processing::ocr::OcrError::Cancelled => AppError::Cancelled,
        medical_processing::ocr::OcrError::EndpointOffline(app_err) => app_err,
        other => AppError::Other(format!("OCR failed: {other}")),
    })?;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    if text.is_empty() {
        return Ok(CaptureOcrOutcome {
            status: "empty",
            chars: 0,
        });
    }

    // Write from the Rust side so the flow completes even when the webview
    // isn't focused. Text only — screenshot pixel data NEVER reaches the
    // clipboard (macOS/Windows sync clipboard history to the cloud).
    use tauri_plugin_clipboard_manager::ClipboardExt;
    app.clipboard()
        .write_text(&text)
        .map_err(|e| AppError::Other(format!("Clipboard write failed: {e}")))?;

    // Counts only in logs — never extracted content.
    tracing::info!(
        chars = text.len(),
        "screenshot OCR text copied to clipboard"
    );
    Ok(CaptureOcrOutcome {
        status: "copied",
        chars: text.len(),
    })
}

// ---------------------------------------------------------------------------
// Global hotkey registration
// ---------------------------------------------------------------------------

/// The configured hotkey, falling back to [`DEFAULT_HOTKEY`] for unset or
/// blank values.
pub fn resolve_hotkey(config: &AppConfig) -> &str {
    config
        .screenshot_ocr_hotkey
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_HOTKEY)
}

/// Validate a custom hotkey string at save time so Settings gets immediate
/// feedback instead of a silently-dead binding at next launch.
pub fn validate_hotkey(config: &AppConfig) -> AppResult<()> {
    let custom = match config
        .screenshot_ocr_hotkey
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(c) => c,
        None => return Ok(()),
    };
    parse_shortcut(custom).map(|_| ()).map_err(|e| {
        AppError::InvalidInput(format!("Invalid screenshot OCR shortcut '{custom}': {e}"))
    })
}

fn parse_shortcut(s: &str) -> Result<(), String> {
    use std::str::FromStr;
    tauri_plugin_global_shortcut::Shortcut::from_str(s)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Whether the global screenshot-OCR shortcut should be registered.
///
/// Deferred until the clinician has accepted the Terms of Service and completed
/// first-run onboarding so fresh installs never activate global shortcuts
/// before consent.
pub fn should_register_hotkey(config: &AppConfig) -> bool {
    config.screenshot_ocr_hotkey_enabled && super::settings::is_consented(config)
}

/// (Re)register the screenshot-OCR hotkey to match `config`. Called at boot
/// and after every settings save. Idempotent: unregisters everything first.
///
/// Registration failure is degraded, never fatal: the binding may conflict
/// with another app, and under Wayland the plugin cannot register at all
/// (X11-only) — those users get the in-app trigger plus the documented
/// compositor binding instead.
pub fn sync_hotkey_registration(app: &tauri::AppHandle, config: &AppConfig) {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    let shortcuts = app.global_shortcut();
    let _ = shortcuts.unregister_all();
    if !should_register_hotkey(config) {
        return;
    }
    let hotkey = resolve_hotkey(config);
    match shortcuts.register(hotkey) {
        Ok(()) => tracing::info!(hotkey, "screenshot OCR hotkey registered"),
        Err(e) => tracing::warn!(
            error = %e,
            hotkey,
            "screenshot OCR hotkey registration failed (conflict, or Wayland where compositors own hotkeys — use the in-app trigger or a compositor binding)"
        ),
    }
}

// ---------------------------------------------------------------------------
// Desktop notification (cold-start rule)
// ---------------------------------------------------------------------------

/// Fire-and-forget desktop notification. Used by the `--capture-ocr`
/// cold-start path, where there is no app UI to toast in — stdout is
/// invisible under `windows_subsystem = "windows"`, so a notification is the
/// only user-visible surface. Best-effort: failures are ignored.
#[cfg(all(
    not(feature = "synthetic-native"),
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
pub fn notify_desktop(title: &str, body: &str) {
    if let Err(e) = spawn_notification(title, body) {
        tracing::debug!(error = %e, "desktop notification spawn failed");
    }
}

// Native qualification covers the real cold-delegation exit, not OS desktop
// notification delivery. Do not spawn an out-of-root notification executable.
#[cfg(feature = "synthetic-native")]
pub fn notify_desktop(_title: &str, _body: &str) {}

#[cfg(all(
    not(feature = "synthetic-native"),
    not(any(target_os = "macos", target_os = "linux", target_os = "windows"))
))]
pub fn notify_desktop(_title: &str, _body: &str) {}

#[cfg(all(not(feature = "synthetic-native"), target_os = "macos"))]
fn spawn_notification(title: &str, body: &str) -> std::io::Result<std::process::Child> {
    std::process::Command::new("osascript")
        .arg("-e")
        .arg(format!(
            "display notification \"{}\" with title \"{}\"",
            applescript_escape(body),
            applescript_escape(title)
        ))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}

#[cfg(all(not(feature = "synthetic-native"), target_os = "linux"))]
fn spawn_notification(title: &str, body: &str) -> std::io::Result<std::process::Child> {
    std::process::Command::new("notify-send")
        .arg(title)
        .arg(body)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}

#[cfg(all(not(feature = "synthetic-native"), target_os = "windows"))]
fn spawn_notification(title: &str, body: &str) -> std::io::Result<std::process::Child> {
    std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command"])
        .arg(format!(
            "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType=WindowsRuntime] > $null; \
             $t=[Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
             $t.GetElementsByTagName('text').Item(0).AppendChild($t.CreateTextNode('{}')) > $null; \
             $t.GetElementsByTagName('text').Item(1).AppendChild($t.CreateTextNode('{}')) > $null; \
             [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{}').Show([Windows.UI.Notifications.ToastNotification]::new($t))",
            ps_escape(title),
            ps_escape(body),
            env!("CARGO_PKG_NAME")
        ))
        .spawn()
}

#[cfg(all(target_os = "macos", any(not(feature = "synthetic-native"), test)))]
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(target_os = "windows")]
fn ps_escape(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_capture_flag_in_second_instance_argv() {
        assert!(wants_capture_ocr(&[
            "/usr/bin/rust-medical-assistant".into(),
            "--capture-ocr".into()
        ]));
        assert!(!wants_capture_ocr(&[
            "/usr/bin/rust-medical-assistant".into()
        ]));
        assert!(!wants_capture_ocr(&[]));
    }

    #[test]
    fn hotkey_resolves_default_when_unset_or_blank() {
        let mut config = AppConfig::default();
        assert_eq!(resolve_hotkey(&config), DEFAULT_HOTKEY);
        config.screenshot_ocr_hotkey = Some("   ".into());
        assert_eq!(resolve_hotkey(&config), DEFAULT_HOTKEY);
        config.screenshot_ocr_hotkey = Some("Ctrl+Shift+O".into());
        assert_eq!(resolve_hotkey(&config), "Ctrl+Shift+O");
    }

    #[test]
    fn hotkey_validation_accepts_known_good_and_rejects_garbage() {
        let mut config = AppConfig::default();
        // Unset → default binding is used, no error.
        assert!(validate_hotkey(&config).is_ok());
        config.screenshot_ocr_hotkey = Some(DEFAULT_HOTKEY.into());
        assert!(validate_hotkey(&config).is_ok());
        config.screenshot_ocr_hotkey = Some("CmdOrCtrl+Alt+O".into());
        assert!(validate_hotkey(&config).is_ok());
        config.screenshot_ocr_hotkey = Some("not a shortcut".into());
        assert!(validate_hotkey(&config).is_err());
        config.screenshot_ocr_hotkey = Some("".into());
        assert!(validate_hotkey(&config).is_ok(), "empty means default");
    }

    #[test]
    fn outcome_serializes_status_and_count() {
        let json = serde_json::to_string(&CaptureOcrOutcome {
            status: "copied",
            chars: 42,
        })
        .unwrap();
        assert!(json.contains("\"status\":\"copied\""));
        assert!(json.contains("\"chars\":42"));
    }

    /// The single-flight guard must release the slot on drop and reject
    /// concurrent acquires while held — a panic between the old manual
    /// store(true) and store(false) wedged the feature until restart.
    #[test]
    fn in_flight_guard_releases_on_drop_and_rejects_while_held() {
        let tracker = ScreenshotOcrTracker::new_isolated();
        assert!(!tracker.is_in_flight(), "precondition: idle");
        let guard = match tracker.try_acquire() {
            AcquireOutcome::Acquired(g) => g,
            _ => panic!("first acquire must succeed"),
        };
        assert!(
            tracker.is_in_flight(),
            "the slot is held while the guard is alive"
        );
        assert!(
            matches!(tracker.try_acquire(), AcquireOutcome::InProgress),
            "a second acquire while in flight is rejected as InProgress"
        );
        drop(guard);
        assert!(
            !tracker.is_in_flight(),
            "drop releases the slot for the next capture"
        );
        assert!(
            matches!(tracker.try_acquire(), AcquireOutcome::Acquired(_)),
            "a subsequent acquire succeeds once released"
        );
    }

    #[tokio::test]
    async fn shutdown_when_idle_is_immediate_noop() {
        let tracker = ScreenshotOcrTracker::new_isolated();
        let started = std::time::Instant::now();
        let report = tracker.cancel_and_drain(Duration::from_secs(2)).await;
        assert_eq!(
            report,
            ScreenshotOcrShutdownReport {
                cancelled: false,
                drained: true,
            }
        );
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "idle shutdown must return immediately without sleeping"
        );
    }

    #[tokio::test]
    async fn shutdown_cancels_and_drains_active_capture_and_releases_slot() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tracker = Arc::new(ScreenshotOcrTracker::new_isolated());
        let slot = match tracker.try_acquire() {
            AcquireOutcome::Acquired(s) => s,
            _ => panic!("acquire must succeed"),
        };
        let cancel = slot.cancel_token();
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_up_task = Arc::clone(&cleaned_up);
        let tmp = tempfile::tempdir().unwrap();
        let temp_png = tmp.path().join("capture-active.png");
        std::fs::write(&temp_png, b"synthetic-pixels").unwrap();
        let temp_png_task = temp_png.clone();

        // Hold `slot` across an async task that performs cleanup on cancel
        // before dropping `slot`. Assert immediately when `cancel_and_drain`
        // returns — BEFORE `worker` finishes — so a broken drain that fails to
        // wait on `done_rx` cannot pass vacuously.
        let tracker_for_drain = Arc::clone(&tracker);
        let worker = async move {
            cancel.cancelled().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
            let _ = medical_security::file_crypto::shred_and_unlink(&temp_png_task);
            cleaned_up_task.store(true, Ordering::SeqCst);
            drop(slot);
            tokio::task::yield_now().await;
        };

        let drain = async {
            let report = tracker_for_drain
                .cancel_and_drain(Duration::from_secs(2))
                .await;
            assert_eq!(
                report,
                ScreenshotOcrShutdownReport {
                    cancelled: true,
                    drained: true,
                }
            );
            assert!(
                cleaned_up.load(Ordering::SeqCst),
                "shutdown drain must wait until cleanup completes"
            );
            assert!(
                !temp_png.exists(),
                "temp PNG must be shredded and unlinked before drain completes"
            );
            assert!(
                !tracker_for_drain.is_in_flight(),
                "in-flight slot must be released after cancellation drain"
            );
        };

        tokio::join!(worker, drain);
    }

    #[tokio::test]
    async fn shutdown_drain_is_bounded_when_task_does_not_finish() {
        let tracker = ScreenshotOcrTracker::new_isolated();
        let slot = match tracker.try_acquire() {
            AcquireOutcome::Acquired(s) => s,
            _ => panic!("acquire must succeed"),
        };
        let cancel = slot.cancel_token();

        let started = std::time::Instant::now();
        let report = tracker.cancel_and_drain(Duration::from_millis(60)).await;
        assert_eq!(
            report,
            ScreenshotOcrShutdownReport {
                cancelled: true,
                drained: false,
            }
        );
        assert!(
            cancel.is_cancelled(),
            "active token must still be cancelled"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "drain must return promptly after its timeout budget"
        );

        drop(slot);
        assert!(!tracker.is_in_flight());
    }

    #[tokio::test]
    async fn new_requests_rejected_after_shutdown_begins_and_during_drain() {
        let tracker = ScreenshotOcrTracker::new_isolated();

        // 1. Explicit shutdown gate rejects immediately.
        tracker.begin_shutdown();
        assert!(
            matches!(tracker.try_acquire(), AcquireOutcome::ShuttingDown),
            "new requests must be refused once shutdown has begun"
        );
        tracker.end_shutdown();

        // 2. While a drain is actively waiting on an in-flight run, any
        //    concurrent acquire is also rejected as ShuttingDown.
        let slot = match tracker.try_acquire() {
            AcquireOutcome::Acquired(s) => s,
            _ => panic!("acquire must succeed after shutdown cleared"),
        };
        let cancel = slot.cancel_token();
        let saw_shutting_down = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_flag = std::sync::Arc::clone(&saw_shutting_down);
        let tracker_ref = &tracker;
        let worker = async move {
            cancel.cancelled().await;
            let outcome = tracker_ref.try_acquire();
            saw_flag.store(
                matches!(outcome, AcquireOutcome::ShuttingDown),
                std::sync::atomic::Ordering::SeqCst,
            );
            drop(slot);
        };
        let (_, report) = tokio::join!(worker, tracker.cancel_and_drain(Duration::from_secs(2)));
        assert_eq!(
            report,
            ScreenshotOcrShutdownReport {
                cancelled: true,
                drained: true,
            }
        );
        assert!(
            saw_shutting_down.load(std::sync::atomic::Ordering::SeqCst),
            "new acquires during an active shutdown drain must see ShuttingDown"
        );
    }

    #[test]
    fn global_tracker_respects_exit_committed_and_reopens_after_refusal() {
        let _serial = medical_security::keychain::serial_test_lock();
        struct ClearQuittingGuard;
        impl Drop for ClearQuittingGuard {
            fn drop(&mut self) {
                crate::commands::restart::clear_quitting();
            }
        }
        let _clear = ClearQuittingGuard;
        crate::commands::restart::clear_quitting();

        assert!(
            matches!(global_tracker().try_acquire(), AcquireOutcome::Acquired(_)),
            "idle global tracker acquires before shutdown"
        );

        crate::commands::restart::mark_quitting();
        assert!(
            matches!(global_tracker().try_acquire(), AcquireOutcome::ShuttingDown),
            "global tracker must refuse new screenshot OCR once exit_committed() is true"
        );

        // If a quit is refused and QUITTING is cleared, screenshot OCR works again.
        crate::commands::restart::clear_quitting();
        assert!(
            matches!(global_tracker().try_acquire(), AcquireOutcome::Acquired(_)),
            "global tracker must reopen after a refused quit clears QUITTING"
        );
    }

    #[tokio::test]
    async fn cancellation_aborts_in_flight_ocr_image_bytes_cancellable_and_drains() {
        use std::sync::Arc;

        struct StalledVisionProvider;

        #[async_trait::async_trait]
        impl medical_core::traits::ai_provider::AiProvider for StalledVisionProvider {
            fn name(&self) -> &str {
                "stalled-test-vision"
            }

            async fn available_models(&self) -> AppResult<Vec<medical_core::types::ModelInfo>> {
                Ok(vec![])
            }

            async fn complete(
                &self,
                _request: medical_core::types::ai::CompletionRequest,
            ) -> AppResult<medical_core::types::ai::CompletionResponse> {
                std::future::pending().await
            }

            async fn complete_stream(
                &self,
                _request: medical_core::types::ai::CompletionRequest,
            ) -> AppResult<
                Box<
                    dyn futures_util::Stream<Item = AppResult<medical_core::types::StreamChunk>>
                        + Send
                        + Unpin,
                >,
            > {
                std::future::pending().await
            }

            async fn complete_with_tools(
                &self,
                _request: medical_core::types::ai::CompletionRequest,
                _tools: Vec<medical_core::types::ToolDef>,
            ) -> AppResult<medical_core::types::ToolCompletionResponse> {
                std::future::pending().await
            }
        }

        let tracker = ScreenshotOcrTracker::new_isolated();
        let slot = match tracker.try_acquire() {
            AcquireOutcome::Acquired(s) => s,
            _ => panic!("acquire must succeed"),
        };
        let cancel = slot.cancel_token();
        let provider: Arc<dyn medical_core::traits::ai_provider::AiProvider> =
            Arc::new(StalledVisionProvider);
        let tiny_png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

        let ocr_task = async move {
            let res = medical_processing::ocr::ocr_image_bytes_cancellable(
                &tiny_png,
                "png",
                "vision-test",
                &provider,
                Some(&cancel),
            )
            .await;
            drop(slot);
            res
        };

        let (ocr_res, report) =
            tokio::join!(ocr_task, tracker.cancel_and_drain(Duration::from_secs(2)));
        assert!(
            matches!(ocr_res, Err(medical_processing::ocr::OcrError::Cancelled)),
            "in-flight vision OCR must abort with OcrError::Cancelled, got: {ocr_res:?}"
        );
        assert_eq!(
            report,
            ScreenshotOcrShutdownReport {
                cancelled: true,
                drained: true,
            }
        );
        assert!(!tracker.is_in_flight());
    }

    /// Real-sample harness: run the cleaner on a pasted raw/failed OCR
    /// output and report the collapse. Re-check any future echo shape with
    ///
    ///     FERRISCRIBE_OCR_SAMPLE=<file> cargo test -p rust-medical-assistant --lib real_sample -- --nocapture
    #[test]
    fn clean_ocr_text_real_sample_harness() {
        use medical_processing::ocr::clean_ocr_text;

        let Some(path) = std::env::var_os("FERRISCRIBE_OCR_SAMPLE") else {
            return;
        };
        let raw = std::fs::read_to_string(path).expect("sample readable");
        let cleaned = clean_ocr_text(&raw);
        eprintln!(
            "raw {} lines -> cleaned {} lines",
            raw.lines().count(),
            cleaned.lines().count()
        );
        eprintln!(
            "--- cleaned ---\n{}",
            cleaned.lines().take(25).collect::<Vec<_>>().join("\n")
        );
    }

    #[test]
    fn indicator_position_centers_on_monitor_top() {
        // 1920-wide monitor at origin, scale 1: pill centered, 24px down.
        let (x, y) = indicator_position(0, 0, 1920, 1.0);
        assert!((x - (1920.0 - PROGRESS_WIDTH) / 2.0).abs() < 0.01);
        assert!((y - 24.0).abs() < 0.01);
    }

    #[test]
    fn indicator_position_handles_scaled_secondary_monitor() {
        // Left-of-primary monitor at x=-2560, 2x scale (physical coords in,
        // logical position out).
        let (x, y) = indicator_position(-2560, 0, 2560, 2.0);
        // Physical pill width 440 → centered: (-2560 + (2560-440)/2)/2.
        assert!((x - (-2560.0 + (2560.0 - 440.0) / 2.0) / 2.0).abs() < 0.01);
        assert!((y - 24.0).abs() < 0.01);
    }

    #[test]
    fn indicator_position_never_divides_by_zero() {
        let (x, y) = indicator_position(0, 0, 1920, 0.0);
        assert!(x.is_finite() && y.is_finite());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn applescript_escape_quotes_and_backslashes() {
        assert_eq!(applescript_escape("say \"hi\""), "say \\\"hi\\\"");
        assert_eq!(applescript_escape("back\\slash"), "back\\\\slash");
    }

    #[test]
    fn should_register_hotkey_requires_enabled_tos_and_onboarding() {
        let mut cfg = AppConfig::default();
        assert!(cfg.screenshot_ocr_hotkey_enabled);
        assert!(
            !should_register_hotkey(&cfg),
            "fresh install before ToS/onboarding must defer hotkey registration"
        );

        cfg.tos_accepted_at = Some("2026-12-12T00:00:00Z".into());
        assert!(
            !should_register_hotkey(&cfg),
            "ToS accepted alone before onboarding completes must stay deferred"
        );

        cfg.onboarding_completed = true;
        assert!(
            should_register_hotkey(&cfg),
            "enabled + ToS + onboarding complete must register"
        );

        cfg.screenshot_ocr_hotkey_enabled = false;
        assert!(
            !should_register_hotkey(&cfg),
            "disabled toggle must not register"
        );
    }
}
