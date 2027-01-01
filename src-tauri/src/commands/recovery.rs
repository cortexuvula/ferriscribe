//! Tauri commands for the database recovery flow.
//!
//! These commands deliberately do NOT depend on `AppState` — when the boot
//! flow returns `InitError::DatabaseRecoveryNeeded`, no `AppState` is
//! managed, so the recovery commands operate directly on filesystem paths
//! and the keychain. `RecoveryState` is always managed (with `Some(reason)`
//! during recovery and `None` on normal boot) so the frontend can query the
//! recovery reason on mount instead of subscribing to a timing-race event.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use medical_backup::client::BackupClient;
use medical_backup::escrow;
use medical_backup::restore_flow::{
    self, LiveDestinationState, RestoreAdmissionDecision, RestoreFaultHooks,
    RestoreSnapshotSummary, RestoreSourceKind,
};
use medical_backup::snapshot::{KeyInstall, MANIFEST_FILE};
use medical_core::error::{AppError, AppResult};
use medical_db::family_transition::{
    FamilyTransition, MemberRole, TransitionKind, TransitionSecretStore,
};
use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager};
use zeroize::Zeroizing;

use crate::state::{
    AppState, FatalErrorState, KeychainSecretStore, PRIMARY_ACCOUNT, RecoveryInfo, RecoveryState,
    RestoreModeState,
};

/// D2: serializes recovery operations. `RecoveryState` reflects the BOOT
/// reason; this guard additionally refuses concurrent recovery commands in
/// the same process (AlreadyHeld shell) before any filesystem/key work.
static RECOVERY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Non-secret one-shot sentinel file inside `data_dir` instructing the next
/// launch to boot into DB-free Maintenance Restore Mode.
pub(crate) const RESTORE_MODE_SENTINEL: &str = ".enter-restore-mode";
/// CLI flag to launch directly into Maintenance Restore Mode (one-shot across
/// restart via the ordered `--relaunch-after-pid` trampoline).
pub(crate) const RESTORE_MODE_FLAG: &str = "--restore-mode";
/// Pre-`run()` trampoline flag waiting for the exiting parent PID before
/// spawning the replacement process with `--restore-mode` stripped.
pub(crate) const RELAUNCH_AFTER_PID_FLAG: &str = "--relaunch-after-pid";
/// Maximum age of `.enter-restore-mode` before boot ignores it.
const RESTORE_SENTINEL_TTL_SECS: u64 = 120;
/// Maximum lifetime of an in-memory restore inspection session.
const RESTORE_SESSION_TTL: Duration = Duration::from_secs(15 * 60);
/// Upper bound on `manifest.json.enc` fetched from a backup server during preview.
const MAX_REMOTE_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
/// Upper bound on recovery key escrow artifact files read from disk (64 KiB).
const MAX_ESCROW_ARTIFACT_BYTES: u64 = 64 * 1024;
/// Upper bound on server snapshots inspected during preview.
const MAX_PREVIEW_SNAPSHOTS: usize = 50;

/// RAII that releases the recovery in-flight guard.
pub(crate) struct RecoveryInFlightGuard;
impl RecoveryInFlightGuard {
    pub(crate) fn try_acquire() -> Result<Self, AppError> {
        if RECOVERY_IN_FLIGHT.swap(true, Ordering::SeqCst) {
            return Err(AppError::Other(
                "a recovery operation is already in progress; wait for it to finish".into(),
            ));
        }
        Ok(RecoveryInFlightGuard)
    }
}
impl Drop for RecoveryInFlightGuard {
    fn drop(&mut self) {
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

/// Private `0700` staging directory inside `data_dir` (never `/tmp`) protected
/// by an exclusive `fs2` lock on `.staging.lock` so boot cleanup never deletes
/// live restore or drill operations even if they run >10 minutes.
pub(crate) struct LockedStagingDir {
    dir: PathBuf,
    _lock_file: Option<std::fs::File>,
}

impl LockedStagingDir {
    pub(crate) fn create_in(data_dir: &Path, prefix: &str) -> AppResult<Self> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| AppError::Other(format!("create data dir: {e}")))?;
        let dir = data_dir.join(format!("{prefix}{}", uuid::Uuid::new_v4().simple()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|e| AppError::Other(format!("create staging dir: {e}")))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir(&dir)
                .map_err(|e| AppError::Other(format!("create staging dir: {e}")))?;
        }
        let lock_path = dir.join(".staging.lock");
        let lock_file = open_private_rw(&lock_path)
            .map_err(|e| AppError::Other(format!("create staging lock: {e}")))?;
        fs2::FileExt::try_lock_exclusive(&lock_file)
            .map_err(|e| AppError::Other(format!("lock staging dir: {e}")))?;
        Ok(Self {
            dir,
            _lock_file: Some(lock_file),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for LockedStagingDir {
    fn drop(&mut self) {
        // Unlock and close the lock file handle BEFORE removing the directory
        // so Windows does not fail remove_dir_all with ERROR_DIR_NOT_EMPTY.
        if let Some(lock_file) = self._lock_file.take() {
            let _ = fs2::FileExt::unlock(&lock_file);
            drop(lock_file);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open_private_rw(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    }
}

/// Remove unlocked `.restore-staging-*` and `.drill-*` directories older than
/// `max_age`. Refuses symlinks and skips any directory whose `.staging.lock`
/// is currently held by a live operation (regardless of age).
pub(crate) fn cleanup_stale_staging_dirs(data_dir: &Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(data_dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with(".restore-staging-") && !name_str.starts_with(".drill-") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let lock_path = path.join(".staging.lock");
        let held_lock = if let Ok(lock_meta) = std::fs::symlink_metadata(&lock_path) {
            if lock_meta.file_type().is_symlink() {
                continue;
            }
            let Ok(lock_file) = open_private_rw(&lock_path) else {
                continue;
            };
            match fs2::FileExt::try_lock_exclusive(&lock_file) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        let same_inode = match (
                            lock_file.metadata().ok(),
                            std::fs::symlink_metadata(&lock_path).ok(),
                        ) {
                            (Some(fd_meta), Some(path_meta)) => {
                                !path_meta.file_type().is_symlink()
                                    && fd_meta.dev() == path_meta.dev()
                                    && fd_meta.ino() == path_meta.ino()
                            }
                            _ => false,
                        };
                        if !same_inode {
                            let _ = fs2::FileExt::unlock(&lock_file);
                            continue;
                        }
                    }
                    Some(lock_file)
                }
                Err(_) => {
                    // Actively locked by a live restore or drill — never delete.
                    continue;
                }
            }
        } else {
            None
        };

        let is_stale = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|m| !m.file_type().is_symlink() && m.is_dir())
            .and_then(|m| m.modified().ok())
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= max_age);
        if is_stale {
            #[cfg(unix)]
            {
                // Hold the exclusive `.staging.lock` across `remove_dir_all` so
                // a concurrent `DrillScratchRoot::prepare` cannot acquire
                // `lock_shared` on this inode before removal finishes.
                let _ = std::fs::remove_dir_all(&path);
                if let Some(lock_file) = held_lock {
                    let _ = fs2::FileExt::unlock(&lock_file);
                    drop(lock_file);
                }
            }
            #[cfg(not(unix))]
            {
                // Windows refuses `remove_dir_all` while a handle inside the
                // directory remains open.
                if let Some(lock_file) = held_lock {
                    let _ = fs2::FileExt::unlock(&lock_file);
                    drop(lock_file);
                }
                let _ = std::fs::remove_dir_all(&path);
            }
        } else if let Some(lock_file) = held_lock {
            let _ = fs2::FileExt::unlock(&lock_file);
            drop(lock_file);
        }
    }
}

#[derive(Serialize, Deserialize)]
struct RestoreModeSentinelPayload {
    created_at_unix: u64,
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Atomically write the non-secret `0600` `.enter-restore-mode` sentinel inside
/// `data_dir` without following symlinks.
pub(crate) fn write_restore_mode_sentinel(data_dir: &Path) -> AppResult<()> {
    use std::io::Write;
    std::fs::create_dir_all(data_dir)
        .map_err(|e| AppError::Other(format!("create data dir for restore sentinel: {e}")))?;
    let target = data_dir.join(RESTORE_MODE_SENTINEL);
    if let Ok(meta) = std::fs::symlink_metadata(&target)
        && meta.file_type().is_symlink()
    {
        return Err(AppError::Other(
            "refusing to write restore-mode sentinel through a symlink".into(),
        ));
    }
    let tmp = data_dir.join(format!(
        "{RESTORE_MODE_SENTINEL}.tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let payload = serde_json::to_vec(&RestoreModeSentinelPayload {
        created_at_unix: unix_now_secs(),
    })
    .map_err(|e| AppError::Other(format!("encode restore sentinel: {e}")))?;
    let mut file = open_private_rw(&tmp)
        .map_err(|e| AppError::Other(format!("create restore sentinel temp: {e}")))?;
    file.set_len(0)
        .and_then(|()| file.write_all(&payload))
        .and_then(|()| file.sync_all())
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            AppError::Other(format!("write restore sentinel: {e}"))
        })?;
    drop(file);
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        AppError::Other(format!("install restore sentinel: {e}"))
    })?;
    Ok(())
}

/// Consume `.enter-restore-mode` once on boot. Refuses symlinks, deletes the
/// file immediately, and returns `true` only when the payload is valid and
/// younger than `RESTORE_SENTINEL_TTL_SECS`.
pub(crate) fn consume_restore_mode_sentinel(data_dir: &Path) -> bool {
    let target = data_dir.join(RESTORE_MODE_SENTINEL);
    let Ok(meta) = std::fs::symlink_metadata(&target) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        let _ = std::fs::remove_file(&target);
        return false;
    }
    let bytes = std::fs::read(&target).ok();
    let _ = std::fs::remove_file(&target);
    let Some(bytes) = bytes else {
        return false;
    };
    let Ok(payload) = serde_json::from_slice::<RestoreModeSentinelPayload>(&bytes) else {
        return false;
    };
    let now = unix_now_secs();
    payload.created_at_unix <= now.saturating_add(30)
        && now.saturating_sub(payload.created_at_unix) <= RESTORE_SENTINEL_TTL_SECS
}

/// True when `argv` contains the `--restore-mode` flag.
pub(crate) fn wants_restore_mode(argv: &[String]) -> bool {
    argv.iter().any(|a| a == RESTORE_MODE_FLAG)
}

/// Platform launcher matching Tauri's AppImage-aware relaunch selection.
pub(crate) fn resolve_relaunch_launcher() -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(appimage));
    }
    std::env::current_exe()
}

/// Strip `--restore-mode` and any prior `--relaunch-after-pid <pid> [--]`
/// trampoline arguments so the replacement instance boots cleanly into normal
/// mode.
pub(crate) fn filter_relaunch_args(args: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let s = args[i].to_string_lossy();
        if s == RESTORE_MODE_FLAG {
            i += 1;
            continue;
        }
        if s == RELAUNCH_AFTER_PID_FLAG {
            i += 2; // skip flag + pid
            if args.get(i).is_some_and(|a| a == "--") {
                i += 1;
            }
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

/// Build the argument vector for the `--relaunch-after-pid` trampoline.
///
/// When the exiting process was launched under `synthetic-native` with a
/// leading `--stage19-admission <manifest> <digest>` triplet, preserves that
/// triplet at position 0 so `main.rs`'s `synthetic_native::launch::prepare()`
/// admits the trampoline BEFORE `run_relaunch_trampoline_if_requested()` runs.
/// The forwarded tail after `--` carries the filtered normal-mode args (with
/// `--restore-mode` and any prior `--relaunch-after-pid` stripped).
pub(crate) fn build_relaunch_trampoline_args(
    raw_args: &[OsString],
    parent_pid: u32,
) -> Vec<OsString> {
    let filtered = filter_relaunch_args(raw_args);
    let mut out = Vec::with_capacity(filtered.len() + 6);
    if filtered.len() >= 3 && filtered[0] == "--stage19-admission" {
        out.extend_from_slice(&filtered[..3]);
    }
    out.push(OsString::from(RELAUNCH_AFTER_PID_FLAG));
    out.push(OsString::from(parent_pid.to_string()));
    if !filtered.is_empty() {
        out.push(OsString::from("--"));
        out.extend(filtered);
    }
    out
}

/// Parse `--relaunch-after-pid <pid> [-- <forwarded...>]` from process args
/// (ignoring any leading `--stage19-admission <manifest> <digest>` prefix
/// consumed earlier by `synthetic_native::launch::prepare()`).
pub(crate) fn parse_relaunch_trampoline_args(args: &[OsString]) -> Option<(u32, Vec<OsString>)> {
    let idx = args.iter().position(|a| a == RELAUNCH_AFTER_PID_FLAG)?;
    let pid_os = args.get(idx + 1)?;
    let parent_pid = pid_os.to_string_lossy().parse::<u32>().ok()?;
    let mut tail_start = idx + 2;
    if args.get(tail_start).is_some_and(|a| a == "--") {
        tail_start += 1;
    }
    let forwarded = filter_relaunch_args(&args[tail_start..]);
    Some((parent_pid, forwarded))
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, millis: u32) -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let wait = unsafe { WaitForSingleObject(handle, 0) };
    unsafe { CloseHandle(handle) };
    wait == WAIT_TIMEOUT
}

/// Wait for `parent_pid` to exit (releasing single-instance ownership) up to
/// `timeout`, then invoke `spawn_fn`. If the parent is still alive when
/// `timeout` expires, returns `Err(ErrorKind::TimedOut)` WITHOUT calling
/// `spawn_fn` so a replacement never races a live single-instance owner and
/// disappears.
pub(crate) fn relaunch_after_pid_with<F>(
    parent_pid: u32,
    timeout: Duration,
    spawn_fn: F,
) -> std::io::Result<()>
where
    F: FnOnce() -> std::io::Result<()>,
{
    let deadline = Instant::now() + timeout;
    while is_pid_alive(parent_pid) {
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "parent pid {parent_pid} remained alive past relaunch deadline; \
                     refusing to spawn replacement while single-instance ownership is held"
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    spawn_fn()
}

/// Pre-`run()` trampoline for exiting one-shot `--restore-mode` launches.
/// Returns `Some(exit_code)` when `--relaunch-after-pid <pid>` was passed
/// (taking ZERO leases, ZERO `AppState`, ZERO single-instance registration),
/// or `None` for normal execution.
pub fn run_relaunch_trampoline_if_requested() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let (parent_pid, forwarded) = parse_relaunch_trampoline_args(&args)?;
    let res = relaunch_after_pid_with(parent_pid, Duration::from_secs(15), || {
        let launcher = resolve_relaunch_launcher()?;
        std::process::Command::new(launcher)
            .args(&forwarded)
            .spawn()
            .map(|_| ())
    });
    Some(if res.is_ok() { 0 } else { 1 })
}

/// Return whether FerriScribe booted into Maintenance Restore Mode.
#[tauri::command]
pub fn get_restore_mode_state(state: tauri::State<'_, Arc<RestoreModeState>>) -> bool {
    state.is_active()
}

/// Offload `.enter-restore-mode` sentinel creation to the blocking pool and
/// run `on_err().await` (e.g. `ClosingLease::resume().await`) before returning
/// any error so `ExitGate` is never dropped ahead of frontier resumption.
async fn write_restore_mode_sentinel_with_cleanup<F, Fut>(
    data_dir: PathBuf,
    on_err: F,
) -> AppResult<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let res = tokio::task::spawn_blocking(move || write_restore_mode_sentinel(&data_dir))
        .await
        .map_err(super::join_err)
        .and_then(|r| r);
    if let Err(err) = res {
        on_err().await;
        return Err(err);
    }
    Ok(())
}

