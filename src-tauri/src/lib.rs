//! FerriScribe Tauri app shell.
//!
//! This is the binary crate that produces the FerriScribe desktop application.
//! It wires together all 13 workspace crates behind Tauri commands that the
//! Svelte frontend calls via `invoke()`.
//!
//! # Responsibilities
//!
//! - **Logging** — two-layer `tracing` setup (console + rolling daily file).
//! - **Panic hook** — captures panics to the tracing log.
//! - **State initialization** — `AppState::initialize()` opens the encrypted DB,
//!   registers AI/STT providers, and sets up the RAG subsystem. On keychain
//!   failure it returns `InitError::DatabaseRecoveryNeeded` so the app can boot
//!   in recovery mode.
//! - **Plugin registration** — deep-link (`ferriscribe://pair?...`), opener,
//!   dialog, clipboard-manager.
//! - **Command registration** — ~80 `#[tauri::command]` functions organized by
//!   domain in the `commands` module.
//! - **Office-server auto-resume** — if the user previously enabled sharing,
//!   `start_sharing_inner` is spawned on startup.
//!
//! # Architecture
//!
//! ```text
//! Svelte frontend
//!   │ invoke('command_name', { ...args })
//!   ▼
//! commands::* (this crate)
//!   │ delegates to
//!   ▼
//! workspace crates (medical-processing, medical-agents, etc.)
//! ```
//!
//! See `state::AppState` for the managed state type and the `commands`
//! module for the full command inventory.

#[cfg(feature = "synthetic-native")]
pub mod synthetic_native;
// state.rs is also source-included by standalone synthetic regression
// crates. Resolve the admitted root through this library in both contexts.
#[cfg(feature = "synthetic-native")]
extern crate self as rust_medical_assistant_lib;
#[cfg(feature = "synthetic-native")]
use stage19_single_instance as tauri_plugin_single_instance;
mod cleanup_drain;
mod commands;
pub use commands::recovery::run_relaunch_trampoline_if_requested;
mod conditions_remote;
mod content_remote;
pub mod corpus_export;
mod edit_coordinator;
#[cfg(test)]
mod edit_coordinator_e1b_tests;
mod job_stages;
pub(crate) mod live_diarization;
pub(crate) mod office_api_client;
pub(crate) mod phi_safe_log;
mod screen_capture;
mod sharing_vocab_api;
mod state;
mod sweeps;
mod sync_sparse_fields;
mod templates_remote;
// Menu-bar / system-tray recording indicator. Desktop-only (the crate
// also has a mobile entry point). Built in the setup closure; the
// recording-state watcher task and menu-event routing also live here.
#[cfg(test)]
pub(crate) mod testutil;
#[cfg(desktop)]
mod tray;
mod user_dict_remote;
mod vocab_remote;

use std::path::PathBuf;
use std::sync::Arc;

use state::{AppState, InitError, RecoveryKind, RecoveryState};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The non-blocking log writer's flush guard, parked here so the
/// coordinated-quit path (`commands/quit.rs`) can flush the log tail
/// before terminating — `_exit` skips destructors, so the guard would
/// otherwise never drop and the buffered tail (including the final
/// "exiting" line) would be lost. Taking it flushes; nothing re-arms it,
/// which is fine: the only taker is the path that exits immediately.
pub(crate) static LOG_GUARD: std::sync::Mutex<Option<WorkerGuard>> = std::sync::Mutex::new(None);

