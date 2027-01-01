//! Tauri commands for model management: list, download, cancel, delete.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tauri::Emitter;
use tokio_util::sync::CancellationToken;

use medical_core::error::{AppError, AppResult};
use medical_stt_providers::models as stt_models;

use crate::state::AppState;

/// Internal state of [`ModelDownloadRegistry`] coordinating both in-flight
/// downloads and in-flight deletions so they can never race each other.
#[derive(Default)]
struct ModelRegistryState {
    /// Active downloads keyed by `model_id`. The optional `PathBuf` records
    /// the owning `data_dir` when supplied (`None` conflicts with every
    /// `data_dir`, preserving legacy/test `try_acquire` semantics).
    downloads: HashMap<String, (Option<PathBuf>, CancellationToken)>,
    /// Active deletions keyed by `(data_dir, model_id)`. In production every
    /// command shares a single `data_dir`, so this serializes strictly per
    /// `model_id` while preventing unrelated parallel unit tests (each with
    /// its own `tempdir`) from colliding.
    deleting: HashSet<(PathBuf, String)>,
}

/// Per-model in-flight download & deletion registry. Enforces at most one
/// concurrent download or deletion per `model_id`, prevents downloads and
/// deletions of the same model from racing each other, and exposes a
/// `CancellationToken` so the UI can abort an in-progress download cleanly
/// via [`cancel_model_download`].
#[derive(Default)]
pub(crate) struct ModelDownloadRegistry {
    active: Mutex<ModelRegistryState>,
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
        match self.registry.active.lock() {
            Ok(mut state) => {
                state.downloads.remove(&self.model_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().downloads.remove(&self.model_id);
            }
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
            Ok(mut state) => {
                state.downloads.remove(&self.model_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().downloads.remove(&self.model_id);
            }
        }
    }
}

/// RAII guard for an in-flight model deletion. Releases the `(data_dir, model_id)`
/// deletion slot on every exit path (success, error, cancellation, or panic).
pub(crate) struct DeleteSlotGuard<'a> {
    registry: &'a ModelDownloadRegistry,
    key: (PathBuf, String),
}

impl Drop for DeleteSlotGuard<'_> {
    fn drop(&mut self) {
        match self.registry.active.lock() {
            Ok(mut state) => {
                state.deleting.remove(&self.key);
            }
            Err(poisoned) => {
                poisoned.into_inner().deleting.remove(&self.key);
            }
        }
    }
}

impl ModelDownloadRegistry {
    pub(crate) fn try_acquire(&self, model_id: &str) -> AppResult<DownloadSlotGuard<'_>> {
        let token = self.insert_download_slot(None, model_id)?;
        Ok(DownloadSlotGuard {
            registry: self,
            model_id: model_id.to_string(),
            token,
        })
    }

    pub(crate) fn try_acquire_in_dir(
        &self,
        data_dir: &Path,
        model_id: &str,
    ) -> AppResult<DownloadSlotGuard<'_>> {
        let token = self.insert_download_slot(Some(data_dir.to_path_buf()), model_id)?;
        Ok(DownloadSlotGuard {
            registry: self,
            model_id: model_id.to_string(),
            token,
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn try_acquire_owned(
        self: &Arc<Self>,
        model_id: &str,
    ) -> AppResult<OwnedDownloadSlotGuard> {
        let token = self.insert_download_slot(None, model_id)?;
        Ok(OwnedDownloadSlotGuard {
            registry: Arc::clone(self),
            model_id: model_id.to_string(),
            token,
        })
    }

    pub(crate) fn try_acquire_owned_in_dir(
        self: &Arc<Self>,
        data_dir: &Path,
        model_id: &str,
    ) -> AppResult<OwnedDownloadSlotGuard> {
        let token = self.insert_download_slot(Some(data_dir.to_path_buf()), model_id)?;
        Ok(OwnedDownloadSlotGuard {
            registry: Arc::clone(self),
            model_id: model_id.to_string(),
            token,
        })
    }

    pub(crate) fn try_acquire_delete(
        &self,
        data_dir: &Path,
        model_id: &str,
    ) -> AppResult<DeleteSlotGuard<'_>> {
        let mut state = self
            .active
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("model registry: {e}")))?;
        if let Some((dl_dir, _)) = state.downloads.get(model_id)
            && (dl_dir.is_none() || dl_dir.as_deref() == Some(data_dir))
        {
            return Err(AppError::InvalidInput(format!(
                "Cannot delete model '{model_id}' while it is downloading; cancel the download first"
            )));
        }
        let key = (data_dir.to_path_buf(), model_id.to_string());
        if state.deleting.contains(&key) {
            return Err(AppError::InvalidInput(format!(
                "Model '{model_id}' is already being deleted"
            )));
        }
        state.deleting.insert(key.clone());
        Ok(DeleteSlotGuard {
            registry: self,
            key,
        })
    }

    fn insert_download_slot(
        &self,
        data_dir: Option<PathBuf>,
        model_id: &str,
    ) -> AppResult<CancellationToken> {
        let mut state = self
            .active
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("model downloads: {e}")))?;
        if state.downloads.contains_key(model_id) {
            return Err(AppError::InvalidInput(format!(
                "Model '{model_id}' is already downloading"
            )));
        }
        let delete_conflict = match data_dir.as_deref() {
            Some(dir) => state
                .deleting
                .contains(&(dir.to_path_buf(), model_id.to_string())),
            None => state.deleting.iter().any(|(_, id)| id == model_id),
        };
        if delete_conflict {
            return Err(AppError::InvalidInput(format!(
                "Cannot download model '{model_id}' while it is being deleted"
            )));
        }
        let token = CancellationToken::new();
        state
            .downloads
            .insert(model_id.to_string(), (data_dir, token.clone()));
        Ok(token)
    }

    pub(crate) fn cancel(&self, model_id: &str) -> AppResult<bool> {
        let state = self
            .active
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("model downloads: {e}")))?;
        if let Some((_, token)) = state.downloads.get(model_id) {
            token.cancel();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Cancel every in-flight model download (used by coordinated quit/restart
    /// so active downloads abort cleanly instead of starving shutdown).
    pub(crate) fn cancel_all(&self) -> usize {
        let state = self.active.lock().unwrap_or_else(|e| {
            tracing::warn!(
                poisoned = true,
                "model download cancel registry poisoned; recovering"
            );
            e.into_inner()
        });
        let mut count = 0;
        for (_, token) in state.downloads.values() {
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
    let slot = registry.try_acquire_in_dir(data_dir, model_id)?;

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
        let slot = model_download_registry().try_acquire_owned_in_dir(&data_dir, &model_id)?;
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

/// Model family for single-file artifacts stored under `{data_dir}/models/{subdir}/{filename}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileModelKind {
    Whisper,
    Pyannote,
    Community1,
}

impl FileModelKind {
    const fn subdir_name(self) -> &'static str {
        match self {
            Self::Whisper => "whisper",
            Self::Pyannote => "pyannote",
            Self::Community1 => "community-1",
        }
    }
}

struct ResolvedFileModel {
    kind: FileModelKind,
    filename: String,
    raw_path: PathBuf,
}

struct PreparedFileDelete {
    canon_target: PathBuf,
    canon_sidecars: Vec<PathBuf>,
}

/// Validate a caller-supplied `model_id` before any catalog lookup or
/// filesystem inspection. Rejects empty strings, surrounding whitespace, NUL
/// bytes, path separators, and `..` traversal segments.
fn validate_model_id(model_id: &str) -> AppResult<()> {
    if model_id.is_empty()
        || model_id != model_id.trim()
        || model_id.contains('/')
        || model_id.contains('\\')
        || model_id.contains("..")
        || model_id.contains('\0')
    {
        tracing::warn!(
            model_id_len = model_id.len(),
            "Refusing to delete model: invalid model_id"
        );
        return Err(AppError::InvalidInput("Invalid model ID".into()));
    }
    Ok(())
}

/// Reject deletion once coordinated shutdown or restart has committed.
fn ensure_not_shutting_down(model_id: &str, is_exit_committed: impl Fn() -> bool) -> AppResult<()> {
    if is_exit_committed() {
        tracing::warn!(
            model_id,
            "Refusing to delete model: app shutdown or restart is in progress"
        );
        return Err(AppError::InvalidInput(
            "Cannot delete models while the application is shutting down or restarting".into(),
        ));
    }
    Ok(())
}

/// Reject deletion while any audio capture, transcription/pipeline job, or
/// translation utterance is actively using or about to use local STT /
/// diarization models.
async fn ensure_no_active_stt_work(state: &AppState, model_id: &str) -> AppResult<()> {
    if *state.recording_active.lock().await {
        tracing::warn!(
            model_id,
            "Refusing to delete model: audio recording or live capture is active"
        );
        return Err(AppError::InvalidInput(
            "Cannot delete models while a recording or live capture is in progress".into(),
        ));
    }

    let active_pipelines = state
        .pipeline_cancels
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("pipeline_cancels: {e}")))?
        .len();
    if active_pipelines > 0 {
        tracing::warn!(
            model_id,
            active_pipelines,
            "Refusing to delete model: transcription or pipeline job is active"
        );
        return Err(AppError::InvalidInput(
            "Cannot delete models while a transcription or pipeline job is in progress".into(),
        ));
    }

    {
        let translation = state.translation.lock().await;
        let capture_busy = matches!(
            translation.capture,
            crate::state::TranslationCaptureSlot::Starting { .. }
                | crate::state::TranslationCaptureSlot::Active(_)
                | crate::state::TranslationCaptureSlot::Processing { .. }
        );
        let in_flight = translation.in_flight_count();
        if in_flight > 0 || capture_busy {
            tracing::warn!(
                model_id,
                in_flight,
                capture_busy,
                "Refusing to delete model: translation utterance is in progress"
            );
            return Err(AppError::InvalidInput(
                "Cannot delete models while a translation utterance is in progress".into(),
            ));
        }
    }

    Ok(())
}

