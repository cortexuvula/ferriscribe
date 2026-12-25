//! whisper.cpp child process supervisor + on-demand binary download.
//!
//! # Platform support
//!
//! As of v1.7.6, whisper.cpp (now under the ggml-org GitHub organisation) ships
//! prebuilt server binaries **only for Windows x86_64** (inside `whisper-bin-x64.zip`).
//! macOS and Linux office-server admins must build `whisper-server` from source:
//!   <https://github.com/ggml-org/whisper.cpp#server>
//!
//! The supervisor returns [`WhisperError::UnsupportedPlatform`] when `url` is
//! `null` in the manifest (i.e. no prebuilt binary is available for this OS).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::FutureExt;
use medical_security::secure_fs::{atomic_write_private, ensure_private_dir, read_file_nofollow};
use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

const MANIFEST: &str = include_str!("../whisper-manifest.json");

const WHISPER_VERSION_FILE: &str = ".whisper-manifest-version";
const WHISPER_INTEGRITY_FILE: &str = ".whisper-binary-integrity.json";
const MAX_WHISPER_RECEIPT_BYTES: u64 = 16 * 1024;

/// Upper bound on a decompressed whisper-server binary during extraction.
/// Guards against zip/gzip bombs in a corrupted or tampered archive; the
/// shipped whisper-server binaries are well under this size.
const MAX_EXTRACTED_BINARY_BYTES: u64 = 512 * 1024 * 1024;

/// The one path our remote provider posts to, pinned onto the child with
/// `--inference-path` and used by the start-time route probe, so the two can
/// never drift apart.
const INFERENCE_PATH: &str = "/v1/audio/transcriptions";

#[derive(Debug, Clone, Deserialize)]
struct Manifest {
    /// Cache-busting key. Stored alongside the installed binary in
    /// `.whisper-manifest-version`; on startup the supervisor invalidates
    /// the cached binary whenever this string changes.
    version: String,
    binaries: std::collections::HashMap<String, BinaryEntry>,
}

/// A single platform entry in the manifest.
///
/// `url` and `archive` are `None` when whisper.cpp does not publish a prebuilt
/// server binary for that platform. The supervisor surfaces
/// [`WhisperError::UnsupportedPlatform`] in that case.
///
/// `sha256` is the compiled-in SHA-256 of the downloaded release archive.
/// Optional `binary_sha256`, when present in the manifest, additionally pins
/// the extracted executable's SHA-256 directly at compile time.
#[derive(Debug, Clone, Deserialize)]
struct BinaryEntry {
    url: Option<String>,
    sha256: Option<String>,
    #[serde(default)]
    binary_sha256: Option<String>,
    archive: Option<String>,
    binary_name: String,
}

/// Outcome of inspecting a cached `whisper-server` directory, including
/// offline migration of legacy pre-integrity installs (binary + matching
/// `.whisper-manifest-version` present, `.whisper-binary-integrity.json`
/// absent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyCacheStatus {
    /// Already verified against `.whisper-binary-integrity.json`.
    Ready(PathBuf),
    /// Legacy pre-integrity binary matched compiled-in `binary_sha256` and was
    /// stamped with `.whisper-binary-integrity.json` offline.
    MigratedOffline(PathBuf),
    /// Legacy pre-integrity regular non-symlink binary matched the current
    /// `.whisper-manifest-version`, but no compiled-in `binary_sha256` pin is
    /// set in the manifest so offline verification is not possible. Callers
    /// running at Office Server startup should invoke `ensure_binary()` to
    /// re-verify via staged download + archive SHA-256 check.
    NeedsOnlineReverify,
    /// Missing, stale, symlinked, or tampered cache — must fail closed and
    /// never be treated as a legacy upgrade.
    NotReady,
}

/// Extraction-time integrity receipt stored alongside the cached
/// `whisper-server` binary (mode `0600` inside a `0700` directory).
///
/// Bound to the compiled-in manifest `version` and `archive_sha256` (and
/// optional compiled-in `binary_sha256`). Verified via non-symlink checks and
/// `medical_core::net::verified_file` on every cache hit and before every
/// `Command::new` spawn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct WhisperBinaryReceipt {
    version: String,
    archive_sha256: String,
    binary_name: String,
    size: u64,
    sha256: String,
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn verify_cached_whisper_binary(binary_dir: &Path) -> std::result::Result<PathBuf, String> {
    let manifest: Manifest =
        serde_json::from_str(MANIFEST).map_err(|e| format!("manifest parse failed: {e}"))?;
    verify_cached_whisper_binary_with_manifest(binary_dir, &manifest)
}

fn verify_cached_whisper_binary_with_manifest(
    binary_dir: &Path,
    manifest: &Manifest,
) -> std::result::Result<PathBuf, String> {
    let dir_meta = std::fs::symlink_metadata(binary_dir)
        .map_err(|e| format!("whisper binary dir unavailable: {e}"))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err("refusing symlinked or non-directory whisper binary cache".into());
    }

    let entry = manifest
        .binaries
        .get(platform_key())
        .ok_or_else(|| "unsupported platform".to_string())?;
    let expected_archive_sha256 = entry
        .sha256
        .as_deref()
        .ok_or_else(|| "no pinned archive SHA-256 for platform".to_string())?;

    let version_bytes = read_file_nofollow(&binary_dir.join(WHISPER_VERSION_FILE))
        .map_err(|e| format!("manifest version marker missing or invalid: {e}"))?;
    if version_bytes.len() > 256 {
        return Err("manifest version marker exceeds size bound".into());
    }
    let version = std::str::from_utf8(&version_bytes)
        .map_err(|_| "manifest version marker is not UTF-8".to_string())?;
    if version.trim() != manifest.version.trim() {
        return Err("manifest version marker mismatch".into());
    }

    let receipt_bytes = read_file_nofollow(&binary_dir.join(WHISPER_INTEGRITY_FILE))
        .map_err(|e| format!("binary integrity receipt missing or invalid: {e}"))?;
    if receipt_bytes.len() as u64 > MAX_WHISPER_RECEIPT_BYTES {
        return Err("binary integrity receipt exceeds size bound".into());
    }
    let receipt: WhisperBinaryReceipt = serde_json::from_slice(&receipt_bytes)
        .map_err(|e| format!("binary integrity receipt malformed: {e}"))?;

    if receipt.version != manifest.version.trim()
        || receipt.archive_sha256 != expected_archive_sha256
        || receipt.binary_name != entry.binary_name
        || receipt.size == 0
        || !is_valid_sha256_hex(&receipt.sha256)
    {
        return Err("binary integrity receipt failed metadata validation".into());
    }
    if let Some(pinned_bin_sha) = entry.binary_sha256.as_deref()
        && receipt.sha256 != pinned_bin_sha
    {
        return Err("binary integrity receipt does not match compiled binary SHA-256".into());
    }

    let bin_path = binary_dir.join(&entry.binary_name);
    let bin_meta = std::fs::symlink_metadata(&bin_path)
        .map_err(|e| format!("whisper binary unavailable: {e}"))?;
    if bin_meta.file_type().is_symlink() || !bin_meta.file_type().is_file() {
        return Err("refusing symlinked or non-regular whisper binary".into());
    }
    if !medical_core::net::verified_file(&bin_path, receipt.size, &receipt.sha256) {
        return Err("whisper binary failed SHA-256 integrity verification".into());
    }

    Ok(bin_path)
}

fn inspect_or_migrate_cached_binary_with_manifest(
    binary_dir: &Path,
    manifest: &Manifest,
) -> LegacyCacheStatus {
    if let Ok(bin_path) = verify_cached_whisper_binary_with_manifest(binary_dir, manifest) {
        return LegacyCacheStatus::Ready(bin_path);
    }

    let Ok(dir_meta) = std::fs::symlink_metadata(binary_dir) else {
        return LegacyCacheStatus::NotReady;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return LegacyCacheStatus::NotReady;
    }

    let Some(entry) = manifest.binaries.get(platform_key()) else {
        return LegacyCacheStatus::NotReady;
    };
    let Some(expected_archive_sha256) = entry.sha256.as_deref() else {
        return LegacyCacheStatus::NotReady;
    };

    // Only treat as a legacy pre-integrity install when the receipt file is
    // genuinely absent (`NotFound`). Any existing (corrupt, tampered, or
    // symlinked) receipt MUST fail closed.
    match std::fs::symlink_metadata(binary_dir.join(WHISPER_INTEGRITY_FILE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return LegacyCacheStatus::NotReady,
    }

    let Ok(version_bytes) = read_file_nofollow(&binary_dir.join(WHISPER_VERSION_FILE)) else {
        return LegacyCacheStatus::NotReady;
    };
    if version_bytes.len() > 256 {
        return LegacyCacheStatus::NotReady;
    }
    let Ok(version) = std::str::from_utf8(&version_bytes) else {
        return LegacyCacheStatus::NotReady;
    };
    if version.trim() != manifest.version.trim() {
        return LegacyCacheStatus::NotReady;
    }

    let bin_path = binary_dir.join(&entry.binary_name);
    let Ok(bin_meta) = std::fs::symlink_metadata(&bin_path) else {
        return LegacyCacheStatus::NotReady;
    };
    if bin_meta.file_type().is_symlink() || !bin_meta.file_type().is_file() || bin_meta.len() == 0 {
        return LegacyCacheStatus::NotReady;
    }

    if let Some(pinned_bin_sha) = entry.binary_sha256.as_deref() {
        let Ok(actual_sha) = medical_core::net::file_sha256(&bin_path) else {
            return LegacyCacheStatus::NotReady;
        };
        if actual_sha != pinned_bin_sha {
            warn!(
                "legacy cached whisper-server failed compiled binary_sha256 check; refusing offline migration"
            );
            return LegacyCacheStatus::NotReady;
        }
        if let Err(e) = write_whisper_binary_receipt(
            binary_dir,
            &manifest.version,
            expected_archive_sha256,
            &entry.binary_name,
            Some(pinned_bin_sha),
        ) {
            warn!(
                error = %e,
                "failed to stamp offline integrity receipt for legacy cached whisper-server"
            );
            return LegacyCacheStatus::NotReady;
        }
        match verify_cached_whisper_binary_with_manifest(binary_dir, manifest) {
            Ok(verified) => LegacyCacheStatus::MigratedOffline(verified),
            Err(_) => LegacyCacheStatus::NotReady,
        }
    } else {
        LegacyCacheStatus::NeedsOnlineReverify
    }
}

fn write_whisper_binary_receipt(
    binary_dir: &Path,
    manifest_version: &str,
    archive_sha256: &str,
    binary_name: &str,
    expected_binary_sha256: Option<&str>,
) -> Result<()> {
    ensure_private_dir(binary_dir)?;
    let bin_path = binary_dir.join(binary_name);
    let meta = std::fs::symlink_metadata(&bin_path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() == 0 {
        return Err(WhisperError::Manifest(
            "refusing to stamp symlink, empty, or non-regular whisper binary".into(),
        ));
    }
    let size = meta.len();
    let sha256 = medical_core::net::file_sha256(&bin_path)?;
    if let Some(pinned) = expected_binary_sha256
        && sha256 != pinned
    {
        return Err(WhisperError::HashMismatch {
            expected: pinned.to_string(),
            got: sha256,
        });
    }
    let receipt = WhisperBinaryReceipt {
        version: manifest_version.trim().to_string(),
        archive_sha256: archive_sha256.to_string(),
        binary_name: binary_name.to_string(),
        size,
        sha256,
    };
    let receipt_bytes = serde_json::to_vec(&receipt)
        .map_err(|e| WhisperError::Manifest(format!("serialize receipt: {e}")))?;
    atomic_write_private(&binary_dir.join(WHISPER_INTEGRITY_FILE), &receipt_bytes)?;
    atomic_write_private(
        &binary_dir.join(WHISPER_VERSION_FILE),
        manifest_version.trim().as_bytes(),
    )?;
    Ok(())
}

fn platform_key() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macos-aarch64",
        ("macos", "x86_64") => "macos-x86_64",
        ("linux", "x86_64") => "linux-x86_64",
        ("windows", "x86_64") => "windows-x86_64",
        _ => "unsupported",
    }
}

/// Errors from the whisper-server supervisor.
#[derive(Debug, thiserror::Error)]
pub enum WhisperError {
    /// No prebuilt binary is available for this OS/arch. The admin must build
    /// whisper-server from source.
    #[error("platform unsupported")]
    UnsupportedPlatform,
    /// HTTP download failed.
    #[error("download: {0}")]
    Download(String),
    /// SHA-256 of the downloaded archive didn't match the manifest.
    #[error("hash mismatch (expected {expected}, got {got})")]
    HashMismatch { expected: String, got: String },
    /// Filesystem I/O error during extraction or chmod.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// Manifest parsing or archive extraction error.
    #[error("manifest: {0}")]
    Manifest(String),
}

/// Convenience alias for `Result<T, WhisperError>`.
pub type Result<T> = std::result::Result<T, WhisperError>;

