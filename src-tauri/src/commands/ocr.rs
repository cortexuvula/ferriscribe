//! Tauri command for OCR document processing.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use medical_core::error::{AppError, AppResult};
use medical_processing::ocr::{self, OcrError, OcrPageResult};
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

/// Maximum number of files accepted in a single OCR batch. Guards against
/// unbounded processing time from accidental large drops.
const MAX_BATCH_FILES: usize = 25;

/// Upper bound on caller-supplied `batch_id` length (UUIDs are 36 chars).
const MAX_BATCH_ID_LEN: usize = 64;

/// Lifetime of a pre-registration scoped cancel tombstone in `pending_cancels`.
/// Covers the IPC scheduling race where synchronous `ocr_cancel(batch_id)`
/// arrives before async `ocr_documents(..., batch_id)` registers its token.
const PENDING_CANCEL_TTL: Duration = Duration::from_secs(30);

/// Maximum number of pre-registration cancel tombstones retained at once.
const MAX_PENDING_CANCELS: usize = 64;

struct ActiveOcrBatch {
    batch_id: Option<String>,
    token: CancellationToken,
}

struct OcrBatchRegistryInner {
    next_id: u64,
    batches: HashMap<u64, ActiveOcrBatch>,
    pending_cancels: HashMap<String, Instant>,
}

impl OcrBatchRegistryInner {
    fn prune_expired_pending_cancels(&mut self, now: Instant) {
        self.pending_cancels.retain(|_, recorded_at| {
            now.saturating_duration_since(*recorded_at) < PENDING_CANCEL_TTL
        });
    }

    fn record_pending_cancel(&mut self, batch_id: String, now: Instant) {
        self.prune_expired_pending_cancels(now);
        if let Some(existing) = self.pending_cancels.get_mut(&batch_id) {
            *existing = now;
            return;
        }
        if self.pending_cancels.len() >= MAX_PENDING_CANCELS
            && let Some(oldest_key) = self
                .pending_cancels
                .iter()
                .min_by_key(|(_, recorded_at)| **recorded_at)
                .map(|(k, _)| k.clone())
        {
            self.pending_cancels.remove(&oldest_key);
        }
        self.pending_cancels.insert(batch_id, now);
    }
}

struct OcrBatchRegistry {
    inner: Mutex<OcrBatchRegistryInner>,
}

impl OcrBatchRegistry {
    fn new() -> Self {
        Self {
            inner: Mutex::new(OcrBatchRegistryInner {
                next_id: 1,
                batches: HashMap::new(),
                pending_cancels: HashMap::new(),
            }),
        }
    }

    fn register(
        self: &Arc<Self>,
        batch_id: Option<String>,
        token: CancellationToken,
    ) -> ActiveOcrBatchGuard {
        self.register_at(batch_id, token, Instant::now())
    }

    fn register_at(
        self: &Arc<Self>,
        batch_id: Option<String>,
        token: CancellationToken,
        now: Instant,
    ) -> ActiveOcrBatchGuard {
        let batch_id = normalize_batch_id(batch_id);
        let (id, pending_hit) = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.prune_expired_pending_cancels(now);
            let pending_hit = batch_id
                .as_deref()
                .and_then(|id| inner.pending_cancels.remove(id))
                .is_some();
            let id = inner.next_id;
            inner.next_id = inner.next_id.wrapping_add(1);
            inner.batches.insert(
                id,
                ActiveOcrBatch {
                    batch_id,
                    token: token.clone(),
                },
            );
            (id, pending_hit)
        };
        if pending_hit {
            token.cancel();
        }
        ActiveOcrBatchGuard {
            registry: Arc::clone(self),
            id,
        }
    }

    fn remove(&self, id: u64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.batches.remove(&id);
    }

    fn cancel_all(&self) -> usize {
        let tokens: Vec<CancellationToken> = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner
                .batches
                .values()
                .filter(|entry| !entry.token.is_cancelled())
                .map(|entry| entry.token.clone())
                .collect()
        };
        let count = tokens.len();
        for token in tokens {
            token.cancel();
        }
        count
    }

    fn cancel_by_id(&self, batch_id: &str) -> usize {
        self.cancel_by_id_at(batch_id, Instant::now())
    }

    fn cancel_by_id_at(&self, batch_id: &str, now: Instant) -> usize {
        if !is_valid_batch_id(batch_id) {
            return 0;
        }
        let tokens: Vec<CancellationToken> = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut has_matching_active = false;
            let mut tokens = Vec::new();
            for entry in inner.batches.values() {
                if entry.batch_id.as_deref() == Some(batch_id) {
                    has_matching_active = true;
                    if !entry.token.is_cancelled() {
                        tokens.push(entry.token.clone());
                    }
                }
            }
            if !has_matching_active {
                inner.record_pending_cancel(batch_id.to_string(), now);
            }
            tokens
        };
        let count = tokens.len();
        for token in tokens {
            token.cancel();
        }
        count
    }

    #[cfg(test)]
    fn active_count(&self) -> usize {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.batches.len()
    }

    #[cfg(test)]
    fn pending_cancel_count(&self) -> usize {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.pending_cancels.len()
    }
}

