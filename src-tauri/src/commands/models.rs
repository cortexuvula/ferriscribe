//! Tauri commands for model management: list, download, delete.

use serde::Serialize;
use tauri::Emitter;

use medical_core::error::{AppError, AppResult};
use medical_stt_providers::models as stt_models;

use crate::state::AppState;

#[derive(Debug, Clone, Serialize)]
struct ModelDownloadProgress {
    model_id: String,
    downloaded_bytes: u64,
    total_bytes: u64,
}

/// List all available whisper models with download status.
#[tauri::command]
pub async fn list_whisper_models(
    state: tauri::State<'_, AppState>,
) -> AppResult<Vec<stt_models::ModelInfo>> {
    Ok(stt_models::available_whisper_models(&state.data_dir))
}

#[tauri::command]
pub async fn list_cohere_models(
    state: tauri::State<'_, AppState>,
) -> AppResult<Vec<stt_models::ModelInfo>> {
    let data_dir = state.data_dir.clone();
    let mut models =
        tokio::task::spawn_blocking(move || stt_models::available_cohere_models(&data_dir))
            .await
            .map_err(crate::commands::join_err)?;
    models.push(
        stt_models::cohere_runtime_info(&state.data_dir)
            .map_err(|e| AppError::stt_provider(e.to_string()))?,
    );
    Ok(models)
}

/// List all available pyannote diarization models with download status.
#[tauri::command]
pub async fn list_pyannote_models(
    state: tauri::State<'_, AppState>,
) -> AppResult<Vec<stt_models::ModelInfo>> {
    Ok(stt_models::available_pyannote_models(&state.data_dir))
}

/// Download a model by ID (whisper or pyannote).
///
/// Emits `model-download-progress` events with `{ model_id, downloaded_bytes, total_bytes }`.
#[tauri::command]
pub async fn download_model(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    model_id: String,
) -> AppResult<()> {
    let data_dir = state.data_dir.clone();

    if stt_models::COHERE_MODEL_IDS.contains(&model_id.as_str())
        || model_id == stt_models::COHERE_RUNTIME_ID
    {
        let owner = app.clone();
        let id = model_id.clone();
        // The owning task keeps lifecycle/inference guards through publication
        // even when the IPC caller disconnects while extraction is blocking.
        tokio::spawn(async move {
            use tauri::Manager;
            let state = owner.state::<AppState>();
            let _lifecycle = state.sharing_lifecycle.lock().await;
            if let Some(service) = state.sharing.read().await.as_ref() {
                ensure_sharing_cohere_mutation_allowed(service.config(), &id)?;
            }
            let mid = id.clone();
            let emitter = owner.clone();
            stt_models::download_cohere(&state.data_dir, &id, move |downloaded, total| {
                let _ = emitter.emit(
                    "model-download-progress",
                    ModelDownloadProgress {
                        model_id: mid.clone(),
                        downloaded_bytes: downloaded,
                        total_bytes: total,
                    },
                );
            })
            .await
            .map_err(|_| AppError::stt_provider("Cohere download/verification failed"))
        })
        .await
        .map_err(crate::commands::join_err)??;
    } else {
        // Search both whisper and pyannote model lists
        let all_whisper = stt_models::available_whisper_models(&data_dir);
        let all_pyannote = stt_models::available_pyannote_models(&data_dir);

        let (model, dest_path) = if let Some(m) = all_whisper.iter().find(|m| m.id == model_id) {
            let path = stt_models::whisper_model_path(&data_dir, &m.filename);
            (m.clone(), path)
        } else if let Some(m) = all_pyannote.iter().find(|m| m.id == model_id) {
            let path = stt_models::pyannote_model_path(&data_dir, &m.filename);
            (m.clone(), path)
        } else {
            return Err(AppError::stt_provider(format!(
                "Unknown model ID: {model_id}"
            )));
        };

        if dest_path.exists() {
            return Ok(()); // Already downloaded
        }

        let mid = model_id.clone();
        let app_clone = app.clone();

        stt_models::download_model(&model.download_url, &dest_path, move |downloaded, total| {
            let _ = app_clone.emit(
                "model-download-progress",
                ModelDownloadProgress {
                    model_id: mid.clone(),
                    downloaded_bytes: downloaded,
                    total_bytes: total,
                },
            );
        })
        .await
        .map_err(|e| AppError::stt_provider_with_source(e.to_string(), e))?;
    }

    crate::commands::providers::rebuild_stt_after_download(&state).await?;

    Ok(())
}

/// Delete a downloaded model to reclaim disk space.
#[tauri::command]
pub async fn delete_model(state: tauri::State<'_, AppState>, model_id: String) -> AppResult<()> {
    delete_local_model(&state, &model_id).await
}