/// Child process supervisor for whisper-server.
///
/// Manages the full lifecycle: binary download (with SHA-256 verification),
/// process spawning, PHI-safe output suppression, and crash recovery with exponential
/// backoff (1s -> 60s cap).
///
/// The child always binds to `127.0.0.1` -- auth is enforced one layer up
/// by the auth proxy.
pub type RuntimeVerifier = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct WhisperSupervisor {
    binary_dir: PathBuf,
    cohere_binary: Option<(PathBuf, u64, String)>,
    runtime_verifier: Option<RuntimeVerifier>,
    model_path: PathBuf,
    port: u16,
    child: Mutex<Option<Child>>,
    stop: Arc<tokio::sync::Notify>,
    /// Set to `true` before `stop.notify_one()` so the supervisor loop
    /// sees the intent even if the notification is delivered before the
    /// `select!` future has registered a waiter.
    stopped: AtomicBool,
    startup_exited: AtomicBool,
    /// Handle to the supervisor task so `stop()` can abort it as a safety net.
    supervisor_handle: Mutex<Option<JoinHandle<()>>>,
}

impl WhisperSupervisor {
    /// Create a new supervisor.
    ///
    /// Does not download or spawn anything -- call [`start`](Self::start) for that.
    ///
    /// - `binary_dir`: where to cache the downloaded whisper-server binary.
    /// - `model_path`: path to the `.bin` model file passed via `-m`.
    /// - `port`: loopback port for whisper-server (`--port`).
    pub fn new(binary_dir: PathBuf, model_path: PathBuf, port: u16) -> Self {
        Self {
            binary_dir,
            cohere_binary: None,
            runtime_verifier: None,
            model_path,
            port,
            child: Mutex::new(None),
            stop: Arc::new(tokio::sync::Notify::new()),
            stopped: AtomicBool::new(false),
            startup_exited: AtomicBool::new(false),
            supervisor_handle: Mutex::new(None),
        }
    }

    /// Use the bundled Cohere server, verified by the STT runtime receipt boundary.
    #[cfg(test)]
    pub fn cohere(
        binary: PathBuf,
        size: u64,
        sha256: String,
        model_dir: PathBuf,
        port: u16,
    ) -> Self {
        Self::cohere_verified(
            binary,
            size,
            sha256,
            model_dir,
            port,
            Some(Arc::new(|| true)),
        )
    }

    pub fn cohere_verified(
        binary: PathBuf,
        size: u64,
        sha256: String,
        model_dir: PathBuf,
        port: u16,
        verifier: Option<RuntimeVerifier>,
    ) -> Self {
        let mut supervisor = Self::new(
            binary.parent().unwrap_or(Path::new("")).to_owned(),
            model_dir,
            port,
        );
        supervisor.cohere_binary = Some((binary, size, sha256));
        supervisor.runtime_verifier = verifier;
        supervisor
    }

    /// Whether [`Self::ensure_binary`] would reuse the cached binary as-is:
    /// `binary_dir` and the executable are non-symlinks, recorded against the
    /// CURRENT manifest, and pass full SHA-256 integrity verification. A lazily
    /// served engine may only be promised when this holds, because its start
    /// runs on a client request and must never download or replace a binary.
    pub fn cached_binary_ready(binary_dir: &Path) -> bool {
        verify_cached_whisper_binary(binary_dir).is_ok()
    }

    /// Inspect `binary_dir` and, for a legacy pre-integrity install (binary +
    /// current `.whisper-manifest-version`, missing `.whisper-binary-integrity.json`),
    /// stamp the receipt offline when `binary_sha256` is pinned in the manifest.
    ///
    /// Tampered binaries, corrupt receipts, stale markers, and symlinks always
    /// return [`LegacyCacheStatus::NotReady`] (fail closed).
    pub fn inspect_or_migrate_cached_binary(binary_dir: &Path) -> LegacyCacheStatus {
        let Ok(manifest) = serde_json::from_str::<Manifest>(MANIFEST) else {
            return LegacyCacheStatus::NotReady;
        };
        inspect_or_migrate_cached_binary_with_manifest(binary_dir, &manifest)
    }

    /// Stamp the current manifest version and integrity receipt for an
    /// already-present `whisper-server` binary in `binary_dir`.
    ///
    /// Intended for test fixtures that compile a synthetic stand-in binary
    /// locally instead of downloading a release archive.
    #[doc(hidden)]
    pub fn stamp_cached_binary_for_test(binary_dir: &Path) -> Result<()> {
        let manifest: Manifest =
            serde_json::from_str(MANIFEST).map_err(|e| WhisperError::Manifest(e.to_string()))?;
        let entry = manifest
            .binaries
            .get(platform_key())
            .ok_or(WhisperError::UnsupportedPlatform)?;
        let archive_sha256 = entry
            .sha256
            .as_deref()
            .ok_or(WhisperError::UnsupportedPlatform)?;
        write_whisper_binary_receipt(
            binary_dir,
            &manifest.version,
            archive_sha256,
            &entry.binary_name,
            entry.binary_sha256.as_deref(),
        )
    }

    /// Whether THIS supervisor's binary directory may be reused as-is right
    /// now — the [`Self::cached_binary_ready`] condition, for the binary this
    /// supervisor would start. A lazily served engine re-checks it on the
    /// request path: a client's request must never make the host replace or
    /// download a binary.
    pub fn binary_cached(&self) -> bool {
        Self::cached_binary_ready(&self.binary_dir)
    }

    /// Download (or reuse verified cached) whisper-server binary for the
    /// current platform.
    ///
    /// Enforces a private `0700` non-symlink cache directory and verifies the
    /// cached binary's non-symlink status + SHA-256 integrity receipt against
    /// the current manifest before reuse.
    ///
    /// Upgrade & offline safety invariants:
    /// - Legacy pre-integrity installs (`whisper-server` + matching
    ///   `.whisper-manifest-version`, missing `.whisper-binary-integrity.json`)
    ///   are verified and receipt-stamped offline whenever `binary_sha256` is
    ///   pinned in `whisper-manifest.json`.
    /// - When a download is needed, the archive download, archive SHA-256
    ///   check, extraction into a private staging subdirectory, and optional
    ///   `binary_sha256` verification ALL complete BEFORE any existing cached
    ///   `whisper-server` binary or metadata is replaced — so offline or
    ///   transient-network hosts never lose a working cached binary.
    pub async fn ensure_binary(&self) -> Result<PathBuf> {
        if let Some((binary, _, _)) = &self.cohere_binary {
            return Ok(binary.clone());
        }
        let manifest: Manifest =
            serde_json::from_str(MANIFEST).map_err(|e| WhisperError::Manifest(e.to_string()))?;
        self.ensure_binary_with_manifest(&manifest).await
    }

    async fn ensure_binary_with_manifest(&self, manifest: &Manifest) -> Result<PathBuf> {
        let key = platform_key();
        let entry = manifest
            .binaries
            .get(key)
            .ok_or(WhisperError::UnsupportedPlatform)?;

        // A null `url` means whisper.cpp does not publish a prebuilt server binary
        // for this platform. Office-server admins must build from source:
        // https://github.com/ggml-org/whisper.cpp#server
        let url = entry
            .url
            .as_deref()
            .ok_or(WhisperError::UnsupportedPlatform)?;
        let archive = entry
            .archive
            .as_deref()
            .ok_or(WhisperError::UnsupportedPlatform)?;
        let archive_sha256 = entry
            .sha256
            .as_deref()
            .ok_or(WhisperError::UnsupportedPlatform)?;

        // Fail closed immediately on a symlinked cache dir and ensure 0700
        // permissions before reading or downloading anything.
        let dir_for_init = self.binary_dir.clone();
        tokio::task::spawn_blocking(move || ensure_private_dir(&dir_for_init))
            .await
            .map_err(|e| WhisperError::Download(format!("ensure binary dir task failed: {e}")))??;

        let dir_for_verify = self.binary_dir.clone();
        let manifest_for_verify = manifest.clone();
        let status = tokio::task::spawn_blocking(move || {
            inspect_or_migrate_cached_binary_with_manifest(&dir_for_verify, &manifest_for_verify)
        })
        .await
        .map_err(|e| WhisperError::Manifest(format!("verify task failed: {e}")))?;

        match status {
            LegacyCacheStatus::Ready(bin_path) => return Ok(bin_path),
            LegacyCacheStatus::MigratedOffline(bin_path) => {
                info!("migrated legacy cached whisper-server integrity receipt offline");
                return Ok(bin_path);
            }
            LegacyCacheStatus::NeedsOnlineReverify | LegacyCacheStatus::NotReady => {
                let bin_path = self.binary_dir.join(&entry.binary_name);
                let lock_path = self.binary_dir.join(WHISPER_VERSION_FILE);
                let receipt_path = self.binary_dir.join(WHISPER_INTEGRITY_FILE);
                let had_cached_artifacts = std::fs::symlink_metadata(&bin_path).is_ok()
                    || std::fs::symlink_metadata(&lock_path).is_ok()
                    || std::fs::symlink_metadata(&receipt_path).is_ok();
                if had_cached_artifacts {
                    warn!(
                        "cached whisper-server requires staged re-download and verification; preserving prior files until staging succeeds"
                    );
                }
            }
        }

        // Stage download + archive SHA-256 verification BEFORE touching any
        // existing files in `self.binary_dir` so offline or transient-network
        // hosts never lose a working cached binary.
        let bytes = medical_core::net::download_bytes(url, Some(archive_sha256))
            .await
            .map_err(|e| match e {
                medical_core::net::DownloadError::HashMismatch { expected, got } => {
                    WhisperError::HashMismatch { expected, got }
                }
                other => WhisperError::Download(other.to_string()),
            })?;

        let binary_dir = self.binary_dir.clone();
        let archive = archive.to_string();
        let manifest_for_install = manifest.clone();
        let manifest_version = manifest.version.clone();
        let archive_sha256 = archive_sha256.to_string();
        let binary_name = entry.binary_name.clone();
        let expected_binary_sha256 = entry.binary_sha256.clone();

        tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            static NEXT_STAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

            ensure_private_dir(&binary_dir)?;

            // Extract and verify inside a private staging dir so any extraction
            // or binary_sha256 failure leaves the prior cached binary intact.
            let seq = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
            let staging_dir = binary_dir.join(format!(".staging-{}-{seq}", std::process::id()));
            struct StagingGuard(PathBuf);
            impl Drop for StagingGuard {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            ensure_private_dir(&staging_dir)?;
            let _cleanup = StagingGuard(staging_dir.clone());

            Self::extract_archive(&bytes, &archive, &staging_dir, &binary_name)?;
            let staged_bin = staging_dir.join(&binary_name);
            let meta = std::fs::symlink_metadata(&staged_bin)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() == 0 {
                return Err(WhisperError::Manifest(
                    "refusing symlinked, empty, or non-regular extracted binary".into(),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = meta.permissions();
                perms.set_mode(0o700);
                std::fs::set_permissions(&staged_bin, perms)?;
            }

            let size = meta.len();
            let sha256 = medical_core::net::file_sha256(&staged_bin)?;
            if let Some(pinned) = expected_binary_sha256.as_deref()
                && sha256 != pinned
            {
                return Err(WhisperError::HashMismatch {
                    expected: pinned.to_string(),
                    got: sha256,
                });
            }

            let receipt = WhisperBinaryReceipt {
                version: manifest_version.trim().to_string(),
                archive_sha256,
                binary_name: binary_name.clone(),
                size,
                sha256,
            };
            let receipt_bytes = serde_json::to_vec(&receipt)
                .map_err(|e| WhisperError::Manifest(format!("serialize receipt: {e}")))?;

            // Staging and all SHA-256 checks succeeded — atomically swap into place.
            let dest = binary_dir.join(&binary_name);
            if let Ok(existing_meta) = std::fs::symlink_metadata(&dest)
                && existing_meta.file_type().is_symlink()
            {
                // Unlink stale symlink without following it before placing verified binary.
                std::fs::remove_file(&dest)?;
            }
            std::fs::rename(&staged_bin, &dest)?;
            atomic_write_private(&binary_dir.join(WHISPER_INTEGRITY_FILE), &receipt_bytes)?;
            atomic_write_private(
                &binary_dir.join(WHISPER_VERSION_FILE),
                manifest_version.trim().as_bytes(),
            )?;

            verify_cached_whisper_binary_with_manifest(&binary_dir, &manifest_for_install)
                .map_err(|reason| WhisperError::Manifest(format!("post-install verify: {reason}")))
        })
        .await
        .map_err(|e| WhisperError::Download(format!("staged install task failed: {e}")))?
    }

    /// Download an archive from `url`, verify its SHA-256 against
    /// `expected_sha256`, extract `binary_name` into the private `0700`
    /// `self.binary_dir`, and (on Unix) chmod `0700`. Returns the path to the
    /// extracted binary.
    ///
    /// Extracted into a `pub(crate)` helper so unit tests can supply a
    /// wiremock URL + a controlled archive body. The receipt + version stamp
    /// writes stay in `ensure_binary` — this helper is unaware of the manifest.
    #[cfg(test)]
    pub(crate) async fn download_and_verify(
        &self,
        url: &str,
        archive: &str,
        expected_sha256: Option<&str>,
        binary_name: &str,
    ) -> Result<PathBuf> {
        // Refuse symlinked cache dir and ensure 0700 BEFORE hitting the network.
        let dir_for_init = self.binary_dir.clone();
        tokio::task::spawn_blocking(move || ensure_private_dir(&dir_for_init))
            .await
            .map_err(|e| WhisperError::Download(format!("ensure binary dir task failed: {e}")))??;

        // Refuse to download and execute a binary without a SHA-256 to verify
        // against. A compromised manifest or MITM on the download path would
        // otherwise execute arbitrary code on the office server.
        let expected = expected_sha256.ok_or_else(|| {
            WhisperError::Download(format!(
                "sha256 hash missing for binary {binary_name}; refusing to download without verification"
            ))
        })?;
        // Shared verified-download helper: explicit connect/total timeouts
        // (a stalled CDN must not hang start() forever — the default reqwest
        // client has none) + SHA-256 verification before extraction.
        let bytes = medical_core::net::download_bytes(url, Some(expected))
            .await
            .map_err(|e| match e {
                medical_core::net::DownloadError::HashMismatch { expected, got } => {
                    WhisperError::HashMismatch { expected, got }
                }
                other => WhisperError::Download(other.to_string()),
            })?;
        // The extract + chmod are synchronous CPU/disk work (full archive
        // decompression, metadata read, permission set). Running them inline
        // stalls the tokio worker thread for the whole duration — noticeable
        // on a large whisper-server binary. Offload to the blocking pool,
        // matching how the STT crate handles CPU-heavy inference
        // (stt-providers/src/local_provider.rs:113).
        let out_dir = self.binary_dir.clone();
        let archive = archive.to_string();
        let binary_name = binary_name.to_string();
        let bin_path = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            ensure_private_dir(&out_dir)?;
            Self::extract_archive(&bytes, &archive, &out_dir, &binary_name)?;
            let bin_path = out_dir.join(&binary_name);
            let meta = std::fs::symlink_metadata(&bin_path)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(WhisperError::Manifest(
                    "refusing symlinked or non-regular extracted binary".into(),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = meta.permissions();
                perms.set_mode(0o700);
                std::fs::set_permissions(&bin_path, perms)?;
            }
            Ok(bin_path)
        })
        .await
        .map_err(|e| WhisperError::Download(format!("extract task failed: {e}")))??;
        Ok(bin_path)
    }

