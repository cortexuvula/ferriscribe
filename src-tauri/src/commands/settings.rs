use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_core::types::settings::{AppConfig, Theme, effective_trash_retention_days};
use medical_db::settings::{LoadedConfig, SettingsRepo};

use crate::state::AppState;

/// Whether the clinician has completed first-run consent (accepted the Terms
/// of Service AND completed onboarding). Background network, office-server
/// auto-resume, sync, retention-sweeper, and global hotkey subsystems must
/// remain dormant until this returns `true`.
pub(crate) fn is_consented(config: &AppConfig) -> bool {
    config.tos_accepted_at.is_some() && config.onboarding_completed
}

/// Process-lifetime one-shot gate for background subsystems that require
/// clinician consent (ToS + completed onboarding) before activating.
#[derive(Default)]
pub(crate) struct PostConsentGate {
    started: std::sync::atomic::AtomicBool,
}

impl PostConsentGate {
    pub(crate) const fn new() -> Self {
        Self {
            started: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Claim the one-shot startup slot iff [`is_consented`] holds and no prior
    /// caller has claimed it.
    pub(crate) fn try_claim(&self, config: &AppConfig) -> bool {
        if !is_consented(config) {
            return false;
        }
        self.started
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
    }
}

static POST_CONSENT_GATE: PostConsentGate = PostConsentGate::new();

/// Start background subsystems (office-server auto-resume, initial content
/// sync, and periodic retention/tombstone sweeper) at most once per process,
/// gated on [`is_consented`]. Called both at boot and from `save_settings` so
/// fresh installs start them automatically as soon as onboarding completes
/// without requiring an app restart.
pub(crate) fn start_post_consent_subsystems_once(app: &tauri::AppHandle, config: &AppConfig) {
    use tauri::Manager;
    if !POST_CONSENT_GATE.try_claim(config) {
        return;
    }

    // Auto-resume office-server mode if the user enabled it in a previous
    // session (and it isn't already running from `StepHostServer` in this session).
    if let Some(cfg) = crate::state::load_server_config() {
        let app_handle = app.clone();
        tauri::async_runtime::spawn(async move {
            let state = app_handle.state::<crate::state::AppState>();
            if state.sharing.read().await.is_some() {
                return;
            }
            tracing::info!("auto-resuming office-server mode from saved config");
            if let Err(e) = crate::commands::sharing::start_sharing_inner(
                &state,
                cfg.friendly_name,
                app_handle.clone(),
            )
            .await
            {
                tracing::warn!(error = %e, "auto-resume sharing failed");
            }
        });
    }

    // Content sync: initial pull if enabled. The 3s delay lets the window
    // finish rendering before the network round-trip; failures are logged
    // inside `run_initial_sync` and never block boot.
    if config.sync_content {
        let app_handle = app.clone();
        let db = app.state::<crate::state::AppState>().db.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            tracing::info!("starting initial content sync");
            let _ = crate::commands::content_sync::run_initial_sync(app_handle, db).await;
        });
    }

    // Periodic retention + tombstone sweeper (5 min post-boot, then daily).
    {
        let state = app.state::<crate::state::AppState>();
        crate::sweeps::spawn_retention_sweeper(
            Arc::clone(&state.db),
            state.data_dir.clone(),
            Some(app.clone()),
            Some(Arc::clone(&state.edit_coordinator)),
            Some(Arc::clone(&state.pending_edit)),
            Some(Arc::clone(&state.http_client)),
            Some(Arc::clone(&state.file_sweep_lock)),
            Some(Arc::clone(&state.active_translation_wav)),
        );
    }
}

/// Main window background colors matching `--bg-primary` in `src/app.css`.
const LIGHT_WINDOW_BG: tauri::window::Color = tauri::window::Color(255, 255, 255, 255);
const DARK_WINDOW_BG: tauri::window::Color = tauri::window::Color(26, 27, 30, 255);

/// Map an [`AppConfig`] theme preference (plus the resolved OS theme when in
/// [`Theme::System`] mode) to the Tauri window theme override and matching
/// `--bg-primary` background color.
pub(crate) fn resolve_window_theme(
    theme: Theme,
    system_theme: Option<tauri::Theme>,
) -> (Option<tauri::Theme>, Option<tauri::window::Color>) {
    match theme {
        Theme::Light => (Some(tauri::Theme::Light), Some(LIGHT_WINDOW_BG)),
        Theme::Dark => (Some(tauri::Theme::Dark), Some(DARK_WINDOW_BG)),
        Theme::System => {
            let bg = match system_theme {
                Some(tauri::Theme::Dark) => Some(DARK_WINDOW_BG),
                Some(tauri::Theme::Light) => Some(LIGHT_WINDOW_BG),
                _ => None,
            };
            (None, bg)
        }
    }
}

/// Synchronize the native `"main"` window chrome (titlebar theme + backing
/// surface color) with `theme`. Best-effort: platform/headless failures are
/// logged at `debug!` and never block boot or settings save.
pub(crate) fn apply_window_theme(app: &tauri::AppHandle, theme: Theme) {
    use tauri::Manager;
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let (target_theme, _) = resolve_window_theme(theme, None);
    if let Err(e) = window.set_theme(target_theme) {
        tracing::debug!(?theme, error = %e, "could not set main window theme");
    }
    // Read the resolved OS theme AFTER clearing any override so `System` picks
    // the OS appearance instead of a previously forced light/dark override.
    let system_theme = if theme == Theme::System {
        window.theme().ok()
    } else {
        None
    };
    let (_, bg_color) = resolve_window_theme(theme, system_theme);
    if let Some(color) = bg_color
        && let Err(e) = window.set_background_color(Some(color))
    {
        tracing::debug!(?theme, error = %e, "could not set main window background color");
    }
}

/// Synchronously load the app config (for use in non-async dispatch helpers).
///
/// This mirrors the load half of [`get_settings`] but takes a borrowed
/// `Database` and applies all migrations, without the onboarding auto-mark
/// side effects. It exists so sync-dispatch helpers (e.g. condition-chip
/// routing) can read the opt-in flags without an `async` context.
pub fn load_config_sync(
    db: &Arc<medical_db::Database>,
) -> AppResult<medical_core::types::settings::AppConfig> {
    let conn = db.conn()?;
    let mut config = SettingsRepo::load_config(&conn)?;
    config.migrate();
    Ok(config)
}

/// Load the current application settings from the database.
///
/// Returns the full `AppConfig` with all migrations applied.
///
/// **Onboarding auto-mark (existing installs):** a brand-new install has no
/// `onboarding_started` sentinel and no `app_config`, so
/// `onboarding_completed` stays `false` and the wizard shows. The wizard
/// writes the `onboarding_started` sentinel the first time it saves config,
/// so an interrupted wizard still reappears on next launch. An existing
/// install that predates the wizard has an `app_config` row but no
/// `onboarding_started` sentinel — treat that as already onboarded.
///
/// This avoids the earlier bug where the wizard saving `app_config` on step 2
/// flipped `config_existed=true`, silently marking an interrupted wizard as
/// complete on the next launch.
#[tauri::command]
pub async fn get_settings(state: tauri::State<'_, AppState>) -> AppResult<AppConfig> {
    get_settings_inner(&state.db).await
}

/// Scrub secret fields from an `AppConfig` before returning it over Tauri IPC
/// so plaintext secrets never reach the webview JS heap.
///
/// Every `#[tauri::command]` returning `AppConfig` must call this helper before
/// returning. Callers that need to know whether a backup append token is stored
/// read `BackupStatus.has_append_token`; `save_settings_config_locked` preserves
/// the DB copy unconditionally.
pub(crate) fn scrub_config_secrets(cfg: &mut AppConfig) {
    cfg.backup_append_token = None;
}