/// Coordinated transition from normal running mode into DB-free Maintenance
/// Restore Mode: runs `prepare_restart` (refusing while recording/exporting or
/// when unsaved edits cannot flush), writes the non-secret `.enter-restore-mode`
/// sentinel on the blocking pool, and restarts cleanly through the exit guard.
#[tauri::command]
pub async fn enter_restore_mode(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> AppResult<()> {
    let mut frontier = Some(super::edit_barrier::prepare_restart(&app, &state).await?);
    let data_dir = state.data_dir.clone();
    write_restore_mode_sentinel_with_cleanup(data_dir, || async {
        if let Some(lease) = frontier.take() {
            lease.resume().await;
        }
    })
    .await?;
    tracing::info!("entering Maintenance Restore Mode via coordinated restart");
    super::restart::mark_restarting();
    super::restart::flush_log_buffer();
    super::restart::rearm_exit_guard();
    if let Some(lease) = frontier.take() {
        lease.commit_and_forget();
    }
    app.restart()
}

/// Return the current recovery reason. The frontend invokes this on mount;
/// if `Some`, it renders the recovery dialog. Kept for backwards compatibility.
#[tauri::command]
pub fn get_database_recovery_state(state: tauri::State<'_, Arc<RecoveryState>>) -> Option<String> {
    state.get()
}

/// Return the typed recovery category + reason (`missing_key`,
/// `encryption_unavailable`, `already_held`).
#[tauri::command]
pub fn get_database_recovery_info(
    state: tauri::State<'_, Arc<RecoveryState>>,
) -> Option<RecoveryInfo> {
    state.get_info()
}

/// Atomically validate and reserve the shared recovery/exit gate so no
/// recovery/wipe/restore worker can start after an exit commits (closing the
/// check-then-exit TOCTOU race). Refuses when `AppState` is managed (normal
/// mode must use coordinated `restart_app` / quit) or when a recovery
/// operation already holds the gate.
pub(crate) fn reserve_recovery_exit_gate(
    app_state_managed: bool,
) -> AppResult<RecoveryInFlightGuard> {
    if app_state_managed {
        return Err(AppError::InvalidInput(
            "recovery restart/quit is only allowed outside normal app mode".into(),
        ));
    }
    RecoveryInFlightGuard::try_acquire()
}

/// Relaunch FerriScribe cleanly from recovery, fatal-error, or Maintenance
/// Restore Mode (where `AppState` is unmanaged). Atomically reserves the shared
/// recovery gate and keeps it closed permanently through termination.
///
/// One-shot `--restore-mode` guarantee:
/// - If `--restore-mode` is NOT in argv (e.g. entered via `.enter-restore-mode`
///   sentinel, already consumed at boot), calls Tauri's native `app.restart()`.
/// - If `--restore-mode` IS in argv, spawns the ordered `--relaunch-after-pid`
///   trampoline (with `APPIMAGE`-aware launcher selection and `--restore-mode`
///   stripped) and exits cleanly so single-instance ownership is guaranteed
///   released before replacement admission.
#[tauri::command]
pub fn restart_app_from_recovery(app: tauri::AppHandle) -> AppResult<()> {
    let gate = reserve_recovery_exit_gate(app.try_state::<AppState>().is_some())?;
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let has_restore_flag = raw_args.iter().any(|a| a == RESTORE_MODE_FLAG);

    if has_restore_flag {
        let launcher = resolve_relaunch_launcher()
            .map_err(|e| AppError::Other(format!("resolve relaunch binary: {e}")))?;
        let trampoline_args = build_relaunch_trampoline_args(&raw_args, std::process::id());
        std::process::Command::new(&launcher)
            .args(&trampoline_args)
            .spawn()
            .map_err(|e| AppError::Other(format!("spawn relaunch trampoline: {e}")))?;
        tracing::info!("relaunching FerriScribe from --restore-mode via ordered PID trampoline");
        crate::commands::restart::flush_log_buffer();
        crate::commands::restart::rearm_exit_guard();
        std::mem::forget(gate);
        app.exit(0);
        return Ok(());
    }

    tracing::info!("relaunching FerriScribe from recovery/fatal/restore boot shell");
    crate::commands::restart::flush_log_buffer();
    crate::commands::restart::rearm_exit_guard();
    // Committed termination: keep the gate closed permanently so no late
    // recovery command can start before process exit.
    std::mem::forget(gate);
    app.restart()
}

/// Quit FerriScribe cleanly from recovery or fatal-error boot mode (where
/// `AppState` is unmanaged). Atomically reserves the shared recovery gate and
/// keeps it closed permanently even after asynchronous `app.exit(0)` returns.
#[tauri::command]
pub fn quit_app_from_recovery(app: tauri::AppHandle) -> AppResult<()> {
    let gate = reserve_recovery_exit_gate(app.try_state::<AppState>().is_some())?;
    tracing::info!("exiting FerriScribe from recovery/fatal boot shell");
    crate::commands::restart::flush_log_buffer();
    crate::commands::restart::rearm_exit_guard();
    // Keep the gate closed after `app.exit(0)` returns asynchronously.
    std::mem::forget(gate);
    app.exit(0);
    Ok(())
}

/// Return the fatal initialization error, if any. The frontend invokes this on
/// mount alongside `get_database_recovery_state`; if `Some`, it renders the
/// fatal-error dialog. This replaces the old `panic!` on `InitError::Other`,
/// which under `panic = "abort"` (release) was a silent hard exit.
#[tauri::command]
pub fn get_fatal_error(state: tauri::State<'_, Arc<FatalErrorState>>) -> Option<String> {
    state.get()
}

/// Restore from a user-picked plaintext backup. Copies the file into place,
/// generates a new keychain key, and runs the encryption migration.
///
/// HONEST RESTART CONTRACT: after `Ok`, a FULL application process restart
/// is required — window reload is NOT Rust reinitialization. The recovery
/// commands deliberately do not claim a ready pool.
///
/// Everything runs on the blocking pool: the backup copy can be hundreds of
/// MB, the keychain round trips go through OS IPC, and the encryption
/// migration rewrites the whole DB — none of that belongs on the runtime.
#[tauri::command]
pub async fn recover_database_from_path(backup_path: String) -> AppResult<()> {
    // #9.12: run `backup.exists()` inside `spawn_blocking` so external/network
    // storage `stat()` never stalls Tokio async worker threads.
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let backup = PathBuf::from(&backup_path);
        if !backup.exists() {
            return Err(AppError::Other(format!(
                "backup file not found: {backup_path}"
            )));
        }
        let data_dir = data_dir()?;
        recover_database_from_path_at(&backup, &data_dir)
    })
    .await
    .map_err(|e| AppError::Other(format!("recovery task join: {e}")))?
}

/// Testable core of [`recover_database_from_path`] with the data dir
/// injected (the command resolves the real one; tests pass a tempdir so
/// they never touch the developer's actual DB or keychain state beyond the
/// keychain test mock).
///
/// D2 ordering contract (D1/D4/D7) — the ORIGINAL is never destroyed
/// before the replacement is safely preserved:
///
/// 1. AlreadyHeld shell: refuses a concurrent recovery command;
/// 2. acquire the ExclusiveMaintenance lease FIRST — Ready/AlreadyHeld
///    refuse before any filesystem/key work;
/// 3. park the original family (bind + preserve) via the FamilyTransition
///    coordinator so the previous DB/WAL/SHM association is retained;
/// 4. copy backup → `medical.db.recovery-tmp` in the data dir;
/// 5. fsync the copy (`File::sync_all`) so a crash right after the swap
///    never exposes a truncated DB;
/// 6. rename the tmp over `medical.db` (atomic on one filesystem);
/// 7. remove stale `db-shm`/`db-wal` sidecars — only AFTER the successful
///    rename, with explicit error propagation (never warn-only);
/// 8. run the encryption migration under the held lease.
///
/// On a copy/fsync/rename failure the tmp file is cleaned up and the error
/// returned with the existing DB untouched (the old code deleted the DB and
/// wiped the keychain BEFORE the copy — a failed copy destroyed the only
/// good copy of the data).
fn recover_database_from_path_at(
    backup: &std::path::Path,
    data_dir: &std::path::Path,
) -> AppResult<()> {
    // 1. AlreadyHeld shell.
    let _in_flight = RecoveryInFlightGuard::try_acquire()?;

    // 2. Lease FIRST — before any filesystem or key activity. Refuses when
    //    the app holds AppOwner (Ready) or another op holds maintenance.
    let maintenance = try_acquire_exclusive(data_dir, LeaseMode::ExclusiveMaintenance)
        .map_err(|e| AppError::Other(format!("acquire maintenance lease: {e}")))?;

    if !medical_db::encryption::is_plaintext_db(backup)
        .map_err(|e| AppError::Other(format!("inspect backup: {e}")))?
    {
        return Err(AppError::Other(
            "Selected file is not a plaintext SQLite database. Encrypted backups \
             cannot be restored without the original keychain entry."
                .into(),
        ));
    }

    // D6 key admission: read the primary account AFTER the secret-free
    // backup validation (invalid backups are refused with ZERO secret
    // access) but BEFORE the original family is parked or anything is
    // mutated. A pre-existing key here belongs to the original family
    // being replaced; it is preserved under the migration operation's
    // protected `old` account and the fresh candidate replaces it under
    // explicit recovery authority. The generation recheck inside
    // commit_keys still refuses if the primary changes between here and
    // the commit.
    let secrets = KeychainSecretStore;
    let admitted_primary = secrets
        .secret_get(PRIMARY_ACCOUNT)
        .map_err(|e| AppError::Other(format!("admit primary key: {e}")))?;

    std::fs::create_dir_all(data_dir)
        .map_err(|e| AppError::Other(format!("create data dir: {e}")))?;
    let db_path = data_dir.join("medical.db");
    // Clean up any abandoned plaintext staging files left by a prior crashed
    // recovery attempt before creating a fresh private staging file (#5).
    if let Ok(entries) = std::fs::read_dir(data_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(".recovery-staging-") {
                let _ = medical_security::file_crypto::shred_and_unlink(&entry.path());
            }
        }
    }

    // 3. Copy plaintext backup through verified no-follow descriptors into an
    //    exclusively created random 0600 sibling file (never inheriting source
    //    permissions or following a predictable symlink, #5), fsync, and keep
    //    it guarded by an RAII shredder so plaintext NEVER touches live
    //    `medical.db` and is always shredded on both success and failure.
    struct ShredFileGuard(PathBuf);
    impl Drop for ShredFileGuard {
        fn drop(&mut self) {
            let _ = medical_security::file_crypto::shred_and_unlink(&self.0);
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = self.0.as_os_str().to_os_string();
                sidecar.push(suffix);
                let _ = medical_security::file_crypto::shred_and_unlink(Path::new(&sidecar));
            }
        }
    }

    let tmp_path = data_dir.join(format!(
        ".recovery-staging-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let _shred_guard = ShredFileGuard(tmp_path.clone());
    let stage_res: std::io::Result<()> = (|| {
        let mut src = medical_security::secure_fs::open_readonly_nofollow(backup)?;
        let mut dst = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                use std::os::unix::io::AsRawFd;
                let f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&tmp_path)?;
                // SAFETY: `f` owns a valid open file descriptor.
                let _ = unsafe { libc::fchmod(f.as_raw_fd(), 0o600) };
                f
            }
            #[cfg(not(unix))]
            {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp_path)?
            }
        };
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        Ok(())
    })();
    if let Err(e) = stage_res {
        return Err(AppError::Other(format!("stage backup copy: {e}")));
    }

    // 4. Drive a single NativeRecovery FamilyTransition end-to-end: preserve
    //    the existing live family, export the staged plaintext copy directly
    //    into the encrypted replacement dir (verifying table row counts),
    //    park the original family + stale sidecars and atomically place the
    //    encrypted replacement, commit the fresh key under recovery authority,
    //    and finalize via `final_verify()`. Live `medical.db` is NEVER
    //    overwritten with plaintext, and the journal reaches `committed`.
    let outcome = medical_db::encryption::recover_plaintext_backup_with_authority(
        &tmp_path,
        &db_path,
        &maintenance,
        &secrets,
        PRIMARY_ACCOUNT,
        admitted_primary,
    )
    .map_err(|e| AppError::Other(format!("migration: {e}")))?;

    // Explicitly shred the staged plaintext copy now that encrypted placement
    // and verification succeeded.
    drop(_shred_guard);

    // Record PHI-free recovery audit entry in the newly encrypted database (#9).
    if let Ok(db) = medical_db::Database::open(&db_path, Some(outcome.db_key))
        && let Ok(conn) = db.conn()
    {
        let _ = medical_db::audit::AuditRepo::append(
            &conn,
            medical_db::audit::actions::RECOVERY_RUN,
            "user",
            "database/medical.db",
            Some("source=plaintext_path"),
        );
    }

    Ok(())
}

/// Wipe the encrypted DB and the keychain entry.
///
/// HONEST RESTART CONTRACT: after `Ok`, a FULL application process restart
/// is required — window reload is NOT Rust reinitialization. The recovery
/// commands deliberately do not claim a ready pool.
///
/// Uses the FamilyTransition coordinator to park the original family
/// before key removal (D7: never key-first/warn-only cleanup). Acquires
/// ExclusiveMaintenance lease to prove no app is running.
///
/// Runs on the blocking pool (keychain OS IPC + file removal), matching
/// [`recover_database_from_path`].
#[tauri::command]
pub async fn recover_database_wipe() -> AppResult<()> {
    let _in_flight = RecoveryInFlightGuard::try_acquire()?;
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let data_dir = data_dir()?;
        recover_database_wipe_at(&data_dir)
    })
    .await
    .map_err(|e| AppError::Other(format!("recovery task join: {e}")))?
}

/// Synchronous core of [`recover_database_wipe`] operating on an explicit
/// data directory. Split out (mirroring `recover_database_from_path_at`)
/// so the D7 park-before-key-removal ordering is provable on isolated
/// synthetic fixtures instead of the operator's real data directory.
fn recover_database_wipe_at(data_dir: &std::path::Path) -> AppResult<()> {
    let db_path = data_dir.join("medical.db");

    // D7: acquire ExclusiveMaintenance lease — refuse if any app
    // or maintenance tool is active.
    let _lease = medical_db::ownership::try_acquire_exclusive(
        data_dir,
        medical_db::ownership::LeaseMode::ExclusiveMaintenance,
    )
    .map_err(|e| AppError::Other(format!("cannot acquire maintenance lease: {e}")))?;

    // Use FamilyTransition to park the original family before
    // removing the key (D7: never key-first/cleanup-only).
    let mut transition = FamilyTransition::begin(data_dir, TransitionKind::Wipe)
        .map_err(|e| AppError::Other(format!("cannot begin wipe transition: {e}")))?;

    // Bind and preserve the original family.
    let members: [(&str, MemberRole); 3] = [
        ("medical.db", MemberRole::Main),
        ("medical.db-wal", MemberRole::Wal),
        ("medical.db-shm", MemberRole::Shm),
    ];
    transition
        .bind_destination(&members)
        .map_err(|e| AppError::Other(format!("bind destination: {e}")))?;
    transition
        .preserve_original()
        .map_err(|e| AppError::Other(format!("preserve originals: {e}")))?;

    // Now that the family is preserved/parked, remove the files and key.
    if db_path.exists() {
        std::fs::remove_file(&db_path).map_err(|e| AppError::Other(format!("remove db: {e}")))?;
    }
    // D4: propagate sidecar removal failures — never warn-only cleanup.
    for sidecar in [
        db_path.with_extension("db-shm"),
        db_path.with_extension("db-wal"),
    ] {
        if let Err(e) = std::fs::remove_file(&sidecar)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(AppError::Other(format!(
                "remove sidecar {}: {e}",
                sidecar.display()
            )));
        }
    }

    // Clean the keychain entry (after parking).
    medical_security::keychain::wipe_db_key()
        .map_err(|e| AppError::Other(format!("wipe keychain: {e}")))?;

    // Finalize the wipe transition so subsequent startup sees no nonterminal
    // journal and boots cleanly as a fresh install while keeping the preserved
    // original under `.ferriscribe-transitions/<op>/original/`.
    transition
        .commit_wipe()
        .map_err(|e| AppError::Other(format!("finalize wipe transition: {e}")))?;

    Ok(())
}