/// Resolve the log directory inside the app data folder.
///
/// Returns the log directory, creating it if it doesn't exist.
///
/// The single source of truth for the log path — used by the tracing
/// subscriber (this file), the log-viewer command (`commands::logging`),
/// and the support-bundle export (`commands::support`).
///
/// Returns `~/{data}/rust-medical-assistant/logs/` on all platforms:
/// - Windows: `C:\Users\{user}\AppData\Roaming\rust-medical-assistant\logs\`
/// - macOS:   `~/Library/Application Support/rust-medical-assistant/logs/`
/// - Linux:   `~/.local/share/rust-medical-assistant/logs/`
pub(crate) fn log_dir() -> PathBuf {
    #[cfg(feature = "synthetic-native")]
    let dir = synthetic_native::launch::data_dir().join("logs");
    #[cfg(not(feature = "synthetic-native"))]
    let dir = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("rust-medical-assistant")
        .join("logs");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

const DEFAULT_LOG_FILTER: &str = "rust_medical_assistant=debug,\
     medical_stt_providers=debug,\
     medical_ai_providers=info,\
     medical_audio=info,\
     medical_processing=debug,\
     info";

/// Build the tracing `EnvFilter`, falling back to [`DEFAULT_LOG_FILTER`] when
/// `raw` is absent or invalid, and **unconditionally** stripping any `tts` /
/// `tts::*` overrides before appending `tts=off` so upstream `tts-0.26.3`'s
/// `log::trace!("speak({}, {})", ...)` can never emit raw spoken PHI into
/// console or rolling logs even when `RUST_LOG=trace`, `RUST_LOG=tts=trace`,
/// or `RUST_LOG=tts::backends::av_foundation=trace`.
pub(crate) fn build_env_filter_from(raw: Option<&str>) -> EnvFilter {
    let sanitized = raw.map(|spec| {
        spec.split(',')
            .filter(|part| {
                let target = part.trim().split(['=', '[']).next().unwrap_or("").trim();
                target != "tts" && !target.starts_with("tts::")
            })
            .collect::<Vec<_>>()
            .join(",")
    });
    let base = sanitized
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|spec| EnvFilter::try_new(spec).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT_LOG_FILTER));
    base.add_directive("tts=off".parse().expect("valid static tts=off directive"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // FIRST, before anything else: the exit guard (see
    // commands/restart.rs). Registered from run() so atexit LIFO ordering
    // puts it ahead of every pre-main C++ static registration — it is the
    // quit-time SIGABRT crash fix, covering EVERY deliberate exit
    // (normal quit, recovery-boot quit, last-window close, update
    // relaunch): the ORT/knf C++ static destructor that aborts never runs.
    commands::restart::install_exit_guard();
    // 2026-10-06 (v0.77.12 field crash): the ORT/knf island registers its
    // destructors LAZILY at first diarization inference — after this
    // boot-time guard — and atexit runs LIFO, so those destructors ran
    // FIRST at exit and aborted. Re-arming after every diarize (and once
    // more immediately before the exits the app initiates) keeps the
    // guard the newest table entry; see commands/restart.rs module docs.
    medical_stt_providers::diarization::set_exit_rearm_hook(commands::restart::rearm_exit_guard);

    // ── Logging ──────────────────────────────────────────────────────────
    //
    // Two layers:
    //   1. Console (stdout) — compact, human-readable
    //   2. Rolling file    — full detail, daily rotation, kept for 7 days
    //
    // Controlled via RUST_LOG env var; defaults shown below.

    let env_filter = build_env_filter_from(std::env::var("RUST_LOG").ok().as_deref());

    let log_directory = log_dir();

    // Rolling daily log file: ferri-scribe.log.YYYY-MM-DD
    // (tracing_appender appends the date AFTER the prefix; current
    // file is `ferri-scribe.log` without suffix until rotation.)
    let file_appender = tracing_appender::rolling::daily(&log_directory, "ferri-scribe.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    // Park the flush guard where the quit path can reach it (see
    // LOG_GUARD) instead of holding it as a `run()` local that never
    // drops on exit anyway.
    *LOG_GUARD
        .lock()
        .expect("log guard slot is only touched at boot and quit") = Some(guard);

    // Console layer — compact format for terminal
    let console_layer = tracing_subscriber::fmt::layer().compact();

    // File layer — full timestamps, structured fields, no ANSI colors
    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_target(true)
        .with_thread_ids(true)
        .with_file(true)
        .with_line_number(true);

    tracing_subscriber::registry()
        .with(env_filter)
        .with(console_layer)
        .with(file_layer)
        .init();

    // ── Panic hook ───────────────────────────────────────────────────────
    //
    // Capture panics to the tracing log so they appear in the log file,
    // not just stderr.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());

        tracing::error!(
            panic.payload = %payload,
            panic.location = %location,
            "PANIC"
        );
        default_hook(info);
    }));

    // ── Startup banner ───────────────────────────────────────────────────
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        log_dir = %log_directory.display(),
        "FerriScribe starting"
    );

    // ── Clean up old log files (keep last 7 days) ────────────────────────
    cleanup_old_logs(&log_directory, 7);

    // ── App init ─────────────────────────────────────────────────────────
    //
    // `AppState::initialize` may return `InitError::DatabaseRecoveryNeeded`
    // when an encrypted DB exists on disk but the keychain entry is missing
    // or inaccessible. In that case we boot without managed `AppState` and
    // populate `RecoveryState` with the reason so the frontend can query
    // it on mount and render the recovery dialog. `RecoveryState` is always
    // managed — `Some(reason)` for recovery, `None` for normal boot — so the
    // recovery commands (which don't depend on `AppState`) always have access.
    let recovery_state = Arc::new(RecoveryState::default());
    // Same pattern for fatal (non-recovery) init errors: we set the message
    // and let the frontend render a dialog instead of panicking. Under
    // `panic = "abort"` (release) the old panic was a silent hard exit with
    // no UI and no recovery path for the user.
    let fatal_error_state = Arc::new(crate::state::FatalErrorState::default());
    let restore_mode_state = Arc::new(crate::state::RestoreModeState::default());
    let restore_sessions = Arc::new(crate::commands::recovery::RestoreSessionStore::default());

    let data_dir = crate::state::canonical_data_dir();
    // Sweep unlocked stale staging/drill dirs (>10 min old); skips locked live ops and symlinks.
    crate::commands::recovery::cleanup_stale_staging_dirs(
        &data_dir,
        std::time::Duration::from_secs(600),
    );

    // One-shot Maintenance Restore Mode check BEFORE acquiring `AppOwner` or
    // initializing `AppState` / SQLCipher / keychain.
    let launch_args: Vec<String> = std::env::args().skip(1).collect();
    let restore_mode_active = crate::commands::recovery::wants_restore_mode(&launch_args)
        || crate::commands::recovery::consume_restore_mode_sentinel(&data_dir);

    let mut builder = tauri::Builder::default();
    let mut app_state_managed = false;
    if restore_mode_active {
        restore_mode_state.set(true);
        tracing::info!("FerriScribe maintenance restore shell ready");
    } else {
        // ── Data-directory ownership (A/DB07, DB-safety plan 2026-11-05) ─────
        //
        // Acquire the EXCLUSIVE data-directory lease BEFORE any keychain
        // access, `AppState::initialize`, migration, or sweep. Previously
        // `initialize()` ran before the Tauri single-instance plugin, so a
        // second launch performed key creation/migration/sweeps against the
        // live clinical store in the window before the plugin exited it.
        //
        // On AlreadyHeld we deliberately do NOT initialize AppState and fall
        // through to the Builder below: if the holder is the running primary,
        // the single-instance plugin (registered later on the builder) sees
        // it, forwards our argv/window (preserving second-instance
        // delegation), and exits this process cleanly. If the holder is a
        // maintenance process with no primary running, the socket is free and
        // the app boots into the recovery dialog explaining the situation.
        //
        // The OCR delegate shell (`delegate_capture_ocr`) never reaches this
        // code: it takes no lease and never initializes AppState, so it
        // cannot steal or destroy the real owner's lease.
        let ownership = medical_db::ownership::try_acquire_exclusive(
            &data_dir,
            medical_db::ownership::LeaseMode::AppOwner,
        );
        let init_result = match ownership {
            Ok(lease) => {
                #[cfg(feature = "synthetic-native")]
                synthetic_native::launch::acquired_owner();
                AppState::initialize(lease)
            }
            Err(medical_db::ownership::OwnershipError::AlreadyHeld) => {
                tracing::warn!(
                    data_dir = %data_dir.display(),
                    "another FerriScribe process owns the data directory; skipping initialization"
                );
                Err(InitError::AlreadyHeld {
                    reason: "another FerriScribe process (or an exclusive maintenance operation) \
                             already owns this FerriScribe data directory. If FerriScribe is \
                             already running, this window will hand over to it; otherwise wait \
                             for the running operation to finish and launch again."
                        .into(),
                })
            }
            Err(e) => Err(InitError::Other(
                format!("cannot acquire data-directory ownership: {e}").into(),
            )),
        };
        match init_result {
            Ok(state) => {
                #[cfg(feature = "synthetic-native")]
                let state = synthetic_native::edits::configure_state(state);
                builder = builder.manage(state);
                app_state_managed = true;
                // Positive readiness signal for the Release workflow's boot
                // smoke test (and log forensics): the banner above logs BEFORE
                // initialization, and the failure branches log warn/error —
                // this line is the only one that proves init SUCCEEDED. The
                // smoke gate requires it and fails on the recovery/fatal
                // markers, so a boot that lands in a dialog can't pass.
                tracing::info!("FerriScribe initialization complete");
            }
            Err(InitError::DatabaseRecoveryNeeded { reason }) => {
                tracing::warn!(%reason, "Database recovery needed");
                recovery_state.set_with_kind(RecoveryKind::MissingKey, reason);
                // Do not register AppState; do not start the background subsystems.
            }
            Err(InitError::EncryptionUnavailable { reason }) => {
                // Patient data exists but can't be encrypted — do NOT silently
                // fall back to plaintext. Surface as a recovery condition so the
                // clinician sees a clear message and can act (grant keychain
                // access, free disk space, contact support).
                tracing::error!(%reason, "Database encryption unavailable");
                recovery_state.set_with_kind(RecoveryKind::EncryptionUnavailable, reason);
            }
            Err(InitError::AlreadyHeld { reason }) => {
                tracing::warn!(%reason, "Data directory already held by another process");
                recovery_state.set_with_kind(RecoveryKind::AlreadyHeld, reason);
            }
            Err(InitError::Other(e)) => {
                // Fatal but not panic-worthy: surface a sanitized diagnostic
                // dialog without echoing raw untrusted database strings (#46).
                let (category, safe_msg) = sanitize_startup_error(e.as_ref());
                tracing::error!(
                    error_kind = category,
                    "Fatal application initialization error"
                );
                fatal_error_state.set(safe_msg);
            }
        }
    }

    // Always managed so recovery, fatal-error, and Maintenance Restore Mode
    // commands are always callable without `AppState`.
    builder = builder.manage(recovery_state);
    builder = builder.manage(fatal_error_state);
    builder = builder.manage(restore_mode_state);
    builder = builder.manage(restore_sessions);
    #[cfg(feature = "synthetic-native")]
    if synthetic_native::ownership::record_startup(app_state_managed, false).is_err() {
        eprintln!("STAGE19_STARTUP_REPORT_REFUSED");
        std::process::exit(4);
    }
    // One-shot channel connecting the screen-region overlay window's submit
    // invoke back to the awaiting capture future (X11/Windows path).
    builder = builder.manage(screen_capture::OverlaySelection::default());

    // Always register `setup` so native window theme/chrome is applied and the
    // initially-hidden main window (`visible: false` in tauri.conf.json) is
    // shown cleanly in both normal boot and recovery/fatal-error boot.
    builder = builder.setup(move |app| {
        use tauri::Manager;

        if !app_state_managed {
            crate::commands::settings::apply_window_theme(
                app.handle(),
                medical_core::types::settings::Theme::default(),
            );
            // Protect recovery / fatal / Maintenance Restore Mode windows from
            // native close (red X / Cmd+W) while a restore or recovery holds
            // `RecoveryInFlightGuard`.
            let close_handle = app.handle().clone();
            if let Some(window) = app.get_webview_window("main") {
                let close_window = window.clone();
                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let handle = close_handle.clone();
                        let window = close_window.clone();
                        tauri::async_runtime::spawn(async move {
                            crate::commands::quit::on_close_requested(&handle, &window).await;
                        });
                    }
                });
                let _ = window.show();
            }
            return Ok(());
        }

        // Load persisted config ONCE for startup theme, content sync, and
        // global hotkey registration.
        let initial_config = {
            let state = app.state::<crate::state::AppState>();
            crate::commands::settings::load_config_sync(&state.db)
        };
        let startup_theme = initial_config.as_ref().map(|c| c.theme).unwrap_or_default();
        crate::commands::settings::apply_window_theme(app.handle(), startup_theme);

        // Start background subsystems (office-server auto-resume, initial
        // content sync, periodic retention/tombstone sweeper) ONLY once the
        // clinician has accepted the Terms of Service and completed first-run
        // onboarding. If not yet consented, `save_settings` triggers this
        // one-shot launcher as soon as both gates become true in-session.
        if let Ok(config) = &initial_config {
            crate::commands::settings::start_post_consent_subsystems_once(app.handle(), config);
        }

        // Best-effort, non-blocking startup refresh of the staged
        // `<data_dir>/bin/ferriscribe-backup` sidecar copy when a macOS
        // launchd backup schedule is installed, so app updates never leave
        // launchd executing an older backup binary.
        {
            let state = app.state::<crate::state::AppState>();
            crate::sweeps::spawn_backup_sidecar_refresh(state.data_dir.clone());
            // Crash recovery and already-committed cleanup do not require consent.
            crate::sweeps::spawn_boot_file_sweeps(
                Arc::clone(&state.db),
                state.data_dir.clone(),
                Arc::clone(&state.file_sweep_lock),
                Some(Arc::clone(&state.active_translation_wav)),
            );
        }

        // Coordinated window-CLOSE (2026-10-14 close-while-recording
        // fix): destroying the LAST window makes the runtime request
        // exit, so the close path IS a quit for data-safety purposes
        // and must run the same settle sequence as the Quit menu
        // item — the old handler here did a best-effort
        // stop-sharing-then-destroy that quit the app over a live
        // recording (take never finalized) and dropped any
        // debounced edit. `quit::on_close_requested` refuses while a
        // recording or file export is in flight (window STAYS open,
        // native dialog), flushes the pending edit, stops sharing
        // awaited, then destroys through the flush → re-arm exit
        // guard ordering. The persisted server config
        // (`sharing-server.json`) survives — quit/close stops must
        // not clear the auto-resume marker (only the explicit Stop
        // sharing command does), or the "this machine is the office
        // server" setting would be lost on every app quit.
        //
        // The close is PREVENTED and re-issued after the settle
        // finishes: the spawned task races the run loop otherwise.
        // destroy() (not close()) closes without re-firing
        // CloseRequested, so this cannot re-enter, and a close that
        // arrives while any exit is already committed is ignored by
        // the shared idempotency gate.
        let close_handle = app.handle().clone();
        if let Some(window) = app.get_webview_window("main") {
            let close_window = window.clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let handle = close_handle.clone();
                    let window = close_window.clone();
                    #[cfg(feature = "synthetic-native")]
                    synthetic_native::shutdown::event(
                        Some(synthetic_native::shutdown::Surface::Close),
                        synthetic_native::shutdown::Phase::Entry,
                        None,
                    );
                    let _shutdown_task = tauri::async_runtime::spawn(async move {
                        crate::commands::quit::on_close_requested(&handle, &window).await;
                    });
                    #[cfg(feature = "synthetic-native")]
                    synthetic_native::shutdown::track(
                        synthetic_native::shutdown::Surface::Close,
                        _shutdown_task.inner().abort_handle(),
                    );
                }
            });
            // Reveal the window after theme, background color, and close
            // handler are in place so startup never flashes unthemed chrome.
            let _ = window.show();
        }

        // Register the screenshot-OCR global hotkey once ToS is accepted and
        // onboarding is complete (when enabled). Must run after ALL plugins
        // initialize (the global-shortcut plugin registers in the plugin chain
        // below while this setup hook runs after every plugin is ready).
        // Failures degrade to a log line — under Wayland registration is
        // impossible by design (X11-only plugin), and the in-app trigger still
        // works everywhere.
        match &initial_config {
            Ok(config) => {
                if crate::commands::screenshot_ocr::should_register_hotkey(config) {
                    crate::commands::screenshot_ocr::sync_hotkey_registration(app.handle(), config);
                } else {
                    tracing::debug!(
                        "deferring screenshot OCR hotkey registration until ToS and onboarding complete"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not load config for hotkey registration")
            }
        }

        // Menu-bar / system-tray recording indicator. `init_tray` is
        // best-effort — every failure inside logs and returns, so a
        // tray problem never blocks boot. The ONE watcher task polls
        // `recording_active` (~300 ms) instead of hooking the mutation
        // sites, so future recording paths can't drift from the
        // indicator. It runs even when the tray was skipped (Linux
        // runtime library absent): `set_recording_state` no-ops
        // without a tray handle.
        #[cfg(desktop)]
        {
            crate::tray::init_tray(app.handle());
            let app_handle = app.handle().clone();
            let recording_active = app
                .state::<crate::state::AppState>()
                .recording_active
                .clone();
            tauri::async_runtime::spawn(async move {
                // `None` initially, so the FIRST read always updates
                // the tray (idle init); after that, only real changes.
                let mut last: Option<bool> = None;
                loop {
                    // Copy the flag out; the temporary guard drops at
                    // this semicolon, BEFORE any tray call. The tray
                    // setters block on the main thread, which also
                    // takes this mutex elsewhere — updating while
                    // still holding the guard would deadlock.
                    let active = *recording_active.lock().await;
                    if crate::tray::should_update(last, active) {
                        crate::tray::set_recording_state(&app_handle, active);
                        last = Some(active);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
            });
        }

        // Note: the pdfium renderer for scanned-PDF OCR is initialized
        // lazily by the `ocr_documents` command (it downloads the library
        // into the app data dir on first use), so there's nothing to do
        // here at startup.

        Ok(())
    });

    // App menu with an INTERCEPTED Quit item (2026-09-23 quit-time
    // SIGABRT fix, phase 2). macOS Cmd+Q / Apple-menu Quit drive
    // NSApp `terminate:` → `exit()` directly — no Tauri event fires —
    // so the only interceptable surface is the menu item itself:
    // `quit::build_app_menu` mirrors tauri's default menu with the
    // predefined `terminate:` Quit replaced by a custom item whose
    // selection runs the coordinated shutdown
    // (`commands::quit::on_quit_requested`) before exiting through the
    // atexit guard. Registered for EVERY boot (recovery/fatal dialogs
    // included — their quits skip the settle and exit through the
    // guard). Dock-icon Quit / logout still bypass the handler and get
    // only the phase-1 crash fix; see the quit module docs.
    builder = builder.on_page_load(|webview, payload| {
        if webview.label() == "main" {
            // #138.1: If the main webview reloads or recovers from a WebView2
            // crash while a Windows external-install ClosingLease is still
            // held (and no terminal restart has committed), asynchronously
            // abort and resume the stale lease so QUITTING, producer admission,
            // live diarization, and the editor frontier never stay wedged.
            if payload.event() == tauri::webview::PageLoadEvent::Started
                && !crate::commands::restart::is_restarting()
                && crate::commands::restart::has_prepared_external_install()
            {
                tauri::async_runtime::spawn(async move {
                    let _ = crate::commands::restart::abort_stale_external_install().await;
                });
            }
            #[cfg(feature = "synthetic-native")]
            if payload.event() == tauri::webview::PageLoadEvent::Finished {
                match synthetic_native::launch::driver_script() {
                    Ok(script) => {
                        if webview.eval(script).is_err() {
                            tracing::error!("STAGE19_DRIVER_EVAL_REFUSED");
                        }
                    }
                    Err(_) => tracing::error!("STAGE19_DRIVER_BINDING_REFUSED"),
                }
            }
        }
    });
    builder = builder
        .menu(crate::commands::quit::build_app_menu)
        .on_menu_event(|app, event| {
            // Tray menu items route through this SAME global handler (a
            // builder-scoped `TrayIconBuilder::on_menu_event` would
            // register a second listener and double-fire clicks).
            match event.id().as_ref() {
                crate::commands::quit::QUIT_ITEM_ID => {
                    #[cfg(feature = "synthetic-native")]
                    synthetic_native::shutdown::event(
                        Some(synthetic_native::shutdown::Surface::Menu),
                        synthetic_native::shutdown::Phase::Entry,
                        None,
                    );
                    crate::commands::quit::on_quit_requested(app);
                }
                // Re-surface the main window (same pattern as the
                // single-instance re-surface). A missing window is logged
                // and ignored — a tray click must never surface an error.
                #[cfg(desktop)]
                crate::tray::TRAY_SHOW_ID => {
                    use tauri::Manager;
                    match app.get_webview_window("main") {
                        Some(window) => {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                        None => tracing::warn!("tray show: main window not found"),
                    }
                }
                // Identical to the app-menu Quit path: the coordinated
                // quit refuses while a recording is active, settles
                // pending work, and exits through the atexit guard —
                // never `app.exit(0)` directly.
                #[cfg(desktop)]
                crate::tray::TRAY_QUIT_ID => {
                    crate::commands::quit::on_quit_requested(app);
                }
                _ => {}
            }
        });

    // Single-instance MUST be the first registered plugin. The primary
    // instance receives second-launch argv here: a `--capture-ocr` launch
    // delegates the region capture into this running app (see main.rs);
    // any other second launch just re-surfaces the window.
    builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
        #[cfg(feature = "synthetic-native")]
        {
            // The REAL pinned transport has delivered argv. Observe delegation
            // without initiating OS screenshot capture or inference.
            if synthetic_native::ownership::record_delegation(
                app,
                crate::commands::screenshot_ocr::wants_capture_ocr(&argv),
            )
            .is_err()
            {
                tracing::error!("STAGE19_DELEGATION_OBSERVATION_REFUSED");
            }
        }
        if crate::commands::screenshot_ocr::wants_capture_ocr(&argv) {
            #[cfg(not(feature = "synthetic-native"))]
            {
                tracing::debug!("second instance requested an OCR capture");
                crate::commands::screenshot_ocr::trigger_capture(app);
            }
        } else if crate::commands::recovery::wants_restore_mode(&argv) {
            use tauri::{Emitter, Manager};
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
            // If running in normal mode (AppState managed), ask the UI to
            // confirm and transition through `enter_restore_mode` /
            // `prepare_restart` so an active recording is never interrupted.
            if app.try_state::<crate::state::AppState>().is_some() {
                let _ = app.emit("restore-mode-requested", ());
            }
        } else {
            use tauri::Manager;
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }
    }));

    let builder = builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init());
    register_updater(builder)
        .plugin(tauri_plugin_process::init())
        .plugin(
            // Screenshot-OCR global hotkey. The handler dispatches on Pressed
            // only; registration itself happens in setup / on settings save
            // (see commands::screenshot_ocr::sync_hotkey_registration).
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state() == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        crate::commands::screenshot_ocr::trigger_capture(app);
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            #[cfg(feature = "synthetic-native")]
            synthetic_native::probe::stage19_observe,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::probe::stage19_finish_bootstrap,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::ownership::stage19_owner_observe,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::descriptors::stage19_descriptor_controls,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::recovery::stage19_recovery_plan,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::recovery::stage19_recovery_refusal,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::recovery::stage19_release_busy,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::recovery::stage19_recovery_complete,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::mobile::stage19_mobile_start_request,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::mobile::stage19_mobile_release_request,
            #[cfg(feature = "synthetic-native")]
            commands::generation::stage19::stage19_capture_producer,
            #[cfg(feature = "synthetic-native")]
            commands::generation::stage19::stage19_finish_producer,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::stage19_prepare_required_audio,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::stage19_capture_backup,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::stage19_arm_purge,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::stage19_inspect_purge_commit,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::stage19_release_purge,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::stage19_restore_and_readback,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::stage19_failed_target,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::stage19_backup_phase,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::failure::stage19_native_failure,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::qualification::stage19_coverage_controls,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::qualification::stage19_prepare_sidecar,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::qualification::stage19_sidecar_readback,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::backup::qualification::stage19_sidecar_ready,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::edits::stage19_arm_edit,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::edits::stage19_edit_entered,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::edits::stage19_release_edit,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::fixtures::stage19_seed_editor,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::fixtures::stage19_read_editor,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::shutdown::stage19_shutdown_state,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::shutdown::stage19_cancel_shutdown,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::shutdown::stage19_request_shutdown,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::shutdown::stage19_previous_restart,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::shutdown::stage19_replacement_release_ready,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::shutdown::stage19_dismiss_refusal,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::journey::stage19_driver_checkpoint,
            #[cfg(feature = "synthetic-native")]
            synthetic_native::journey::stage19_set_edit_failure,
            commands::recordings::list_recordings,
            commands::recordings::get_recording,
            commands::recordings::search_recordings,
            commands::recordings::list_recording_creation_times,
            commands::recordings::query_recordings,
            commands::recordings::delete_recording,
            commands::recordings::restore_recording,
            commands::recordings::restore_recordings,
            commands::recordings::delete_all_recordings,
            commands::recordings::count_recordings_created_between,
            commands::recordings::delete_recordings_created_between,
            commands::recordings::count_recordings,
            commands::recordings::list_trashed_recordings,
            commands::recordings::restore_all_trashed,
            commands::recordings::count_recordings_deleted_between,
            commands::recordings::count_soft_deleted_older_than,
            commands::recordings::restore_recordings_deleted_between,
            commands::recordings::preview_trash_purge,
            commands::recordings::purge_trash_now,
            commands::recordings::import_audio_file,
            commands::edit_operations::begin_edit_session,
            commands::edit_operations::ready_edit_frontier,
            commands::edit_operations::acknowledge_edit_frontier,
            commands::edit_operations::get_edit_content_identities,
            commands::edit_operations::register_edit_operation,
            commands::edit_operations::save_edit_operation,
            commands::edit_operations::acknowledge_edit_operation,
            commands::edit_operations::get_edit_operation_status,
            commands::edit_operations::retire_edit_session,
            commands::generated_drafts::list_generated_drafts,
            commands::generated_drafts::get_generated_draft,
            commands::generated_drafts::apply_generated_draft,
            commands::generated_drafts::dismiss_generated_draft,
            commands::generated_drafts::retry_preserve_generated_draft,
            commands::generated_drafts::discard_retry_generated_draft,
            commands::generated_drafts::ack_producer_publish_rendezvous,
            commands::settings::get_settings,
            commands::settings::save_settings,
            commands::settings::set_onboarding_started,
            commands::settings::get_api_key,
            commands::settings::set_api_key,
            commands::settings::get_default_prompt,
            commands::specialty::list_specialty_packs,
            commands::specialty::get_specialty_pack_prompt,
            commands::restart::restart_app,
            commands::restart::register_pending_edit,
            commands::restart::clear_pending_edit,
            commands::export::export_pdf,
            commands::export::export_docx,
            commands::export::export_fhir,
            commands::export::export_audio,
            commands::backup::backup_status,
            commands::backup::backup_escrow_init,
            commands::backup::backup_escrow_verify,
            commands::backup::backup_install_schedule,
            commands::backup::backup_uninstall_schedule,
            commands::backup::backup_run_now,
            commands::backup::backup_test_destination,
            commands::backup::backup_test_agent,
            commands::backup::backup_configure_agent,
            commands::backup::backup_configure_folder,
            commands::backup::backup_refresh_tool_copy,
            commands::backup::backup_check_same_volume,
            commands::backup::backup_verify_recovery_key,
            commands::backup::backup_run_restore_drill,
            commands::backup::backup_escrow_print_content,
            commands::backup::backup_delete_escrow_artifact,
            commands::providers::reinit_providers,
            commands::providers::test_lmstudio_connection,
            commands::providers::test_stt_remote_connection,
            commands::providers::test_ollama_connection,
            commands::providers::test_omlx_connection,
            commands::providers::probe_endpoint_reachable,
            commands::audio::list_audio_devices,
            commands::audio::start_recording,
            commands::audio::stop_recording,
            commands::audio::cancel_recording,
            commands::audio::pause_recording,
            commands::audio::resume_recording,
            commands::audio::check_recording_audio_levels,
            commands::audio::run_microphone_probe,
            commands::audio::get_recording_state,
            commands::chat::chat_send,
            commands::chat::chat_stream,
            commands::chat::chat_cancel_stream,
            commands::chat_docs::chat_clear_documents,
            commands::chat::chat_with_agent,
            commands::chat::list_ai_providers,
            commands::chat::set_active_provider,
            commands::chat::list_models,
            commands::transcription::transcribe_recording,
            commands::transcription::list_stt_providers,
            commands::translation::translation_supported_languages,
            commands::translation::translation_start_session,
            commands::translation::translation_get_session,
            commands::translation::translation_clear_session,
            commands::translation::translation_export_session,
            commands::translation::translation_capture_start,
            commands::translation::translation_capture_stop,
            commands::translation::translation_capture_cancel,
            commands::translation::translation_text_utterance,
            commands::translation::translation_speak,
            commands::pipeline::process_recording,
            commands::pipeline::cancel_pipeline,
            commands::generation::cancel_generation,
            commands::generation::soap::generate_soap,
            commands::generation::referral::generate_referral,
            commands::generation::letter::generate_letter,
            commands::generation::letter_writer::generate_letter_from_document,
            commands::generation::letter_writer::cancel_letter_writer,
            commands::letter_audiences::list_letter_audiences,
            commands::letter_audiences::upsert_letter_audience,
            commands::letter_audiences::delete_letter_audience,
            commands::generation::synopsis::generate_synopsis,
            commands::generation::peer_discussion::generate_peer_discussion,
            commands::generation::freshness::get_generation_freshness,
            commands::icd::get_icd9_code_set,
            commands::icd::get_icd9_descriptions,
            commands::icd::validate_icd_codes,
            commands::models::list_whisper_models,
            commands::models::list_cohere_models,
            commands::models::list_pyannote_models,
            commands::models::download_model,
            commands::models::cancel_model_download,
            commands::models::delete_model,
            commands::ocr::ocr_documents,
            commands::ocr::ocr_cancel,
            commands::screenshot_ocr::capture_region_ocr,
            screen_capture::screen_region_submit,
            commands::logging::get_log_path,
            commands::logging::get_recent_logs,
            commands::logging::frontend_log,
            commands::vocabulary::list_vocabulary_entries,
            commands::vocabulary::add_vocabulary_entry,
            commands::vocabulary::update_vocabulary_entry,
            commands::vocabulary::delete_vocabulary_entry,
            commands::vocabulary::delete_all_vocabulary_entries,
            commands::vocabulary::get_vocabulary_count,
            commands::vocabulary::import_vocabulary_json,
            commands::vocabulary::export_vocabulary_json,
            commands::vocabulary::test_vocabulary_correction,
            commands::context_templates::list_context_templates,
            commands::context_templates::upsert_context_template,
            commands::context_templates::rename_context_template,
            commands::context_templates::delete_context_template,
            commands::context_templates::import_context_templates_json,
            commands::context_templates::export_context_templates_json,
            commands::recovery::get_database_recovery_state,
            commands::recovery::get_database_recovery_info,
            commands::recovery::get_restore_mode_state,
            commands::recovery::enter_restore_mode,
            commands::recovery::get_fatal_error,
            commands::recovery::restart_app_from_recovery,
            commands::recovery::quit_app_from_recovery,
            commands::recovery::backup_restore_inspect_folder,
            commands::recovery::backup_restore_inspect_server,
            commands::recovery::backup_restore_cancel,
            commands::recovery::backup_restore_execute,
            commands::recovery::recover_database_from_path,
            commands::recovery::recover_database_wipe,
            commands::recovery::database_encryption_status,
            commands::recovery::retire_plaintext_recovery_copies,
            commands::support::export_support_bundle,
            commands::sharing::lifecycle::start_sharing,
            commands::sharing::lifecycle::stop_sharing,
            commands::sharing::lifecycle::sharing_status,
            commands::sharing::pairing::pairing_qr,
            commands::sharing::pairing::list_paired_clients,
            commands::sharing::pairing::revoke_client,
            commands::sharing::pairing::rename_client,
            commands::sharing::pairing::suggested_client_label,
            commands::sharing::discovery::discover_servers,
            commands::sharing::discovery::discover_via_tailscale,
            commands::sharing::pairing::pair_with_server,
            commands::sharing::pairing::paired_endpoint,
            commands::sharing::pairing::refresh_paired_ports,
            commands::sharing::pairing::unpair,
            commands::sharing::get_remote_stt_capabilities,
            commands::sharing::get_remote_ai_capabilities,
            commands::sharing::use_paired_ai_provider,
            commands::training_corpus::training_corpus_counts,
            commands::training_corpus::training_corpus_list,
            commands::training_corpus::training_corpus_set_status,
            commands::training_corpus_export::training_corpus_export,
            commands::user_dictionary::user_dict_list,
            commands::user_dictionary::user_dict_add,
            commands::user_dictionary::user_dict_remove,
            commands::user_dictionary::sync_user_dictionary_cmd,
            commands::user_dictionary::subscribe_user_dictionary,
            commands::conditions::list_condition_chips,
            commands::conditions::add_condition_chip,
            commands::conditions::remove_condition_chip,
            commands::conditions::sync_condition_chips_cmd,
            commands::conditions::increment_condition_chip_use,
            commands::conditions::subscribe_condition_chips,
            commands::content_sync::sync_content_now,
            commands::content_sync::subscribe_content_sync,
            commands::content_sync::fetch_audio_from_server,
            commands::content_sync::upload_audio_to_server,
        ])
        .build(app_context())
        .expect("error while running tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                crate::commands::quit::stop_tts_sync_on_exit(app_handle);
            }
        });
}