/// Testable core of [`delete_model`]: takes `&AppState` directly, the same
/// shape as [`delete_cohere_model`].
pub(crate) async fn delete_local_model(state: &AppState, model_id: &str) -> AppResult<()> {
    let data_dir = state.data_dir.clone();

    if stt_models::COHERE_MODEL_IDS.contains(&model_id) || model_id == stt_models::COHERE_RUNTIME_ID
    {
        return delete_cohere_model(state, model_id).await;
    }

    // Search both whisper and pyannote model lists
    let all_whisper = stt_models::available_whisper_models(&data_dir);
    let all_pyannote = stt_models::available_pyannote_models(&data_dir);

    let path = if let Some(m) = all_whisper.iter().find(|m| m.id == model_id) {
        stt_models::whisper_model_path(&data_dir, &m.filename)
    } else if let Some(m) = all_pyannote.iter().find(|m| m.id == model_id) {
        stt_models::pyannote_model_path(&data_dir, &m.filename)
    } else {
        return Err(AppError::stt_provider(format!(
            "Unknown model ID: {model_id}"
        )));
    };

    // Serialized against the WHOLE sharing start/stop/restart, not just a
    // glance at the service slot: during a start the slot is still empty
    // while the server is already bound to the model it is about to serve.
    let _lifecycle = state.sharing_lifecycle.lock().await;
    if let Some(service) = state.sharing.read().await.as_ref()
        && served_whisper_model(service.config()) == Some(path.clone())
    {
        return Err(AppError::stt_provider(
            "Cannot delete the Whisper model Office Sharing is serving; stop sharing first",
        ));
    }

    stt_models::delete_model(&path)
        .await
        .map_err(|e| AppError::stt_provider_with_source(e.to_string(), e))?;

    Ok(())
}

pub(crate) async fn delete_cohere_model(state: &AppState, model_id: &str) -> AppResult<()> {
    let _lifecycle = state.sharing_lifecycle.lock().await;
    stt_models::delete_cohere(&state.data_dir, model_id, || async {
        if let Some(service) = state.sharing.read().await.as_ref() {
            ensure_sharing_cohere_mutation_allowed(service.config(), model_id).map_err(|_| {
                medical_stt_providers::SttError::ModelDownload(
                    "Cannot mutate active Office Sharing Cohere resources".into(),
                )
            })?;
        }
        let config = crate::commands::load_app_config(&state.db, "Cohere model deletion")
            .await
            .map_err(|e| medical_stt_providers::SttError::ModelDownload(e.to_string()))?;
        ensure_cohere_delete_allowed(&config, model_id)
            .map_err(|e| medical_stt_providers::SttError::ModelDownload(e.to_string()))
    })
    .await
    .map_err(|e| AppError::stt_provider(e.to_string()))
}

fn ensure_sharing_cohere_mutation_allowed(
    config: &medical_sharing::SharingConfig,
    id: &str,
) -> AppResult<()> {
    let Some(model) = served_cohere_model(config) else {
        return Ok(());
    };
    if id == stt_models::COHERE_RUNTIME_ID || model == id {
        return Err(AppError::stt_provider(
            "Cannot mutate the active Office Sharing Cohere model/runtime; stop sharing or switch its model first",
        ));
    }
    Ok(())
}

/// The Cohere model an office server serves — its own engine's, or the one
/// it serves lazily to paired clients. `None` when it serves no Cohere.
fn served_cohere_model(config: &medical_sharing::SharingConfig) -> Option<&str> {
    let model = match (&config.cohere_server_binary, &config.secondary_engine) {
        (Some(_), _) => &config.whisper_model_path,
        (None, Some(medical_sharing::SecondaryEngine::Cohere { model_path, .. })) => model_path,
        (None, _) => return None,
    };
    model.file_name().and_then(|name| name.to_str())
}

/// The Whisper model an office server serves, if any — as the host's own
/// engine or as the lazy secondary.
fn served_whisper_model(config: &medical_sharing::SharingConfig) -> Option<std::path::PathBuf> {
    match (&config.cohere_server_binary, &config.secondary_engine) {
        (None, _) => Some(config.whisper_model_path.clone()),
        (Some(_), Some(medical_sharing::SecondaryEngine::Whisper { model_path })) => {
            Some(model_path.clone())
        }
        (Some(_), _) => None,
    }
}

