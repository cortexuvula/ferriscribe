//! Model metadata, download/delete, and path helpers.
//!
//! Manages the on-disk model catalog for Whisper (ggml `.bin` files) and
//! pyannote (ONNX files). Models are stored under `{app_data_dir}/models/`
//! with separate subdirectories for `whisper/` and `pyannote/`.
//!
//! # Downloads
//!
//! Downloads use a write-to-`.tmp`-then-rename strategy for crash safety:
//! if the process is interrupted, the partial `.tmp` file is left behind
//! but the target model path is never corrupted.
//!
//! # Model Catalog
//!
//! - **Whisper**: `base` (~148 MB), `base-q5_1` (~60 MB), `small` (~488 MB),
//!   `small-q5_1` (~190 MB), `medium` (~1.5 GB), `large-v3-turbo` (~1.6 GB),
//!   `large-v3-turbo-q5_0` (~574 MB)
//! - **Pyannote**: `segmentation-3.0.onnx` (~6 MB), `wespeaker_en_voxceleb_CAM++.onnx` (~28 MB)
//!
//! The `q5` variants are the same models with 5-bit quantization: a third
//! to an eighth of the download and much faster to load, at a small
//! accuracy cost — the turbo q5_0 in particular keeps large-v3-turbo
//! accuracy at ~⅓ the size.

use crate::SttError;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// ModelInfo
// ---------------------------------------------------------------------------

/// Metadata about a downloadable model (Whisper or pyannote).
///
/// Used by the Settings UI to list available models with their download status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Model identifier (e.g. `"base"`, `"pyannote-segmentation"`).
    pub id: String,
    /// On-disk filename within the model subdirectory.
    pub filename: String,
    /// Expected file size in bytes.
    pub size_bytes: u64,
    /// URL to download the model from (Hugging Face or GitHub releases).
    pub download_url: String,
    /// Human-readable description shown in the Settings UI.
    pub description: String,
    /// Whether the model file already exists on disk.
    pub downloaded: bool,
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// Return the root models directory: `{app_data_dir}/models`.
pub fn models_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("models")
}

/// Return the Whisper models directory: `{app_data_dir}/models/whisper`.
pub fn whisper_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("models").join("whisper")
}

/// Return the pyannote models directory: `{app_data_dir}/models/pyannote`.
pub fn pyannote_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("models").join("pyannote")
}

/// Return the `pyannote/community-1` models directory: `{app_data_dir}/models/community-1`.
pub fn community1_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("models").join("community-1")
}

/// Return the full path to a Whisper model file: `{whisper_dir}/{filename}`.
pub fn whisper_model_path(app_data_dir: &Path, filename: &str) -> PathBuf {
    whisper_dir(app_data_dir).join(filename)
}

/// Return the full path to a pyannote model file: `{pyannote_dir}/{filename}`.
pub fn pyannote_model_path(app_data_dir: &Path, filename: &str) -> PathBuf {
    pyannote_dir(app_data_dir).join(filename)
}

/// Return the full path to a `pyannote/community-1` artifact: `{community1_dir}/{filename}`.
pub fn community1_model_path(app_data_dir: &Path, filename: &str) -> PathBuf {
    community1_dir(app_data_dir).join(filename)
}

// ---------------------------------------------------------------------------
// Filename mapping
// ---------------------------------------------------------------------------

/// Map a model ID string to its ggml filename. Returns `None` for unknown IDs.
///
/// | ID | Filename |
/// |---|---|
/// | `"base"` | `ggml-base.bin` |
/// | `"base-q5_1"` | `ggml-base-q5_1.bin` |
/// | `"small"` | `ggml-small.bin` |
/// | `"small-q5_1"` | `ggml-small-q5_1.bin` |
/// | `"medium"` | `ggml-medium.bin` |
/// | `"large-v3-turbo"` | `ggml-large-v3-turbo.bin` |
/// | `"large-v3-turbo-q5_0"` | `ggml-large-v3-turbo-q5_0.bin` |
pub fn whisper_model_filename(model_id: &str) -> Option<&'static str> {
    match model_id {
        "base" => Some("ggml-base.bin"),
        "base-q5_1" => Some("ggml-base-q5_1.bin"),
        "small" => Some("ggml-small.bin"),
        "small-q5_1" => Some("ggml-small-q5_1.bin"),
        "medium" => Some("ggml-medium.bin"),
        "large-v3-turbo" => Some("ggml-large-v3-turbo.bin"),
        "large-v3-turbo-q5_0" => Some("ggml-large-v3-turbo-q5_0.bin"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Available models
// ---------------------------------------------------------------------------

/// Catalog entry tuple: `(id, filename, size_bytes, download_url, description)`.
type CatalogEntry = (&'static str, &'static str, u64, &'static str, &'static str);

const WHISPER_CATALOG: &[CatalogEntry] = &[
    (
        "base",
        "ggml-base.bin",
        147_951_465,
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin",
        "Whisper Base (~148 MB) — fast, lower accuracy",
    ),
    (
        "base-q5_1",
        "ggml-base-q5_1.bin",
        59_707_625,
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base-q5_1.bin",
        "Whisper Base Q5_1 (~60 MB) — fastest, quantized",
    ),
    (
        "small",
        "ggml-small.bin",
        487_601_905,
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin",
        "Whisper Small (~488 MB) — balanced speed and accuracy",
    ),
    (
        "small-q5_1",
        "ggml-small-q5_1.bin",
        190_085_487,
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin",
        "Whisper Small Q5_1 (~190 MB) — balanced, quantized",
    ),
    (
        "medium",
        "ggml-medium.bin",
        1_533_774_081,
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium.bin",
        "Whisper Medium (~1.5 GB) — high accuracy",
    ),
    (
        "large-v3-turbo",
        "ggml-large-v3-turbo.bin",
        1_622_081_537,
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin",
        "Whisper Large-v3-Turbo (~1.6 GB) — best accuracy",
    ),
    (
        "large-v3-turbo-q5_0",
        "ggml-large-v3-turbo-q5_0.bin",
        574_041_195,
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin",
        "Whisper Large-v3-Turbo Q5_0 (~574 MB) — best accuracy, quantized",
    ),
];

const PYANNOTE_CATALOG: &[CatalogEntry] = &[
    (
        "pyannote-segmentation",
        "segmentation-3.0.onnx",
        5_983_836,
        "https://github.com/thewh1teagle/pyannote-rs/releases/download/v0.1.0/segmentation-3.0.onnx",
        "Pyannote segmentation 3.0 (~6 MB) — voice activity detection",
    ),
    (
        "pyannote-embedding",
        "wespeaker_en_voxceleb_CAM++.onnx",
        29_292_684,
        "https://github.com/thewh1teagle/pyannote-rs/releases/download/v0.1.0/wespeaker_en_voxceleb_CAM++.onnx",
        "WeSpeaker CAM++ (~28 MB) — speaker embedding extraction",
    ),
];

/// Pinned upstream commit of the ungated CC-BY-4.0 ONNX export of
/// `pyannote/speaker-diarization-community-1` (Hervé Bredin et al., pyannoteAI).
pub const COMMUNITY1_UPSTREAM_REVISION: &str = "bc41c4b20a5279ca34ddb2522c3239d6b7fbda7b";

/// On-disk filename for the `community-1` powerset segmentation ONNX graph.
pub const COMMUNITY1_SEGMENTATION_FILENAME: &str = "segmentation_model.onnx";

/// On-disk filename for the `community-1` WeSpeaker ResNet34-LM weighted-pooling
/// speaker embedding ONNX graph.
pub const COMMUNITY1_EMBEDDING_FILENAME: &str = "embedding_model.onnx";

/// On-disk filename for the `community-1` PLDA parameter archive (`mu`, `tr`, `psi`).
pub const COMMUNITY1_PLDA_FILENAME: &str = "plda.npz";

/// On-disk filename for the `community-1` x-vector transform archive (`mean1`, `mean2`, `lda`).
pub const COMMUNITY1_XVEC_TRANSFORM_FILENAME: &str = "xvec_transform.npz";

/// Verified catalog entry for a `pyannote/speaker-diarization-community-1`
/// artifact (all CC-BY-4.0, commercial-safe, SHA-256 + byte-size pinned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Community1CatalogEntry {
    /// Stable catalog identifier (e.g. `"community1-segmentation"`).
    pub id: &'static str,
    /// On-disk filename stored inside `{app_data_dir}/models/community-1/`.
    pub filename: &'static str,
    /// Exact verified byte length from HuggingFace LFS metadata.
    pub size_bytes: u64,
    /// Exact verified lowercase hex SHA-256 digest from HuggingFace LFS OID.
    pub sha256: &'static str,
    /// Pinned revision download URL (ungated CC-BY-4.0).
    pub download_url: &'static str,
    /// Human-readable description for Settings UI.
    pub description: &'static str,
    /// SPDX license identifier (`"CC-BY-4.0"`).
    pub license: &'static str,
}

/// Verified CC-BY-4.0 artifact catalog for `pyannote/speaker-diarization-community-1`.
///
/// Attribution: Derived from `pyannote/speaker-diarization-community-1`
/// (Hervé Bredin et al., pyannoteAI, CC-BY-4.0) via ungated ONNX exports at
/// `Younicorn/pyannote-speaker-diarization-community-1-ONNX` pinned to commit
/// `bc41c4b20a5279ca34ddb2522c3239d6b7fbda7b`. All sizes and SHA-256 digests
/// are verified directly against HuggingFace LFS metadata (`x-linked-size` /
/// `x-linked-etag`); `plda.npz` and `xvec_transform.npz` hashes match the
/// upstream `pyannote-community/speaker-diarization-community-1` archive byte-for-byte.
pub const COMMUNITY1_CATALOG: &[Community1CatalogEntry] = &[
    Community1CatalogEntry {
        id: "community1-segmentation",
        filename: COMMUNITY1_SEGMENTATION_FILENAME,
        size_bytes: 5_916_337,
        sha256: "70e4a62ab8852943bc2308c5249ee0672ef295fb83b881991adf919a563d002d",
        download_url: "https://huggingface.co/Younicorn/pyannote-speaker-diarization-community-1-ONNX/resolve/bc41c4b20a5279ca34ddb2522c3239d6b7fbda7b/onnx/segmentation_model.onnx",
        description: "Pyannote community-1 segmentation (~5.9 MB, CC-BY-4.0) — 7-class powerset VAD & overlap",
        license: "CC-BY-4.0",
    },
    Community1CatalogEntry {
        id: "community1-embedding",
        filename: COMMUNITY1_EMBEDDING_FILENAME,
        size_bytes: 26_548_751,
        sha256: "f1c57e3cff42d401b25d4b1f1afd117fc7a11703198a565d97ef37f3ff3b68b1",
        download_url: "https://huggingface.co/Younicorn/pyannote-speaker-diarization-community-1-ONNX/resolve/bc41c4b20a5279ca34ddb2522c3239d6b7fbda7b/onnx/embedding_model.onnx",
        description: "WeSpeaker ResNet34-LM weighted-pooling (~26.5 MB, CC-BY-4.0) — 256-dim speaker embeddings",
        license: "CC-BY-4.0",
    },
    Community1CatalogEntry {
        id: "community1-plda",
        filename: COMMUNITY1_PLDA_FILENAME,
        size_bytes: 133_852,
        sha256: "9b77bcd840692710dd3496f62ecfeed8d8e5f002fd991b785079b244eab7d255",
        download_url: "https://huggingface.co/Younicorn/pyannote-speaker-diarization-community-1-ONNX/resolve/bc41c4b20a5279ca34ddb2522c3239d6b7fbda7b/plda_plda.npz",
        description: "Pyannote community-1 PLDA parameters (~134 KB, CC-BY-4.0) — VBx clustering",
        license: "CC-BY-4.0",
    },
    Community1CatalogEntry {
        id: "community1-xvec-transform",
        filename: COMMUNITY1_XVEC_TRANSFORM_FILENAME,
        size_bytes: 134_376,
        sha256: "325f1ce8e48f7e55e9c8aa47e05d2766b7c48c4b25b8de8dd751e7a4cc5fbe8f",
        download_url: "https://huggingface.co/Younicorn/pyannote-speaker-diarization-community-1-ONNX/resolve/bc41c4b20a5279ca34ddb2522c3239d6b7fbda7b/plda_xvec_transform.npz",
        description: "Pyannote community-1 x-vector LDA transform (~134 KB, CC-BY-4.0) — PLDA preprocessing",
        license: "CC-BY-4.0",
    },
];

fn expected_catalog_size_for_filename(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    WHISPER_CATALOG
        .iter()
        .chain(PYANNOTE_CATALOG.iter())
        .find(|(_, filename, _, _, _)| *filename == name)
        .map(|(_, _, size, _, _)| *size)
        .or_else(|| {
            COMMUNITY1_CATALOG
                .iter()
                .find(|entry| entry.filename == name)
                .map(|entry| entry.size_bytes)
        })
}

fn expected_catalog_size_for_url(url: &str) -> Option<u64> {
    WHISPER_CATALOG
        .iter()
        .chain(PYANNOTE_CATALOG.iter())
        .find(|(_, _, _, catalog_url, _)| *catalog_url == url)
        .map(|(_, _, size, _, _)| *size)
        .or_else(|| {
            COMMUNITY1_CATALOG
                .iter()
                .find(|entry| entry.download_url == url)
                .map(|entry| entry.size_bytes)
        })
}

/// True iff `path` exists as a regular file with non-zero length matching
/// `expected_size` (when `expected_size > 0`).
pub fn is_downloaded_file_with_size(path: &Path, expected_size: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|m| {
        m.is_file() && m.len() > 0 && (expected_size == 0 || m.len() == expected_size)
    })
}

/// True iff `path` exists as a regular file with non-zero length — and, when
/// `path`'s filename matches a known Whisper or pyannote catalog asset, matches
/// its exact catalog `size_bytes`. Prevents zero-byte, directory, or truncated
/// placeholder files from reporting as downloaded or passing diarization
/// readiness checks.
pub fn is_downloaded_file(path: &Path) -> bool {
    let expected = expected_catalog_size_for_filename(path).unwrap_or(0);
    is_downloaded_file_with_size(path, expected)
}

