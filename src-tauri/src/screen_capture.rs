//! Interactive screen-region capture for the screenshot-OCR feature.
//!
//! Platform priority (mirrors Omarchy's `omarchy-capture-text`):
//!
//! | Platform | Mechanism | Disk |
//! |---|---|---|
//! | macOS | `screencapture -i -x <file>` (the one tool with no stdout mode) | private app dir, shredded before OCR |
//! | Linux (Wayland) | `slurp` (geometry) + `grim -g <geom> -` (PNG on stdout) | none |
//! | Linux (X11) / Windows | transparent fullscreen overlay + `xcap` screen API | none |
//!
//! **PHI constraint (load-bearing):** the captured pixels are patient data.
//! Bytes stay in memory except on macOS, where `screencapture` can only write
//! a file — there, and only there, the PNG lands in a private app-controlled
//! directory (mode 0700, file 0600), is read immediately, and is shredded +
//! unlinked BEFORE the OCR call runs. Never a shared `/tmp`; never logged.
//! Only the final OCR *text* is ever written to a clipboard.

use std::path::Path;

use tokio_util::sync::CancellationToken;

/// A rectangle in physical screen coordinates (pixels).
///
/// Compiled on every platform (and exercised by unit tests everywhere) but
/// only constructed by the Linux/Windows capture arms — hence the cfg.
#[cfg(any(not(target_os = "macos"), test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Error from region capture. `Cancelled` is the expected "user pressed Esc /
/// dragged nothing" outcome — callers surface it as a notice, not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionCaptureError {
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for RegionCaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegionCaptureError::Cancelled => write!(f, "Region selection was cancelled"),
            RegionCaptureError::Failed(msg) => write!(f, "{msg}"),
        }
    }
}

/// Overall cap on any single interactive capture. A user walks away mid-select
/// or a platform tool hangs; without this the in-flight guard would block the
/// feature until app restart.
#[cfg_attr(target_os = "windows", allow(dead_code))]
const CAPTURE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

// ---------------------------------------------------------------------------
// Pure geometry/format helpers (unit-tested on every platform)
// ---------------------------------------------------------------------------

/// Parse `slurp`'s geometry output: `"x,y WxH"` (e.g. `"10,20 300x400"`).
/// Also accepts `"x,y,W,H"` and ImageMagick-style `"WxH+X+Y"` for robustness
/// against alternative region printers.
#[cfg(any(target_os = "linux", test))]
pub fn parse_slurp_geometry(s: &str) -> Option<CaptureRect> {
    let s = s.trim();
    if let Some((pos, size)) = s.split_once(' ') {
        let (x, y) = pos.split_once(',')?;
        let (w, h) = size.split_once('x')?;
        return rect_from_parts(x, y, w, h);
    }
    if let Some((size, pos)) = s.split_once('+') {
        // ImageMagick style: WxH+X+Y
        let (w, h) = size.split_once('x')?;
        let (x, y) = pos.split_once('+')?;
        return rect_from_parts(x, y, w, h);
    }
    // Comma-separated x,y,w,h
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() == 4 {
        return rect_from_parts(parts[0], parts[1], parts[2], parts[3]);
    }
    None
}

/// Build a rect from string parts, rejecting negatives for width/height.
#[cfg(any(target_os = "linux", test))]
fn rect_from_parts(x: &str, y: &str, w: &str, h: &str) -> Option<CaptureRect> {
    let x: i32 = x.trim().parse().ok()?;
    let y: i32 = y.trim().parse().ok()?;
    let width: u32 = w.trim().parse().ok()?;
    let height: u32 = h.trim().parse().ok()?;
    // A zero-size selection is a cancel, not a capture.
    (width > 0 && height > 0).then_some(CaptureRect {
        x,
        y,
        width,
        height,
    })
}

/// Clamp `rect` to a `0..bounds_w` × `0..bounds_h` image, translating the
/// rect into image-local coordinates (subtracting nothing — the caller passes
/// image-relative input). Returns `None` when nothing of the rect survives
/// the intersection.
#[cfg(any(not(target_os = "macos"), test))]
pub fn clamp_rect(rect: CaptureRect, bounds_w: i32, bounds_h: i32) -> Option<CaptureRect> {
    let left = rect.x.max(0);
    let top = rect.y.max(0);
    // Edge math in i64: a huge u32 extent cast to i32 wraps NEGATIVE (e.g.
    // u32::MAX as i32 == -1), which would make the intersection look empty.
    let right = (rect.x as i64)
        .saturating_add(rect.width as i64)
        .min(bounds_w as i64);
    let bottom = (rect.y as i64)
        .saturating_add(rect.height as i64)
        .min(bounds_h as i64);
    let width = right.saturating_sub(left as i64);
    let height = bottom.saturating_sub(top as i64);
    (width > 0 && height > 0).then_some(CaptureRect {
        x: left,
        y: top,
        width: width as u32,
        height: height as u32,
    })
}

/// PNG signature check — validates that whatever the platform tool produced
/// is actually a PNG before it is handed to the OCR data-URL encoder.
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub fn is_png(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
}

// ---------------------------------------------------------------------------
// Capture dispatch
// ---------------------------------------------------------------------------

