//! Tauri commands for model management: list, download, cancel, delete.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tauri::Emitter;
use tokio_util::sync::CancellationToken;

use medical_core::error::{AppError, AppResult};
use medical_stt_providers::models as stt_models;

use crate::state::AppState;

/// Per-model in-flight download registry. Enforces at most one concurrent
/// download per `model_id` and exposes a `CancellationToken` so the UI can
/// abort an in-progress download cleanly via [`cancel_model_download`].
#[derive(Default)]
pub(crate) struct ModelDownloadRegistry {
    active: Mutex<HashMap<String, CancellationToken>>,
}

pub(crate) struct DownloadSlotGuard<'a> {
    registry: &'a ModelDownloadRegistry,
    model_id: String,
    token: CancellationToken,
}

impl DownloadSlotGuard<'_> {
    pub(crate) fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for DownloadSlotGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.registry.active.lock() {
            map.remove(&self.model_id);
        }
    }
}

/// Owned `'static` variant of [`DownloadSlotGuard`] that moves into spawned
/// download tasks so caller disconnect / future cancellation cannot release
/// the slot prematurely while the background task is still running.
pub(crate) struct OwnedDownloadSlotGuard {
    registry: Arc<ModelDownloadRegistry>,
    model_id: String,
    token: CancellationToken,
}

impl OwnedDownloadSlotGuard {
    pub(crate) fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for OwnedDownloadSlotGuard {
    fn drop(&mut self) {
        match self.registry.active.lock() {
            Ok(mut map) => {
                map.remove(&self.model_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(&self.model_id);
            }
        }
    }
}

impl ModelDownloadRegistry {
    pub(crate) fn try_acquire(&self, model_id: &str) -> AppResult<DownloadSlotGuard<'_>> {
        let token = self.insert_slot(model_id)?;
        Ok(DownloadSlotGuard {
            registry: self,
            model_id: model_id.to_string(),
            token,
        })
    }

    pub(crate) fn try_acquire_owned(
        self: &Arc<Self>,
        model_id: &str,
    ) -> AppResult<OwnedDownloadSlotGuard> {
        let token = self.insert_slot(model_id)?;
        Ok(OwnedDownloadSlotGuard {
            registry: Arc::clone(self),
            model_id: model_id.to_string(),
            token,
        })
    }

    fn insert_slot(&self, model_id: &str) -> AppResult<CancellationToken> {
        let mut map = self
            .active
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("model downloads: {e}")))?;
        if map.contains_key(model_id) {
            return Err(AppError::InvalidInput(format!(
                "Model '{model_id}' is already downloading"
            )));
        }
        let token = CancellationToken::new();
        map.insert(model_id.to_string(), token.clone());
        Ok(token)
    }

    pub(crate) fn cancel(&self, model_id: &str) -> AppResult<bool> {
        let map = self
            .active
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("model downloads: {e}")))?;
        if let Some(token) = map.get(model_id) {
            token.cancel();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Cancel every in-flight model download (used by coordinated quit/restart
    /// so active downloads abort cleanly instead of starving shutdown).
    pub(crate) fn cancel_all(&self) -> usize {
        let map = self.active.lock().unwrap_or_else(|e| {
            tracing::warn!(
                poisoned = true,
                "model download cancel registry poisoned; recovering"
            );
            e.into_inner()
        });
        let mut count = 0;
        for token in map.values() {
            if !token.is_cancelled() {
                token.cancel();
                count += 1;
            }
        }
        count
    }
}

pub(crate) fn model_download_registry() -> &'static Arc<ModelDownloadRegistry> {
    static REGISTRY: OnceLock<Arc<ModelDownloadRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Arc::new(ModelDownloadRegistry::default()))
}

/// Cancel every active model download registered in the process-wide registry.
pub(crate) fn cancel_all_model_downloads() -> usize {
    model_download_registry().cancel_all()
}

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
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || stt_models::available_whisper_models(&data_dir))
        .await
        .map_err(crate::commands::join_err)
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

/// Diarization / downloadable model entry returned to the Settings UI.
///
/// Flattens [`stt_models::ModelInfo`] and adds an optional `category` tag
/// (e.g. `"pyannote"` or `"pyannote-community1"`) matching the frontend's
/// `DownloadableModel` interface (`src/lib/api/models.ts`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadableModel {
    #[serde(flatten)]
    pub info: stt_models::ModelInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// Pure testable helper that lists both legacy Pyannote 3.0 models