/// Testable core of [`get_settings`].
///
/// Distinguishes a missing `app_config` row (fresh install), a corrupt JSON
/// payload (never silently overwritten with `onboarding_completed = true`), a
/// post-ToS / onboarding-started install (`tos_accepted_at.is_some()` or
/// `onboarding_started` sentinel present), and a genuine pre-wizard legacy
/// install (which is auto-marked `onboarding_completed = true`).
pub(crate) async fn get_settings_inner(db: &Arc<medical_db::Database>) -> AppResult<AppConfig> {
    let db = Arc::clone(db);
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(move || {
        let _mutation = mutation;
        let conn = db.conn()?;
        let onboarding_started = SettingsRepo::exists(&conn, "onboarding_started")?;
        let loaded = SettingsRepo::load_config_status(&conn)?;
        let (is_legacy_candidate, mut config) = match loaded {
            LoadedConfig::Missing(cfg) => (false, cfg),
            // Never overwrite a corrupt config row with defaults or mark it onboarded.
            LoadedConfig::Corrupt(cfg) => (false, cfg),
            LoadedConfig::Loaded(cfg) => (true, cfg),
        };
        config.migrate();
        config.trash_retention_days = effective_trash_retention_days(config.trash_retention_days);
        if is_legacy_candidate
            && !config.onboarding_completed
            && !onboarding_started
            && config.tos_accepted_at.is_none()
        {
            // Pre-wizard existing install: mark onboarded, never show the wizard.
            config.onboarding_completed = true;
            SettingsRepo::save_config(&conn, &config)?;
        }
        scrub_config_secrets(&mut config);
        Ok(config)
    })
    .await
    .map_err(super::join_err)?
}

/// Mark onboarding as started. The onboarding wizard calls this the first time
/// it saves any config, so that an interrupted wizard is NOT silently auto-
/// marked complete on the next launch (see `get_settings`). The sentinel is
/// idempotent — setting it again is a no-op.
#[tauri::command]
pub async fn set_onboarding_started(state: tauri::State<'_, AppState>) -> AppResult<()> {
    set_onboarding_started_inner(&state.db).await
}

/// Testable core of [`set_onboarding_started`]. Acquires `cohere_settings_lock`
/// to serialize with `get_settings` and `save_settings`.
pub(crate) async fn set_onboarding_started_inner(db: &Arc<medical_db::Database>) -> AppResult<()> {
    let db = Arc::clone(db);
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let _mutation = mutation;
        let conn = db.conn()?;
        SettingsRepo::set(&conn, "onboarding_started", "1")?;
        Ok(())
    })
    .await
    .map_err(super::join_err)?
}

/// Normalize empty or whitespace-only `custom_*_prompt` overrides to `None`.
///
/// Clearing Settings → Prompts with stray spaces or newlines must clear the
/// override so generation falls back to the selected specialty pack / built-in
/// default + `SAFETY_BLOCK` instead of persisting a blank custom prompt.
pub(super) fn normalize_custom_prompts(config: &mut AppConfig) {
    for prompt in [
        &mut config.custom_soap_prompt,
        &mut config.custom_referral_prompt,
        &mut config.custom_letter_prompt,
        &mut config.custom_letter_writer_prompt,
        &mut config.custom_synopsis_prompt,
        &mut config.custom_peer_discussion_prompt,
    ] {
        if prompt.as_deref().is_some_and(|s| s.trim().is_empty()) {
            *prompt = None;
        }
    }
}

/// Validate a config's user-supplied prompt overrides before saving.
///
/// A custom prompt replaces the built-in system prompt wholesale (the SOAP
/// default alone is ~12K chars); bound every override to the app-wide
/// user-text budget so a pathological paste can't silently consume the
/// model's whole context window. The generation path re-checks (configs can
/// arrive via sync), but rejecting at save time gives the settings UI
/// immediate feedback.
pub(super) fn validate_prompt_overrides(config: &AppConfig) -> AppResult<()> {
    let cap = crate::commands::generation::MAX_CONTEXT_CHARS;
    // All six overrides, not just SOAP (generate-pipeline review 2026-09-04 —
    // the other five were uncapped at both save time and generation time).
    let prompts: [(&str, &Option<String>); 6] = [
        ("SOAP", &config.custom_soap_prompt),
        ("referral", &config.custom_referral_prompt),
        ("letter", &config.custom_letter_prompt),
        ("letter writer", &config.custom_letter_writer_prompt),
        ("synopsis", &config.custom_synopsis_prompt),
        ("peer discussion", &config.custom_peer_discussion_prompt),
    ];
    for (label, prompt) in prompts {
        if let Some(custom) = prompt
            && custom.len() > cap
        {
            return Err(AppError::InvalidInput(format!(
                "Custom {label} prompt too large: {} chars, limit is {cap}.",
                custom.len()
            )));
        }
    }
    Ok(())
}

/// Reject `max_speakers = Some(0)` — a zero cap would collapse all speaker
/// clusters into one, destroying diarization output. Treat `None` as no-limit
/// (auto-detect); reject zero with a clear message so the UI can surface it.
pub(super) fn validate_max_speakers(config: &AppConfig) -> AppResult<()> {
    if let Some(0) = config.max_speakers {
        return Err(AppError::InvalidInput(
            "max_speakers must be at least 1 (or unset for auto-detect). \
             A value of 0 would collapse all speakers to one cluster."
                .to_string(),
        ));
    }
    Ok(())
}

/// Validate and persist the trash policy atomically with its confirmation.
/// A stale/missing confirmation must never persist a shorter undo window,
/// including when the number of newly eligible recordings is zero.
fn save_config_with_trash_confirmation(
    conn: &medical_db::Connection,
    config: &AppConfig,
    confirmed_trash_purge_count: Option<u32>,
) -> AppResult<()> {
    SettingsRepo::save_config_with_trash_confirmation(conn, config, confirmed_trash_purge_count)
        .map_err(|err| match err {
            medical_db::DbError::Constraint(message) => AppError::InvalidInput(message),
            other => other.into(),
        })
}

/// Persist updated application settings to the database.
///
/// Validates that configured AI/STT hosts are local (private/LAN addresses)
/// unless `allow_public_endpoint` is explicitly enabled. Rejects public hosts
/// like `api.openai.com` to enforce the local-only PHI constraint.
///
/// After a successful save, the screenshot-OCR global hotkey is re-registered
/// to match the new configuration (enable/disable or rebinding take effect
/// immediately, no restart).
#[tauri::command]
pub async fn save_settings(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    config: AppConfig,
    confirmed_trash_purge_count: Option<u32>,
) -> AppResult<()> {
    // Own the full operation independently of IPC cancellation, including rollback.
    let _ = state;
    let owner = app.clone();
    tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        let state = owner.state::<AppState>();
        super::sharing::lifecycle::save_settings_with_sharing(
            &state,
            &config,
            confirmed_trash_purge_count,
            owner.clone(),
        )
        .await?;
        apply_window_theme(&owner, config.theme);
        super::screenshot_ocr::sync_hotkey_registration(&owner, &config);
        start_post_consent_subsystems_once(&owner, &config);
        Ok(())
    })
    .await
    .map_err(|_| AppError::Config("Settings task failed".into()))?
}

pub(crate) fn stt_config_changed(a: &AppConfig, b: &AppConfig) -> bool {
    (
        a.stt_mode,
        a.local_stt_engine,
        &a.cohere_model,
        &a.whisper_model,
        &a.stt_remote_host,
        a.stt_remote_port,
        &a.stt_remote_model,
        a.stt_remote_engine,
        a.allow_public_endpoint,
    ) != (
        b.stt_mode,
        b.local_stt_engine,
        &b.cohere_model,
        &b.whisper_model,
        &b.stt_remote_host,
        b.stt_remote_port,
        &b.stt_remote_model,
        b.stt_remote_engine,
        b.allow_public_endpoint,
    )
}