fn is_valid_batch_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_BATCH_ID_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn normalize_batch_id(raw: Option<String>) -> Option<String> {
    raw.filter(|s| is_valid_batch_id(s))
}

/// Active OCR batch cancellation registry so shutdown or scoped UI cancel
/// triggers can abort in-flight multi-file / multi-page OCR batches cleanly.
static ACTIVE_OCR_BATCHES: LazyLock<Arc<OcrBatchRegistry>> =
    LazyLock::new(|| Arc::new(OcrBatchRegistry::new()));

pub(crate) struct ActiveOcrBatchGuard {
    registry: Arc<OcrBatchRegistry>,
    id: u64,
}

impl Drop for ActiveOcrBatchGuard {
    fn drop(&mut self) {
        self.registry.remove(self.id);
    }
}

/// Cancel all currently running OCR document batches, returning how many
/// active batches were signalled. Used during application shutdown.
pub fn cancel_active_ocr_batches() -> usize {
    ACTIVE_OCR_BATCHES.cancel_all()
}

#[cfg(test)]
pub(crate) fn register_test_ocr_batch(token: CancellationToken) -> ActiveOcrBatchGuard {
    ACTIVE_OCR_BATCHES.register(None, token)
}

fn ocr_cancel_in_registry(registry: &OcrBatchRegistry, batch_id: Option<String>) -> usize {
    match batch_id {
        Some(raw) => {
            let Some(normalized) = normalize_batch_id(Some(raw)) else {
                return 0;
            };
            let cancelled = registry.cancel_by_id(&normalized);
            if cancelled > 0 {
                tracing::info!(
                    scoped = true,
                    cancelled_batches = cancelled,
                    "ocr_cancel: cancelled scoped OCR batch"
                );
            }
            cancelled
        }
        None => {
            let cancelled = registry.cancel_all();
            if cancelled > 0 {
                tracing::info!(
                    scoped = false,
                    cancelled_batches = cancelled,
                    "ocr_cancel: cancelled all active OCR batches"
                );
            }
            cancelled
        }
    }
}