    fn extract_archive(
        bytes: &[u8],
        archive_kind: &str,
        out_dir: &Path,
        binary_name: &str,
    ) -> Result<()> {
        match archive_kind {
            "zip" => extract_zip(bytes, out_dir, binary_name),
            "tar.gz" => extract_tar_gz(bytes, out_dir, binary_name),
            other => Err(WhisperError::Manifest(format!(
                "unsupported archive: {other}"
            ))),
        }
    }

    /// Start an owned child for the selected engine/model. Known stale Whisper
    /// processes are reclaimed; a foreign listener fails closed instead of
    /// being reused with an unverifiable engine or model.
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        let bin = self.ensure_binary().await?;
        // stop() may have run before the previous supervisor began waiting.
        // Discard its stored notification before starting a new child lifetime.
        let _ = self.stop.notified().now_or_never();

        // Never reuse an unowned listener: its engine/model cannot be established by /health.
        // Only reclaim known Whisper processes; a foreign listener fails closed.
        self.reclaim_port().await;
        // Check the socket itself too: process enumeration tools may be absent.
        let reservation = tokio::net::TcpListener::bind(("127.0.0.1", self.port)).await?;
        drop(reservation);

        self.startup_exited.store(false, Ordering::SeqCst);
        let child = self.spawn_once_at(&bin).await?;
        *self.child.lock().await = Some(child);
        self.stopped.store(false, Ordering::Relaxed);
        let me = Arc::downgrade(self);
        let handle = tokio::spawn(async move {
            Self::supervise(me).await;
        });
        *self.supervisor_handle.lock().await = Some(handle);
        Ok(())
    }

    /// End supervision without an async context (an owner being dropped):
    /// the supervise loop owns the running child, and dropping the loop
    /// drops the child, which kills it (`kill_on_drop`).
    pub fn abort_supervision(&self) {
        if let Ok(mut handle) = self.supervisor_handle.try_lock()
            && let Some(handle) = handle.take()
        {
            handle.abort();
        }
    }

    /// Kill any stale STT server process bound to our port. Best-effort; uses
    /// `lsof` on Unix and `netstat`+`taskkill` on Windows. Logs the count of
    /// killed PIDs (PHI-safe — no process details).
    async fn reclaim_port(&self) {
        // Only kill processes matching THIS supervisor's binary (whisper-server
        // or the configured Cohere server binary, e.g. transcribe-server): an
        // unrelated local service on the port must never be force-killed — and
        // if one holds the port, the subsequent spawn will fail loudly instead
        // of silently murdering it.
        let name_filter = self.reclaim_process_name();
        let pids = whisper_pids_on_port(self.port, &name_filter).await;
        if pids.is_empty() {
            if !pids_on_port(self.port).await.is_empty() {
                warn!(
                    port = self.port,
                    "port is held by an unrelated process; refusing to kill it — configure a different STT port"
                );
            }
            return;
        }
        info!(
            port = self.port,
            count = pids.len(),
            "reclaiming port from stale STT server processes"
        );
        for pid in &pids {
            let _ = kill_pid(*pid).await;
        }
        if wait_for_port_release(self.port, Duration::from_millis(1500)).await {
            return;
        }

        // Graceful SIGTERM did not free the port within the grace window.
        // Re-query matching PIDs (never SIGKILL a recycled PID blind) and
        // escalate to SIGKILL.
        let remaining = whisper_pids_on_port(self.port, &name_filter).await;
        if !remaining.is_empty() {
            warn!(
                port = self.port,
                count = remaining.len(),
                "stale STT server process survived graceful termination; escalating to SIGKILL"
            );
            for pid in &remaining {
                let _ = force_kill_pid(*pid).await;
            }
            let _ = wait_for_port_release(self.port, Duration::from_millis(1500)).await;
        }
    }

    /// Process-name filter for [`Self::reclaim_port`]: derives from
    /// `self.cohere_binary`'s filename when supervising a Cohere server
    /// (e.g. `transcribe-server`), falling back to `whisper-server` otherwise.
    fn reclaim_process_name(&self) -> String {
        if let Some((path, _, _)) = &self.cohere_binary
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && !name.is_empty()
        {
            return name.to_string();
        }
        self.binary_name_for_platform().to_string()
    }

    /// Restart the child whenever it exits, with backoff.
    ///
    /// The loop holds only a WEAK reference to the supervisor: it must never
    /// be what keeps an owner alive, or an owner dropped without `stop()`
    /// could never run its own cleanup and reap the child.
    async fn supervise(weak: Weak<Self>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            let Some(this) = weak.upgrade() else {
                return;
            };
            // Belt-and-suspenders: if stop() was called before we even loop,
            // exit immediately rather than attempting another spawn.
            if this.stopped.load(Ordering::Relaxed) {
                return;
            }
            let mut guard = this.child.lock().await;
            let Some(mut c) = guard.take() else {
                return;
            };
            drop(guard);
            // Nothing strong is held across the wait, so the owner stays
            // free to go — and its Drop ends this loop.
            let stop = Arc::clone(&this.stop);
            drop(this);
            let exited = tokio::select! {
                _ = c.wait() => true,
                _ = stop.notified() => false,
            };
            let Some(this) = weak.upgrade() else {
                return;
            };
            if !exited {
                let _ = c.kill().await;
                return;
            }
            this.startup_exited.store(true, Ordering::SeqCst);
            info!("whisper-server exited; restarting in {backoff:?}");
            // Respawn with backoff. A failed respawn is logged and
            // retried (backoff climbs to the 60 s cap) rather than
            // silently ending supervision — a single transient spawn
            // failure must not permanently kill local whisper with
            // no trace in the log.
            loop {
                // Wait for the backoff period, but bail immediately if stop fires.
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = this.stop.notified() => { return; }
                }
                // Re-check `stopped` after the backoff sleep — stop() may have been
                // called while we were sleeping (notify_one was used
                // as a best-effort signal only).
                if this.stopped.load(Ordering::Relaxed) {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(60));
                if let Err(e) = this.binary_dir.read_dir() {
                    warn!(
                        error = %e,
                        "whisper binary dir unreadable; cannot respawn yet"
                    );
                    continue;
                }
                let bin = this
                    .cohere_binary
                    .as_ref()
                    .map(|(binary, _, _)| binary.clone())
                    .unwrap_or_else(|| this.binary_dir.join(this.binary_name_for_platform()));
                match this.spawn_once_at(&bin).await {
                    Ok(child) => {
                        *this.child.lock().await = Some(child);
                        // Reset the ratchet: this crash-restart
                        // succeeded, so the NEXT crash (however
                        // long the child ran) starts from the
                        // 1 s floor again. Without this the delay
                        // climbed monotonically to the 60 s cap
                        // over the supervisor's lifetime.
                        backoff = Duration::from_secs(1);
                        break;
                    }
                    Err(e) => {
                        error!(
                            error = %e,
                            retry_in_secs = backoff.as_secs(),
                            "whisper-server respawn failed; will retry"
                        );
                    }
                }
            }
        }
    }

    fn binary_name_for_platform(&self) -> &'static str {
        // Defaults that match the manifest.
        if cfg!(target_os = "windows") {
            "whisper-server.exe"
        } else {
            "whisper-server"
        }
    }

    async fn spawn_once_at(&self, bin: &Path) -> Result<Child> {
        // whisper.cpp's whisper-server has no `--api-key` flag and no built-in
        // auth. Auth is enforced one layer up by auth_proxy on
        // `whisper_proxy_port`; this child only listens on 127.0.0.1 so it is
        // unreachable from the LAN.
        if let Some((_, size, hash)) = &self.cohere_binary {
            let verifier = self
                .runtime_verifier
                .clone()
                .ok_or_else(|| WhisperError::Manifest("Cohere runtime verifier missing".into()))?;
            if !tokio::task::spawn_blocking(move || verifier())
                .await
                .unwrap_or(false)
            {
                return Err(WhisperError::Manifest(
                    "Cohere runtime dependency verification failed".into(),
                ));
            }
            let bin_owned = bin.to_path_buf();
            let expected_size = *size;
            let expected_hash = hash.clone();
            let verified = tokio::task::spawn_blocking(move || -> Result<()> {
                if let Some(parent) = bin_owned.parent()
                    && !parent.as_os_str().is_empty()
                {
                    let parent_meta = std::fs::symlink_metadata(parent)?;
                    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
                        return Err(WhisperError::Manifest(
                            "Cohere server parent directory is a symlink or non-directory".into(),
                        ));
                    }
                }
                let metadata = std::fs::symlink_metadata(&bin_owned)?;
                if !metadata.file_type().is_file()
                    || metadata.len() != expected_size
                    || !medical_core::net::verified_file(&bin_owned, expected_size, &expected_hash)
                {
                    return Err(WhisperError::Manifest(
                        "Cohere server verification failed".into(),
                    ));
                }
                Ok(())
            })
            .await
            .map_err(|e| WhisperError::Manifest(format!("Cohere verify task failed: {e}")))?;
            verified?;
        } else {
            // Re-verify non-symlink status and SHA-256 on EVERY spawn (initial
            // start AND every crash-respawn in supervise()) before Command::new.
            let binary_dir = self.binary_dir.clone();
            let expected_bin = bin.to_path_buf();
            let verified =
                tokio::task::spawn_blocking(move || verify_cached_whisper_binary(&binary_dir))
                    .await
                    .map_err(|e| {
                        WhisperError::Manifest(format!("whisper verification task failed: {e}"))
                    })?
                    .map_err(|reason| {
                        WhisperError::Manifest(format!(
                            "whisper-server verification failed: {reason}"
                        ))
                    })?;
            if verified != expected_bin {
                return Err(WhisperError::Manifest(
                    "whisper-server path mismatch against verified binary".into(),
                ));
            }
        }
        let mut cmd = Command::new(bin);
        cmd.arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(self.port.to_string());
        if self.cohere_binary.is_some() {
            if let Some(directory) = bin.parent() {
                cmd.current_dir(directory);
            }
            cmd.arg("--model-dir").arg(&self.model_path);
        } else {
            cmd.arg("-m")
                .arg(&self.model_path)
                .arg("--inference-path")
                .arg(INFERENCE_PATH);
        }
        // Child output can contain recognized speech. Never forward it to logs.
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        // The supervise loop takes the Child out of `self.child` and owns it
        // for the process's lifetime, so `stop()` (which can only reach
        // `self.child`) and `Drop` cannot kill it once the loop is running.
        // Killing on drop makes whichever of them lets go of the handle the
        // one that reaps the process, instead of leaving an orphaned
        // whisper-server holding 2 GB after sharing is stopped.
        cmd.kill_on_drop(true);
        let child = cmd.spawn()?;
        Ok(child)
    }

    /// A model-start waiter must distinguish a slow initializer from an exited child.
    pub fn startup_child_exited(&self) -> bool {
        self.startup_exited.load(Ordering::SeqCst)
    }

    /// Kill the child process and stop the supervisor loop.
    ///
    /// Sets a stopped flag before notifying waiters, so the supervise loop
    /// exits cleanly even if it's mid-backoff. As a safety net, also aborts
    /// the supervisor task handle.
    pub async fn stop(&self) {
        // Set the flag BEFORE notifying so the supervise() loop sees it even
        // if it polls stop.notified() after the waiters snapshot is taken.
        self.stopped.store(true, Ordering::Relaxed);
        self.stop.notify_one();
        if let Some(mut c) = self.child.lock().await.take() {
            let _ = c.kill().await;
        }
        // Belt-and-suspenders: abort the supervisor task so pathological cases
        // (e.g. stuck in spawn_once_at) can't leave it running.
        if let Some(mut handle) = self.supervisor_handle.lock().await.take()
            && tokio::time::timeout(Duration::from_secs(5), &mut handle)
                .await
                .is_err()
        {
            handle.abort();
            let _ = handle.await;
        }
    }
}

