//! Tauri command for OCR document processing.

use medical_core::error::{AppError, AppResult};
use medical_processing::ocr::{self, OcrPageResult};

use crate::state::AppState;

/// Maximum number of files accepted in a single OCR batch. Guards against
/// unbounded processing time from accidental large drops.
const MAX_BATCH_FILES: usize = 25;

/// Normalize, bound, and validate IPC-supplied file paths for OCR via
/// [`crate::commands::validate_user_path`] (P1-20).
fn validate_ocr_file_paths(file_paths: Vec<String>) -> AppResult<Vec<String>> {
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
        validated.push(canonical.to_string_lossy().into_owned());
    }
    Ok(validated)
}

/// Extract text from document files (PDFs, images, text files).
///
/// Files are classified by extension: text files are read directly, images
/// are sent to the configured vision model, PDFs are text-extracted.
///
/// The OCR model is taken from `config.ocr_model`, falling back to `ai_model`.
#[tauri::command]
pub async fn ocr_documents(
    state: tauri::State<'_, AppState>,
    file_paths: Vec<String>,
) -> AppResult<Vec<OcrPageResult>> {
    // Filter empty/whitespace paths, enforce batch limit, and confine every
    // IPC-supplied path through `validate_user_path` (P1-20).
    let file_paths = validate_ocr_file_paths(file_paths)?;
    if file_paths.is_empty() {
        return Ok(vec![]);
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
    // (scanned PDFs still call the frozen `BoundAiProvider` and surface
    // `EndpointOffline` if unreachable).
    let needs_vision = file_paths.iter().any(|p| {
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

    // If the batch contains any PDFs, make sure the pdfium renderer (used to
    // OCR scanned/image-only PDFs) is downloaded + bound. This is lazy + cached:
    // the ~7 MB library is fetched into the app data dir on first use and reused
    // thereafter. Non-PDF batches skip this entirely.
    if file_paths
        .iter()
        .any(|p| p.to_lowercase().ends_with(".pdf"))
        && let Err(e) = ocr::ensure_pdfium_initialized(&state.data_dir).await
    {
        tracing::warn!(error = %e, "pdfium ensure failed; scanned-PDF OCR will report unavailable");
        // Proceed — each scanned PDF will surface PDFIUM_UNAVAILABLE_MSG.
    }

    let results = ocr::extract_text(&file_paths, &ocr_model, provider)
        .await
        .map_err(|e| AppError::Other(format!("OCR failed: {e}")))?;

    tracing::info!(
        file_count = file_paths.len(),
        success_count = results.len(),
        "ocr_documents complete"
    );

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