/// Resolve a validated non-Cohere `model_id` strictly against the known
/// Whisper, legacy Pyannote, and Pyannote Community-1 catalogs.
async fn resolve_file_model_target(
    data_dir: &Path,
    model_id: &str,
) -> AppResult<ResolvedFileModel> {
    if let Some(filename) = stt_models::whisper_model_filename(model_id) {
        return Ok(ResolvedFileModel {
            kind: FileModelKind::Whisper,
            filename: filename.to_string(),
            raw_path: stt_models::whisper_model_path(data_dir, filename),
        });
    }

    if let Some(entry) = stt_models::community1_catalog_entry(model_id) {
        return Ok(ResolvedFileModel {
            kind: FileModelKind::Community1,
            filename: entry.filename.to_string(),
            raw_path: stt_models::community1_model_path(data_dir, entry.filename),
        });
    }

    let lookup_dir = data_dir.to_path_buf();
    let lookup_id = model_id.to_string();
    let pyannote_match = tokio::task::spawn_blocking(move || {
        stt_models::available_pyannote_models(&lookup_dir)
            .into_iter()
            .find(|m| m.id == lookup_id)
            .map(|m| m.filename)
    })
    .await
    .map_err(crate::commands::join_err)?;

    if let Some(filename) = pyannote_match {
        let raw_path = stt_models::pyannote_model_path(data_dir, &filename);
        return Ok(ResolvedFileModel {
            kind: FileModelKind::Pyannote,
            filename,
            raw_path,
        });
    }

    tracing::warn!(
        model_id_len = model_id.len(),
        "Refusing to delete model: unknown model_id"
    );
    Err(AppError::InvalidInput("Unknown model ID".into()))
}