// Keep the updater registration shared with the inert builder regression.
fn register_updater<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    // Synthetic Context intentionally has no production key or endpoints.
    // Do not initialize a config-requiring updater in that compile-time path.
    #[cfg(not(feature = "synthetic-native"))]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
    builder
}

#[cfg(test)]
mod stage19_builder_tests {
    #[test]
    fn stage19_builder_initializes_compiled_context_plugins_without_wry() {
        // No run(), application setup, single-instance, OS clipboard or hotkeys.
        // Exercise the real config-deserializing plugin seam with MockRuntime.
        let builder = tauri::test::mock_builder().plugin(tauri_plugin_deep_link::init());
        let result = super::register_updater(builder).build(super::app_context_for_runtime());
        assert!(
            result.is_ok(),
            "STAGE19_BUILDER_COMPILED_PLUGIN_INIT_REQUIRED: {}",
            result
                .err()
                .map(|error| error.to_string())
                .unwrap_or_default()
        );
    }

    #[test]
    fn stage19_builder_production_updater_config_remains_valid() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.config_mut().plugins = serde_json::from_value(config["plugins"].clone()).unwrap();
        let result = tauri::test::mock_builder()
            .plugin(tauri_plugin_deep_link::init())
            .plugin(tauri_plugin_updater::Builder::new().build())
            .build(context);
        assert!(result.is_ok(), "STAGE19_PRODUCTION_UPDATER_CONFIG_REQUIRED");
    }

    #[test]
    fn stage19_builder_updater_missing_config_is_a_real_initialization_failure() {
        let context = tauri::test::mock_context(tauri::test::noop_assets());
        let result = tauri::test::mock_builder()
            .plugin(tauri_plugin_updater::Builder::new().build())
            .build(context);
        let message = match result {
            Err(error) => error.to_string(),
            Ok(_) => panic!("missing config must fail"),
        };
        assert!(message.contains("updater") && message.contains("invalid type: null"));
    }

    #[test]
    fn default_capability_allows_webview_print_for_main_window() {
        let cap: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
        let windows = cap["windows"]
            .as_array()
            .expect("capabilities/default.json must list windows");
        assert!(
            windows.iter().any(|w| w.as_str() == Some("main")),
            "default capability must apply to the main window"
        );
        let permissions = cap["permissions"]
            .as_array()
            .expect("capabilities/default.json must list permissions");
        assert!(
            permissions
                .iter()
                .any(|p| p.as_str() == Some("core:webview:allow-print")),
            "default capability must grant core:webview:allow-print so macOS window.print() (plugin:webview|print) works"
        );
    }
}