/// Remove any orphaned `.tmp`, `.tmp.<uuid>`, or `.part` model download files
/// under `models/whisper`, `models/pyannote`, `bin/cohere`, and `models/cohere/*`.
/// Called on app boot to recover disk space after a crash or forced quit
/// mid-download. Returns the count removed.
pub fn sweep_orphaned_model_tmp_files(app_data_dir: &Path) -> usize {
    let mut dirs = vec![
        app_data_dir.join("models").join("whisper"),
        app_data_dir.join("models").join("pyannote"),
        app_data_dir.join("models").join("community-1"),
        app_data_dir.join("bin").join("cohere"),
    ];
    for id in COHERE_MODEL_IDS {
        dirs.push(app_data_dir.join("models").join("cohere").join(id));
    }
    let mut removed = 0usize;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let is_tmp =
                name.ends_with(".tmp") || name.contains(".tmp.") || name.ends_with(".part");
            if !is_tmp {
                continue;
            }
            if entry.file_type().is_ok_and(|ft| ft.is_file()) && std::fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        tracing::info!(
            count = removed,
            "Swept orphaned temporary model download file(s)"
        );
    }
    removed
}

/// RAII guard that removes a staging temp file on drop unless `defuse()` is
/// called after the atomic rename succeeds.
struct ModelTmpCleanupGuard {
    path: Option<PathBuf>,
}

impl ModelTmpCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn defuse(&mut self) {
        self.path = None;
    }
}

impl Drop for ModelTmpCleanupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// List all available Whisper models with their download status.
///
/// Checks each model's expected path under `app_data_dir` and sets `downloaded: true`
/// only if the file exists as a regular file matching its exact catalog `size_bytes`.
pub fn available_whisper_models(app_data_dir: &Path) -> Vec<ModelInfo> {
    WHISPER_CATALOG
        .iter()
        .map(|(id, filename, size_bytes, url, description)| {
            let path = whisper_model_path(app_data_dir, filename);
            ModelInfo {
                id: id.to_string(),
                filename: filename.to_string(),
                size_bytes: *size_bytes,
                download_url: url.to_string(),
                description: description.to_string(),
                downloaded: is_downloaded_file_with_size(&path, *size_bytes),
            }
        })
        .collect()
}

/// List all available pyannote models (segmentation + embedding) with download status.
pub fn available_pyannote_models(app_data_dir: &Path) -> Vec<ModelInfo> {
    PYANNOTE_CATALOG
        .iter()
        .map(|(id, filename, size_bytes, url, description)| {
            let path = pyannote_model_path(app_data_dir, filename);
            ModelInfo {
                id: id.to_string(),
                filename: filename.to_string(),
                size_bytes: *size_bytes,
                download_url: url.to_string(),
                description: description.to_string(),
                downloaded: is_downloaded_file_with_size(&path, *size_bytes),
            }
        })
        .collect()
}

/// Look up a `pyannote/community-1` catalog entry by `id`.
pub fn community1_catalog_entry(model_id: &str) -> Option<&'static Community1CatalogEntry> {
    COMMUNITY1_CATALOG.iter().find(|entry| entry.id == model_id)
}

/// True iff all four `pyannote/community-1` artifacts exist on disk as regular
/// files matching their exact verified catalog `size_bytes`.
///
/// Fast metadata check suitable for UI readiness badges; full SHA-256
/// verification runs on download and via [`verify_community1_integrity`].
pub fn is_community1_downloaded(app_data_dir: &Path) -> bool {
    COMMUNITY1_CATALOG.iter().all(|entry| {
        let path = community1_model_path(app_data_dir, entry.filename);
        is_downloaded_file_with_size(&path, entry.size_bytes)
    })
}

/// Full cryptographic SHA-256 + exact-size verification of every downloaded
/// `pyannote/community-1` artifact on disk (rejects symlinks and tampered bytes).
pub fn verify_community1_integrity(app_data_dir: &Path) -> bool {
    COMMUNITY1_CATALOG.iter().all(|entry| {
        let path = community1_model_path(app_data_dir, entry.filename);
        medical_core::net::verified_file(&path, entry.size_bytes, entry.sha256)
    })
}

/// List all `pyannote/community-1` artifacts (segmentation, embedding, PLDA,
/// x-vector transform) with their current download status.
pub fn list_community1_models(app_data_dir: &Path) -> Vec<ModelInfo> {
    COMMUNITY1_CATALOG
        .iter()
        .map(|entry| {
            let path = community1_model_path(app_data_dir, entry.filename);
            ModelInfo {
                id: entry.id.to_string(),
                filename: entry.filename.to_string(),
                size_bytes: entry.size_bytes,
                download_url: entry.download_url.to_string(),
                description: entry.description.to_string(),
                downloaded: is_downloaded_file_with_size(&path, entry.size_bytes),
            }
        })
        .collect()
}

/// Download a single `pyannote/community-1` catalog artifact with full SHA-256
/// verification, exact byte-size enforcement, HTML/XML captive-portal
/// rejection, RAII temp-file cleanup, and cooperative cancellation.
pub async fn download_community1_model_cancellable<F>(
    app_data_dir: &Path,
    model_id: &str,
    cancel: Option<tokio_util::sync::CancellationToken>,
    on_progress: F,
) -> Result<PathBuf, SttError>
where
    F: Fn(u64, u64) + Send + 'static,
{
    let entry = community1_catalog_entry(model_id).ok_or_else(|| {
        SttError::ModelNotFound(format!("Unknown community-1 model ID: {model_id}"))
    })?;
    let dest_path = community1_model_path(app_data_dir, entry.filename);
    download_verified_model_cancellable(
        entry.download_url,
        &dest_path,
        Some(entry.size_bytes),
        Some(entry.sha256),
        cancel,
        on_progress,
    )
    .await?;
    Ok(dest_path)
}

// ---------------------------------------------------------------------------
// Download / delete
// ---------------------------------------------------------------------------

/// Download a model file with progress reporting.
///
/// Downloads to a `.tmp` file first, then atomically renames to `dest_path`.
/// This prevents partial downloads from corrupting an existing model file.
///
/// The `on_progress` callback receives `(downloaded_bytes, total_bytes)` and
/// is called after each chunk is written to disk. Model URLs publish no
/// SHA-256 digest, so hash verification is not possible here — the shared
/// `medical_core::net` helper still provides the connect/total timeouts
/// (the default reqwest client has none, so a stalled CDN would otherwise
/// hang the download forever).
pub async fn download_model<F>(url: &str, dest_path: &Path, on_progress: F) -> Result<(), SttError>
where
    F: Fn(u64, u64) + Send + 'static,
{
    download_model_cancellable(url, dest_path, None, on_progress).await
}

/// True when the leading bytes of a downloaded binary model look like an HTML
/// or XML error/captive-portal page rather than binary weights.
fn looks_like_html_or_xml_prefix(prefix: &[u8]) -> bool {
    let trimmed = prefix.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(prefix);
    let trimmed = trimmed
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &trimmed[i..])
        .unwrap_or(&[]);
    let head: Vec<u8> = trimmed
        .iter()
        .take(16)
        .map(u8::to_ascii_lowercase)
        .collect();
    head.starts_with(b"<!doctype")
        || head.starts_with(b"<html")
        || head.starts_with(b"<head")
        || head.starts_with(b"<body")
        || head.starts_with(b"<?xml")
}

/// Cancellable variant of [`download_model`].
///
/// Streams into a unique staging file (`<filename>.tmp.<uuid>`) guarded by an
/// RAII cleanup guard so concurrent or aborted attempts never collide or leak
/// partial files on disk. Enforces exact catalog `size_bytes` when `url`
/// matches a catalog model, rejects HTML/XML error responses (e.g. captive
/// portals), and atomically renames into `dest_path` only after validation
/// succeeds.
pub async fn download_model_cancellable<F>(
    url: &str,
    dest_path: &Path,
    cancel: Option<tokio_util::sync::CancellationToken>,
    on_progress: F,
) -> Result<(), SttError>
where
    F: Fn(u64, u64) + Send + 'static,
{
    let expected_size = expected_catalog_size_for_url(url);
    download_model_cancellable_with_size(url, dest_path, expected_size, cancel, on_progress).await
}

/// Cancellable binary model download with an explicit expected byte size.
pub async fn download_model_cancellable_with_size<F>(
    url: &str,
    dest_path: &Path,
    expected_size: Option<u64>,
    cancel: Option<tokio_util::sync::CancellationToken>,
    on_progress: F,
) -> Result<(), SttError>
where
    F: Fn(u64, u64) + Send + 'static,
{
    download_verified_model_cancellable(url, dest_path, expected_size, None, cancel, on_progress)
        .await
}

/// Cancellable binary model download enforcing optional exact `expected_size`,
/// optional cryptographic `expected_sha256`, HTML/XML error-page rejection,
/// unique `.tmp.<uuid>` staging with RAII cleanup, and atomic rename.
pub async fn download_verified_model_cancellable<F>(
    url: &str,
    dest_path: &Path,
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
    cancel: Option<tokio_util::sync::CancellationToken>,
    on_progress: F,
) -> Result<(), SttError>
where
    F: Fn(u64, u64) + Send + 'static,
{
    use tokio::io::AsyncReadExt;

    // Ensure parent directory exists
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            SttError::ModelDownload(format!("Failed to create model directory: {e}"))
        })?;
    }

    let file_name = dest_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("model");
    let tmp_path = dest_path.with_file_name(format!("{file_name}.tmp.{}", uuid::Uuid::new_v4()));
    let mut tmp_guard = ModelTmpCleanupGuard::new(tmp_path.clone());

    medical_core::net::download_file_cancellable(
        url,
        &tmp_path,
        expected_sha256,
        cancel.clone(),
        on_progress,
    )
    .await
    .map_err(|e| match e {
        medical_core::net::DownloadError::Cancelled => SttError::Cancelled,
        other => SttError::ModelDownload(format!("Failed to download from {url}: {other}")),
    })?;

    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(SttError::Cancelled);
    }

    // Refuse to publish a zero-byte or size-mismatched model file.
    let meta = tokio::fs::metadata(&tmp_path).await.map_err(|e| {
        SttError::ModelDownload(format!(
            "Failed to inspect downloaded file {}: {e}",
            tmp_path.display()
        ))
    })?;
    if meta.len() == 0 {
        return Err(SttError::ModelDownload(
            "Downloaded model file was empty (0 bytes)".into(),
        ));
    }
    if let Some(expected) = expected_size
        && expected > 0
        && meta.len() != expected
    {
        return Err(SttError::ModelDownload(format!(
            "Downloaded model file size mismatch: expected {expected} bytes, got {} bytes",
            meta.len()
        )));
    }

    // Reject HTML/XML captive-portal or CDN error bodies returned with HTTP 200.
    let mut prefix_file = tokio::fs::File::open(&tmp_path).await.map_err(|e| {
        SttError::ModelDownload(format!(
            "Failed to read downloaded file header {}: {e}",
            tmp_path.display()
        ))
    })?;
    let mut header_buf = [0u8; 64];
    let n = prefix_file.read(&mut header_buf).await.map_err(|e| {
        SttError::ModelDownload(format!(
            "Failed to read downloaded file header {}: {e}",
            tmp_path.display()
        ))
    })?;
    drop(prefix_file);
    if looks_like_html_or_xml_prefix(&header_buf[..n]) {
        return Err(SttError::ModelDownload(
            "Downloaded model file appears to be an HTML/XML error page rather than a binary model"
                .into(),
        ));
    }

    // Atomic rename
    tokio::fs::rename(&tmp_path, dest_path).await.map_err(|e| {
        SttError::ModelDownload(format!(
            "Failed to rename {} -> {}: {e}",
            tmp_path.display(),
            dest_path.display()
        ))
    })?;
    tmp_guard.defuse();

    Ok(())
}

/// Delete a downloaded model file from disk.
///
/// Returns `SttError::ModelNotFound` if the file doesn't exist.
pub async fn delete_model(path: &Path) -> Result<(), SttError> {
    if !path.exists() {
        return Err(SttError::ModelNotFound(format!(
            "Model file not found: {}",
            path.display()
        )));
    }

    tokio::fs::remove_file(path).await.map_err(|e| {
        SttError::ModelDownload(format!("Failed to delete {}: {e}", path.display()))
    })?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Serializes runtime/model mutations (exclusive write) against Cohere
/// inference (shared read, allowing concurrent transcriptions while preventing
/// deletion or publication of live files mid-run).
pub(crate) static COHERE_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());
// Settings writes do not wait for inference. Deletion takes the inference
// lock first, then this boundary, and re-reads active settings under both.
static COHERE_SETTINGS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
pub async fn cohere_settings_lock() -> tokio::sync::MutexGuard<'static, ()> {
    COHERE_SETTINGS_LOCK.lock().await
}

pub const COHERE_FILES: [&str; 4] = [
    "config.json",
    "processor_config.json",
    "tokenizer.json",
    "model.safetensors",
];
pub const COHERE_MODEL_IDS: [&str; 2] = ["cohere-transcribe-2.0", "cohere-transcribe-2.0-nano"];
pub const COHERE_RUNTIME_ID: &str = "cohere-runtime-v2.0.0";

pub fn cohere_model_path(data_dir: &Path, id: &str) -> Result<PathBuf, SttError> {
    if !COHERE_MODEL_IDS.contains(&id) {
        return Err(SttError::ModelDownload("Unknown Cohere model ID".into()));
    }
    Ok(data_dir.join("models/cohere").join(id))
}

#[derive(Clone, Copy, Serialize)]
struct CohereFile {
    name: &'static str,
    size: u64,
    sha256: &'static str,
}

#[derive(Serialize)]
struct CohereBundle {
    revision: &'static str,
    files: [CohereFile; 4],
}

