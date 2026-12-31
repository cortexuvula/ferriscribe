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

use std::sync::atomic::{AtomicBool, Ordering};

use medical_core::error::{AppError, AppResult};
use medical_core::types::settings::AppConfig;

use crate::state::AppState;

/// Default hotkey: Cmd+Option+O on macOS, Ctrl+Alt+O elsewhere.
pub const DEFAULT_HOTKEY: &str = "CmdOrCtrl+Alt+O";

/// Event channel the frontend toasts on (headless triggers can't return a
/// command result). Payload carries counts only — never extracted text.
pub const OCR_EVENT: &str = "screenshot-ocr";

/// Serializes captures app-wide: one region selection at a time. A second
/// trigger while the picker is open is rejected instead of stacking overlays.
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// RAII twin of the `IN_FLIGHT` compare-exchange: resets the flag on EVERY
/// exit path from `run_capture_ocr` — success, error, or panic unwind. The
/// old manual `store(false)` after the inner call left the flag set forever
/// if the inner future panicked, wedging the feature until app restart
/// (same discipline as `GenerationLockGuard`).
struct InFlightGuard;

impl InFlightGuard {
    /// Claim the single-flight slot; `None` when a capture is already
    /// running (the caller surfaces the typed `in_progress` outcome).
    fn acquire() -> Option<Self> {
        if IN_FLIGHT
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            None
        } else {
            Some(Self)
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        IN_FLIGHT.store(false, Ordering::SeqCst);
    }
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
/// single-instance callback). Spawns detached; results/errors surface as
/// [`OCR_EVENT`] events the frontend toasts on.
pub fn trigger_capture(app: &tauri::AppHandle) {
    use tauri::Manager;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<AppState>() else {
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
        match run_capture_ocr(&app, &state).await {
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
            Err(e) => {
                tracing::warn!(error = %e, "screenshot OCR failed");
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
        Err(e) => {
            tracing::warn!(error = %e, "screenshot OCR command failed");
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
/// error prose.
pub async fn run_capture_ocr(
    app: &tauri::AppHandle,
    state: &AppState,
) -> AppResult<CaptureOcrOutcome> {
    // The guard releases the flag on drop — including a panic unwind inside
    // the inner call, which the previous manual reset did not survive.
    let Some(_in_flight) = InFlightGuard::acquire() else {
        tracing::debug!("screenshot OCR trigger ignored: capture already running");
        return Ok(CaptureOcrOutcome {
            status: "in_progress",
            chars: 0,
        });
    };
    capture_ocr_inner(app, state).await
}

async fn capture_ocr_inner(
    app: &tauri::AppHandle,
    state: &AppState,
) -> AppResult<CaptureOcrOutcome> {
    // Resolve config/model BEFORE showing any picker: a missing model must
    // fail fast with an actionable message, not after the user selects.
    let config = crate::commands::load_app_config(&state.db, "screenshot OCR").await?;
    let ocr_model =
        crate::commands::feature_model_or_global(config.ocr_model.as_deref(), &config.ai_model);
    if ocr_model.is_empty() {
        return Err(AppError::InvalidInput(
            "No OCR model configured. Set an OCR model (or a default AI model) in Settings → Models.".into(),
        ));
    }
    let dispatch =
        crate::commands::providers::capture_ai_dispatch(state, &config.ai_provider).await?;
    crate::commands::providers::preflight_ai_dispatch(
        state,
        medical_core::preflight::CommandKind::Chat,
        &config,
        &dispatch,
    )
    .await?;
    let provider = dispatch.provider;

    // Interactive region selection. Cancel is an expected outcome, not an error.
    let png = match crate::screen_capture::capture_region_png(app, &state.data_dir).await {
        Ok(bytes) => bytes,
        Err(crate::screen_capture::RegionCaptureError::Cancelled) => {
            return Ok(CaptureOcrOutcome {
                status: "cancelled",
                chars: 0,
            });
        }
        Err(e) => return Err(AppError::Other(format!("Screen capture failed: {e}"))),
    };

    // Selection UIs have their own feedback, but the vision-model call is a
    // silent multi-second (up to minutes) stretch with the app in the
    // background — show the always-on-top pill until this function exits
    // (RAII drop closes it on every path).
    let _progress = ProgressIndicator::show(app);

    // Local vision model only — `ocr_image_bytes` routes through the same
    // provider stack as document OCR, and runs the shared echo cleaner
    // (`clean_ocr_text`) on the response before returning. No new network
    // surface.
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
        medical_processing::ocr::ocr_image_bytes(&png, "png", &ocr_model, &provider),
    )
    .await
    .map_err(|e| AppError::Other(format!("OCR failed: {e}")))?;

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

    /// The single-flight guard must release the flag on drop and reject
    /// concurrent acquires while held — a panic between the old manual
    /// store(true) and store(false) wedged the feature until restart.
    /// (The panic-unwind drop itself is Drop-by-construction; this is the
    /// only test allowed to touch the static, so tests stay race-free.)
    #[test]
    fn in_flight_guard_releases_on_drop_and_rejects_while_held() {
        assert!(!IN_FLIGHT.load(Ordering::SeqCst), "precondition: idle");
        let guard = InFlightGuard::acquire().expect("first acquire succeeds");
        assert!(
            IN_FLIGHT.load(Ordering::SeqCst),
            "the flag is held while the guard is alive"
        );
        assert!(
            InFlightGuard::acquire().is_none(),
            "a second acquire while in flight is rejected"
        );
        drop(guard);
        assert!(
            !IN_FLIGHT.load(Ordering::SeqCst),
            "drop releases the flag for the next capture"
        );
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
