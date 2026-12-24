//! Scanned-PDF rasterization via runtime-fetched, SHA-256-verified pdfium.
//!
//! Private cache directory (`0700`) and atomic receipt/stamp writes (`0600`)
//! delegate to `medical_security::secure_fs`. Rendered page images live strictly
//! in RAM — never written to disk — and per-page dimensions are clamped to
//! [`MAX_PDF_RENDER_DIM`] and [`MAX_PDF_RENDER_PIXELS`] to prevent single-page
//! OOM crashes on malformed or wide-format PDF MediaBoxes.

use std::future::Future;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};

use pdfium_render::prelude::{PdfRenderConfig, Pdfium};

/// Render DPI for scanned-PDF rasterization. 150 is a standard OCR DPI — high
/// enough for the vision model to read text, low enough to bound image size
/// (and thus token cost per page).
pub(super) const PDF_OCR_DPI: u32 = 150;

/// Maximum rendered pixel dimension on either axis for a single PDF page.
/// Bounds memory against oversized or malformed MediaBoxes (e.g. 200×200 in).
pub(super) const MAX_PDF_RENDER_DIM: i32 = 4096;

/// Maximum total pixel area for a single rendered PDF page (~12 MP ≈ 48 MiB RGBA),
/// strictly below `MAX_PDF_RENDER_DIM²` (~16.8 MP) so square wide-format pages
/// are capped by pixel budget while tall/wide strips can still reach 4096 px.
pub(super) const MAX_PDF_RENDER_PIXELS: u64 = 12_000_000;

/// Message shown when a scanned PDF is detected but the pdfium renderer isn't
/// available (it couldn't be downloaded or loaded). The library is fetched into
/// the app data dir on first use; if that fails (offline, etc.) this message
/// tells the user how to recover.
pub(super) const PDFIUM_UNAVAILABLE_MSG: &str = "[Scanned PDF detected (no text layer), but the PDF renderer (pdfium) \
     could not be downloaded or loaded. Check your internet connection and try \
     again; if it persists, check the logs.]";

/// Pinned `bblanchon/pdfium-binaries` release tag. The pdfium library is
/// downloaded from this GitHub release into the app data dir on first scanned-PDF
/// OCR (mirroring how whisper models are fetched). Pinned for reproducibility.
const PDFIUM_BIN_VERSION: &str = "chromium/7999";

/// Map the compile target to a `(archive_asset, archive_member, lib_filename)`
/// triple for the bblanchon/pdfium-binaries release. `lib_filename` is the
/// platform-default name that `Pdfium::pdfium_platform_library_name_at_path`
/// looks for at bind time.
pub(super) fn pdfium_target() -> (&'static str, &'static str, &'static str) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        (
            "pdfium-mac-arm64.tgz",
            "lib/libpdfium.dylib",
            "libpdfium.dylib",
        )
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        (
            "pdfium-mac-x64.tgz",
            "lib/libpdfium.dylib",
            "libpdfium.dylib",
        )
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        ("pdfium-linux-x64.tgz", "lib/libpdfium.so", "libpdfium.so")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        ("pdfium-win-x64.tgz", "bin/pdfium.dll", "pdfium.dll")
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    {
        ("", "", "")
    }
}

/// Pinned SHA-256 digests of the `bblanchon/pdfium-binaries` release assets
/// (`.tgz` archives) for [`PDFIUM_BIN_VERSION`]. The pdfium library is dlopen'd
/// — a compromised mirror or MITM on this download would execute arbitrary code
/// — so the archive digest is mandatory, exactly like the whisper-server binary
/// in `medical-sharing`. Regenerate when bumping `PDFIUM_BIN_VERSION`:
/// `curl -sL <release-url>/<asset>.tgz | shasum -a 256`.
const PDFIUM_SHA256: &[(&str, &str)] = &[
    (
        "pdfium-mac-arm64.tgz",
        "e214ee33f22b2204daa765a545aee1e425d88448e6154dac95c6a06206b7437f",
    ),
    (
        "pdfium-mac-x64.tgz",
        "4b924d948d2ec4863435d375a94541b4003c59f8adc28cc5e4236b0ab81a355d",
    ),
    (
        "pdfium-linux-x64.tgz",
        "c3af580f9df0fef9545b44115bc5ea440f286956b5f231df69fb373b8efc4f69",
    ),
    (
        "pdfium-win-x64.tgz",
        "55329d5cb5de8a379a2fc563106492d7f385a1f795d18970922c71f708f9fbb4",
    ),
];