/// (`category: "pyannote"`) and `pyannote/community-1` models
/// (`category: "pyannote-community1"`).
pub(crate) fn list_diarization_models_in_dir(data_dir: &Path) -> Vec<DownloadableModel> {
    let mut out: Vec<DownloadableModel> = stt_models::available_pyannote_models(data_dir)
        .into_iter()
        .map(|info| DownloadableModel {
            info,
            category: Some("pyannote".to_string()),
        })
        .collect();
    out.extend(
        stt_models::list_community1_models(data_dir)
            .into_iter()
            .map(|info| DownloadableModel {
                info,
                category: Some("pyannote-community1".to_string()),
            }),
    );
    out
}

/// List all available pyannote diarization models (legacy Pyannote 3.0 and
/// `pyannote/community-1`) with download status and category metadata.
#[tauri::command]
pub async fn list_pyannote_models(
    state: tauri::State<'_, AppState>,
) -> AppResult<Vec<DownloadableModel>> {
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || list_diarization_models_in_dir(&data_dir))
        .await
        .map_err(crate::commands::join_err)
}

/// Cancel an in-progress model download by ID.
///
/// Returns `true` if an active download for `model_id` was found and signalled
/// to cancel, or `false` if no download for that model was running.
#[tauri::command]
pub async fn cancel_model_download(model_id: String) -> AppResult<bool> {
    model_download_registry().cancel(&model_id)
}

/// Testable core for Whisper/Pyannote downloads with per-model concurrency
/// locking, non-zero existing-file check, and cancellation support.
pub(crate) async fn download_file_model_with_registry<F>(
    registry: &ModelDownloadRegistry,
    model_id: &str,
    download_url: &str,
    dest_path: &Path,
    on_progress: F,
) -> AppResult<()>
where
    F: Fn(u64, u64) + Send + 'static,
{
    let slot = registry.try_acquire(model_id)?;

    if stt_models::is_downloaded_file(dest_path) {
        return Ok(());
    }

    stt_models::download_model_cancellable(download_url, dest_path, Some(slot.token()), on_progress)
        .await
        .map_err(|e| match e {
            medical_stt_providers::SttError::Cancelled => AppError::Cancelled,
            other => AppError::stt_provider_with_source(other.to_string(), other),
        })
}

/// Testable core for `pyannote/community-1` downloads with per-model
/// concurrency locking, verified-artifact short-circuit, SHA-256 verification,
/// and cooperative cancellation.
pub(crate) async fn download_community1_model_with_registry<F>(
    registry: &ModelDownloadRegistry,
    data_dir: &Path,
    model_id: &str,
    on_progress: F,
) -> AppResult<()>
where
    F: Fn(u64, u64) + Send + 'static,
{
    let entry = stt_models::community1_catalog_entry(model_id).ok_or_else(|| {
        AppError::stt_provider(format!("Unknown community-1 model ID: {model_id}"))
    })?;
    let slot = registry.try_acquire(model_id)?;

    let dest_path = stt_models::community1_model_path(data_dir, entry.filename);
    let expected_size = entry.size_bytes;
    let expected_sha256 = entry.sha256;
    let verify_path = dest_path.clone();
    let already_verified = tokio::task::spawn_blocking(move || {
        medical_core::net::verified_file(&verify_path, expected_size, expected_sha256)
    })
    .await
    .unwrap_or(false);
    if already_verified {
        return Ok(());
    }

    stt_models::download_community1_model_cancellable(
        data_dir,
        model_id,
        Some(slot.token()),
        on_progress,
    )
    .await
    .map(|_| ())
    .map_err(|e| match e {
        medical_stt_providers::SttError::Cancelled => AppError::Cancelled,
        other => AppError::stt_provider_with_source(other.to_string(), other),
    })
}