fn cohere_bundle(id: &str) -> Result<CohereBundle, SttError> {
    let (revision, config_size, config_hash, weight_size, weight_hash) = match id {
        "cohere-transcribe-2.0" => (
            "48365bd792a8542f8a833ee468c261106a9dc80d",
            1938,
            "ef82fbeab78cb16d616784ca68a0b718c1fefde75bb22de1703fb7a9fa006a68",
            4_294_823_566,
            "fa297096a0ca09110b7d21c89a8987ed5e8bfbd377809221dd45f0da11319e30",
        ),
        "cohere-transcribe-2.0-nano" => (
            "5c711e69110b7a9759876fe2e1ad4d831ab7bdc8",
            1936,
            "257e3681520efc671c34dc065cb04efdb93cb0688ace7654ea2662e5ee506d95",
            912_147_414,
            "4b59b6cec716eb988ac7e2e519293d42c5ddd6c615f58914849508f6d2bedc14",
        ),
        _ => return Err(SttError::ModelDownload("Unknown Cohere model ID".into())),
    };
    Ok(CohereBundle {
        revision,
        files: [
            CohereFile {
                name: "config.json",
                size: config_size,
                sha256: config_hash,
            },
            CohereFile {
                name: "processor_config.json",
                size: 1187,
                sha256: "c6b8badb39b4621af0348edf9c2fca088ff178d8b6e664933c5023ced493b773",
            },
            CohereFile {
                name: "tokenizer.json",
                size: 1_816_684,
                sha256: "e1d0e811976d86979b8d4320d26b52c626b45588b1d9bb39846613bdb054fee5",
            },
            CohereFile {
                name: "model.safetensors",
                size: weight_size,
                sha256: weight_hash,
            },
        ],
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileReceipt {
    name: String,
    size: u64,
    sha256: String,
    mtime_secs: u64,
    mtime_nanos: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleReceipt {
    revision: String,
    files: Vec<FileReceipt>,
}

// Readiness never opens model/binary contents. Only these metadata stamps and
// the small receipt are read; full SHA-256 remains mandatory on download/resume.
fn file_stamp(path: &Path, size: u64, executable: bool) -> Option<(u64, u32)> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || size == 0 || metadata.len() != size {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if executable && metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = executable;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some((modified.as_secs(), modified.subsec_nanos()))
}

fn file_receipt(path: &Path, file: CohereFile) -> Option<FileReceipt> {
    let (mtime_secs, mtime_nanos) = file_stamp(path, file.size, false)?;
    Some(FileReceipt {
        name: file.name.into(),
        size: file.size,
        sha256: file.sha256.into(),
        mtime_secs,
        mtime_nanos,
    })
}

fn verify_file_receipt(path: &Path, file: CohereFile) -> Option<FileReceipt> {
    let before = file_stamp(path, file.size, false)?;
    if !medical_core::net::verified_file(path, file.size, file.sha256) {
        return None;
    }
    let receipt = file_receipt(path, file)?;
    (before == (receipt.mtime_secs, receipt.mtime_nanos)).then_some(receipt)
}

// A digest sidecar detects edits to receipt fields (including the runtime's
// binary hash, which is learned from the pinned archive). Hashing a <=16 KiB
// receipt is cheap; the multi-GB model is NEVER hashed by this path.
fn read_receipt<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > 16 * 1024 {
        return None;
    }
    let digest_path = path.with_extension("json.sha256");
    let digest_metadata = std::fs::symlink_metadata(&digest_path).ok()?;
    if !digest_metadata.file_type().is_file() || digest_metadata.len() != 64 {
        return None;
    }
    let digest = std::fs::read_to_string(digest_path).ok()?;
    if !medical_core::net::verified_file(path, metadata.len(), &digest) {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_receipt<T: Serialize>(path: &Path, receipt: &T) -> Result<(), SttError> {
    // Unique per-write staging names prevent RemoveOnDrop / staging collisions
    // if two writers ever touch receipts concurrently.
    let nonce = uuid::Uuid::new_v4();
    let staging = path.with_extension(format!("json.part.{nonce}"));
    let digest_staging = path.with_extension(format!("json.sha256.part.{nonce}"));
    let _cleanup = RemoveOnDrop(staging.clone());
    let _digest_cleanup = RemoveOnDrop(digest_staging.clone());
    std::fs::write(
        &staging,
        serde_json::to_vec(receipt).map_err(|e| SttError::ModelDownload(e.to_string()))?,
    )
    .map_err(|e| SttError::ModelDownload(e.to_string()))?;
    let digest = medical_core::net::file_sha256(&staging)
        .map_err(|e| SttError::ModelDownload(e.to_string()))?;
    std::fs::write(&digest_staging, digest).map_err(|e| SttError::ModelDownload(e.to_string()))?;
    std::fs::rename(&staging, path).map_err(|e| SttError::ModelDownload(e.to_string()))?;
    std::fs::rename(&digest_staging, path.with_extension("json.sha256"))
        .map_err(|e| SttError::ModelDownload(e.to_string()))?;
    Ok(())
}

fn bundle_ready(path: &Path, bundle: &CohereBundle) -> bool {
    let Some(receipt) = read_receipt::<BundleReceipt>(&path.join("verified-bundle.json")) else {
        return false;
    };
    receipt.revision == bundle.revision
        && receipt.files.len() == bundle.files.len()
        && receipt
            .files
            .iter()
            .zip(bundle.files)
            .all(|(saved, expected)| {
                saved.name == expected.name
                    && saved.size == expected.size
                    && saved.sha256 == expected.sha256
                    && file_stamp(&path.join(expected.name), expected.size, false)
                        == Some((saved.mtime_secs, saved.mtime_nanos))
            })
}

pub(crate) fn cohere_model_ready(data_dir: &Path, id: &str) -> bool {
    let Ok(bundle) = cohere_bundle(id) else {
        return false;
    };
    let Ok(path) = cohere_model_path(data_dir, id) else {
        return false;
    };
    bundle_ready(&path, &bundle)
}

pub fn available_cohere_models(data_dir: &Path) -> Vec<ModelInfo> {
    COHERE_MODEL_IDS
        .iter()
        .enumerate()
        .map(|(index, id)| {
            let bundle = cohere_bundle(id).expect("catalog ID");
            ModelInfo {
                id: (*id).into(),
                filename: (*id).into(),
                size_bytes: bundle.files.iter().map(|f| f.size).sum(),
                download_url: format!(
                    "https://huggingface.co/CohereLabs/{id}/resolve/{}",
                    bundle.revision
                ),
                description: if index == 0 {
                    "Cohere Transcribe 2.0 (2B)"
                } else {
                    "Cohere Transcribe 2.0 Nano (450M)"
                }
                .into(),
                downloaded: cohere_model_ready(data_dir, id),
            }
        })
        .collect()
}

fn cohere_runtime_asset() -> Result<(&'static str, &'static str), SttError> {
    cohere_runtime_asset_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn cohere_runtime_asset_for(
    os: &str,
    arch: &str,
) -> Result<(&'static str, &'static str), SttError> {
    match (os, arch) {
        ("macos", "aarch64") => Ok(("transcribe-macos-aarch64", "bfdb772a0c3eded878ea22bdd39fe885ea4047cd64e5876300e1f1c95138993d")),
        ("linux", "x86_64") => Ok(("transcribe-linux-x86_64", "6b42ca3894eeef6a0831e1f767883e66149f9c8370cd5c54ddaf0a1f89248927")),
        ("linux", "aarch64") => Ok(("transcribe-linux-aarch64", "dddd5056e8d91dabf21a12e99c5c6c751c41c0944049bff7fb01ed4e8b062a8a")),
        _ => Err(SttError::ModelDownload("Cohere local STT supports macOS Apple Silicon and Linux x86_64/aarch64 only; Windows is unsupported".into())),
    }
}

/// Executable identities extracted from the SHA-pinned v2.0.0 release archives.
/// Writable receipts are only caches; they never supply trusted digests.
fn executable_pin(asset: &str, name: &str) -> Option<(u64, &'static str)> {
    match (asset, name) {
        ("transcribe-macos-aarch64", "transcribe") => Some((
            22_253_488,
            "07d5b17de3f477b7247f52e759249175ee81994ec5c5ff6dade6a4b357bb6686",
        )),
        ("transcribe-macos-aarch64", "transcribe-server") => Some((
            23_794_320,
            "3c51ad3120b8ad188157b1d802a5f72b59aea81b800922ccdf1a1b114a379c5b",
        )),
        ("transcribe-linux-x86_64", "transcribe") => Some((
            9_155_488,
            "6c15f16f61b5d944da3449cc66b5bec63adc84fab5af521e1c2f8f7a91f59532",
        )),
        ("transcribe-linux-x86_64", "transcribe-server") => Some((
            10_396_584,
            "7bc9620cbb95820bacb0ae648ca0813acbf5b9df9b33a19bab07b5bf9e7bbf0f",
        )),
        ("transcribe-linux-aarch64", "transcribe") => Some((
            7_876_968,
            "4acf54f1c0f5f51af1e5ba2f7f14e8e3dfa15b17070d6c4fc2cd46f20b49834e",
        )),
        ("transcribe-linux-aarch64", "transcribe-server") => Some((
            9_057_520,
            "561f8a2279aab6371a0f9dc2c96e3d0b5c5f59d19c472042dcedb946909fbd2b",
        )),
        _ => None,
    }
}

// Native code/data loaded by the pinned launchers. This is also the exact
// allowlist for libtorch/lib: extra entries cannot participate in loader lookup.
fn companion_pins(asset: &str) -> &'static [(&'static str, u64, &'static str)] {
    match asset {
        "transcribe-macos-aarch64" => &[(
            "mlx.metallib",
            106982216,
            "cfb7deac658337a275742d28d97510b7558ef4a1b45d089ec98df2b108f74d87",
        )],
        "transcribe-linux-x86_64" => &[
            (
                "libtorch/lib/libaoti_custom_ops.so",
                319160,
                "9688399a8a4d31833dbfcc09063cfca990f71542429e7d271f334d2677cf3825",
            ),
            (
                "libtorch/lib/libbackend_with_compiler.so",
                270208,
                "2b1d5a76f77aa5e768bdc044c0af70e4c3345f47163ef3102804214d8affaf0b",
            ),
            (
                "libtorch/lib/libc10.so",
                1363872,
                "1b90e7d8c60253f97909014c129b02151d2b3a543bb7e7efc4c2daaa7435f4bf",
            ),
            (
                "libtorch/lib/libgomp.so.1",
                253849,
                "93c022323e04c6d9cd20a221d5d24a7504e30718f00d619b35e72d4c06547da4",
            ),
            (
                "libtorch/lib/libjitbackend_test.so",
                216840,
                "2d39b7d01eb93508ff15abe754245824f378caa2ed9ae7336a3b287e4e57a556",
            ),
            (
                "libtorch/lib/libshm.so",
                36976,
                "7416edf780936db936d1489eaed3741b597329686de0fccb879b5bdddb1bd0f3",
            ),
            (
                "libtorch/lib/libtorch.so",
                8032,
                "6ec1772890c05dc8f4a4321946d1f0c5d3d8ec839dabbdb0a70a47efcbe7f0b5",
            ),
            (
                "libtorch/lib/libtorch_cpu.so",
                418117016,
                "5d4a2afb0c94f8c2cb44eae9c7d303ebcb64700d49933ff8894b09eea61b3f1d",
            ),
            (
                "libtorch/lib/libtorch_global_deps.so",
                8264,
                "49cf6fae66c04cd3dfe1eb98c7ecaa940e25fd8c9320b6bbd3f8122d6bba0c17",
            ),
            (
                "libtorch/lib/libtorch_python.so",
                25346240,
                "a72d8e45aa91642a4c227f984a6e17b7a26156f373e716ed8ceeda8aadf9053f",
            ),
            (
                "libtorch/lib/libtorchbind_test.so",
                991184,
                "a0234c7de188fbc8c7201984f74b65ed3c9e19dea0e94d9262c61791e281e85a",
            ),
        ],
        "transcribe-linux-aarch64" => &[
            (
                "libtorch/lib/libarm_compute-e4273528.so",
                18476169,
                "0bd50a172dac23d4884fa1d8102b31e73d73ab6b79446d3d4022bf23ec627955",
            ),
            (
                "libtorch/lib/libarm_compute_graph-17c2200a.so",
                1431129,
                "f374a47d0076d15cd3e1711f2104b391e6241e08ab6b60fb4519ca9e5a830498",
            ),
            (
                "libtorch/lib/libc10.so",
                1382416,
                "34370e00fc38fe83b82685b113358b12afe6959286b8f5fc8125682ce9e0af10",
            ),
            (
                "libtorch/lib/libgfortran-0b50f350.so.5.0.0",
                1484433,
                "6e85b148428f0eeb8445270806f25deb8a9e749086157d47a5955bed23189642",
            ),
            (
                "libtorch/lib/libgomp-58a43326.so.1.0.0",
                343345,
                "6451ddab73a1ad6ab3b03bb94261511502d05ba70816413625441999783904dd",
            ),
            (
                "libtorch/lib/libopenblasp-r0-1a7698bc.3.29.so",
                23833145,
                "6c49b71cca92eda560c81308193c6eafcc7f5ef18716bf800066b1d996f56e8f",
            ),
            (
                "libtorch/lib/libshm.so",
                135513,
                "0f3cef29d8ca21eaa84e547ce55a7913bf504a9530f00307caa6535a7db1d2c1",
            ),
            (
                "libtorch/lib/libtorch.so",
                134633,
                "340a49fc5a0ed13f02b67f08f62bc1a7e9636a0f277950ef00c8da0ff896a646",
            ),
            (
                "libtorch/lib/libtorch_cpu.so",
                249487721,
                "cf825753f52374baf17e964438075966a13091bf9b9b5f6957dadd213be7fa25",
            ),
            (
                "libtorch/lib/libtorch_global_deps.so",
                70000,
                "2cbf6ab7259b743b02eb75babb72548784b1503b280f934eeceefec0fb1816e4",
            ),
            (
                "libtorch/lib/libtorch_python.so",
                24024641,
                "0f9c767525468c3b5954a817d0054ae3e85d5f4021b40d815396e679d5d7035b",
            ),
        ],
        _ => &[],
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompanionReceipt {
    asset: String,
    files: Vec<FileReceipt>,
}

/// Check every path component without following links. Expected names must be
/// relative normal components, never traversal or absolute paths.
fn runtime_file(root: &Path, asset: &str, relative: &str) -> Option<PathBuf> {
    let base = root.join(asset);
    if !std::fs::symlink_metadata(&base).ok()?.file_type().is_dir() {
        return None;
    }
    let mut path = base.clone();
    for component in Path::new(relative).components() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        path.push(name);
        let kind = std::fs::symlink_metadata(&path).ok()?.file_type();
        if kind.is_symlink() || (!kind.is_dir() && !kind.is_file()) {
            return None;
        }
    }
    (std::fs::symlink_metadata(&path).ok()?.file_type().is_file()
        && path
            .canonicalize()
            .ok()?
            .starts_with(base.canonicalize().ok()?))
    .then_some(path)
}

fn companion_tree_valid(root: &Path, asset: &str) -> bool {
    let directory = root.join(asset).join("libtorch/lib");
    let expected: std::collections::HashSet<_> = companion_pins(asset)
        .iter()
        .filter_map(|(name, _, _)| name.strip_prefix("libtorch/lib/"))
        .collect();
    match std::fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return expected.is_empty(),
        Ok(meta) if meta.file_type().is_dir() => {}
        _ => return false,
    }
    for relative in ["libtorch", "libtorch/lib"] {
        if !std::fs::symlink_metadata(root.join(asset).join(relative))
            .is_ok_and(|m| m.file_type().is_dir())
        {
            return false;
        }
    }
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return false;
    };
    let mut actual = std::collections::HashSet::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            return false;
        }
        let Ok(name) = entry.file_name().into_string() else {
            return false;
        };
        if !expected.contains(name.as_str()) {
            return false;
        }
        actual.insert(name);
    }
    actual.len() == expected.len()
}

fn verify_companions(root: &Path, asset: &str) -> Result<(), SttError> {
    if companion_pins(asset).is_empty() || !companion_tree_valid(root, asset) {
        return Err(unsafe_archive());
    }
    for (name, size, hash) in companion_pins(asset) {
        let path = runtime_file(root, asset, name).ok_or_else(unsafe_archive)?;
        let before = file_stamp(&path, *size, false).ok_or_else(unsafe_archive)?;
        if !medical_core::net::verified_file(&path, *size, hash)
            || file_stamp(&path, *size, false) != Some(before)
        {
            return Err(unsafe_archive());
        }
    }
    Ok(())
}

fn cache_companions(root: &Path, asset: &str) -> Result<(), SttError> {
    let mut files = Vec::new();
    for (name, size, hash) in companion_pins(asset) {
        let path = runtime_file(root, asset, name).ok_or_else(unsafe_archive)?;
        let stamp = file_stamp(&path, *size, false).ok_or_else(unsafe_archive)?;
        files.push(FileReceipt {
            name: (*name).into(),
            size: *size,
            sha256: (*hash).into(),
            mtime_secs: stamp.0,
            mtime_nanos: stamp.1,
        });
    }
    write_receipt(
        &root.join("verified-companions.json"),
        &CompanionReceipt {
            asset: asset.into(),
            files,
        },
    )
}

fn companions_ready(root: &Path, asset: &str) -> bool {
    if !companion_tree_valid(root, asset) {
        return false;
    }
    let Some(receipt) = read_receipt::<CompanionReceipt>(&root.join("verified-companions.json"))
    else {
        return false;
    };
    receipt.asset == asset
        && receipt.files.len() == companion_pins(asset).len()
        && receipt
            .files
            .iter()
            .zip(companion_pins(asset))
            .all(|(file, (name, size, hash))| {
                file.name == *name
                    && file.size == *size
                    && file.sha256 == *hash
                    && runtime_file(root, asset, name).is_some_and(|path| {
                        file_stamp(&path, *size, false) == Some((file.mtime_secs, file.mtime_nanos))
                    })
            })
}

fn verify_executable(root: &Path, asset: &str, name: &str) -> Result<(PathBuf, String), SttError> {
    let path = root.join(asset).join(name);
    let (size, hash) = executable_pin(asset, name).ok_or_else(unsafe_archive)?;
    let before = file_stamp(&path, size, true).ok_or_else(unsafe_archive)?;
    if !executable_within(&path, root)
        || !medical_core::net::verified_file(&path, size, hash)
        || file_stamp(&path, size, true) != Some(before)
    {
        return Err(SttError::ModelDownload(
            "Cohere executable verification failed".into(),
        ));
    }
    Ok((path, hash.into()))
}

fn verify_full_runtime(root: &Path, asset: &str) -> Result<(), SttError> {
    verify_companions(root, asset)?;
    verify_executable(root, asset, "transcribe")?;
    verify_executable(root, asset, "transcribe-server")?;
    if !companion_tree_valid(root, asset) {
        return Err(unsafe_archive());
    }
    Ok(())
}

fn cache_verified_runtime(root: &Path, asset: &str) -> Result<(), SttError> {
    cache_companions(root, asset)?;
    for (name, receipt_name) in [
        ("transcribe", "verified-runtime.json"),
        ("transcribe-server", "verified-server.json"),
    ] {
        let (size, hash) = executable_pin(asset, name).ok_or_else(unsafe_archive)?;
        let stamp =
            file_stamp(&root.join(asset).join(name), size, true).ok_or_else(unsafe_archive)?;
        write_receipt(
            &root.join(receipt_name),
            &RuntimeReceipt {
                version: "v2.0.0".into(),
                asset: asset.into(),
                archive_sha256: cohere_runtime_asset()?.1.into(),
                size,
                sha256: hash.into(),
                mtime_secs: stamp.0,
                mtime_nanos: stamp.1,
            },
        )?;
    }
    Ok(())
}

/// Recheck actual CLI + companion bytes immediately before inference, against
/// compiled provenance. Strictly read-only (never mutates receipt files while
/// holding `COHERE_LOCK.read()`), hashes `transcribe` once, and skips the
/// unused `transcribe-server` binary.
pub fn verified_cohere_runtime(data_dir: &Path) -> Result<PathBuf, SttError> {
    let (asset, _) = cohere_runtime_asset()?;
    let root = data_dir.join("bin/cohere");
    verify_companions(&root, asset)?;
    let (path, _hash) = verify_executable(&root, asset, "transcribe")?;
    if !companion_tree_valid(&root, asset) {
        return Err(unsafe_archive());
    }
    Ok(path)
}

pub fn cohere_runtime_path(data_dir: &Path) -> Result<PathBuf, SttError> {
    let (asset, _) = cohere_runtime_asset()?;
    Ok(data_dir.join("bin/cohere").join(asset).join("transcribe"))
}

/// Existing installations need no server receipt: compiled provenance is authoritative.
/// Strictly read-only (never mutates receipt files) and verifies only companions
/// + `transcribe-server` once.
pub fn verified_cohere_server(data_dir: &Path) -> Result<(PathBuf, u64, String), SttError> {
    let (asset, _) = cohere_runtime_asset()?;
    let root = data_dir.join("bin/cohere");
    verify_companions(&root, asset)?;
    let (path, hash) = verify_executable(&root, asset, "transcribe-server")?;
    if !companion_tree_valid(&root, asset) {
        return Err(unsafe_archive());
    }
    Ok((
        path,
        executable_pin(asset, "transcribe-server")
            .ok_or_else(unsafe_archive)?
            .0,
        hash,
    ))
}

pub fn cohere_runtime_info(data_dir: &Path) -> Result<ModelInfo, SttError> {
    let (asset, _) = cohere_runtime_asset()?;
    Ok(ModelInfo {
        id: COHERE_RUNTIME_ID.into(),
        filename: asset.into(),
        size_bytes: match asset {
            "transcribe-macos-aarch64" => 45_725_309,
            "transcribe-linux-x86_64" => 131_799_151,
            "transcribe-linux-aarch64" => 93_492_321,
            _ => unreachable!("supported runtime asset"),
        },
        download_url: format!(
            "https://github.com/second-state/cohere_transcribe_rs/releases/download/v2.0.0/{asset}.zip"
        ),
        description: "Cohere runtime v2.0.0 (Linux arm64 requires SVE)".into(),
        downloaded: runtime_ready(data_dir),
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeReceipt {
    version: String,
    asset: String,
    archive_sha256: String,
    size: u64,
    sha256: String,
    mtime_secs: u64,
    mtime_nanos: u32,
}

fn executable_within(path: &Path, root: &Path) -> bool {
    if !regular_within(path, root) {
        return false;
    }
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if metadata.len() == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

fn runtime_ready(data_dir: &Path) -> bool {
    let Ok((asset, _)) = cohere_runtime_asset() else {
        return false;
    };
    let root = data_dir.join("bin/cohere");
    companions_ready(&root, asset)
        && [
            ("transcribe", "verified-runtime.json"),
            ("transcribe-server", "verified-server.json"),
        ]
        .iter()
        .all(|(name, receipt_name)| {
            let executable = root.join(asset).join(name);
            let Some(receipt) = read_receipt::<RuntimeReceipt>(&root.join(receipt_name)) else {
                return false;
            };
            executable_within(&executable, &root)
                && runtime_receipt_matches(&receipt, asset, name)
                && file_stamp(&executable, receipt.size, true)
                    == Some((receipt.mtime_secs, receipt.mtime_nanos))
        })
}

fn runtime_receipt_matches(receipt: &RuntimeReceipt, asset: &str, name: &str) -> bool {
    receipt.version == "v2.0.0"
        && receipt.asset == asset
        && cohere_runtime_asset().is_ok_and(|(_, hash)| receipt.archive_sha256 == hash)
        && executable_pin(asset, name) == Some((receipt.size, receipt.sha256.as_str()))
}

// Called on EVERY runtime download/resume, even when fast readiness passed.
fn reverify_runtime(data_dir: &Path) -> Result<bool, SttError> {
    let (asset, _) = cohere_runtime_asset()?;
    let root = data_dir.join("bin/cohere");
    if verify_full_runtime(&root, asset).is_err() {
        return Ok(false);
    }
    cache_verified_runtime(&root, asset)?;
    Ok(true)
}

/// Owns transient paths through errors AND cancelled async tasks.
struct RemoveOnDrop(PathBuf);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let result = if self.0.is_dir() {
            std::fs::remove_dir_all(&self.0)
        } else {
            std::fs::remove_file(&self.0)
        };
        if let Err(error) = result
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("Cohere staging cleanup failed");
        }
    }
}

fn private_staging(root: &Path) -> Result<RemoveOnDrop, SttError> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = root.join(format!(
        "extracting-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&path)
        .map_err(|e| SttError::ModelDownload(e.to_string()))?;
    Ok(RemoveOnDrop(path))
}

// The receipt is derived only AFTER extraction from the SHA-verified archive.
// The guard is owned by this blocking task, so cancellation cannot race cleanup
// against an in-progress publication.
fn publish_runtime(root: &Path, asset: &str, staging: RemoveOnDrop) -> Result<(), SttError> {
    let extracted = staging.0.join(asset);
    let executable = extracted.join("transcribe");
    if !regular_within(&executable, &staging.0) {
        return Err(unsafe_archive());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| SttError::ModelDownload(e.to_string()))?;
    }
    if !executable_within(&executable, &staging.0) {
        return Err(unsafe_archive());
    }
    verify_companions(&staging.0, asset)?;
    verify_executable(&staging.0, asset, "transcribe")?;
    let size = std::fs::symlink_metadata(&executable)
        .map_err(|e| SttError::ModelDownload(e.to_string()))?
        .len();
    let before = file_stamp(&executable, size, true).ok_or_else(unsafe_archive)?;
    let receipt = RuntimeReceipt {
        version: "v2.0.0".into(),
        archive_sha256: cohere_runtime_asset()?.1.into(),
        mtime_secs: before.0,
        mtime_nanos: before.1,
        asset: asset.into(),
        size: std::fs::metadata(&executable)
            .map_err(|e| SttError::ModelDownload(e.to_string()))?
            .len(),
        sha256: medical_core::net::file_sha256(&executable)
            .map_err(|e| SttError::ModelDownload(e.to_string()))?,
    };
    let receipt_path = staging.0.join("verified-runtime.json");
    if file_stamp(&executable, receipt.size, true) != Some(before) {
        return Err(unsafe_archive());
    }
    write_receipt(&receipt_path, &receipt)?;
    let server = extracted.join("transcribe-server");
    let server_receipt = if server.exists() {
        if !regular_within(&server, &staging.0) {
            return Err(unsafe_archive());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755))
                .map_err(|_| unsafe_archive())?;
        }
        verify_executable(&staging.0, asset, "transcribe-server")?;
        let size = std::fs::metadata(&server)
            .map_err(|_| unsafe_archive())?
            .len();
        let stamp = file_stamp(&server, size, true).ok_or_else(unsafe_archive)?;
        let sha256 = medical_core::net::file_sha256(&server).map_err(|_| unsafe_archive())?;
        if !executable_within(&server, &staging.0) || file_stamp(&server, size, true) != Some(stamp)
        {
            return Err(unsafe_archive());
        }
        Some(RuntimeReceipt {
            version: "v2.0.0".into(),
            asset: asset.into(),
            archive_sha256: cohere_runtime_asset()?.1.into(),
            size,
            sha256,
            mtime_secs: stamp.0,
            mtime_nanos: stamp.1,
        })
    } else {
        None
    };
    verify_full_runtime(&staging.0, asset)?;
    let destination = root.join(asset);
    match std::fs::remove_dir_all(&destination) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(SttError::ModelDownload(format!(
                "Cannot replace Cohere runtime: {e}"
            )));
        }
    }
    std::fs::rename(extracted, destination).map_err(|e| SttError::ModelDownload(e.to_string()))?;
    std::fs::rename(&receipt_path, root.join("verified-runtime.json"))
        .map_err(|e| SttError::ModelDownload(e.to_string()))?;
    std::fs::rename(
        receipt_path.with_extension("json.sha256"),
        root.join("verified-runtime.json.sha256"),
    )
    .map_err(|e| SttError::ModelDownload(e.to_string()))?;
    if let Some(receipt) = server_receipt {
        write_receipt(&root.join("verified-server.json"), &receipt)?;
    } else {
        let _ = std::fs::remove_file(root.join("verified-server.json"));
        let _ = std::fs::remove_file(root.join("verified-server.json.sha256"));
    }
    cache_companions(root, asset)?;
    Ok(())
}