/// Optional compiled-in SHA-256 digests of the extracted (final on-disk)
/// pdfium library for [`PDFIUM_BIN_VERSION`].
const PDFIUM_LIB_SHA256: &[(&str, &str)] = &[];

pub(super) const PDFIUM_VERSION_FILE: &str = ".version";
pub(super) const PDFIUM_INTEGRITY_FILE: &str = ".integrity.json";
const MAX_PDFIUM_RECEIPT_BYTES: u64 = 16 * 1024;
/// Upper bound on an extracted pdfium shared library (guards against gzip/tar bombs).
const MAX_PDFIUM_LIB_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct PdfiumIntegrityReceipt {
    pub(super) version: String,
    pub(super) asset: String,
    pub(super) archive_sha256: String,
    pub(super) lib_name: String,
    pub(super) size: u64,
    pub(super) sha256: String,
}

/// The pinned archive digest for `asset`, if this build's platform asset has one.
/// `ensure_pdfium_available` refuses to download without it.
pub(super) fn pdfium_sha256(asset: &str) -> Option<&'static str> {
    PDFIUM_SHA256
        .iter()
        .find(|(name, _)| *name == asset)
        .map(|(_, hash)| *hash)
}

/// Optional compiled-in extracted-library digest for `asset`.
fn pdfium_lib_sha256(asset: &str) -> Option<&'static str> {
    PDFIUM_LIB_SHA256
        .iter()
        .find(|(name, _)| *name == asset)
        .map(|(_, hash)| *hash)
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Ensure `dir` exists as a real (non-symlink) directory with `0700`
/// permissions on Unix, delegating to `medical_security::secure_fs`.
pub(super) fn ensure_private_pdfium_dir(dir: &Path) -> std::io::Result<()> {
    medical_security::secure_fs::ensure_private_dir(dir)
}

/// Read a small regular (non-symlink) file bounded to `max_bytes`, opening with
/// `O_NOFOLLOW` via `medical_security::secure_fs::open_readonly_nofollow`.
fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let file = medical_security::secure_fs::open_readonly_nofollow(path)?;
    let meta = file.metadata()?;
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "metadata file exceeds size bound",
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    let mut limited = file.take(max_bytes + 1);
    limited.read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "metadata file exceeded size bound while reading",
        ));
    }
    Ok(buf)
}

/// Atomically write a private (`0600` on Unix) file inside `dir`, delegating to
/// `medical_security::secure_fs::atomic_write_private`.
fn write_private_file_atomic(dir: &Path, file_name: &str, content: &[u8]) -> std::io::Result<()> {
    medical_security::secure_fs::atomic_write_private(&dir.join(file_name), content)
}