fn ensure_cohere_delete_allowed(
    config: &medical_core::types::settings::AppConfig,
    id: &str,
) -> AppResult<()> {
    use medical_core::types::settings::{LocalSttEngine, SttMode};
    if config.stt_mode == SttMode::Local
        && config.local_stt_engine == LocalSttEngine::Cohere
        && (id == config.cohere_model || id == stt_models::COHERE_RUNTIME_ID)
    {
        return Err(AppError::stt_provider(
            "Cannot delete the active Cohere model or required runtime; switch engines or models first",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod cohere_delete_tests {
    use super::*;
    use medical_core::types::settings::{AppConfig, LocalSttEngine, SttMode};
    #[tokio::test]
    async fn office_cohere_resources_are_protected_independently_of_own_stt_mode() {
        for mode in [SttMode::Local, SttMode::Remote] {
            let dir = tempfile::tempdir().unwrap();
            let config = AppConfig {
                stt_mode: mode,
                ..Default::default()
            };
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    config,
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            let model = stt_models::COHERE_MODEL_IDS[0];
            let path = stt_models::cohere_model_path(dir.path(), model).unwrap();
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("sentinel"), b"synthetic").unwrap();
            let sharing = medical_sharing::SharingConfig {
                token_store_path: dir.path().join("tokens.db"),
                token_store_key: [7; 32],
                cohere_server_binary: Some((dir.path().join("server"), 1, "synthetic".into())),
                whisper_model_path: path.clone(),
                ..Default::default()
            };
            *state.sharing.write().await = Some(std::sync::Arc::new(
                medical_sharing::SharingService::new(sharing.clone()).unwrap(),
            ));
            assert!(delete_cohere_model(&state, model).await.is_err());
            assert!(
                delete_cohere_model(&state, stt_models::COHERE_RUNTIME_ID)
                    .await
                    .is_err()
            );
            assert!(path.join("sentinel").exists());
            let mut switched = sharing;
            switched.whisper_model_path =
                stt_models::cohere_model_path(dir.path(), stt_models::COHERE_MODEL_IDS[1]).unwrap();
            *state.sharing.write().await = Some(std::sync::Arc::new(
                medical_sharing::SharingService::new(switched).unwrap(),
            ));
            delete_cohere_model(&state, model).await.unwrap();
            assert!(!path.exists());
            assert!(
                delete_cohere_model(&state, stt_models::COHERE_RUNTIME_ID)
                    .await
                    .is_err()
            );
        }
    }

    /// SC-3: a lazily served secondary engine is as off-limits as the
    /// primary — a deleted model or runtime would break the next client
    /// that asks for it. The host's own Whisper model is protected too.
    #[tokio::test]
    async fn a_lazily_served_secondary_engine_keeps_its_model_and_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();
        let whisper_model = stt_models::whisper_model_path(
            dir.path(),
            stt_models::whisper_model_filename("large-v3-turbo").unwrap(),
        );
        std::fs::create_dir_all(whisper_model.parent().unwrap()).unwrap();
        std::fs::write(&whisper_model, b"synthetic").unwrap();
        let cohere_model =
            stt_models::cohere_model_path(dir.path(), stt_models::COHERE_MODEL_IDS[0]).unwrap();
        std::fs::create_dir_all(&cohere_model).unwrap();
        std::fs::write(cohere_model.join("sentinel"), b"synthetic").unwrap();
        let sharing = medical_sharing::SharingConfig {
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [7; 32],
            // Whisper is the host's own engine; Cohere is served lazily.
            whisper_model_path: whisper_model.clone(),
            secondary_engine: Some(medical_sharing::SecondaryEngine::Cohere {
                server: (dir.path().join("transcribe-server"), 1, "synthetic".into()),
                model_path: cohere_model.clone(),
            }),
            ..Default::default()
        };
        *state.sharing.write().await = Some(std::sync::Arc::new(
            medical_sharing::SharingService::new(sharing).unwrap(),
        ));

        assert!(
            delete_cohere_model(&state, stt_models::COHERE_MODEL_IDS[0])
                .await
                .is_err()
        );
        assert!(
            delete_cohere_model(&state, stt_models::COHERE_RUNTIME_ID)
                .await
                .is_err()
        );
        assert!(cohere_model.join("sentinel").exists());
        // A model the server does not serve stays deletable.
        delete_cohere_model(&state, stt_models::COHERE_MODEL_IDS[1])
            .await
            .unwrap();
        // The host's own engine keeps its model for the same reason.
        assert!(delete_local_model(&state, "large-v3-turbo").await.is_err());
        assert!(whisper_model.exists());
        // Sharing stopped: nothing is served, so the model is the host's to delete.
        *state.sharing.write().await = None;
        delete_local_model(&state, "large-v3-turbo").await.unwrap();
        assert!(!whisper_model.exists());
    }

    /// With Cohere as the host's engine, the Whisper model clients can ask
    /// for is the secondary — and just as protected.
    #[tokio::test]
    async fn a_lazy_whisper_secondary_keeps_its_model_file() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();
        let whisper_model = stt_models::whisper_model_path(
            dir.path(),
            stt_models::whisper_model_filename("large-v3-turbo").unwrap(),
        );
        std::fs::create_dir_all(whisper_model.parent().unwrap()).unwrap();
        std::fs::write(&whisper_model, b"synthetic").unwrap();
        let sharing = medical_sharing::SharingConfig {
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [7; 32],
            cohere_server_binary: Some((dir.path().join("server"), 1, "synthetic".into())),
            whisper_model_path: dir.path().join("cohere-transcribe-2.0"),
            secondary_engine: Some(medical_sharing::SecondaryEngine::Whisper {
                model_path: whisper_model.clone(),
            }),
            ..Default::default()
        };
        *state.sharing.write().await = Some(std::sync::Arc::new(
            medical_sharing::SharingService::new(sharing).unwrap(),
        ));

        assert!(delete_local_model(&state, "large-v3-turbo").await.is_err());
        assert!(whisper_model.exists());
        // A Whisper model the server does not serve stays deletable.
        let other_model = whisper_model.with_file_name("ggml-base.bin");
        std::fs::write(&other_model, b"synthetic").unwrap();
        delete_local_model(&state, "base").await.unwrap();
        assert!(!other_model.exists());
        assert!(whisper_model.exists());
    }

    /// Deleting a Whisper model is serialized against the WHOLE sharing
    /// start/stop/restart — for the host's own model AND the lazily served
    /// secondary's. During a start the service slot is still empty, so a
    /// guard that only read the slot would let the model the server is about
    /// to serve be deleted from under it.
    #[tokio::test]
    async fn whisper_model_deletion_waits_for_sharing_to_settle() {
        for serving in ["primary", "secondary"] {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    AppConfig::default(),
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            let whisper_model = stt_models::whisper_model_path(
                dir.path(),
                stt_models::whisper_model_filename("large-v3-turbo").unwrap(),
            );
            std::fs::create_dir_all(whisper_model.parent().unwrap()).unwrap();
            std::fs::write(&whisper_model, b"synthetic").unwrap();
            let sharing = medical_sharing::SharingConfig {
                token_store_path: dir.path().join("tokens.db"),
                token_store_key: [7; 32],
                whisper_model_path: whisper_model.clone(),
                ..Default::default()
            };
            // The same model as the LAZY secondary of a Cohere host.
            let sharing = if serving == "secondary" {
                medical_sharing::SharingConfig {
                    cohere_server_binary: Some((dir.path().join("server"), 1, "synthetic".into())),
                    whisper_model_path: dir.path().join("cohere-transcribe-2.0"),
                    secondary_engine: Some(medical_sharing::SecondaryEngine::Whisper {
                        model_path: whisper_model.clone(),
                    }),
                    ..sharing
                }
            } else {
                sharing
            };

            // A sharing start holds the lifecycle lock with the slot still empty.
            let starting = state.sharing_lifecycle.lock().await;
            let deletion = delete_local_model(&state, "large-v3-turbo");
            tokio::pin!(deletion);
            tokio::select! {
                outcome = &mut deletion => {
                    panic!("{serving}: deletion ran while a sharing start was in flight: {outcome:?}")
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(300)) => {}
            }

            // The start completes: a server that serves this model is installed.
            *state.sharing.write().await = Some(std::sync::Arc::new(
                medical_sharing::SharingService::new(sharing).unwrap(),
            ));
            drop(starting);

            assert!(
                deletion.await.is_err(),
                "{serving}: a model the running server serves must be refused"
            );
            assert!(
                whisper_model.exists(),
                "{serving}: the model file must survive"
            );
        }
    }

    #[test]
    fn active_cohere_model_and_runtime_are_protected_until_switched_away() {
        let mut config = AppConfig {
            local_stt_engine: LocalSttEngine::Cohere,
            ..AppConfig::default()
        };
        for id in [config.cohere_model.as_str(), stt_models::COHERE_RUNTIME_ID] {
            assert!(ensure_cohere_delete_allowed(&config, id).is_err());
        }
        assert!(ensure_cohere_delete_allowed(&config, "cohere-transcribe-2.0-nano").is_ok());
        config.stt_mode = SttMode::Remote;
        assert!(ensure_cohere_delete_allowed(&config, stt_models::COHERE_RUNTIME_ID).is_ok());
        config.stt_mode = SttMode::Local;
        config.local_stt_engine = LocalSttEngine::Whisper;
        assert!(ensure_cohere_delete_allowed(&config, stt_models::COHERE_RUNTIME_ID).is_ok());
        assert!(ensure_cohere_delete_allowed(&config, &config.cohere_model).is_ok());
    }
}