/// Interactively capture a screen region as in-memory PNG bytes.
///
/// Blocks (asynchronously) until the user finishes or cancels the selection.
/// `data_dir` is the app data dir — used only by the macOS arm for its
/// private capture dir.
#[allow(dead_code)]
pub async fn capture_region_png(
    app: &tauri::AppHandle,
    data_dir: &Path,
) -> Result<Vec<u8>, RegionCaptureError> {
    capture_region_png_cancellable(app, data_dir, None).await
}

/// Cancellable variant of [`capture_region_png`]. When `cancel` fires (e.g.
/// during coordinated app shutdown), any active capture subprocess is killed
/// and reaped, any macOS private temp PNG is shredded and unlinked, and any
/// X11/Windows fullscreen overlay window is destroyed before returning
/// [`RegionCaptureError::Cancelled`].
pub async fn capture_region_png_cancellable(
    app: &tauri::AppHandle,
    data_dir: &Path,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>, RegionCaptureError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RegionCaptureError::Cancelled);
    }
    // data_dir is only used by the macOS arm (private capture dir), app only
    // by the X11/Windows overlay arm — silence whichever is unused.
    let _ = (app, data_dir);
    #[cfg(target_os = "macos")]
    {
        capture_macos(data_dir, cancel).await
    }
    #[cfg(target_os = "linux")]
    {
        if is_wayland() {
            capture_linux_wayland(cancel).await
        } else {
            capture_overlay_x11_windows(app, cancel).await
        }
    }
    #[cfg(target_os = "windows")]
    {
        capture_overlay_x11_windows(app, cancel).await
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (app, data_dir, cancel);
        Err(RegionCaptureError::Failed(
            "Screen capture is not supported on this platform".into(),
        ))
    }
}

/// True when the session is Wayland (compositor owns global hotkeys and only
/// `grim`-style wlr-screencopy / the portal can grab pixels).
#[cfg(target_os = "linux")]
fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t.eq_ignore_ascii_case("wayland"))
}

// ---------------------------------------------------------------------------
// macOS: screencapture
// ---------------------------------------------------------------------------

/// RAII fallback guard for the macOS private capture file.
///
/// Normal and cooperatively-cancelled paths explicitly kill+reap `screencapture`,
/// shred+unlink the file on the blocking pool, and call [`Self::disarm`]. If
/// the capture future is dropped unexpectedly or unwinds from a panic, `Drop`
/// performs a best-effort synchronous shred+unlink (declared BEFORE `child` so
/// Rust drops `child` first via `kill_on_drop(true)`, then shreds the file).
#[cfg(any(target_os = "macos", test))]
struct CaptureTempFileGuard {
    path: Option<std::path::PathBuf>,
}

#[cfg(any(target_os = "macos", test))]
impl CaptureTempFileGuard {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

#[cfg(any(target_os = "macos", test))]
impl Drop for CaptureTempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = medical_security::file_crypto::shred_and_unlink(&path);
        }
    }
}

/// Run the system interactive region picker and return the PNG bytes.
///
/// `screencapture` is the ONE capture tool in the matrix with no stdout
/// mode, so macOS is the one platform where pixels transit disk — under the
/// constraints documented on the module: private 0700 dir inside the app data
/// dir, file pre-created 0600, read immediately, then shredded and unlinked
/// before this function returns (i.e. before OCR runs).
#[cfg(target_os = "macos")]
async fn capture_macos(
    data_dir: &Path,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>, RegionCaptureError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RegionCaptureError::Cancelled);
    }

    let dir = private_capture_dir(data_dir)?;
    // Random name; never logged. screencapture truncates and rewrites the
    // pre-created 0600 file (same inode, mode preserved).
    let path = dir.join(format!("capture-{}.png", uuid::Uuid::new_v4().simple()));

    // Pre-create with 0600 so the on-disk file never has group/other bits,
    // even briefly.
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| RegionCaptureError::Failed(format!("prepare capture file: {e}")))?;
    file.write_all(&[]).ok();
    drop(file);

    // Declared BEFORE `child` so if the future is dropped/panics, Rust drops
    // `child` first (`kill_on_drop`), then shreds and unlinks `path`.
    let mut temp_file_guard = CaptureTempFileGuard::new(path.clone());

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        shred_capture_file(&path).await;
        temp_file_guard.disarm();
        return Err(RegionCaptureError::Cancelled);
    }

    // All failure/cancellation modes below kill+reap the child BEFORE
    // shredding the pre-created file, so `screencapture` can never remain
    // interactive and write plaintext PHI PNG bytes back to `&path` after shred.
    let mut child = match tokio::process::Command::new("screencapture")
        .arg("-i")
        .arg("-x")
        .arg(&path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            shred_capture_file(&path).await;
            temp_file_guard.disarm();
            return Err(RegionCaptureError::Failed(format!(
                "run screencapture: {e}"
            )));
        }
    };
    let status =
        match wait_for_capture_child_cancellable(&mut child, CAPTURE_DEADLINE, &path, cancel).await
        {
            Ok(status) => status,
            Err(err) => {
                // `wait_for_capture_child_cancellable` already killed+reaped
                // the child and shredded `path`.
                temp_file_guard.disarm();
                return Err(err);
            }
        };

    // Read + destroy the file before OCR regardless of outcome below. Esc
    // (cancel) exits non-zero and usually leaves an empty/absent file.
    let bytes = tokio::task::spawn_blocking({
        let path = path.clone();
        move || {
            let bytes = std::fs::read(&path).unwrap_or_default();
            // Shared best-effort shred (zero-fill + unlink) from
            // `file_crypto`; the result is irrelevant here — the file may
            // legitimately not exist on a cancelled capture.
            let _ = medical_security::file_crypto::shred_and_unlink(&path);
            bytes
        }
    })
    .await
    .map_err(|e| RegionCaptureError::Failed(format!("capture read task failed: {e}")))?;
    temp_file_guard.disarm();

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RegionCaptureError::Cancelled);
    }

    if !status.success() || !is_png(&bytes) {
        // Cancel (Esc) or an unusable/empty capture — expected, not an error.
        tracing::debug!(
            ok = status.success(),
            bytes = bytes.len(),
            "region capture cancelled"
        );
        return Err(RegionCaptureError::Cancelled);
    }
    tracing::debug!(bytes = bytes.len(), "region captured");
    Ok(bytes)
}