/// Remove a staging directory on drop unless already cleaned up.
struct RemoveDirOnDrop(PathBuf);
impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Verify a cached pdfium directory before reuse or `dlopen`.
pub(super) fn verify_pdfium_dir(pdfium_dir: &Path) -> Result<PathBuf, String> {
    let dir_meta = std::fs::symlink_metadata(pdfium_dir)
        .map_err(|e| format!("pdfium cache dir unavailable: {e}"))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err("refusing symlinked or non-directory pdfium cache".into());
    }

    let (asset, _member, lib_name) = pdfium_target();
    let expected_archive_sha256 = pdfium_sha256(asset).ok_or_else(|| {
        format!("no pinned archive SHA-256 for pdfium asset {asset} at {PDFIUM_BIN_VERSION}")
    })?;

    let version_bytes = read_regular_file_bounded(&pdfium_dir.join(PDFIUM_VERSION_FILE), 256)
        .map_err(|e| format!("pdfium version stamp invalid: {e}"))?;
    let version = std::str::from_utf8(&version_bytes)
        .map_err(|_| "pdfium version stamp is not UTF-8".to_string())?;
    if version.trim() != PDFIUM_BIN_VERSION {
        return Err("pdfium version stamp mismatch".into());
    }

    let receipt_bytes = read_regular_file_bounded(
        &pdfium_dir.join(PDFIUM_INTEGRITY_FILE),
        MAX_PDFIUM_RECEIPT_BYTES,
    )
    .map_err(|e| format!("pdfium integrity receipt missing or invalid: {e}"))?;
    let receipt: PdfiumIntegrityReceipt = serde_json::from_slice(&receipt_bytes)
        .map_err(|e| format!("pdfium integrity receipt malformed: {e}"))?;

    if receipt.version != PDFIUM_BIN_VERSION
        || receipt.asset != asset
        || receipt.archive_sha256 != expected_archive_sha256
        || receipt.lib_name != lib_name
        || receipt.size == 0
        || !is_valid_sha256_hex(&receipt.sha256)
    {
        return Err("pdfium integrity receipt failed metadata validation".into());
    }
    if let Some(pinned_lib_sha) = pdfium_lib_sha256(asset)
        && receipt.sha256 != pinned_lib_sha
    {
        return Err("pdfium integrity receipt does not match compiled library SHA-256".into());
    }

    let lib_path = pdfium_dir.join(lib_name);
    let lib_meta = std::fs::symlink_metadata(&lib_path)
        .map_err(|e| format!("pdfium library unavailable: {e}"))?;
    if lib_meta.file_type().is_symlink() || !lib_meta.file_type().is_file() {
        return Err("refusing symlinked or non-regular pdfium library".into());
    }
    if !medical_core::net::verified_file(&lib_path, receipt.size, &receipt.sha256) {
        return Err("pdfium library failed SHA-256 integrity verification".into());
    }

    Ok(lib_path)
}

/// Extract `member` from verified in-memory `.tgz` bytes into a private
/// staging subdir, optionally ad-hoc sign on macOS, atomically install into
/// `pdfium_dir`, and record the verified `.integrity.json` + `.version` stamps.
pub(super) fn install_pdfium_from_tgz_bytes(
    pdfium_dir: &Path,
    tgz_bytes: &[u8],
    asset: &str,
    member: &str,
    lib_name: &str,
    archive_sha256: &str,
    run_codesign: bool,
) -> Result<PathBuf, String> {
    ensure_private_pdfium_dir(pdfium_dir).map_err(|e| format!("create pdfium dir: {e}"))?;

    let staging_dir = pdfium_dir.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&staging_dir)
                .map_err(|e| format!("create pdfium staging dir: {e}"))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir(&staging_dir)
                .map_err(|e| format!("create pdfium staging dir: {e}"))?;
        }
    }
    let _staging_guard = RemoveDirOnDrop(staging_dir.clone());

    let staged_lib = staging_dir.join(lib_name);
    extract_member_from_bytes(tgz_bytes, member, &staged_lib)
        .map_err(|e| format!("extract {member}: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged_lib, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod pdfium lib: {e}"))?;
    }

    #[cfg(target_os = "macos")]
    if run_codesign {
        ad_hoc_sign(&staged_lib)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged_lib, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("re-chmod signed pdfium lib: {e}"))?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = run_codesign;

    let staged_meta = std::fs::symlink_metadata(&staged_lib)
        .map_err(|e| format!("stat staged pdfium lib: {e}"))?;
    if !staged_meta.file_type().is_file() || staged_meta.len() == 0 {
        return Err("extracted pdfium library is empty or non-regular".into());
    }
    let size = staged_meta.len();
    let sha256 = medical_core::net::file_sha256(&staged_lib)
        .map_err(|e| format!("hash staged pdfium lib: {e}"))?;

    if let Some(pinned_lib_sha) = pdfium_lib_sha256(asset)
        && sha256 != pinned_lib_sha
    {
        return Err("extracted pdfium library SHA-256 does not match compiled pin".into());
    }

    let lib_path = pdfium_dir.join(lib_name);
    let version_path = pdfium_dir.join(PDFIUM_VERSION_FILE);
    let receipt_path = pdfium_dir.join(PDFIUM_INTEGRITY_FILE);

    let _ = std::fs::remove_file(&version_path);
    let _ = std::fs::remove_file(&receipt_path);
    let _ = std::fs::remove_file(&lib_path);

    std::fs::rename(&staged_lib, &lib_path).map_err(|e| format!("install pdfium lib: {e}"))?;

    let receipt = PdfiumIntegrityReceipt {
        version: PDFIUM_BIN_VERSION.to_string(),
        asset: asset.to_string(),
        archive_sha256: archive_sha256.to_string(),
        lib_name: lib_name.to_string(),
        size,
        sha256,
    };
    let receipt_bytes = serde_json::to_vec(&receipt)
        .map_err(|e| format!("serialize pdfium integrity receipt: {e}"))?;
    write_private_file_atomic(pdfium_dir, PDFIUM_INTEGRITY_FILE, &receipt_bytes)
        .map_err(|e| format!("write pdfium integrity receipt: {e}"))?;
    write_private_file_atomic(
        pdfium_dir,
        PDFIUM_VERSION_FILE,
        PDFIUM_BIN_VERSION.as_bytes(),
    )
    .map_err(|e| format!("stamp version: {e}"))?;

    verify_pdfium_dir(pdfium_dir)?;
    Ok(pdfium_dir.to_path_buf())
}

