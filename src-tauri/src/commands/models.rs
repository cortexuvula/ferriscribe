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
    let data_dir = state.data_dir.clone();

    if stt_models::COHERE_MODEL_IDS.contains(&model_id.as_str())
        || model_id == stt_models::COHERE_RUNTIME_ID
    {
        return delete_cohere_model(&state, &model_id).await;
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
    if config.cohere_server_binary.is_some()
        && (id == stt_models::COHERE_RUNTIME_ID
            || config
                .whisper_model_path
                .file_name()
                .and_then(|s| s.to_str())
                == Some(id))
    {
        return Err(AppError::stt_provider(
            "Cannot mutate the active Office Sharing Cohere model/runtime; stop sharing or switch its model first",
        ));
    }
    Ok(())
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