/// Build the app [`tauri::Context`]. The `generate_context!` macro may be
/// expanded exactly ONCE per crate on macOS (it embeds an Info.plist symbol
/// with a fixed name), so both the main run and the capture delegate funnel
/// through this helper.
fn app_context() -> tauri::Context {
    app_context_for_runtime()
}

// Generate the identical Context for WRY or the inert MockRuntime regression.
fn app_context_for_runtime<R: tauri::Runtime>() -> tauri::Context<R> {
    #[cfg(feature = "synthetic-native")]
    {
        tauri::generate_context!("synthetic/tauri.conf.json")
    }
    #[cfg(not(feature = "synthetic-native"))]
    {
        tauri::generate_context!()
    }
}

/// Handle a `--capture-ocr` launch when the full app is (maybe) already
/// running. Never returns.
///
/// Boots the MINIMAL Tauri shell — single-instance plugin only, main window
/// stripped from the config — so the running instance receives our argv via
/// its `second-instance` callback and performs the capture. This MUST NOT
/// boot a second full app shell (double keychain/SQLCipher/webview init).
///
/// **Cold-start rule:** when no instance is running, this process itself
/// claims the single-instance lock, reaches `setup`, and exits nonzero with
/// a desktop notification telling the user to start FerriScribe first —
/// stdout is invisible under `windows_subsystem = "windows"`, so a
/// notification is the only viable surface.
/// Hidden `--pill-selftest`: open the OCR progress pill through the exact
/// production window path, log the webview's ACTUAL URL once loaded (the
/// datum the 2026-09-07 blank-pill investigation needed — `window.url()`
/// from the Rust side shows whether the `#ocr-progress` fragment survived
/// the packaged `tauri://` navigation), keep the pill on screen for
/// eyeballing/screenshots, then exit 0. Smoke-matrix row 11's tool.
pub fn pill_selftest() -> ! {
    // Minimal tracing to the SAME rolling log file the app uses, so the
    // selftest's URL lines land next to the investigation logs.
    let file_appender = tracing_appender::rolling::daily(log_dir(), "ferri-scribe.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            "info,rust_medical_assistant_lib=debug",
        ))
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(non_blocking)
                .with_ansi(false)
                .with_thread_ids(true)
                .with_file(true)
                .with_line_number(true),
        )
        .init();

    let mut context = app_context();
    context.config_mut().app.windows.clear();
    let _ = tauri::Builder::default()
        .setup(|app| {
            // No single-instance plugin here on purpose: the real app may be
            // running (the plugin would exit(0) this process before setup),
            // and a second process owning only a pill window is harmless.

            // CONTROL window: identical flags, NO url fragment. If the
            // control loads while the pill stays empty, the fragment is the
            // culprit; if both stay empty, runtime-created windows fail to
            // navigate in this context at all.
            let _control = tauri::WebviewWindowBuilder::new(
                app,
                "selftest-control",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title("FerriScribe OCR selftest control")
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .resizable(false)
            .shadow(false)
            .focused(false)
            .inner_size(220.0, 44.0)
            .position(200.0, 200.0)
            .build();
            match &_control {
                Ok(_) => tracing::info!("selftest: control window built"),
                Err(e) => tracing::warn!(error = %e, "selftest: control build failed"),
            }

            let handle = app.handle().clone();
            std::thread::spawn(move || {
                use tauri::Manager;
                let log_url = |label: &str, tag: &str| {
                    let pill = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        handle
                            .get_webview_window(label)
                            .map(|w| w.url().map(|u| u.to_string()))
                    }));
                    match pill {
                        Ok(Some(Ok(u))) => tracing::info!("{tag}: {label} url={u}"),
                        Ok(Some(Err(e))) => tracing::warn!("{tag}: {label} url err: {e}"),
                        Ok(None) => tracing::warn!("{tag}: {label} window not found"),
                        Err(_) => tracing::warn!(
                            "{tag}: {label} url() PANICKED (nil URL — no navigation committed)"
                        ),
                    }
                };
                // Interrogate the pill's page from inside the webview: the
                // ONLY observability into a release webview (no devtools).
                // Asserts the two things the blank-pill bug broke: the
                // component mounted, and the page actually PAINTS the dark
                // background (a transparent page = white pill on macOS).
                let probe_pill = |tag: &'static str| {
                    let Some(w) = handle.get_webview_window("ocr-progress") else {
                        return;
                    };
                    let js = r#"(function(){
                        var el = document.getElementById('app');
                        return JSON.stringify({
                            mounted: !!(el && el.querySelector('.ocr-progress')),
                            htmlBg: getComputedStyle(document.documentElement).backgroundColor
                        });
                    })()"#;
                    if let Err(e) = w.eval_with_callback(js, move |result| {
                        tracing::info!("{tag}: pill probe: {result}");
                    }) {
                        tracing::warn!("{tag}: probe eval failed: {e}");
                    }
                };
                for (delay, tag) in [
                    (1500u64, "selftest +1.5s"),
                    (2500, "selftest +4s"),
                    (4000, "selftest +8s"),
                ] {
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                    log_url("ocr-progress", tag);
                    log_url("selftest-control", tag);
                    probe_pill(tag);
                }
                std::thread::sleep(std::time::Duration::from_secs(4));
                tracing::info!("pill selftest done — exiting");
                std::process::exit(0);
            });
            // Reproduce the PRODUCTION creation context: the real pill is
            // built from the OCR async worker thread, not the main thread
            // (WKWebView is main-thread-only in wry's bindings — if
            // off-main creation is the blank-pill cause, this reproduces
            // it).
            let handle_for_pill = app.handle().clone();
            std::thread::spawn(move || {
                crate::commands::screenshot_ocr::ProgressIndicator::selftest_show(&handle_for_pill);
                tracing::info!("selftest: pill built from worker thread");
            });
            Ok(())
        })
        .run(context);
    std::process::exit(3);
}