fn write_extracted_binary_atomic(out_dir: &Path, binary_name: &str, buf: &[u8]) -> Result<()> {
    use std::io::Write;
    static NEXT_TMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let dir_meta = std::fs::symlink_metadata(out_dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(WhisperError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing symlinked or non-directory extraction target",
        )));
    }

    let dest = out_dir.join(binary_name);
    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(WhisperError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to overwrite symlink or non-regular binary target",
        )));
    }

    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp_path = out_dir.join(format!(".extract-{}-{seq}.tmp", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o700);
        }
        let mut file = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        file.write_all(buf)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(WhisperError::Io(e));
    }

    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(WhisperError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "binary target became symlink before rename",
        )));
    }

    if let Err(e) = std::fs::rename(&tmp_path, &dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(WhisperError::Io(e));
    }
    Ok(())
}

fn extract_zip(bytes: &[u8], out_dir: &Path, binary_name: &str) -> Result<()> {
    let cursor = std::io::Cursor::new(bytes);
    let mut zip =
        zip::ZipArchive::new(cursor).map_err(|e| WhisperError::Manifest(e.to_string()))?;
    for i in 0..zip.len() {
        let file = zip
            .by_index(i)
            .map_err(|e| WhisperError::Manifest(e.to_string()))?;
        if file.is_dir() {
            continue;
        }
        let name = file
            .name()
            .map_err(|e| WhisperError::Manifest(e.to_string()))?
            .to_string();
        if Path::new(&name).file_name().and_then(|s| s.to_str()) == Some(binary_name) {
            // The entry's declared size is untrusted zip metadata: refuse
            // oversized entries up front, cap the initial Vec pre-allocation,
            // and bound the actual decompressed stream too, so a corrupted or
            // tampered archive can't OOM the app via a huge allocation. The
            // archive's SHA-256 is verified before extraction runs; this is
            // belt-and-suspenders.
            if file.size() > MAX_EXTRACTED_BINARY_BYTES {
                return Err(WhisperError::Manifest(format!(
                    "zip entry '{name}' declares {} bytes; over the {}-byte extraction cap",
                    file.size(),
                    MAX_EXTRACTED_BINARY_BYTES
                )));
            }
            let initial_cap = usize::try_from(file.size())
                .unwrap_or(usize::MAX)
                .min(4 * 1024 * 1024);
            let mut buf = Vec::with_capacity(initial_cap);
            let mut limited = std::io::Read::take(file, MAX_EXTRACTED_BINARY_BYTES + 1);
            let n = std::io::Read::read_to_end(&mut limited, &mut buf)?;
            if n as u64 > MAX_EXTRACTED_BINARY_BYTES {
                return Err(WhisperError::Manifest(format!(
                    "zip entry '{name}' decompressed to {n} bytes; over the {}-byte extraction cap",
                    MAX_EXTRACTED_BINARY_BYTES
                )));
            }
            write_extracted_binary_atomic(out_dir, binary_name, &buf)?;
            return Ok(());
        }
    }
    Err(WhisperError::Manifest(format!(
        "binary {binary_name} not found in zip"
    )))
}

fn extract_tar_gz(bytes: &[u8], out_dir: &Path, binary_name: &str) -> Result<()> {
    let cursor = std::io::Cursor::new(bytes);
    let gz = flate2::read::GzDecoder::new(cursor);
    let mut ar = tar::Archive::new(gz);
    for entry in ar.entries()? {
        let e = entry?;
        let path = e.path()?.to_path_buf();
        if path.file_name().and_then(|s| s.to_str()) == Some(binary_name) {
            if !e.header().entry_type().is_file() {
                return Err(WhisperError::Manifest(format!(
                    "tar entry '{binary_name}' is not a regular file"
                )));
            }
            // Bound the decompressed size — same gzip-bomb defense as the
            // zip path.
            let mut buf = Vec::new();
            let mut limited = std::io::Read::take(e, MAX_EXTRACTED_BINARY_BYTES + 1);
            let n = std::io::Read::read_to_end(&mut limited, &mut buf)?;
            if n as u64 > MAX_EXTRACTED_BINARY_BYTES {
                return Err(WhisperError::Manifest(format!(
                    "tar entry '{binary_name}' decompressed to {n} bytes; over the {}-byte extraction cap",
                    MAX_EXTRACTED_BINARY_BYTES
                )));
            }
            write_extracted_binary_atomic(out_dir, binary_name, &buf)?;
            return Ok(());
        }
    }
    Err(WhisperError::Manifest(format!(
        "binary {binary_name} not found in tar.gz"
    )))
}

/// Upper bound on each port-inspection or kill subprocess (`lsof`, `netstat`,
/// `tasklist`, `kill`, `taskkill`) so a wedged OS utility or stale mount can
/// never hang server startup indefinitely.
const RECLAIM_CMD_TIMEOUT: Duration = Duration::from_secs(3);

/// Run a short-lived port-reclaim helper subprocess with a timeout and
/// `kill_on_drop(true)`.
async fn run_reclaim_cmd(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).kill_on_drop(true);
    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(out)) => Some(out),
        Ok(Err(e)) => {
            tracing::debug!(program, error = %e, "reclaim helper spawn failed");
            None
        }
        Err(_) => {
            warn!(
                program,
                timeout_ms = timeout.as_millis() as u64,
                "reclaim helper timed out"
            );
            None
        }
    }
}

/// Poll `127.0.0.1:<port>` until it can be bound (indicating the OS released
/// the listening socket) or `budget` elapses.
async fn wait_for_port_release(port: u16, budget: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let sleep_for = (deadline - now).min(Duration::from_millis(50));
        tokio::time::sleep(sleep_for).await;
    }
}

/// Normalize a process-name filter for `lsof -c` on Unix.
///
/// Linux `/proc/<pid>/comm` truncates command names to 15 bytes
/// (`TASK_COMM_LEN - 1`), so a 17-character binary like `transcribe-server`
/// appears in `lsof` as `transcribe-serv`. Passing the 15-char prefix on Linux
/// matches the kernel-truncated name while keeping the full name on macOS.
fn lsof_command_filter(name_filter: &str) -> String {
    #[cfg(target_os = "linux")]
    {
        name_filter.chars().take(15).collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        name_filter.to_string()
    }
}

/// Return PIDs of processes listening on `port` whose command line matches
/// `name_filter` (a binary name like `"whisper-server"` or
/// `"transcribe-server"`). Uses `lsof -n -P` on Unix, `netstat`+`tasklist` on
/// Windows. Best-effort — returns empty on any error or timeout.
///
/// The filter is load-bearing: an innocent local service can legitimately
/// occupy the port (8080 is a common dev port), and `reclaim_port` KILLS
/// whatever it is handed — an unfiltered list would force-kill unrelated
/// processes.
async fn whisper_pids_on_port(port: u16, name_filter: &str) -> Vec<u32> {
    // lsof -n -P -t with the `-a` intersection: port+LISTEN+command-name match.
    // `-n` skips DNS lookups and `-P` skips port-name resolution so lsof
    // never stalls on network/resolver hiccups.
    if cfg!(target_os = "windows") {
        // netstat gives no process names; filter via tasklist per PID.
        let all = pids_on_port(port).await;
        return filter_pids_by_name_windows(&all, name_filter).await;
    }
    let port_arg = format!(":{port}");
    let cmd_filter = lsof_command_filter(name_filter);
    let Some(out) = run_reclaim_cmd(
        "lsof",
        &[
            "-n",
            "-P",
            "-ti",
            &port_arg,
            "-sTCP:LISTEN",
            "-a",
            "-c",
            &cmd_filter,
        ],
        RECLAIM_CMD_TIMEOUT,
    )
    .await
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pids: Vec<u32> = text
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Windows: netstat knows no process names — ask `tasklist` per PID and
/// keep only the ones whose image name contains the filter. Best-effort:
/// PIDs that can't be queried are dropped (never killed blind).
async fn filter_pids_by_name_windows(pids: &[u32], name_filter: &str) -> Vec<u32> {
    let mut kept = Vec::new();
    for pid in pids {
        let filter_arg = format!("PID eq {pid}");
        let Some(out) = run_reclaim_cmd(
            "tasklist",
            &["/FI", &filter_arg, "/FO", "CSV", "/NH"],
            RECLAIM_CMD_TIMEOUT,
        )
        .await
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        if text.to_lowercase().contains(&name_filter.to_lowercase()) {
            kept.push(*pid);
        }
    }
    kept
}

/// Unfiltered port listeners (any process). Used only by the health
/// re-check logging path; the kill path goes through
/// [`whisper_pids_on_port`].
async fn pids_on_port(port: u16) -> Vec<u32> {
    let port_arg = format!(":{port}");
    let out = if cfg!(target_os = "windows") {
        run_reclaim_cmd("netstat", &["-ano", "-p", "TCP"], RECLAIM_CMD_TIMEOUT).await
    } else {
        run_reclaim_cmd(
            "lsof",
            &["-n", "-P", "-ti", &port_arg, "-sTCP:LISTEN"],
            RECLAIM_CMD_TIMEOUT,
        )
        .await
    };
    let Some(out) = out else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pids = if cfg!(target_os = "windows") {
        parse_netstat_listening_pids(&text, port)
    } else {
        text.lines()
            .filter_map(|l| l.trim().parse::<u32>().ok())
            .collect()
    };
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// One second of silence as a WAV byte buffer: 16 kHz, mono, 16-bit PCM.
///
/// Used only as an inference-path probe payload. Silent audio is enough for
/// whisper.cpp to route and decode the upload; the transcript itself is
/// discarded, so hallucinated filler text on silence is irrelevant.
#[cfg(test)]
fn silent_wav_pcm(seconds: u32) -> Vec<u8> {
    const SAMPLE_RATE: u32 = 16_000;
    let samples = SAMPLE_RATE * seconds;
    let data_len = samples * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.resize(44 + data_len as usize, 0); // silence
    out
}

/// True iff the listener on `port` answers the inference path we post to.
///
/// `/health` alone is not enough: whisper.cpp's server answers `/health`
/// whether or not it was pinned to `--inference-path`, so a leftover started
/// without the flag looks healthy while 404ing every transcription with
/// `File Not Found (/v1/audio/transcriptions)`.
///
/// whisper.cpp validates the request body before routing, so a probe must send
/// a *decodable* upload to tell "route present" (any non-404 answer, including
/// 400 for a rejected body) from "route missing" (404).
///
/// Transport failures are split: a timeout means the route is there but the
/// inference is slow (a cold model load is the expected cause), so the server
/// is kept; every other transport error means the request never landed, so the
/// listener counts as not serving it. The timeout is deliberately short — this
/// runs on the app-start path, ahead of proxy binding.
#[cfg(test)]
async fn serves_inference_path(port: u16) -> bool {
    let url = format!("http://127.0.0.1:{port}{INFERENCE_PATH}");
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(1))
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return false;
    };
    let wav = silent_wav_pcm(1);
    let part = reqwest::multipart::Part::bytes(wav.clone())
        .file_name("probe.wav")
        .mime_str("audio/wav")
        .unwrap_or_else(|_| reqwest::multipart::Part::bytes(wav).file_name("probe.wav"));
    let form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("model", "whisper")
        .text("response_format", "verbose_json");
    match client.post(&url).multipart(form).send().await {
        Ok(resp) => resp.status().as_u16() != 404,
        Err(e) if e.is_timeout() => true,
        Err(_) => false,
    }
}