fn is_single_normal_filename(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// True iff `entry_name` is a temporary/sidecar download file belonging to the
/// exact catalog artifact `filename` (`{filename}.part`, `{filename}.tmp`, or
/// `{filename}.tmp.<suffix>`).
fn is_model_temp_sidecar(entry_name: &str, filename: &str) -> bool {
    let Some(rest) = entry_name.strip_prefix(filename) else {
        return false;
    };
    rest == ".part" || rest == ".tmp" || rest.starts_with(".tmp.")
}

/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT` (0x0400): catches NTFS directory
/// junctions (`IO_REPARSE_TAG_MOUNT_POINT`) and other reparse-point
/// redirections for which `std::fs::FileType::is_symlink()` returns `false`.
#[cfg(any(windows, test))]
const WIN_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

#[cfg(any(windows, test))]
const fn windows_attrs_is_reparse_point(file_attributes: u32) -> bool {
    (file_attributes & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

/// True iff `meta` (obtained from `std::fs::symlink_metadata`) represents a
/// symlink or, on Windows, any NTFS reparse point (including directory
/// junctions / mount points).
#[cfg(windows)]
fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_type().is_symlink() || windows_attrs_is_reparse_point(meta.file_attributes())
}

#[cfg(not(windows))]
fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// Verify every directory component from `data_dir` through `models/{subdir}`
/// down to `filename` (and any matching `.part`/`.tmp` sidecars) using
/// `symlink_metadata` + canonical containment strictly inside `models_dir`.
///
/// Never follows symlinks, never targets `models_dir` itself, and never logs
/// or embeds raw filesystem paths.
fn prepare_file_delete_targets(
    data_dir: &Path,
    subdir_name: &str,
    filename: &str,
    model_id: &str,
) -> AppResult<PreparedFileDelete> {
    if !is_single_normal_filename(subdir_name) || !is_single_normal_filename(filename) {
        return Err(AppError::InvalidInput("Invalid model artifact name".into()));
    }

    let canon_data_dir = std::fs::canonicalize(data_dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::stt_provider("Model file not found")
        } else {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to resolve data directory for model deletion"
            );
            AppError::stt_provider("Failed to inspect models directory")
        }
    })?;

    let models_dir = stt_models::models_dir(data_dir);
    let models_meta = std::fs::symlink_metadata(&models_dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::stt_provider("Model file not found")
        } else {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to inspect models directory for model deletion"
            );
            AppError::stt_provider("Failed to inspect models directory")
        }
    })?;
    if is_symlink_or_reparse_point(&models_meta) {
        tracing::warn!(
            model_id,
            "Refusing to delete model through symlinked models directory"
        );
        return Err(AppError::InvalidInput(
            "Refusing to delete model through a symlinked directory".into(),
        ));
    }
    if !models_meta.is_dir() {
        return Err(AppError::InvalidInput(
            "Models directory path is not a directory".into(),
        ));
    }
    let canon_models_dir = std::fs::canonicalize(&models_dir).map_err(|e| {
        tracing::warn!(
            model_id,
            io_kind = crate::phi_safe_log::io_error_kind(&e),
            "Failed to canonicalize models directory"
        );
        AppError::stt_provider("Failed to inspect models directory")
    })?;
    if !canon_models_dir.starts_with(&canon_data_dir) || canon_models_dir == canon_data_dir {
        tracing::warn!(
            model_id,
            "Refusing to delete model: models_dir containment check failed"
        );
        return Err(AppError::InvalidInput(
            "Model path escaped the models directory".into(),
        ));
    }

    let subdir = models_dir.join(subdir_name);
    let subdir_meta = std::fs::symlink_metadata(&subdir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::stt_provider("Model file not found")
        } else {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to inspect model family directory"
            );
            AppError::stt_provider("Failed to inspect model directory")
        }
    })?;
    if is_symlink_or_reparse_point(&subdir_meta) {
        tracing::warn!(
            model_id,
            "Refusing to delete model through symlinked model family directory"
        );
        return Err(AppError::InvalidInput(
            "Refusing to delete model through a symlinked directory".into(),
        ));
    }
    if !subdir_meta.is_dir() {
        return Err(AppError::InvalidInput(
            "Model directory path is not a directory".into(),
        ));
    }
    let canon_subdir = std::fs::canonicalize(&subdir).map_err(|e| {
        tracing::warn!(
            model_id,
            io_kind = crate::phi_safe_log::io_error_kind(&e),
            "Failed to canonicalize model family directory"
        );
        AppError::stt_provider("Failed to inspect model directory")
    })?;
    if !canon_subdir.starts_with(&canon_models_dir) || canon_subdir == canon_models_dir {
        tracing::warn!(
            model_id,
            "Refusing to delete model: model family directory escaped models_dir"
        );
        return Err(AppError::InvalidInput(
            "Model path escaped the models directory".into(),
        ));
    }

    let target = canon_subdir.join(filename);
    let target_meta = std::fs::symlink_metadata(&target).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::stt_provider("Model file not found")
        } else {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to inspect model artifact"
            );
            AppError::stt_provider("Failed to inspect model file")
        }
    })?;
    if is_symlink_or_reparse_point(&target_meta) {
        tracing::warn!(model_id, "Refusing to delete symlinked model artifact");
        return Err(AppError::InvalidInput(
            "Refusing to delete symlinked model artifact".into(),
        ));
    }
    if !target_meta.file_type().is_file() {
        tracing::warn!(model_id, "Refusing to delete non-file model artifact");
        return Err(AppError::InvalidInput(
            "Refusing to delete non-file model artifact".into(),
        ));
    }
    let canon_target = std::fs::canonicalize(&target).map_err(|e| {
        tracing::warn!(
            model_id,
            io_kind = crate::phi_safe_log::io_error_kind(&e),
            "Failed to canonicalize model artifact"
        );
        AppError::stt_provider("Failed to inspect model file")
    })?;
    if !canon_target.starts_with(&canon_models_dir)
        || canon_target == canon_models_dir
        || canon_target == canon_subdir
        || canon_target.parent() != Some(canon_subdir.as_path())
    {
        tracing::warn!(
            model_id,
            "Refusing to delete model: artifact canonical path escaped models_dir"
        );
        return Err(AppError::InvalidInput(
            "Model path escaped the models directory".into(),
        ));
    }

    // Inspect any matching temporary/sidecar files (`{filename}.part`,
    // `{filename}.tmp`, `{filename}.tmp.*`) BEFORE deleting the main artifact
    // so symlinked sidecars fail fast without leaving a partial delete.
    let mut canon_sidecars = Vec::new();
    let entries = std::fs::read_dir(&canon_subdir).map_err(|e| {
        tracing::warn!(
            model_id,
            io_kind = crate::phi_safe_log::io_error_kind(&e),
            "Failed to list model directory for sidecar inspection"
        );
        AppError::stt_provider("Failed to inspect model directory")
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to read model directory entry"
            );
            AppError::stt_provider("Failed to inspect model directory")
        })?;
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            continue;
        };
        if !is_model_temp_sidecar(name, filename) {
            continue;
        }
        let sidecar_path = canon_subdir.join(name);
        let sidecar_meta = match std::fs::symlink_metadata(&sidecar_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(
                    model_id,
                    io_kind = crate::phi_safe_log::io_error_kind(&e),
                    "Failed to inspect model sidecar artifact"
                );
                return Err(AppError::stt_provider(
                    "Failed to inspect model sidecar file",
                ));
            }
        };
        if is_symlink_or_reparse_point(&sidecar_meta) {
            tracing::warn!(model_id, "Refusing to delete symlinked model sidecar file");
            return Err(AppError::InvalidInput(
                "Refusing to delete symlinked model sidecar artifact".into(),
            ));
        }
        if !sidecar_meta.file_type().is_file() {
            tracing::warn!(
                model_id,
                "Refusing to delete non-file model sidecar artifact"
            );
            return Err(AppError::InvalidInput(
                "Refusing to delete non-file model sidecar artifact".into(),
            ));
        }
        let canon_sidecar = std::fs::canonicalize(&sidecar_path).map_err(|e| {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to canonicalize model sidecar artifact"
            );
            AppError::stt_provider("Failed to inspect model sidecar file")
        })?;
        if !canon_sidecar.starts_with(&canon_models_dir)
            || canon_sidecar == canon_models_dir
            || canon_sidecar == canon_subdir
            || canon_sidecar.parent() != Some(canon_subdir.as_path())
        {
            tracing::warn!(
                model_id,
                "Refusing to delete model: sidecar escaped models_dir"
            );
            return Err(AppError::InvalidInput(
                "Model sidecar path escaped the models directory".into(),
            ));
        }
        canon_sidecars.push(canon_sidecar);
    }

    Ok(PreparedFileDelete {
        canon_target,
        canon_sidecars,
    })
}

/// Execute a verified file-model deletion (re-verifying `symlink_metadata`
/// immediately before each `remove_file` and reporting any sidecar removal
/// failure instead of silently leaving partial artifacts behind).
fn execute_prepared_file_delete(prepared: PreparedFileDelete, model_id: &str) -> AppResult<usize> {
    let target_meta = std::fs::symlink_metadata(&prepared.canon_target).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::stt_provider("Model file not found")
        } else {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to verify model artifact before deletion"
            );
            AppError::stt_provider("Failed to delete model file")
        }
    })?;
    if is_symlink_or_reparse_point(&target_meta) || !target_meta.file_type().is_file() {
        tracing::warn!(
            model_id,
            "Refusing to delete model artifact: type changed before removal"
        );
        return Err(AppError::InvalidInput(
            "Refusing to delete symlinked or non-file model artifact".into(),
        ));
    }
    std::fs::remove_file(&prepared.canon_target).map_err(|e| {
        tracing::warn!(
            model_id,
            io_kind = crate::phi_safe_log::io_error_kind(&e),
            "Failed to remove model artifact"
        );
        AppError::stt_provider("Failed to delete model file")
    })?;

    let mut sidecars_removed = 0usize;
    for sidecar in prepared.canon_sidecars {
        let meta = match std::fs::symlink_metadata(&sidecar) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(
                    model_id,
                    io_kind = crate::phi_safe_log::io_error_kind(&e),
                    "Failed to verify model sidecar before deletion"
                );
                return Err(AppError::stt_provider(
                    "Failed to delete model sidecar file",
                ));
            }
        };
        if is_symlink_or_reparse_point(&meta) || !meta.file_type().is_file() {
            tracing::warn!(
                model_id,
                "Refusing to delete model sidecar: type changed before removal"
            );
            return Err(AppError::InvalidInput(
                "Refusing to delete symlinked or non-file model sidecar artifact".into(),
            ));
        }
        match std::fs::remove_file(&sidecar) {
            Ok(()) => sidecars_removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(
                    model_id,
                    io_kind = crate::phi_safe_log::io_error_kind(&e),
                    "Failed to remove model sidecar artifact"
                );
                return Err(AppError::stt_provider(
                    "Failed to delete model sidecar file",
                ));
            }
        }
    }

    tracing::info!(model_id, sidecars_removed, "Deleted local model artifact");
    Ok(sidecars_removed)
}

/// Validate a Cohere model or runtime directory tree before `remove_dir_all`:
/// ensures no ancestor, target, or descendant is a symlink and that the target
/// is strictly contained inside `models_dir` (for models) or `data_dir/bin`
/// (for the runtime). Returns `Ok(false)` when the target does not exist.
fn validate_cohere_delete_target(data_dir: &Path, model_id: &str) -> AppResult<bool> {
    let canon_data_dir = match std::fs::canonicalize(data_dir) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to resolve data directory for Cohere deletion"
            );
            return Err(AppError::stt_provider("Failed to inspect model directory"));
        }
    };

    let (ancestors, target_name): (&[&str], &str) = if model_id == stt_models::COHERE_RUNTIME_ID {
        (&["bin"], "cohere")
    } else if stt_models::COHERE_MODEL_IDS.contains(&model_id) {
        (&["models", "cohere"], model_id)
    } else {
        return Err(AppError::InvalidInput("Unknown Cohere model ID".into()));
    };

    let mut cur = data_dir.to_path_buf();
    let mut prev_canon = canon_data_dir.clone();
    let mut canon_models_dir: Option<PathBuf> = None;

    for &segment in ancestors {
        cur = cur.join(segment);
        let meta = match std::fs::symlink_metadata(&cur) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                tracing::warn!(
                    model_id,
                    io_kind = crate::phi_safe_log::io_error_kind(&e),
                    "Failed to inspect Cohere parent directory"
                );
                return Err(AppError::stt_provider("Failed to inspect model directory"));
            }
        };
        if is_symlink_or_reparse_point(&meta) {
            tracing::warn!(
                model_id,
                "Refusing to delete Cohere artifact through symlinked directory"
            );
            return Err(AppError::InvalidInput(
                "Refusing to delete model through a symlinked directory".into(),
            ));
        }
        if !meta.is_dir() {
            return Err(AppError::InvalidInput(
                "Model parent path is not a directory".into(),
            ));
        }
        let canon = std::fs::canonicalize(&cur).map_err(|e| {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to canonicalize Cohere parent directory"
            );
            AppError::stt_provider("Failed to inspect model directory")
        })?;
        if !canon.starts_with(&prev_canon) || canon == prev_canon {
            tracing::warn!(
                model_id,
                "Refusing to delete Cohere artifact: parent containment failed"
            );
            return Err(AppError::InvalidInput(
                "Model path escaped the models directory".into(),
            ));
        }
        if segment == "models" {
            canon_models_dir = Some(canon.clone());
        }
        prev_canon = canon;
    }

    let target = cur.join(target_name);
    let target_meta = match std::fs::symlink_metadata(&target) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to inspect Cohere target directory"
            );
            return Err(AppError::stt_provider("Failed to inspect model directory"));
        }
    };
    if is_symlink_or_reparse_point(&target_meta) {
        tracing::warn!(
            model_id,
            "Refusing to delete symlinked Cohere model directory"
        );
        return Err(AppError::InvalidInput(
            "Refusing to delete symlinked model directory".into(),
        ));
    }
    if !target_meta.is_dir() {
        tracing::warn!(
            model_id,
            "Refusing to delete non-directory Cohere model artifact"
        );
        return Err(AppError::InvalidInput(
            "Refusing to delete non-directory Cohere model artifact".into(),
        ));
    }
    let canon_target = std::fs::canonicalize(&target).map_err(|e| {
        tracing::warn!(
            model_id,
            io_kind = crate::phi_safe_log::io_error_kind(&e),
            "Failed to canonicalize Cohere target directory"
        );
        AppError::stt_provider("Failed to inspect model directory")
    })?;
    if !canon_target.starts_with(&prev_canon)
        || canon_target == prev_canon
        || !canon_target.starts_with(&canon_data_dir)
        || canon_target == canon_data_dir
    {
        tracing::warn!(
            model_id,
            "Refusing to delete Cohere artifact: target escaped allowed directory"
        );
        return Err(AppError::InvalidInput(
            "Model path escaped the models directory".into(),
        ));
    }
    if let Some(ref models_root) = canon_models_dir
        && (!canon_target.starts_with(models_root) || canon_target == *models_root)
    {
        tracing::warn!(
            model_id,
            "Refusing to delete Cohere artifact: target escaped models_dir"
        );
        return Err(AppError::InvalidInput(
            "Model path escaped the models directory".into(),
        ));
    }

    // Walk every descendant without following symlinks so `remove_dir_all`
    // can never traverse or unlink a symlinked entry inside the directory.
    let mut stack = vec![canon_target.clone()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| {
            tracing::warn!(
                model_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Failed to read Cohere model directory entries"
            );
            AppError::stt_provider("Failed to inspect model directory")
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|e| {
                tracing::warn!(
                    model_id,
                    io_kind = crate::phi_safe_log::io_error_kind(&e),
                    "Failed to iterate Cohere model directory entries"
                );
                AppError::stt_provider("Failed to inspect model directory")
            })?;
            let child = entry.path();
            let meta = std::fs::symlink_metadata(&child).map_err(|e| {
                tracing::warn!(
                    model_id,
                    io_kind = crate::phi_safe_log::io_error_kind(&e),
                    "Failed to inspect Cohere model child entry"
                );
                AppError::stt_provider("Failed to inspect model directory")
            })?;
            if is_symlink_or_reparse_point(&meta) {
                tracing::warn!(
                    model_id,
                    "Refusing to recursively delete Cohere directory containing a symlink"
                );
                return Err(AppError::InvalidInput(
                    "Refusing to recursively delete model directory containing a symlink".into(),
                ));
            }
            if meta.is_dir() {
                let canon_child = std::fs::canonicalize(&child).map_err(|e| {
                    tracing::warn!(
                        model_id,
                        io_kind = crate::phi_safe_log::io_error_kind(&e),
                        "Failed to canonicalize Cohere subdirectory"
                    );
                    AppError::stt_provider("Failed to inspect model directory")
                })?;
                if !canon_child.starts_with(&canon_target) || canon_child == canon_target {
                    tracing::warn!(
                        model_id,
                        "Refusing to delete Cohere directory: nested directory escaped target"
                    );
                    return Err(AppError::InvalidInput(
                        "Model path escaped the models directory".into(),
                    ));
                }
                stack.push(canon_child);
            }
        }
    }

    Ok(true)
}

/// Testable core of [`delete_model`]: takes `&AppState` directly, the same
/// shape as [`delete_cohere_model`].
pub(crate) async fn delete_local_model(state: &AppState, model_id: &str) -> AppResult<()> {
    delete_local_model_with_registry(
        state,
        model_download_registry(),
        model_id,
        crate::commands::restart::exit_committed,
    )
    .await
}

/// Registry- and shutdown-predicate-parameterized core of [`delete_local_model`]
/// for deterministic concurrency and shutdown-gate testing against isolated
/// [`ModelDownloadRegistry`] instances without mutating process-global
/// `QUITTING`.
pub(crate) async fn delete_local_model_with_registry<F>(
    state: &AppState,
    registry: &ModelDownloadRegistry,
    model_id: &str,
    is_exit_committed: F,
) -> AppResult<()>
where
    F: Fn() -> bool + Sync,
{
    delete_local_model_inner(
        state,
        registry,
        model_id,
        is_exit_committed,
        medical_stt_providers::diarization::try_clear_diarizer_cache_for_delete,
    )
    .await
}

async fn delete_local_model_inner<F>(
    state: &AppState,
    registry: &ModelDownloadRegistry,
    model_id: &str,
    is_exit_committed: F,
    try_clear_pyannote_cache: fn() -> bool,
) -> AppResult<()>
where
    F: Fn() -> bool + Sync,
{
    validate_model_id(model_id)?;
    ensure_not_shutting_down(model_id, &is_exit_committed)?;

    if stt_models::COHERE_MODEL_IDS.contains(&model_id) || model_id == stt_models::COHERE_RUNTIME_ID
    {
        return delete_cohere_model_with_registry(state, registry, model_id, is_exit_committed)
            .await;
    }

    let data_dir = state.data_dir.clone();
    let resolved = resolve_file_model_target(&data_dir, model_id).await?;

    // Acquire the per-model delete slot upfront so concurrent deletes or
    // downloads for this `model_id` fail fast instead of racing on disk.
    let _delete_slot = registry.try_acquire_delete(&data_dir, model_id)?;

    ensure_no_active_stt_work(state, model_id).await?;

    // Serialized against the WHOLE sharing start/stop/restart, not just a
    // glance at the service slot: during a start the slot is still empty
    // while the server is already bound to the model it is about to serve.
    let _lifecycle = state.sharing_lifecycle.lock().await;

    // Re-check shutdown and active work after waiting on `sharing_lifecycle`
    // to close the TOCTOU window.
    ensure_not_shutting_down(model_id, &is_exit_committed)?;
    ensure_no_active_stt_work(state, model_id).await?;

    let served_whisper = if resolved.kind == FileModelKind::Whisper {
        state
            .sharing
            .read()
            .await
            .as_ref()
            .and_then(|service| served_whisper_model(service.config()))
    } else {
        None
    };

    if served_whisper.as_ref() == Some(&resolved.raw_path) {
        return Err(AppError::stt_provider(
            "Cannot delete the Whisper model Office Sharing is serving; stop sharing first",
        ));
    }

    let prep_data_dir = data_dir.clone();
    let subdir_name = resolved.kind.subdir_name();
    let prep_filename = resolved.filename.clone();
    let prep_model_id = model_id.to_string();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_file_delete_targets(&prep_data_dir, subdir_name, &prep_filename, &prep_model_id)
    })
    .await
    .map_err(crate::commands::join_err)??;

    // Also compare canonicalized served path (e.g. macOS `/var` vs `/private/var`)
    // so Office Sharing cannot be bypassed through a canonicalized path mismatch.
    if let Some(served_path) = served_whisper {
        let canon_target = prepared.canon_target.clone();
        let matches_served = tokio::task::spawn_blocking(move || {
            std::fs::canonicalize(&served_path).ok().as_ref() == Some(&canon_target)
        })
        .await
        .map_err(crate::commands::join_err)?;
        if matches_served {
            return Err(AppError::stt_provider(
                "Cannot delete the Whisper model Office Sharing is serving; stop sharing first",
            ));
        }
    }

    // Evict any cached model weights BEFORE unlinking the file so open handles
    // (especially on Windows) are released cleanly, RAM is reclaimed
    // immediately, and subsequent calls fail cleanly instead of transcribing
    // or diarizing from a deleted file's resident context.
    match resolved.kind {
        FileModelKind::Whisper => {
            if let Some(local) = state.local_stt_provider.read().await.clone() {
                let evict_raw = resolved.raw_path.clone();
                let evict_canon = prepared.canon_target.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let evicted_raw = local.evict_path(&evict_raw);
                    let evicted_canon = if evict_canon != evict_raw {
                        local.evict_path(&evict_canon)
                    } else {
                        false
                    };
                    evicted_raw || evicted_canon
                })
                .await;
            }
        }
        FileModelKind::Pyannote => {
            let cleared = tokio::task::spawn_blocking(try_clear_pyannote_cache)
                .await
                .map_err(crate::commands::join_err)?;
            if !cleared {
                tracing::warn!(
                    model_id,
                    "Refusing to delete Pyannote model: diarizer session pool is still in use"
                );
                return Err(AppError::InvalidInput(
                    "Cannot delete diarization model while a diarization job is still finishing"
                        .into(),
                ));
            }
        }
        FileModelKind::Community1 => {
            tokio::task::spawn_blocking(medical_stt_providers::community1::clear_session_cache)
                .await
                .map_err(crate::commands::join_err)?;
        }
    }

    ensure_not_shutting_down(model_id, &is_exit_committed)?;

    let exec_model_id = model_id.to_string();
    tokio::task::spawn_blocking(move || execute_prepared_file_delete(prepared, &exec_model_id))
        .await
        .map_err(crate::commands::join_err)??;

    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn delete_cohere_model(state: &AppState, model_id: &str) -> AppResult<()> {
    delete_cohere_model_with_registry(
        state,
        model_download_registry(),
        model_id,
        crate::commands::restart::exit_committed,
    )
    .await
}

pub(crate) async fn delete_cohere_model_with_registry<F>(
    state: &AppState,
    registry: &ModelDownloadRegistry,
    model_id: &str,
    is_exit_committed: F,
) -> AppResult<()>
where
    F: Fn() -> bool + Sync,
{
    validate_model_id(model_id)?;
    if !stt_models::COHERE_MODEL_IDS.contains(&model_id)
        && model_id != stt_models::COHERE_RUNTIME_ID
    {
        return Err(AppError::InvalidInput("Unknown Cohere model ID".into()));
    }
    ensure_not_shutting_down(model_id, &is_exit_committed)?;

    let _delete_slot = registry.try_acquire_delete(&state.data_dir, model_id)?;
    ensure_no_active_stt_work(state, model_id).await?;

    let _lifecycle = state.sharing_lifecycle.lock().await;
    ensure_not_shutting_down(model_id, &is_exit_committed)?;
    ensure_no_active_stt_work(state, model_id).await?;

    let shutdown_check = &is_exit_committed;
    stt_models::delete_cohere(&state.data_dir, model_id, || async {
        ensure_not_shutting_down(model_id, shutdown_check)
            .map_err(|e| medical_stt_providers::SttError::ModelDownload(e.to_string()))?;
        ensure_no_active_stt_work(state, model_id)
            .await
            .map_err(|e| medical_stt_providers::SttError::ModelDownload(e.to_string()))?;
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
            .map_err(|e| medical_stt_providers::SttError::ModelDownload(e.to_string()))?;

        let check_dir = state.data_dir.clone();
        let check_id = model_id.to_string();
        let _exists = tokio::task::spawn_blocking(move || {
            validate_cohere_delete_target(&check_dir, &check_id)
        })
        .await
        .map_err(|e| medical_stt_providers::SttError::ModelDownload(e.to_string()))?
        .map_err(|e| medical_stt_providers::SttError::ModelDownload(e.to_string()))?;
        Ok(())
    })
    .await
    .map_err(|e| {
        tracing::warn!(model_id, "Cohere model deletion failed");
        AppError::stt_provider(e.to_string())
    })?;

    tracing::info!(model_id, "Deleted Cohere model/runtime artifact");
    Ok(())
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

    /// Test helper for non-shutdown model-deletion tests: injects `|| false`
    /// as the shutdown predicate so parallel tests in `commands::quit` that
    /// toggle process-global `QUITTING` never flake unrelated `models.rs` tests.
    async fn delete_local_model_for_test(state: &AppState, model_id: &str) -> AppResult<()> {
        delete_local_model_with_registry(state, model_download_registry(), model_id, || false).await
    }

    async fn delete_cohere_model_for_test(state: &AppState, model_id: &str) -> AppResult<()> {
        delete_cohere_model_with_registry(state, model_download_registry(), model_id, || false)
            .await
    }

    async fn delete_local_model_with_registry_for_test(
        state: &AppState,
        registry: &ModelDownloadRegistry,
        model_id: &str,
    ) -> AppResult<()> {
        delete_local_model_with_registry(state, registry, model_id, || false).await
    }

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
            assert!(delete_cohere_model_for_test(&state, model).await.is_err());
            assert!(
                delete_cohere_model_for_test(&state, stt_models::COHERE_RUNTIME_ID)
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
            delete_cohere_model_for_test(&state, model).await.unwrap();
            assert!(!path.exists());
            assert!(
                delete_cohere_model_for_test(&state, stt_models::COHERE_RUNTIME_ID)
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
            delete_cohere_model_for_test(&state, stt_models::COHERE_MODEL_IDS[0])
                .await
                .is_err()
        );
        assert!(
            delete_cohere_model_for_test(&state, stt_models::COHERE_RUNTIME_ID)
                .await
                .is_err()
        );
        assert!(cohere_model.join("sentinel").exists());
        // A model the server does not serve stays deletable.
        delete_cohere_model_for_test(&state, stt_models::COHERE_MODEL_IDS[1])
            .await
            .unwrap();
        // The host's own engine keeps its model for the same reason.
        assert!(
            delete_local_model_for_test(&state, "large-v3-turbo")
                .await
                .is_err()
        );
        assert!(whisper_model.exists());
        // Sharing stopped: nothing is served, so the model is the host's to delete.
        *state.sharing.write().await = None;
        delete_local_model_for_test(&state, "large-v3-turbo")
            .await
            .unwrap();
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

        assert!(
            delete_local_model_for_test(&state, "large-v3-turbo")
                .await
                .is_err()
        );
        assert!(whisper_model.exists());
        // A Whisper model the server does not serve stays deletable.
        let other_model = whisper_model.with_file_name("ggml-base.bin");
        std::fs::write(&other_model, b"synthetic").unwrap();
        delete_local_model_for_test(&state, "base").await.unwrap();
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
            let deletion = delete_local_model_for_test(&state, "large-v3-turbo");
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

        delete_local_model_for_test(&state, entry.id).await.unwrap();
        assert!(!path.exists(), "community-1 model file must be deleted");

        // Deleting a missing community-1 file returns an error (not silent Ok).
        assert!(delete_local_model_for_test(&state, entry.id).await.is_err());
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

    #[tokio::test]
    async fn delete_local_model_rejects_unknown_empty_and_traversal_model_ids() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();

        let base_path = stt_models::whisper_model_path(dir.path(), "ggml-base.bin");
        std::fs::create_dir_all(base_path.parent().unwrap()).unwrap();
        std::fs::write(&base_path, b"synthetic").unwrap();

        for bad_id in [
            "",
            "   ",
            " base",
            "base ",
            "..",
            ".",
            "../ggml-base.bin",
            "whisper/base",
            "whisper\\base",
            "base\0extra",
            "unknown-model-id",
            "ggml-base.bin",
        ] {
            let err = delete_local_model_for_test(&state, bad_id)
                .await
                .expect_err(&format!("expected invalid model_id {bad_id:?} to fail"));
            assert!(
                matches!(err, AppError::InvalidInput(_)),
                "expected InvalidInput for {bad_id:?}, got {err:?}"
            );
        }

        // Direct `delete_cohere_model` also rejects non-Cohere and traversal IDs.
        for bad_cohere in ["", "../cohere", "cohere/2.0", "base", "unknown"] {
            let err = delete_cohere_model_for_test(&state, bad_cohere)
                .await
                .expect_err(&format!(
                    "expected invalid cohere id {bad_cohere:?} to fail"
                ));
            assert!(
                matches!(err, AppError::InvalidInput(_)),
                "expected InvalidInput for cohere id {bad_cohere:?}, got {err:?}"
            );
        }

        assert!(base_path.exists(), "existing model file must survive");
        assert!(
            stt_models::models_dir(dir.path()).is_dir(),
            "models_dir must survive"
        );
    }

    #[tokio::test]
    async fn delete_local_model_rejects_when_exit_committed() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();

        let whisper_path = stt_models::whisper_model_path(dir.path(), "ggml-base.bin");
        std::fs::create_dir_all(whisper_path.parent().unwrap()).unwrap();
        std::fs::write(&whisper_path, b"synthetic").unwrap();

        let cohere_id = stt_models::COHERE_MODEL_IDS[0];
        let cohere_path = stt_models::cohere_model_path(dir.path(), cohere_id).unwrap();
        std::fs::create_dir_all(&cohere_path).unwrap();
        std::fs::write(cohere_path.join("sentinel"), b"synthetic").unwrap();

        let registry = ModelDownloadRegistry::default();
        let shutting_down = Arc::new(AtomicBool::new(true));
        let predicate = || shutting_down.load(Ordering::SeqCst);

        let err_whisper = delete_local_model_with_registry(&state, &registry, "base", predicate)
            .await
            .expect_err("whisper delete must be refused during shutdown");
        assert!(
            matches!(err_whisper, AppError::InvalidInput(_)),
            "expected InvalidInput, got {err_whisper:?}"
        );
        assert!(whisper_path.exists());

        let err_cohere = delete_local_model_with_registry(&state, &registry, cohere_id, predicate)
            .await
            .expect_err("cohere delete must be refused during shutdown");
        assert!(
            matches!(err_cohere, AppError::InvalidInput(_)),
            "expected InvalidInput, got {err_cohere:?}"
        );
        assert!(cohere_path.join("sentinel").exists());

        // TOCTOU re-check: shutdown flips to true while waiting on `sharing_lifecycle`.
        shutting_down.store(false, Ordering::SeqCst);
        {
            let lifecycle_guard = state.sharing_lifecycle.lock().await;
            let deletion = delete_local_model_with_registry(&state, &registry, "base", predicate);
            tokio::pin!(deletion);
            tokio::select! {
                outcome = &mut deletion => {
                    panic!("deletion ran while sharing_lifecycle was held: {outcome:?}");
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
            shutting_down.store(true, Ordering::SeqCst);
            drop(lifecycle_guard);
            let err_toctou = deletion
                .await
                .expect_err("shutdown flip during lifecycle wait must abort deletion");
            assert!(matches!(err_toctou, AppError::InvalidInput(_)));
            assert!(whisper_path.exists());
        }

        // Once shutdown clears (e.g. a refused quit), deletion works again.
        shutting_down.store(false, Ordering::SeqCst);
        delete_local_model_with_registry(&state, &registry, "base", predicate)
            .await
            .unwrap();
        assert!(!whisper_path.exists());
        delete_local_model_with_registry(&state, &registry, cohere_id, predicate)
            .await
            .unwrap();
        assert!(!cohere_path.exists());
    }

    #[tokio::test]
    async fn delete_local_model_rejects_during_active_recording_pipeline_or_translation() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();

        let whisper_path = stt_models::whisper_model_path(dir.path(), "ggml-base.bin");
        std::fs::create_dir_all(whisper_path.parent().unwrap()).unwrap();
        std::fs::write(&whisper_path, b"synthetic").unwrap();

        let c1_entry = &stt_models::COMMUNITY1_CATALOG[0];
        let c1_path = stt_models::community1_model_path(dir.path(), c1_entry.filename);
        std::fs::create_dir_all(c1_path.parent().unwrap()).unwrap();
        std::fs::write(&c1_path, b"synthetic").unwrap();

        let cohere_id = stt_models::COHERE_MODEL_IDS[0];
        let cohere_path = stt_models::cohere_model_path(dir.path(), cohere_id).unwrap();
        std::fs::create_dir_all(&cohere_path).unwrap();
        std::fs::write(cohere_path.join("sentinel"), b"synthetic").unwrap();

        // 1. Active medical recording / live capture (`recording_active == true`).
        *state.recording_active.lock().await = true;
        for id in ["base", c1_entry.id, cohere_id] {
            let err = delete_local_model_for_test(&state, id)
                .await
                .expect_err("must reject delete while recording_active");
            assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
        }
        *state.recording_active.lock().await = false;

        // 2. Active transcription or pipeline job (`pipeline_cancels` non-empty).
        state
            .pipeline_cancels
            .lock()
            .unwrap()
            .insert("rec-1".into(), CancellationToken::new());
        for id in ["base", c1_entry.id, cohere_id] {
            let err = delete_local_model_for_test(&state, id)
                .await
                .expect_err("must reject delete while pipeline/transcription is active");
            assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
        }
        state.pipeline_cancels.lock().unwrap().clear();

        // 3. Active translation utterance (`in_flight > 0`).
        {
            let tr = state.translation.lock().await;
            tr.in_flight.store(1, std::sync::atomic::Ordering::SeqCst);
        }
        for id in ["base", cohere_id] {
            let err = delete_local_model_for_test(&state, id)
                .await
                .expect_err("must reject delete while translation utterance is in flight");
            assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
        }
        {
            let tr = state.translation.lock().await;
            tr.in_flight.store(0, std::sync::atomic::Ordering::SeqCst);
        }

        // 4. Active translation capture slot (`Processing`).
        {
            let mut tr = state.translation.lock().await;
            tr.capture = crate::state::TranslationCaptureSlot::Processing {
                speaker: medical_translation::session::Speaker::Provider,
                wav_path: dir.path().join("utterance.wav"),
                cancel_requested: false,
                mic_stopping: false,
            };
        }
        let err = delete_local_model_for_test(&state, "base")
            .await
            .expect_err("must reject delete while translation capture is Processing");
        assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");

        // 5. `StoppedPendingRetry` with `in_flight == 0` is idle (not running STT)
        //    and must allow deletion once live work is cleared.
        {
            let mut tr = state.translation.lock().await;
            tr.capture = crate::state::TranslationCaptureSlot::StoppedPendingRetry(
                crate::state::StoppedTranslationCapture {
                    wav_path: dir.path().join("utterance.wav"),
                    speaker: medical_translation::session::Speaker::Provider,
                    capture_secs: 2.0,
                    started_at_ms: 0,
                    no_speech_signal: false,
                    stream_error: None,
                },
            );
        }
        assert!(whisper_path.exists());
        assert!(c1_path.exists());
        assert!(cohere_path.join("sentinel").exists());

        delete_local_model_for_test(&state, "base").await.unwrap();
        delete_local_model_for_test(&state, c1_entry.id)
            .await
            .unwrap();
        delete_local_model_for_test(&state, cohere_id)
            .await
            .unwrap();
        assert!(!whisper_path.exists());
        assert!(!c1_path.exists());
        assert!(!cohere_path.exists());
    }

    #[tokio::test]
    async fn delete_local_model_rejects_during_active_download_and_concurrent_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();

        let whisper_path = stt_models::whisper_model_path(dir.path(), "ggml-base.bin");
        std::fs::create_dir_all(whisper_path.parent().unwrap()).unwrap();
        std::fs::write(&whisper_path, b"synthetic").unwrap();

        let cohere_id = stt_models::COHERE_MODEL_IDS[0];
        let cohere_path = stt_models::cohere_model_path(dir.path(), cohere_id).unwrap();
        std::fs::create_dir_all(&cohere_path).unwrap();
        std::fs::write(cohere_path.join("sentinel"), b"synthetic").unwrap();

        let registry = ModelDownloadRegistry::default();

        // Active download blocks delete (both untagged and dir-scoped).
        let dl_whisper = registry.try_acquire("base").expect("acquire whisper dl");
        let err = delete_local_model_with_registry_for_test(&state, &registry, "base")
            .await
            .expect_err("delete must fail while model is downloading");
        assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
        assert!(whisper_path.exists());
        drop(dl_whisper);

        let dl_cohere = registry
            .try_acquire_in_dir(&state.data_dir, cohere_id)
            .expect("acquire cohere dl");
        let err = delete_local_model_with_registry_for_test(&state, &registry, cohere_id)
            .await
            .expect_err("cohere delete must fail while cohere model is downloading");
        assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
        assert!(cohere_path.join("sentinel").exists());
        drop(dl_cohere);

        // Active delete blocks concurrent delete AND concurrent download.
        let del_guard = registry
            .try_acquire_delete(&state.data_dir, "base")
            .expect("acquire delete slot");
        assert!(
            matches!(
                delete_local_model_with_registry_for_test(&state, &registry, "base").await,
                Err(AppError::InvalidInput(_))
            ),
            "concurrent delete for same model_id must fail"
        );
        assert!(
            matches!(registry.try_acquire("base"), Err(AppError::InvalidInput(_))),
            "download must fail while model is being deleted"
        );
        assert!(
            matches!(
                registry.try_acquire_in_dir(&state.data_dir, "base"),
                Err(AppError::InvalidInput(_))
            ),
            "dir-scoped download must fail while model is being deleted"
        );
        // Cancel helpers ignore delete slots.
        assert!(!registry.cancel("base").unwrap());
        assert_eq!(registry.cancel_all(), 0);
        drop(del_guard);

        // Once the slot is released, deletion succeeds.
        delete_local_model_with_registry_for_test(&state, &registry, "base")
            .await
            .unwrap();
        assert!(!whisper_path.exists());
    }

    #[tokio::test]
    async fn delete_local_model_removes_valid_sidecars_and_leaves_other_models_intact() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();

        let whisper_dir = stt_models::whisper_dir(dir.path());
        std::fs::create_dir_all(&whisper_dir).unwrap();

        let base = whisper_dir.join("ggml-base.bin");
        let base_part = whisper_dir.join("ggml-base.bin.part");
        let base_tmp = whisper_dir.join("ggml-base.bin.tmp");
        let base_tmp_uuid = whisper_dir.join("ggml-base.bin.tmp.1234-5678");
        let small = whisper_dir.join("ggml-small.bin");
        let small_part = whisper_dir.join("ggml-small.bin.part");

        for p in [
            &base,
            &base_part,
            &base_tmp,
            &base_tmp_uuid,
            &small,
            &small_part,
        ] {
            std::fs::write(p, b"synthetic").unwrap();
        }

        delete_local_model_for_test(&state, "base").await.unwrap();

        assert!(!base.exists());
        assert!(!base_part.exists());
        assert!(!base_tmp.exists());
        assert!(!base_tmp_uuid.exists());
        assert!(small.exists(), "unrelated model file must remain intact");
        assert!(
            small_part.exists(),
            "unrelated model sidecar must remain intact"
        );
        assert!(whisper_dir.is_dir(), "whisper_dir must remain intact");
        assert!(
            stt_models::models_dir(dir.path()).is_dir(),
            "models_dir must remain intact"
        );
    }

    #[tokio::test]
    async fn delete_local_model_handles_legacy_pyannote_and_never_leaks_paths_in_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();

        let seg_path = stt_models::pyannote_model_path(dir.path(), "segmentation-3.0.onnx");
        std::fs::create_dir_all(seg_path.parent().unwrap()).unwrap();
        std::fs::write(&seg_path, b"synthetic").unwrap();

        delete_local_model_for_test(&state, "pyannote-segmentation")
            .await
            .unwrap();
        assert!(!seg_path.exists());

        // Second delete on missing file returns Err without leaking raw filesystem paths.
        let err = delete_local_model_for_test(&state, "pyannote-segmentation")
            .await
            .expect_err("missing pyannote file must return Err");
        let dir_str = dir.path().to_string_lossy();
        assert!(
            !err.to_string().contains(dir_str.as_ref()),
            "error message must never leak raw data_dir path: {err}"
        );

        // Non-file artifact (directory placed at model file path) is rejected cleanly.
        std::fs::create_dir_all(&seg_path).unwrap();
        let err_dir = delete_local_model_for_test(&state, "pyannote-segmentation")
            .await
            .expect_err("directory at file artifact path must be rejected");
        assert!(
            matches!(err_dir, AppError::InvalidInput(_)),
            "expected InvalidInput, got {err_dir:?}"
        );
        assert!(seg_path.is_dir(), "directory artifact must not be deleted");
        assert!(
            !err_dir.to_string().contains(dir_str.as_ref()),
            "error message must never leak raw data_dir path: {err_dir}"
        );
    }

    #[tokio::test]
    async fn delete_local_model_rejects_pyannote_when_diarizer_pool_busy() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.data_dir = dir.path().to_owned();

        let seg_path = stt_models::pyannote_model_path(dir.path(), "segmentation-3.0.onnx");
        let seg_part = seg_path.with_file_name("segmentation-3.0.onnx.part");
        std::fs::create_dir_all(seg_path.parent().unwrap()).unwrap();
        std::fs::write(&seg_path, b"synthetic").unwrap();
        std::fs::write(&seg_part, b"partial").unwrap();

        let registry = ModelDownloadRegistry::default();
        let err = delete_local_model_inner(
            &state,
            &registry,
            "pyannote-segmentation",
            || false,
            || false,
        )
        .await
        .expect_err("busy diarizer session pool must block pyannote deletion");
        assert!(
            matches!(err, AppError::InvalidInput(_)),
            "expected InvalidInput when diarizer pool is busy, got {err:?}"
        );
        assert!(seg_path.exists(), "pyannote model must survive when busy");
        assert!(seg_part.exists(), "pyannote sidecar must survive when busy");

        // Once the diarizer pool is idle and clears, deletion succeeds.
        delete_local_model_inner(
            &state,
            &registry,
            "pyannote-segmentation",
            || false,
            || true,
        )
        .await
        .unwrap();
        assert!(!seg_path.exists());
        assert!(!seg_part.exists());
    }

    #[test]
    fn windows_reparse_point_attribute_detection() {
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
        const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0020;

        assert!(windows_attrs_is_reparse_point(
            WIN_FILE_ATTRIBUTE_REPARSE_POINT
        ));
        assert!(windows_attrs_is_reparse_point(
            FILE_ATTRIBUTE_DIRECTORY | WIN_FILE_ATTRIBUTE_REPARSE_POINT
        ));
        assert!(!windows_attrs_is_reparse_point(0));
        assert!(!windows_attrs_is_reparse_point(FILE_ATTRIBUTE_DIRECTORY));
        assert!(!windows_attrs_is_reparse_point(FILE_ATTRIBUTE_ARCHIVE));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_local_model_rejects_symlinks_and_containment_escapes() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("victim.txt");
        std::fs::write(&outside_file, b"do not delete").unwrap();
        let outside_dir = outside.path().join("victim_dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_dir_sentinel = outside_dir.join("ggml-base.bin");
        std::fs::write(&outside_dir_sentinel, b"do not delete").unwrap();

        // (a) Symlinked model file pointing outside models_dir.
        {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    AppConfig::default(),
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            let target = stt_models::whisper_model_path(dir.path(), "ggml-base.bin");
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            symlink(&outside_file, &target).unwrap();

            let err = delete_local_model_for_test(&state, "base")
                .await
                .expect_err("symlinked model file must be rejected");
            assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
            assert!(outside_file.exists(), "symlink target must survive");
            assert!(
                std::fs::symlink_metadata(&target)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlink itself must not be removed"
            );
        }

        // (b) Dangling symlink at model file path.
        {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    AppConfig::default(),
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            let target = stt_models::whisper_model_path(dir.path(), "ggml-base.bin");
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            symlink(outside.path().join("missing-target"), &target).unwrap();

            let err = delete_local_model_for_test(&state, "base")
                .await
                .expect_err("dangling symlink must be rejected");
            assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
            assert!(std::fs::symlink_metadata(&target).is_ok());
        }

        // (c) Symlinked model family directory (`models/whisper` -> outside_dir).
        {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    AppConfig::default(),
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            std::fs::create_dir_all(stt_models::models_dir(dir.path())).unwrap();
            symlink(&outside_dir, stt_models::whisper_dir(dir.path())).unwrap();

            let err = delete_local_model_for_test(&state, "base")
                .await
                .expect_err("symlinked whisper subdir must be rejected");
            assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
            assert!(outside_dir_sentinel.exists());
        }

        // (d) Symlinked `models` directory (`models` -> outside/models_outside).
        {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    AppConfig::default(),
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            let outside_models = outside.path().join("outside_models");
            std::fs::create_dir_all(outside_models.join("whisper")).unwrap();
            let outside_model_file = outside_models.join("whisper/ggml-base.bin");
            std::fs::write(&outside_model_file, b"do not delete").unwrap();
            symlink(&outside_models, stt_models::models_dir(dir.path())).unwrap();

            let err = delete_local_model_for_test(&state, "base")
                .await
                .expect_err("symlinked models_dir must be rejected");
            assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
            assert!(outside_model_file.exists());
        }

        // (e) Real model file with symlinked `.part` sidecar — fails fast
        //     BEFORE deleting the main file (no partial silent failure).
        {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    AppConfig::default(),
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            let target = stt_models::whisper_model_path(dir.path(), "ggml-base.bin");
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, b"real model").unwrap();
            let part = target.with_file_name("ggml-base.bin.part");
            symlink(&outside_file, &part).unwrap();

            let err = delete_local_model_for_test(&state, "base")
                .await
                .expect_err("symlinked .part sidecar must be rejected");
            assert!(matches!(err, AppError::InvalidInput(_)), "got {err:?}");
            assert!(target.exists(), "main model must not be partially deleted");
            assert!(outside_file.exists(), "sidecar symlink target must survive");
        }

        // (f) Symlinked Cohere model directory.
        {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    AppConfig::default(),
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            let cohere_id = stt_models::COHERE_MODEL_IDS[0];
            let cohere_path = stt_models::cohere_model_path(dir.path(), cohere_id).unwrap();
            std::fs::create_dir_all(cohere_path.parent().unwrap()).unwrap();
            symlink(&outside_dir, &cohere_path).unwrap();

            assert!(
                delete_local_model_for_test(&state, cohere_id)
                    .await
                    .is_err(),
                "symlinked cohere model dir must be rejected"
            );
            assert!(outside_dir_sentinel.exists());
        }

        // (g) Cohere model directory containing a nested symlink.
        {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    AppConfig::default(),
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            let cohere_id = stt_models::COHERE_MODEL_IDS[0];
            let cohere_path = stt_models::cohere_model_path(dir.path(), cohere_id).unwrap();
            std::fs::create_dir_all(&cohere_path).unwrap();
            symlink(&outside_file, cohere_path.join("escaped.link")).unwrap();

            assert!(
                delete_local_model_for_test(&state, cohere_id)
                    .await
                    .is_err(),
                "cohere dir containing nested symlink must be rejected"
            );
            assert!(outside_file.exists());
            assert!(cohere_path.exists());
        }

        // (h) Symlinked Cohere runtime directory (`bin/cohere`).
        {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    AppConfig::default(),
                    "synthetic",
                )
                .await;
            state.data_dir = dir.path().to_owned();
            let runtime_dir = dir.path().join("bin/cohere");
            std::fs::create_dir_all(runtime_dir.parent().unwrap()).unwrap();
            symlink(&outside_dir, &runtime_dir).unwrap();

            assert!(
                delete_local_model_for_test(&state, stt_models::COHERE_RUNTIME_ID)
                    .await
                    .is_err(),
                "symlinked cohere runtime dir must be rejected"
            );
            assert!(outside_dir_sentinel.exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_local_model_protects_sharing_whisper_model_across_canonical_paths() {
        use std::os::unix::fs::symlink;

        let real_root = tempfile::tempdir().unwrap();
        let alias_parent = tempfile::tempdir().unwrap();
        let alias_root = alias_parent.path().join("data_link");
        symlink(real_root.path(), &alias_root).unwrap();

        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        // AppState accesses data_dir via alias path while SharingConfig holds
        // the canonical real path (mirrors macOS `/var` vs `/private/var`).
        state.data_dir = alias_root.clone();

        let whisper_model = stt_models::whisper_model_path(
            real_root.path(),
            stt_models::whisper_model_filename("large-v3-turbo").unwrap(),
        );
        std::fs::create_dir_all(whisper_model.parent().unwrap()).unwrap();
        std::fs::write(&whisper_model, b"synthetic").unwrap();
        let canon_whisper = std::fs::canonicalize(&whisper_model).unwrap();

        let sharing = medical_sharing::SharingConfig {
            token_store_path: real_root.path().join("tokens.db"),
            token_store_key: [7; 32],
            whisper_model_path: canon_whisper,
            ..Default::default()
        };
        *state.sharing.write().await = Some(std::sync::Arc::new(
            medical_sharing::SharingService::new(sharing).unwrap(),
        ));

        assert!(
            delete_local_model_for_test(&state, "large-v3-turbo")
                .await
                .is_err(),
            "canonical path match must still protect Office Sharing's whisper model"
        );
        assert!(whisper_model.exists());
    }
}
