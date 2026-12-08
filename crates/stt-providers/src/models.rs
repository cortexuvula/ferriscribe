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

/// Return the full path to a Whisper model file: `{whisper_dir}/{filename}`.
pub fn whisper_model_path(app_data_dir: &Path, filename: &str) -> PathBuf {
    whisper_dir(app_data_dir).join(filename)
}

/// Return the full path to a pyannote model file: `{pyannote_dir}/{filename}`.
pub fn pyannote_model_path(app_data_dir: &Path, filename: &str) -> PathBuf {
    pyannote_dir(app_data_dir).join(filename)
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

/// List all available Whisper models with their download status.
///
/// Checks each model's expected path under `app_data_dir` and sets `downloaded: true`
/// if the file exists.
pub fn available_whisper_models(app_data_dir: &Path) -> Vec<ModelInfo> {
    let models_raw = [
        (
            "base",
            "ggml-base.bin",
            147_951_465u64,
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin",
            "Whisper Base (~148 MB) — fast, lower accuracy",
        ),
        (
            "base-q5_1",
            "ggml-base-q5_1.bin",
            59_707_625u64,
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base-q5_1.bin",
            "Whisper Base Q5_1 (~60 MB) — fastest, quantized",
        ),
        (
            "small",
            "ggml-small.bin",
            487_601_905u64,
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin",
            "Whisper Small (~488 MB) — balanced speed and accuracy",
        ),
        (
            "small-q5_1",
            "ggml-small-q5_1.bin",
            190_085_487u64,
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin",
            "Whisper Small Q5_1 (~190 MB) — balanced, quantized",
        ),
        (
            "medium",
            "ggml-medium.bin",
            1_533_774_081u64,
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium.bin",
            "Whisper Medium (~1.5 GB) — high accuracy",
        ),
        (
            "large-v3-turbo",
            "ggml-large-v3-turbo.bin",
            1_622_081_537u64,
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin",
            "Whisper Large-v3-Turbo (~1.6 GB) — best accuracy",
        ),
        (
            "large-v3-turbo-q5_0",
            "ggml-large-v3-turbo-q5_0.bin",
            574_041_195u64,
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin",
            "Whisper Large-v3-Turbo Q5_0 (~574 MB) — best accuracy, quantized",
        ),
    ];

    models_raw
        .iter()
        .map(|(id, filename, size_bytes, url, description)| {
            let path = whisper_model_path(app_data_dir, filename);
            ModelInfo {
                id: id.to_string(),
                filename: filename.to_string(),
                size_bytes: *size_bytes,
                download_url: url.to_string(),
                description: description.to_string(),
                downloaded: path.exists(),
            }
        })
        .collect()
}

/// List all available pyannote models (segmentation + embedding) with download status.
pub fn available_pyannote_models(app_data_dir: &Path) -> Vec<ModelInfo> {
    let models_raw = [
        (
            "pyannote-segmentation",
            "segmentation-3.0.onnx",
            5_983_836u64,
            "https://github.com/thewh1teagle/pyannote-rs/releases/download/v0.1.0/segmentation-3.0.onnx",
            "Pyannote segmentation 3.0 (~6 MB) — voice activity detection",
        ),
        (
            "pyannote-embedding",
            "wespeaker_en_voxceleb_CAM++.onnx",
            29_292_684u64,
            "https://github.com/thewh1teagle/pyannote-rs/releases/download/v0.1.0/wespeaker_en_voxceleb_CAM++.onnx",
            "WeSpeaker CAM++ (~28 MB) — speaker embedding extraction",
        ),
    ];

    models_raw
        .iter()
        .map(|(id, filename, size_bytes, url, description)| {
            let path = pyannote_model_path(app_data_dir, filename);
            ModelInfo {
                id: id.to_string(),
                filename: filename.to_string(),
                size_bytes: *size_bytes,
                download_url: url.to_string(),
                description: description.to_string(),
                downloaded: path.exists(),
            }
        })
        .collect()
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
    // Ensure parent directory exists
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            SttError::ModelDownload(format!("Failed to create model directory: {e}"))
        })?;
    }

    let tmp_path = dest_path.with_extension("tmp");

    medical_core::net::download_file(url, &tmp_path, None, on_progress)
        .await
        .map_err(|e| SttError::ModelDownload(format!("Failed to download from {url}: {e}")))?;

    // Atomic rename
    tokio::fs::rename(&tmp_path, dest_path).await.map_err(|e| {
        SttError::ModelDownload(format!(
            "Failed to rename {} -> {}: {e}",
            tmp_path.display(),
            dest_path.display()
        ))
    })?;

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