/// Wait for the spawned `screencapture` child up to `deadline` (or until
/// `cancel` fires). On cancellation, timeout, or wait failure, kill AND reap
/// the child BEFORE shredding `path` so the child cannot subsequently write
/// plaintext PHI PNG bytes back to disk.
#[cfg(target_os = "macos")]
async fn wait_for_capture_child_cancellable(
    child: &mut tokio::process::Child,
    deadline: std::time::Duration,
    path: &Path,
    cancel: Option<&CancellationToken>,
) -> Result<std::process::ExitStatus, RegionCaptureError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        let _ = child.kill().await;
        let _ = child.wait().await;
        shred_capture_file(path).await;
        return Err(RegionCaptureError::Cancelled);
    }
    let wait_fut = tokio::time::timeout(deadline, child.wait());
    let outcome = match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => {
                // Tokio's `Child::kill()` sends SIGKILL and awaits process exit/reap.
                let _ = child.kill().await;
                let _ = child.wait().await;
                shred_capture_file(path).await;
                return Err(RegionCaptureError::Cancelled);
            }
            res = wait_fut => res,
        },
        None => wait_fut.await,
    };
    match outcome {
        Err(_) => {
            // Tokio's `Child::kill()` sends SIGKILL and awaits process exit/reap.
            let _ = child.kill().await;
            let _ = child.wait().await;
            shred_capture_file(path).await;
            Err(RegionCaptureError::Failed("screencapture timed out".into()))
        }
        Ok(Err(e)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            shred_capture_file(path).await;
            Err(RegionCaptureError::Failed(format!(
                "run screencapture: {e}"
            )))
        }
        Ok(Ok(status)) => Ok(status),
    }
}

#[cfg(all(target_os = "macos", test))]
async fn wait_for_capture_child(
    child: &mut tokio::process::Child,
    deadline: std::time::Duration,
    path: &Path,
) -> Result<std::process::ExitStatus, RegionCaptureError> {
    wait_for_capture_child_cancellable(child, deadline, path, None).await
}

/// Best-effort shred of the pre-created capture file on the error paths
/// that return before the read+shred task (timeout, spawn failure).
/// NotFound-tolerant — the tool may have removed the file itself.
#[cfg(target_os = "macos")]
async fn shred_capture_file(path: &Path) {
    let path = path.to_path_buf();
    let _ =
        tokio::task::spawn_blocking(move || medical_security::file_crypto::shred_and_unlink(&path))
            .await;
}

/// The private directory macOS capture PNGs live in, created 0700.
#[cfg(target_os = "macos")]
fn private_capture_dir(data_dir: &Path) -> Result<std::path::PathBuf, RegionCaptureError> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = data_dir.join("capture-tmp");
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)
            .map_err(|e| RegionCaptureError::Failed(format!("create capture dir: {e}")))?;
    }
    Ok(dir)
}