pub fn delegate_capture_ocr() -> ! {
    let mut context = app_context();
    // Never create the main window in the delegate shell — without this, the
    // cold-start path would flash a broken app (no AppState behind it).
    context.config_mut().app.windows.clear();

    let _ = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|_app, _argv, _cwd| {
            // Unreachable in practice: the delegate never becomes the
            // primary long enough to receive further instances.
        }))
        .setup(|app| {
            // Reached only when no primary was running (a primary's
            // existence makes the plugin exit(0) during initialization,
            // before setup).
            tracing::info!("capture delegation cold start: no running FerriScribe");
            // Release the single-instance socket we just claimed so the next
            // real launch binds it directly (the plugin also self-heals off a
            // stale socket via ConnectionRefused, but don't leave one).
            tauri_plugin_single_instance::destroy(app.handle());
            #[cfg(feature = "synthetic-native")]
            if synthetic_native::ownership::record_startup(false, true).is_err() {
                eprintln!("STAGE19_COLD_REPORT_REFUSED");
                std::process::exit(4);
            }
            crate::commands::screenshot_ocr::notify_desktop(
                "FerriScribe OCR",
                "FerriScribe is not running. Start FerriScribe first, then retry the capture.",
            );
            std::process::exit(2);
        })
        .run(context);
    // Unreachable defensive exit (run() returning is not expected).
    std::process::exit(3);
}