/// Returns the current encryption state of the on-disk database.
/// Frontend uses this to display the Settings → Database security panel.
#[tauri::command]
pub async fn database_encryption_status() -> AppResult<serde_json::Value> {
    // Resolve data_dir the same way AppState::initialize does (NOT via
    // tauri::AppHandle::path() which uses the bundle id). canonical_data_dir
    // is the single source of truth (A/DB07 canonical-identity rule).
    let data_dir = crate::state::canonical_data_dir();
    let db_path = data_dir.join("medical.db");

    // #9.12: Existence check, header read, keychain round trip, and retained
    // plaintext scan are all blocking I/O — keep them inside `spawn_blocking`.
    let status = tokio::task::spawn_blocking(move || -> AppResult<Option<(bool, bool, usize)>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let plaintext = medical_db::encryption::is_plaintext_db(&db_path)
            .map_err(|e| AppError::Other(format!("inspect: {e}")))?;
        let key_present = medical_security::keychain::get_db_key()
            .map(|opt| opt.is_some())
            .unwrap_or(false);
        let retained = medical_db::encryption::find_retained_plaintext_recovery_copies(&data_dir);
        Ok(Some((plaintext, key_present, retained.len())))
    })
    .await
    .map_err(|e| AppError::Other(format!("status task join: {e}")))??;

    let Some((plaintext, key_present, retained_plaintext_count)) = status else {
        return Ok(serde_json::json!({ "state": "no-database" }));
    };

    Ok(serde_json::json!({
        "state": if plaintext { "plaintext" } else { "encrypted" },
        "key_present": key_present,
        "retained_plaintext_recovery_count": retained_plaintext_count,
        "has_retained_plaintext_recovery": retained_plaintext_count > 0,
    }))
}

/// Explicitly retire (shred + unlink) retained plaintext recovery families left
/// under `.ferriscribe-transitions/` after a verified plaintext→encrypted
/// migration (#10). Refuses unless the live encrypted database is verified
/// readable with the durably persisted keychain key.
#[tauri::command]
pub async fn retire_plaintext_recovery_copies(
    state: tauri::State<'_, AppState>,
) -> AppResult<serde_json::Value> {
    let data_dir = crate::state::canonical_data_dir();
    let db_path = data_dir.join("medical.db");

    // Verify durable keychain readback AND live encrypted DB readability first.
    let key_opt = tokio::task::spawn_blocking(medical_security::keychain::get_db_key)
        .await
        .map_err(|e| AppError::Other(format!("keychain task join: {e}")))?
        .map_err(|e| AppError::Other(format!("keychain readback failed: {e}")))?;
    let Some(key) = key_opt else {
        return Err(AppError::Other(
            "refusing to retire plaintext recovery copies: database key not present in OS keychain"
                .into(),
        ));
    };
    let live_ok = tokio::task::spawn_blocking({
        let db_path = db_path.clone();
        move || -> bool {
            if medical_db::encryption::is_plaintext_db(&db_path).unwrap_or(true) {
                return false;
            }
            let Ok(conn) = rusqlite::Connection::open(&db_path) else {
                return false;
            };
            if medical_db::encryption::apply_pragma_key(&conn, &key).is_err() {
                return false;
            }
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
            .is_ok()
        }
    })
    .await
    .map_err(|e| AppError::Other(format!("verify live DB task join: {e}")))?;
    if !live_ok {
        return Err(AppError::Other(
            "refusing to retire plaintext recovery copies: live encrypted database failed verification"
                .into(),
        ));
    }

    let ownership_token = state._data_dir_ownership.ownership_token();
    let db = Arc::clone(&state.db);
    let retired = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        let retired = medical_db::encryption::retire_plaintext_recovery_copies_with_token(
            &data_dir,
            &ownership_token,
        )
        .map_err(|e| {
            AppError::Other(format!(
                "plaintext retirement failed: {}",
                e.phi_safe_category()
            ))
        })?;

        if let Ok(conn) = db.conn() {
            let _ = medical_db::audit::AuditRepo::append(
                &conn,
                medical_db::audit::actions::PLAINTEXT_RETIREMENT,
                "user",
                "database/plaintext_recovery",
                Some(&format!("retired_count={retired}")),
            );
        }
        Ok(retired)
    })
    .await
    .map_err(|e| AppError::Other(format!("plaintext retirement task join: {e}")))??;

    Ok(serde_json::json!({
        "retired_count": retired,
    }))
}

/// Resolve the same data directory used by `AppState::initialize` so the
/// recovery commands operate on the file the boot flow will read on the
/// next launch. Do NOT use `tauri::AppHandle::path().app_data_dir()` —
/// that resolves via the bundle identifier and would point at a different
/// directory.
fn data_dir() -> AppResult<PathBuf> {
    Ok(crate::state::canonical_data_dir())
}

// ── Unified GUI Restore Session Store & Commands (Wave 2 U2) ─────────────

enum RestoreSessionSource {
    Folder {
        path: PathBuf,
        source_kind: RestoreSourceKind,
    },
    Server {
        url: String,
        token: Zeroizing<String>,
        ca_pem: Option<String>,
        #[cfg(test)]
        loopback_test: bool,
    },
}

struct ActiveRestoreSession {
    session_id: String,
    created_at: Instant,
    source: RestoreSessionSource,
    wrapping_key: Zeroizing<[u8; 32]>,
}

/// In-memory expiring session store holding decoded restore credentials behind
/// an opaque UUIDv4 `sessionId` (15-min TTL, max 1 session, zero disk writes).
/// Always managed by Tauri (no `AppState` dependency) so Maintenance Restore
/// Mode, Recovery Dialog, and Fatal Error Dialog share one session contract.
///
/// Actively schedules session-specific timed eviction so an idle preview
/// drops and zeroizes its wrapping key and server token at TTL even if no
/// subsequent IPC command ever arrives.
pub struct RestoreSessionStore {
    slot: Arc<Mutex<Option<ActiveRestoreSession>>>,
    ttl: Duration,
}

impl Default for RestoreSessionStore {
    fn default() -> Self {
        Self::with_ttl(RESTORE_SESSION_TTL)
    }
}

impl RestoreSessionStore {
    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self {
            slot: Arc::new(Mutex::new(None)),
            ttl,
        }
    }

    fn schedule_eviction(&self, session_id: String) {
        let slot = Arc::clone(&self.slot);
        let ttl = self.ttl;
        let evict = move || {
            if let Ok(mut guard) = slot.lock()
                && guard
                    .as_ref()
                    .is_some_and(|s| s.session_id == session_id && s.created_at.elapsed() >= ttl)
            {
                // Dropping the session zeroizes `wrapping_key` and `token`.
                *guard = None;
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                tokio::time::sleep(ttl).await;
                evict();
            });
        } else {
            let _ = std::thread::Builder::new()
                .name("restore-session-evict".into())
                .spawn(move || {
                    std::thread::sleep(ttl);
                    evict();
                });
        }
    }

    #[cfg(test)]
    fn has_active_session(&self) -> bool {
        self.slot.lock().is_ok_and(|g| g.is_some())
    }

    fn put(&self, source: RestoreSessionSource, wrapping_key: Zeroizing<[u8; 32]>) -> String {
        let session_id = uuid::Uuid::new_v4().to_string();
        if let Ok(mut slot) = self.slot.lock() {
            // Replacing drops and zeroizes any previous session immediately.
            *slot = Some(ActiveRestoreSession {
                session_id: session_id.clone(),
                created_at: Instant::now(),
                source,
                wrapping_key,
            });
        }
        self.schedule_eviction(session_id.clone());
        session_id
    }

    fn cancel(&self, session_id: &str) {
        if let Ok(mut slot) = self.slot.lock() {
            let expired_or_match = slot
                .as_ref()
                .is_some_and(|s| s.session_id == session_id || s.created_at.elapsed() >= self.ttl);
            if expired_or_match {
                *slot = None;
            }
        }
    }

    fn take(&self, session_id: &str) -> AppResult<ActiveRestoreSession> {
        let mut slot = self
            .slot
            .lock()
            .map_err(|_| AppError::Other("restore session lock poisoned".into()))?;
        let Some(session) = slot.take() else {
            return Err(AppError::InvalidInput(
                "Restore session expired or was cancelled — unlock your backup again.".into(),
            ));
        };
        if session.created_at.elapsed() >= self.ttl {
            return Err(AppError::InvalidInput(
                "Restore session expired after 15 minutes — unlock your backup again.".into(),
            ));
        }
        if session.session_id != session_id {
            // Put back the different active session if still valid.
            *slot = Some(session);
            return Err(AppError::InvalidInput(
                "Restore session mismatch — unlock your backup again.".into(),
            ));
        }
        Ok(session)
    }

    fn put_back_if_valid(&self, session: ActiveRestoreSession) {
        if session.created_at.elapsed() < self.ttl
            && let Ok(mut slot) = self.slot.lock()
            && slot.is_none()
        {
            *slot = Some(session);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreInspectionDto {
    pub session_id: String,
    pub source_kind: String,
    pub snapshots: Vec<RestoreSnapshotSummary>,
    #[serde(default)]
    pub skipped_snapshots: Vec<restore_flow::UnreadableSnapshotSummary>,
    pub live_data_state: String,
    pub existing_recording_count: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreExecuteResultDto {
    pub snapshot_id: String,
    pub files_restored: u64,
    pub recording_files: u64,
    pub qualification: String,
    #[serde(default)]
    pub keystore_skipped: bool,
    #[serde(default)]
    pub storage_path_reset: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RestoreProgressPayload {
    phase: &'static str,
    message: String,
}

fn live_state_to_dto(state: &LiveDestinationState) -> (&'static str, Option<u64>) {
    match state {
        LiveDestinationState::Empty => ("empty", None),
        LiveDestinationState::EmptyWithResidualKey => ("empty_with_residual_key", None),
        LiveDestinationState::FreshZeroNotes => ("fresh_zero_notes", Some(0)),
        LiveDestinationState::HasExistingData { recording_count } => {
            ("has_existing_data", *recording_count)
        }
        LiveDestinationState::LockedOrUnreadable => ("locked_or_unreadable", None),
    }
}

/// Expand a leading `~/` to the user's home directory.
fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(input)
}

/// Validate and bounded-read a user-supplied recovery key escrow file before
/// parsing: expands `~/`, enforces `validate_user_path`, rejects symlinks and
/// non-regular files (directories, FIFOs, devices), checks `<= 64 KiB` on both
/// `symlink_metadata` and a bounded `.take()` read, then delegates to
/// `escrow::read_key_from_artifact`.
fn read_restore_key_file_validated(raw_path: &str) -> AppResult<Zeroizing<[u8; 32]>> {
    use std::io::Read;

    let expanded = expand_tilde(raw_path);
    let validated = crate::commands::validate_user_path(&expanded.to_string_lossy())?;
    let sym_meta = std::fs::symlink_metadata(&validated)
        .map_err(|e| AppError::InvalidInput(format!("Could not inspect recovery key file: {e}")))?;
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return Err(AppError::InvalidInput(
            "Recovery key path must be a regular file.".into(),
        ));
    }
    if sym_meta.len() > MAX_ESCROW_ARTIFACT_BYTES {
        return Err(AppError::InvalidInput(format!(
            "Recovery key file exceeds the {} KiB size limit.",
            MAX_ESCROW_ARTIFACT_BYTES / 1024
        )));
    }
    let file = medical_security::secure_fs::open_readonly_nofollow(&validated)
        .map_err(|e| AppError::InvalidInput(format!("Could not open recovery key file: {e}")))?;
    let fd_meta = file
        .metadata()
        .map_err(|e| AppError::InvalidInput(format!("Could not inspect recovery key file: {e}")))?;
    if !fd_meta.is_file() {
        return Err(AppError::InvalidInput(
            "Recovery key path must be a regular file.".into(),
        ));
    }
    // Bounded stream check: catches pseudo-files reporting len == 0 or files
    // growing past the cap before escrow parsing runs.
    let mut bounded = Zeroizing::new(Vec::new());
    file.take(MAX_ESCROW_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bounded)
        .map_err(|e| AppError::InvalidInput(format!("Could not read recovery key file: {e}")))?;
    if bounded.len() as u64 > MAX_ESCROW_ARTIFACT_BYTES {
        return Err(AppError::InvalidInput(format!(
            "Recovery key file exceeds the {} KiB size limit.",
            MAX_ESCROW_ARTIFACT_BYTES / 1024
        )));
    }
    drop(bounded);

    let key = escrow::read_key_from_artifact(&validated)
        .map_err(|e| AppError::InvalidInput(format!("Could not read recovery key file: {e}")))?;
    Ok(Zeroizing::new(key))
}

fn decode_restore_key(
    key_file_path: Option<String>,
    key_hex: Option<String>,
    check_code: Option<String>,
) -> AppResult<Zeroizing<[u8; 32]>> {
    let key_hex = key_hex.map(Zeroizing::new);
    if let Some(file_path) = key_file_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return read_restore_key_file_validated(file_path);
    }
    if let Some(hex) = key_hex
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let key = escrow::parse_key_hex_flexible(hex, check_code.as_deref())
            .map_err(|e| AppError::InvalidInput(format!("{e}")))?;
        return Ok(Zeroizing::new(key));
    }
    Err(AppError::InvalidInput(
        "Provide either a recovery key file (.escrow / .txt) or your 64-character recovery key."
            .into(),
    ))
}