/// Extract PIDs of processes LISTENING on exactly `port` from `netstat -ano`
/// output. Strictly column-based: only the LOCAL address column's port is
/// matched (exact string compare after the last `:`, so `:80` never matches
/// `:8080`), and only rows in the LISTENING state — a substring scan over
/// whole lines would otherwise match REMOTE endpoints of unrelated outbound
/// connections and force-kill innocent processes (`kill_pid` uses
/// `taskkill /F`). Pure so it is unit-testable off-Windows.
fn parse_netstat_listening_pids(text: &str, port: u16) -> Vec<u32> {
    let port_str = port.to_string();
    let mut pids = Vec::new();
    for line in text.lines() {
        // Rows: `TCP  <local>  <remote>  <state>  <pid>` (state omitted on
        // some rows — those are not listeners and are skipped by the column
        // count check).
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() != 5 || cols[0] != "TCP" {
            continue;
        }
        let (local, state, pid) = (cols[1], cols[3], cols[4]);
        if state != "LISTENING" {
            continue;
        }
        // Local may be `127.0.0.1:8080` or IPv6 `[::]:8080` — the port is
        // always after the last colon.
        if local.rsplit_once(':').map(|(_, p)| p) != Some(port_str.as_str()) {
            continue;
        }
        if let Ok(pid) = pid.parse::<u32>() {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Kill a process by PID (`SIGTERM` on Unix, `taskkill /F` on Windows).
async fn kill_pid(pid: u32) -> std::io::Result<()> {
    kill_pid_with_signal(pid, false).await
}

/// Force-kill a process by PID (`SIGKILL` on Unix, `taskkill /F` on Windows).
async fn force_kill_pid(pid: u32) -> std::io::Result<()> {
    kill_pid_with_signal(pid, true).await
}

async fn kill_pid_with_signal(pid: u32, force: bool) -> std::io::Result<()> {
    let pid_str = pid.to_string();
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "windows") {
        ("taskkill", vec!["/PID", &pid_str, "/F"])
    } else if force {
        ("kill", vec!["-9", &pid_str])
    } else {
        ("kill", vec![&pid_str])
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(&args).kill_on_drop(true);
    match tokio::time::timeout(RECLAIM_CMD_TIMEOUT, cmd.output()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("{program} timed out"),
        )),
    }
}

impl Drop for WhisperSupervisor {
    fn drop(&mut self) {
        // Best-effort kill of the tracked child if stop() was never called
        // (e.g. app crash, force-quit). We can't await in Drop, so use the
        // synchronous start_kill (SIGKILL on Unix, TerminateProcess on
        // Windows). This prevents orphaned whisper-server zombies.
        // NOTE: this only kills the process WE spawned. A reused instance
        // (from start()'s probe path) has no Child handle and is intentionally
        // left running.
        if let Ok(mut guard) = self.child.try_lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.start_kill();
        }
        // While the supervise loop runs it owns the child (it took it out
        // of `self.child`), so ending the loop is what reaps that child.
        self.abort_supervision();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use wiremock::matchers::{method as http_method, path as http_path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zip::write::SimpleFileOptions;

    /// Build an in-memory zip archive containing exactly one file named
    /// `binary_name` with the given body.
    fn build_zip_with(binary_name: &str, body: &[u8]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            w.start_file(binary_name, SimpleFileOptions::default())
                .expect("start_file");
            std::io::Write::write_all(&mut w, body).expect("write");
            w.finish().expect("finish");
        }
        buf.into_inner()
    }

    /// Same but with only `other.txt` — used for the "binary missing" tests.
    fn build_zip_without_target() -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            w.start_file("other.txt", SimpleFileOptions::default())
                .expect("start_file");
            std::io::Write::write_all(&mut w, b"decoy").expect("write");
            w.finish().expect("finish");
        }
        buf.into_inner()
    }

    fn build_tar_gz_with(binary_name: &str, body: &[u8]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        let gz = GzEncoder::new(Vec::new(), Compression::default());
        let mut tar = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_path(binary_name).expect("set_path");
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append(&header, body).expect("append");
        let gz = tar.into_inner().expect("into_inner");
        gz.finish().expect("finish")
    }

    fn build_tar_gz_without_target() -> Vec<u8> {
        build_tar_gz_with("other.txt", b"decoy")
    }

    fn fresh_supervisor() -> (Arc<WhisperSupervisor>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let supervisor = Arc::new(WhisperSupervisor::new(
            dir.path().to_path_buf(),
            dir.path().join("model.bin"),
            0,
        ));
        (supervisor, dir)
    }

    #[test]
    fn extract_zip_extracts_named_binary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bytes = build_zip_with("whisper-server", b"fake-binary-content");
        extract_zip(&bytes, dir.path(), "whisper-server").expect("extract_zip");
        let out = std::fs::read(dir.path().join("whisper-server")).expect("read");
        assert_eq!(out, b"fake-binary-content");
    }

    #[test]
    fn extract_zip_errors_when_binary_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bytes = build_zip_without_target();
        let r = extract_zip(&bytes, dir.path(), "whisper-server");
        assert!(matches!(r, Err(WhisperError::Manifest(_))));
    }

    #[test]
    fn extract_tar_gz_extracts_named_binary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bytes = build_tar_gz_with("whisper-server", b"tar-content");
        extract_tar_gz(&bytes, dir.path(), "whisper-server").expect("extract_tar_gz");
        let out = std::fs::read(dir.path().join("whisper-server")).expect("read");
        assert_eq!(out, b"tar-content");
    }

    #[test]
    fn extract_tar_gz_errors_when_binary_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bytes = build_tar_gz_without_target();
        let r = extract_tar_gz(&bytes, dir.path(), "whisper-server");
        assert!(matches!(r, Err(WhisperError::Manifest(_))));
    }

    #[test]
    fn extract_archive_unknown_kind_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let r = WhisperSupervisor::extract_archive(b"", "rar", dir.path(), "whisper-server");
        match r {
            Err(WhisperError::Manifest(msg)) => {
                assert!(
                    msg.contains("unsupported archive"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!("expected Err(Manifest); got {other:?}"),
        }
    }

    #[tokio::test]
    async fn download_and_verify_succeeds_with_correct_sha256() {
        let (supervisor, _dir) = fresh_supervisor();
        let zip_bytes = build_zip_with("whisper-server", b"hello-binary");
        let expected = hex::encode(Sha256::digest(&zip_bytes));

        let server = MockServer::start().await;
        Mock::given(http_method("GET"))
            .and(http_path("/binary.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip_bytes.clone()))
            .mount(&server)
            .await;

        let url = format!("{}/binary.zip", server.uri());
        let bin = supervisor
            .download_and_verify(&url, "zip", Some(&expected), "whisper-server")
            .await
            .expect("download_and_verify");
        let out = std::fs::read(&bin).expect("read");
        assert_eq!(out, b"hello-binary");
    }

    #[tokio::test]
    async fn download_and_verify_rejects_hash_mismatch() {
        let (supervisor, _dir) = fresh_supervisor();
        let zip_bytes = build_zip_with("whisper-server", b"actual-content");
        let wrong_sha = "0".repeat(64); // 64-char zero hash — guaranteed mismatch

        let server = MockServer::start().await;
        Mock::given(http_method("GET"))
            .and(http_path("/binary.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip_bytes.clone()))
            .mount(&server)
            .await;

        let url = format!("{}/binary.zip", server.uri());
        let r = supervisor
            .download_and_verify(&url, "zip", Some(&wrong_sha), "whisper-server")
            .await;
        match r {
            Err(WhisperError::HashMismatch { expected, got }) => {
                assert_eq!(expected, wrong_sha);
                assert_eq!(got, hex::encode(Sha256::digest(&zip_bytes)));
            }
            other => panic!("expected Err(HashMismatch); got {other:?}"),
        }
    }

    #[tokio::test]
    async fn download_and_verify_rejects_missing_sha256() {
        // A manifest entry must not be downloaded without a SHA-256 to verify
        // against — executing an unverified binary is a code-execution risk.
        let (supervisor, _dir) = fresh_supervisor();
        let zip_bytes = build_zip_with("whisper-server", b"untrusted");

        let server = MockServer::start().await;
        Mock::given(http_method("GET"))
            .and(http_path("/binary.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip_bytes.clone()))
            .mount(&server)
            .await;

        let url = format!("{}/binary.zip", server.uri());
        let r = supervisor
            .download_and_verify(&url, "zip", None, "whisper-server")
            .await;
        match r {
            Err(WhisperError::Download(msg)) => {
                assert!(
                    msg.contains("sha256"),
                    "expected sha256-related message, got: {msg}"
                );
            }
            other => panic!("expected Err(Download) for missing sha256; got {other:?}"),
        }
    }

    #[test]
    fn netstat_parser_matches_only_exact_listening_port() {
        let crlf = "\r\n";
        let text = concat!(
            "\r\n\r\n Active Connections\r\n\r\n",
            "  Proto  Local Address          Foreign Address        State           PID\r\n",
            // The listener we want.
            "  TCP    0.0.0.0:8080           0.0.0.0:0              LISTENING       4242\r\n",
            // Same port on IPv6 — same PID, must parse fine.
            "  TCP    [::]:8080              [::]:0                 LISTENING       4242\r\n",
            // Substring trap: port 80 must NOT match :8080, and vice versa.
            "  TCP    127.0.0.1:80            0.0.0.0:0              LISTENING       5150\r\n",
            // Outbound connection whose REMOTE endpoint is :8080 — must be
            // excluded (this is the force-kill-innocent-process bug).
            "  TCP    192.168.1.9:53214       93.184.216.34:8080     ESTABLISHED     7300\r\n",
            // Established with LOCAL :8080 — excluded by the state filter.
            "  TCP    127.0.0.1:8080          127.0.0.1:53215        ESTABLISHED     8100\r\n",
            // TIME_WAIT rows carry no PID column (4 cols) — skipped.
            "  TCP    127.0.0.1:8080          127.0.0.1:53216        TIME_WAIT\r\n",
        );
        assert_eq!(parse_netstat_listening_pids(text, 8080), vec![4242]);
        assert_eq!(parse_netstat_listening_pids(text, 80), vec![5150]);
        assert_eq!(parse_netstat_listening_pids(text, 8081), Vec::<u32>::new());
        let _ = crlf;
    }

    #[test]
    fn silent_wav_pcm_builds_a_playable_header() {
        let wav = silent_wav_pcm(1);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        // 16 kHz mono 16-bit for one second, plus the 44-byte header.
        assert_eq!(wav.len(), 44 + 16_000 * 2);
        // PCM payload is silence.
        assert!(wav[44..].iter().all(|b| *b == 0));
        // Declared sizes line up with the actual buffer (decoders trust these).
        let riff_len = u32::from_le_bytes(wav[4..8].try_into().unwrap());
        let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap());
        assert_eq!(riff_len as usize, wav.len() - 8);
        assert_eq!(data_len as usize, wav.len() - 44);
    }

    /// First index of `needle` in `hay`, for header-terminator scanning.
    fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    /// Stub listener answering every request with a fixed status, so the probe
    /// can be exercised without a whisper binary.
    async fn stub_responder(status_line: &'static str) -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    // Read the headers, then exactly the declared body, so the
                    // write never races an in-flight upload and keep-alive
                    // does not stall the drain.
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    let mut body_start: Option<usize> = None;
                    loop {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                        if body_start.is_none() {
                            body_start = find_bytes(&buf, b"\r\n\r\n").map(|p| p + 4);
                        }
                        if let Some(start) = body_start {
                            let head = String::from_utf8_lossy(&buf[..start]).to_ascii_lowercase();
                            let len = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if buf.len() >= start + len {
                                break;
                            }
                        }
                    }
                    let body = "{}";
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn inference_probe_true_when_route_answers() {
        let port = stub_responder("200 OK").await;
        assert!(serves_inference_path(port).await);
    }

    /// whisper.cpp answers 400 for a body it cannot decode — that still proves
    /// the route exists, so the probe must not read it as "missing".
    #[tokio::test]
    async fn inference_probe_true_on_non_404_rejection() {
        let port = stub_responder("400 Bad Request").await;
        assert!(serves_inference_path(port).await);
    }

    #[tokio::test]
    async fn inference_probe_false_when_route_404s() {
        let port = stub_responder("404 Not Found").await;
        assert!(!serves_inference_path(port).await);
    }

    /// A slow-but-alive server (cold model load) must not be replaced: a
    /// timeout means the request landed and inference is grinding, so it counts
    /// as serving. Costs one real client timeout.
    #[tokio::test]
    async fn inference_probe_true_when_server_accepts_but_stalls() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            // Accept, read nothing, never answer.
            let (sock, _) = l.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            drop(sock);
        });
        assert!(serves_inference_path(port).await);
    }

    #[tokio::test]
    async fn inference_probe_false_when_nothing_listens() {
        let port = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        assert!(!serves_inference_path(port).await);
    }

    // ---------------------------------------------------------------------
    // start() itself: the reuse / replace / reclaim decision.
    //
    // These drive the real spawn path with a compiled stand-in for
    // whisper-server (see `FAKE_SERVER_C`). It parses
    // `--host/--port/--inference-path` out of argv exactly like the real
    // binary, answers `/health` and the path it was given, 404s everything
    // else, and records each launch's PID and argv to a marker file so the
    // test can prove what was spawned.
    //
    // ensure_binary() is short-circuited by writing the fake to
    // `<binary_dir>/<binary_name>` plus a matching `.whisper-manifest-version`
    // lock file, so no download happens.
    // ---------------------------------------------------------------------
    /// Minimal stand-in for whisper-server, compiled at fixture time with the
    /// system C compiler. A *native* binary is used rather than a script so
    /// the process carries the name `whisper-server` exactly as the real one
    /// does -- `reclaim_port` selects candidates with
    /// `lsof -c whisper-server`, which an interpreter does not match.
    ///
    /// It parses `--host/--port/--inference-path` out of argv like the real
    /// binary, appends `pid<TAB>argv...` to `spawns.jsonl` next to itself,
    /// then serves `GET /health` (status from `WHISPER_TEST_HEALTH`) and
    /// `POST <inference-path>` (200 + JSON), 404ing every other route.
    ///
    /// The model argument may stand for a model that is still loading: the
    /// literal `never` never serves, a positive number is a load time in
    /// milliseconds (the port is not bound until it elapses), anything else
    /// serves at once.
    #[cfg(unix)]
    pub(crate) const FAKE_SERVER_C: &str = r##"#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static const char *arg(int argc, char **argv, const char *name) {
    for (int i = 1; i < argc - 1; i++)
        if (!strcmp(argv[i], name)) return argv[i + 1];
    return NULL;
}

static void record(int argc, char **argv, const char *self) {
    char path[4096];
    snprintf(path, sizeof path, "%s", self);
    char *slash = strrchr(path, '/');
    if (slash) strcpy(slash + 1, "spawns.jsonl"); else return;
    FILE *fh = fopen(path, "a");
    if (!fh) return;
    fprintf(fh, "%d", (int)getpid());
    for (int i = 1; i < argc; i++) fprintf(fh, "\t%s", argv[i]);
    fputc('\n', fh);
    fclose(fh);
}

int main(int argc, char **argv) {
    const char *port_s = arg(argc, argv, "--port");
    const char *route = arg(argc, argv, "--inference-path");
    const char *health_s = getenv("WHISPER_TEST_HEALTH");
    const char *model = arg(argc, argv, "--model-dir");
    if (!model) model = arg(argc, argv, "-m");
    if (!route && arg(argc, argv, "--model-dir")) route = "/v1/audio/transcriptions";
    if (!port_s || !route) return 2;
    int health = health_s ? atoi(health_s) : 200;
    record(argc, argv, argv[0]);
    /* The model argument may stand for a model that is still loading:
       "never" never serves; a positive number is a load time in ms. */
    if (model && !strcmp(model, "never")) { for(;;) pause(); }
    if (model) { int ms = atoi(model); if (ms > 0) usleep(ms * 1000); }

    int srv = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1;
    setsockopt(srv, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof addr);
    addr.sin_family = AF_INET;
    addr.sin_port = htons((unsigned short)atoi(port_s));
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(srv, (struct sockaddr *)&addr, sizeof addr)) { perror("bind"); return 1; }
    if (listen(srv, 16)) return 1;

    for (;;) {
        int fd = accept(srv, NULL, NULL);
        if (fd < 0) continue;
        char buf[8192];
        size_t got = 0;
        for (;;) {
            ssize_t n = read(fd, buf + got, sizeof buf - 1 - got);
            if (n <= 0) break;
            got += (size_t)n;
            buf[got] = 0;
            if (strstr(buf, "\r\n\r\n")) break;
            if (got > sizeof buf - 2) break;
        }
        buf[got] = 0;
        int is_get = !strncmp(buf, "GET ", 4);
        char *path = buf + (is_get ? 4 : 5);
        char *space = strchr(path, ' ');
        size_t plen = space ? (size_t)(space - path) : 0;
        char route_copy[512];
        snprintf(route_copy, sizeof route_copy, "%.*s", (int)plen, path);

        int status;
        if (is_get && !strcmp(route_copy, "/health")) status = health;
        else if (!is_get && !strcmp(route_copy, route)) status = 200;
        else status = 404;

        const char *body_txt = "{\"text\":\"ok\"}";
        const char *reason = status == 200 ? "OK" : status == 404 ? "Not Found" : "OK";
        char resp[256];
        int n = snprintf(resp, sizeof resp,
            "HTTP/1.1 %d %s\r\ncontent-type: application/json\r\n"
            "content-length: %zu\r\nconnection: close\r\n\r\n%s",
            status, reason, strlen(body_txt), body_txt);
        if (write(fd, resp, (size_t)n) < 0) { /* ignore */ }
        /* Half-close, then drain whatever the client is still sending so the
         * close does not RST the response away (reqwest uploads multipart
         * bodies chunked, with no content-length to read up front). */
        shutdown(fd, SHUT_WR);
        char sink[4096];
        while (read(fd, sink, sizeof sink) > 0) { /* discard */ }
        close(fd);
    }
}
"##;

    /// A supervisor pointed at a temp dir holding the fake binary and a
    /// matching manifest-version lock, on a fresh free port.
    #[cfg(unix)]
    struct Fixture {
        sup: Arc<WhisperSupervisor>,
        _dir: tempfile::TempDir,
        bin: PathBuf,
        port: u16,
        marker: PathBuf,
    }

    /// `None` when the manifest has no entry for this platform, or when no
    /// system C compiler is available to build the fake (so this never runs
    /// on Windows).
    #[cfg(unix)]
    fn fixture() -> Option<Fixture> {
        let manifest: Manifest = serde_json::from_str(MANIFEST).expect("manifest parses");
        let entry = manifest.binaries.get(platform_key())?;
        entry.sha256.as_ref()?;
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("fake.c");
        std::fs::write(&source, FAKE_SERVER_C).expect("write fake source");
        let bin = dir.path().join(&entry.binary_name);
        let compiler = ["cc", "gcc", "clang"].into_iter().find(|cc| {
            std::process::Command::new(cc)
                .arg("--version")
                .output()
                .is_ok()
        });
        let Some(compiler) = compiler else {
            eprintln!("SKIP native STT process tests: no C compiler installed");
            return None;
        };
        let built = std::process::Command::new(compiler)
            .arg("-O0")
            .arg("-o")
            .arg(&bin)
            .arg(&source)
            .status()
            .expect("run compiler");
        if !built.success() {
            return None;
        }
        // Short-circuit ensure_binary(): stamp the manifest version and
        // SHA-256 integrity receipt for the compiled test stand-in binary.
        WhisperSupervisor::stamp_cached_binary_for_test(dir.path())
            .expect("stamp test binary receipt");
        let marker = dir.path().join("spawns.jsonl");
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("free port");
            l.local_addr().expect("local addr").port()
        };
        let sup = Arc::new(WhisperSupervisor::new(
            dir.path().to_path_buf(),
            dir.path().join("model.bin"),
            port,
        ));
        Some(Fixture {
            sup,
            _dir: dir,
            bin,
            port,
            marker,
        })
    }

    #[cfg(unix)]
    fn spawn_fake(fx: &Fixture, inference_path: &str, health: &str) -> tokio::process::Child {
        tokio::process::Command::new(&fx.bin)
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &fx.port.to_string(),
                "-m",
                "model.bin",
                "--inference-path",
                inference_path,
            ])
            .env("WHISPER_TEST_HEALTH", health)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fake server")
    }

    #[cfg(unix)]
    async fn status_of(port: u16, post: bool, path: &str) -> Option<u16> {
        let url = format!("http://127.0.0.1:{port}{path}");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .ok()?;
        let req = if post {
            let part = reqwest::multipart::Part::bytes(silent_wav_pcm(1))
                .file_name("probe.wav")
                .mime_str("audio/wav")
                .ok()?;
            client
                .post(&url)
                .multipart(reqwest::multipart::Form::new().part("file", part))
        } else {
            client.get(&url)
        };
        req.send().await.ok().map(|r| r.status().as_u16())
    }

    /// Poll (bounded) until `port` answers `path` with `want`; panic on timeout
    /// instead of sleeping a fixed amount.
    #[cfg(unix)]
    async fn wait_status(port: u16, post: bool, path: &str, want: u16) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if status_of(port, post, path).await == Some(want) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "port {port} never answered {} {path} with {want}",
                if post { "POST" } else { "GET" }
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Poll (bounded) until nothing answers `path` on `port` any more.
    #[cfg(unix)]
    async fn wait_down(port: u16, path: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while status_of(port, false, path).await.is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "port {port} still answers {path} after the supervisor stopped"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Every fake-server launch recorded so far: `pid` plus its argv.
    #[cfg(unix)]
    fn spawns(marker: &Path) -> Vec<(u32, Vec<String>)> {
        std::fs::read_to_string(marker)
            .map(|s| {
                s.lines()
                    .filter_map(|l| {
                        let mut parts = l.split('\t');
                        let pid = parts.next()?.parse::<u32>().ok()?;
                        Some((pid, parts.map(str::to_string).collect()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Health does not establish the loaded model. Replace even a healthy old listener.
    #[cfg(unix)]
    #[tokio::test]
    async fn start_replaces_even_a_healthy_listener_to_apply_the_selected_model() {
        let Some(fx) = fixture() else { return };
        let mut squatter = spawn_fake(&fx, INFERENCE_PATH, "200");
        wait_status(fx.port, false, "/health", 200).await;
        fx.sup.start().await.expect("start");
        assert!(!squatter.wait().await.unwrap().success());
        wait_status(fx.port, false, "/health", 200).await;
        assert_eq!(spawns(&fx.marker).len(), 2);
        fx.sup.stop().await;
        wait_down(fx.port, "/health").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn engines_alternate_on_one_port_reap_pids_and_refuse_foreign_listeners() {
        let Some(fx) = fixture() else { return };
        let binary = fx.sup.binary_dir.join("transcribe-server");
        std::fs::copy(
            fx.sup.binary_dir.join(fx.sup.binary_name_for_platform()),
            &binary,
        )
        .unwrap();
        let cohere = Arc::new(WhisperSupervisor::cohere(
            binary.clone(),
            std::fs::metadata(&binary).unwrap().len(),
            medical_core::net::file_sha256(&binary).unwrap(),
            PathBuf::from("/synthetic/model"),
            fx.port,
        ));
        for supervisor in [&fx.sup, &cohere, &fx.sup, &cohere] {
            supervisor.start().await.unwrap();
            wait_status(fx.port, false, "/health", 200).await;
            let pid = spawns(&fx.marker).last().unwrap().0;
            supervisor.stop().await;
            wait_down(fx.port, "/health").await;
            assert!(
                !tokio::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await
                    .unwrap()
                    .success(),
                "child must be reaped before rebinding"
            );
        }
        cohere.start().await.unwrap();
        cohere.stop().await;
        cohere.start().await.unwrap();
        wait_status(fx.port, false, "/health", 200).await;
        cohere.stop().await;
        let foreign = tokio::net::TcpListener::bind(("127.0.0.1", fx.port))
            .await
            .unwrap();
        assert!(cohere.start().await.is_err());
        drop(foreign);
        // Even a fully rewritten receipt cannot make a non-pinned executable spawn.
        let forged = Arc::new(WhisperSupervisor::cohere(
            binary,
            23_794_320,
            "3c51ad3120b8ad188157b1d802a5f72b59aea81b800922ccdf1a1b114a379c5b".into(),
            PathBuf::from("/synthetic/model"),
            fx.port,
        ));
        assert!(forged.start().await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cohere_reclaim_port_kills_stale_transcribe_server_and_escalates_sigterm_ignorer() {
        let Some(fx) = fixture() else { return };
        let binary = fx.sup.binary_dir.join("transcribe-server");
        std::fs::copy(
            fx.sup.binary_dir.join(fx.sup.binary_name_for_platform()),
            &binary,
        )
        .unwrap();
        let cohere = Arc::new(WhisperSupervisor::cohere(
            binary.clone(),
            std::fs::metadata(&binary).unwrap().len(),
            medical_core::net::file_sha256(&binary).unwrap(),
            PathBuf::from("/synthetic/model"),
            fx.port,
        ));
        assert_eq!(cohere.reclaim_process_name(), "transcribe-server");
        assert_eq!(fx.sup.reclaim_process_name(), "whisper-server");

        // 1. Spawn an unowned stale `transcribe-server` holding `fx.port`
        //    (simulating crash/update relaunch) and confirm `cohere.start()`
        //    reclaims it instead of failing with EADDRINUSE.
        let mut stale = tokio::process::Command::new(&binary)
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &fx.port.to_string(),
                "--model-dir",
                "/synthetic/model",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn stale transcribe-server");
        wait_status(fx.port, false, "/health", 200).await;

        cohere
            .start()
            .await
            .expect("Cohere supervisor must reclaim stale transcribe-server on port");
        let stale_status = tokio::time::timeout(Duration::from_secs(3), stale.wait())
            .await
            .expect("stale transcribe-server must exit")
            .expect("wait");
        assert!(!stale_status.success());
        wait_status(fx.port, false, "/health", 200).await;
        cohere.stop().await;
        wait_down(fx.port, "/health").await;

        // 2. Compile a `transcribe-server` that ignores SIGTERM and verify
        //    `reclaim_port()` escalates to SIGKILL and frees the port.
        let stub_dir = tempfile::tempdir().expect("tempdir");
        let stub_c = stub_dir.path().join("sigterm_ign.c");
        let stub_bin = stub_dir.path().join("transcribe-server");
        std::fs::write(
            &stub_c,
            r#"
#include <arpa/inet.h>
#include <netinet/in.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
int main(int argc, char **argv) {
    signal(SIGTERM, SIG_IGN);
    int port = atoi(argv[1]);
    int s = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    a.sin_port = htons((unsigned short)port);
    if (bind(s, (struct sockaddr *)&a, sizeof a)) return 1;
    if (listen(s, 4)) return 1;
    for (;;) pause();
}
"#,
        )
        .expect("write stub c");
        let cc_ok = std::process::Command::new("cc")
            .args([stub_c.to_str().unwrap(), "-o", stub_bin.to_str().unwrap()])
            .status()
            .is_ok_and(|s| s.success());
        if !cc_ok {
            return;
        }
        let mut stubborn = tokio::process::Command::new(&stub_bin)
            .arg(fx.port.to_string())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn stubborn transcribe-server");
        let bind_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::net::TcpStream::connect(("127.0.0.1", fx.port))
            .await
            .is_err()
        {
            assert!(
                tokio::time::Instant::now() < bind_deadline,
                "stubborn listener never bound"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        cohere.reclaim_port().await;
        let exit = tokio::time::timeout(Duration::from_secs(3), stubborn.wait())
            .await
            .expect("SIGKILL escalation must terminate SIGTERM-ignoring process")
            .expect("wait");
        assert!(!exit.success());
        assert!(
            tokio::net::TcpListener::bind(("127.0.0.1", fx.port))
                .await
                .is_ok(),
            "port must be bindable after SIGKILL escalation"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cohere_uses_model_dir_reaps_on_stop_and_rejects_modified_binary() {
        let Some(fx) = fixture() else { return };
        let binary = fx.sup.binary_dir.join(fx.sup.binary_name_for_platform());
        let hash = medical_core::net::file_sha256(&binary).unwrap();
        let sup = Arc::new(WhisperSupervisor::cohere(
            binary.clone(),
            std::fs::metadata(&binary).unwrap().len(),
            hash,
            PathBuf::from("/synthetic/model"),
            fx.port,
        ));
        sup.start().await.unwrap();
        wait_status(fx.port, false, "/health", 200).await;
        let recorded = spawns(&fx.marker);
        assert!(
            recorded[0]
                .1
                .windows(2)
                .any(|w| w == ["--model-dir", "/synthetic/model"])
        );
        assert!(
            !recorded[0]
                .1
                .iter()
                .any(|a| a == "--inference-path" || a == "-m")
        );
        sup.stop().await;
        wait_down(fx.port, "/health").await;
        std::fs::write(binary, b"modified").unwrap();
        assert!(sup.start().await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cohere_rechecks_native_dependency_closure_before_every_restart() {
        let Some(fx) = fixture() else { return };
        let original = fx.sup.binary_dir.join(fx.sup.binary_name_for_platform());
        let binary = fx.sup.binary_dir.join("transcribe-server");
        std::fs::copy(original, &binary).unwrap();
        let companion = fx.sup.binary_dir.join("native-companion");
        std::fs::write(&companion, b"verified").unwrap();
        let verify_path = companion.clone();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let verify_calls = calls.clone();
        let sup = Arc::new(WhisperSupervisor::cohere_verified(
            binary.clone(),
            std::fs::metadata(&binary).unwrap().len(),
            medical_core::net::file_sha256(&binary).unwrap(),
            "/synthetic/model".into(),
            fx.port,
            Some(Arc::new(move || {
                verify_calls.fetch_add(1, Ordering::SeqCst);
                std::fs::read(&verify_path).is_ok_and(|bytes| bytes == b"verified")
            })),
        ));
        sup.start().await.unwrap();
        wait_status(fx.port, false, "/health", 200).await;
        sup.stop().await;
        std::fs::write(&companion, b"tampered").unwrap();
        assert!(sup.start().await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(spawns(&fx.marker).len(), 1);
        std::fs::write(&companion, b"verified").unwrap();
        sup.start().await.unwrap();
        wait_status(fx.port, false, "/health", 200).await;
        sup.stop().await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(spawns(&fx.marker).len(), 2);
    }

    /// The defect this whole change exists for: `/health` answers but the
    /// inference path 404s. start() must replace that listener with a child
    /// spawned on the correct path.
    #[cfg(unix)]
    #[tokio::test]
    async fn start_replaces_a_listener_that_404s_the_inference_path() {
        let Some(fx) = fixture() else { return };
        let mut squatter = spawn_fake(&fx, "/inference", "200");
        wait_status(fx.port, false, "/health", 200).await;
        wait_status(fx.port, true, INFERENCE_PATH, 404).await;
        let old_pid = squatter.id().expect("squatter pid");

        fx.sup.start().await.expect("start");

        let old_status = squatter.wait().await.expect("squatter reaped");
        assert!(
            !old_status.success(),
            "the wrong-route listener must be killed, not kept"
        );
        let new_pid = fx
            .sup
            .child
            .lock()
            .await
            .as_ref()
            .and_then(Child::id)
            .expect("start() must install a replacement child");
        assert_ne!(new_pid, old_pid, "a new process must have been spawned");

        wait_status(fx.port, false, "/health", 200).await;
        wait_status(fx.port, true, INFERENCE_PATH, 200).await;

        let recorded = spawns(&fx.marker);
        assert_eq!(recorded.len(), 2, "exactly one replacement spawn expected");
        assert_eq!(recorded[0].0, old_pid, "first launch was the squatter");
        let argv = &recorded[1].1;
        assert_eq!(recorded[1].0, new_pid, "second launch was the replacement");
        assert!(
            argv.windows(2)
                .any(|w| w == ["--inference-path", INFERENCE_PATH]),
            "replacement was not pinned to {INFERENCE_PATH}: {argv:?}"
        );

        // stop() must actually take the child down, not orphan it: the
        // supervise loop owns the Child once it is running.
        fx.sup.stop().await;
        wait_down(fx.port, "/health").await;
    }

    /// Nothing healthy on the port: whatever holds it is reclaimed and a
    /// working child results.
    #[cfg(unix)]
    #[tokio::test]
    async fn start_reclaims_an_unhealthy_squatter() {
        let Some(fx) = fixture() else { return };
        // Answers 404 to everything, including /health.
        let mut squatter = spawn_fake(&fx, "/inference", "404");
        wait_status(fx.port, false, "/health", 404).await;
        let old_pid = squatter.id().expect("squatter pid");

        fx.sup.start().await.expect("start");

        let old_status = squatter.wait().await.expect("squatter reaped");
        assert!(
            !old_status.success(),
            "the unhealthy squatter must be killed"
        );
        let new_pid = fx
            .sup
            .child
            .lock()
            .await
            .as_ref()
            .and_then(Child::id)
            .expect("start() must install a child");
        assert_ne!(new_pid, old_pid);
        wait_status(fx.port, false, "/health", 200).await;
        wait_status(fx.port, true, INFERENCE_PATH, 200).await;

        fx.sup.stop().await;
        wait_down(fx.port, "/health").await;
    }

    #[cfg(unix)]
    async fn alive(pid: u32) -> bool {
        tokio::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .await
            .expect("kill -0")
            .status
            .success()
    }

    /// Poll (bounded) until the process is gone: the port closes before the
    /// aborted supervise task's child is collected, and until then the
    /// zombie still answers `kill -0`.
    #[cfg(unix)]
    async fn wait_reaped(pid: u32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while alive(pid).await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "pid {pid} was not reaped"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// An owner that is dropped without `stop()` is the last chance to reap
    /// the child: the supervise loop must not keep the supervisor alive, and
    /// the supervisor's own Drop must end that loop.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_last_owner_reaps_the_child() {
        let Some(fx) = fixture() else {
            return;
        };
        let port = fx.port;
        let marker = fx.marker.clone();
        let supervisor = Arc::clone(&fx.sup);
        supervisor.start().await.expect("start");
        wait_status(port, false, "/health", 200).await;
        let pid = spawns(&marker).last().expect("spawned").0;
        // The fixture's own handle goes, so `supervisor` is the last owner.
        // Its directory stays alive for the child.
        let Fixture {
            sup,
            _dir,
            bin: _,
            port: _,
            marker: _,
        } = fx;
        drop(sup);

        drop(supervisor);

        wait_down(port, "/health").await;
        // The child must be reaped with its last owner.
        wait_reaped(pid).await;
    }

    /// A lazily served engine never downloads on the request path, so the
    /// inventory may only promise Whisper once its binary is cached, stamped
    /// with a valid integrity receipt for the CURRENT manifest, and passes
    /// SHA-256 + non-symlink verification — the exact check `ensure_binary`
    /// and `spawn_once_at` enforce.
    ///
    /// Purely a disk question, so it runs on every platform: it lays out a
    /// binary dir itself instead of spawning the (Unix-only) fake server.
    #[test]
    fn cached_binary_requires_the_binary_and_a_current_manifest_marker() {
        let manifest: Manifest = serde_json::from_str(MANIFEST).expect("manifest parses");
        let Some(entry) = manifest.binaries.get(platform_key()) else {
            return; // no prebuilt binary on this platform: nothing can be cached
        };
        if entry.sha256.is_none() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = dir.path().join(WHISPER_VERSION_FILE);
        let receipt = dir.path().join(WHISPER_INTEGRITY_FILE);
        let binary = dir.path().join(&entry.binary_name);

        // Nothing cached yet: start() would have to download.
        assert!(
            !WhisperSupervisor::cached_binary_ready(dir.path()),
            "no binary"
        );

        std::fs::write(&binary, b"synthetic").expect("binary");
        assert!(
            !WhisperSupervisor::cached_binary_ready(dir.path()),
            "a binary not recorded against the current manifest would be replaced"
        );

        // Version marker alone without an integrity receipt must fail closed.
        std::fs::write(&lock, &manifest.version).expect("current marker");
        assert!(
            !WhisperSupervisor::cached_binary_ready(dir.path()),
            "version marker without integrity receipt must fail closed"
        );

        // Stamping the verified receipt makes the cached binary ready.
        WhisperSupervisor::stamp_cached_binary_for_test(dir.path()).expect("stamp receipt");
        assert!(
            WhisperSupervisor::cached_binary_ready(dir.path()),
            "binary + current marker + matching integrity receipt"
        );

        std::fs::write(&lock, "outdated").expect("stale marker");
        assert!(
            !WhisperSupervisor::cached_binary_ready(dir.path()),
            "a stale marker would make start() replace the binary"
        );

        std::fs::write(&lock, format!("  {}  ", manifest.version)).expect("padded marker");
        assert!(
            WhisperSupervisor::cached_binary_ready(dir.path()),
            "the marker is compared trimmed, exactly as ensure_binary reads it"
        );

        // Tampering 1 byte of the binary (same length) must fail SHA-256 verification.
        std::fs::write(&binary, b"rynthetic").expect("1-byte tampered binary");
        assert!(
            !WhisperSupervisor::cached_binary_ready(dir.path()),
            "1-byte tampered binary must fail SHA-256 verification"
        );

        // Restore valid bytes, then tamper the receipt's archive_sha256.
        std::fs::write(&binary, b"synthetic").expect("restore binary");
        assert!(WhisperSupervisor::cached_binary_ready(dir.path()));
        let mut parsed: WhisperBinaryReceipt =
            serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        parsed.archive_sha256 = "0".repeat(64);
        std::fs::write(&receipt, serde_json::to_vec(&parsed).unwrap()).unwrap();
        assert!(
            !WhisperSupervisor::cached_binary_ready(dir.path()),
            "receipt with wrong archive_sha256 must fail closed"
        );

        WhisperSupervisor::stamp_cached_binary_for_test(dir.path()).expect("re-stamp");
        std::fs::remove_file(&binary).expect("remove binary");
        assert!(
            !WhisperSupervisor::cached_binary_ready(dir.path()),
            "a missing binary would make start() download"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_and_verify_creates_0700_cache_dir_and_rejects_symlink_dir() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let parent = tempfile::tempdir().expect("tempdir");
        let cache_dir = parent.path().join("whisper-bin");
        let supervisor =
            WhisperSupervisor::new(cache_dir.clone(), parent.path().join("model.bin"), 0);

        let zip_bytes = build_zip_with("whisper-server", b"hello-binary");
        let expected = hex::encode(Sha256::digest(&zip_bytes));

        let server = MockServer::start().await;
        Mock::given(http_method("GET"))
            .and(http_path("/binary.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip_bytes.clone()))
            .mount(&server)
            .await;

        let url = format!("{}/binary.zip", server.uri());
        let bin = supervisor
            .download_and_verify(&url, "zip", Some(&expected), "whisper-server")
            .await
            .expect("download_and_verify");
        assert!(bin.is_file());

        let dir_mode = std::fs::symlink_metadata(&cache_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "whisper cache dir must be 0700");

        // Pre-existing looser 0755 dir must tighten back to 0700.
        std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = supervisor
            .download_and_verify(&url, "zip", Some(&expected), "whisper-server")
            .await
            .expect("re-download into existing dir");
        let tightened = std::fs::symlink_metadata(&cache_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            tightened, 0o700,
            "existing whisper dir must tighten to 0700"
        );

        // Symlinked cache dir must be rejected before download.
        let real_target = parent.path().join("real-target");
        std::fs::create_dir(&real_target).unwrap();
        let sym_dir = parent.path().join("sym-cache");
        symlink(&real_target, &sym_dir).unwrap();
        let sym_sup = WhisperSupervisor::new(sym_dir, parent.path().join("model.bin"), 0);
        let err = sym_sup
            .download_and_verify(&url, "zip", Some(&expected), "whisper-server")
            .await
            .expect_err("symlinked cache dir must fail closed");
        assert!(
            matches!(err, WhisperError::Io(_)),
            "expected Io error for symlinked dir, got: {err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cached_whisper_rejects_tampered_binary_and_symlinks_before_exec() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let Some(fx) = fixture() else { return };

        // 1. Valid stamped binary verifies and cache dir is 0700.
        assert!(WhisperSupervisor::cached_binary_ready(&fx.sup.binary_dir));
        let mode = std::fs::symlink_metadata(&fx.sup.binary_dir)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o700,
            "stamped whisper cache dir must be 0700"
        );

        // 2. Flip 1 byte in the cached binary (same size) -> rejected before exec.
        let original_bytes = std::fs::read(&fx.bin).unwrap();
        let mut tampered = original_bytes.clone();
        tampered[0] ^= 0x01;
        std::fs::write(&fx.bin, &tampered).unwrap();

        assert!(!WhisperSupervisor::cached_binary_ready(&fx.sup.binary_dir));
        let err = fx
            .sup
            .spawn_once_at(&fx.bin)
            .await
            .expect_err("1-byte tampered whisper-server must fail before exec");
        assert!(
            err.to_string().contains("SHA-256"),
            "expected SHA-256 verification error, got: {err}"
        );
        assert!(
            spawns(&fx.marker).is_empty(),
            "tampered binary must never be executed"
        );

        // 3. Replace binary with a symlink to a file containing the exact valid
        // bytes (matching size & SHA-256) -> still rejected before exec.
        let decoy_dir = tempfile::tempdir().unwrap();
        let decoy_bin = decoy_dir.path().join("real-whisper");
        std::fs::write(&decoy_bin, &original_bytes).unwrap();
        std::fs::remove_file(&fx.bin).unwrap();
        symlink(&decoy_bin, &fx.bin).unwrap();

        assert!(!WhisperSupervisor::cached_binary_ready(&fx.sup.binary_dir));
        let err = fx
            .sup
            .spawn_once_at(&fx.bin)
            .await
            .expect_err("symlinked whisper-server must fail before exec");
        assert!(
            err.to_string().contains("symlink"),
            "expected symlink error, got: {err}"
        );
        assert!(
            spawns(&fx.marker).is_empty(),
            "symlinked binary must never be executed"
        );

        // 4. Restore valid binary, then verify a symlinked cache directory is
        // rejected by cached_binary_ready, ensure_binary, and spawn_once_at.
        std::fs::remove_file(&fx.bin).unwrap();
        std::fs::write(&fx.bin, &original_bytes).unwrap();
        assert!(WhisperSupervisor::cached_binary_ready(&fx.sup.binary_dir));

        let sym_parent = tempfile::tempdir().unwrap();
        let sym_cache = sym_parent.path().join("linked-bin-dir");
        symlink(&fx.sup.binary_dir, &sym_cache).unwrap();

        assert!(!WhisperSupervisor::cached_binary_ready(&sym_cache));
        let sym_sup = WhisperSupervisor::new(
            sym_cache.clone(),
            sym_parent.path().join("model.bin"),
            fx.port,
        );
        assert!(
            sym_sup.ensure_binary().await.is_err(),
            "ensure_binary must fail closed on symlinked cache dir"
        );
        assert!(
            sym_sup
                .spawn_once_at(&sym_cache.join(sym_sup.binary_name_for_platform()))
                .await
                .is_err(),
            "spawn_once_at must fail closed on symlinked cache dir"
        );
    }

    fn test_manifest_for_current_platform(
        url: String,
        archive_sha256: String,
        binary_sha256: Option<String>,
        binary_name: &str,
    ) -> Manifest {
        let mut binaries = std::collections::HashMap::new();
        binaries.insert(
            platform_key().to_string(),
            BinaryEntry {
                url: Some(url),
                sha256: Some(archive_sha256),
                binary_sha256,
                archive: Some("zip".to_string()),
                binary_name: binary_name.to_string(),
            },
        );
        Manifest {
            version: "v-test-upgrade-1".to_string(),
            binaries,
        }
    }

    /// Regression test (#85.2): `ensure_binary` must stage download + SHA-256
    /// verification BEFORE touching any prior cached binary so offline or
    /// transient-network hosts never lose a working cached binary.
    #[tokio::test]
    async fn ensure_binary_stages_download_and_preserves_prior_binary_on_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary_name = if cfg!(windows) {
            "whisper-server.exe"
        } else {
            "whisper-server"
        };
        let prior_bin = dir.path().join(binary_name);
        let prior_ver = dir.path().join(WHISPER_VERSION_FILE);
        std::fs::write(&prior_bin, b"existing-working-binary").expect("write prior binary");
        std::fs::write(&prior_ver, "v-test-upgrade-1").expect("write prior version");

        let new_bytes = b"fresh-verified-binary";
        let zip_bytes = build_zip_with(binary_name, new_bytes);
        let archive_sha = hex::encode(Sha256::digest(&zip_bytes));
        let new_bin_sha = hex::encode(Sha256::digest(new_bytes));

        let server = MockServer::start().await;
        // 1. Transient server 503 failure must NOT wipe the prior binary or marker.
        Mock::given(http_method("GET"))
            .and(http_path("/fail.zip"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let fail_manifest = test_manifest_for_current_platform(
            format!("{}/fail.zip", server.uri()),
            archive_sha.clone(),
            None,
            binary_name,
        );
        let sup = WhisperSupervisor::new(dir.path().to_path_buf(), dir.path().join("m.bin"), 0);
        assert!(
            sup.ensure_binary_with_manifest(&fail_manifest)
                .await
                .is_err(),
            "503 download must fail"
        );
        assert_eq!(
            std::fs::read(&prior_bin).expect("prior binary preserved"),
            b"existing-working-binary",
            "offline / transient download failure must never delete prior cached binary"
        );
        assert_eq!(
            std::fs::read_to_string(&prior_ver).expect("prior version preserved"),
            "v-test-upgrade-1",
            "offline / transient download failure must never delete prior version marker"
        );

        // 2. Archive SHA-256 OK, but pinned binary_sha256 mismatch must fail AND
        // preserve the prior binary (cleaning up staging dir).
        Mock::given(http_method("GET"))
            .and(http_path("/ok.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip_bytes.clone()))
            .mount(&server)
            .await;
        let bad_bin_pin_manifest = test_manifest_for_current_platform(
            format!("{}/ok.zip", server.uri()),
            archive_sha.clone(),
            Some("0".repeat(64)),
            binary_name,
        );
        assert!(matches!(
            sup.ensure_binary_with_manifest(&bad_bin_pin_manifest).await,
            Err(WhisperError::HashMismatch { .. })
        ));
        assert_eq!(
            std::fs::read(&prior_bin).expect("prior binary preserved on pin mismatch"),
            b"existing-working-binary"
        );

        // 3. Valid download + matching archive SHA-256 + matching binary_sha256
        // atomically replaces the binary, stamps receipt, and cleans up staging.
        let ok_manifest = test_manifest_for_current_platform(
            format!("{}/ok.zip", server.uri()),
            archive_sha,
            Some(new_bin_sha),
            binary_name,
        );
        let installed = sup
            .ensure_binary_with_manifest(&ok_manifest)
            .await
            .expect("staged install should succeed");
        assert_eq!(installed, prior_bin);
        assert_eq!(std::fs::read(&prior_bin).unwrap(), new_bytes);
        assert!(verify_cached_whisper_binary_with_manifest(dir.path(), &ok_manifest).is_ok());
        // No leftover `.staging-*` directories.
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().starts_with(".staging-"),
                "staging dir leaked: {name:?}"
            );
        }
    }

    /// Regression test (#85.2): legacy pre-integrity installs (`whisper-server`
    /// and current `.whisper-manifest-version`, no `.whisper-binary-integrity.json`)
    /// migrate offline when `binary_sha256` is pinned, request online staged
    /// re-verification when unpinned, and ALWAYS fail closed on tampered
    /// binaries, corrupt receipts, or symlinks.
    #[test]
    fn legacy_cached_binary_migration_handles_pin_tamper_and_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary_name = if cfg!(windows) {
            "whisper-server.exe"
        } else {
            "whisper-server"
        };
        let bin_path = dir.path().join(binary_name);
        let ver_path = dir.path().join(WHISPER_VERSION_FILE);
        let receipt_path = dir.path().join(WHISPER_INTEGRITY_FILE);

        let body = b"legacy-installed-whisper-server";
        let body_sha = hex::encode(Sha256::digest(body));
        let archive_sha = "a".repeat(64);
        std::fs::write(&bin_path, body).unwrap();
        std::fs::write(&ver_path, "v-test-upgrade-1").unwrap();

        // 1. Without binary_sha256 pin -> NeedsOnlineReverify (never stamps blind).
        let unpinned = test_manifest_for_current_platform(
            "http://127.0.0.1:1/unused.zip".into(),
            archive_sha.clone(),
            None,
            binary_name,
        );
        assert_eq!(
            inspect_or_migrate_cached_binary_with_manifest(dir.path(), &unpinned),
            LegacyCacheStatus::NeedsOnlineReverify
        );
        assert!(!receipt_path.exists());

        // 2. With WRONG binary_sha256 pin (tampered legacy binary) -> NotReady.
        let wrong_pin = test_manifest_for_current_platform(
            "http://127.0.0.1:1/unused.zip".into(),
            archive_sha.clone(),
            Some("f".repeat(64)),
            binary_name,
        );
        assert_eq!(
            inspect_or_migrate_cached_binary_with_manifest(dir.path(), &wrong_pin),
            LegacyCacheStatus::NotReady
        );
        assert!(!receipt_path.exists());

        // 3. Symlinked legacy binary (even pointing to exact matching bytes!) -> NotReady.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let decoy_dir = tempfile::tempdir().unwrap();
            let decoy = decoy_dir.path().join("real-bin");
            std::fs::write(&decoy, body).unwrap();
            let sym_cache = tempfile::tempdir().unwrap();
            std::fs::write(
                sym_cache.path().join(WHISPER_VERSION_FILE),
                "v-test-upgrade-1",
            )
            .unwrap();
            symlink(&decoy, sym_cache.path().join(binary_name)).unwrap();

            let pinned = test_manifest_for_current_platform(
                "http://127.0.0.1:1/unused.zip".into(),
                archive_sha.clone(),
                Some(body_sha.clone()),
                binary_name,
            );
            assert_eq!(
                inspect_or_migrate_cached_binary_with_manifest(sym_cache.path(), &pinned),
                LegacyCacheStatus::NotReady,
                "symlinked legacy binary must fail closed"
            );
        }

        // 4. Corrupt existing receipt -> NotReady (never treated as legacy install).
        std::fs::write(&receipt_path, b"{corrupt").unwrap();
        let pinned = test_manifest_for_current_platform(
            "http://127.0.0.1:1/unused.zip".into(),
            archive_sha,
            Some(body_sha),
            binary_name,
        );
        assert_eq!(
            inspect_or_migrate_cached_binary_with_manifest(dir.path(), &pinned),
            LegacyCacheStatus::NotReady,
            "corrupt receipt must fail closed, never migrate"
        );
        std::fs::remove_file(&receipt_path).unwrap();

        // 5. Matching binary_sha256 pin -> MigratedOffline, stamps receipt, then Ready.
        assert_eq!(
            inspect_or_migrate_cached_binary_with_manifest(dir.path(), &pinned),
            LegacyCacheStatus::MigratedOffline(bin_path.clone())
        );
        assert!(receipt_path.is_file());
        assert_eq!(
            inspect_or_migrate_cached_binary_with_manifest(dir.path(), &pinned),
            LegacyCacheStatus::Ready(bin_path)
        );
    }
}