#[cfg(test)]
async fn install_runtime_archive(
    root: &Path,
    archive: &Path,
    asset: &str,
    program: &Path,
    timeout: std::time::Duration,
) -> Result<(), SttError> {
    install_runtime_archive_guarded(root, archive, asset, program, timeout, None).await
}

async fn acquire_cohere_read(
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<tokio::sync::RwLockReadGuard<'static, ()>, SttError> {
    match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => Err(SttError::Cancelled),
            guard = COHERE_LOCK.read() => Ok(guard),
        },
        None => Ok(COHERE_LOCK.read().await),
    }
}

async fn acquire_cohere_write(
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<tokio::sync::RwLockWriteGuard<'static, ()>, SttError> {
    match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => Err(SttError::Cancelled),
            guard = COHERE_LOCK.write() => Ok(guard),
        },
        None => Ok(COHERE_LOCK.write().await),
    }
}

async fn install_runtime_archive_guarded(
    root: &Path,
    archive: &Path,
    asset: &str,
    program: &Path,
    timeout: std::time::Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<(), SttError> {
    let staging = private_staging(root)?;
    extract_runtime(archive, &staging.0, program, timeout, cancel).await?;
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(SttError::Cancelled);
    }
    let mutation = acquire_cohere_write(cancel).await?;
    let root = root.to_owned();
    let asset = asset.to_owned();
    tokio::task::spawn_blocking(move || {
        let _mutation = mutation;
        publish_runtime(&root, &asset, staging)
    })
    .await
    .map_err(|_| SttError::ModelDownload("Cohere runtime publication failed".into()))?
}