fn normalize_https_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn resolve_server_ca_pem(
    url: &str,
    qualification_json: Option<&str>,
    ca_pem: Option<&str>,
) -> AppResult<Option<String>> {
    let qual_pem = match qualification_json.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let parsed = medical_backup::source_remote::parse_qualification_json(raw)
                .map_err(|e| AppError::InvalidInput(format!("Invalid trust export JSON: {e}")))?;
            if normalize_https_url(&parsed.target_url) != normalize_https_url(url) {
                return Err(AppError::InvalidInput(
                    "The imported trust export belongs to a different Backup Server URL.".into(),
                ));
            }
            parsed
                .trust_root_pem
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
        }
        None => None,
    };
    let explicit_pem = ca_pem
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let effective = match (qual_pem, explicit_pem) {
        (Some(a), Some(b)) if a != b => {
            return Err(AppError::InvalidInput(
                "Trust export certificate and uploaded custom CA certificate do not match.".into(),
            ));
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    if let Some(ref pem) = effective {
        reqwest::Certificate::from_pem(pem.as_bytes())
            .map_err(|e| AppError::InvalidInput(format!("Invalid CA certificate PEM: {e}")))?;
    }
    Ok(effective)
}

fn build_checked_restore_client(
    url: &str,
    token: &str,
    ca_pem: Option<&str>,
    staging_dir: &Path,
    #[cfg(test)] loopback_test: bool,
) -> AppResult<BackupClient> {
    #[cfg(test)]
    if loopback_test {
        return BackupClient::qualified_loopback_test(url, token)
            .map_err(|e| AppError::Config(format!("restore client setup failed: {e}")));
    }
    if let Some(pem) = ca_pem {
        use std::io::Write;
        let pem_path = staging_dir.join("ca-trust-root.pem");
        let mut f = open_private_rw(&pem_path)
            .map_err(|e| AppError::Other(format!("stage trust root: {e}")))?;
        f.set_len(0)
            .and_then(|()| f.write_all(pem.as_bytes()))
            .and_then(|()| f.sync_all())
            .map_err(|e| AppError::Other(format!("write staged trust root: {e}")))?;
        drop(f);
        BackupClient::qualified_production_with_trust_root(url, token, &pem_path)
            .map_err(|e| AppError::Config(format!("Backup Server connection setup failed: {e}")))
    } else {
        BackupClient::qualified_production(url, token)
            .map_err(|e| AppError::Config(format!("Backup Server connection setup failed: {e}")))
    }
}

fn preview_live_data(data_dir: &Path) -> (String, Option<u64>) {
    let existing_key = medical_security::keychain::get_db_key().ok().flatten();
    let state = restore_flow::inspect_live_destination(data_dir, existing_key);
    let (label, count) = live_state_to_dto(&state);
    (label.to_string(), count)
}

fn inspect_folder_inner(
    sessions: &RestoreSessionStore,
    data_dir: &Path,
    source_path: &str,
    key_file_path: Option<String>,
    key_hex: Option<String>,
    check_code: Option<String>,
) -> AppResult<RestoreInspectionDto> {
    let trimmed = source_path.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput(
            "Choose a backup folder or USB drive first.".into(),
        ));
    }
    let wrapping_key = decode_restore_key(key_file_path, key_hex, check_code)?;
    let source = PathBuf::from(trimmed);
    let preview = restore_flow::inspect_restore_source(&source, &wrapping_key)
        .map_err(|e| AppError::InvalidInput(format!("{e}")))?;
    let (live_data_state, existing_recording_count) = preview_live_data(data_dir);
    let source_kind_str = match preview.source_kind {
        RestoreSourceKind::FolderStore => "folderStore",
        RestoreSourceKind::SnapshotDir => "snapshotDir",
    };
    let session_id = sessions.put(
        RestoreSessionSource::Folder {
            path: source,
            source_kind: preview.source_kind,
        },
        wrapping_key,
    );
    Ok(RestoreInspectionDto {
        session_id,
        source_kind: source_kind_str.to_string(),
        snapshots: preview.snapshots,
        skipped_snapshots: preview.skipped_snapshots,
        live_data_state,
        existing_recording_count,
    })
}

#[allow(clippy::too_many_arguments)]
async fn inspect_server_inner(
    sessions: &RestoreSessionStore,
    data_dir: &Path,
    url: String,
    token: String,
    qualification_json: Option<String>,
    ca_pem: Option<String>,
    key_file_path: Option<String>,
    key_hex: Option<String>,
    check_code: Option<String>,
    #[cfg(test)] loopback_test: bool,
) -> AppResult<RestoreInspectionDto> {
    // Wrap the incoming String allocation in Zeroizing BEFORE any trimming so
    // both the original raw buffer and any normalized copy are wiped on drop.
    let mut token = Zeroizing::new(token);
    if token.trim().len() != token.len() {
        let normalized = Zeroizing::new(token.trim().to_string());
        token = normalized;
    }
    let url = url.trim().to_string();
    if url.is_empty() || token.is_empty() {
        return Err(AppError::InvalidInput(
            "Backup Server URL and access token are required.".into(),
        ));
    }
    let effective_ca =
        resolve_server_ca_pem(&url, qualification_json.as_deref(), ca_pem.as_deref())?;
    // Offload recovery-key file I/O, staging lock creation, and CA PEM staging
    // onto the blocking pool so Tokio async workers are never stalled.
    let data_dir_for_setup = data_dir.to_path_buf();
    let url_for_setup = url.clone();
    let token_for_setup = Zeroizing::new(token.as_str().to_string());
    let ca_for_setup = effective_ca.clone();
    let (wrapping_key, client) = tokio::task::spawn_blocking(move || {
        let wrapping_key = decode_restore_key(key_file_path, key_hex, check_code)?;
        let staging = LockedStagingDir::create_in(&data_dir_for_setup, ".restore-staging-")?;
        let client = build_checked_restore_client(
            &url_for_setup,
            token_for_setup.as_str(),
            ca_for_setup.as_deref(),
            staging.path(),
            #[cfg(test)]
            loopback_test,
        )?;
        // `staging` drops here on the blocking thread after `build_checked_restore_client`
        // has eagerly read `ca-trust-root.pem` into memory.
        drop(staging);
        Ok::<_, AppError>((wrapping_key, client))
    })
    .await
    .map_err(|e| AppError::Other(format!("server inspect setup task join: {e}")))??;

    let mut receipts = client
        .list_snapshots()
        .await
        .map_err(|e| AppError::Config(format!("Could not list snapshots from server: {e}")))?;
    receipts.sort_by_key(|r| std::cmp::Reverse(r.created_at));
    receipts.truncate(MAX_PREVIEW_SNAPSHOTS);
    if receipts.is_empty() {
        return Err(AppError::InvalidInput(
            "No completed snapshots were found on that Backup Server.".into(),
        ));
    }

    let mut fetched_manifests = Vec::with_capacity(receipts.len());
    let mut fetch_skipped: Vec<restore_flow::UnreadableSnapshotSummary> = Vec::new();
    let mut first_fetch_err: Option<String> = None;
    for receipt in receipts {
        match client
            .fetch_snapshot_file_bounded(
                &receipt.snapshot_id,
                MANIFEST_FILE,
                MAX_REMOTE_MANIFEST_BYTES,
            )
            .await
        {
            Ok(manifest_bytes) => fetched_manifests.push((receipt, manifest_bytes)),
            Err(e) => {
                fetch_skipped.push(restore_flow::UnreadableSnapshotSummary {
                    snapshot_id: receipt.snapshot_id,
                    created_at: Some(receipt.created_at),
                    reason: "Could not download backup metadata from server".into(),
                });
                if first_fetch_err.is_none() {
                    first_fetch_err = Some(format!(
                        "Could not fetch snapshot metadata from server: {e}"
                    ));
                }
            }
        }
    }

    // Offload manifest decryption + keychain/SQLCipher live-destination preview
    // onto the blocking pool.
    let data_dir_for_preview = data_dir.to_path_buf();
    let key_for_preview = Zeroizing::new(*wrapping_key);
    let (snapshots, skipped_snapshots, (live_data_state, existing_recording_count)) =
        tokio::task::spawn_blocking(move || -> AppResult<_> {
            let mut snapshots = Vec::with_capacity(fetched_manifests.len());
            let mut skipped = fetch_skipped;
            let mut verif_err: Option<String> = None;
            let mut other_err: Option<String> = None;
            for (receipt, manifest_bytes) in &fetched_manifests {
                match restore_flow::summarize_snapshot_metadata(
                    receipt,
                    manifest_bytes,
                    &key_for_preview,
                ) {
                    Ok(summary) => snapshots.push(summary),
                    Err(e) => {
                        skipped.push(restore_flow::UnreadableSnapshotSummary {
                            snapshot_id: receipt.snapshot_id.clone(),
                            created_at: Some(receipt.created_at),
                            reason: restore_flow::classify_unreadable_snapshot_reason(&e)
                                .to_string(),
                        });
                        if matches!(e, medical_backup::BackupError::Verification(_)) {
                            if verif_err.is_none() {
                                verif_err = Some(format!("{e}"));
                            }
                        } else if other_err.is_none() {
                            other_err = Some(format!("{e}"));
                        }
                    }
                }
            }
            if snapshots.is_empty() {
                if let Some(msg) = verif_err.or(other_err) {
                    return Err(AppError::InvalidInput(msg));
                }
                return Err(AppError::Config(first_fetch_err.unwrap_or_else(|| {
                    "No readable snapshots could be unlocked on that Backup Server.".into()
                })));
            }
            let live = preview_live_data(&data_dir_for_preview);
            Ok((snapshots, skipped, live))
        })
        .await
        .map_err(|e| AppError::Other(format!("server inspect preview task join: {e}")))??;
    let session_id = sessions.put(
        RestoreSessionSource::Server {
            url,
            token,
            ca_pem: effective_ca,
            #[cfg(test)]
            loopback_test,
        },
        wrapping_key,
    );
    Ok(RestoreInspectionDto {
        session_id,
        source_kind: "server".to_string(),
        snapshots,
        skipped_snapshots,
        live_data_state,
        existing_recording_count,
    })
}

/// Inspect a local USB drive, backup folder, or single snapshot directory
/// using the supplied recovery key, creating an expiring backend session
/// (`sessionId`) so Step 3 never needs secrets round-tripped from JS.
#[tauri::command]
pub async fn backup_restore_inspect_folder(
    sessions: tauri::State<'_, Arc<RestoreSessionStore>>,
    source_path: String,
    key_file_path: Option<String>,
    key_hex: Option<String>,
    check_code: Option<String>,
) -> AppResult<RestoreInspectionDto> {
    let sessions = Arc::clone(&sessions);
    tokio::task::spawn_blocking(move || {
        let data_dir = data_dir()?;
        inspect_folder_inner(
            &sessions,
            &data_dir,
            &source_path,
            key_file_path,
            key_hex,
            check_code,
        )
    })
    .await
    .map_err(|e| AppError::Other(format!("restore inspect task: {e}")))?
}

/// Inspect a remote Backup Server (HTTPS + optional Clinic IT trust export or
/// custom CA PEM) using checked TLS constructors ONLY, creating an expiring
/// backend session (`sessionId`).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn backup_restore_inspect_server(
    sessions: tauri::State<'_, Arc<RestoreSessionStore>>,
    url: String,
    token: String,
    qualification_json: Option<String>,
    ca_pem: Option<String>,
    key_file_path: Option<String>,
    key_hex: Option<String>,
    check_code: Option<String>,
) -> AppResult<RestoreInspectionDto> {
    let data_dir = data_dir()?;
    inspect_server_inner(
        &sessions,
        &data_dir,
        url,
        token,
        qualification_json,
        ca_pem,
        key_file_path,
        key_hex,
        check_code,
        #[cfg(test)]
        false,
    )
    .await
}

/// Drop and zeroize an active restore inspection session immediately.
#[tauri::command]
pub fn backup_restore_cancel(
    sessions: tauri::State<'_, Arc<RestoreSessionStore>>,
    session_id: String,
) -> AppResult<()> {
    sessions.cancel(&session_id);
    Ok(())
}

fn validate_snapshot_id_arg(id: &str) -> AppResult<()> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && !id.eq_ignore_ascii_case("blobs")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(AppError::InvalidInput("Invalid snapshot ID.".into()))
    }
}

fn canonical_live_dir_matches(dest: &Path, expected_live: &Path) -> Result<bool, String> {
    #[cfg(all(unix, feature = "synthetic-native"))]
    {
        let _ = expected_live;
        medical_backup::synthetic_native::live_dir(dest)
    }
    #[cfg(not(all(unix, feature = "synthetic-native")))]
    {
        let a = std::fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf());
        let b =
            std::fs::canonicalize(expected_live).unwrap_or_else(|_| expected_live.to_path_buf());
        Ok(a == b)
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_restore_inner<FEmit>(
    app_state_managed: bool,
    sessions: &RestoreSessionStore,
    data_dir: &Path,
    session_id: &str,
    snapshot_id: &str,
    confirm_replace_existing: bool,
    mut emit_progress: FEmit,
) -> AppResult<RestoreExecuteResultDto>
where
    FEmit: FnMut(&'static str, String),
{
    if app_state_managed {
        return Err(AppError::InvalidInput(
            "Restore can only run in Maintenance Restore Mode or startup recovery (close live database first).".into(),
        ));
    }
    validate_snapshot_id_arg(snapshot_id)?;
    let _in_flight = RecoveryInFlightGuard::try_acquire()?;
    let session = sessions.take(session_id)?;

    let data_dir_for_staging = data_dir.to_path_buf();
    let staging = tokio::task::spawn_blocking(move || {
        LockedStagingDir::create_in(&data_dir_for_staging, ".restore-staging-")
    })
    .await
    .map_err(|e| AppError::Other(format!("restore staging task join: {e}")))??;
    emit_progress(
        "preparing",
        "Preparing encrypted backup for verification…".into(),
    );

    let snapshot_dir_res: AppResult<PathBuf> = match &session.source {
        RestoreSessionSource::Folder { path, source_kind } => match source_kind {
            RestoreSourceKind::SnapshotDir => Ok(path.clone()),
            RestoreSourceKind::FolderStore => {
                let path = path.clone();
                let snap_id = snapshot_id.to_string();
                let out_dir = staging.path().to_path_buf();
                let key = Zeroizing::new(*session.wrapping_key);
                tokio::task::spawn_blocking(move || {
                    medical_backup::store::assemble_from_folder(
                        &path,
                        Some(&snap_id),
                        &out_dir,
                        &key,
                    )
                    .map_err(|e| {
                        AppError::Other(format!(
                            "Could not prepare backup snapshot ({})",
                            e.phi_safe_category()
                        ))
                    })
                })
                .await
                .map_err(|e| AppError::Other(format!("assemble task: {e}")))?
            }
        },
        RestoreSessionSource::Server {
            url,
            token,
            ca_pem,
            #[cfg(test)]
            loopback_test,
        } => {
            emit_progress(
                "preparing",
                "Downloading and verifying encrypted backup from server…".into(),
            );
            let url_owned = url.clone();
            let token_owned = Zeroizing::new(token.as_str().to_string());
            let ca_owned = ca_pem.clone();
            let staging_path = staging.path().to_path_buf();
            #[cfg(test)]
            let loopback_flag = *loopback_test;
            let client = tokio::task::spawn_blocking(move || {
                build_checked_restore_client(
                    &url_owned,
                    token_owned.as_str(),
                    ca_owned.as_deref(),
                    &staging_path,
                    #[cfg(test)]
                    loopback_flag,
                )
            })
            .await
            .map_err(|e| AppError::Other(format!("restore client task join: {e}")))??;
            client
                .pull_snapshot(Some(snapshot_id), staging.path(), &session.wrapping_key)
                .await
                .map_err(|e| {
                    AppError::Other(format!("Could not download snapshot from server: {e}"))
                })
        }
    };

    let snapshot_dir = match snapshot_dir_res {
        Ok(dir) => dir,
        Err(e) => {
            let _ = tokio::task::spawn_blocking(move || drop(staging)).await;
            sessions.put_back_if_valid(session);
            return Err(e);
        }
    };

    emit_progress(
        "verifying",
        "Verifying backup integrity and destination safety…".into(),
    );
    emit_progress(
        "restoring",
        "Restoring clinical notes, recordings, and encryption key…".into(),
    );

    let dest_owned = data_dir.to_path_buf();
    let expected_live = data_dir.to_path_buf();
    let wrapping = Zeroizing::new(*session.wrapping_key);
    // Offload synchronous multi-GB file/SQLCipher/keychain restore I/O (and
    // staging cleanup on drop) onto a dedicated blocking thread so Tokio async
    // workers stay responsive.
    let restore_res = tokio::task::spawn_blocking(move || {
        let _staging = staging;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                medical_backup::BackupError::Setup(format!("restore worker runtime: {e}"))
            })?;
        rt.block_on(restore_flow::restore_with_transition_with_admission(
            &snapshot_dir,
            &wrapping,
            &dest_owned,
            KeyInstall::IfAbsentOrEqual,
            false,
            &|candidate| canonical_live_dir_matches(candidate, &expected_live),
            &RestoreFaultHooks::none(),
            move |_dest, _existing_key, live_state| match live_state {
                LiveDestinationState::Empty => Ok(RestoreAdmissionDecision {
                    replace_dest: false,
                    key_mode: KeyInstall::IfAbsentOrEqual,
                }),
                LiveDestinationState::FreshZeroNotes => Ok(RestoreAdmissionDecision {
                    replace_dest: true,
                    key_mode: KeyInstall::Overwrite,
                }),
                LiveDestinationState::EmptyWithResidualKey
                | LiveDestinationState::HasExistingData { .. }
                | LiveDestinationState::LockedOrUnreadable => {
                    if confirm_replace_existing {
                        Ok(RestoreAdmissionDecision {
                            replace_dest: true,
                            key_mode: KeyInstall::Overwrite,
                        })
                    } else {
                        Err(medical_backup::BackupError::Setup(
                            "CONFIRMATION_REQUIRED: this computer has existing data or a residual \
                             encryption key — confirm replacement to continue"
                                .into(),
                        ))
                    }
                }
            },
        ))
    })
    .await
    .map_err(|e| AppError::Other(format!("restore task join: {e}")))?;

    match restore_res {
        Ok(summary) => {
            emit_progress("done", "Restore verified and complete.".into());
            // Session drops and zeroizes here on completion.
            Ok(RestoreExecuteResultDto {
                snapshot_id: summary.snapshot_id,
                files_restored: summary.files_restored,
                recording_files: summary.recording_files,
                qualification: summary.qualification,
                keystore_skipped: summary.keystore_skipped,
                storage_path_reset: summary.storage_path_reset,
            })
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("CONFIRMATION_REQUIRED") {
                // Keep session alive so user can check the confirmation box without re-entering key.
                sessions.put_back_if_valid(session);
                return Err(AppError::InvalidInput(msg));
            }
            // Any other error: keep session within TTL for retry (user can cancel to zeroize).
            // Sanitize database/IO details before crossing IPC to recovery UI (#42).
            let safe_msg = match &e {
                medical_backup::BackupError::Verification(v) => v.clone(),
                medical_backup::BackupError::Setup(s) => s.clone(),
                medical_backup::BackupError::Format(f) => f.clone(),
                other => format!("Backup restore failed ({}).", other.phi_safe_category()),
            };
            sessions.put_back_if_valid(session);
            Err(AppError::Other(safe_msg))
        }
    }
}