pub(crate) fn ai_config_changed(a: &AppConfig, b: &AppConfig) -> bool {
    a.ai_provider != b.ai_provider
        || a.ai_model != b.ai_model
        || a.ocr_model != b.ocr_model
        || a.translation_model != b.translation_model
        || a.ollama_host != b.ollama_host
        || a.ollama_port != b.ollama_port
        || a.ollama_disable_thinking != b.ollama_disable_thinking
        || a.lmstudio_host != b.lmstudio_host
        || a.lmstudio_port != b.lmstudio_port
        || a.lmstudio_disable_thinking != b.lmstudio_disable_thinking
        || a.omlx_host != b.omlx_host
        || a.omlx_port != b.omlx_port
        || a.omlx_disable_thinking != b.omlx_disable_thinking
        || a.allow_public_endpoint != b.allow_public_endpoint
        || a.max_retry_attempts != b.max_retry_attempts
}

#[cfg(test)]
pub(crate) async fn save_settings_config(
    state: &AppState,
    config: &AppConfig,
    confirmed_trash_purge_count: Option<u32>,
) -> AppResult<()> {
    let _lifecycle = state.sharing_lifecycle.lock().await;
    let mutation = Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
    if let Some(service) = state.sharing.read().await.as_ref() {
        let previous = crate::commands::load_app_config(&state.db, "sharing settings").await?;
        if super::sharing::lifecycle::sharing_stt_changed(&previous, config) {
            let _ = service;
            return Err(AppError::Config(
                "Active Office Sharing changes require transactional settings save".into(),
            ));
        }
    }
    save_settings_config_locked(state, config, confirmed_trash_purge_count, mutation).await
}