// ---------------------------------------------------------------------------
// Linux (Wayland): slurp + grim — the exact Omarchy path, no disk at all
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
async fn capture_linux_wayland(
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>, RegionCaptureError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RegionCaptureError::Cancelled);
    }
    // Region selection: slurp prints "x,y WxH"; Esc exits non-zero.
    // `kill_on_drop(true)` ensures a timeout or cancellation kills `slurp`
    // immediately so it cannot keep holding the Wayland pointer grab.
    let slurp_fut = tokio::time::timeout(
        CAPTURE_DEADLINE,
        tokio::process::Command::new("slurp")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    );
    let slurp = match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => return Err(RegionCaptureError::Cancelled),
            res = slurp_fut => res,
        },
        None => slurp_fut.await,
    }
    .map_err(|_| RegionCaptureError::Failed("slurp timed out".into()))?
    .map_err(|e| {
        RegionCaptureError::Failed(format!(
            "slurp not available ({e}). Install slurp and grim for region OCR — Omarchy ships both."
        ))
    })?;

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RegionCaptureError::Cancelled);
    }

    let geometry = String::from_utf8_lossy(&slurp.stdout).trim().to_string();
    let rect = if !slurp.status.success() {
        None // user pressed Esc
    } else {
        parse_slurp_geometry(&geometry)
    };
    let rect = match rect {
        Some(r) => r,
        None => return Err(RegionCaptureError::Cancelled),
    };

    // Capture that region as PNG on stdout — pixels never touch disk.
    // `kill_on_drop(true)` avoids orphaning `grim` on timeout/cancellation.
    let grim_fut = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::process::Command::new("grim")
            .arg("-g")
            .arg(format!(
                "{},{} {}x{}",
                rect.x, rect.y, rect.width, rect.height
            ))
            .arg("-")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    );
    let grim = match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => return Err(RegionCaptureError::Cancelled),
            res = grim_fut => res,
        },
        None => grim_fut.await,
    }
    .map_err(|_| RegionCaptureError::Failed("grim timed out".into()))?
    .map_err(|e| {
        RegionCaptureError::Failed(format!(
            "grim not available ({e}). Install slurp and grim for region OCR — Omarchy ships both."
        ))
    })?;

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RegionCaptureError::Cancelled);
    }

    if !grim.status.success() {
        return Err(RegionCaptureError::Failed(format!(
            "grim exited with {}",
            grim.status.code().unwrap_or(-1)
        )));
    }
    if !is_png(&grim.stdout) {
        return Err(RegionCaptureError::Cancelled);
    }
    tracing::debug!(bytes = grim.stdout.len(), "region captured (grim)");
    Ok(grim.stdout)
}

// ---------------------------------------------------------------------------
// X11 / Windows: transparent overlay + xcap screen API
// ---------------------------------------------------------------------------

/// The overlay page reports its drag rectangle in CSS pixels relative to the
/// overlay window; `None` means the user cancelled (Esc). Field reads happen
/// in the non-macOS overlay arm only.
#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Debug, Clone, Copy, serde::Deserialize)]
pub struct OverlayCssRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Managed state connecting the overlay window's `screen_region_submit`
/// invoke back to the awaiting `capture_overlay` future.
#[derive(Default)]
pub struct OverlaySelection {
    sender: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Option<OverlayCssRect>>>>,
}

impl OverlaySelection {
    /// Resolve the pending capture with the overlay's answer. Returns false
    /// when no capture is pending (stale overlay double-submit).
    pub fn submit(&self, rect: Option<OverlayCssRect>) -> bool {
        if let Ok(mut guard) = self.sender.lock()
            && let Some(tx) = guard.take()
        {
            return tx.send(rect).is_ok();
        }
        false
    }

    /// Overlay-armed platforms only (X11/Windows).
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    fn install(&self, tx: tokio::sync::oneshot::Sender<Option<OverlayCssRect>>) {
        if let Ok(mut guard) = self.sender.lock() {
            *guard = Some(tx);
        }
    }

    /// Clear any pending selection sender when capture cancels or aborts.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    fn clear(&self) {
        if let Ok(mut guard) = self.sender.lock() {
            *guard = None;
        }
    }
}

/// Overlay-armed platforms only (X11/Windows).
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub const OVERLAY_WINDOW_LABEL: &str = "screen-region-overlay";
/// URL fragment the SPA switches on to render ONLY the region-select overlay
/// (no app shell).
#[cfg_attr(target_os = "macos", allow(dead_code))]
const OVERLAY_URL_FRAGMENT: &str = "screen-region-overlay";
/// How long to wait for a rectangle before giving up and tearing the overlay
/// down (user walked away).
#[cfg_attr(target_os = "macos", allow(dead_code))]
const OVERLAY_SELECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Grace between hiding the overlay and the screen capture so the compositor
/// has actually removed the overlay from the frame.
#[cfg_attr(target_os = "macos", allow(dead_code))]
const OVERLAY_HIDE_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// RAII cleanup guard ensuring the fullscreen `always_on_top` selection
/// overlay window is destroyed on every exit path (normal completion,
/// cancel, error, future cancellation, or panic unwind).
#[cfg(any(not(target_os = "macos"), test))]
struct OverlayWindowGuard<T, F: FnOnce(T)> {
    inner: Option<(T, F)>,
}

