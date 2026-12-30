//! Tauri command for OCR document processing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use medical_core::error::{AppError, AppResult};
use medical_processing::ocr::{self, OcrError, OcrPageResult};
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

/// Maximum number of files accepted in a single OCR batch. Guards against
/// unbounded processing time from accidental large drops.
const MAX_BATCH_FILES: usize = 25;

/// Active OCR batch cancellation registry so shutdown or future UI cancel
/// triggers can abort in-flight multi-file / multi-page OCR batches cleanly.
static NEXT_OCR_BATCH_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_OCR_BATCHES: LazyLock<Mutex<HashMap<u64, CancellationToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) struct ActiveOcrBatchGuard {
    id: u64,
}

impl ActiveOcrBatchGuard {
    fn register(token: CancellationToken) -> Self {
        let id = NEXT_OCR_BATCH_ID.fetch_add(1, Ordering::Relaxed);
        let mut map = ACTIVE_OCR_BATCHES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.insert(id, token);
        Self { id }
    }
}

impl Drop for ActiveOcrBatchGuard {
    fn drop(&mut self) {
        let mut map = ACTIVE_OCR_BATCHES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(&self.id);
    }
}

/// Cancel all currently running OCR document batches, returning how many
/// active batches were signalled.
pub fn cancel_active_ocr_batches() -> usize {
    let tokens: Vec<CancellationToken> = {
        let map = ACTIVE_OCR_BATCHES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.values().cloned().collect()
    };
    let count = tokens.len();
    for token in tokens {
        token.cancel();
    }
    count
}

#[cfg(test)]
pub(crate) fn register_test_ocr_batch(token: CancellationToken) -> ActiveOcrBatchGuard {
    ActiveOcrBatchGuard::register(token)
}

/// Cancel any currently running OCR document batches (e.g. when the user
/// clears attachments or switches patients while OCR is still running).
#[tauri::command]
pub fn ocr_cancel() -> usize {
    let cancelled = cancel_active_ocr_batches();
    if cancelled > 0 {
        tracing::info!(
            cancelled_batches = cancelled,
            "ocr_cancel: cancelled active OCR batches"
        );
    }
    cancelled
}

/// Validated `(original_trimmed_path, canonical_path)` pairs.
///
/// The OCR pipeline reads from `canonical_path` (validated via
/// [`crate::commands::validate_user_path`]), while `ocr_documents` maps
/// `OcrPageResult.path` back to `original_trimmed_path` so frontend callers on
/// macOS (`/tmp` → `/private/tmp`) and Windows (`C:\...` → `\\?\C:\...`) match
/// results directly against the path string they supplied.
struct ValidatedOcrPath {
    original: String,
    canonical: String,
}

/// Normalize, bound, and validate IPC-supplied file paths for OCR via
/// [`crate::commands::validate_user_path`] (P1-20).
///
/// Synchronous filesystem validation (`symlink_metadata`, `canonicalize`) —
/// callers in async commands must run this inside `tokio::task::spawn_blocking`.
fn validate_ocr_file_paths_with_originals(
    file_paths: Vec<String>,
) -> AppResult<Vec<ValidatedOcrPath>> {
    let trimmed: Vec<String> = file_paths
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if trimmed.len() > MAX_BATCH_FILES {
        return Err(AppError::Other(format!(
            "Too many files: {} (limit {MAX_BATCH_FILES}). Process in smaller groups.",
            trimmed.len()
        )));
    }
    let mut validated = Vec::with_capacity(trimmed.len());
    for raw in trimmed {
        let canonical = crate::commands::validate_user_path(&raw)?;
        validated.push(ValidatedOcrPath {
            original: raw,
            canonical: canonical.to_string_lossy().into_owned(),
        });
    }
    Ok(validated)
}

#[cfg(test)]
fn validate_ocr_file_paths(file_paths: Vec<String>) -> AppResult<Vec<String>> {
    Ok(validate_ocr_file_paths_with_originals(file_paths)?
        .into_iter()
        .map(|p| p.canonical)
        .collect())
}

/// Convert an [`OcrError`] returned by `ocr::extract_text_cancellable` into an
/// [`AppError`], propagating [`AppError::EndpointOffline`] and
/// [`AppError::Cancelled`] cleanly.
fn map_ocr_error(err: OcrError) -> AppError {
    match err {
        OcrError::EndpointOffline(app_err) => app_err,
        OcrError::Cancelled => AppError::Cancelled,
        other => AppError::Other(format!("OCR failed: {other}")),
    }
}