fn unsafe_archive() -> SttError {
    SttError::ModelDownload("Unsafe or unsupported Cohere runtime zip".into())
}

/// Inspect the ZIP central directory and matching local names before unzip can
/// write anything. ZIP64/encrypted archives and special files are not needed by
/// the pinned releases and are rejected rather than interpreted ambiguously.
fn inspect_runtime_zip(bytes: &[u8]) -> Result<(), SttError> {
    let u16_at = |offset: usize| -> Result<usize, SttError> {
        Ok(u16::from_le_bytes(
            bytes
                .get(offset..offset + 2)
                .ok_or_else(unsafe_archive)?
                .try_into()
                .map_err(|_| unsafe_archive())?,
        ) as usize)
    };
    let u32_at = |offset: usize| -> Result<usize, SttError> {
        Ok(u32::from_le_bytes(
            bytes
                .get(offset..offset + 4)
                .ok_or_else(unsafe_archive)?
                .try_into()
                .map_err(|_| unsafe_archive())?,
        ) as usize)
    };
    let end = (bytes.len().saturating_sub(65557)..bytes.len().saturating_sub(21))
        .rev()
        .find(|&i| {
            bytes.get(i..i + 4) == Some(b"PK\x05\x06")
                && u16_at(i + 20).is_ok_and(|n| i + 22 + n == bytes.len())
        })
        .ok_or_else(unsafe_archive)?;
    if u16_at(end + 4)? != 0 || u16_at(end + 6)? != 0 {
        return Err(unsafe_archive());
    }
    let count = u16_at(end + 10)?;
    if count == 0 || count == 65535 || u16_at(end + 8)? != count {
        return Err(unsafe_archive());
    }
    let mut cursor = u32_at(end + 16)?;
    let central_start = cursor;
    let mut names = std::collections::HashSet::new();
    for _ in 0..count {
        if bytes.get(cursor..cursor + 4) != Some(b"PK\x01\x02") || u16_at(cursor + 8)? & 1 != 0 {
            return Err(unsafe_archive());
        }
        let length = u16_at(cursor + 28)?;
        let name = bytes
            .get(cursor + 46..cursor + 46 + length)
            .ok_or_else(unsafe_archive)?;
        let name_str = std::str::from_utf8(name).map_err(|_| unsafe_archive())?;
        if name_str.is_empty()
            || name_str.starts_with('/')
            || name_str.contains(['\\', ':'])
            || name_str.chars().any(char::is_control)
            || name_str.split('/').any(|p| p == ".." || p == ".")
            || !names.insert(name_str)
        {
            return Err(unsafe_archive());
        }
        let mode = (u32_at(cursor + 38)? >> 16) & 0o170000;
        if ![0, 0o100000, 0o040000].contains(&mode) {
            return Err(unsafe_archive());
        }
        let local = u32_at(cursor + 42)?;
        if bytes.get(local..local + 4) != Some(b"PK\x03\x04")
            || u16_at(local + 26)? != length
            || bytes.get(local + 30..local + 30 + length) != Some(name)
        {
            return Err(unsafe_archive());
        }
        cursor += 46 + length + u16_at(cursor + 30)? + u16_at(cursor + 32)?;
        if cursor > end {
            return Err(unsafe_archive());
        }
    }
    if cursor != end || cursor - central_start != u32_at(end + 12)? {
        return Err(unsafe_archive());
    }
    Ok(())
}

fn regular_within(path: &Path, root: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
        && match (path.canonicalize(), root.canonicalize()) {
            (Ok(file), Ok(root)) => file.starts_with(root),
            _ => false,
        }
}

async fn extract_runtime(
    archive: &Path,
    staging: &Path,
    program: &Path,
    timeout: std::time::Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<(), SttError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(SttError::Cancelled);
    }
    let inspect_path = archive.to_owned();
    tokio::task::spawn_blocking(move || {
        let bytes =
            std::fs::read(inspect_path).map_err(|e| SttError::ModelDownload(e.to_string()))?;
        inspect_runtime_zip(&bytes)
    })
    .await
    .map_err(|_| unsafe_archive())??;
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(SttError::Cancelled);
    }
    let mut command = tokio::process::Command::new(program);
    command
        .arg("-q")
        .arg(archive)
        .arg("-d")
        .arg(staging)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| {
        SttError::ModelDownload(
            "Cannot extract Cohere runtime; install system unzip and retry".into(),
        )
    })?;
    let status = match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => return Err(SttError::Cancelled),
            res = tokio::time::timeout(timeout, child.wait()) => res,
        },
        None => tokio::time::timeout(timeout, child.wait()).await,
    }
    .map_err(|_| SttError::ModelDownload("Cohere runtime extraction timed out".into()))?
    .map_err(|_| {
        SttError::ModelDownload(
            "Cannot extract Cohere runtime; install system unzip and retry".into(),
        )
    })?;
    if !status.success() {
        return Err(SttError::ModelDownload(
            "Cohere runtime extraction failed".into(),
        ));
    }
    Ok(())
}

/// User-initiated downloads only. Executable archives must match the pinned digest.
pub async fn download_cohere<F>(data_dir: &Path, id: &str, on_progress: F) -> Result<(), SttError>
where
    F: Fn(u64, u64) + Send + Sync + 'static,
{
    download_cohere_cancellable(data_dir, id, None, on_progress).await
}

/// Cancellable variant of [`download_cohere`].
///
/// Threads `cancel` through the lock wait, streamed HTTP downloads
/// (`download_file_cancellable`), and pre-extraction / per-file boundaries,
/// using unique `.tmp.<uuid>` staging files guarded by drop-cleanup so
/// cancellation never leaves partial artifacts or hangs callers.
pub async fn download_cohere_cancellable<F>(
    data_dir: &Path,
    id: &str,
    cancel: Option<tokio_util::sync::CancellationToken>,
    on_progress: F,
) -> Result<(), SttError>
where
    F: Fn(u64, u64) + Send + Sync + 'static,
{
    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(SttError::Cancelled);
    }
    if id == COHERE_RUNTIME_ID {
        let (asset, hash) = cohere_runtime_asset()?;
        let info = cohere_runtime_info(data_dir)?;
        // Briefly acquire write lock only to check/cache existing runtime;
        // release it BEFORE any network I/O so active inference is never
        // blocked behind a multi-minute download.
        {
            let verify_guard = acquire_cohere_write(cancel.as_ref()).await?;
            let verify_dir = data_dir.to_owned();
            let already_valid = tokio::task::spawn_blocking(move || {
                let _guard = verify_guard;
                reverify_runtime(&verify_dir)
            })
            .await
            .map_err(|_| SttError::ModelDownload("Cohere runtime verification failed".into()))??;
            if already_valid {
                return Ok(());
            }
        }
        if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(SttError::Cancelled);
        }
        let root = data_dir.join("bin/cohere");
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| SttError::ModelDownload(e.to_string()))?;
        let archive = root.join(format!("runtime.zip.tmp.{}", uuid::Uuid::new_v4()));
        let _archive_cleanup = RemoveOnDrop(archive.clone());
        // Stream HTTP download OUTSIDE COHERE_LOCK.
        medical_core::net::download_file_cancellable(
            &info.download_url,
            &archive,
            Some(hash),
            cancel.clone(),
            on_progress,
        )
        .await
        .map_err(|e| match e {
            medical_core::net::DownloadError::Cancelled => SttError::Cancelled,
            other => SttError::ModelDownload(other.to_string()),
        })?;
        if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(SttError::Cancelled);
        }
        // Extracts outside COHERE_LOCK, then acquires write lock only for atomic publish.
        install_runtime_archive_guarded(
            &root,
            &archive,
            asset,
            Path::new("unzip"),
            std::time::Duration::from_secs(120),
            cancel.as_ref(),
        )
        .await?;
    } else {
        let path = cohere_model_path(data_dir, id)?;
        let bundle = cohere_bundle(id)?;
        tokio::fs::create_dir_all(&path)
            .await
            .map_err(|e| SttError::ModelDownload(e.to_string()))?;

        // Check which bundle files are already valid under a brief shared read
        // lock, carrying forward their verified `FileReceipt` (including mtime)
        // so final publication detects any mid-download modification before
        // sealing `verified-bundle.json`. Release the lock before streaming up
        // to 4.3 GB over HTTP.
        let already_valid: [Option<FileReceipt>; 4] = {
            let read_guard = acquire_cohere_read(cancel.as_ref()).await?;
            let path_for_check = path.clone();
            let files = bundle.files;
            tokio::task::spawn_blocking(move || {
                let _guard = read_guard;
                std::array::from_fn(|idx| {
                    let file = files[idx];
                    verify_file_receipt(&path_for_check.join(file.name), file)
                })
            })
            .await
            .map_err(|e| SttError::ModelDownload(e.to_string()))?
        };

        // Stream missing/corrupt files into unique `.tmp.<uuid>` staging paths
        // completely OUTSIDE COHERE_LOCK so concurrent inference on any Cohere
        // model proceeds unimpeded.
        let progress = std::sync::Arc::new(on_progress);
        let mut staged: Vec<(CohereFile, PathBuf, ModelTmpCleanupGuard)> = Vec::new();
        for (file, existing_receipt) in bundle.files.into_iter().zip(already_valid.iter()) {
            if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                return Err(SttError::Cancelled);
            }
            if existing_receipt.is_some() {
                continue;
            }
            let progress = progress.clone();
            let staging = path.join(format!("{}.tmp.{}", file.name, uuid::Uuid::new_v4()));
            let staging_guard = ModelTmpCleanupGuard::new(staging.clone());
            medical_core::net::download_file_cancellable(
                &format!(
                    "https://huggingface.co/CohereLabs/{id}/resolve/{}/{}",
                    bundle.revision, file.name
                ),
                &staging,
                Some(file.sha256),
                cancel.clone(),
                move |done, total| progress(done, total),
            )
            .await
            .map_err(|e| match e {
                medical_core::net::DownloadError::Cancelled => SttError::Cancelled,
                other => SttError::ModelDownload(other.to_string()),
            })?;
            if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                return Err(SttError::Cancelled);
            }
            if tokio::fs::metadata(&staging)
                .await
                .map_err(|e| SttError::ModelDownload(e.to_string()))?
                .len()
                != file.size
            {
                return Err(SttError::ModelDownload(
                    "Cohere model file size mismatch".into(),
                ));
            }
            staged.push((file, staging, staging_guard));
        }

        if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(SttError::Cancelled);
        }

        // Acquire exclusive write lock ONLY for the final rename, mtime/hash
        // re-check of `already_valid` files, and receipt sealing — all offloaded
        // to `spawn_blocking` so sync filesystem I/O and SHA-256 never run on a
        // Tokio async worker thread.
        let write_guard = acquire_cohere_write(cancel.as_ref()).await?;
        tokio::task::spawn_blocking(move || {
            let _write_guard = write_guard;
            publish_cohere_bundle(&path, &bundle, staged, already_valid)
        })
        .await
        .map_err(|e| SttError::ModelDownload(e.to_string()))??;
    }
    Ok(())
}

/// Atomically publish staged Cohere model bundle files and seal
/// `verified-bundle.json` (must run inside `spawn_blocking` under
/// `COHERE_LOCK.write()`). Re-checks any `already_valid` file whose mtime
/// changed since the initial check via full SHA-256 before sealing.
fn publish_cohere_bundle(
    path: &Path,
    bundle: &CohereBundle,
    staged: Vec<(CohereFile, PathBuf, ModelTmpCleanupGuard)>,
    already_valid: [Option<FileReceipt>; 4],
) -> Result<(), SttError> {
    let _ = std::fs::remove_file(path.join("verified-bundle.json"));
    for (file, staging, mut staging_guard) in staged {
        let destination = path.join(file.name);
        std::fs::rename(&staging, &destination)
            .map_err(|e| SttError::ModelDownload(e.to_string()))?;
        staging_guard.defuse();
    }
    let mut receipts = Vec::with_capacity(bundle.files.len());
    for (file, prior_receipt) in bundle.files.into_iter().zip(already_valid) {
        let destination = path.join(file.name);
        let receipt = match prior_receipt {
            Some(prev) => {
                // Fast path: untouched since our initial verified check.
                if file_stamp(&destination, file.size, false)
                    == Some((prev.mtime_secs, prev.mtime_nanos))
                {
                    prev
                } else {
                    // File mtime/metadata changed during the download window —
                    // re-verify full SHA-256 before sealing it into the receipt.
                    verify_file_receipt(&destination, file).ok_or_else(|| {
                        SttError::ModelDownload(
                            "Cohere model file changed and failed verification during download"
                                .into(),
                        )
                    })?
                }
            }
            None => file_receipt(&destination, file).ok_or_else(|| {
                SttError::ModelDownload("Cohere model metadata changed after verification".into())
            })?,
        };
        receipts.push(receipt);
    }
    write_receipt(
        &path.join("verified-bundle.json"),
        &BundleReceipt {
            revision: bundle.revision.into(),
            files: receipts,
        },
    )
}

pub async fn delete_cohere<F, Fut>(
    data_dir: &Path,
    id: &str,
    check_active: F,
) -> Result<(), SttError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), SttError>>,
{
    let _guard = COHERE_LOCK.write().await;
    let _settings = cohere_settings_lock().await;
    check_active().await?;
    let path = if id == COHERE_RUNTIME_ID {
        data_dir.join("bin/cohere")
    } else {
        cohere_model_path(data_dir, id)?
    };
    tokio::task::spawn_blocking(move || {
        let _guards = (_guard, _settings);
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(SttError::ModelDownload(e.to_string())),
        }
    })
    .await
    .map_err(|_| SttError::ModelDownload("Cohere deletion task failed".into()))?
}