#[cfg(any(not(target_os = "macos"), test))]
impl<T, F: FnOnce(T)> OverlayWindowGuard<T, F> {
    fn new(window: T, on_drop: F) -> Self {
        Self {
            inner: Some((window, on_drop)),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn get(&self) -> &T {
        &self.inner.as_ref().expect("overlay guard active").0
    }

    fn destroy_now(mut self) {
        if let Some((window, on_drop)) = self.inner.take() {
            on_drop(window);
        }
    }
}

#[cfg(any(not(target_os = "macos"), test))]
impl<T, F: FnOnce(T)> Drop for OverlayWindowGuard<T, F> {
    fn drop(&mut self) {
        if let Some((window, on_drop)) = self.inner.take() {
            on_drop(window);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn destroy_overlay_window(window: tauri::WebviewWindow) {
    let _ = window.destroy();
}

/// Overlay + platform screen API capture (Linux X11, Windows). PNG bytes are
/// produced entirely in memory.
#[cfg(not(target_os = "macos"))]
async fn capture_overlay_x11_windows(
    app: &tauri::AppHandle,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>, RegionCaptureError> {
    use tauri::Manager;

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RegionCaptureError::Cancelled);
    }

    // Compute the union of all monitors off the async runtime so blocking
    // `xcap::Monitor::all()` calls never stall Tokio workers (physical px;
    // x/y may be negative for monitors left of/above the primary).
    let union_fut = tokio::task::spawn_blocking(monitor_union);
    let union = match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => return Err(RegionCaptureError::Cancelled),
            res = union_fut => res,
        },
        None => union_fut.await,
    }
    .map_err(|e| RegionCaptureError::Failed(format!("monitor enumeration task failed: {e}")))?
    .map_err(RegionCaptureError::Failed)?;

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RegionCaptureError::Cancelled);
    }

    let selection = app.state::<OverlaySelection>();
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<OverlayCssRect>>();
    selection.install(tx);

    // Destroy any stale overlay window left by an earlier abnormal teardown
    // so `.build()` never fails with a duplicate-label error.
    if let Some(stale) = app.get_webview_window(OVERLAY_WINDOW_LABEL) {
        let _ = stale.destroy();
    }

    let window = match tauri::WebviewWindowBuilder::new(
        app,
        OVERLAY_WINDOW_LABEL,
        tauri::WebviewUrl::App(format!("index.html#{OVERLAY_URL_FRAGMENT}").into()),
    )
    .title("FerriScribe — select region")
    .decorations(false)
    .transparent(true)
    .always_on_top(true)
    .skip_taskbar(true)
    .resizable(false)
    .shadow(false)
    .focused(true)
    // Built hidden so it never flashes at the default position/size; shown
    // only once it's been placed over the monitor union below.
    .visible(false)
    .build()
    {
        Ok(window) => window,
        Err(e) => {
            selection.clear();
            return Err(RegionCaptureError::Failed(format!(
                "open selection overlay: {e}"
            )));
        }
    };

    // Guard the overlay window immediately after creation so every early
    // return, timeout, error, or future drop destroys it cleanly.
    let window_guard = OverlayWindowGuard::new(window, destroy_overlay_window);

    // Frameless window covering the whole virtual desktop.
    let _ = window_guard
        .get()
        .set_position(tauri::PhysicalPosition::new(union.x, union.y));
    let _ = window_guard
        .get()
        .set_size(tauri::PhysicalSize::new(union.width, union.height));
    let _ = window_guard.get().show();
    let _ = window_guard.get().set_focus();

    // Esc via the overlay page lands in `screen_region_submit(None)`; a
    // force-close of the window itself resolves the channel here too.
    {
        let app = app.clone();
        window_guard.get().on_window_event(move |event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                app.state::<OverlaySelection>().submit(None);
            }
        });
    }

    let select_fut = tokio::time::timeout(OVERLAY_SELECT_TIMEOUT, rx);
    let css_rect = match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => None,
            res = select_fut => match res {
                Ok(Ok(rect)) => rect,
                Ok(Err(_)) | Err(_) => None,
            },
        },
        None => match select_fut.await {
            Ok(Ok(rect)) => rect,
            Ok(Err(_)) | Err(_) => None,
        },
    };
    selection.clear();

    // Tear the overlay down (or at least hide it) before grabbing pixels so
    // the selection UI is not in the shot.
    let _ = window_guard.get().hide();
    if css_rect.is_none() || cancel.is_some_and(CancellationToken::is_cancelled) {
        window_guard.destroy_now();
        return Err(RegionCaptureError::Cancelled);
    }
    let css_rect = css_rect.expect("checked is_none above");

    match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => {
                window_guard.destroy_now();
                return Err(RegionCaptureError::Cancelled);
            }
            _ = tokio::time::sleep(OVERLAY_HIDE_GRACE) => {}
        },
        None => tokio::time::sleep(OVERLAY_HIDE_GRACE).await,
    }

    // Map CSS px (window-relative) → physical screen px. `scale_factor` and
    // `inner_position` are fallible window queries; on failure `window_guard`
    // destroys the overlay automatically on drop.
    let scale = window_guard
        .get()
        .scale_factor()
        .map_err(|e| RegionCaptureError::Failed(format!("overlay geometry query failed: {e}")))?
        .max(0.01);
    let origin = window_guard
        .get()
        .inner_position()
        .map_err(|e| RegionCaptureError::Failed(format!("overlay geometry query failed: {e}")))?;
    let phys_rect = CaptureRect {
        x: origin.x + (css_rect.x * scale).round() as i32,
        y: origin.y + (css_rect.y * scale).round() as i32,
        width: (css_rect.width * scale).round().max(1.0) as u32,
        height: (css_rect.height * scale).round().max(1.0) as u32,
    };

    let capture_fut = tokio::task::spawn_blocking(move || capture_screen_region_png(phys_rect));
    let png = match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => {
                window_guard.destroy_now();
                return Err(RegionCaptureError::Cancelled);
            }
            res = capture_fut => res,
        },
        None => capture_fut.await,
    }
    .map_err(|e| RegionCaptureError::Failed(format!("capture task failed: {e}")))
    .and_then(|inner| inner);
    window_guard.destroy_now();
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RegionCaptureError::Cancelled);
    }
    tracing::debug!(
        bytes = png.as_ref().map_or(0, |v| v.len()),
        "region captured (xcap)"
    );
    png
}