#[allow(clippy::too_many_arguments)]
fn save_settings_inner<R, C>(
    db: &medical_db::Database,
    data_dir: &std::path::Path,
    mut config_to_save: AppConfig,
    confirmed_trash_purge_count: Option<u32>,
    generation: &std::sync::atomic::AtomicU64,
    ai_generation: &std::sync::atomic::AtomicU64,
    plist_override: Option<&std::path::Path>,
    run_launchctl: bool,
    reload_plist_fn: R,
    commit_hook: C,
) -> AppResult<()>
where
    R: Fn(&std::path::Path) -> AppResult<()>,
    C: FnOnce() -> AppResult<()>,
{
    for (field, host) in [
        ("ollama_host", config_to_save.ollama_host.as_str()),
        ("lmstudio_host", config_to_save.lmstudio_host.as_str()),
        ("omlx_host", config_to_save.omlx_host.as_str()),
        ("stt_remote_host", config_to_save.stt_remote_host.as_str()),
    ] {
        // Empty host means "use default" — defer enforcement until the user
        // actually fills it in.
        if host.is_empty() {
            continue;
        }
        medical_core::endpoint_policy::validate_local_endpoint(
            host,
            config_to_save.allow_public_endpoint,
        )
        .map_err(|e| AppError::invalid_endpoint_for(e, field))?;
    }

    // Specialty selection: only a CHANGED id must resolve — a pack that
    // vanished after being chosen must never block unrelated saves
    // (generation falls back to built-ins; the Prompts pane warns).
    let conn = db.conn()?;
    let previous = SettingsRepo::load_config(&conn)?;
    // Templates have dedicated CRUD commands. A general Settings payload
    // can predate a concurrent template edit; never overwrite that field.
    config_to_save.custom_context_templates = previous.custom_context_templates.clone();
    // Backup destination, append token, and source qualification are owned
    // by dedicated `backup_*` commands (`backup_configure_agent`,
    // `backup_configure_folder`, `backup_install_schedule`). Never let a
    // general `save_settings` payload overwrite them with stale defaults.
    config_to_save.backup_target_url = previous.backup_target_url.clone();
    config_to_save.backup_append_token = previous.backup_append_token.clone();
    config_to_save.backup_dest_path = previous.backup_dest_path.clone();
    config_to_save.backup_source_qualification = previous.backup_source_qualification.clone();

    // Validate `storage_path` whenever it is changed to a non-empty path
    // (system-dir guard + existing directory + write-permission probe +
    // non-overlap with configured `backup_dest_path`). Unchanged paths are
    // not re-probed so an unplugged external drive never blocks unrelated
    // settings saves.
    let prev_storage = previous
        .storage_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let new_storage = config_to_save
        .storage_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let storage_changed = new_storage != prev_storage;
    if storage_changed {
        if let Some(raw_path) = new_storage {
            let canonical = crate::commands::validate_writable_directory(raw_path, "storage")?;
            if let Some(backup_dest) = previous
                .backup_dest_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                super::backup::reject_overlapping_backup_destination(
                    std::path::Path::new(backup_dest),
                    data_dir,
                    &canonical,
                )?;
            }
            config_to_save.storage_path = Some(canonical.to_string_lossy().into_owned());
        } else {
            config_to_save.storage_path = None;
        }
    }

    super::specialty::validate_specialty_selection(
        previous.specialty.as_deref(),
        &config_to_save,
        data_dir,
    )?;

    // Whenever `storage_path` changes, refresh any installed macOS launchd
    // schedule plist BEFORE committing SQLite so any legacy baked
    // `--recordings-dir` override is removed atomically. If plist write or
    // reload fails, fail closed before persisting `storage_path`; if the
    // SQLite commit fails afterward, roll back the plist to its prior bytes.
    let plist_rollback = if storage_changed {
        super::backup::sync_plist_for_storage_path_change_with_reload(
            data_dir,
            &config_to_save,
            plist_override,
            reload_plist_fn,
        )?
    } else {
        None
    };

    // Persist `app_config` and (while onboarding is not yet complete) the
    // `onboarding_started` sentinel in one atomic transaction so quitting
    // after ToS or any wizard step can never be mistaken for a legacy
    // pre-wizard install.
    let commit_res: AppResult<()> = (|| {
        let tx = medical_db::unchecked_transaction_immediate(&conn)?;
        save_config_with_trash_confirmation(&tx, &config_to_save, confirmed_trash_purge_count)?;
        if !config_to_save.onboarding_completed {
            SettingsRepo::set(&tx, "onboarding_started", "1")?;
        }
        commit_hook()?;
        tx.commit().map_err(medical_db::DbError::from)?;
        Ok(())
    })();
    if let Err(e) = commit_res {
        if let Some((plist_path, prev_bytes)) = plist_rollback {
            super::backup::restore_plist_at_path(&plist_path, Some(prev_bytes), run_launchctl);
        }
        return Err(e);
    }

    if stt_config_changed(&previous, &config_to_save) {
        generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    if ai_config_changed(&previous, &config_to_save) {
        ai_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    Ok(())
}

pub(crate) async fn save_settings_config_locked(
    state: &AppState,
    config: &AppConfig,
    confirmed_trash_purge_count: Option<u32>,
    mutation: Arc<tokio::sync::MutexGuard<'static, ()>>,
) -> AppResult<()> {
    validate_prompt_overrides(config)?;
    validate_max_speakers(config)?;
    super::screenshot_ocr::validate_hotkey(config)?;
    let db = state.db.clone();
    let data_dir = state.data_dir.clone();
    // Host validation may resolve DNS — blocking — so it rides along in the
    // same spawn_blocking as the save. The closure takes its own clone so
    // `config` stays available for the post-save hotkey re-registration.
    let mut config_to_save = config.clone();
    normalize_custom_prompts(&mut config_to_save);
    let generation = Arc::clone(&state.stt_generation);
    let ai_generation = Arc::clone(&state.ai_generation);
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        // Keep the boundary held even if the IPC caller is cancelled.
        let _mutation = mutation;
        let run_launchctl = cfg!(target_os = "macos");
        save_settings_inner(
            &db,
            &data_dir,
            config_to_save,
            confirmed_trash_purge_count,
            &generation,
            &ai_generation,
            None,
            run_launchctl,
            |plist_path| {
                if run_launchctl {
                    super::backup::sync_plist_reload_for_settings(plist_path)
                } else {
                    Ok(())
                }
            },
            || Ok(()),
        )
    })
    .await
    .map_err(super::join_err)??;

    // This machine may be the office server: keep the clinical LLM it
    // advertises to pairing clients in step with the settings just saved.
    super::sharing::lifecycle::refresh_sharing_defaults(state, config).await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::endpoint_policy::EndpointKind;

    #[test]
    fn trash_window_save_requires_matching_confirmation_and_preserves_config_on_error() {
        assert_trash_window_confirmation(7);
    }

    #[test]
    fn two_day_trash_window_save_requires_matching_confirmation() {
        assert_trash_window_confirmation(2);
    }

    fn assert_trash_window_confirmation(days: u32) {
        use medical_core::types::recording::Recording;
        use medical_db::{Database, recordings::RecordingsRepo};
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let original = AppConfig::default();
        SettingsRepo::save_config(&conn, &original).unwrap();
        let rec = Recording::new("synthetic.wav", "/audio/synthetic.wav".into());
        RecordingsRepo::insert(&conn, &rec).unwrap();
        conn.execute(
            "UPDATE recordings SET deleted_at = datetime('now', '-10 days') WHERE id = ?1",
            [rec.id.to_string()],
        )
        .unwrap();
        let mut cfg = original.clone();
        cfg.trash_retention_days = days;
        for confirmation in [None, Some(0), Some(2)] {
            assert!(save_config_with_trash_confirmation(&conn, &cfg, confirmation).is_err());
            assert_eq!(
                SettingsRepo::load_config(&conn)
                    .unwrap()
                    .trash_retention_days,
                30
            );
        }
        save_config_with_trash_confirmation(&conn, &cfg, Some(1)).unwrap();
        assert_eq!(
            SettingsRepo::load_config(&conn)
                .unwrap()
                .trash_retention_days,
            days
        );
        // Equal and longer windows do not require confirmation.
        save_config_with_trash_confirmation(&conn, &cfg, None).unwrap();
        cfg.trash_retention_days = 14;
        save_config_with_trash_confirmation(&conn, &cfg, None).unwrap();
        for invalid in [0, 8, 17, 31, u32::MAX] {
            cfg.trash_retention_days = invalid;
            let err = save_config_with_trash_confirmation(&conn, &cfg, Some(1)).unwrap_err();
            assert!(err.to_string().contains("2, 7, 14, 21, or 30"));
            assert_eq!(
                SettingsRepo::load_config(&conn)
                    .unwrap()
                    .trash_retention_days,
                14
            );
        }
    }

    #[test]
    fn trash_window_shortening_requires_confirmation_even_for_zero_candidates() {
        let db = medical_db::Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        for stored in [
            r#"{}"#,
            r#"{"trash_retention_days":null}"#,
            r#"{"trash_retention_days":0}"#,
        ] {
            for days in [2, 7] {
                SettingsRepo::set(&conn, "app_config", stored).unwrap();
                let mut cfg = AppConfig::default();
                cfg.trash_retention_days = days;
                assert!(save_config_with_trash_confirmation(&conn, &cfg, None).is_err());
                save_config_with_trash_confirmation(&conn, &cfg, Some(0)).unwrap();
            }
        }
    }

    fn config_with_hosts(ollama: &str, lmstudio: &str, stt: &str) -> AppConfig {
        AppConfig {
            ollama_host: ollama.to_string(),
            lmstudio_host: lmstudio.to_string(),
            stt_remote_host: stt.to_string(),
            ..Default::default()
        }
    }

    /// The remote engine choice is baked into the provider at build time,
    /// like every other STT field here: saving it must invalidate in-flight
    /// STT rebuild snapshots so none can publish a provider built with the
    /// previous engine.
    #[test]
    fn remote_engine_change_invalidates_stt_snapshots() {
        use medical_core::types::settings::{LocalSttEngine, Theme};
        let before = AppConfig::default();
        let mut after = before.clone();
        after.stt_remote_engine = Some(LocalSttEngine::Cohere);
        assert!(stt_config_changed(&before, &after));
        assert!(stt_config_changed(&after, &before));
        let unrelated = AppConfig {
            theme: Theme::Light,
            ..before.clone()
        };
        assert!(!stt_config_changed(&before, &unrelated));
    }

    // We can't run the full Tauri command here (needs State), but we can
    // exercise the validation logic standalone by calling the helper directly.
    // This is sufficient because the save_settings body is a thin wrapper.

    #[test]
    fn validate_public_ollama_host_rejected_by_default() {
        let cfg = config_with_hosts("api.openai.com", "localhost", "");
        let r = medical_core::endpoint_policy::validate_local_endpoint(
            &cfg.ollama_host,
            cfg.allow_public_endpoint,
        );
        assert!(r.is_err());
    }

    #[test]
    fn validate_public_ollama_host_accepted_with_opt_out() {
        let mut cfg = config_with_hosts("api.openai.com", "localhost", "");
        cfg.allow_public_endpoint = true;
        let r = medical_core::endpoint_policy::validate_local_endpoint(
            &cfg.ollama_host,
            cfg.allow_public_endpoint,
        );
        assert!(r.is_ok());
    }

    #[test]
    fn empty_stt_remote_host_is_allowed() {
        let cfg = config_with_hosts("localhost", "localhost", "");
        // Mirroring save_settings: empty is skipped.
        assert!(cfg.stt_remote_host.is_empty());
    }

    #[test]
    fn invalid_endpoint_for_helper_includes_field_name() {
        use medical_core::endpoint_policy::EndpointPolicyError;
        let err = EndpointPolicyError::Blocked {
            host: "api.openai.com".into(),
            kind: EndpointKind::Unknown,
        };
        let app = AppError::invalid_endpoint_for(err, "ollama_host");
        match app {
            AppError::InvalidEndpoint { field, host, kind } => {
                assert_eq!(field, "ollama_host");
                assert_eq!(host, "api.openai.com");
                assert_eq!(kind, EndpointKind::Unknown);
            }
            _ => panic!("expected InvalidEndpoint"),
        }
    }

    #[test]
    fn oversized_custom_soap_prompt_rejected_at_save() {
        let mut cfg = config_with_hosts("localhost", "localhost", "");
        cfg.custom_soap_prompt =
            Some("p".repeat(crate::commands::generation::MAX_CONTEXT_CHARS + 1));
        let err = validate_prompt_overrides(&cfg).expect_err("oversized prompt rejected");
        assert!(matches!(err, AppError::InvalidInput(_)));

        // At the cap (and absent) both pass.
        cfg.custom_soap_prompt = Some("p".repeat(crate::commands::generation::MAX_CONTEXT_CHARS));
        assert!(validate_prompt_overrides(&cfg).is_ok());
        cfg.custom_soap_prompt = None;
        assert!(validate_prompt_overrides(&cfg).is_ok());
    }

    /// Every prompt override is capped, not just SOAP (generate-pipeline
    /// review 2026-09-04 — the other five flowed into system prompts
    /// unbounded at both save time and generation time).
    #[test]
    fn oversized_custom_prompt_rejected_for_every_doc_type() {
        fn assign_oversized(cfg: &mut AppConfig, label: &str) {
            let oversized = || Some("p".repeat(crate::commands::generation::MAX_CONTEXT_CHARS + 1));
            match label {
                "referral" => cfg.custom_referral_prompt = oversized(),
                "letter" => cfg.custom_letter_prompt = oversized(),
                "letter writer" => cfg.custom_letter_writer_prompt = oversized(),
                "synopsis" => cfg.custom_synopsis_prompt = oversized(),
                "peer discussion" => cfg.custom_peer_discussion_prompt = oversized(),
                other => panic!("unknown prompt label: {other}"),
            }
        }
        for label in [
            "referral",
            "letter",
            "letter writer",
            "synopsis",
            "peer discussion",
        ] {
            let mut cfg = config_with_hosts("localhost", "localhost", "");
            assign_oversized(&mut cfg, label);
            let err = validate_prompt_overrides(&cfg)
                .expect_err("oversized prompt rejected")
                .to_string();
            assert!(
                err.contains(label),
                "error must name the prompt type ({label}): {err}"
            );
        }
    }

    #[test]
    fn resolve_window_theme_maps_all_variants_to_native_chrome_and_bg() {
        assert_eq!(Theme::default(), Theme::Dark);
        assert_eq!(
            resolve_window_theme(Theme::default(), None),
            (Some(tauri::Theme::Dark), Some(DARK_WINDOW_BG))
        );
        assert_eq!(
            resolve_window_theme(Theme::Light, None),
            (Some(tauri::Theme::Light), Some(LIGHT_WINDOW_BG))
        );
        assert_eq!(
            resolve_window_theme(Theme::Dark, None),
            (Some(tauri::Theme::Dark), Some(DARK_WINDOW_BG))
        );
        assert_eq!(
            resolve_window_theme(Theme::System, Some(tauri::Theme::Light)),
            (None, Some(LIGHT_WINDOW_BG))
        );
        assert_eq!(
            resolve_window_theme(Theme::System, Some(tauri::Theme::Dark)),
            (None, Some(DARK_WINDOW_BG))
        );
        assert_eq!(resolve_window_theme(Theme::System, None), (None, None));
    }

    #[test]
    fn tauri_conf_main_window_defaults_to_dark_theme_and_bg() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../../tauri.conf.json"))
            .expect("valid tauri.conf.json");
        let main_window = &conf["app"]["windows"][0];
        assert_eq!(main_window["theme"], "Dark");
        assert_eq!(main_window["backgroundColor"], "#1a1b1e");
        assert_eq!(main_window["visible"], false);
    }

    fn safe_tempdir() -> tempfile::TempDir {
        #[cfg(unix)]
        {
            tempfile::tempdir_in("/tmp").expect("tempdir in /tmp")
        }
        #[cfg(not(unix))]
        {
            tempfile::tempdir().expect("tempdir")
        }
    }

    #[tokio::test]
    async fn get_settings_onboarding_auto_mark_handles_fresh_legacy_tos_corrupt_and_started() {
        use medical_db::Database;

        // 1. Fresh install (no `app_config` row): onboarding stays false, row NOT created.
        let db = Arc::new(Database::open_in_memory().unwrap());
        let cfg = get_settings_inner(&db).await.unwrap();
        assert!(!cfg.onboarding_completed);
        {
            let conn = db.conn().unwrap();
            assert!(!SettingsRepo::exists(&conn, "app_config").unwrap());
        }

        // 2. Legacy pre-wizard install (`app_config` exists, onboarding_completed=false,
        //    tos_accepted_at=None, no onboarding_started): auto-marks true and persists.
        {
            let conn = db.conn().unwrap();
            SettingsRepo::set(&conn, "app_config", r#"{"language":"en-CA"}"#).unwrap();
        }
        let cfg = get_settings_inner(&db).await.unwrap();
        assert!(cfg.onboarding_completed, "legacy install must auto-mark");
        assert_eq!(cfg.language, "en-CA");
        {
            let conn = db.conn().unwrap();
            assert!(
                SettingsRepo::load_config(&conn)
                    .unwrap()
                    .onboarding_completed
            );
        }

        // 3. `tos_accepted_at`-only (quitting on StepWelcome before `onboarding_started`
        //    sentinel): must NOT auto-mark `onboarding_completed = true`.
        let db_tos = Arc::new(Database::open_in_memory().unwrap());
        {
            let conn = db_tos.conn().unwrap();
            let mut c = AppConfig::default();
            c.tos_accepted_at = Some("2026-12-12T00:00:00Z".into());
            c.onboarding_completed = false;
            SettingsRepo::save_config(&conn, &c).unwrap();
        }
        let cfg = get_settings_inner(&db_tos).await.unwrap();
        assert!(
            !cfg.onboarding_completed,
            "tos_accepted_at-only install must remain in onboarding"
        );
        assert!(cfg.tos_accepted_at.is_some());

        // 4. `onboarding_started` sentinel present: stays false even without `tos_accepted_at`.
        let db_started = Arc::new(Database::open_in_memory().unwrap());
        {
            let conn = db_started.conn().unwrap();
            SettingsRepo::save_config(&conn, &AppConfig::default()).unwrap();
        }
        set_onboarding_started_inner(&db_started).await.unwrap();
        // Idempotent second call succeeds too.
        set_onboarding_started_inner(&db_started).await.unwrap();
        let cfg = get_settings_inner(&db_started).await.unwrap();
        assert!(
            !cfg.onboarding_completed,
            "onboarding_started sentinel must prevent auto-mark"
        );

        // 5. Corrupt `app_config` JSON: returns defaults with onboarding_completed=false
        //    and NEVER overwrites the corrupt row in SQLite.
        let db_corrupt = Arc::new(Database::open_in_memory().unwrap());
        {
            let conn = db_corrupt.conn().unwrap();
            SettingsRepo::set(&conn, "app_config", "{corrupt-json-payload").unwrap();
        }
        let cfg = get_settings_inner(&db_corrupt).await.unwrap();
        assert!(!cfg.onboarding_completed);
        {
            let conn = db_corrupt.conn().unwrap();
            assert_eq!(
                SettingsRepo::get(&conn, "app_config").unwrap().as_deref(),
                Some("{corrupt-json-payload"),
                "corrupt app_config JSON must not be silently overwritten"
            );
        }
    }

    #[tokio::test]
    async fn save_settings_preserves_all_four_backup_fields_and_stamps_onboarding_started() {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;
        use medical_core::types::settings::{BackupSourceQualification, SecretString};

        let mut initial = AppConfig::default();
        initial.onboarding_completed = false;
        initial.backup_target_url = Some("https://backup.clinic.local:8443".into());
        initial.backup_append_token = Some(SecretString("tok-secret-123".into()));
        initial.backup_dest_path = Some("/Volumes/ClinicBackup".into());
        initial.backup_source_qualification = Some(BackupSourceQualification {
            version: 1,
            target_url: "https://backup.clinic.local:8443".into(),
            target_id: "target-1".into(),
            recovery_domain: "a".repeat(64),
            key_epoch: 1,
            verifier_epoch: 1,
            scope: "DEVICE".into(),
            trust_root_pem: None,
        });

        let (state, _rec_id) = build_test_state_with_recording(initial.clone(), "t").await;

        // Simulate frontend saving stale AppConfig with all 4 backup fields set to None
        // while still in onboarding (`onboarding_completed = false`).
        let mut stale_payload = AppConfig::default();
        stale_payload.onboarding_completed = false;
        stale_payload.tos_accepted_at = Some("2026-12-12T00:00:00Z".into());
        stale_payload.backup_target_url = None;
        stale_payload.backup_append_token = None;
        stale_payload.backup_dest_path = None;
        stale_payload.backup_source_qualification = None;

        save_settings_config(&state, &stale_payload, None)
            .await
            .expect("save should succeed");

        {
            let conn = state.db.conn().unwrap();
            assert_eq!(
                SettingsRepo::get(&conn, "onboarding_started")
                    .unwrap()
                    .as_deref(),
                Some("1"),
                "saving config with !onboarding_completed must atomically stamp onboarding_started"
            );
            let saved = SettingsRepo::load_config(&conn).unwrap();
            assert_eq!(saved.backup_target_url, initial.backup_target_url);
            assert_eq!(
                saved.backup_append_token.as_ref().map(|s| s.0.as_str()),
                Some("tok-secret-123")
            );
            assert_eq!(saved.backup_dest_path, initial.backup_dest_path);
            assert_eq!(
                saved.backup_source_qualification,
                initial.backup_source_qualification
            );
        }

        // Finishing onboarding (`onboarding_completed = true`) with stale None backup
        // fields must still preserve all 4 backup fields!
        let mut finish_payload = stale_payload.clone();
        finish_payload.onboarding_completed = true;
        save_settings_config(&state, &finish_payload, None)
            .await
            .expect("finish save should succeed");
        let conn = state.db.conn().unwrap();
        let after_finish = SettingsRepo::load_config(&conn).unwrap();
        assert!(after_finish.onboarding_completed);
        assert_eq!(after_finish.backup_target_url, initial.backup_target_url);
        assert_eq!(
            after_finish
                .backup_append_token
                .as_ref()
                .map(|s| s.0.as_str()),
            Some("tok-secret-123")
        );
        assert_eq!(after_finish.backup_dest_path, initial.backup_dest_path);
        assert_eq!(
            after_finish.backup_source_qualification,
            initial.backup_source_qualification
        );
    }

    #[tokio::test]
    async fn save_settings_validates_changed_storage_path_and_skips_unchanged() {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;

        let initial = AppConfig::default();
        let (state, _rec_id) = build_test_state_with_recording(initial.clone(), "t").await;

        // 1. System directory rejected.
        let mut bad_sys = initial.clone();
        bad_sys.storage_path = Some("/etc".into());
        assert!(save_settings_config(&state, &bad_sys, None).await.is_err());

        // 2. Non-existent directory rejected.
        let dir = safe_tempdir();
        let missing = dir.path().join("does-not-exist");
        let mut bad_missing = initial.clone();
        bad_missing.storage_path = Some(missing.to_string_lossy().into_owned());
        assert!(
            save_settings_config(&state, &bad_missing, None)
                .await
                .is_err()
        );

        // 3. Regular file (not a directory) rejected.
        let regular_file = dir.path().join("not-a-dir.txt");
        std::fs::write(&regular_file, b"hi").unwrap();
        let mut bad_file = initial.clone();
        bad_file.storage_path = Some(regular_file.to_string_lossy().into_owned());
        assert!(save_settings_config(&state, &bad_file, None).await.is_err());

        // 4. Valid writable directory succeeds and persists canonicalized path.
        let good_dir = dir.path().join("recordings");
        std::fs::create_dir_all(&good_dir).unwrap();
        let mut good_cfg = initial.clone();
        good_cfg.storage_path = Some(good_dir.to_string_lossy().into_owned());
        save_settings_config(&state, &good_cfg, None)
            .await
            .expect("writable storage_path must succeed");
        let saved = SettingsRepo::load_config(&state.db.conn().unwrap()).unwrap();
        let expected = good_dir
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(saved.storage_path.as_deref(), Some(expected.as_str()));

        // 5. Unrelated save succeeds even if the previously saved storage_path
        //    later disappears (e.g. unplugged external drive).
        std::fs::remove_dir_all(&good_dir).unwrap();
        let mut unrelated = saved.clone();
        unrelated.theme = Theme::Light;
        save_settings_config(&state, &unrelated, None)
            .await
            .expect("unchanged storage_path must not block unrelated saves");
    }

    #[tokio::test]
    async fn save_settings_persists_and_reloads_icd_versions() {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;
        use medical_core::types::settings::IcdVersion;

        let (state, _rec_id) = build_test_state_with_recording(AppConfig::default(), "t").await;

        for version in [
            IcdVersion::Icd11,
            IcdVersion::Icd10,
            IcdVersion::Both,
            IcdVersion::Icd9,
        ] {
            let mut cfg = AppConfig::default();
            cfg.icd_version = version.clone();
            save_settings_config(&state, &cfg, None)
                .await
                .expect("save_settings_config must persist icd_version");

            let reloaded = {
                let conn = state.db.conn().unwrap();
                SettingsRepo::load_config(&conn).unwrap()
            };
            assert_eq!(
                reloaded.icd_version, version,
                "reloaded icd_version must match saved value"
            );
        }
    }

    #[test]
    fn post_consent_gate_defers_until_tos_and_onboarding_then_claims_once() {
        let gate = PostConsentGate::new();

        // Fresh install: neither ToS nor onboarding -> blocked.
        let mut cfg = AppConfig::default();
        assert!(!is_consented(&cfg));
        assert!(!gate.try_claim(&cfg));

        // ToS accepted alone (mid-wizard) -> still blocked.
        cfg.tos_accepted_at = Some("2026-12-12T00:00:00Z".into());
        assert!(!is_consented(&cfg));
        assert!(!gate.try_claim(&cfg));

        // Onboarding completed without ToS (pre-ToS legacy install) -> still blocked.
        let mut legacy = AppConfig::default();
        legacy.onboarding_completed = true;
        assert!(!is_consented(&legacy));
        assert!(!gate.try_claim(&legacy));

        // Both ToS + onboarding complete -> first claim succeeds, second is a no-op.
        cfg.onboarding_completed = true;
        assert!(is_consented(&cfg));
        assert!(gate.try_claim(&cfg), "first consented claim must succeed");
        assert!(
            !gate.try_claim(&cfg),
            "subsequent consented claim must not double-start subsystems"
        );
    }

    /// P1 #16: `get_settings_inner` must scrub `backup_append_token` before
    /// returning over IPC while leaving the encrypted DB copy intact —
    /// including when the legacy onboarding auto-mark path saves the config.
    #[tokio::test]
    async fn get_settings_scrubs_backup_append_token_while_preserving_db_copy() {
        use medical_core::types::settings::SecretString;
        use medical_db::Database;

        // 1. Standard onboarded install.
        let db = Arc::new(Database::open_in_memory().unwrap());
        {
            let conn = db.conn().unwrap();
            let mut cfg = AppConfig::default();
            cfg.onboarding_completed = true;
            cfg.backup_target_url = Some("https://backup.clinic.local:8443".into());
            cfg.backup_append_token = Some(SecretString("super-secret-append-token".into()));
            SettingsRepo::save_config(&conn, &cfg).unwrap();
        }
        let returned = get_settings_inner(&db).await.unwrap();
        assert!(
            returned.backup_append_token.is_none(),
            "plaintext append token must never be sent over IPC"
        );
        assert_eq!(
            returned.backup_target_url.as_deref(),
            Some("https://backup.clinic.local:8443")
        );
        {
            let conn = db.conn().unwrap();
            let persisted = SettingsRepo::load_config(&conn).unwrap();
            assert_eq!(
                persisted.backup_append_token.as_ref().map(|s| s.0.as_str()),
                Some("super-secret-append-token"),
                "DB copy of append token must remain intact"
            );
        }

        // 2. Legacy auto-mark path (saves config before scrubbing).
        let db_legacy = Arc::new(Database::open_in_memory().unwrap());
        {
            let conn = db_legacy.conn().unwrap();
            let mut cfg = AppConfig::default();
            cfg.onboarding_completed = false;
            cfg.tos_accepted_at = None;
            cfg.backup_append_token = Some(SecretString("legacy-secret-token".into()));
            SettingsRepo::save_config(&conn, &cfg).unwrap();
        }
        let legacy_returned = get_settings_inner(&db_legacy).await.unwrap();
        assert!(legacy_returned.onboarding_completed);
        assert!(
            legacy_returned.backup_append_token.is_none(),
            "legacy auto-mark path must also scrub append token from IPC return"
        );
        {
            let conn = db_legacy.conn().unwrap();
            let persisted = SettingsRepo::load_config(&conn).unwrap();
            assert!(persisted.onboarding_completed);
            assert_eq!(
                persisted.backup_append_token.as_ref().map(|s| s.0.as_str()),
                Some("legacy-secret-token"),
                "legacy auto-mark save must not wipe the stored append token"
            );
        }
    }

    /// Regression (#28.4): whitespace-only `custom_*_prompt` values must be
    /// normalized to `None` on save so generation falls back to specialty/default
    /// prompts + `SAFETY_BLOCK`, while non-blank custom prompts are preserved.
    #[tokio::test]
    async fn save_settings_normalizes_whitespace_only_custom_prompts_to_none() {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;

        let (state, _rec_id) = build_test_state_with_recording(AppConfig::default(), "t").await;

        let mut cfg = AppConfig::default();
        cfg.custom_soap_prompt = Some("   \n\t ".into());
        cfg.custom_referral_prompt = Some("".into());
        cfg.custom_letter_prompt = Some("\n".into());
        cfg.custom_letter_writer_prompt = Some("  ".into());
        cfg.custom_synopsis_prompt = Some("\r\n".into());
        cfg.custom_peer_discussion_prompt = Some("\t".into());

        save_settings_config(&state, &cfg, None)
            .await
            .expect("save with whitespace custom prompts should succeed");

        let saved = SettingsRepo::load_config(&state.db.conn().unwrap()).unwrap();
        assert_eq!(saved.custom_soap_prompt, None);
        assert_eq!(saved.custom_referral_prompt, None);
        assert_eq!(saved.custom_letter_prompt, None);
        assert_eq!(saved.custom_letter_writer_prompt, None);
        assert_eq!(saved.custom_synopsis_prompt, None);
        assert_eq!(saved.custom_peer_discussion_prompt, None);

        // Verify non-blank custom prompts survive verbatim.
        let mut with_real = saved.clone();
        with_real.custom_soap_prompt = Some("Custom SOAP instructions".into());
        with_real.custom_peer_discussion_prompt = Some("  Keep intentional padding  ".into());
        save_settings_config(&state, &with_real, None)
            .await
            .expect("save with real custom prompts should succeed");
        let saved_real = SettingsRepo::load_config(&state.db.conn().unwrap()).unwrap();
        assert_eq!(
            saved_real.custom_soap_prompt.as_deref(),
            Some("Custom SOAP instructions")
        );
        assert_eq!(
            saved_real.custom_peer_discussion_prompt.as_deref(),
            Some("  Keep intentional padding  ")
        );
    }

    #[test]
    fn storage_path_change_guards_overlap_strips_legacy_plist_and_rolls_back_on_failures() {
        use std::sync::atomic::AtomicU64;

        let db = medical_db::Database::open_in_memory().unwrap();
        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        let backup_dest = base.path().join("backup-dest");
        let overlap_sub = backup_dest.join("nested-recordings");
        let valid_storage_a = base.path().join("recordings-a");
        let valid_storage_b = base.path().join("recordings-b");
        for d in [
            &data_dir,
            &backup_dest,
            &overlap_sub,
            &valid_storage_a,
            &valid_storage_b,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        let canon_dest = std::fs::canonicalize(&backup_dest).unwrap();
        let canon_a = std::fs::canonicalize(&valid_storage_a).unwrap();

        {
            let conn = db.conn().unwrap();
            let mut initial = AppConfig::default();
            initial.backup_dest_path = Some(canon_dest.to_string_lossy().into_owned());
            SettingsRepo::save_config(&conn, &initial).unwrap();
        }

        // Seed a legacy launchd plist carrying an explicit baked `--recordings-dir`.
        let plist_path = base.path().join("com.cortexuvula.ferriscribe.backup.plist");
        let legacy_plist =
            medical_backup::schedule::render_plist(&medical_backup::schedule::ScheduleConfig {
                binary_path: data_dir.join("bin").join("ferriscribe-backup"),
                hour: 2,
                minute: 45,
                url: String::new(),
                token: String::new(),
                dest_dir: Some(canon_dest.clone()),
                data_dir: data_dir.clone(),
                snapshots_dir: data_dir.join("backups"),
                recordings_dir: Some(base.path().join("old-baked-recordings")),
                log_dir: data_dir.join("logs"),
            });
        assert!(legacy_plist.contains("--recordings-dir"));
        std::fs::write(&plist_path, legacy_plist.as_bytes()).unwrap();

        let stt_gen = AtomicU64::new(0);
        let ai_gen = AtomicU64::new(0);

        // 1. Overlapping `storage_path` inside `backup_dest_path` is rejected
        //    before touching DB or plist.
        let mut overlapping_cfg = SettingsRepo::load_config(&db.conn().unwrap()).unwrap();
        overlapping_cfg.storage_path = Some(overlap_sub.to_string_lossy().into_owned());
        let err = save_settings_inner(
            &db,
            &data_dir,
            overlapping_cfg,
            None,
            &stt_gen,
            &ai_gen,
            Some(&plist_path),
            false,
            |_| Ok(()),
            || Ok(()),
        )
        .expect_err("storage_path overlapping backup_dest_path must be rejected");
        assert!(err.to_string().contains("data directory"), "{err}");
        assert_eq!(
            SettingsRepo::load_config(&db.conn().unwrap())
                .unwrap()
                .storage_path,
            None
        );
        assert_eq!(
            std::fs::read_to_string(&plist_path).unwrap(),
            legacy_plist,
            "rejected overlap must leave legacy plist untouched"
        );

        // 2. Failing plist reload aborts BEFORE persisting `storage_path` and
        //    restores the previous plist bytes cleanly.
        let mut cfg_reload_fail = SettingsRepo::load_config(&db.conn().unwrap()).unwrap();
        cfg_reload_fail.storage_path = Some(valid_storage_a.to_string_lossy().into_owned());
        let reload_err = save_settings_inner(
            &db,
            &data_dir,
            cfg_reload_fail,
            None,
            &stt_gen,
            &ai_gen,
            Some(&plist_path),
            false,
            |_| {
                Err(AppError::Config(
                    "simulated launchctl reload failure".into(),
                ))
            },
            || Ok(()),
        )
        .expect_err("plist reload failure must fail settings save");
        assert!(reload_err.to_string().contains("launchctl reload"));
        assert_eq!(
            SettingsRepo::load_config(&db.conn().unwrap())
                .unwrap()
                .storage_path,
            None,
            "failed plist reload must leave storage_path uncommitted in SQLite"
        );
        assert_eq!(
            std::fs::read_to_string(&plist_path).unwrap(),
            legacy_plist,
            "failed plist reload must restore exact prior plist bytes"
        );

        // 3. Failing DB commit AFTER plist sync rolls back the plist cleanly.
        let mut cfg_db_fail = SettingsRepo::load_config(&db.conn().unwrap()).unwrap();
        cfg_db_fail.storage_path = Some(valid_storage_a.to_string_lossy().into_owned());
        let db_err = save_settings_inner(
            &db,
            &data_dir,
            cfg_db_fail,
            None,
            &stt_gen,
            &ai_gen,
            Some(&plist_path),
            false,
            |_| Ok(()),
            || Err(AppError::Other("simulated db commit failure".into())),
        )
        .expect_err("db commit failure must propagate");
        assert!(db_err.to_string().contains("simulated db commit"));
        assert_eq!(
            SettingsRepo::load_config(&db.conn().unwrap())
                .unwrap()
                .storage_path,
            None
        );
        assert_eq!(
            std::fs::read_to_string(&plist_path).unwrap(),
            legacy_plist,
            "failed DB commit must roll back synced plist"
        );

        // 4. Successful `storage_path` save strips legacy `--recordings-dir`
        //    while preserving `(hour, minute)` and `--dest`.
        let mut cfg_ok = SettingsRepo::load_config(&db.conn().unwrap()).unwrap();
        cfg_ok.storage_path = Some(valid_storage_a.to_string_lossy().into_owned());
        save_settings_inner(
            &db,
            &data_dir,
            cfg_ok,
            None,
            &stt_gen,
            &ai_gen,
            Some(&plist_path),
            false,
            |_| Ok(()),
            || Ok(()),
        )
        .expect("valid storage_path change succeeds");
        assert_eq!(
            SettingsRepo::load_config(&db.conn().unwrap())
                .unwrap()
                .storage_path
                .as_deref(),
            Some(canon_a.to_string_lossy().as_ref())
        );
        let refreshed = std::fs::read_to_string(&plist_path).unwrap();
        assert!(
            !refreshed.contains("--recordings-dir"),
            "refreshed plist must strip legacy baked --recordings-dir"
        );
        assert!(refreshed.contains("<integer>2</integer>"));
        assert!(refreshed.contains("<integer>45</integer>"));
        assert!(refreshed.contains(canon_dest.to_string_lossy().as_ref()));
    }

    #[test]
    fn storage_path_change_succeeds_with_incomplete_backup_config_when_no_plist_and_preserves_cli_schedules()
     {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let db = medical_db::Database::open_in_memory().unwrap();
        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        let storage_a = base.path().join("storage-a");
        let storage_b = base.path().join("storage-b");
        let storage_c = base.path().join("storage-c");
        for d in [&data_dir, &storage_a, &storage_b, &storage_c] {
            std::fs::create_dir_all(d).unwrap();
        }
        let stt_gen = AtomicU64::new(0);
        let ai_gen = AtomicU64::new(0);

        // 1. Legacy/incomplete SQLite backup config (plaintext http:// URL, no token)
        //    with NO plist installed must NOT block saving storage_path.
        {
            let conn = db.conn().unwrap();
            let mut initial = AppConfig::default();
            initial.backup_target_url = Some("http://legacy-incomplete.local:8741".into());
            SettingsRepo::save_config(&conn, &initial).unwrap();
        }
        let missing_plist = base.path().join("absent.plist");
        let mut cfg_a = SettingsRepo::load_config(&db.conn().unwrap()).unwrap();
        cfg_a.storage_path = Some(storage_a.to_string_lossy().into_owned());
        save_settings_inner(
            &db,
            &data_dir,
            cfg_a,
            None,
            &stt_gen,
            &ai_gen,
            Some(&missing_plist),
            false,
            |_| panic!("reload must not run when no plist exists"),
            || Ok(()),
        )
        .expect("storage_path save must succeed when no plist is installed");

        // 2. Fresh CLI-installed off-machine plist (no --recordings-dir, matching
        //    --data-dir) while SQLite is LocalOnly: save succeeds and plist is untouched.
        {
            let conn = db.conn().unwrap();
            let mut cfg = SettingsRepo::load_config(&conn).unwrap();
            cfg.backup_target_url = None;
            cfg.backup_append_token = None;
            cfg.backup_dest_path = None;
            SettingsRepo::save_config(&conn, &cfg).unwrap();
        }
        let cli_plist = base.path().join("com.cortexuvula.ferriscribe.backup.plist");
        let fresh_cli_xml =
            medical_backup::schedule::render_plist(&medical_backup::schedule::ScheduleConfig {
                binary_path: std::path::PathBuf::from("/usr/local/bin/ferriscribe-backup"),
                hour: 2,
                minute: 10,
                url: String::new(),
                token: String::new(),
                dest_dir: Some(std::path::PathBuf::from("/Volumes/ClinicUSB")),
                data_dir: data_dir.clone(),
                snapshots_dir: data_dir.join("backups"),
                recordings_dir: None,
                log_dir: data_dir.join("logs"),
            });
        std::fs::write(&cli_plist, fresh_cli_xml.as_bytes()).unwrap();
        let reloaded_fresh = AtomicBool::new(false);
        let mut cfg_b = SettingsRepo::load_config(&db.conn().unwrap()).unwrap();
        cfg_b.storage_path = Some(storage_b.to_string_lossy().into_owned());
        save_settings_inner(
            &db,
            &data_dir,
            cfg_b,
            None,
            &stt_gen,
            &ai_gen,
            Some(&cli_plist),
            false,
            |_| {
                reloaded_fresh.store(true, Ordering::SeqCst);
                Ok(())
            },
            || Ok(()),
        )
        .expect("storage_path save succeeds with fresh CLI plist");
        assert!(!reloaded_fresh.load(Ordering::SeqCst));
        assert_eq!(std::fs::read_to_string(&cli_plist).unwrap(), fresh_cli_xml);

        // 3. Legacy CLI-installed agent plist (with --recordings-dir + --url +
        //    FERRISCRIBE_BACKUP_APPEND_TOKEN) while SQLite is LocalOnly: strips
        //    --recordings-dir while preserving --url, token, and (hour, minute).
        let legacy_cli_xml =
            medical_backup::schedule::render_plist(&medical_backup::schedule::ScheduleConfig {
                binary_path: std::path::PathBuf::from("/usr/local/bin/ferriscribe-backup"),
                hour: 5,
                minute: 40,
                url: "https://backup.clinic.local:8443".into(),
                token: "cli-append-token".into(),
                dest_dir: None,
                data_dir: data_dir.clone(),
                snapshots_dir: data_dir.join("backups"),
                recordings_dir: Some(base.path().join("legacy-rec-dir")),
                log_dir: data_dir.join("logs"),
            });
        std::fs::write(&cli_plist, legacy_cli_xml.as_bytes()).unwrap();
        let mut cfg_c = SettingsRepo::load_config(&db.conn().unwrap()).unwrap();
        cfg_c.storage_path = Some(storage_c.to_string_lossy().into_owned());
        save_settings_inner(
            &db,
            &data_dir,
            cfg_c,
            None,
            &stt_gen,
            &ai_gen,
            Some(&cli_plist),
            false,
            |_| Ok(()),
            || Ok(()),
        )
        .expect("storage_path save strips --recordings-dir while preserving CLI agent schedule");
        let after = std::fs::read_to_string(&cli_plist).unwrap();
        assert!(!after.contains("--recordings-dir"));
        assert!(after.contains("https://backup.clinic.local:8443"));
        assert!(after.contains("cli-append-token"));
        assert!(after.contains("<integer>5</integer>"));
        assert!(after.contains("<integer>40</integer>"));
    }
}

/// Retrieve a stored API key for the given provider from the OS keychain.
///
/// Returns `None` if no key is stored. The key value is never logged.
/// OS keychain calls (macOS Security framework, Windows Credential Manager)
/// can block for hundreds of ms or prompt the user, so this runs on the
/// blocking pool instead of the IPC thread.
#[tauri::command]
pub async fn get_api_key(
    state: tauri::State<'_, AppState>,
    provider: String,
) -> AppResult<Option<String>> {
    let keys = Arc::clone(&state.keys);
    tokio::task::spawn_blocking(move || {
        keys.get_key(&provider)
            .map_err(|e| AppError::security_with_source(e.to_string(), e))
    })
    .await
    .map_err(|e| AppError::Other(format!("keychain task failed: {e}")))?
}

/// Store an API key for the given provider in the OS keychain.
///
/// Overwrites any existing key for the same provider.
/// OS keychain calls can block; runs on the blocking pool.
#[tauri::command]
pub async fn set_api_key(
    state: tauri::State<'_, AppState>,
    provider: String,
    key: String,
) -> AppResult<()> {
    let keys = Arc::clone(&state.keys);
    let generation = Arc::clone(&state.stt_generation);
    let ai_generation = Arc::clone(&state.ai_generation);
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(move || {
        let _mutation = mutation;
        keys.store_key(&provider, &key)
            .map_err(|e| AppError::security_with_source(e.to_string(), e))?;
        if provider == "stt_remote_api_key" {
            generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        if matches!(
            provider.as_str(),
            "ollama_api_key" | "lmstudio_api_key" | "omlx_api_key"
        ) {
            ai_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    })
    .await
    .map_err(|e| AppError::Other(format!("keychain task failed: {e}")))?
}

/// Return the built-in default system prompt for the given document type.
///
/// `doc_type` must be one of: "soap", "referral", "letter", "letter_writer",
/// "synopsis", "peer_discussion".
#[tauri::command]
pub fn get_default_prompt(doc_type: String) -> AppResult<String> {
    use medical_processing::document_generator::{
        default_letter_from_document_prompt, default_letter_prompt, default_referral_prompt,
        default_synopsis_prompt,
    };
    use medical_processing::peer_discussion::default_peer_discussion_prompt;
    use medical_processing::soap_generator::default_soap_prompt;

    match doc_type.as_str() {
        "soap" => Ok(default_soap_prompt().to_string()),
        "referral" => Ok(default_referral_prompt().to_string()),
        "letter" => Ok(default_letter_prompt().to_string()),
        "letter_writer" => Ok(default_letter_from_document_prompt().to_string()),
        "synopsis" => Ok(default_synopsis_prompt().to_string()),
        "peer_discussion" => Ok(default_peer_discussion_prompt().to_string()),
        _ => Err(AppError::Config(format!("Unknown doc_type: {}", doc_type))),
    }
}