/// Remove log files older than `keep_days`.
/// Map an arbitrary startup `InitError::Other` into a PHI-safe static category
/// and bounded diagnostic message without echoing untrusted database strings.
fn sanitize_startup_error(
    err: &(dyn std::error::Error + Send + Sync + 'static),
) -> (&'static str, String) {
    if let Some(db_err) = err.downcast_ref::<medical_db::DbError>() {
        let cat = db_err.phi_safe_category();
        let msg = match db_err {
            // Migration diagnostics are constructed with bounded numeric
            // versions and trusted registry names only (#46).
            medical_db::DbError::Migration(_) => db_err.to_string(),
            _ => format!("Database initialization failed ({cat})."),
        };
        return (cat, msg);
    }
    if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
        return (
            "io_error",
            format!("Startup I/O failure ({:?}).", io_err.kind()),
        );
    }
    (
        "startup_error",
        "Application initialization failed; inspect local database health or restore from backup."
            .to_string(),
    )
}

fn cleanup_old_logs(dir: &std::path::Path, keep_days: u64) {
    let cutoff =
        std::time::SystemTime::now() - std::time::Duration::from_secs(keep_days * 24 * 3600);

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        // Rolled log files are named `ferri-scribe.log.YYYY-MM-DD` (the
        // date is appended after the prefix by tracing_appender::rolling::daily).
        // The current file (no rotation suffix yet) is `ferri-scribe.log`.
        // Match by filename prefix rather than extension — extension is the
        // date string, not `.log`.
        let is_log = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n == "ferri-scribe.log" || n.starts_with("ferri-scribe.log."))
            .unwrap_or(false);
        if !is_log {
            continue;
        }
        if let Ok(meta) = path.metadata()
            && let Ok(modified) = meta.modified()
            && modified < cutoff
        {
            tracing::debug!(file = %path.display(), "Removing old log file");
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod cleanup_old_logs_tests {
    use super::cleanup_old_logs;
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn touch(path: &std::path::Path, age: Duration) {
        fs::write(path, b"x").unwrap();
        let mtime = SystemTime::now() - age;
        let times = fs::FileTimes::new().set_modified(mtime);
        fs::set_times(path, times).unwrap();
    }

    #[test]
    fn deletes_rolled_files_older_than_cutoff() {
        let tmp = tempfile::tempdir().unwrap();
        let old_rolled = tmp.path().join("ferri-scribe.log.2025-01-01");
        let old_base = tmp.path().join("ferri-scribe.log");
        let new_rolled = tmp.path().join("ferri-scribe.log.2026-05-11");
        let unrelated = tmp.path().join("other.txt");

        touch(&old_rolled, Duration::from_secs(30 * 24 * 3600));
        touch(&old_base, Duration::from_secs(30 * 24 * 3600));
        touch(&new_rolled, Duration::from_secs(60));
        touch(&unrelated, Duration::from_secs(30 * 24 * 3600));

        cleanup_old_logs(tmp.path(), 7);

        assert!(!old_rolled.exists(), "old rolled log should be deleted");
        assert!(
            !old_base.exists(),
            "old base log file (no date suffix) should be deleted — covers the `n == \"ferri-scribe.log\"` branch of is_log"
        );
        assert!(new_rolled.exists(), "recent rolled log should remain");
        assert!(unrelated.exists(), "unrelated files must not be touched");
    }

    /// HIPAA regression: upstream `tts-0.26.3` logs raw spoken text via
    /// `log::trace!("speak({}, {})", ...)`, which `tracing-log` bridges into
    /// tracing. Even under `RUST_LOG=trace` or `RUST_LOG=tts=trace`, the app's
    /// `EnvFilter` must unconditionally suppress all `tts` events.
    #[test]
    fn env_filter_suppresses_tts_trace_even_under_rust_log_trace() {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::Layer;
        use tracing_subscriber::layer::SubscriberExt;

        #[derive(Clone, Default)]
        struct CaptureLayer(Arc<Mutex<Vec<String>>>);

        impl<S: tracing::Subscriber> Layer<S> for CaptureLayer {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0
                    .lock()
                    .unwrap()
                    .push(event.metadata().target().to_string());
            }
        }

        for rust_log in [
            None,
            Some("trace"),
            Some("tts=trace"),
            Some("tts::backends::av_foundation=trace,trace"),
        ] {
            let captured = CaptureLayer::default();
            let filter = super::build_env_filter_from(rust_log);
            let subscriber = tracing_subscriber::registry()
                .with(filter)
                .with(captured.clone());
            tracing::subscriber::with_default(subscriber, || {
                tracing::trace!(target: "tts", "synthetic-phi-must-not-log");
                tracing::trace!(target: "tts::backends::av_foundation", "synthetic-phi-must-not-log");
                tracing::info!(target: "tts::backends::appkit", "synthetic-phi-must-not-log");
                tracing::trace!(target: "rust_medical_assistant", "non-tts-event");
            });
            let targets = captured.0.lock().unwrap().clone();
            assert!(
                !targets.iter().any(|t| t == "tts" || t.starts_with("tts::")),
                "RUST_LOG={rust_log:?} must filter out all tts targets; captured={targets:?}"
            );
            if rust_log == Some("trace") {
                assert!(
                    targets.iter().any(|t| t == "rust_medical_assistant"),
                    "non-tts trace events should still work under RUST_LOG=trace"
                );
            }
        }
    }
}