/// Execute a verified restore using an opaque `sessionId` (ZERO secrets passed
/// from JS). Strictly refuses when `AppState` is managed, holds
/// `RecoveryInFlightGuard`, stages into a lock-protected `data_dir/.restore-staging-*`
/// dir, and revalidates destination/keychain state under the held
/// `ExclusiveMaintenance` lease before any mutation.
#[tauri::command]
pub async fn backup_restore_execute(
    app: tauri::AppHandle,
    sessions: tauri::State<'_, Arc<RestoreSessionStore>>,
    session_id: String,
    snapshot_id: String,
    confirm_replace_existing: bool,
) -> AppResult<RestoreExecuteResultDto> {
    let app_state_managed = app.try_state::<AppState>().is_some();
    let data_dir = data_dir()?;
    execute_restore_inner(
        app_state_managed,
        &sessions,
        &data_dir,
        &session_id,
        &snapshot_id,
        confirm_replace_existing,
        |phase, message| {
            let _ = app.emit(
                "restore-progress",
                RestoreProgressPayload { phase, message },
            );
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_security::keychain::{TestProvider, with_test_provider};

    /// The production code serializes recovery commands through the global
    /// `RECOVERY_IN_FLIGHT` guard; concurrent tests would trip it in each
    /// other nondeterministically. Serialize these tests the same way the
    /// keychain mock does (static mutex), without adding a dependency.
    static RECOVERY_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Fixture: a real plaintext SQLite file (valid header, one table) —
    /// what `is_plaintext_db` expects a user-picked backup to look like.
    fn plaintext_sqlite_file(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("backup.db");
        let conn = rusqlite::Connection::open(&path).expect("create plaintext db");
        conn.execute_batch("CREATE TABLE probe(x); INSERT INTO probe VALUES (42);")
            .expect("seed backup");
        drop(conn);
        assert!(
            medical_db::encryption::is_plaintext_db(&path).expect("inspect"),
            "fixture must pass the is_plaintext gate"
        );
        path
    }

    /// A failed copy must leave the existing DB untouched and no tmp file
    /// behind. The failure is driven deterministically by making the data
    /// dir read-only (the backup still passes the is_plaintext check — it
    /// only needs read permission). Unix-only: the chmod trick does not
    /// apply on Windows filesystems.
    #[cfg(unix)]
    #[test]
    fn failed_copy_leaves_existing_db_intact_and_no_tmp() {
        use std::os::unix::fs::PermissionsExt;

        // Serialize against the other recovery tests (global in-flight
        // guard) and isolate the D6 key-admission read from whatever mock
        // another concurrent test happens to hold.
        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _mock = crate::testutil::KeychainMockGuard::empty();

        let tmp = tempfile::tempdir().expect("tempdir");
        let backup = plaintext_sqlite_file(tmp.path());
        let db_path = tmp.path().join("medical.db");
        std::fs::write(&db_path, b"pre-existing encrypted-ish bytes").expect("seed live db");

        // Read-only data dir: create_dir_all no-ops on the existing dir,
        // the tmp-file copy fails with EACCES (deterministic for non-root).
        let original_mode = std::fs::metadata(tmp.path())
            .expect("data dir metadata")
            .permissions()
            .mode();
        let mut perms = std::fs::metadata(tmp.path())
            .expect("data dir metadata")
            .permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(tmp.path(), perms).expect("chmod read-only");

        let result = recover_database_from_path_at(&backup, tmp.path());

        // Restore writability so the tempdir can clean itself up.
        let mut perms = std::fs::metadata(tmp.path())
            .expect("data dir metadata")
            .permissions();
        perms.set_mode(original_mode);
        std::fs::set_permissions(tmp.path(), perms).expect("chmod restore");

        assert!(result.is_err(), "copy into a read-only dir must fail");
        assert_eq!(
            std::fs::read(&db_path).expect("original still readable"),
            b"pre-existing encrypted-ish bytes",
            "a failed copy must leave the existing DB untouched"
        );
        assert!(
            !tmp.path().join("medical.db.recovery-tmp").exists(),
            "failed copy must clean up its tmp file"
        );
    }

    /// The success path: the backup is swapped in (tmp gone), stale
    /// sidecars are removed, and the result is migrated to an encrypted DB
    /// under the keychain mock's fresh key.
    #[test]
    fn successful_recovery_swaps_db_and_migrates_to_encrypted() {
        // Serialize against the other recovery tests (global in-flight
        // guard — a concurrent holder makes this test's admission refuse).
        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Keychain isolation: the admit + get_or_create round trips route
        // through the mock, never the developer's real keychain.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0x99u8; 32]);

        let tmp = tempfile::tempdir().expect("tempdir");
        let backup = plaintext_sqlite_file(tmp.path());
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).expect("data dir");
        // A stale "previous" DB + sidecar — both replaced/cleared by the
        // recovery.
        std::fs::write(data.join("medical.db"), b"old").expect("old db");
        std::fs::write(data.join("medical.db-wal"), b"stale wal").expect("stale wal");

        recover_database_from_path_at(&backup, &data).expect("recovery succeeds");

        assert!(
            !data.join("medical.db.recovery-tmp").exists(),
            "tmp copy renamed into place"
        );
        assert!(
            !data.join("medical.db-wal").exists(),
            "stale sidecar removed after the swap"
        );
        assert!(
            !medical_db::encryption::is_plaintext_db(&data.join("medical.db"))
                .expect("inspect result"),
            "the swapped-in DB must be migrated to encrypted"
        );

        // D6 replacement semantics: the parked family's pre-existing key
        // (the fixed 0x99.. mock value) must NOT remain the live primary —
        // a fresh candidate was installed under explicit recovery
        // authority, and the old key is retained only under the migration
        // operation's protected account (not the primary account).
        let installed = medical_security::keychain::get_db_key()
            .expect("read primary after recovery")
            .expect("a primary key must exist after recovery");
        assert_ne!(
            installed, [0x99u8; 32],
            "recovery must install a fresh candidate key, not keep the parked family's key"
        );
    }

    /// The non-plaintext guard still rejects encrypted/garbage backups
    /// before anything is touched.
    #[test]
    fn non_plaintext_backup_is_rejected_up_front() {
        // Serialize against the other recovery tests (this test also takes
        // the global in-flight guard before refusing, which other tests in
        // `recovery.rs` and `quit.rs` serialize via `serial_test_lock()`).
        // No keychain mock: the refusal must happen with ZERO secret access.
        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _provider_serial = medical_security::keychain::serial_test_lock();

        let tmp = tempfile::tempdir().expect("tempdir");
        let backup = tmp.path().join("ciphertext.db");
        std::fs::write(&backup, b"ciphertext bytes without the sqlite magic").expect("write");
        let data = tmp.path().join("data");

        let result = recover_database_from_path_at(&backup, &data);
        assert!(result.is_err());
        assert!(
            !data.join("medical.db").exists(),
            "nothing is installed for a rejected backup"
        );
    }

    /// D7 park-first wipe ordering guard (Q11 ordering-class target):
    /// the db-key entry may only be deleted AFTER the original family has
    /// been preserved under the private transition directory. The probe
    /// provider asserts, at `delete_secret("db-key")` time, that the parked
    /// original already exists byte-identically — a key-first wipe fails
    /// this assertion even though every other step would succeed.
    #[test]
    fn wipe_parks_original_before_key_removal() {
        use medical_security::keychain::{
            self, KeychainResult, SecretProvider, serial_test_lock, with_test_provider,
        };

        struct ParkOrderProbe {
            data_dir: PathBuf,
            original: std::sync::Arc<Vec<u8>>,
            key_deleted: std::sync::Arc<AtomicBool>,
        }
        impl SecretProvider for ParkOrderProbe {
            fn get_secret(&self, _account: &str) -> KeychainResult<Option<[u8; 32]>> {
                Ok(Some([0x44u8; 32]))
            }
            fn set_secret(&self, _account: &str, _key: [u8; 32]) -> KeychainResult<()> {
                Ok(())
            }
            fn delete_secret(&self, account: &str) -> KeychainResult<()> {
                if account == keychain::KEYCHAIN_DB_KEY_ACCOUNT {
                    let root = self
                        .data_dir
                        .join(medical_db::family_transition::TRANSITIONS_DIR_NAME);
                    let parked = std::fs::read_dir(&root)
                        .expect("transitions dir exists at key-removal time")
                        .filter_map(|e| e.ok())
                        .find(|e| {
                            let p = e.path().join("original").join("medical.db");
                            p.is_file()
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "db-key deleted BEFORE the original family was parked \
                                 (key-first wipe): no */original/medical.db under {}",
                                root.display()
                            )
                        })
                        .path()
                        .join("original")
                        .join("medical.db");
                    let bytes = std::fs::read(&parked).expect("read parked original");
                    assert_eq!(
                        bytes, *self.original,
                        "parked original must be byte-identical at key-removal time"
                    );
                    self.key_deleted.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).expect("mkdir data");
        let original: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(data.join("medical.db"), &original).expect("write db");

        let probe = ParkOrderProbe {
            data_dir: data.clone(),
            original: std::sync::Arc::new(original.clone()),
            key_deleted: std::sync::Arc::new(AtomicBool::new(false)),
        };
        let key_deleted = probe.key_deleted.clone();

        // Provider-scope discipline: hold the canonical serial lock across
        // the whole bracket (same pattern as the backup-crate tests).
        let _serial = serial_test_lock();
        with_test_provider(probe, || {
            recover_database_wipe_at(&data).expect("wipe succeeds")
        });

        assert!(
            key_deleted.load(Ordering::SeqCst),
            "wipe must delete the db-key entry"
        );
        assert!(
            !data.join("medical.db").exists(),
            "wipe removes the live database file"
        );
        // The parked original remains recoverable under the private
        // transition directory after the wipe completes.
        let root = data.join(medical_db::family_transition::TRANSITIONS_DIR_NAME);
        let parked_path = std::fs::read_dir(&root)
            .expect("transitions root")
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("original").join("medical.db"))
            .find(|p| p.is_file())
            .expect("parked original retained after wipe");
        let parked = std::fs::read(&parked_path).expect("read parked original after wipe");
        assert_eq!(parked, original, "parked original bytes survive the wipe");
    }

    /// Q2: both managed recovery commands refuse — AlreadyHeld (a recovery
    /// is already in flight) and Ready (the running app holds AppOwner) —
    /// BEFORE any filesystem or secret effect: ZERO provider get/set/delete,
    /// no private transition directory created, live DB bytes untouched.
    /// After release, the same-process retry works (valid positive).
    #[test]
    fn ready_or_already_held_recovery_refuses_before_any_secret_or_file_effect() {
        use medical_security::keychain::{
            KeychainResult, SecretProvider, TestProvider, serial_test_lock, with_test_provider,
        };
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        struct CountingProbe {
            gets: Arc<AtomicUsize>,
            sets: Arc<AtomicUsize>,
            deletes: Arc<AtomicUsize>,
        }
        impl SecretProvider for CountingProbe {
            fn get_secret(&self, _account: &str) -> KeychainResult<Option<[u8; 32]>> {
                self.gets.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            }
            fn set_secret(&self, _account: &str, _key: [u8; 32]) -> KeychainResult<()> {
                self.sets.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn delete_secret(&self, _account: &str) -> KeychainResult<()> {
                self.deletes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp = tempfile::tempdir().expect("tempdir");
        let backup = plaintext_sqlite_file(tmp.path());
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).expect("mkdir data");
        let original = b"live encrypted-ish bytes".to_vec();
        std::fs::write(data.join("medical.db"), &original).expect("write live db");

        let probe = CountingProbe {
            gets: Arc::new(AtomicUsize::new(0)),
            sets: Arc::new(AtomicUsize::new(0)),
            deletes: Arc::new(AtomicUsize::new(0)),
        };
        let (gets, sets, deletes) = (
            probe.gets.clone(),
            probe.sets.clone(),
            probe.deletes.clone(),
        );

        let assert_zero_effect = |phase: &str| {
            assert_eq!(gets.load(Ordering::SeqCst), 0, "{phase}: zero gets");
            assert_eq!(sets.load(Ordering::SeqCst), 0, "{phase}: zero sets");
            assert_eq!(deletes.load(Ordering::SeqCst), 0, "{phase}: zero deletes");
            assert!(
                !data
                    .join(medical_db::family_transition::TRANSITIONS_DIR_NAME)
                    .exists(),
                "{phase}: a refused command must not create a transition directory"
            );
            assert_eq!(
                std::fs::read(data.join("medical.db")).expect("live db readable"),
                original,
                "{phase}: live DB bytes must be untouched by a refused command"
            );
        };

        // Provider-scope discipline: hold the canonical serial lock across
        // the whole bracket (same pattern as the backup-crate tests).
        let _provider_serial = serial_test_lock();

        // — AlreadyHeld: the in-flight shell refuses the from-path command
        //   (the guard sits inside `recover_database_from_path_at`; the
        //   wipe seam is guarded by its public wrapper, so the AlreadyHeld
        //   leg exercises from-path here and BOTH commands on the Ready
        //   lease leg below). —
        RECOVERY_IN_FLIGHT.store(true, Ordering::SeqCst);
        with_test_provider(probe, || {
            let err = recover_database_from_path_at(&backup, &data)
                .expect_err("from-path: AlreadyHeld must refuse");
            assert!(
                err.to_string().contains("already in progress"),
                "from-path: AlreadyHeld refusal must name the cause, got: {err}"
            );
        });
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);
        assert_zero_effect("AlreadyHeld");

        // — Ready: the running app holds AppOwner; ExclusiveMaintenance
        //   acquisition must refuse BOTH commands before any work. —
        {
            let _app_owner = medical_db::ownership::try_acquire_exclusive(
                &data,
                medical_db::ownership::LeaseMode::AppOwner,
            )
            .expect("hold AppOwner in test");
            with_test_provider(
                CountingProbe {
                    gets: gets.clone(),
                    sets: sets.clone(),
                    deletes: deletes.clone(),
                },
                || {
                    for (name, result) in [
                        ("from-path", recover_database_from_path_at(&backup, &data)),
                        ("wipe", recover_database_wipe_at(&data)),
                    ] {
                        let err = result.expect_err("{name}: Ready must refuse");
                        assert!(
                            err.to_string().contains("lease"),
                            "{name}: Ready refusal must name the lease conflict, got: {err}"
                        );
                    }
                },
            );
        }
        assert_zero_effect("Ready");

        // — Release-then-valid-positive: with the lease released and no
        //   recovery in flight, the SAME caller succeeds in-process. —
        with_test_provider(TestProvider::fixed_db_key([0x55u8; 32]), || {
            recover_database_from_path_at(&backup, &data)
                .expect("retry after release must succeed");
        });
        assert!(
            !medical_db::encryption::is_plaintext_db(&data.join("medical.db")).expect("inspect"),
            "retry after release swaps in and migrates the backup"
        );
    }

    #[test]
    fn recovery_exit_gate_refuses_managed_app_state_and_serializes_both_orders() {
        let _guard = medical_security::keychain::serial_test_lock();
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);

        // 1. Managed AppState is always refused without touching the gate.
        let err = reserve_recovery_exit_gate(true)
            .err()
            .expect("managed AppState must be refused");
        assert!(
            err.to_string()
                .contains("only allowed outside normal app mode")
        );
        assert!(!RECOVERY_IN_FLIGHT.load(Ordering::SeqCst));

        // 2. Order A: recovery operation holds the gate → exit/restart refused.
        {
            let _recovery_gate = RecoveryInFlightGuard::try_acquire().expect("acquire recovery");
            let err = reserve_recovery_exit_gate(false)
                .err()
                .expect("exit must be refused while recovery holds gate");
            assert!(err.to_string().contains("already in progress"));
        }
        assert!(!RECOVERY_IN_FLIGHT.load(Ordering::SeqCst));

        // 3. Order B: exit reserves and forgets the gate → late recovery refused.
        let exit_gate = reserve_recovery_exit_gate(false).expect("exit acquires gate");
        std::mem::forget(exit_gate);
        assert!(RECOVERY_IN_FLIGHT.load(Ordering::SeqCst));
        let err = RecoveryInFlightGuard::try_acquire()
            .err()
            .expect("recovery must be refused once exit owns the closed gate");
        assert!(err.to_string().contains("already in progress"));

        // Reset static gate for subsequent tests in the same binary.
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);
    }

    #[test]
    fn restore_mode_sentinel_one_shot_ttl_and_symlink_refusal() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!consume_restore_mode_sentinel(dir.path()));

        // Fresh sentinel is consumed once (one-shot).
        write_restore_mode_sentinel(dir.path()).unwrap();
        assert!(dir.path().join(RESTORE_MODE_SENTINEL).is_file());
        assert!(consume_restore_mode_sentinel(dir.path()));
        assert!(!dir.path().join(RESTORE_MODE_SENTINEL).exists());
        assert!(!consume_restore_mode_sentinel(dir.path()));

        // Expired sentinel (>120s) is removed and rejected.
        let expired = serde_json::to_vec(&RestoreModeSentinelPayload {
            created_at_unix: unix_now_secs().saturating_sub(300),
        })
        .unwrap();
        std::fs::write(dir.path().join(RESTORE_MODE_SENTINEL), expired).unwrap();
        assert!(!consume_restore_mode_sentinel(dir.path()));
        assert!(!dir.path().join(RESTORE_MODE_SENTINEL).exists());

        // Symlink sentinel is refused on both write and consume.
        #[cfg(unix)]
        {
            let target = dir.path().join("decoy.json");
            std::fs::write(&target, b"{}").unwrap();
            std::os::unix::fs::symlink(&target, dir.path().join(RESTORE_MODE_SENTINEL)).unwrap();
            assert!(write_restore_mode_sentinel(dir.path()).is_err());
            assert!(!consume_restore_mode_sentinel(dir.path()));
        }
    }

    #[test]
    fn relaunch_trampoline_waits_for_delayed_parent_exit_and_strips_restore_mode() {
        let filtered = filter_relaunch_args(&[
            OsString::from("--restore-mode"),
            OsString::from("--relaunch-after-pid"),
            OsString::from("999"),
            OsString::from("--"),
            OsString::from("--custom-arg"),
        ]);
        assert_eq!(filtered, vec![OsString::from("--custom-arg")]);

        #[cfg(unix)]
        {
            // Spawn a real delayed child process (simulating a dying primary
            // releasing single-instance ownership after 250ms).
            let mut child = std::process::Command::new("sh")
                .args(["-c", "sleep 0.25"])
                .spawn()
                .expect("spawn delayed child");
            let child_pid = child.id();
            let started = Instant::now();
            let mut spawned_after_exit = false;
            // Reap the child on a background thread once it exits so it doesn't
            // linger as a zombie (`kill(pid, 0)` returns 0 on zombies until reaped!).
            let reaper = std::thread::spawn(move || {
                let _ = child.wait();
            });
            relaunch_after_pid_with(child_pid, Duration::from_secs(5), || {
                spawned_after_exit = !is_pid_alive(child_pid);
                Ok(())
            })
            .expect("trampoline succeeds");
            reaper.join().unwrap();
            assert!(
                spawned_after_exit,
                "replacement must spawn only after parent process exits"
            );
            assert!(
                started.elapsed() >= Duration::from_millis(200),
                "trampoline must wait for delayed parent shutdown (elapsed={:?})",
                started.elapsed()
            );

            // 2. Parent that outlives the deadline must return TimedOut WITHOUT
            //    spawning a replacement (preventing single-instance self-termination).
            let mut long_parent = std::process::Command::new("sleep")
                .arg("5")
                .spawn()
                .expect("spawn long-lived parent");
            let long_pid = long_parent.id();
            let mut spawned_on_timeout = false;
            let timeout_err = relaunch_after_pid_with(long_pid, Duration::from_millis(120), || {
                spawned_on_timeout = true;
                Ok(())
            })
            .expect_err("parent outliving deadline must fail closed");
            let _ = long_parent.kill();
            let _ = long_parent.wait();
            assert_eq!(timeout_err.kind(), std::io::ErrorKind::TimedOut);
            assert!(
                !spawned_on_timeout,
                "replacement MUST NOT spawn while parent remains alive at timeout"
            );
        }

        // 3. Synthetic-native trampoline preserves `--stage19-admission <m> <d>`
        //    at position 0 so `launch::prepare()` succeeds before the trampoline
        //    parses `--relaunch-after-pid`, and parses back exactly one triplet
        //    with `--restore-mode` stripped.
        let synthetic_raw = vec![
            OsString::from("--stage19-admission"),
            OsString::from("/tmp/manifest.json"),
            OsString::from("deadbeef"),
            OsString::from("--restore-mode"),
        ];
        let trampoline_args = build_relaunch_trampoline_args(&synthetic_raw, 4242);
        assert_eq!(trampoline_args[0], "--stage19-admission");
        assert_eq!(trampoline_args[1], "/tmp/manifest.json");
        assert_eq!(trampoline_args[2], "deadbeef");
        assert_eq!(trampoline_args[3], "--relaunch-after-pid");
        assert_eq!(trampoline_args[4], "4242");
        assert_eq!(trampoline_args[5], "--");
        assert_eq!(trampoline_args[6], "--stage19-admission");
        let (parsed_pid, forwarded) = parse_relaunch_trampoline_args(&trampoline_args)
            .expect("trampoline parses synthetic invocation");
        assert_eq!(parsed_pid, 4242);
        assert_eq!(
            forwarded,
            vec![
                OsString::from("--stage19-admission"),
                OsString::from("/tmp/manifest.json"),
                OsString::from("deadbeef"),
            ],
            "forwarded args must preserve single admission triplet and strip --restore-mode"
        );
    }

    #[test]
    fn restore_session_store_actively_evicts_idle_session_at_ttl_without_further_calls() {
        let store = RestoreSessionStore::with_ttl(Duration::from_millis(60));
        let sid = store.put(
            RestoreSessionSource::Server {
                url: "https://backup.example.test".into(),
                token: Zeroizing::new("secret-token".into()),
                ca_pem: None,
                loopback_test: false,
            },
            Zeroizing::new([0x33u8; 32]),
        );
        assert!(store.has_active_session());

        // Wait past TTL without invoking take/cancel/put.
        std::thread::sleep(Duration::from_millis(180));
        assert!(
            !store.has_active_session(),
            "idle session must be actively dropped and zeroized at TTL without another command"
        );
        assert!(store.take(&sid).is_err());
    }

    #[test]
    fn welcome_onboarding_transition_requires_ready_participant_and_commits_sentinel() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            medical_db::Database::open(&data_dir.path().join("medical.db"), None).unwrap(),
        );
        let coord = Arc::new(crate::edit_coordinator::EditCoordinator::new(db));
        let ctx = crate::edit_coordinator::TrustedContext {
            webview_label: "main".into(),
        };

        rt.block_on(async {
            // Without an edit participant registered on "main", frontier check refuses.
            assert!(
                coord
                    .check_frontier_webviews(&["main".to_string()])
                    .await
                    .is_err(),
                "unready webview must be refused before participant starts"
            );

            // Once onboarding starts editParticipant on "main" and readies the frontier,
            // freeze + ack + flush + commit succeeds cleanly and writes the sentinel.
            let info = coord.begin_session(&ctx).await.unwrap();
            coord.ready_frontier(&ctx, info.session_id).await.unwrap();
            coord
                .check_frontier_webviews(&["main".to_string()])
                .await
                .expect("ready onboarding participant satisfies frontier check");
            let (attempt, owner) = coord.begin_frontier().await.unwrap();
            assert!(owner);
            coord.acknowledge_frontier(&ctx, attempt).await.unwrap();
            assert!(matches!(
                coord.frontier_phase(attempt).await,
                crate::edit_coordinator::FrontierPhase::Sealed
            ));
            let mut flush = coord.start_frontier_flush(attempt).await.unwrap();
            let settled = loop {
                if let Some(res) = *flush.borrow_and_update() {
                    break res;
                }
                flush.changed().await.unwrap();
            };
            assert!(settled, "empty onboarding frontier must flush cleanly");
            coord.commit_frontier(attempt).await.unwrap();
        });

        write_restore_mode_sentinel(data_dir.path()).expect("write sentinel after frontier commit");
        assert!(consume_restore_mode_sentinel(data_dir.path()));
        assert!(!consume_restore_mode_sentinel(data_dir.path()));
    }

    #[test]
    fn locked_staging_dir_survives_stale_cleanup_while_unlocked_stale_dir_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let old_times = std::fs::FileTimes::new().set_modified(old_time);

        // 1. Actively locked staging dir aged > 10 minutes MUST survive cleanup.
        let live = LockedStagingDir::create_in(root.path(), ".restore-staging-").unwrap();
        let live_path = live.path().to_path_buf();
        std::fs::set_times(&live_path, old_times).unwrap();

        // 2. Unlocked stale staging dir aged > 10 minutes MUST be removed.
        let stale_path = root.path().join(".drill-stale-test");
        std::fs::create_dir_all(&stale_path).unwrap();
        std::fs::write(stale_path.join(".staging.lock"), b"").unwrap();
        std::fs::set_times(&stale_path, old_times).unwrap();

        // 3. Symlink masquerading as a staging dir MUST be ignored (target untouched).
        #[cfg(unix)]
        let symlink_target = {
            let target = root.path().join("innocent-dir");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(target.join("keep.txt"), b"keep").unwrap();
            std::os::unix::fs::symlink(&target, root.path().join(".restore-staging-link")).unwrap();
            target
        };

        cleanup_stale_staging_dirs(root.path(), Duration::from_secs(600));

        assert!(
            live_path.exists(),
            "locked live staging dir >10m old must survive boot cleanup"
        );
        assert!(
            !stale_path.exists(),
            "unlocked stale staging dir >10m old must be cleaned up"
        );
        #[cfg(unix)]
        assert!(
            symlink_target.join("keep.txt").exists(),
            "symlink target must never be deleted"
        );

        drop(live);
        assert!(!live_path.exists(), "RAII drop must remove staging dir");

        // 4. `.drill-scratch` held by a live DrillScratchRoot (shared `.staging.lock`)
        //    must survive cleanup even when aged >10m, and once dropped must be
        //    removed cleanly while holding the exclusive lock across removal.
        let drill_scratch = medical_backup::drill::DrillScratchRoot::prepare(root.path()).unwrap();
        let drill_path = drill_scratch.path().to_path_buf();
        std::fs::set_times(&drill_path, old_times).unwrap();

        cleanup_stale_staging_dirs(root.path(), Duration::from_secs(600));
        assert!(
            drill_path.exists(),
            "live .drill-scratch with shared lock must survive boot cleanup"
        );

        drop(drill_scratch);
        std::fs::set_times(&drill_path, old_times).unwrap();
        cleanup_stale_staging_dirs(root.path(), Duration::from_secs(600));
        assert!(
            !drill_path.exists(),
            "unlocked stale .drill-scratch must be removed by boot cleanup"
        );

        // Recreating `.drill-scratch` afterwards works cleanly on a fresh inode.
        let recreated = medical_backup::drill::DrillScratchRoot::prepare(root.path()).unwrap();
        assert!(recreated.path().is_dir());
    }

    fn build_test_folder_backup(
        wrapping: [u8; 32],
        db_key: [u8; 32],
    ) -> (tempfile::TempDir, tempfile::TempDir, String) {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();

        let db_path = src.path().join("medical.db");
        let rec_dir = src.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let db = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
        let conn = db.conn().unwrap();
        let rec_id = uuid::Uuid::new_v4();
        let audio_path = rec_dir.join(format!("{rec_id}.wav.enc"));
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        std::fs::write(
            &audio_path,
            medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF-audio-ok")
                .unwrap(),
        )
        .unwrap();
        let mut rec =
            medical_core::types::recording::Recording::new(format!("{rec_id}.wav.enc"), audio_path);
        rec.id = rec_id;
        medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
        drop(conn);
        drop(db);

        let lease = try_acquire_exclusive(src.path(), LeaseMode::AppOwner).unwrap();
        let receipt = medical_backup::snapshot::build_snapshot(
            &medical_backup::snapshot::BuildOptions {
                db_path,
                recordings_dir: rec_dir,
                keystore_path: None,
                dest_dir: out.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: medical_backup::snapshot::StagingMode::PrivateCopy,
                scope: medical_backup::coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .unwrap();
        drop(lease);
        let snap_dir = out.path().join(&receipt.snapshot_id);
        medical_backup::store::push_to_folder(&snap_dir, store.path(), None, &wrapping).unwrap();
        (out, store, receipt.snapshot_id)
    }

    #[test]
    fn restore_session_lifecycle_inspect_execute_post_preview_mutation_and_cancel() {
        let _serial = medical_security::keychain::serial_test_lock();
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);

        let wrapping = [0x81u8; 32];
        let db_key = [0x82u8; 32];
        let (_out, store, snap_id) = build_test_folder_backup(wrapping, db_key);
        let dest = tempfile::tempdir().unwrap();
        let sessions = RestoreSessionStore::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        with_test_provider(TestProvider::empty(), || {
            let inspection = inspect_folder_inner(
                &sessions,
                dest.path(),
                &store.path().to_string_lossy(),
                None,
                Some(hex::encode(wrapping)),
                None,
            )
            .expect("inspect succeeds");
            assert_eq!(inspection.live_data_state, "empty");
            assert_eq!(inspection.snapshots.len(), 1);
            assert_eq!(inspection.snapshots[0].snapshot_id, snap_id);

            // 1. Refuses when AppState is managed.
            let managed_err = rt
                .block_on(execute_restore_inner(
                    true,
                    &sessions,
                    dest.path(),
                    &inspection.session_id,
                    &snap_id,
                    false,
                    |_, _| {},
                ))
                .expect_err("managed AppState must refuse");
            assert!(managed_err.to_string().contains("Maintenance Restore Mode"));

            // 2. Simulate post-preview mutation: a new DB appears in dest before execute.
            let rogue =
                medical_db::Database::open(&dest.path().join("medical.db"), Some([0x99; 32]))
                    .unwrap();
            drop(rogue);

            let confirm_err = rt
                .block_on(execute_restore_inner(
                    false,
                    &sessions,
                    dest.path(),
                    &inspection.session_id,
                    &snap_id,
                    false,
                    |_, _| {},
                ))
                .expect_err("post-preview destination mutation without consent must refuse");
            assert!(
                confirm_err.to_string().contains("CONFIRMATION_REQUIRED"),
                "{confirm_err}"
            );

            // 3. With explicit confirmation, the preserved session succeeds and restores cleanly.
            let mut phases = Vec::new();
            let result = rt
                .block_on(execute_restore_inner(
                    false,
                    &sessions,
                    dest.path(),
                    &inspection.session_id,
                    &snap_id,
                    true,
                    |phase, _| phases.push(phase),
                ))
                .expect("confirmed restore succeeds");
            assert_eq!(result.snapshot_id, snap_id);
            assert_eq!(result.recording_files, 1);
            assert!(phases.contains(&"done"));

            // 4. Session is consumed after completion; re-using it fails.
            let reuse_err = rt
                .block_on(execute_restore_inner(
                    false,
                    &sessions,
                    dest.path(),
                    &inspection.session_id,
                    &snap_id,
                    true,
                    |_, _| {},
                ))
                .expect_err("consumed session must not be reusable");
            assert!(reuse_err.to_string().contains("expired or was cancelled"));

            // 5. Cancel drops session immediately.
            let ins2 = inspect_folder_inner(
                &sessions,
                dest.path(),
                &store.path().to_string_lossy(),
                None,
                Some(hex::encode(wrapping)),
                None,
            )
            .expect("second inspect");
            sessions.cancel(&ins2.session_id);
            assert!(sessions.take(&ins2.session_id).is_err());
        });
    }

    #[test]
    fn server_restore_private_ca_tls_positive_and_bad_ca_hostname_redirect_refusals() {
        let _serial = medical_security::keychain::serial_test_lock();
        RECOVERY_IN_FLIGHT.store(false, Ordering::SeqCst);
        let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();

        let wrapping = [0x71u8; 32];
        let db_key = [0x72u8; 32];
        let (_out, store, snap_id) = build_test_folder_backup(wrapping, db_key);

        // Generate a private CA + server leaf cert for SAN "localhost".
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let ca_issuer = rcgen::Issuer::new(ca_params, ca_key);
        let ca_pem = ca_cert.pem();

        let mut wrong_ca_params = rcgen::CertificateParams::default();
        wrong_ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let wrong_ca_key = rcgen::KeyPair::generate().unwrap();
        let wrong_ca_pem = wrong_ca_params.self_signed(&wrong_ca_key).unwrap().pem();

        let leaf_params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_issuer).unwrap();

        let cert_chain = vec![leaf_cert.der().clone()];
        let priv_key =
            tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into());
        let tls_cfg = tokio_rustls::rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(cert_chain, priv_key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_cfg));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let (tls_port, redirect_port, server_handle, redirect_handle) = rt.block_on(async {
            let router = medical_backup::agent::router(medical_backup::agent::AgentConfig {
                root: store.path().to_path_buf(),
                append_token: "server-tok".into(),
                admin_token: "admin-tok".into(),
                max_bytes: u64::MAX,
                max_snapshots: 100,
                keep_n: None,
                qualification: None,
            })
            .expect("build test backup agent router");
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let acceptor = acceptor.clone();
                    let router = router.clone();
                    tokio::spawn(async move {
                        let Ok(tls_stream) = acceptor.accept(stream).await else {
                            return;
                        };
                        let io = hyper_util::rt::TokioIo::new(tls_stream);
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| {
                                let mut r = router.clone();
                                async move {
                                    let (parts, body) = req.into_parts();
                                    let axum_req = axum::http::Request::from_parts(
                                        parts,
                                        axum::body::Body::new(body),
                                    );
                                    tower::ServiceExt::oneshot(&mut r, axum_req).await
                                }
                            },
                        );
                        let _ = hyper_util::server::conn::auto::Builder::new(
                            hyper_util::rt::TokioExecutor::new(),
                        )
                        .serve_connection(io, svc)
                        .await;
                    });
                }
            });

            // Redirecting HTTPS server (must be refused by no-redirect policy).
            let redir_app = axum::Router::new().fallback(|| async {
                (
                    axum::http::StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "https://evil.example/")],
                )
            });
            let redir_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let redir_port = redir_listener.local_addr().unwrap().port();
            let redir_tls_cfg = tokio_rustls::rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf_cert.der().clone()],
                    tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(
                        leaf_key.serialize_der().into(),
                    ),
                )
                .unwrap();
            let redir_acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(redir_tls_cfg));
            let redir_handle = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = redir_listener.accept().await else {
                        break;
                    };
                    let acceptor = redir_acceptor.clone();
                    let app = redir_app.clone();
                    tokio::spawn(async move {
                        let Ok(tls_stream) = acceptor.accept(stream).await else {
                            return;
                        };
                        let io = hyper_util::rt::TokioIo::new(tls_stream);
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| {
                                let mut r = app.clone();
                                async move {
                                    let (parts, body) = req.into_parts();
                                    let axum_req = axum::http::Request::from_parts(
                                        parts,
                                        axum::body::Body::new(body),
                                    );
                                    tower::ServiceExt::oneshot(&mut r, axum_req).await
                                }
                            },
                        );
                        let _ = hyper_util::server::conn::auto::Builder::new(
                            hyper_util::rt::TokioExecutor::new(),
                        )
                        .serve_connection(io, svc)
                        .await;
                    });
                }
            });

            (port, redir_port, handle, redir_handle)
        });

        let dest = tempfile::tempdir().unwrap();
        let sessions = RestoreSessionStore::default();
        let valid_url = format!("https://localhost:{tls_port}");

        with_test_provider(TestProvider::empty(), || {
            // 1. Plain http:// is rejected by checked production constructor.
            assert!(
                rt.block_on(inspect_server_inner(
                    &sessions,
                    dest.path(),
                    format!("http://localhost:{tls_port}"),
                    "server-tok".into(),
                    None,
                    Some(ca_pem.clone()),
                    None,
                    Some(hex::encode(wrapping)),
                    None,
                    false,
                ))
                .is_err()
            );

            // 2. Wrong CA is rejected.
            assert!(
                rt.block_on(inspect_server_inner(
                    &sessions,
                    dest.path(),
                    valid_url.clone(),
                    "server-tok".into(),
                    None,
                    Some(wrong_ca_pem),
                    None,
                    Some(hex::encode(wrapping)),
                    None,
                    false,
                ))
                .is_err()
            );

            // 3. Hostname mismatch (127.0.0.1 vs cert SAN "localhost") is rejected.
            assert!(
                rt.block_on(inspect_server_inner(
                    &sessions,
                    dest.path(),
                    format!("https://127.0.0.1:{tls_port}"),
                    "server-tok".into(),
                    None,
                    Some(ca_pem.clone()),
                    None,
                    Some(hex::encode(wrapping)),
                    None,
                    false,
                ))
                .is_err()
            );

            // 4. Redirect response is rejected (credentials never follow redirects).
            assert!(
                rt.block_on(inspect_server_inner(
                    &sessions,
                    dest.path(),
                    format!("https://localhost:{redirect_port}"),
                    "server-tok".into(),
                    None,
                    Some(ca_pem.clone()),
                    None,
                    Some(hex::encode(wrapping)),
                    None,
                    false,
                ))
                .is_err()
            );

            // 5. Valid pinned CA + matching SAN succeeds end-to-end (inspect + execute).
            let inspection = rt
                .block_on(inspect_server_inner(
                    &sessions,
                    dest.path(),
                    valid_url,
                    "server-tok".into(),
                    None,
                    Some(ca_pem),
                    None,
                    Some(hex::encode(wrapping)),
                    None,
                    false,
                ))
                .expect("private-CA inspect succeeds");
            assert_eq!(inspection.snapshots.len(), 1);
            assert_eq!(inspection.snapshots[0].snapshot_id, snap_id);

            let restored = rt
                .block_on(execute_restore_inner(
                    false,
                    &sessions,
                    dest.path(),
                    &inspection.session_id,
                    &snap_id,
                    false,
                    |_, _| {},
                ))
                .expect("private-CA server restore succeeds");
            assert_eq!(restored.snapshot_id, snap_id);
            assert_eq!(restored.recording_files, 1);
        });

        server_handle.abort();
        redirect_handle.abort();
    }

    // ── P0-6 regression: wipe finalizes transition and next boot succeeds ──
    #[test]
    fn wipe_commits_transition_so_next_boot_resolves_fresh_install_cleanly() {
        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _provider_serial = medical_security::keychain::serial_test_lock();

        let tmp = tempfile::tempdir().expect("tempdir");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).expect("mkdir data");
        std::fs::write(data.join("medical.db"), b"encrypted-db-bytes").expect("seed db");
        std::fs::write(data.join("medical.db-wal"), b"wal-bytes").expect("seed wal");

        with_test_provider(TestProvider::fixed_db_key([0x77u8; 32]), || {
            recover_database_wipe_at(&data).expect("wipe succeeds");

            assert!(!data.join("medical.db").exists(), "live db removed");
            assert!(!data.join("medical.db-wal").exists(), "wal removed");
            let nonterminal = medical_db::family_transition::find_nonterminal_transitions(&data)
                .expect("scan transitions");
            assert!(
                nonterminal.is_empty(),
                "wipe must commit its FamilyTransition so zero nonterminal journals remain: {nonterminal:?}"
            );

            // Simulate next boot: acquire AppOwner lease and call resolve_db_key
            // with absent DB + absent key (just wiped). Must boot cleanly as a
            // fresh install instead of bricking into DatabaseRecoveryNeeded.
            let lease =
                try_acquire_exclusive(&data, LeaseMode::AppOwner).expect("acquire boot lease");
            let db_path = data.join("medical.db");
            let key_lookup = medical_security::keychain::get_db_key();
            assert!(
                matches!(key_lookup, Ok(None)),
                "wiped keychain must be empty on next boot"
            );
            let resolved = crate::state::resolve_db_key(&db_path, key_lookup, &lease)
                .expect("next boot after wipe must succeed as fresh install");
            assert!(
                resolved.is_some(),
                "fresh install boot must provision a new encryption key"
            );
        });
    }

    // ── P1-21 regression: native recovery finalizes cleanly & never leaves plaintext medical.db on error ──
    #[test]
    fn native_recovery_commits_single_transition_and_never_exposes_plaintext_on_error() {
        let _serial = RECOVERY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0x66u8; 32]);

        let tmp = tempfile::tempdir().expect("tempdir");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).expect("mkdir data");
        let orig_bytes = b"original-encrypted-db-bytes".to_vec();
        std::fs::write(data.join("medical.db"), &orig_bytes).expect("seed orig db");

        // 1. Corrupt backup that has valid SQLite header magic (passes is_plaintext_db)
        //    but fails SQLCipher export: must fail WITHOUT overwriting medical.db
        //    with plaintext and leave zero nonterminal transitions or staging files.
        let corrupt_backup = tmp.path().join("corrupt.db");
        let mut corrupt_bytes = b"SQLite format 3\0".to_vec();
        corrupt_bytes.extend_from_slice(&[0xffu8; 4096]);
        std::fs::write(&corrupt_backup, &corrupt_bytes).expect("write corrupt backup");

        let err = recover_database_from_path_at(&corrupt_backup, &data)
            .expect_err("corrupt backup must fail export");
        assert!(err.to_string().contains("migration"), "{err}");
        assert_eq!(
            std::fs::read(data.join("medical.db")).expect("orig still present"),
            orig_bytes,
            "failed recovery must leave live medical.db completely untouched (never plaintext)"
        );
        assert!(
            medical_db::family_transition::find_nonterminal_transitions(&data)
                .expect("scan")
                .is_empty(),
            "pre-park failed recovery must not leak a nonterminal transition"
        );
        for entry in std::fs::read_dir(&data).unwrap().flatten() {
            assert!(
                !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".recovery-staging-"),
                "staged plaintext must be shredded on error"
            );
        }

        // 2. Valid backup succeeds through FamilyTransition::final_verify with
        //    zero nonterminal transitions remaining and verified encrypted data.
        let good_backup = plaintext_sqlite_file(tmp.path());
        recover_database_from_path_at(&good_backup, &data).expect("good recovery succeeds");
        assert!(
            medical_db::family_transition::find_nonterminal_transitions(&data)
                .expect("scan")
                .is_empty(),
            "successful native recovery must finalize its FamilyTransition as committed"
        );
        let key = medical_security::keychain::get_db_key()
            .unwrap()
            .expect("new key installed");
        let conn = rusqlite::Connection::open(data.join("medical.db")).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &key).unwrap();
        let val: i64 = conn
            .query_row("SELECT x FROM probe", [], |r| r.get(0))
            .expect("restored table readable with committed key");
        assert_eq!(val, 42);
    }

    // ── P1-24 regression: LockedStagingDir drops lock handle before remove_dir_all ──
    #[test]
    fn locked_staging_dir_releases_lock_file_and_cleans_up_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let staging = LockedStagingDir::create_in(root.path(), ".restore-staging-").unwrap();
        let dir_path = staging.path().to_path_buf();
        assert!(staging._lock_file.is_some());
        assert!(dir_path.join(".staging.lock").is_file());
        drop(staging);
        assert!(
            !dir_path.exists(),
            "staging directory must be cleanly removed after lock handle is released"
        );
    }

    // ── P1-25 regression: decode_restore_key validates path, file type, and size cap ──
    #[test]
    fn decode_restore_key_validates_path_type_and_size_limit() {
        #[cfg(unix)]
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let tmp = tempfile::tempdir().unwrap();
        let key = [0xABu8; 32];

        // 1. Valid USB escrow file succeeds.
        let usb_path = tmp.path().join("valid.escrow");
        escrow::write_usb_file(&usb_path, &key).unwrap();
        let decoded = decode_restore_key(Some(usb_path.to_string_lossy().into_owned()), None, None)
            .expect("valid USB escrow file must decode");
        assert_eq!(*decoded, key);

        // 2. Valid recovery sheet file succeeds.
        let sheet_path = tmp.path().join("valid-sheet.txt");
        escrow::write_recovery_sheet(&sheet_path, &key).unwrap();
        let decoded_sheet =
            decode_restore_key(Some(sheet_path.to_string_lossy().into_owned()), None, None)
                .expect("valid recovery sheet must decode");
        assert_eq!(*decoded_sheet, key);

        // 3. Relative path is rejected.
        assert!(
            decode_restore_key(Some("relative/key.escrow".into()), None, None).is_err(),
            "relative key path must be rejected"
        );

        // 4. Directory path is rejected.
        assert!(
            decode_restore_key(Some(tmp.path().to_string_lossy().into_owned()), None, None,)
                .is_err(),
            "directory path must be rejected"
        );

        // 5. Oversized file (> 64 KiB) is rejected before escrow parsing.
        let huge = tmp.path().join("huge.txt");
        std::fs::write(&huge, vec![b'A'; (MAX_ESCROW_ARTIFACT_BYTES + 1) as usize]).unwrap();
        let err = decode_restore_key(Some(huge.to_string_lossy().into_owned()), None, None)
            .expect_err("oversized file must be rejected");
        assert!(
            err.to_string().contains("size limit"),
            "expected size limit error, got: {err}"
        );

        // 6. System/device path is rejected.
        #[cfg(unix)]
        {
            assert!(
                decode_restore_key(Some("/dev/zero".into()), None, None).is_err(),
                "/dev/zero must be rejected"
            );
            assert!(
                decode_restore_key(Some("/etc/passwd".into()), None, None).is_err(),
                "/etc/passwd must be rejected"
            );
            let dangling = tmp.path().join("dangling.escrow");
            std::os::unix::fs::symlink(tmp.path().join("missing"), &dangling).unwrap();
            assert!(
                decode_restore_key(Some(dangling.to_string_lossy().into_owned()), None, None,)
                    .is_err(),
                "dangling symlink must be rejected"
            );
        }
    }

    /// #29.7 regression: `write_restore_mode_sentinel_with_cleanup` runs the
    /// sentinel write on `spawn_blocking` and awaits the async cleanup hook
    /// (`ClosingLease::resume().await`) BEFORE returning `Err` on failure,
    /// while skipping cleanup on success.
    #[tokio::test]
    async fn enter_restore_mode_sentinel_failure_awaits_resume_and_success_commits() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Success path: writes sentinel on blocking pool and does NOT invoke on_err.
        let resumed_on_ok = Arc::new(AtomicBool::new(false));
        let flag_ok = Arc::clone(&resumed_on_ok);
        write_restore_mode_sentinel_with_cleanup(dir.path().to_path_buf(), || async move {
            flag_ok.store(true, Ordering::SeqCst);
        })
        .await
        .expect("sentinel write succeeds");
        assert!(
            !resumed_on_ok.load(Ordering::SeqCst),
            "cleanup hook must not run on success"
        );
        assert!(consume_restore_mode_sentinel(dir.path()));

        // 2. Failure path: force sentinel write failure and verify `on_err().await`
        //    completes BEFORE returning `Err` (no async fire-and-forget drop race).
        let fail_dir = tempfile::tempdir().expect("fail tempdir");
        #[cfg(unix)]
        {
            let target = fail_dir.path().join("target.txt");
            std::fs::write(&target, b"x").expect("seed target");
            std::os::unix::fs::symlink(&target, fail_dir.path().join(RESTORE_MODE_SENTINEL))
                .expect("seed symlink sentinel");
        }
        #[cfg(not(unix))]
        {
            // Placing a directory at the sentinel path causes atomic rename to fail.
            std::fs::create_dir(fail_dir.path().join(RESTORE_MODE_SENTINEL))
                .expect("seed blocking dir");
        }

        let resumed_on_err = Arc::new(AtomicBool::new(false));
        let flag_err = Arc::clone(&resumed_on_err);
        let err = write_restore_mode_sentinel_with_cleanup(
            fail_dir.path().to_path_buf(),
            || async move {
                // Yield once to prove the caller genuinely `.await`s the future
                // before returning `Err`.
                tokio::task::yield_now().await;
                flag_err.store(true, Ordering::SeqCst);
            },
        )
        .await
        .expect_err("sentinel write failure must propagate");
        let _ = err;
        assert!(
            resumed_on_err.load(Ordering::SeqCst),
            "ClosingLease::resume().await must complete BEFORE returning Err"
        );

        // 3. Pin `enter_restore_mode` source contract: uses blocking helper,
        //    calls `lease.resume().await` on error, and `lease.commit_and_forget()`
        //    on success (never `std::mem::forget(frontier)`).
        let src = include_str!("recovery.rs");
        let body = src
            .split("pub async fn enter_restore_mode(")
            .nth(1)
            .and_then(|s| s.split("pub fn get_database_recovery_state(").next())
            .expect("enter_restore_mode present");
        assert!(body.contains("write_restore_mode_sentinel_with_cleanup"));
        assert!(body.contains("lease.resume().await"));
        assert!(body.contains("lease.commit_and_forget()"));
        assert!(!body.contains("std::mem::forget(frontier)"));
    }

    #[test]
    fn execute_restore_inner_reports_keystore_skipped_on_clean_machine_legacy_snapshot() {
        let _serial = medical_security::keychain::serial_test_lock();
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let src = tempfile::tempdir().expect("src");
        let store_root = tempfile::tempdir().expect("store");
        let dest = tempfile::tempdir().expect("clean dest");
        let db_key = [0x61u8; 32];
        let wrapping = [0x62u8; 32];

        let db_path = src.path().join("medical.db");
        let rec_dir = src.path().join("recordings");
        let config_dir = src.path().join("config");
        std::fs::create_dir_all(&rec_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();

        let db = medical_db::Database::open(&db_path, Some(db_key)).expect("open src db");
        drop(db);

        let src_provider = TestProvider::with_secrets(std::collections::HashMap::from([(
            medical_security::keychain::KEYCHAIN_CREDENTIAL_KEY_ACCOUNT.to_string(),
            [0x63u8; 32],
        )]));
        with_test_provider(src_provider, || {
            let ks = medical_security::key_storage::KeyStorage::open(&config_dir)
                .expect("open source keystore");
            ks.store_key("ollama", "legacy-token-xyz")
                .expect("store legacy key");
        });

        let snap_root = tempfile::tempdir().expect("snap root");
        let lease = medical_db::ownership::try_acquire_exclusive(
            src.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("source lease");
        let receipt = medical_backup::snapshot::build_snapshot(
            &medical_backup::snapshot::BuildOptions {
                db_path,
                recordings_dir: rec_dir,
                keystore_path: Some(config_dir.join("keys.json")),
                dest_dir: snap_root.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: medical_backup::snapshot::StagingMode::PrivateCopy,
                scope: medical_backup::coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("build legacy snapshot");
        let snap_dir = snap_root.path().join(&receipt.snapshot_id);
        medical_backup::store::push_to_folder(&snap_dir, store_root.path(), None, &wrapping)
            .expect("push to folder store");

        let sessions = RestoreSessionStore::with_ttl(std::time::Duration::from_secs(300));
        #[cfg(unix)]
        let escrow_dir = tempfile::tempdir_in("/tmp").expect("escrow tmp dir");
        #[cfg(not(unix))]
        let escrow_dir = tempfile::tempdir().expect("escrow tmp dir");
        let escrow_path = escrow_dir.path().join("recovery.escrow");
        medical_backup::escrow::write_usb_file(&escrow_path, &wrapping).expect("write usb");

        let dto = with_test_provider(TestProvider::empty(), || {
            let inspection = inspect_folder_inner(
                &sessions,
                dest.path(),
                &store_root.path().to_string_lossy(),
                Some(escrow_path.to_string_lossy().into_owned()),
                None,
                None,
            )
            .expect("inspect local store");
            rt.block_on(execute_restore_inner(
                false,
                &sessions,
                dest.path(),
                &inspection.session_id,
                &receipt.snapshot_id,
                false,
                |_, _| {},
            ))
            .expect("execute restore on clean machine")
        });

        assert!(
            dto.keystore_skipped,
            "clean-machine GUI restore must report keystoreSkipped=true for legacy keystore"
        );
        assert!(
            !dest.path().join("config/keys.json").exists(),
            "undecryptable keys.json must not be written to clean destination"
        );

        with_test_provider(TestProvider::empty(), || {
            let ks = medical_security::key_storage::KeyStorage::open(&dest.path().join("config"))
                .expect("KeyStorage::open works cleanly post-restore");
            ks.store_key("ollama", "new-key").expect("store new key");
            assert_eq!(
                ks.get_key("ollama").expect("read new key").as_deref(),
                Some("new-key")
            );
        });
    }

    #[test]
    fn inspect_server_inner_skips_unreadable_snapshots_and_fails_closed_when_zero_unlock() {
        let _serial = medical_security::keychain::serial_test_lock();
        let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        let server_root = tempfile::tempdir().unwrap();
        let db_key = [0x71u8; 32];
        let good_key = [0x72u8; 32];
        let other_key = [0x73u8; 32];

        let seed_snap = |wrap: [u8; 32]| {
            let src = tempfile::tempdir().unwrap();
            let snap_root = tempfile::tempdir().unwrap();
            let db_path = src.path().join("medical.db");
            let rec_dir = src.path().join("recordings");
            std::fs::create_dir_all(&rec_dir).unwrap();
            drop(medical_db::Database::open(&db_path, Some(db_key)).unwrap());
            let lease = medical_db::ownership::try_acquire_exclusive(
                src.path(),
                medical_db::ownership::LeaseMode::AppOwner,
            )
            .unwrap();
            let receipt = medical_backup::snapshot::build_snapshot(
                &medical_backup::snapshot::BuildOptions {
                    db_path,
                    recordings_dir: rec_dir,
                    keystore_path: None,
                    dest_dir: snap_root.path().to_path_buf(),
                    db_key,
                    wrapping_key: wrap,
                    staging: medical_backup::snapshot::StagingMode::PrivateCopy,
                    scope: medical_backup::coverage::BackupScope::Device,
                    staging_root: None,
                    capacity_probe: None,
                    capture_observer: None,
                },
                &lease,
            )
            .unwrap();
            let snap_dir = snap_root.path().join(&receipt.snapshot_id);
            medical_backup::store::push_to_folder(&snap_dir, server_root.path(), None, &wrap)
                .unwrap();
            receipt.snapshot_id
        };

        let healthy_id = seed_snap(good_key);
        let wrong_key_id = seed_snap(other_key);
        let missing_manifest_id = seed_snap(good_key);
        // Remove manifest.json.enc on server for one snapshot so fetch fails with 404.
        let missing_manifest_path = server_root
            .path()
            .join(&missing_manifest_id)
            .join(MANIFEST_FILE);
        let mut perms = std::fs::metadata(&missing_manifest_path)
            .unwrap()
            .permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&missing_manifest_path, perms).unwrap();
        std::fs::remove_file(&missing_manifest_path).unwrap();

        // Generate self-signed CA + leaf cert for localhost.
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let ca_issuer = rcgen::Issuer::new(ca_params, ca_key);
        let ca_pem = ca_cert.pem();

        let leaf_params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_issuer).unwrap();

        let (port, handle) = rt.block_on(async {
            let app = medical_backup::agent::router(medical_backup::agent::AgentConfig {
                root: server_root.path().to_path_buf(),
                append_token: "srv-tok".into(),
                admin_token: "admin-tok".into(),
                max_bytes: u64::MAX,
                max_snapshots: 100,
                keep_n: None,
                qualification: None,
            })
            .expect("build test backup agent router");
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let tls_cfg = tokio_rustls::rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf_cert.der().clone()],
                    tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(
                        leaf_key.serialize_der().into(),
                    ),
                )
                .unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_cfg));
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let acceptor = acceptor.clone();
                    let router = app.clone();
                    tokio::spawn(async move {
                        let Ok(tls_stream) = acceptor.accept(stream).await else {
                            return;
                        };
                        let io = hyper_util::rt::TokioIo::new(tls_stream);
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| {
                                let mut r = router.clone();
                                async move {
                                    let (parts, body) = req.into_parts();
                                    let axum_req = axum::http::Request::from_parts(
                                        parts,
                                        axum::body::Body::new(body),
                                    );
                                    tower::ServiceExt::oneshot(&mut r, axum_req).await
                                }
                            },
                        );
                        let _ = hyper_util::server::conn::auto::Builder::new(
                            hyper_util::rt::TokioExecutor::new(),
                        )
                        .serve_connection(io, svc)
                        .await;
                    });
                }
            });
            (port, handle)
        });

        let dest = tempfile::tempdir().unwrap();
        let sessions = RestoreSessionStore::default();
        let url = format!("https://localhost:{port}");

        with_test_provider(TestProvider::empty(), || {
            let inspection = rt
                .block_on(inspect_server_inner(
                    &sessions,
                    dest.path(),
                    url.clone(),
                    "srv-tok".into(),
                    None,
                    Some(ca_pem.clone()),
                    None,
                    Some(hex::encode(good_key)),
                    None,
                    false,
                ))
                .expect("healthy server snapshot must unlock despite bad siblings");
            assert_eq!(inspection.snapshots.len(), 1);
            assert_eq!(inspection.snapshots[0].snapshot_id, healthy_id);
            assert_eq!(inspection.skipped_snapshots.len(), 2);
            assert!(
                inspection
                    .skipped_snapshots
                    .iter()
                    .any(|s| s.snapshot_id == wrong_key_id)
            );
            assert!(
                inspection
                    .skipped_snapshots
                    .iter()
                    .any(|s| s.snapshot_id == missing_manifest_id)
            );

            // Wrong key for all server snapshots fails closed with InvalidInput.
            let err = rt
                .block_on(inspect_server_inner(
                    &sessions,
                    dest.path(),
                    url,
                    "srv-tok".into(),
                    None,
                    Some(ca_pem),
                    None,
                    Some(hex::encode([0xEEu8; 32])),
                    None,
                    false,
                ))
                .expect_err("zero readable server snapshots must fail closed");
            assert!(
                matches!(err, AppError::InvalidInput(_)),
                "expected InvalidInput for wrong recovery key, got: {err:?}"
            );
        });

        handle.abort();
    }
}