/// Extract text from document files (PDFs, images, text files, Office docs).
///
/// Files are classified by extension: text files are read directly, images
/// are sent to the configured vision model, PDFs are text-extracted (with
/// selective pdfium rasterization for sparse/scanned pages).
///
/// The OCR model is taken from `config.ocr_model`, falling back to `ai_model`.
#[tauri::command]
pub async fn ocr_documents(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    file_paths: Vec<String>,
) -> AppResult<Vec<OcrPageResult>> {
    // Filter empty/whitespace paths, enforce batch limit, and confine every
    // IPC-supplied path through `validate_user_path` off the async executor.
    let validated =
        tokio::task::spawn_blocking(move || validate_ocr_file_paths_with_originals(file_paths))
            .await
            .map_err(crate::commands::join_err)??;
    if validated.is_empty() {
        return Ok(vec![]);
    }

    let mut canonical_to_original: HashMap<String, String> =
        HashMap::with_capacity(validated.len());
    let mut canonical_paths: Vec<String> = Vec::with_capacity(validated.len());
    for entry in validated {
        canonical_to_original
            .entry(entry.canonical.clone())
            .or_insert(entry.original);
        canonical_paths.push(entry.canonical);
    }

    // Load config to get the OCR model name.
    let config = crate::commands::load_app_config(&state.db, "OCR").await?;
    let ocr_model =
        crate::commands::feature_model_or_global(config.ocr_model.as_deref(), &config.ai_model);
    let provider_name = config.ai_provider.clone();

    let dispatch = crate::commands::providers::capture_ai_dispatch(&state, &provider_name).await?;
    // Preflight the frozen target when any file unconditionally requires the
    // vision model (images). Plain text, Office docs (.docx/.xlsx), and
    // text-selectable PDFs extract locally without contacting the AI server
    // (scanned PDFs still call the frozen `BoundAiProvider` and propagate
    // `AppError::EndpointOffline` on the first unreachable page).
    let needs_vision = canonical_paths.iter().any(|p| {
        std::path::Path::new(p)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "bmp" | "webp" | "tiff" | "tif"
                )
            })
    });
    if needs_vision {
        crate::commands::providers::preflight_ai_dispatch(
            &state,
            medical_core::preflight::CommandKind::Chat,
            &config,
            &dispatch,
        )
        .await?;
    }
    let provider = dispatch.provider;

    // PDFium is initialized lazily inside `process_pdf_file` ONLY when a PDF
    // actually has sparse/scanned pages needing rasterization — digital-only
    // PDFs extract native text without touching the network or dlopen'ing pdfium.
    let cancel = CancellationToken::new();
    let _batch_guard = ActiveOcrBatchGuard::register(cancel.clone());

    let provider_name = provider.name().to_string();
    let app_for_wait = app.clone();
    let observer = std::sync::Arc::new(move |_ev: medical_ai_providers::http_client::WaitEvent| {
        crate::commands::generation::stream::emit_ai_server_busy(
            Some(&app_for_wait),
            &provider_name,
            "busy_retry",
        );
    });
    let mut results = medical_ai_providers::http_client::with_wait_observer(
        observer,
        ocr::extract_text_cancellable(
            &canonical_paths,
            &ocr_model,
            provider,
            Some(state.data_dir.clone()),
            Some(cancel),
        ),
    )
    .await
    .map_err(map_ocr_error)?;

    // Restore caller-supplied path strings so frontend chips match by exact path
    // across macOS (`/tmp` -> `/private/tmp`) and Windows (`\\?\` prefix).
    for result in &mut results {
        if let Some(original) = canonical_to_original.get(&result.path) {
            result.path = original.clone();
        }
    }

    let success_count = results.iter().filter(|r| r.error.is_none()).count();
    let error_count = results.len().saturating_sub(success_count);
    tracing::info!(
        file_count = canonical_paths.len(),
        success_count,
        error_count,
        "ocr_documents complete"
    );

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::error::{OfflineReason, ServiceKind};

    /// P1-20 regression: `ocr_documents` must validate every IPC-supplied path
    /// via `validate_user_path`, rejecting relative paths, blocked system
    /// files, dotfiles, and symlinks.
    #[cfg(unix)]
    #[test]
    fn validate_ocr_file_paths_rejects_unsafe_paths_and_accepts_valid_files() {
        assert!(
            validate_ocr_file_paths(vec!["relative/chart.txt".into()]).is_err(),
            "relative path must be rejected"
        );
        assert!(
            validate_ocr_file_paths(vec!["/etc/hosts".into()]).is_err(),
            "system file must be rejected"
        );

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let good = dir.path().join("lab.txt");
        std::fs::write(&good, "HbA1c 6.2%").unwrap();

        let ssh_dir = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let auth_keys = ssh_dir.join("authorized_keys");
        std::fs::write(&auth_keys, "ssh-ed25519 ...").unwrap();
        assert!(
            validate_ocr_file_paths(vec![
                good.to_string_lossy().into_owned(),
                auth_keys.to_string_lossy().into_owned(),
            ])
            .is_err(),
            "batch containing any blocked path must be rejected"
        );

        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert!(
            validate_ocr_file_paths(vec![link.to_string_lossy().into_owned()]).is_err(),
            "symlink input must be rejected"
        );

        let validated =
            validate_ocr_file_paths(vec!["  ".into(), good.to_string_lossy().into_owned()])
                .expect("valid file should pass");
        assert_eq!(validated.len(), 1);
    }

    #[test]
    fn map_ocr_error_preserves_endpoint_offline_unchanged() {
        let offline = AppError::EndpointOffline {
            service: ServiceKind::AiProvider,
            endpoint: "http://192.168.1.50:11434".into(),
            reason: OfflineReason::ConnectionRefused,
            provider_name: "Ollama".into(),
        };
        let mapped = map_ocr_error(OcrError::EndpointOffline(offline));
        assert!(
            matches!(
                mapped,
                AppError::EndpointOffline {
                    service: ServiceKind::AiProvider,
                    reason: OfflineReason::ConnectionRefused,
                    ..
                }
            ),
            "EndpointOffline must propagate unchanged, got: {mapped:?}"
        );

        let other = map_ocr_error(OcrError::ModelError("bad gateway".into()));
        assert!(matches!(other, AppError::Other(_)));

        let cancelled = map_ocr_error(OcrError::Cancelled);
        assert!(matches!(cancelled, AppError::Cancelled));
    }

    #[test]
    fn active_ocr_batch_registry_tracks_and_cancels_tokens() {
        let token = CancellationToken::new();
        assert!(!token.is_cancelled());
        let guard = ActiveOcrBatchGuard::register(token.clone());
        assert!(ocr_cancel() >= 1);
        assert!(token.is_cancelled());
        drop(guard);
    }
}