#[cfg(test)]
mod cohere_model_tests {
    use super::*;
    #[tokio::test]
    async fn queued_delete_rechecks_selection_after_waiting_for_inference() {
        let root = tempfile::tempdir().unwrap();
        let id = "cohere-transcribe-2.0";
        let path = cohere_model_path(root.path(), id).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        let inference = COHERE_LOCK.read().await;
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let check = active.clone();
        let data_dir = root.path().to_owned();
        let (queued, started) = tokio::sync::oneshot::channel();
        let deletion = tokio::spawn(async move {
            queued.send(()).unwrap();
            delete_cohere(&data_dir, id, || async {
                if check.load(std::sync::atomic::Ordering::SeqCst) {
                    Err(SttError::ModelDownload("active resource".into()))
                } else {
                    Ok(())
                }
            })
            .await
        });
        started.await.unwrap();
        // Settings selection is independent of inference, but serialized with
        // the final active check and deletion via the shared mutation boundary.
        {
            let _save = cohere_settings_lock().await;
            active.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        drop(inference);
        assert!(deletion.await.unwrap().is_err());
        assert!(path.is_dir());
        {
            let _save = cohere_settings_lock().await;
            active.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        delete_cohere(root.path(), id, || async { Ok(()) })
            .await
            .unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn settings_write_is_excluded_after_active_check_until_removal_finishes() {
        let root = tempfile::tempdir().unwrap();
        let id = "cohere-transcribe-2.0";
        let path = cohere_model_path(root.path(), id).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        let (checked, check_done) = tokio::sync::oneshot::channel();
        let (resume, paused) = tokio::sync::oneshot::channel();
        let data = root.path().to_owned();
        let removal = tokio::spawn(async move {
            delete_cohere(&data, id, || async {
                // The final active-selection check has succeeded. Pause at
                // the boundary immediately before returning to directory removal.
                checked.send(()).unwrap();
                paused.await.unwrap();
                Ok(())
            })
            .await
        });
        check_done.await.unwrap();
        let (attempt, attempted) = tokio::sync::oneshot::channel();
        let (finished, mut pending) = tokio::sync::oneshot::channel();
        let removed_path = path.clone();
        let write = tokio::spawn(async move {
            attempt.send(()).unwrap();
            let _selection = cohere_settings_lock().await;
            assert!(
                !removed_path.exists(),
                "selection must wait until removal finishes"
            );
            finished.send(()).unwrap();
        });
        attempted.await.unwrap();
        assert!(matches!(
            pending.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(path.exists());
        resume.send(()).unwrap();
        removal.await.unwrap().unwrap();
        write.await.unwrap();
        pending.await.unwrap();
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn aborting_extraction_kills_child_and_removes_private_staging() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("fixture.zip");
        std::fs::write(&archive, zip_entry("runtime/transcribe", 0o100755)).unwrap();
        let extractor = root.path().join("extract");
        script(
            &extractor,
            "#!/bin/sh\nprintf '%s\\n%s\\n' \"$$\" \"$4\" > \"${2%/*}/launched\"\nexec sleep 30\n",
        );
        let marker = root.path().join("launched");
        let task_root = root.path().to_owned();
        let task = tokio::spawn(async move {
            install_runtime_archive(
                &task_root,
                &archive,
                "runtime",
                &extractor,
                std::time::Duration::from_secs(30),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !marker.is_file() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let marker = std::fs::read_to_string(marker).unwrap();
        let mut lines = marker.lines();
        let pid = lines.next().unwrap();
        let staging = PathBuf::from(lines.next().unwrap());
        assert!(staging.is_dir());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!staging.exists());
        for _ in 0..50 {
            if !tokio::process::Command::new("kill")
                .args(["-0", pid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .unwrap()
                .success()
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("extraction child remained alive after abort");
    }

    #[cfg(unix)]
    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Executes byte-for-byte integrity checks against all three pinned release
    /// archives without executing foreign-platform binaries or loading models.
    #[cfg(unix)]
    #[test]
    #[ignore = "requires SHA-pinned release ZIPs in FERRISCRIBE_COHERE_ARCHIVE_DIR"]
    fn complete_release_dependency_closures_reject_tamper_links_missing_and_extra_files() {
        let archives = PathBuf::from(
            std::env::var_os("FERRISCRIBE_COHERE_ARCHIVE_DIR").expect("archive fixture directory"),
        );
        for (os, arch) in [
            ("macos", "aarch64"),
            ("linux", "x86_64"),
            ("linux", "aarch64"),
        ] {
            let (asset, archive_hash) = cohere_runtime_asset_for(os, arch).unwrap();
            let archive = archives.join(format!("{asset}.zip"));
            assert!(medical_core::net::verified_file(
                &archive,
                std::fs::metadata(&archive).unwrap().len(),
                archive_hash
            ));
            let root = tempfile::tempdir().unwrap();
            assert!(
                std::process::Command::new("unzip")
                    .args(["-q"])
                    .arg(&archive)
                    .arg("-d")
                    .arg(root.path())
                    .status()
                    .unwrap()
                    .success()
            );
            verify_full_runtime(root.path(), asset).unwrap();
            cache_companions(root.path(), asset).unwrap();
            assert!(companions_ready(root.path(), asset));
            let (name, size, _) = companion_pins(asset)[0];
            let companion = root.path().join(asset).join(name);
            let saved = root.path().join("saved-companion");
            std::fs::rename(&companion, &saved).unwrap();
            std::fs::File::create(&companion)
                .unwrap()
                .set_len(size)
                .unwrap();
            let stamp = file_stamp(&companion, size, false).unwrap();
            let mut forged =
                read_receipt::<CompanionReceipt>(&root.path().join("verified-companions.json"))
                    .unwrap();
            forged.files[0] = FileReceipt {
                name: name.into(),
                size,
                sha256: medical_core::net::file_sha256(&companion).unwrap(),
                mtime_secs: stamp.0,
                mtime_nanos: stamp.1,
            };
            write_receipt(&root.path().join("verified-companions.json"), &forged).unwrap();
            assert!(verify_executable(root.path(), asset, "transcribe").is_ok());
            assert!(verify_executable(root.path(), asset, "transcribe-server").is_ok());
            assert!(verify_full_runtime(root.path(), asset).is_err());
            assert!(!companions_ready(root.path(), asset));
            std::fs::remove_file(&companion).unwrap();
            std::os::unix::fs::symlink(&saved, &companion).unwrap();
            assert!(verify_full_runtime(root.path(), asset).is_err());
            std::fs::remove_file(&companion).unwrap();
            assert!(verify_full_runtime(root.path(), asset).is_err());
            std::fs::rename(&saved, &companion).unwrap();
            let extra = root.path().join(asset).join("libtorch/lib/unexpected.so");
            std::fs::create_dir_all(extra.parent().unwrap()).unwrap();
            std::fs::write(&extra, b"untrusted native code").unwrap();
            assert!(verify_full_runtime(root.path(), asset).is_err());
            std::fs::remove_file(extra).unwrap();
            if os == "macos" {
                std::fs::remove_dir_all(root.path().join(asset).join("libtorch")).unwrap();
            }
            assert!(runtime_file(root.path(), asset, "../saved-companion").is_none());
            verify_full_runtime(root.path(), asset).unwrap();
            eprintln!(
                "Verified complete pinned runtime, forged receipt rejection, symlink/missing rejection, and closed library allowlist: {asset}"
            );
        }
    }

    #[test]
    fn executable_catalog_covers_supported_platforms_and_rejects_windows() {
        assert!(cohere_runtime_asset_for("windows", "x86_64").is_err());
        for (os, arch) in [
            ("macos", "aarch64"),
            ("linux", "x86_64"),
            ("linux", "aarch64"),
        ] {
            let (asset, _) = cohere_runtime_asset_for(os, arch).unwrap();
            for name in ["transcribe", "transcribe-server"] {
                let (size, hash) = executable_pin(asset, name).unwrap();
                assert!(size > 1_000_000);
                assert_eq!(hash.len(), 64);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn forged_receipts_cannot_authorize_either_runtime_executable() {
        let Ok((asset, archive_hash)) = cohere_runtime_asset() else {
            return;
        };
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("bin/cohere");
        std::fs::create_dir_all(root.join(asset)).unwrap();
        for (name, receipt_name) in [
            ("transcribe", "verified-runtime.json"),
            ("transcribe-server", "verified-server.json"),
        ] {
            let executable = root.join(asset).join(name);
            script(&executable, "#!/bin/sh\nexit 0\n");
            let size = std::fs::metadata(&executable).unwrap().len();
            let stamp = file_stamp(&executable, size, true).unwrap();
            // The attacker controls EVERY field and recomputes the sidecar.
            write_receipt(
                &root.join(receipt_name),
                &RuntimeReceipt {
                    version: "v2.0.0".into(),
                    asset: asset.into(),
                    archive_sha256: archive_hash.into(),
                    size,
                    sha256: medical_core::net::file_sha256(&executable).unwrap(),
                    mtime_secs: stamp.0,
                    mtime_nanos: stamp.1,
                },
            )
            .unwrap();
        }
        assert!(verified_cohere_runtime(data.path()).is_err());
        assert!(verified_cohere_server(data.path()).is_err());
        assert!(!runtime_ready(data.path()));
        assert!(!reverify_runtime(data.path()).unwrap());
        // Receipt absence cannot weaken the compiled-in identity either.
        std::fs::remove_file(root.join("verified-server.json")).unwrap();
        assert!(verified_cohere_server(data.path()).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extraction_refuses_unpinned_executables_before_publication() {
        let Ok((asset, _)) = cohere_runtime_asset() else {
            return;
        };
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("bin/cohere");
        std::fs::create_dir_all(&root).unwrap();
        let archive = data.path().join("fixture.zip");
        std::fs::write(
            &archive,
            zip_entry(&format!("{asset}/transcribe"), 0o100755),
        )
        .unwrap();
        let extractor = data.path().join("extract");
        script(
            &extractor,
            &format!(
                "#!/bin/sh\nmkdir -p \"$4/{asset}\"\nprintf 'abc' > \"$4/{asset}/transcribe\"\n"
            ),
        );
        assert!(
            install_runtime_archive(
                &root,
                &archive,
                asset,
                &extractor,
                std::time::Duration::from_secs(2)
            )
            .await
            .is_err()
        );
        assert!(!root.join("verified-runtime.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extraction_failure_timeout_and_publication_errors_clean_staging() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("fixture.zip");
        std::fs::write(&archive, zip_entry("runtime/transcribe", 0o100755)).unwrap();
        let extractor = root.path().join("extract");
        for body in ["#!/bin/sh\nexit 7\n", "#!/bin/sh\nexec sleep 30\n"] {
            script(&extractor, body);
            assert!(
                install_runtime_archive(
                    root.path(),
                    &archive,
                    "runtime",
                    &extractor,
                    std::time::Duration::from_secs(2)
                )
                .await
                .is_err()
            );
            assert!(!std::fs::read_dir(root.path()).unwrap().any(|e| {
                e.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("extracting-")
            }));
        }
        for fail_receipt in [false, true] {
            let staging = private_staging(root.path()).unwrap();
            let staging_path = staging.0.clone();
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&staging_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            std::fs::create_dir(staging_path.join("runtime")).unwrap();
            std::fs::write(staging_path.join("runtime/transcribe"), b"abc").unwrap();
            if fail_receipt {
                std::fs::create_dir(root.path().join("verified-runtime.json")).unwrap();
            } else {
                std::fs::write(root.path().join("runtime"), b"blocks destination removal").unwrap();
            }
            assert!(publish_runtime(root.path(), "runtime", staging).is_err());
            assert!(!staging_path.exists());
            if !fail_receipt {
                std::fs::remove_file(root.path().join("runtime")).unwrap();
            }
        }
    }

    pub(super) fn zip_entry(name: &str, mode: u32) -> Vec<u8> {
        let mut bytes = vec![0; 30];
        bytes[..4].copy_from_slice(b"PK\x03\x04");
        bytes[26..28].copy_from_slice(&(name.len() as u16).to_le_bytes());
        bytes.extend(name.as_bytes());
        let central = bytes.len();
        bytes.resize(central + 46, 0);
        bytes[central..central + 4].copy_from_slice(b"PK\x01\x02");
        bytes[central + 28..central + 30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        bytes[central + 38..central + 42].copy_from_slice(&(mode << 16).to_le_bytes());
        bytes.extend(name.as_bytes());
        let end = bytes.len();
        bytes.resize(end + 22, 0);
        bytes[end..end + 4].copy_from_slice(b"PK\x05\x06");
        bytes[end + 8..end + 10].copy_from_slice(&1u16.to_le_bytes());
        bytes[end + 10..end + 12].copy_from_slice(&1u16.to_le_bytes());
        bytes[end + 12..end + 16].copy_from_slice(&((end - central) as u32).to_le_bytes());
        bytes[end + 16..end + 20].copy_from_slice(&(central as u32).to_le_bytes());
        bytes
    }

    #[test]
    fn zip_inspection_rejects_traversal_absolute_names_and_symlinks() {
        assert!(inspect_runtime_zip(&zip_entry("runtime/transcribe", 0o100755)).is_ok());
        for name in [
            "../outside",
            "/outside",
            "runtime/../../outside",
            "C:/outside",
            "runtime\\..\\outside",
        ] {
            assert!(inspect_runtime_zip(&zip_entry(name, 0o100755)).is_err());
        }
        assert!(inspect_runtime_zip(&zip_entry("runtime/link", 0o120777)).is_err());
        assert!(inspect_runtime_zip(b"not a zip").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn executable_must_be_regular_and_inside_staging() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let executable = root.path().join("transcribe");
        std::os::unix::fs::symlink(outside.path(), &executable).unwrap();
        assert!(!regular_within(&executable, root.path()));
        std::fs::remove_file(&executable).unwrap();
        std::fs::write(&executable, b"runtime").unwrap();
        assert!(regular_within(&executable, root.path()));
        assert!(!regular_within(outside.path(), root.path()));
    }

    #[cfg(unix)]
    #[test]
    fn multigigabyte_bundle_and_runtime_readiness_use_metadata_in_under_one_ms() {
        use std::os::unix::fs::PermissionsExt;
        let data = tempfile::tempdir().unwrap();
        let Ok((asset, _archive_hash)) = cohere_runtime_asset() else {
            return;
        };
        let root = data.path().join("models");
        std::fs::create_dir(&root).unwrap();
        // Sparse stand-ins represent already-stream-verified downloads. The
        // synthetic digests deliberately cannot match their contents: readiness
        // must trust the sealed receipt and must NEVER open/hash these assets.
        let bundle = CohereBundle {
            revision: "fixture",
            files: COHERE_FILES.map(|name| CohereFile {
                name,
                size: if name == "model.safetensors" {
                    4_294_823_566
                } else {
                    3
                },
                sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            }),
        };
        for file in bundle.files {
            std::fs::File::create(root.join(file.name))
                .unwrap()
                .set_len(file.size)
                .unwrap();
        }
        write_receipt(
            &root.join("verified-bundle.json"),
            &BundleReceipt {
                revision: bundle.revision.into(),
                files: bundle
                    .files
                    .iter()
                    .map(|f| file_receipt(&root.join(f.name), *f).unwrap())
                    .collect(),
            },
        )
        .unwrap();
        let runtime_root = data.path().join("bin/cohere");
        for (name, size, _) in companion_pins(asset) {
            let path = runtime_root.join(asset).join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::File::create(path).unwrap().set_len(*size).unwrap();
        }
        for name in ["transcribe", "transcribe-server"] {
            let (size, _) = executable_pin(asset, name).unwrap();
            let path = runtime_root.join(asset).join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::File::create(&path).unwrap().set_len(size).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        cache_verified_runtime(&runtime_root, asset).unwrap();
        // Take the best warmed sample to exclude unrelated scheduler pauses.
        let mut bundle_time = std::time::Duration::MAX;
        let mut runtime_time = std::time::Duration::MAX;
        for _ in 0..20 {
            let start = std::time::Instant::now();
            assert!(bundle_ready(&root, &bundle));
            bundle_time = bundle_time.min(start.elapsed());
            let start = std::time::Instant::now();
            assert!(runtime_ready(data.path()));
            runtime_time = runtime_time.min(start.elapsed());
        }
        assert!(
            bundle_time < std::time::Duration::from_millis(1),
            "bundle metadata check: {bundle_time:?}"
        );
        assert!(
            runtime_time < std::time::Duration::from_millis(1),
            "runtime metadata check: {runtime_time:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bundle_receipts_reject_tampering_symlinks_and_changed_metadata_then_reverify() {
        let root = tempfile::tempdir().unwrap();
        let bundle = CohereBundle {
            revision: "fixture",
            files: COHERE_FILES.map(|name| CohereFile {
                name,
                size: 3,
                sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            }),
        };
        for f in bundle.files {
            std::fs::write(root.path().join(f.name), b"abc").unwrap();
        }
        let seal = || {
            let receipt = BundleReceipt {
                revision: bundle.revision.into(),
                files: bundle
                    .files
                    .iter()
                    .map(|f| verify_file_receipt(&root.path().join(f.name), *f).unwrap())
                    .collect(),
            };
            write_receipt(&root.path().join("verified-bundle.json"), &receipt).unwrap();
        };
        seal();
        assert!(bundle_ready(root.path(), &bundle));
        let file = root.path().join("tokenizer.json");
        let changed = std::time::SystemTime::now() + std::time::Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(changed)
            .unwrap();
        assert!(!bundle_ready(root.path(), &bundle));
        seal();
        assert!(bundle_ready(root.path(), &bundle)); // full resume hash accepts an unchanged asset
        std::fs::write(&file, b"bad").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(changed + std::time::Duration::from_secs(1))
            .unwrap();
        assert!(!bundle_ready(root.path(), &bundle));
        assert!(verify_file_receipt(&file, bundle.files[2]).is_none()); // download must repair rather than skip
        std::fs::write(&file, b"abc").unwrap();
        seal();
        std::fs::write(&file, b"").unwrap();
        assert!(!bundle_ready(root.path(), &bundle));
        std::fs::write(&file, b"abc").unwrap();
        seal();
        std::fs::remove_file(&file).unwrap();
        let other = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(other.path(), b"abc").unwrap();
        std::os::unix::fs::symlink(other.path(), &file).unwrap();
        assert!(!bundle_ready(root.path(), &bundle));
        assert!(verify_file_receipt(&file, bundle.files[2]).is_none());
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, b"abc").unwrap();
        seal();
        let receipt_path = root.path().join("verified-bundle.json");
        let mut receipt = read_receipt::<BundleReceipt>(&receipt_path).unwrap();
        receipt.files[0].sha256 = "0".repeat(64);
        write_receipt(&receipt_path, &receipt).unwrap(); // even a sealed receipt must match pinned hashes
        assert!(!bundle_ready(root.path(), &bundle));
        seal();
        std::fs::write(&receipt_path, b"{}").unwrap();
        assert!(!bundle_ready(root.path(), &bundle));
        std::fs::remove_file(&receipt_path).unwrap();
        assert!(!bundle_ready(root.path(), &bundle));
    }

    #[test]
    fn receipt_does_not_hide_same_size_corruption_or_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        // SHA256("abc"): small fixture exercises the production bundle validator.
        let bundle = CohereBundle {
            revision: "fixture-revision",
            files: COHERE_FILES.map(|name| CohereFile {
                name,
                size: 3,
                sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            }),
        };
        for file in bundle.files {
            std::fs::write(dir.path().join(file.name), b"abc").unwrap();
        }
        assert!(!bundle_ready(dir.path(), &bundle));
        let receipt = BundleReceipt {
            revision: bundle.revision.into(),
            files: bundle
                .files
                .iter()
                .map(|file| verify_file_receipt(&dir.path().join(file.name), *file).unwrap())
                .collect(),
        };
        write_receipt(&dir.path().join("verified-bundle.json"), &receipt).unwrap();
        assert!(bundle_ready(dir.path(), &bundle));
        std::fs::write(dir.path().join("tokenizer.json"), b"xyz").unwrap();
        std::fs::File::options()
            .write(true)
            .open(dir.path().join("tokenizer.json"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1))
            .unwrap();
        assert!(!bundle_ready(dir.path(), &bundle));
        std::fs::remove_file(dir.path().join("model.safetensors")).unwrap();
        assert!(!bundle_ready(dir.path(), &bundle));
    }

    #[test]
    fn models_require_all_four_nonempty_files_and_reject_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let path = cohere_model_path(dir.path(), COHERE_MODEL_IDS[0]).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        for file in &COHERE_FILES[..3] {
            std::fs::write(path.join(file), b"{}").unwrap();
        }
        assert!(!available_cohere_models(dir.path())[0].downloaded);
        std::fs::write(path.join(COHERE_FILES[3]), b"").unwrap();
        assert!(!available_cohere_models(dir.path())[0].downloaded);
        std::fs::write(path.join(COHERE_FILES[3]), b"model").unwrap();
        assert!(!available_cohere_models(dir.path())[0].downloaded);
        assert!(!available_cohere_models(dir.path())[1].downloaded);
        assert!(cohere_model_path(dir.path(), "../whisper").is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn whisper_model_filenames() {
        assert_eq!(whisper_model_filename("base"), Some("ggml-base.bin"));
        assert_eq!(
            whisper_model_filename("base-q5_1"),
            Some("ggml-base-q5_1.bin")
        );
        assert_eq!(whisper_model_filename("small"), Some("ggml-small.bin"));
        assert_eq!(
            whisper_model_filename("small-q5_1"),
            Some("ggml-small-q5_1.bin")
        );
        assert_eq!(whisper_model_filename("medium"), Some("ggml-medium.bin"));
        assert_eq!(
            whisper_model_filename("large-v3-turbo"),
            Some("ggml-large-v3-turbo.bin")
        );
        assert_eq!(
            whisper_model_filename("large-v3-turbo-q5_0"),
            Some("ggml-large-v3-turbo-q5_0.bin")
        );
        assert_eq!(whisper_model_filename("unknown"), None);
    }

    #[test]
    fn path_resolution() {
        let base = Path::new("/tmp/app_data");
        assert_eq!(models_dir(base), Path::new("/tmp/app_data/models"));
        assert_eq!(whisper_dir(base), Path::new("/tmp/app_data/models/whisper"));
        assert_eq!(
            pyannote_dir(base),
            Path::new("/tmp/app_data/models/pyannote")
        );
        assert_eq!(
            whisper_model_path(base, "ggml-base.bin"),
            Path::new("/tmp/app_data/models/whisper/ggml-base.bin")
        );
        assert_eq!(
            pyannote_model_path(base, "segmentation.onnx"),
            Path::new("/tmp/app_data/models/pyannote/segmentation.onnx")
        );
    }

    #[test]
    fn available_models_list() {
        // Use a path that definitely does not exist so downloaded = false for all
        let base = Path::new("/tmp/__nonexistent_ferriscribe_test_dir__");
        let models = available_whisper_models(base);
        assert_eq!(models.len(), 7);
        assert!(models.iter().all(|m| !m.downloaded));
        // Every catalog id must resolve to a filename — a missing match arm
        // silently falls back to large-v3-turbo at provider build time.
        for m in &models {
            assert!(
                whisper_model_filename(&m.id).is_some(),
                "catalog id {} has no filename mapping",
                m.id
            );
        }
    }

    #[test]
    fn zero_byte_model_files_are_not_reported_as_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let whisper_file = whisper_model_path(dir.path(), "ggml-base.bin");
        std::fs::create_dir_all(whisper_file.parent().unwrap()).unwrap();
        std::fs::write(&whisper_file, b"").unwrap();

        let pyannote_file = pyannote_model_path(dir.path(), "segmentation-3.0.onnx");
        std::fs::create_dir_all(pyannote_file.parent().unwrap()).unwrap();
        std::fs::write(&pyannote_file, b"").unwrap();

        let whisper = available_whisper_models(dir.path());
        assert!(
            !whisper.iter().find(|m| m.id == "base").unwrap().downloaded,
            "zero-byte whisper file must not report downloaded"
        );
        let pyannote = available_pyannote_models(dir.path());
        assert!(
            !pyannote
                .iter()
                .find(|m| m.id == "pyannote-segmentation")
                .unwrap()
                .downloaded,
            "zero-byte pyannote file must not report downloaded"
        );

        // Truncated catalog files must ALSO report not downloaded.
        std::fs::write(&whisper_file, b"weights").unwrap();
        std::fs::write(&pyannote_file, b"onnx").unwrap();
        assert!(
            !available_whisper_models(dir.path())
                .iter()
                .find(|m| m.id == "base")
                .unwrap()
                .downloaded,
            "truncated whisper catalog file must not report downloaded"
        );
        assert!(
            !available_pyannote_models(dir.path())
                .iter()
                .find(|m| m.id == "pyannote-segmentation")
                .unwrap()
                .downloaded,
            "truncated pyannote catalog file must not report downloaded"
        );

        // Exact catalog sizes (sparse files) report downloaded = true.
        std::fs::File::create(&whisper_file)
            .unwrap()
            .set_len(147_951_465)
            .unwrap();
        std::fs::File::create(&pyannote_file)
            .unwrap()
            .set_len(5_983_836)
            .unwrap();
        assert!(
            available_whisper_models(dir.path())
                .iter()
                .find(|m| m.id == "base")
                .unwrap()
                .downloaded
        );
        assert!(
            available_pyannote_models(dir.path())
                .iter()
                .find(|m| m.id == "pyannote-segmentation")
                .unwrap()
                .downloaded
        );
    }

    #[test]
    fn sweep_orphaned_model_tmp_files_cleans_only_tmp_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let wdir = whisper_dir(dir.path());
        let pdir = pyannote_dir(dir.path());
        std::fs::create_dir_all(&wdir).unwrap();
        std::fs::create_dir_all(&pdir).unwrap();

        let real_w = wdir.join("ggml-base.bin");
        let legacy_tmp = wdir.join("ggml-base.tmp");
        let uuid_tmp = wdir.join("ggml-large-v3-turbo.bin.tmp.1234-5678");
        let real_p = pdir.join("segmentation-3.0.onnx");
        let p_tmp = pdir.join("segmentation-3.0.onnx.tmp.abcd");

        for p in [&real_w, &legacy_tmp, &uuid_tmp, &real_p, &p_tmp] {
            std::fs::write(p, b"data").unwrap();
        }

        let removed = sweep_orphaned_model_tmp_files(dir.path());
        assert_eq!(removed, 3);
        assert!(real_w.exists());
        assert!(real_p.exists());
        assert!(!legacy_tmp.exists());
        assert!(!uuid_tmp.exists());
        assert!(!p_tmp.exists());
    }

    #[tokio::test]
    async fn download_model_cancellable_rejects_zero_byte_and_honors_cancel() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/empty.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(Vec::<u8>::new()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/slow.bin"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(vec![1u8; 1024])
                    .set_delay(std::time::Duration::from_secs(5)),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let empty_dest = dir.path().join("models/whisper/ggml-empty.bin");
        let err = download_model_cancellable(
            &format!("{}/empty.bin", server.uri()),
            &empty_dest,
            None,
            |_, _| {},
        )
        .await
        .expect_err("zero-byte response must be rejected");
        assert!(matches!(err, SttError::ModelDownload(_)));
        assert!(!empty_dest.exists());
        // No leftover .tmp.* files in directory
        let remaining: Vec<_> = std::fs::read_dir(empty_dest.parent().unwrap())
            .unwrap()
            .collect();
        assert!(
            remaining.is_empty(),
            "temp file must be cleaned up on error"
        );

        // Pre-cancelled token aborts immediately without writing dest or tmp.
        let slow_dest = dir.path().join("models/whisper/ggml-slow.bin");
        let token = tokio_util::sync::CancellationToken::new();
        let cancel_clone = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });
        let err = download_model_cancellable(
            &format!("{}/slow.bin", server.uri()),
            &slow_dest,
            Some(token),
            |_, _| {},
        )
        .await
        .expect_err("cancelled download must return Err");
        assert!(matches!(err, SttError::Cancelled));
        assert!(!slow_dest.exists());
        let remaining: Vec<_> = std::fs::read_dir(slow_dest.parent().unwrap())
            .unwrap()
            .collect();
        assert!(
            remaining.is_empty(),
            "temp file must be cleaned up on cancel"
        );
    }

    #[tokio::test]
    async fn download_cohere_cancellable_aborts_cleanly_for_runtime_and_model_and_during_lock_wait()
    {
        let dir = tempfile::tempdir().unwrap();

        // 1. Pre-cancelled token aborts both runtime and model IDs immediately with SttError::Cancelled.
        let pre_cancelled = tokio_util::sync::CancellationToken::new();
        pre_cancelled.cancel();
        for id in [COHERE_RUNTIME_ID, "cohere-transcribe-2.0"] {
            let err =
                download_cohere_cancellable(dir.path(), id, Some(pre_cancelled.clone()), |_, _| {})
                    .await
                    .expect_err("pre-cancelled cohere download must fail");
            assert!(
                matches!(err, SttError::Cancelled),
                "expected Cancelled for {id}, got {err:?}"
            );
        }

        // 2. Cancelling while waiting on COHERE_LOCK aborts cleanly instead of hanging.
        let lock_holder = COHERE_LOCK.write().await;
        let wait_token = tokio_util::sync::CancellationToken::new();
        let cancel_trigger = wait_token.clone();
        let data_dir = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            download_cohere_cancellable(
                &data_dir,
                "cohere-transcribe-2.0",
                Some(wait_token),
                |_, _| {},
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        cancel_trigger.cancel();
        let err = task
            .await
            .unwrap()
            .expect_err("lock-waiting cohere download must cancel");
        assert!(matches!(err, SttError::Cancelled));
        drop(lock_holder);

        // 3. Orphaned Cohere .tmp.* and legacy .part files are swept on boot.
        let cohere_bin = dir.path().join("bin/cohere");
        let cohere_model = dir.path().join("models/cohere/cohere-transcribe-2.0");
        std::fs::create_dir_all(&cohere_bin).unwrap();
        std::fs::create_dir_all(&cohere_model).unwrap();
        let runtime_tmp = cohere_bin.join("runtime.zip.tmp.1234");
        let runtime_part = cohere_bin.join("runtime.zip.part");
        let model_tmp = cohere_model.join("model.safetensors.tmp.abcd");
        let model_real = cohere_model.join("config.json");
        for p in [&runtime_tmp, &runtime_part, &model_tmp, &model_real] {
            std::fs::write(p, b"x").unwrap();
        }
        assert_eq!(sweep_orphaned_model_tmp_files(dir.path()), 3);
        assert!(!runtime_tmp.exists());
        assert!(!runtime_part.exists());
        assert!(!model_tmp.exists());
        assert!(model_real.exists());
    }

    #[tokio::test]
    async fn download_model_rejects_size_mismatch_and_html_payloads_and_cleans_staging() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/short.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![1u8; 32]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/html.bin"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/octet-stream")
                    .set_body_bytes(b"  <!DOCTYPE html><html><body>Login</body></html>".to_vec()),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/exact.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0xAB; 64]))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();

        // Wrong size rejected and staging file cleaned up.
        let short_dest = dir.path().join("models/whisper/short.bin");
        let err = download_model_cancellable_with_size(
            &format!("{}/short.bin", server.uri()),
            &short_dest,
            Some(64),
            None,
            |_, _| {},
        )
        .await
        .expect_err("size mismatch must be rejected");
        assert!(
            err.to_string().contains("size mismatch"),
            "unexpected error: {err}"
        );
        assert!(!short_dest.exists());
        assert!(
            std::fs::read_dir(short_dest.parent().unwrap())
                .unwrap()
                .next()
                .is_none(),
            "temp file must be cleaned up on size mismatch"
        );

        // HTML payload masquerading as octet-stream rejected and cleaned up.
        let html_dest = dir.path().join("models/whisper/html.bin");
        let err = download_model_cancellable_with_size(
            &format!("{}/html.bin", server.uri()),
            &html_dest,
            None,
            None,
            |_, _| {},
        )
        .await
        .expect_err("HTML payload must be rejected");
        assert!(
            err.to_string().contains("HTML/XML"),
            "unexpected error: {err}"
        );
        assert!(!html_dest.exists());

        // Exact size binary succeeds.
        let exact_dest = dir.path().join("models/whisper/exact.bin");
        download_model_cancellable_with_size(
            &format!("{}/exact.bin", server.uri()),
            &exact_dest,
            Some(64),
            None,
            |_, _| {},
        )
        .await
        .expect("exact-size binary download should succeed");
        assert_eq!(std::fs::read(&exact_dest).unwrap(), vec![0xAB; 64]);
    }

    #[tokio::test]
    async fn cohere_lock_allows_concurrent_readers_and_serializes_writers() {
        let r1 = COHERE_LOCK.read().await;
        let r2 = tokio::time::timeout(std::time::Duration::from_millis(200), COHERE_LOCK.read())
            .await
            .expect("second concurrent reader must not block behind first reader");
        assert!(
            COHERE_LOCK.try_write().is_err(),
            "writer must wait while readers are active"
        );
        drop(r1);
        drop(r2);
        assert!(
            COHERE_LOCK.try_write().is_ok(),
            "writer proceeds once readers drop"
        );
    }

    #[test]
    fn community1_catalog_entries_are_cc_by_4_0_and_sha256_pinned() {
        assert_eq!(COMMUNITY1_CATALOG.len(), 4);
        for entry in COMMUNITY1_CATALOG {
            assert_eq!(entry.license, "CC-BY-4.0");
            assert!(entry.size_bytes > 0);
            assert_eq!(
                entry.sha256.len(),
                64,
                "{} sha256 must be 64 hex chars",
                entry.id
            );
            assert!(
                entry
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
                "{} sha256 must be lowercase hex",
                entry.id
            );
            assert!(
                entry.download_url.contains(COMMUNITY1_UPSTREAM_REVISION),
                "{} URL must be pinned to upstream revision",
                entry.id
            );
        }

        // Legacy PYANNOTE_CATALOG remains intact.
        assert_eq!(PYANNOTE_CATALOG.len(), 2);
        assert_eq!(PYANNOTE_CATALOG[0].1, "segmentation-3.0.onnx");
        assert_eq!(PYANNOTE_CATALOG[1].1, "wespeaker_en_voxceleb_CAM++.onnx");
    }

    #[test]
    fn community1_readiness_and_tmp_sweep_work_correctly() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            community1_dir(dir.path()),
            dir.path().join("models").join("community-1")
        );
        assert!(!is_community1_downloaded(dir.path()));
        let listed = list_community1_models(dir.path());
        assert_eq!(listed.len(), 4);
        assert!(listed.iter().all(|m| !m.downloaded));

        // Wrong-sized placeholder files must NOT report as downloaded.
        std::fs::create_dir_all(community1_dir(dir.path())).unwrap();
        for entry in COMMUNITY1_CATALOG {
            std::fs::write(community1_model_path(dir.path(), entry.filename), b"stub").unwrap();
        }
        assert!(!is_community1_downloaded(dir.path()));

        // Orphaned .tmp.* files in models/community-1 are swept on boot.
        let orphan = community1_dir(dir.path()).join("embedding_model.onnx.tmp.deadbeef");
        std::fs::write(&orphan, b"partial").unwrap();
        assert_eq!(sweep_orphaned_model_tmp_files(dir.path()), 1);
        assert!(!orphan.exists());
    }

    #[tokio::test]
    async fn download_verified_model_enforces_sha256_size_and_html_guards() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let payload = vec![0x42u8; 128];
        let dir = tempfile::tempdir().unwrap();
        let ref_file = dir.path().join("ref.bin");
        std::fs::write(&ref_file, &payload).unwrap();
        let good_sha = medical_core::net::file_sha256(&ref_file).unwrap();
        let bad_sha = "0".repeat(64);

        Mock::given(method("GET"))
            .and(path("/weights.onnx"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.clone()))
            .mount(&server)
            .await;

        let dest = community1_model_path(dir.path(), "weights.onnx");

        // Bad SHA-256 rejected and leaves no destination or temp files behind.
        let err = download_verified_model_cancellable(
            &format!("{}/weights.onnx", server.uri()),
            &dest,
            Some(128),
            Some(&bad_sha),
            None,
            |_, _| {},
        )
        .await
        .expect_err("SHA-256 mismatch must be rejected");
        assert!(err.to_string().contains("sha256 mismatch"), "got: {err}");
        assert!(!dest.exists());

        // Matching SHA-256 and exact size succeeds.
        download_verified_model_cancellable(
            &format!("{}/weights.onnx", server.uri()),
            &dest,
            Some(128),
            Some(&good_sha),
            None,
            |_, _| {},
        )
        .await
        .expect("verified download should succeed");
        assert_eq!(std::fs::read(&dest).unwrap(), payload);

        // Unknown model ID rejected cleanly before any HTTP call.
        let err = download_community1_model_cancellable(dir.path(), "unknown-id", None, |_, _| {})
            .await
            .unwrap_err();
        assert!(matches!(err, SttError::ModelNotFound(_)));
    }

    #[test]
    fn write_receipt_uses_unique_staging_and_verified_runtime_is_read_only() {
        // Concurrent write_receipt calls on the same target path must never
        // collide on fixed `.json.part` staging paths.
        let dir = tempfile::tempdir().unwrap();
        let receipt_path = std::sync::Arc::new(dir.path().join("verified-test.json"));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let p = std::sync::Arc::clone(&receipt_path);
                std::thread::spawn(move || {
                    for j in 0..10 {
                        write_receipt(&p, &serde_json::json!({ "worker": i, "iter": j }))
                            .expect("unique staging write_receipt must not collide");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        // No leftover `.part.*` files after completion.
        let leftover_parts: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".part"))
            .collect();
        assert!(
            leftover_parts.is_empty(),
            "leftover part files: {leftover_parts:?}"
        );

        // Source-level contract pins for #8.1: verified_cohere_runtime and
        // verified_cohere_server must stay strictly read-only, hash only their
        // own executable once, and never call cache_verified_runtime / verify_full_runtime.
        let src = include_str!("models.rs");
        let rt_body = src
            .split("pub fn verified_cohere_runtime(")
            .nth(1)
            .and_then(|s| s.split("pub fn cohere_runtime_path(").next())
            .expect("verified_cohere_runtime present");
        assert!(!rt_body.contains("cache_verified_runtime"));
        assert!(!rt_body.contains("verify_full_runtime"));
        assert!(!rt_body.contains("transcribe-server"));
        assert_eq!(rt_body.matches("verify_executable").count(), 1);

        let srv_body = src
            .split("pub fn verified_cohere_server(")
            .nth(1)
            .and_then(|s| s.split("pub fn cohere_runtime_info(").next())
            .expect("verified_cohere_server present");
        assert!(!srv_body.contains("cache_verified_runtime"));
        assert!(!srv_body.contains("verify_full_runtime"));
        assert_eq!(srv_body.matches("verify_executable").count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extract_runtime_respects_cancellation_and_cleans_staging() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("fixture.zip");
        std::fs::write(
            &archive,
            super::cohere_model_tests::zip_entry("runtime/transcribe", 0o100755),
        )
        .unwrap();

        let extractor = dir.path().join("slow-extract");
        std::fs::write(&extractor, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&extractor, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            cancel_clone.cancel();
        });

        let start = std::time::Instant::now();
        let err = install_runtime_archive_guarded(
            dir.path(),
            &archive,
            "runtime",
            &extractor,
            std::time::Duration::from_secs(30),
            Some(&cancel),
        )
        .await
        .expect_err("cancelled extraction must fail");
        assert!(matches!(err, SttError::Cancelled), "got: {err:?}");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "cancellation must abort extraction promptly, took {:?}",
            start.elapsed()
        );
        assert!(
            !std::fs::read_dir(dir.path()).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("extracting-")),
            "cancelled extraction must clean up staging dir"
        );
    }

    #[test]
    fn publish_cohere_bundle_rejects_already_valid_file_tampered_to_same_size() {
        let dir = tempfile::tempdir().unwrap();
        let payload_good = b"good-file-bytes!";
        let payload_tampered = b"evil-file-bytes!";
        assert_eq!(payload_good.len(), payload_tampered.len());

        let file_names = ["a.bin", "b.bin", "c.bin", "d.bin"];
        let mut shas: Vec<String> = Vec::new();
        for name in file_names {
            let p = dir.path().join(name);
            std::fs::write(&p, payload_good).unwrap();
            shas.push(medical_core::net::file_sha256(&p).unwrap());
        }
        // Leak static strs for test-only CohereBundle construction? Better: build
        // directly with leaked Box::leak only for 4 tiny test strings, or reuse
        // static lifetimes cleanly.
        let s0: &'static str = Box::leak(shas[0].clone().into_boxed_str());
        let s1: &'static str = Box::leak(shas[1].clone().into_boxed_str());
        let s2: &'static str = Box::leak(shas[2].clone().into_boxed_str());
        let s3: &'static str = Box::leak(shas[3].clone().into_boxed_str());
        let sz = payload_good.len() as u64;
        let bundle = CohereBundle {
            revision: "test-rev",
            files: [
                CohereFile {
                    name: "a.bin",
                    size: sz,
                    sha256: s0,
                },
                CohereFile {
                    name: "b.bin",
                    size: sz,
                    sha256: s1,
                },
                CohereFile {
                    name: "c.bin",
                    size: sz,
                    sha256: s2,
                },
                CohereFile {
                    name: "d.bin",
                    size: sz,
                    sha256: s3,
                },
            ],
        };

        // Initial check marks all 4 files valid and records their mtime receipts.
        let already_valid: [Option<FileReceipt>; 4] = std::array::from_fn(|i| {
            verify_file_receipt(&dir.path().join(bundle.files[i].name), bundle.files[i])
        });
        assert!(already_valid.iter().all(Option::is_some));

        // Attacker tampers with `a.bin` keeping the EXACT same byte length,
        // changing its mtime during the download window.
        let tampered_path = dir.path().join("a.bin");
        std::fs::write(&tampered_path, payload_tampered).unwrap();
        let bumped = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tampered_path)
            .unwrap()
            .set_modified(bumped)
            .unwrap();

        let err = publish_cohere_bundle(dir.path(), &bundle, Vec::new(), already_valid)
            .expect_err("same-size tampered file must be rejected before sealing receipt");
        assert!(
            err.to_string().contains("failed verification"),
            "got: {err}"
        );
        assert!(
            !dir.path().join("verified-bundle.json").exists(),
            "tampered bundle must never be sealed"
        );
    }
}