/// Serializes the pdfium download/extract/bind path.
static PDFIUM_ENSURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn check_cached_pdfium_verified_blocking(
    data_dir: &Path,
    prepare_dir_on_miss: bool,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let pdfium_dir = data_dir.join("pdfium");
    if let Ok(meta) = std::fs::symlink_metadata(&pdfium_dir)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err("refusing symlinked or non-directory pdfium cache".into());
    }

    if let Ok(verified_lib_path) = verify_pdfium_dir(&pdfium_dir) {
        ensure_private_pdfium_dir(&pdfium_dir).map_err(|e| format!("tighten pdfium dir: {e}"))?;
        return Ok(Some((pdfium_dir, verified_lib_path)));
    }

    if prepare_dir_on_miss {
        ensure_private_pdfium_dir(&pdfium_dir).map_err(|e| format!("create pdfium dir: {e}"))?;
    }
    Ok(None)
}

async fn ensure_pdfium_available_verified_locked(
    data_dir: &Path,
    _guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<(PathBuf, PathBuf), String> {
    let data_dir_locked = data_dir.to_path_buf();
    if let Some(hit) = tokio::task::spawn_blocking(move || {
        check_cached_pdfium_verified_blocking(&data_dir_locked, true)
    })
    .await
    .map_err(|e| format!("pdfium cache check task failed: {e}"))??
    {
        return Ok(hit);
    }

    let (asset, member, lib_name) = pdfium_target();

    let expected = pdfium_sha256(asset).ok_or_else(|| {
        format!("no pinned SHA-256 for pdfium asset {asset} at {PDFIUM_BIN_VERSION}; refusing unverified download")
    })?;
    let url = format!(
        "https://github.com/bblanchon/pdfium-binaries/releases/download/{PDFIUM_BIN_VERSION}/{asset}"
    );
    tracing::info!(
        version = PDFIUM_BIN_VERSION,
        asset,
        "downloading pdfium for scanned-PDF OCR"
    );
    let bytes = medical_core::net::download_bytes(&url, Some(expected))
        .await
        .map_err(|e| format!("download pdfium: {e}"))?;

    let pdfium_dir = data_dir.join("pdfium");
    let (bin_dir, verified_lib_path) =
        tokio::task::spawn_blocking(move || -> Result<(PathBuf, PathBuf), String> {
            let dir = install_pdfium_from_tgz_bytes(
                &pdfium_dir,
                &bytes,
                asset,
                member,
                lib_name,
                expected,
                true,
            )?;
            let lib_path = dir.join(lib_name);
            Ok((dir, lib_path))
        })
        .await
        .map_err(|e| format!("pdfium extract task failed: {e}"))??;
    tracing::info!(version = PDFIUM_BIN_VERSION, "pdfium ready");
    Ok((bin_dir, verified_lib_path))
}

async fn ensure_pdfium_available_verified(data_dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let data_dir_fast = data_dir.to_path_buf();
    if let Some(hit) = tokio::task::spawn_blocking(move || {
        check_cached_pdfium_verified_blocking(&data_dir_fast, false)
    })
    .await
    .map_err(|e| format!("pdfium cache check task failed: {e}"))??
    {
        return Ok(hit);
    }

    let guard = PDFIUM_ENSURE_LOCK.lock().await;
    ensure_pdfium_available_verified_locked(data_dir, &guard).await
}

/// Ensure the pdfium library is present and integrity-verified in
/// `{data_dir}/pdfium/` (`0700` on Unix), downloading + extracting it (and
/// ad-hoc signing on macOS) if missing, stale, or tampered.
pub async fn ensure_pdfium_available(data_dir: &Path) -> Result<PathBuf, String> {
    let (dir, _) = ensure_pdfium_available_verified(data_dir).await?;
    Ok(dir)
}

/// The pdfium dir, if the cache directory, stamps, and library all pass
/// non-symlink + SHA-256 integrity verification for [`PDFIUM_BIN_VERSION`].
#[cfg(test)]
pub(super) fn cached_pdfium_dir(data_dir: &Path) -> Option<PathBuf> {
    let pdfium_dir = data_dir.join("pdfium");
    verify_pdfium_dir(&pdfium_dir).ok().map(|_| pdfium_dir)
}

/// Idempotently ensure pdfium is downloaded (if needed), verified, and bound.
///
/// Holds [`PDFIUM_ENSURE_LOCK`] across the entire ensure + bind + error-cleanup
/// sequence so concurrent callers can never race into `bind_to_library`, hit
/// `PdfiumLibraryBindingsAlreadyInitialized`, and delete valid cache receipts.
pub async fn ensure_pdfium_initialized(data_dir: &Path) -> Result<(), String> {
    if PDFIUM.get().is_some() {
        return Ok(());
    }
    let guard = PDFIUM_ENSURE_LOCK.lock().await;
    if PDFIUM.get().is_some() {
        return Ok(());
    }
    let (lib_dir, verified_lib_path) =
        ensure_pdfium_available_verified_locked(data_dir, &guard).await?;
    let res = tokio::task::spawn_blocking(move || {
        if let Err(e) = bind_verified_pdfium(&lib_dir, &verified_lib_path) {
            let _ = std::fs::remove_file(lib_dir.join(PDFIUM_VERSION_FILE));
            let _ = std::fs::remove_file(lib_dir.join(PDFIUM_INTEGRITY_FILE));
            Err(e)
        } else {
            Ok(())
        }
    })
    .await
    .map_err(|e| format!("pdfium init task failed: {e}"))?;
    drop(guard);
    res
}

/// Extract a single `member` from in-memory `.tgz` bytes to a new file `dest`.
fn extract_member_from_bytes(tgz_bytes: &[u8], member: &str, dest: &Path) -> std::io::Result<()> {
    use flate2::read::GzDecoder;

    let gz = GzDecoder::new(Cursor::new(tgz_bytes));
    let mut archive = tar::Archive::new(gz);
    for entry in archive.entries()? {
        let entry = entry?;
        if entry.path()?.to_str() == Some(member) {
            if !entry.header().entry_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("archive member {member} is not a regular file"),
                ));
            }
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o700);
            }
            let mut dest_file = opts.open(dest)?;
            let mut limited = entry.take(MAX_PDFIUM_LIB_BYTES + 1);
            let copied = std::io::copy(&mut limited, &mut dest_file)?;
            if copied > MAX_PDFIUM_LIB_BYTES {
                drop(dest_file);
                let _ = std::fs::remove_file(dest);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("archive member {member} exceeds extraction size cap"),
                ));
            }
            dest_file.sync_all()?;
            return Ok(());
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("member {member} not found in archive"),
    ))
}