/// Bounding box of all monitors in physical pixels.
#[cfg(not(target_os = "macos"))]
fn monitor_union() -> Result<CaptureRect, String> {
    let monitors = xcap::Monitor::all().map_err(|e| format!("list monitors: {e}"))?;
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for m in &monitors {
        let x = m.x().map_err(|e| format!("monitor x: {e}"))?;
        let y = m.y().map_err(|e| format!("monitor y: {e}"))?;
        let w = m.width().map_err(|e| format!("monitor w: {e}"))? as i32;
        let h = m.height().map_err(|e| format!("monitor h: {e}"))? as i32;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + w);
        max_y = max_y.max(y + h);
    }
    if min_x > max_x || min_y > max_y {
        return Err("no monitors found".into());
    }
    Ok(CaptureRect {
        x: min_x,
        y: min_y,
        width: (max_x - min_x) as u32,
        height: (max_y - min_y) as u32,
    })
}

/// Capture the monitor containing the rect's center, crop to the rect
/// (monitor-local, clamped), force the alpha channel opaque (GDI/DXGI frames
/// can carry a zero alpha that would render the PNG transparent), and encode
/// PNG — all in memory.
#[cfg(not(target_os = "macos"))]
fn capture_screen_region_png(rect: CaptureRect) -> Result<Vec<u8>, RegionCaptureError> {
    use image::GenericImageView;

    let cx = rect.x.saturating_add((rect.width / 2) as i32);
    let cy = rect.y.saturating_add((rect.height / 2) as i32);
    let monitor = xcap::Monitor::from_point(cx, cy)
        .map_err(|e| RegionCaptureError::Failed(format!("find monitor for selection: {e}")))?;
    let (mon_x, mon_y) = (
        monitor
            .x()
            .map_err(|e| RegionCaptureError::Failed(format!("monitor x: {e}")))?,
        monitor
            .y()
            .map_err(|e| RegionCaptureError::Failed(format!("monitor y: {e}")))?,
    );
    let image = monitor
        .capture_image()
        .map_err(|e| RegionCaptureError::Failed(format!("capture screen: {e}")))?;

    let local = CaptureRect {
        x: rect.x - mon_x,
        y: rect.y - mon_y,
        ..rect
    };
    let local = clamp_rect(local, image.width() as i32, image.height() as i32)
        .ok_or(RegionCaptureError::Cancelled)?;

    // xcap 0.9 and this crate share image 0.25's RgbaImage type.
    // Crop and PNG encoding stay in memory; only OCR text reaches clipboard.
    let mut cropped = image
        .view(local.x as u32, local.y as u32, local.width, local.height)
        .to_image();
    for pixel in cropped.pixels_mut() {
        pixel.0[3] = 255;
    }
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(cropped)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| RegionCaptureError::Failed(format!("png encode: {e}")))?;
    Ok(png)
}

/// Tauri command the overlay page invokes with its drag rectangle (CSS px,
/// window-relative). `None` = cancelled.
#[tauri::command]
pub fn screen_region_submit(
    app: tauri::AppHandle,
    rect: Option<OverlayCssRect>,
) -> Result<bool, String> {
    use tauri::Manager;
    Ok(app.state::<OverlaySelection>().submit(rect))
}