/// Serializes runtime/model mutations with Cohere inference (no deleting live files).
pub(crate) static COHERE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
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
    let staging = path.with_extension("json.part");
    let digest_staging = path.with_extension("json.sha256.part");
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
    std::fs::rename(staging, path).map_err(|e| SttError::ModelDownload(e.to_string()))?;
    std::fs::rename(digest_staging, path.with_extension("json.sha256"))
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
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok(("transcribe-macos-aarch64", "bfdb772a0c3eded878ea22bdd39fe885ea4047cd64e5876300e1f1c95138993d")),
        ("linux", "x86_64") => Ok(("transcribe-linux-x86_64", "6b42ca3894eeef6a0831e1f767883e66149f9c8370cd5c54ddaf0a1f89248927")),
        ("linux", "aarch64") => Ok(("transcribe-linux-aarch64", "dddd5056e8d91dabf21a12e99c5c6c751c41c0944049bff7fb01ed4e8b062a8a")),
        _ => Err(SttError::ModelDownload("Cohere local STT supports macOS Apple Silicon and Linux x86_64/aarch64 only; Windows is unsupported".into())),
    }
}

pub fn cohere_runtime_path(data_dir: &Path) -> Result<PathBuf, SttError> {
    let (asset, _) = cohere_runtime_asset()?;
    Ok(data_dir.join("bin/cohere").join(asset).join("transcribe"))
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
    let executable = root.join(asset).join("transcribe");
    if !executable_within(&executable, &root) {
        return false;
    }
    let Some(receipt) = read_receipt::<RuntimeReceipt>(&root.join("verified-runtime.json")) else {
        return false;
    };
    runtime_receipt_matches(&receipt, asset)
        && file_stamp(&executable, receipt.size, true)
            == Some((receipt.mtime_secs, receipt.mtime_nanos))
}

fn runtime_receipt_matches(receipt: &RuntimeReceipt, asset: &str) -> bool {
    receipt.version == "v2.0.0"
        && receipt.asset == asset
        && cohere_runtime_asset().is_ok_and(|(_, hash)| receipt.archive_sha256 == hash)
        && receipt.size > 0
        && receipt.sha256.len() == 64
        && receipt.sha256.bytes().all(|c| c.is_ascii_hexdigit())
}

// Called on EVERY runtime download/resume, even when fast readiness passed.
fn reverify_runtime(data_dir: &Path) -> Result<bool, SttError> {
    let (asset, _) = cohere_runtime_asset()?;
    let root = data_dir.join("bin/cohere");
    let executable = root.join(asset).join("transcribe");
    let Some(mut receipt) = read_receipt::<RuntimeReceipt>(&root.join("verified-runtime.json"))
    else {
        return Ok(false);
    };
    if !runtime_receipt_matches(&receipt, asset) || !regular_within(&executable, &root) {
        return Ok(false);
    }
    let Some(before) = file_stamp(&executable, receipt.size, true) else {
        return Ok(false);
    };
    if !medical_core::net::verified_file(&executable, receipt.size, &receipt.sha256)
        || file_stamp(&executable, receipt.size, true) != Some(before)
    {
        return Ok(false);
    }
    (receipt.mtime_secs, receipt.mtime_nanos) = before;
    write_receipt(&root.join("verified-runtime.json"), &receipt)?;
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
    Ok(())
}