#[cfg(target_os = "macos")]
fn ad_hoc_sign(lib: &Path) -> Result<(), String> {
    let _ = std::process::Command::new("xattr")
        .args(["-cr"])
        .arg(lib)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let status = std::process::Command::new("codesign")
        .args(["--force", "--options", "runtime", "--sign", "-"])
        .arg(lib)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("run codesign: {e}"))?;
    if !status.success() {
        return Err(format!("codesign ad-hoc failed (exit {:?})", status.code()));
    }
    Ok(())
}

/// The pdfium renderer, bound once via [`ensure_pdfium_initialized`] /
/// [`init_pdfium`]. Guarded by a `Mutex` because pdfium is not safe for
/// concurrent calls from multiple threads.
static PDFIUM: OnceLock<Mutex<Pdfium>> = OnceLock::new();

/// Serializes synchronous `dlopen` / `PDFIUM.set` across `init_pdfium` and
/// `ensure_pdfium_initialized`.
static PDFIUM_BIND_LOCK: Mutex<()> = Mutex::new(());

fn bind_verified_pdfium(lib_dir: &Path, verified_lib_path: &Path) -> Result<(), String> {
    if PDFIUM.get().is_some() {
        return Ok(());
    }
    let _bind_guard = PDFIUM_BIND_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if PDFIUM.get().is_some() {
        return Ok(());
    }
    let lib_path = Pdfium::pdfium_platform_library_name_at_path(lib_dir);
    if lib_path != verified_lib_path {
        return Err("pdfium library path mismatch against verified binary".into());
    }
    let bindings =
        Pdfium::bind_to_library(lib_path).map_err(|e| format!("pdfium bind_to_library: {e}"))?;
    let _ = PDFIUM.set(Mutex::new(Pdfium::new(bindings)));
    Ok(())
}