/// Cancel currently running OCR document batches (e.g. when the user clears
/// attachments, removes loading chips, or switches patients/tabs mid-OCR).
///
/// When `batch_id` is provided, only batches registered with that exact ID
/// are cancelled so one tab cannot cancel OCR running in another tab. When
/// `batch_id` is omitted (`None`), all active batches are cancelled for
/// backwards compatibility.
#[tauri::command]
pub fn ocr_cancel(batch_id: Option<String>) -> usize {
    ocr_cancel_in_registry(&ACTIVE_OCR_BATCHES, batch_id)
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

#[cfg(all(test, unix))]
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
    batch_id: Option<String>,
) -> AppResult<Vec<OcrPageResult>> {
    // Register the cancellation token up front (before any `.await`) so a fast
    // scoped `ocr_cancel(batch_id)` during path validation, config load, or
    // provider preflight still aborts this batch cleanly.
    let normalized_batch_id = normalize_batch_id(batch_id);
    let cancel = CancellationToken::new();
    let _batch_guard = ACTIVE_OCR_BATCHES.register(normalized_batch_id.clone(), cancel.clone());
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // Filter empty/whitespace paths, enforce batch limit, and confine every
    // IPC-supplied path through `validate_user_path` off the async executor.
    let validated =
        tokio::task::spawn_blocking(move || validate_ocr_file_paths_with_originals(file_paths))
            .await
            .map_err(crate::commands::join_err)??;
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }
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
    let config = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::load_app_config(&state.db, "OCR") => res?,
    };
    let ocr_model =
        crate::commands::feature_model_or_global(config.ocr_model.as_deref(), &config.ai_model);
    let provider_name = config.ai_provider.clone();

    let dispatch = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::capture_ai_dispatch(&state, &provider_name) => res?,
    };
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
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::Cancelled),
            res = crate::commands::providers::preflight_ai_dispatch(
                &state,
                medical_core::preflight::CommandKind::Chat,
                &config,
                &dispatch,
            ) => res?,
        };
    }
    let provider = dispatch.provider;

    // PDFium is initialized lazily inside `process_pdf_file` ONLY when a PDF
    // actually has sparse/scanned pages needing rasterization — digital-only
    // PDFs extract native text without touching the network or dlopen'ing pdfium.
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
        scoped = normalized_batch_id.is_some(),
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
        let _serial = medical_security::keychain::serial_test_lock();
        let token = CancellationToken::new();
        assert!(!token.is_cancelled());
        let guard = ACTIVE_OCR_BATCHES.register(None, token.clone());
        assert_eq!(ocr_cancel(None), 1);
        assert!(token.is_cancelled());
        drop(guard);

        let scoped_token = CancellationToken::new();
        let scoped_guard = ACTIVE_OCR_BATCHES.register(
            Some("global-entrypoint-scoped-test".into()),
            scoped_token.clone(),
        );
        assert_eq!(ocr_cancel(Some("global-entrypoint-scoped-test".into())), 1);
        assert!(scoped_token.is_cancelled());
        drop(scoped_guard);
    }

    #[test]
    fn scoped_ocr_cancel_cancels_only_matching_batch() {
        let registry = Arc::new(OcrBatchRegistry::new());
        let tab_a = CancellationToken::new();
        let tab_b = CancellationToken::new();
        let unscoped = CancellationToken::new();

        let guard_a = registry.register(Some("batch-tab-a".into()), tab_a.clone());
        let guard_b = registry.register(Some("batch-tab-b".into()), tab_b.clone());
        let guard_u = registry.register(None, unscoped.clone());
        assert_eq!(registry.active_count(), 3);

        // Cancelling tab A must ONLY cancel tab A's token.
        assert_eq!(
            ocr_cancel_in_registry(&registry, Some("batch-tab-a".into())),
            1
        );
        assert!(tab_a.is_cancelled());
        assert!(
            !tab_b.is_cancelled(),
            "cancelling tab A must not cancel tab B"
        );
        assert!(
            !unscoped.is_cancelled(),
            "scoped cancel must not cancel unscoped batches"
        );

        // Re-cancelling an already-cancelled batch while its guard is still alive returns 0
        // and does not record a pending tombstone.
        assert_eq!(
            ocr_cancel_in_registry(&registry, Some("batch-tab-a".into())),
            0
        );
        assert_eq!(registry.pending_cancel_count(), 0);

        // Dropping guard A cleans up its slot; tab B can still be cancelled independently.
        drop(guard_a);
        assert_eq!(registry.active_count(), 2);
        assert_eq!(
            ocr_cancel_in_registry(&registry, Some("batch-tab-b".into())),
            1
        );
        assert!(tab_b.is_cancelled());
        assert!(!unscoped.is_cancelled());

        drop(guard_b);
        drop(guard_u);
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn stale_empty_and_unknown_batch_ids_never_cancel_other_batches() {
        let registry = Arc::new(OcrBatchRegistry::new());

        // Sequential run 1 completes and drops its guard.
        let run_1 = CancellationToken::new();
        let guard_1 = registry.register(Some("run-1".into()), run_1.clone());
        drop(guard_1);
        assert_eq!(registry.active_count(), 0);

        // Run 2 starts in the same tab with a distinct batch ID.
        let run_2 = CancellationToken::new();
        let guard_2 = registry.register(Some("run-2".into()), run_2.clone());

        // A stale cancel for run-1 must return 0 and leave run-2 running.
        assert_eq!(ocr_cancel_in_registry(&registry, Some("run-1".into())), 0);
        assert!(!run_2.is_cancelled());

        // Empty / whitespace / invalid / overlong explicit batch_id must NEVER fall back
        // to global cancel and must not insert pending cancel tombstones.
        assert_eq!(ocr_cancel_in_registry(&registry, Some("".into())), 0);
        assert_eq!(ocr_cancel_in_registry(&registry, Some("   ".into())), 0);
        assert_eq!(ocr_cancel_in_registry(&registry, Some("bad\nid".into())), 0);
        assert_eq!(
            ocr_cancel_in_registry(&registry, Some("x".repeat(MAX_BATCH_ID_LEN + 1))),
            0
        );
        assert_eq!(
            ocr_cancel_in_registry(&registry, Some("unknown-id".into())),
            0
        );
        assert!(!run_2.is_cancelled());
        assert_eq!(registry.pending_cancel_count(), 2);

        drop(guard_2);
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn pre_registration_cancel_cancels_on_register_and_consumes_tombstone() {
        let registry = Arc::new(OcrBatchRegistry::new());
        let unrelated = CancellationToken::new();
        let guard_unrelated = registry.register(Some("other-tab".into()), unrelated.clone());

        // Synchronous `ocr_cancel(batch_id)` arrives before async `ocr_documents` registers.
        assert_eq!(
            ocr_cancel_in_registry(&registry, Some("fast-cancel-batch".into())),
            0
        );
        assert!(!unrelated.is_cancelled());
        assert_eq!(registry.pending_cancel_count(), 1);

        // Registering the matching batch consumes the tombstone and cancels immediately.
        let token_1 = CancellationToken::new();
        let guard_1 = registry.register(Some("fast-cancel-batch".into()), token_1.clone());
        assert!(token_1.is_cancelled());
        assert_eq!(registry.pending_cancel_count(), 0);
        assert!(!unrelated.is_cancelled());
        drop(guard_1);

        // Single-use consumption: a later registration with the same ID is NOT poisoned.
        let token_2 = CancellationToken::new();
        let guard_2 = registry.register(Some("fast-cancel-batch".into()), token_2.clone());
        assert!(!token_2.is_cancelled());
        drop(guard_2);
        drop(guard_unrelated);
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn pre_registration_cancel_expires_after_ttl() {
        let registry = Arc::new(OcrBatchRegistry::new());
        let t0 = Instant::now();

        // Still active just before TTL expires.
        assert_eq!(registry.cancel_by_id_at("just-in-time", t0), 0);
        let token_live = CancellationToken::new();
        let guard_live = registry.register_at(
            Some("just-in-time".into()),
            token_live.clone(),
            t0 + PENDING_CANCEL_TTL - Duration::from_millis(1),
        );
        assert!(token_live.is_cancelled());
        assert_eq!(registry.pending_cancel_count(), 0);
        drop(guard_live);

        // Expired once age reaches PENDING_CANCEL_TTL.
        assert_eq!(registry.cancel_by_id_at("expired-batch", t0), 0);
        assert_eq!(registry.pending_cancel_count(), 1);
        let token_expired = CancellationToken::new();
        let guard_expired = registry.register_at(
            Some("expired-batch".into()),
            token_expired.clone(),
            t0 + PENDING_CANCEL_TTL,
        );
        assert!(!token_expired.is_cancelled());
        assert_eq!(registry.pending_cancel_count(), 0);
        drop(guard_expired);
    }

    #[test]
    fn pending_cancels_enforces_capacity_and_evicts_expired_before_oldest() {
        // Part 1: at cap with all live entries, oldest entry is evicted first.
        let registry = Arc::new(OcrBatchRegistry::new());
        let t0 = Instant::now();
        for i in 0..MAX_PENDING_CANCELS {
            let id = format!("batch-{i}");
            assert_eq!(
                registry.cancel_by_id_at(&id, t0 + Duration::from_millis(i as u64)),
                0
            );
        }
        assert_eq!(registry.pending_cancel_count(), MAX_PENDING_CANCELS);

        // Adding one more live entry evicts `batch-0` (oldest) while keeping capacity bounded.
        let t_overflow = t0 + Duration::from_millis(MAX_PENDING_CANCELS as u64);
        assert_eq!(registry.cancel_by_id_at("batch-overflow", t_overflow), 0);
        assert_eq!(registry.pending_cancel_count(), MAX_PENDING_CANCELS);

        let evicted_token = CancellationToken::new();
        let g_evicted = registry.register_at(
            Some("batch-0".into()),
            evicted_token.clone(),
            t_overflow + Duration::from_millis(1),
        );
        assert!(
            !evicted_token.is_cancelled(),
            "oldest tombstone should have been evicted at capacity"
        );
        drop(g_evicted);

        let kept_oldest_token = CancellationToken::new();
        let g_kept = registry.register_at(
            Some("batch-1".into()),
            kept_oldest_token.clone(),
            t_overflow + Duration::from_millis(1),
        );
        assert!(kept_oldest_token.is_cancelled());
        drop(g_kept);

        let newest_token = CancellationToken::new();
        let g_newest = registry.register_at(
            Some("batch-overflow".into()),
            newest_token.clone(),
            t_overflow + Duration::from_millis(1),
        );
        assert!(newest_token.is_cancelled());
        drop(g_newest);

        // Part 2: expired entries are pruned before evicting the oldest live entry.
        let registry2 = Arc::new(OcrBatchRegistry::new());
        assert_eq!(registry2.cancel_by_id_at("stale-0", t0), 0);
        let t_mid = t0 + Duration::from_secs(10);
        for i in 1..MAX_PENDING_CANCELS {
            let id = format!("live-{i}");
            assert_eq!(
                registry2.cancel_by_id_at(&id, t_mid + Duration::from_millis(i as u64)),
                0
            );
        }
        assert_eq!(registry2.pending_cancel_count(), MAX_PENDING_CANCELS);

        let t_after_stale_ttl = t0 + PENDING_CANCEL_TTL + Duration::from_secs(1);
        assert_eq!(registry2.cancel_by_id_at("live-new", t_after_stale_ttl), 0);
        assert_eq!(registry2.pending_cancel_count(), MAX_PENDING_CANCELS);

        // `live-1` (oldest live entry, still within TTL) must be retained because `stale-0`
        // was pruned first.
        let live_1_token = CancellationToken::new();
        let g_live_1 = registry2.register_at(
            Some("live-1".into()),
            live_1_token.clone(),
            t_after_stale_ttl,
        );
        assert!(live_1_token.is_cancelled());
        drop(g_live_1);
    }

    #[test]
    fn global_cancel_cancels_all_scoped_and_unscoped_batches() {
        let registry = Arc::new(OcrBatchRegistry::new());
        let a = CancellationToken::new();
        let b = CancellationToken::new();
        let u = CancellationToken::new();

        let g_a = registry.register(Some("tab-a".into()), a.clone());
        let g_b = registry.register(Some("tab-b".into()), b.clone());
        let g_u = registry.register(None, u.clone());

        // Shutdown / legacy `ocr_cancel(None)` cancels every active batch.
        assert_eq!(ocr_cancel_in_registry(&registry, None), 3);
        assert!(a.is_cancelled());
        assert!(b.is_cancelled());
        assert!(u.is_cancelled());

        // Second global cancel while guards still exist counts 0 newly cancelled tokens.
        assert_eq!(registry.cancel_all(), 0);

        drop(g_a);
        drop(g_b);
        drop(g_u);
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn duplicate_batch_id_entries_are_tracked_and_dropped_independently() {
        let registry = Arc::new(OcrBatchRegistry::new());
        let t1 = CancellationToken::new();
        let t2 = CancellationToken::new();

        let g1 = registry.register(Some("shared-scope".into()), t1.clone());
        let g2 = registry.register(Some("shared-scope".into()), t2.clone());
        assert_eq!(registry.active_count(), 2);

        // Dropping g1 must NOT remove g2 from the registry.
        drop(g1);
        assert_eq!(registry.active_count(), 1);
        assert_eq!(
            ocr_cancel_in_registry(&registry, Some("shared-scope".into())),
            1
        );
        assert!(!t1.is_cancelled());
        assert!(t2.is_cancelled());

        drop(g2);
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn normalize_batch_id_validates_ascii_charset_and_bounds() {
        assert_eq!(normalize_batch_id(None), None);
        assert_eq!(normalize_batch_id(Some("".into())), None);
        assert_eq!(normalize_batch_id(Some("   \t\n ".into())), None);
        assert_eq!(normalize_batch_id(Some("  batch-123  ".into())), None);
        assert_eq!(normalize_batch_id(Some("batch 123".into())), None);
        assert_eq!(normalize_batch_id(Some("batch\n123".into())), None);
        assert_eq!(normalize_batch_id(Some("batch\r123".into())), None);
        assert_eq!(normalize_batch_id(Some("batch\x00123".into())), None);
        assert_eq!(normalize_batch_id(Some("batch/123".into())), None);
        assert_eq!(normalize_batch_id(Some("bätch-123".into())), None);
        assert_eq!(
            normalize_batch_id(Some("550e8400-e29b-41d4-a716-446655440000".into())),
            Some("550e8400-e29b-41d4-a716-446655440000".into())
        );
        assert_eq!(
            normalize_batch_id(Some("Batch_AZ-09".into())),
            Some("Batch_AZ-09".into())
        );
        assert_eq!(
            normalize_batch_id(Some("a".repeat(MAX_BATCH_ID_LEN))),
            Some("a".repeat(MAX_BATCH_ID_LEN))
        );
        assert_eq!(
            normalize_batch_id(Some("a".repeat(MAX_BATCH_ID_LEN + 1))),
            None
        );
    }
}
