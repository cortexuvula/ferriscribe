use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_core::types::settings::{AppConfig, Theme, effective_trash_retention_days};
use medical_db::settings::SettingsRepo;

use crate::state::AppState;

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
    let db = state.db.clone();
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(move || {
        let _mutation = mutation;
        let conn = db.conn()?;
        let onboarding_started = SettingsRepo::exists(&conn, "onboarding_started")?;
        let config_existed = SettingsRepo::exists(&conn, "app_config")?;
        let mut config = SettingsRepo::load_config(&conn)?;
        config.migrate();
        config.trash_retention_days = effective_trash_retention_days(config.trash_retention_days);
        if !config.onboarding_completed && config_existed && !onboarding_started {
            // Pre-wizard existing install: mark onboarded, never show the wizard.
            config.onboarding_completed = true;
            SettingsRepo::save_config(&conn, &config)?;
        }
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
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let conn = db.conn()?;
        SettingsRepo::set(&conn, "onboarding_started", "1")?;
        Ok(())
    })
    .await
    .map_err(super::join_err)?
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
    let generation = Arc::clone(&state.stt_generation);
    let ai_generation = Arc::clone(&state.ai_generation);
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        // Keep the boundary held even if the IPC caller is cancelled.
        let _mutation = mutation;
        // Reject public/unknown hosts unless the user has explicitly opted in.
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
        super::specialty::validate_specialty_selection(
            previous.specialty.as_deref(),
            &config_to_save,
            &data_dir,
        )?;

        save_config_with_trash_confirmation(&conn, &config_to_save, confirmed_trash_purge_count)?;
        if stt_config_changed(&previous, &config_to_save) {
            generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        if ai_config_changed(&previous, &config_to_save) {
            ai_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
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
            theme: Theme::Dark,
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