/// Bind pdfium from a directory containing the verified platform library.
/// Idempotent. Enforces non-symlink + SHA-256 verification before `dlopen`.
pub fn init_pdfium(lib_dir: &Path) -> Result<(), String> {
    if PDFIUM.get().is_some() {
        return Ok(());
    }
    let verified_lib_path = verify_pdfium_dir(lib_dir)?;
    bind_verified_pdfium(lib_dir, &verified_lib_path)
}

/// Compute bounded `(target_width, target_height)` pixels for a PDF page of
/// `(width_pt, height_pt)` points at `dpi`, clamping each axis to
/// [`MAX_PDF_RENDER_DIM`] and total area to [`MAX_PDF_RENDER_PIXELS`].
pub(super) fn compute_bounded_pdf_render_dims(
    width_pt: f32,
    height_pt: f32,
    dpi: u32,
) -> (i32, i32) {
    let scale = f64::from(dpi) / 72.0;
    let raw_w = if width_pt.is_finite() && width_pt > 0.0 {
        f64::from(width_pt) * scale
    } else {
        1.0
    };
    let raw_h = if height_pt.is_finite() && height_pt > 0.0 {
        f64::from(height_pt) * scale
    } else {
        1.0
    };

    let max_axis = f64::from(MAX_PDF_RENDER_DIM);
    let mut factor = 1.0_f64;
    if raw_w > max_axis {
        factor = factor.min(max_axis / raw_w);
    }
    if raw_h > max_axis {
        factor = factor.min(max_axis / raw_h);
    }
    let scaled_area = (raw_w * factor) * (raw_h * factor);
    let max_area = MAX_PDF_RENDER_PIXELS as f64;
    if scaled_area > max_area {
        factor *= (max_area / scaled_area).sqrt();
    }

    let target_w = (raw_w * factor).round().clamp(1.0, max_axis) as i32;
    let target_h = (raw_h * factor).round().clamp(1.0, max_axis) as i32;
    (target_w, target_h)
}