// ---------------------------------------------------------------------------
// Tests — pure geometry/format handling runs on every platform/CI leg.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_slurp_default_geometry() {
        assert_eq!(
            parse_slurp_geometry("10,20 300x400"),
            Some(CaptureRect {
                x: 10,
                y: 20,
                width: 300,
                height: 400
            })
        );
        // Tolerate surrounding whitespace/newline.
        assert_eq!(
            parse_slurp_geometry("  0,0 1920x1080\n"),
            Some(CaptureRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
    }

    #[test]
    fn parses_alternate_geometry_formats() {
        assert_eq!(
            parse_slurp_geometry("300x400+10+20"),
            Some(CaptureRect {
                x: 10,
                y: 20,
                width: 300,
                height: 400
            })
        );
        assert_eq!(
            parse_slurp_geometry("10,20,300,400"),
            Some(CaptureRect {
                x: 10,
                y: 20,
                width: 300,
                height: 400
            })
        );
    }

    #[test]
    fn rejects_malformed_or_degenerate_geometry() {
        // Empty output = user cancelled / garbage.
        for bad in [
            "",
            "   ",
            "10,20",
            "a,b 1x1",
            "10,20 0x400",
            "10,20 300x0",
            "10,20 -3x4",
        ] {
            assert_eq!(parse_slurp_geometry(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn accepts_negative_origins() {
        // Monitors arranged left of the primary have negative coordinates.
        assert_eq!(
            parse_slurp_geometry("-1920,0 1920x1080"),
            Some(CaptureRect {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
    }

    #[test]
    fn clamp_rect_intersects_and_translates() {
        let full = CaptureRect {
            x: 10,
            y: 10,
            width: 100,
            height: 100,
        };
        // Fully inside → unchanged.
        assert_eq!(
            clamp_rect(full, 1920, 1080),
            Some(CaptureRect {
                x: 10,
                y: 10,
                width: 100,
                height: 100
            })
        );
        // Hanging off the right/bottom edge → truncated.
        assert_eq!(
            clamp_rect(
                CaptureRect {
                    x: 1900,
                    y: 1000,
                    width: 100,
                    height: 100
                },
                1920,
                1080
            ),
            Some(CaptureRect {
                x: 1900,
                y: 1000,
                width: 20,
                height: 80
            })
        );
        // Negative origin → clamped to 0 with size reduced accordingly.
        assert_eq!(
            clamp_rect(
                CaptureRect {
                    x: -10,
                    y: -10,
                    width: 100,
                    height: 100
                },
                1920,
                1080
            ),
            Some(CaptureRect {
                x: 0,
                y: 0,
                width: 90,
                height: 90
            })
        );
        // Completely outside → None (nothing to OCR).
        assert_eq!(
            clamp_rect(
                CaptureRect {
                    x: 2000,
                    y: 0,
                    width: 10,
                    height: 10
                },
                1920,
                1080
            ),
            None
        );
        // Zero-size after clamp → None.
        assert_eq!(
            clamp_rect(
                CaptureRect {
                    x: 1920,
                    y: 0,
                    width: 10,
                    height: 10
                },
                1920,
                1080
            ),
            None
        );
    }

    #[test]
    fn clamp_rect_saturates_on_huge_values() {
        // i32::MAX width must not overflow when added to x.
        let rect = CaptureRect {
            x: 0,
            y: 0,
            width: u32::MAX,
            height: u32::MAX,
        };
        assert_eq!(
            clamp_rect(rect, 100, 100),
            Some(CaptureRect {
                x: 0,
                y: 0,
                width: 100,
                height: 100
            })
        );
    }

    #[test]
    fn sniffs_png_signature() {
        assert!(is_png(&[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0
        ]));
        assert!(!is_png(b"PNGPNGPNG"));
        assert!(!is_png(&[0x89, b'P', b'N', b'G']));
        assert!(!is_png(b""));
    }

    // Keep this pure so refusal cases never enumerate or capture a desktop.
    fn synthetic_x11_environment_allowed(
        opt_in: Option<&str>,
        wayland_display_present: bool,
        session_type: Option<&str>,
    ) -> bool {
        opt_in == Some("1") && !wayland_display_present && session_type == Some("x11")
    }

    #[test]
    fn synthetic_x11_guard_refuses_wayland_and_missing_session() {
        assert!(synthetic_x11_environment_allowed(
            Some("1"),
            false,
            Some("x11")
        ));
        for (opt_in, wayland, session) in [
            (Some("1"), false, Some("wayland")),
            (Some("1"), false, None),
            (Some("1"), false, Some("X11")),
            (Some("1"), true, Some("x11")),
            (None, false, Some("x11")),
        ] {
            assert!(!synthetic_x11_environment_allowed(opt_in, wayland, session));
        }
    }

    /// Native capture acceptance uses ONLY a dedicated synthetic Xvfb display.
    /// CI paints its root window #336699 before invoking this ignored test.
    /// Never opt in against a user's desktop: capture bytes may contain PHI.
    #[cfg(target_os = "linux")]
    #[test]
    // foreman:allow — runs in CI via the Xvfb capture step with `--ignored`; ungated it would touch a user's desktop and could capture PHI
    #[ignore = "requires an isolated synthetic X11 display; run via CI's Xvfb capture step"]
    fn xcap_captures_synthetic_x11_root_in_memory() {
        // xcap also selects Wayland from session type, even with DISPLAY set.
        // Refuse before monitor enumeration can reach a session D-Bus portal.
        assert!(
            synthetic_x11_environment_allowed(
                std::env::var("FERRISCRIBE_XCAP_SYNTHETIC_DISPLAY")
                    .ok()
                    .as_deref(),
                std::env::var_os("WAYLAND_DISPLAY").is_some(),
                std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
            ),
            "refusing native capture without opt-in and an explicit non-Wayland X11 session"
        );
        assert_eq!(
            monitor_union().expect("enumerate the synthetic monitor"),
            CaptureRect {
                x: 0,
                y: 0,
                width: 640,
                height: 480
            }
        );
        for (rect, expected_size) in [
            (
                CaptureRect {
                    x: 10,
                    y: 20,
                    width: 30,
                    height: 40,
                },
                (30, 40),
            ),
            // Monitor-local clipping must retain only the visible selection.
            (
                CaptureRect {
                    x: -10,
                    y: -10,
                    width: 30,
                    height: 30,
                },
                (20, 20),
            ),
        ] {
            let png = capture_screen_region_png(rect).expect("capture synthetic pixels");
            assert!(is_png(&png));
            let decoded = image::load_from_memory(&png)
                .expect("decode in-memory PNG")
                .to_rgba8();
            assert_eq!(decoded.dimensions(), expected_size);
            assert!(
                decoded
                    .pixels()
                    .all(|pixel| pixel.0 == [0x33, 0x66, 0x99, 255])
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn private_capture_dir_is_created_0700() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = private_capture_dir(tmp.path()).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "capture dir must be owner-only");
        // Idempotent: second call returns the same dir.
        assert_eq!(private_capture_dir(tmp.path()).unwrap(), dir);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn timed_out_capture_child_is_killed_before_shred_preventing_late_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("capture-timeout.png");
        std::fs::write(&path, b"precreated").unwrap();

        // Spawn a child that sleeps longer than our deadline and would write
        // plaintext PHI bytes to `path` if left alive after timeout.
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 0.25; printf 'LATE_PHI' > \"$1\"")
            .arg("--")
            .arg(&path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn test child");

        let err = wait_for_capture_child(&mut child, std::time::Duration::from_millis(50), &path)
            .await
            .expect_err("must time out");
        assert_eq!(
            err,
            RegionCaptureError::Failed("screencapture timed out".into())
        );
        assert!(!path.exists(), "capture file must be shredded on timeout");

        // Wait past the child's original sleep window: a killed+reaped child
        // must never recreate the file after shred.
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        assert!(
            !path.exists(),
            "killed capture child must not write plaintext PHI back after shred"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn cancelled_capture_child_is_killed_and_shredded_before_returning() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("capture-cancel.png");
        std::fs::write(&path, b"precreated-phi-placeholder").unwrap();

        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 0.5; printf 'LATE_PHI' > \"$1\"")
            .arg("--")
            .arg(&path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn test child");

        let token = CancellationToken::new();
        let trigger = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            trigger.cancel();
        });

        let err = wait_for_capture_child_cancellable(
            &mut child,
            std::time::Duration::from_secs(30),
            &path,
            Some(&token),
        )
        .await
        .expect_err("must cancel");
        assert_eq!(err, RegionCaptureError::Cancelled);
        assert!(
            !path.exists(),
            "temp PNG must be shredded and unlinked before cancelled wait returns"
        );

        // Ensure the killed+reaped child never writes late PHI bytes back.
        tokio::time::sleep(std::time::Duration::from_millis(550)).await;
        assert!(
            !path.exists(),
            "killed capture child must not recreate temp PNG after cancellation"
        );
    }

    #[test]
    fn capture_temp_file_guard_shreds_on_drop_and_respects_disarm() {
        let tmp = tempfile::tempdir().unwrap();

        let dropped_path = tmp.path().join("capture-drop.png");
        std::fs::write(&dropped_path, b"sensitive-pixels").unwrap();
        {
            let _guard = CaptureTempFileGuard::new(dropped_path.clone());
        }
        assert!(
            !dropped_path.exists(),
            "dropping armed guard must shred and unlink temp capture PNG"
        );

        let disarmed_path = tmp.path().join("capture-disarmed.png");
        std::fs::write(&disarmed_path, b"kept").unwrap();
        {
            let mut guard = CaptureTempFileGuard::new(disarmed_path.clone());
            guard.disarm();
        }
        assert!(
            disarmed_path.exists(),
            "disarmed guard must not touch file on drop"
        );
    }

    #[test]
    fn overlay_window_guard_destroys_on_drop_and_once_on_explicit_destroy() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let destroys = Arc::new(AtomicUsize::new(0));
        {
            let d = Arc::clone(&destroys);
            let _guard = OverlayWindowGuard::new("overlay", move |_| {
                d.fetch_add(1, Ordering::SeqCst);
            });
        }
        assert_eq!(
            destroys.load(Ordering::SeqCst),
            1,
            "dropping guard must destroy overlay window"
        );

        let d = Arc::clone(&destroys);
        let guard = OverlayWindowGuard::new("overlay", move |_| {
            d.fetch_add(1, Ordering::SeqCst);
        });
        guard.destroy_now();
        assert_eq!(
            destroys.load(Ordering::SeqCst),
            2,
            "explicit destroy_now must invoke cleanup exactly once (no double destroy on drop)"
        );
    }

    #[test]
    fn screen_capture_subprocess_and_overlay_hardening_pins() {
        let src = include_str!("screen_capture.rs");
        let code = &src[..src.find("#[cfg(test)]").expect("tests mod")];
        // All three external capture tools must configure kill_on_drop(true).
        assert!(
            code.matches(".kill_on_drop(true)").count() >= 3,
            "screencapture, slurp, and grim must all set .kill_on_drop(true)"
        );
        // X11/Windows overlay must offload monitor_union, pre-clean stale
        // overlays, and guard the window with OverlayWindowGuard.
        let overlay = code
            .split("async fn capture_overlay_x11_windows(")
            .nth(1)
            .expect("capture_overlay_x11_windows present");
        assert!(overlay.contains("spawn_blocking(monitor_union)"));
        assert!(overlay.contains("get_webview_window(OVERLAY_WINDOW_LABEL)"));
        assert!(overlay.contains("OverlayWindowGuard::new("));
    }
}