async fn install_runtime_archive(
    root: &Path,
    archive: &Path,
    asset: &str,
    program: &Path,
    timeout: std::time::Duration,
) -> Result<(), SttError> {
    let staging = private_staging(root)?;
    extract_runtime(archive, &staging.0, program, timeout).await?;
    let root = root.to_owned();
    let asset = asset.to_owned();
    tokio::task::spawn_blocking(move || publish_runtime(&root, &asset, staging))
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
) -> Result<(), SttError> {
    let inspect_path = archive.to_owned();
    tokio::task::spawn_blocking(move || {
        let bytes =
            std::fs::read(inspect_path).map_err(|e| SttError::ModelDownload(e.to_string()))?;
        inspect_runtime_zip(&bytes)
    })
    .await
    .map_err(|_| unsafe_archive())??;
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
    let status = tokio::time::timeout(timeout, command.status())
        .await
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
    let _guard = COHERE_LOCK.lock().await;
    if id == COHERE_RUNTIME_ID {
        let (asset, hash) = cohere_runtime_asset()?;
        let info = cohere_runtime_info(data_dir)?;
        let verify_dir = data_dir.to_owned();
        if tokio::task::spawn_blocking(move || reverify_runtime(&verify_dir))
            .await
            .map_err(|_| SttError::ModelDownload("Cohere runtime verification failed".into()))??
        {
            return Ok(());
        }
        let root = data_dir.join("bin/cohere");
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| SttError::ModelDownload(e.to_string()))?;
        let archive = root.join("runtime.zip.part");
        let _archive_cleanup = RemoveOnDrop(archive.clone());
        medical_core::net::download_file(&info.download_url, &archive, Some(hash), on_progress)
            .await
            .map_err(|e| SttError::ModelDownload(e.to_string()))?;
        install_runtime_archive(
            &root,
            &archive,
            asset,
            Path::new("unzip"),
            std::time::Duration::from_secs(120),
        )
        .await?;
    } else {
        let path = cohere_model_path(data_dir, id)?;
        let bundle = cohere_bundle(id)?;
        tokio::fs::create_dir_all(&path)
            .await
            .map_err(|e| SttError::ModelDownload(e.to_string()))?;
        // An interrupted or failed revalidation must never leave a ready receipt.
        let _ = tokio::fs::remove_file(path.join("verified-bundle.json")).await;
        let progress = std::sync::Arc::new(on_progress);
        let mut receipts = Vec::new();
        for file in bundle.files {
            let destination = path.join(file.name);
            let verify_path = destination.clone();
            let valid =
                tokio::task::spawn_blocking(move || verify_file_receipt(&verify_path, file))
                    .await
                    .map_err(|e| SttError::ModelDownload(e.to_string()))?;
            if let Some(receipt) = valid {
                receipts.push(receipt);
                continue;
            }
            let progress = progress.clone();
            let staging = destination.with_extension("part");
            medical_core::net::download_file(
                &format!(
                    "https://huggingface.co/CohereLabs/{id}/resolve/{}/{}",
                    bundle.revision, file.name
                ),
                &staging,
                Some(file.sha256),
                move |done, total| progress(done, total),
            )
            .await
            .map_err(|e| SttError::ModelDownload(e.to_string()))?;
            if tokio::fs::metadata(&staging)
                .await
                .map_err(|e| SttError::ModelDownload(e.to_string()))?
                .len()
                != file.size
            {
                let _ = tokio::fs::remove_file(&staging).await;
                return Err(SttError::ModelDownload(
                    "Cohere model file size mismatch".into(),
                ));
            }
            tokio::fs::rename(staging, &destination)
                .await
                .map_err(|e| SttError::ModelDownload(e.to_string()))?;
            receipts.push(file_receipt(&destination, file).ok_or_else(|| {
                SttError::ModelDownload("Cohere model metadata changed after verification".into())
            })?);
        }
        write_receipt(
            &path.join("verified-bundle.json"),
            &BundleReceipt {
                revision: bundle.revision.into(),
                files: receipts,
            },
        )?;
    }
    Ok(())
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
    let _guard = COHERE_LOCK.lock().await;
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
        let inference = COHERE_LOCK.lock().await;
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

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_runtime_with_version_marker_is_repaired_and_receipt_detects_tampering() {
        use std::os::unix::fs::PermissionsExt;
        let data = tempfile::tempdir().unwrap();
        let Ok((asset, _)) = cohere_runtime_asset() else {
            return;
        };
        let root = data.path().join("bin/cohere");
        let executable = root.join(asset).join("transcribe");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, b"").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(root.join("installed-version"), b"v2.0.0").unwrap();
        assert!(!cohere_runtime_info(data.path()).unwrap().downloaded);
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
        // The same installer used by the download repair branch replaces the
        // invalid executable, then publishes a size/hash receipt.
        install_runtime_archive(
            &root,
            &archive,
            asset,
            &extractor,
            std::time::Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert!(cohere_runtime_info(data.path()).unwrap().downloaded);
        assert!(cohere_runtime_info(data.path()).unwrap().size_bytes > 40_000_000);
        assert!(reverify_runtime(data.path()).unwrap());
        std::fs::write(&executable, b"xyz").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&executable)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1))
            .unwrap();
        assert!(!cohere_runtime_info(data.path()).unwrap().downloaded);
        assert!(!reverify_runtime(data.path()).unwrap());
        std::fs::write(&executable, b"abc").unwrap();
        assert!(reverify_runtime(data.path()).unwrap());
        assert!(runtime_ready(data.path()));
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!cohere_runtime_info(data.path()).unwrap().downloaded);
        assert!(!reverify_runtime(data.path()).unwrap());
        std::fs::write(&executable, b"").unwrap();
        assert!(!runtime_ready(data.path()));
        std::fs::remove_file(&executable).unwrap();
        let target = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(target.path(), b"abc").unwrap();
        std::os::unix::fs::symlink(target.path(), &executable).unwrap();
        assert!(!runtime_ready(data.path()));
        assert!(!reverify_runtime(data.path()).unwrap());
        std::fs::remove_file(&executable).unwrap();
        // A fresh pinned-archive installation repairs both an invalid runtime
        // and its receipt; a later edit to the receipt itself is rejected.
        install_runtime_archive(
            &root,
            &archive,
            asset,
            &extractor,
            std::time::Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert!(runtime_ready(data.path()));
        let receipt_path = root.join("verified-runtime.json");
        let mut receipt = read_receipt::<RuntimeReceipt>(&receipt_path).unwrap();
        receipt.sha256 = "0".repeat(64);
        std::fs::write(&receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert!(!runtime_ready(data.path()));
        assert!(!reverify_runtime(data.path()).unwrap());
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

    fn zip_entry(name: &str, mode: u32) -> Vec<u8> {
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
        let Ok((asset, archive_hash)) = cohere_runtime_asset() else {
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
        let executable = runtime_root.join(asset).join("transcribe");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::File::create(&executable)
            .unwrap()
            .set_len(4_294_823_566)
            .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let stamp = file_stamp(&executable, 4_294_823_566, true).unwrap();
        write_receipt(
            &runtime_root.join("verified-runtime.json"),
            &RuntimeReceipt {
                version: "v2.0.0".into(),
                asset: asset.into(),
                archive_sha256: archive_hash.into(),
                size: 4_294_823_566,
                sha256: "a".repeat(64),
                mtime_secs: stamp.0,
                mtime_nanos: stamp.1,
            },
        )
        .unwrap();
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
}