/// Abstract page-by-page PDF renderer (implemented by [`PdfiumRenderer`] in
/// production and mock renderers in unit tests).
pub(super) trait PdfPageRenderer: Send + Sync {
    /// Lazily initialize the underlying renderer (e.g., download/verify/bind
    /// pdfium) ONLY when a PDF actually has sparse/scanned pages needing
    /// rasterization. Digital-only PDFs never invoke this hook.
    fn ensure_ready(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    /// Return the PDF's total page count from already-read in-memory PDF bytes,
    /// or `Err(user_facing_reason)` if unavailable or unparseable.
    fn page_count(&self, pdf_bytes: &[u8]) -> Result<usize, String>;

    /// Render a single 1-based page number from in-memory PDF bytes to
    /// in-memory PNG bytes. Returns `Ok(None)` if `page_num` is out of range.
    fn render_page(&self, pdf_bytes: &[u8], page_num: usize) -> Result<Option<Vec<u8>>, String>;
}

/// Production lazy page-by-page renderer backed by the bundled/runtime-fetched
/// pdfium library. Operates on shared in-memory `pdf_bytes` (read once per PDF),
/// acquires the global `PDFIUM` lock only for the duration of one page's
/// rasterization (dropping both `PdfDocument` and the lock BEFORE PNG encoding
/// and never across network OCR calls), and never writes rendered pixels to disk.
pub(super) struct PdfiumRenderer {
    data_dir: Option<PathBuf>,
}

impl PdfiumRenderer {
    pub(super) fn new(data_dir: Option<PathBuf>) -> Self {
        Self { data_dir }
    }
}

impl PdfPageRenderer for PdfiumRenderer {
    fn ensure_ready(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            if PDFIUM.get().is_some() {
                return Ok(());
            }
            if let Some(dir) = &self.data_dir
                && ensure_pdfium_initialized(dir).await.is_err()
            {
                tracing::warn!(
                    error_kind = "pdfium_init_failed",
                    "pdfium ensure failed; scanned-PDF OCR will report unavailable"
                );
            }
            Ok(())
        })
    }

    fn page_count(&self, pdf_bytes: &[u8]) -> Result<usize, String> {
        let pdfium = PDFIUM
            .get()
            .ok_or_else(|| PDFIUM_UNAVAILABLE_MSG.to_string())?;
        let pdfium = pdfium
            .lock()
            .map_err(|_| "pdfium mutex poisoned".to_string())?;

        let document = pdfium
            .load_pdf_from_byte_slice(pdf_bytes, None)
            .map_err(|_| "pdfium failed to load PDF".to_string())?;
        Ok(document.pages().len() as usize)
    }

    fn render_page(&self, pdf_bytes: &[u8], page_num: usize) -> Result<Option<Vec<u8>>, String> {
        let img = {
            let pdfium = PDFIUM
                .get()
                .ok_or_else(|| PDFIUM_UNAVAILABLE_MSG.to_string())?;
            let pdfium = pdfium
                .lock()
                .map_err(|_| "pdfium mutex poisoned".to_string())?;

            let document = pdfium
                .load_pdf_from_byte_slice(pdf_bytes, None)
                .map_err(|_| "pdfium failed to load PDF".to_string())?;
            let total_pages = document.pages().len() as usize;
            if page_num < 1 || page_num > total_pages {
                return Ok(None);
            }
            let Ok(page_idx) = i32::try_from(page_num - 1) else {
                return Ok(None);
            };
            let page = document
                .pages()
                .get(page_idx)
                .map_err(|_| format!("pdfium failed to load page {page_num}"))?;
            let (target_w, target_h) = compute_bounded_pdf_render_dims(
                page.width().value,
                page.height().value,
                PDF_OCR_DPI,
            );
            let config = PdfRenderConfig::new()
                .set_target_width(target_w)
                .set_maximum_width(target_w.min(MAX_PDF_RENDER_DIM))
                .set_maximum_height(target_h.min(MAX_PDF_RENDER_DIM));
            page.render_with_config(&config)
                .map_err(|_| format!("pdfium failed to render page {page_num}"))?
                .as_image()
                .map_err(|_| format!("pdfium image conversion failed on page {page_num}"))?
        };
        // `document` and global `PDFIUM` mutex guard are released before PNG compression.
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|_| format!("PNG encode failed on page {page_num}"))?;
        Ok(Some(png))
    }
}

#[cfg(test)]
pub(super) struct RenderedPdfPages {
    pub(super) pages: Vec<(usize, Vec<u8>)>,
    pub(super) total_pages: usize,
}

#[cfg(test)]
pub(super) fn render_pdf_pages(pdf_path: &Path) -> Result<RenderedPdfPages, String> {
    let pdf_bytes = super::read_file_bounded_nofollow(pdf_path, super::MAX_OCR_FILE_BYTES)
        .map_err(|_| "failed to read PDF for rendering".to_string())?;
    let renderer = PdfiumRenderer::new(None);
    let total_pages = renderer.page_count(&pdf_bytes)?;
    let cap = total_pages.min(super::MAX_PDF_OCR_PAGES);
    let mut pages = Vec::with_capacity(cap);
    for page_num in 1..=cap {
        if let Some(png) = renderer.render_page(&pdf_bytes, page_num)? {
            pages.push((page_num, png));
        }
    }
    Ok(RenderedPdfPages { pages, total_pages })
}