/// Download a model by ID (whisper, pyannote, community-1, or cohere).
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
        let slot = model_download_registry().try_acquire_owned(&model_id)?;
        let owner = app.clone();
        let id = model_id.clone();
        // Move the owned slot guard into the spawned task so caller
        // disconnect cannot release the slot while download/extraction is
        // still running. Hold `sharing_lifecycle` ONLY for the brief
        // pre-check — never across multi-minute HTTP download/extraction
        // (which previously starved Quit/Close/Restart's `stop_sharing_inner`).
        // `download_cohere_cancellable` already serializes its final atomic
        // rename + receipt publish under `COHERE_LOCK.write()`.
        tokio::spawn(async move {
            use tauri::Manager;
            let _slot = slot;
            let cancel = _slot.token();
            let state = owner.state::<AppState>();
            check_cohere_download_allowed_under_lifecycle(&state, &id).await?;
            let mid = id.clone();
            let emitter = owner.clone();
            stt_models::download_cohere_cancellable(
                &state.data_dir,
                &id,
                Some(cancel),
                move |downloaded, total| {
                    let _ = emitter.emit(
                        "model-download-progress",
                        ModelDownloadProgress {
                            model_id: mid.clone(),
                            downloaded_bytes: downloaded,
                            total_bytes: total,
                        },
                    );
                },
            )
            .await
            .map_err(|e| match e {
                medical_stt_providers::SttError::Cancelled => AppError::Cancelled,
                _ => AppError::stt_provider("Cohere download/verification failed"),
            })
        })
        .await
        .map_err(crate::commands::join_err)??;
    } else if stt_models::community1_catalog_entry(&model_id).is_some() {
        let mid = model_id.clone();
        let app_clone = app.clone();
        download_community1_model_with_registry(
            model_download_registry(),
            &data_dir,
            &model_id,
            move |downloaded, total| {
                let _ = app_clone.emit(
                    "model-download-progress",
                    ModelDownloadProgress {
                        model_id: mid.clone(),
                        downloaded_bytes: downloaded,
                        total_bytes: total,
                    },
                );
            },
        )
        .await?;
    } else {
        // Search both whisper and pyannote model lists
        let lookup_dir = data_dir.clone();
        let lookup_id = model_id.clone();
        let (model, dest_path) = tokio::task::spawn_blocking(move || {
            let all_whisper = stt_models::available_whisper_models(&lookup_dir);
            if let Some(m) = all_whisper.into_iter().find(|m| m.id == lookup_id) {
                let path = stt_models::whisper_model_path(&lookup_dir, &m.filename);
                return Ok((m, path));
            }
            let all_pyannote = stt_models::available_pyannote_models(&lookup_dir);
            if let Some(m) = all_pyannote.into_iter().find(|m| m.id == lookup_id) {
                let path = stt_models::pyannote_model_path(&lookup_dir, &m.filename);
                return Ok((m, path));
            }
            Err(AppError::stt_provider(format!(
                "Unknown model ID: {lookup_id}"
            )))
        })
        .await
        .map_err(crate::commands::join_err)??;

        let mid = model_id.clone();
        let app_clone = app.clone();

        download_file_model_with_registry(
            model_download_registry(),
            &model_id,
            &model.download_url,
            &dest_path,
            move |downloaded, total| {
                let _ = app_clone.emit(
                    "model-download-progress",
                    ModelDownloadProgress {
                        model_id: mid.clone(),
                        downloaded_bytes: downloaded,
                        total_bytes: total,
                    },
                );
            },
        )
        .await?;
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

    let (path, is_whisper) = if let Some(m) = all_whisper.iter().find(|m| m.id == model_id) {
        (stt_models::whisper_model_path(&data_dir, &m.filename), true)
    } else if let Some(m) = all_pyannote.iter().find(|m| m.id == model_id) {
        (
            stt_models::pyannote_model_path(&data_dir, &m.filename),
            false,
        )
    } else if let Some(entry) = stt_models::community1_catalog_entry(model_id) {
        (
            stt_models::community1_model_path(&data_dir, entry.filename),
            false,
        )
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

    // Evict any cached Whisper weights for this deleted model file so RAM is
    // reclaimed immediately and subsequent calls fail cleanly instead of
    // silently transcribing from a deleted file's resident context.
    if is_whisper && let Some(local) = state.local_stt_provider.read().await.clone() {
        let evict_path = path.clone();
        let _ = tokio::task::spawn_blocking(move || local.evict_path(&evict_path)).await;
    }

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

/// Hold `sharing_lifecycle` ONLY for the brief pre-check ensuring Office
/// Sharing is not currently serving `id`, then immediately release the lock
/// before network download/extraction begins.
pub(crate) async fn check_cohere_download_allowed_under_lifecycle(
    state: &AppState,
    id: &str,
) -> AppResult<()> {
    let _lifecycle = state.sharing_lifecycle.lock().await;
    if let Some(service) = state.sharing.read().await.as_ref() {
        ensure_sharing_cohere_mutation_allowed(service.config(), id)?;
    }
    Ok(())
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

    #[tokio::test]
    async fn download_registry_blocks_concurrent_same_id_and_supports_cancel_and_zero_byte_check() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/slow-model.bin"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(vec![42u8; 256])
                    .set_delay(std::time::Duration::from_secs(5)),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/fast-model.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![7u8; 64]))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("models/whisper/ggml-base.bin");
        let registry = std::sync::Arc::new(ModelDownloadRegistry::default());

        // Cancelling an idle model returns Ok(false).
        assert!(!registry.cancel("base").unwrap());

        // Start a slow download in the background.
        let reg1 = std::sync::Arc::clone(&registry);
        let url_slow = format!("{}/slow-model.bin", server.uri());
        let dest1 = dest.clone();
        let handle = tokio::spawn(async move {
            download_file_model_with_registry(&reg1, "base", &url_slow, &dest1, |_, _| {}).await
        });

        // Wait briefly for the slot to be acquired.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Concurrent download of the same model_id must be rejected immediately.
        let dup_err = download_file_model_with_registry(
            &registry,
            "base",
            &format!("{}/fast-model.bin", server.uri()),
            &dest,
            |_, _| {},
        )
        .await
        .expect_err("concurrent same-id download must be rejected");
        assert!(matches!(dup_err, AppError::InvalidInput(_)));

        // Cancel the in-flight download.
        assert!(
            registry.cancel("base").unwrap(),
            "cancel on active download must return true"
        );
        let cancel_err = handle
            .await
            .unwrap()
            .expect_err("cancelled download must return Err");
        assert!(
            matches!(cancel_err, AppError::Cancelled),
            "expected AppError::Cancelled, got {cancel_err:?}"
        );
        assert!(!dest.exists(), "cancelled download must not publish dest");

        // Slot is released after cancellation; a zero-byte file at dest does NOT
        // short-circuit the retry, so the fast download replaces it cleanly.
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"").unwrap();
        download_file_model_with_registry(
            &registry,
            "base",
            &format!("{}/fast-model.bin", server.uri()),
            &dest,
            |_, _| {},
        )
        .await
        .expect("retry after cancel should succeed and replace zero-byte file");
        assert_eq!(std::fs::read(&dest).unwrap(), vec![7u8; 64]);
    }

    #[tokio::test]
    async fn download_registry_cancels_cohere_download_and_releases_slot() {
        let dir = tempfile::tempdir().unwrap();
        let registry = std::sync::Arc::new(ModelDownloadRegistry::default());

        for id in [stt_models::COHERE_RUNTIME_ID, "cohere-transcribe-2.0"] {
            let slot = registry.try_acquire(id).expect("acquire cohere slot");
            // Duplicate concurrent acquire for the same Cohere ID is rejected.
            assert!(registry.try_acquire(id).is_err());

            // Cancel via the registry (mirrors `cancel_model_download`).
            assert!(
                registry.cancel(id).unwrap(),
                "cancel on active Cohere download must return true"
            );

            let token = slot.token();
            let err =
                stt_models::download_cohere_cancellable(dir.path(), id, Some(token), |_, _| {})
                    .await
                    .map_err(|e| match e {
                        medical_stt_providers::SttError::Cancelled => AppError::Cancelled,
                        _ => AppError::stt_provider("Cohere download/verification failed"),
                    })
                    .expect_err("cancelled Cohere download must return AppError::Cancelled");
            assert!(matches!(err, AppError::Cancelled));

            drop(slot);
            // Slot is released after cancellation.
            assert!(!registry.cancel(id).unwrap());
        }
    }

    #[test]
    fn list_diarization_models_includes_pyannote_and_community1_with_categories() {
        let dir = tempfile::tempdir().unwrap();
        let models = list_diarization_models_in_dir(dir.path());

        let legacy: Vec<&DownloadableModel> = models
            .iter()
            .filter(|m| m.category.as_deref() == Some("pyannote"))
            .collect();
        let c1: Vec<&DownloadableModel> = models
            .iter()
            .filter(|m| m.category.as_deref() == Some("pyannote-community1"))
            .collect();

        assert_eq!(legacy.len(), 2, "expected 2 legacy pyannote models");
        assert_eq!(
            c1.len(),
            stt_models::COMMUNITY1_CATALOG.len(),
            "expected all community-1 catalog entries"
        );
        assert!(c1.iter().all(|m| m.info.id.starts_with("community1-")));
        assert!(c1.iter().all(|m| !m.info.downloaded));

        // Verify flat JSON shape expected by frontend `DownloadableModel`.
        let serialized = serde_json::to_value(c1[0]).unwrap();
        assert_eq!(serialized["category"], "pyannote-community1");
        assert_eq!(serialized["id"], c1[0].info.id);
        assert_eq!(serialized["filename"], c1[0].info.filename);
        assert_eq!(serialized["downloaded"], false);
    }

    #[tokio::test]
    async fn delete_local_model_handles_community1_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();

        let entry = &stt_models::COMMUNITY1_CATALOG[0];
        let path = stt_models::community1_model_path(dir.path(), entry.filename);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"synthetic").unwrap();
        assert!(path.exists());

        delete_local_model(&state, entry.id).await.unwrap();
        assert!(!path.exists(), "community-1 model file must be deleted");

        // Deleting a missing community-1 file returns an error (not silent Ok).
        assert!(delete_local_model(&state, entry.id).await.is_err());
    }

    #[tokio::test]
    async fn download_community1_registry_rejects_unknown_and_honors_cancel_and_short_circuit() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ModelDownloadRegistry::default();

        // Unknown model ID is rejected cleanly.
        assert!(
            download_community1_model_with_registry(
                &registry,
                dir.path(),
                "community1-bogus",
                |_, _| {}
            )
            .await
            .is_err()
        );

        // A same-size zero-filled (corrupted) artifact must NOT short-circuit
        // the SHA-256 skip check.
        let entry = &stt_models::COMMUNITY1_CATALOG[2]; // plda.npz (~134 KB)
        let dest = stt_models::community1_model_path(dir.path(), entry.filename);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let f = std::fs::File::create(&dest).unwrap();
        f.set_len(entry.size_bytes).unwrap();
        assert!(
            !medical_core::net::verified_file(&dest, entry.size_bytes, entry.sha256),
            "same-size zero-filled artifact must fail SHA-256 verification"
        );

        // Duplicate concurrent acquire for the same community-1 ID is rejected.
        let slot = registry.try_acquire(entry.id).unwrap();
        let dup =
            download_community1_model_with_registry(&registry, dir.path(), entry.id, |_, _| {})
                .await
                .expect_err("concurrent community-1 download must be rejected");
        assert!(matches!(dup, AppError::InvalidInput(_)));
        drop(slot);
    }

    #[tokio::test]
    async fn model_download_registry_cancel_all_and_owned_slot_guard_survive_caller_drop() {
        let registry = std::sync::Arc::new(ModelDownloadRegistry::default());
        assert_eq!(registry.cancel_all(), 0);

        let slot_a = registry.try_acquire("base").expect("acquire base");
        let token_a = slot_a.token();

        let owned_b = registry
            .try_acquire_owned("cohere-transcribe-2.0")
            .expect("acquire owned cohere");
        let token_b = owned_b.token();

        // Spawn a background task owning `owned_b` and drop its JoinHandle
        // (simulating an IPC caller disconnect mid-download). The slot must
        // stay occupied until the spawned task actually exits.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _guard = owned_b;
            _guard.token().cancelled().await;
            let _ = done_tx.send(());
        });
        drop(handle);

        // Concurrent re-acquire must still be rejected while the detached task runs.
        assert!(
            registry.try_acquire("cohere-transcribe-2.0").is_err(),
            "owned slot guard must remain active after caller drops JoinHandle"
        );

        // `cancel_all()` signals every active download and returns the count.
        assert_eq!(registry.cancel_all(), 2);
        assert!(token_a.is_cancelled());
        assert!(token_b.is_cancelled());
        // Second call is idempotent (already-cancelled tokens are not recounted).
        assert_eq!(registry.cancel_all(), 0);

        // Once the spawned task wakes and exits, its owned guard releases the slot.
        done_rx
            .await
            .expect("detached task must observe cancel_all");
        tokio::task::yield_now().await;
        assert!(
            registry.try_acquire("cohere-transcribe-2.0").is_ok(),
            "owned slot must release once the spawned task finishes"
        );
        drop(slot_a);
    }

    #[tokio::test]
    async fn cohere_download_precheck_releases_sharing_lifecycle_lock_immediately() {
        let (state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;

        check_cohere_download_allowed_under_lifecycle(&state, stt_models::COHERE_RUNTIME_ID)
            .await
            .expect("precheck succeeds when sharing is inactive");

        // `sharing_lifecycle` must NOT remain locked after the pre-check returns
        // (so downloads/extractions never starve `stop_sharing_inner` during quit).
        assert!(
            state.sharing_lifecycle.try_lock().is_ok(),
            "sharing_lifecycle must be released immediately after pre-check"
        );
    }
}
