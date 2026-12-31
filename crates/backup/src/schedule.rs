//! Scheduler installation (R2): the backup must fire even when the
//! FerriScribe app is closed, crashed, or held hostage — so the trigger
//! lives in the OS, not the app.
//!
//! macOS: a launchd LaunchAgent (`StartCalendarInterval`) invoking the
//! standalone `ferriscribe-backup` binary. The app never holds the only
//! trigger; it only (optionally) installs/updates the agent.
//!
//! Linux: no plist is generated; see the README for the equivalent
//! systemd timer (OnCalendar=) — the same binary, the same arguments.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::BackupResult;

pub const LAUNCHD_LABEL: &str = "com.cortexuvula.ferriscribe.backup";

/// Configuration for the scheduled job.
pub struct ScheduleConfig {
    /// Absolute path to the ferriscribe-backup binary.
    pub binary_path: PathBuf,
    /// Cron-like daily fire time.
    pub hour: u32,
    pub minute: u32,
    /// Backup target agent URL (may be empty for local-only snapshots).
    pub url: String,
    /// Append token for the target agent.
    pub token: String,
    /// Folder destination (alternative to url/token): absolute path to a
    /// folder store. When set, url/token are not passed to the job.
    pub dest_dir: Option<PathBuf>,
    /// Source data directory containing the database used to resolve storage_path.
    pub data_dir: PathBuf,
    /// Where snapshot staging dirs are written.
    pub snapshots_dir: PathBuf,
    /// Optional explicit recordings-directory override for CLI installs.
    /// Defaults to `None` for scheduled launchd plists so `ferriscribe-backup
    /// backup-and-push` resolves the live `storage_path` read-only from
    /// `medical.db` on every run instead of pinning a stale path.
    pub recordings_dir: Option<PathBuf>,
    /// Log files for launchd to capture stdout/stderr into.
    pub log_dir: PathBuf,
}

/// Render the launchd plist for the given config (pub for tests).
pub fn render_plist(cfg: &ScheduleConfig) -> String {
    let args = {
        let mut items = String::new();
        for arg in schedule_args(cfg) {
            items.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
        }
        items
    };
    // A USB-drive destination fires a catch-up run whenever the volume is
    // plugged in, on top of the daily time (the job lock serializes them).
    let on_mount = if cfg
        .dest_dir
        .as_ref()
        .is_some_and(|d| d.starts_with("/Volumes"))
    {
        "    <key>StartOnMount</key>\n             <true/>\n"
    } else {
        ""
    };
    // The append token rides in EnvironmentVariables, NOT argv: argv is
    // visible to every local user via `ps` on each scheduled run, while
    // the plist itself is written mode 0600 (see `install`). Only the
    // agent destination carries a token — folder/local-only configs
    // never pass one (mirrors schedule_args' dest-wins precedence).
    let env_vars = if cfg.dest_dir.is_none() && !cfg.url.is_empty() {
        format!(
            "    <key>EnvironmentVariables</key>\n\
             \x20   <dict>\n\
             \x20       <key>FERRISCRIBE_BACKUP_APPEND_TOKEN</key>\n\
             \x20       <string>{}</string>\n\
             \x20   </dict>\n",
            xml_escape(&cfg.token)
        )
    } else {
        String::new()
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
             <key>Label</key>\n\
             <string>{LAUNCHD_LABEL}</string>\n\
             <key>ProgramArguments</key>\n\
             <array>\n\
         {args}\
             </array>\n\
         {env_vars}\
             <key>StartCalendarInterval</key>\n\
             <dict>\n\
                 <key>Hour</key>\n\
                 <integer>{hour}</integer>\n\
                 <key>Minute</key>\n\
                 <integer>{minute}</integer>\n\
             </dict>\n\
         {on_mount}\
             <key>RunAtLoad</key>\n\
             <false/>\n\
             <key>StandardOutPath</key>\n\
             <string>{stdout_log}</string>\n\
             <key>StandardErrorPath</key>\n\
             <string>{stderr_log}</string>\n\
         </dict>\n\
         </plist>\n",
        args = args,
        env_vars = env_vars,
        hour = cfg.hour,
        minute = cfg.minute,
        on_mount = on_mount,
        stdout_log = xml_escape(cfg.log_dir.join("backup-out.log").to_string_lossy()),
        stderr_log = xml_escape(cfg.log_dir.join("backup-err.log").to_string_lossy()),
    )
}

/// The argument vector the scheduled job runs with. Extracted for tests
/// and for `install-schedule --dry-run` display. Deliberately carries NO
/// token: the credential travels via the plist's EnvironmentVariables
/// (`FERRISCRIBE_BACKUP_APPEND_TOKEN`), keeping it out of `ps` output.
pub fn schedule_args(cfg: &ScheduleConfig) -> Vec<String> {
    let mut args = vec![
        cfg.binary_path.to_string_lossy().into_owned(),
        "backup-and-push".to_string(),
        "--data-dir".to_string(),
        cfg.data_dir.to_string_lossy().into_owned(),
        "--out".to_string(),
        cfg.snapshots_dir.to_string_lossy().into_owned(),
    ];
    if let Some(recordings_dir) = &cfg.recordings_dir {
        args.push("--recordings-dir".into());
        args.push(recordings_dir.to_string_lossy().into_owned());
    }
    if let Some(dest) = &cfg.dest_dir {
        args.push("--dest".into());
        args.push(dest.to_string_lossy().into_owned());
    } else if !cfg.url.is_empty() {
        args.push("--url".into());
        args.push(cfg.url.clone());
    }
    args
}

/// Default plist location: `~/Library/LaunchAgents/<label>.plist`.
pub fn plist_path() -> BackupResult<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| crate::BackupError::Escrow("HOME is not set".into()))?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist")))
}

/// Write the plist atomically and load it with launchctl (macOS only).
/// Returns the plist path so the CLI can tell the user where it landed.
pub fn install(cfg: &ScheduleConfig) -> BackupResult<PathBuf> {
    if cfg.hour > 23 {
        return Err(crate::BackupError::Setup(
            "schedule hour must be 0-23".into(),
        ));
    }
    if cfg.minute > 59 {
        return Err(crate::BackupError::Setup(
            "schedule minute must be 0-59".into(),
        ));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        Err(crate::BackupError::Setup(
            "automatic launchd scheduling is only supported on macOS".into(),
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let path = plist_path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir_all(&cfg.log_dir)?;
        std::fs::create_dir_all(&cfg.snapshots_dir)?;
        let rendered = render_plist(cfg);
        write_plist_atomically(&path, rendered.as_bytes())?;

        // Unload any previous agent definition (best-effort: on first install
        // the agent is not yet loaded and launchctl unload returns non-zero).
        let _ = std::process::Command::new("launchctl")
            .args(["unload", &path.to_string_lossy()])
            .status();
        // Load MUST succeed — never report a broken schedule as installed.
        run_launchctl_load("launchctl", &path)?;
        Ok(path)
    }
}

/// Invoke `launchctl load <plist>` (program injected for unit tests) and fail
/// loudly on spawn failure or non-zero exit status.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn run_launchctl_load(program: &str, path: &Path) -> BackupResult<()> {
    let status = std::process::Command::new(program)
        .args(["load", &path.to_string_lossy()])
        .status()
        .map_err(|e| crate::BackupError::Setup(format!("failed to invoke launchctl load: {e}")))?;
    if !status.success() {
        return Err(crate::BackupError::Setup(format!(
            "launchctl load failed with exit status {status}"
        )));
    }
    Ok(())
}

/// Write the plist atomically via a same-dir unique `0600` temp file
/// (`O_NOFOLLOW` on Unix) + `write_all` + `sync_all` + `rename` + parent dir
/// sync. The plist carries the append token in EnvironmentVariables and lives
/// in `~/Library/LaunchAgents` (typically 0755), so it must never exist on
/// disk with looser permissions and must never follow a pre-planted symlink.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn write_plist_atomically(path: &Path, content: &[u8]) -> BackupResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| crate::BackupError::Setup("plist path has no parent directory".into()))?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(crate::BackupError::Setup(
                "refusing to write launchd plist through a symlink".into(),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "plist".to_string());
    let tmp = parent.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4().simple()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::PermissionsExt;
        let write_res: std::io::Result<()> = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)?;
            // Enforce exact 0600 on the open descriptor regardless of umask.
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(content)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        let df = std::fs::File::open(parent)?;
        df.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let write_res: std::io::Result<()> = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.write_all(content)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }
}

/// Resolve the sidecar binary bundled next to the app executable
/// (`FerriScribe.app/Contents/MacOS/ferriscribe-backup` on macOS). Returns
/// `None` when not running from a bundle with the sidecar present (dev
/// builds without `npm run build:sidecar`, or an installed app predating
/// the sidecar).
pub fn bundled_binary_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let sibling = exe.parent()?.join("ferriscribe-backup");
    sibling.is_file().then_some(sibling)
}

/// Outcome of [`sync_binary_copy_from`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryCopyOutcome {
    /// Staged copy already matched the bundled sidecar (regular file,
    /// executable, matching byte length and SHA-256).
    AlreadyCurrent(PathBuf),
    /// Staged copy was missing, stale, non-executable, or a symlink and was
    /// atomically replaced from the bundled sidecar.
    Updated(PathBuf),
}

impl BinaryCopyOutcome {
    pub fn into_path(self) -> PathBuf {
        match self {
            Self::AlreadyCurrent(p) | Self::Updated(p) => p,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::AlreadyCurrent(p) | Self::Updated(p) => p,
        }
    }
}

/// Copy the bundled sidecar into `dest_dir` and return the stable path.
/// The stable copy is what the launchd plist points at — it survives the
/// app being moved, updated, or dragged to the trash, none of which are
/// true of the path inside the .app bundle. Re-copies when the bundled
/// binary's content hash differs (app update shipped a newer tool);
/// returns the existing path unchanged when already current. Also copies
/// when the stable copy is missing the executable bit (partial install).
pub fn ensure_binary_copy(dest_dir: &Path) -> BackupResult<PathBuf> {
    let bundled = bundled_binary_path().ok_or_else(|| {
        crate::BackupError::Setup(
            "ferriscribe-backup sidecar not found next to the app executable".into(),
        )
    })?;
    copy_binary_if_changed(&bundled, dest_dir)
}

/// Copy `bundled` into `dest_dir/ferriscribe-backup` if missing, stale,
/// non-executable, or a symlink, returning whether a copy was performed.
///
/// ATOMIC: creates a unique same-dir temp file (`create_new`, `O_NOFOLLOW`,
/// mode `0755` on Unix), streams bytes, calls `sync_all`, renames onto
/// `dest`, and syncs `dest_dir` — a crash, concurrent refresh, or
/// concurrently executing `launchd` sidecar can never see a truncated binary
/// or suffer in-place Mach-O signature invalidation.
pub fn sync_binary_copy_from(bundled: &Path, dest_dir: &Path) -> BackupResult<BinaryCopyOutcome> {
    let bundled_meta = std::fs::metadata(bundled)?;
    if !bundled_meta.is_file() {
        return Err(crate::BackupError::Setup(
            "bundled ferriscribe-backup path is not a regular file".into(),
        ));
    }
    std::fs::create_dir_all(dest_dir)?;
    let dest = dest_dir.join("ferriscribe-backup");
    if binary_copy_matches(bundled, &dest) {
        return Ok(BinaryCopyOutcome::AlreadyCurrent(dest));
    }

    let tmp = dest_dir.join(format!(
        ".ferriscribe-backup.tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let write_res: std::io::Result<()> = (|| {
        let mut src = std::fs::File::open(bundled)?;
        #[cfg(unix)]
        let mut dst = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o755)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)?;
            // Enforce exact 0755 on the open descriptor regardless of umask.
            // A permissions failure must NOT be swallowed — a non-executable
            // binary means every scheduled run fails.
            file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
            file
        };
        #[cfg(not(unix))]
        let mut dst = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        std::io::copy(&mut src, &mut dst)?;
        // fsync before rename so the published bytes are durable on the new
        // inode before becoming visible at `dest`.
        dst.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    #[cfg(unix)]
    {
        let df = std::fs::File::open(dest_dir)?;
        df.sync_all()?;
    }
    Ok(BinaryCopyOutcome::Updated(dest))
}

/// Testable core of [`ensure_binary_copy`]: copy `bundled` into `dest_dir`
/// when missing, non-executable, or content-different from what's there.
pub(crate) fn copy_binary_if_changed(bundled: &Path, dest_dir: &Path) -> BackupResult<PathBuf> {
    sync_binary_copy_from(bundled, dest_dir).map(BinaryCopyOutcome::into_path)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    true
}

fn file_hash(path: &Path) -> BackupResult<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Check whether `stable` matches `bundled` using the exact same criteria as
/// [`sync_binary_copy_from`]: non-symlink regular file, executable bit
/// present, matching byte length, and matching SHA-256 content hash
/// (independent of mtime so identical-content copies never stay stuck as
/// outdated after repair).
pub fn binary_copy_matches(bundled: &Path, stable: &Path) -> bool {
    let Ok(bundled_meta) = std::fs::metadata(bundled) else {
        return false;
    };
    let Ok(stable_meta) = std::fs::symlink_metadata(stable) else {
        return false;
    };
    if !bundled_meta.is_file() || stable_meta.file_type().is_symlink() || !stable_meta.is_file() {
        return false;
    }
    if !is_executable(stable) || bundled_meta.len() != stable_meta.len() {
        return false;
    }
    match (file_hash(bundled), file_hash(stable)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Remove the plist and unload the launchd agent.
///
/// Idempotent when the plist file is already absent (`NotFound`). When a plist
/// DOES exist, real `launchctl unload` failures (other than the agent already
/// not being loaded) and plist removal errors are propagated instead of being
/// silently swallowed, so callers never claim a schedule was removed while it
/// remains active.
pub fn uninstall() -> BackupResult<()> {
    let path = plist_path()?;
    uninstall_with(&path, run_launchctl_unload)
}

fn run_launchctl_unload(path: &Path) -> BackupResult<()> {
    let output = std::process::Command::new("launchctl")
        .args(["unload", &path.to_string_lossy()])
        .output()
        .map_err(|e| {
            crate::BackupError::Setup(format!("failed to invoke launchctl unload: {e}"))
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lower = stderr.to_ascii_lowercase();
    // On macOS, unloading a plist that exists on disk but is already unloaded
    // reports "Could not find specified service" or "No such process". Treat
    // that benign already-unloaded state as ok so removing the plist finishes
    // cleanly; propagate every other launchctl error.
    if lower.contains("could not find specified service") || lower.contains("no such process") {
        return Ok(());
    }
    Err(crate::BackupError::Setup(format!(
        "launchctl unload failed with exit status {}: {}",
        output.status,
        stderr.trim()
    )))
}

pub(crate) fn uninstall_with<F>(path: &Path, unload_fn: F) -> BackupResult<()>
where
    F: FnOnce(&Path) -> BackupResult<()>,
{
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(crate::BackupError::Setup(format!(
                "failed to inspect backup schedule plist: {e}"
            )));
        }
    }
    unload_fn(path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(crate::BackupError::Setup(format!(
            "failed to remove backup schedule plist: {e}"
        ))),
    }
}

fn xml_escape(s: impl AsRef<str>) -> String {
    s.as_ref()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ScheduleConfig {
        ScheduleConfig {
            binary_path: PathBuf::from("/usr/local/bin/ferriscribe-backup"),
            hour: 3,
            minute: 30,
            url: "http://100.64.0.2:8741".into(),
            token: "tok&<xml>".into(),
            dest_dir: None,
            data_dir: PathBuf::from("/tmp/custom-data"),
            snapshots_dir: PathBuf::from("/tmp/snaps"),
            recordings_dir: None,
            log_dir: PathBuf::from("/tmp/logs"),
        }
    }

    #[test]
    fn plist_contains_label_schedule_and_escaped_args() {
        let plist = render_plist(&cfg());
        assert!(plist.contains(&format!("<string>{LAUNCHD_LABEL}</string>")));
        assert!(plist.contains("<integer>3</integer>"), "hour");
        assert!(plist.contains("<integer>30</integer>"), "minute");
        assert!(plist.contains("backup-and-push"));
        // The token contains XML specials — must be escaped in the
        // EnvironmentVariables dict.
        assert!(plist.contains("tok&amp;&lt;xml&gt;"), "token escaped");
        assert!(!plist.contains("tok&<xml>"), "no raw specials");
    }

    /// The append token must ride in EnvironmentVariables (the plist is
    /// written mode 0600), never in ProgramArguments where any local
    /// user could read it via `ps`.
    #[test]
    fn token_travels_via_env_vars_not_argv() {
        let args = schedule_args(&cfg());
        assert!(
            !args.contains(&"--token".to_string()),
            "argv must not carry the token"
        );
        assert!(
            !args.iter().any(|a| a.contains("tok&<xml>")),
            "no argv element may embed the token"
        );
        let plist = render_plist(&cfg());
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains("<key>FERRISCRIBE_BACKUP_APPEND_TOKEN</key>"));

        // Local-only and folder configs carry no token at all.
        let mut local = cfg();
        local.url = String::new();
        assert!(!render_plist(&local).contains("EnvironmentVariables"));
        let mut folder = cfg();
        folder.dest_dir = Some(PathBuf::from("/Volumes/BK"));
        assert!(!render_plist(&folder).contains("EnvironmentVariables"));
    }

    /// The plist file must be written atomically with owner-only permissions
    /// (0600), healing looser-mode legacy plists and refusing pre-planted
    /// symlinks.
    #[test]
    fn write_plist_atomically_is_owner_only_and_refuses_symlinks() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("agent.plist");
        write_plist_atomically(&path, b"<plist>v1</plist>").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"<plist>v1</plist>");

        // No leftover temp sibling.
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["agent.plist".to_string()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "plist must be 0600");

            // Re-writing over a pre-existing looser-mode plist heals it atomically.
            std::fs::remove_file(&path).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o644)
                .open(&path)
                .unwrap();
            write_plist_atomically(&path, b"<plist>v2</plist>").unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "existing plist healed to 0600");
            assert_eq!(std::fs::read(&path).unwrap(), b"<plist>v2</plist>");

            // Pre-planted symlink must be refused without writing through it.
            let target = dir.path().join("victim.txt");
            std::fs::write(&target, b"untouched").unwrap();
            let link = dir.path().join("linked.plist");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let err = write_plist_atomically(&link, b"<plist>evil</plist>")
                .expect_err("symlinked plist path must be refused");
            assert!(err.to_string().contains("symlink"), "{err}");
            assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_launchctl_load_checks_exit_status() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("agent.plist");
        std::fs::write(&path, b"<plist/>").unwrap();

        run_launchctl_load("/usr/bin/true", &path).expect("exit 0 succeeds");
        let err = run_launchctl_load("/usr/bin/false", &path)
            .expect_err("non-zero launchctl exit must fail");
        assert!(err.to_string().contains("launchctl load failed"), "{err}");
    }

    #[test]
    fn schedule_args_shape() {
        let args = schedule_args(&cfg());
        assert_eq!(args[1], "backup-and-push");
        assert!(args.contains(&"--url".to_string()));
        let data_idx = args.iter().position(|a| a == "--data-dir").unwrap();
        assert_eq!(args[data_idx + 1], "/tmp/custom-data");
        // By default scheduled plists omit --recordings-dir so the job
        // resolves the live storage_path read-only from medical.db.
        assert!(
            !args.contains(&"--recordings-dir".to_string()),
            "default scheduled plist must omit --recordings-dir"
        );
        assert!(
            !render_plist(&cfg()).contains("--recordings-dir"),
            "rendered default plist must not bake --recordings-dir"
        );

        // Explicit CLI override still emits --recordings-dir when Some.
        let mut explicit = cfg();
        explicit.recordings_dir = Some(PathBuf::from("/Volumes/Audio/recordings"));
        let explicit_args = schedule_args(&explicit);
        let idx = explicit_args
            .iter()
            .position(|a| a == "--recordings-dir")
            .unwrap();
        assert_eq!(explicit_args[idx + 1], "/Volumes/Audio/recordings");

        // Local-only config drops url/token args.
        let mut local = cfg();
        local.url = String::new();
        let args = schedule_args(&local);
        assert!(!args.contains(&"--url".to_string()));
    }

    #[test]
    fn schedule_args_use_dest_when_set_and_drop_url() {
        let mut c = cfg();
        c.dest_dir = Some(PathBuf::from("/Volumes/BackupDrive/ferriscribe"));
        let args = schedule_args(&c);
        let idx = args.iter().position(|a| a == "--dest").unwrap();
        assert_eq!(args[idx + 1], "/Volumes/BackupDrive/ferriscribe");
        assert!(!args.contains(&"--url".to_string()), "dest wins over url");
        assert!(!args.contains(&"--token".to_string()));
    }

    #[test]
    fn plist_adds_start_on_mount_for_volumes_dest_only() {
        let mut c = cfg();
        c.dest_dir = Some(PathBuf::from("/Volumes/BackupDrive/ferriscribe"));
        let plist = render_plist(&c);
        assert!(
            plist.contains("<key>StartOnMount</key>"),
            "USB dest mounts fire catch-up"
        );

        // A non-/Volumes folder (NAS mount point elsewhere, cloud folder):
        // daily schedule only, no StartOnMount spam.
        let mut c2 = cfg();
        c2.dest_dir = Some(PathBuf::from("/Users/me/backup-folder"));
        assert!(!render_plist(&c2).contains("<key>StartOnMount</key>"));

        // Agent target: unchanged behavior.
        assert!(!render_plist(&cfg()).contains("<key>StartOnMount</key>"));
    }

    #[test]
    fn copy_binary_if_changed_copies_missing_then_skips_unchanged() {
        let src_dir = tempfile::TempDir::new().unwrap();
        let bundled = src_dir.path().join("ferriscribe-backup");
        std::fs::write(&bundled, b"tool-bytes-v1").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bundled, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let dest_dir = tempfile::TempDir::new().unwrap();
        let dest = copy_binary_if_changed(&bundled, dest_dir.path()).unwrap();
        assert!(dest.is_file());
        // Atomic copy leaves no temp sibling behind.
        assert!(
            !dest.with_extension("tmp").exists(),
            "no .tmp residue after copy"
        );

        // Idempotent: same content → no error, path unchanged.
        let dest2 = copy_binary_if_changed(&bundled, dest_dir.path()).unwrap();
        assert_eq!(dest, dest2);

        // A NEWER bundled tool (different bytes) replaces the stale copy —
        // the "app update shipped a newer backup tool" path.
        std::fs::write(&bundled, b"tool-bytes-v2").unwrap();
        copy_binary_if_changed(&bundled, dest_dir.path()).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"tool-bytes-v2");
    }

    #[test]
    fn copy_binary_if_changed_restores_missing_exec_bit() {
        // A copy written without the exec bit (partial install / manual
        // copy) must be repaired even when the bytes match.
        let src_dir = tempfile::TempDir::new().unwrap();
        let bundled = src_dir.path().join("ferriscribe-backup");
        std::fs::write(&bundled, b"tool-bytes").unwrap();
        let dest_dir = tempfile::TempDir::new().unwrap();
        let dest = dest_dir.path().join("ferriscribe-backup");
        std::fs::write(&dest, b"tool-bytes").unwrap(); // same bytes, no +x

        copy_binary_if_changed(&bundled, dest_dir.path()).unwrap();
        assert!(is_executable(&dest), "exec bit must be restored");
    }

    #[test]
    fn binary_copy_matches_ignores_mtime_and_checks_hash_and_exec() {
        let src_dir = tempfile::TempDir::new().unwrap();
        let bundled = src_dir.path().join("ferriscribe-backup");
        std::fs::write(&bundled, b"same-tool-bytes").unwrap();

        let dest_dir = tempfile::TempDir::new().unwrap();
        let stable = copy_binary_if_changed(&bundled, dest_dir.path()).unwrap();
        assert!(binary_copy_matches(&bundled, &stable));

        // Identical content with different mtime (e.g. after copy/repair) still matches.
        std::thread::sleep(std::time::Duration::from_millis(15));
        std::fs::write(&bundled, b"same-tool-bytes").unwrap();
        assert!(
            binary_copy_matches(&bundled, &stable),
            "identical bytes with newer mtime must stay matched"
        );

        // Different bytes → mismatch; repair restores match.
        std::fs::write(&bundled, b"newer-tool-bytes").unwrap();
        assert!(!binary_copy_matches(&bundled, &stable));
        copy_binary_if_changed(&bundled, dest_dir.path()).unwrap();
        assert!(binary_copy_matches(&bundled, &stable));

        // Missing exec bit → mismatch on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stable, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!binary_copy_matches(&bundled, &stable));
            copy_binary_if_changed(&bundled, dest_dir.path()).unwrap();
            assert!(binary_copy_matches(&bundled, &stable));
        }
    }

    #[test]
    fn uninstall_with_is_idempotent_when_absent_and_propagates_failures() {
        let dir = tempfile::TempDir::new().unwrap();
        let missing = dir.path().join("missing.plist");
        let mut unload_called = false;
        uninstall_with(&missing, |_| {
            unload_called = true;
            Ok(())
        })
        .expect("absent plist is idempotent");
        assert!(!unload_called, "unload must not run when plist is absent");

        // Unload failure propagates and leaves the plist untouched.
        let present = dir.path().join("present.plist");
        std::fs::write(&present, b"<plist/>").unwrap();
        let err = uninstall_with(&present, |_| {
            Err(crate::BackupError::Setup("launchctl unload failed".into()))
        })
        .expect_err("unload failure must propagate");
        assert!(err.to_string().contains("launchctl unload failed"));
        assert!(present.exists(), "plist stays on disk when unload fails");

        // Removal failure propagates (directory at plist path cannot be removed by remove_file).
        let dir_as_plist = dir.path().join("dir.plist");
        std::fs::create_dir(&dir_as_plist).unwrap();
        let err = uninstall_with(&dir_as_plist, |_| Ok(()))
            .expect_err("remove_file failure must propagate");
        assert!(
            err.to_string()
                .contains("failed to remove backup schedule plist")
        );

        // Normal removal succeeds.
        uninstall_with(&present, |_| Ok(())).expect("normal uninstall succeeds");
        assert!(!present.exists());
    }

    #[test]
    fn sync_binary_copy_from_replaces_atomically_with_new_inode_and_no_temp_residue() {
        let src_dir = tempfile::TempDir::new().unwrap();
        let bundled = src_dir.path().join("ferriscribe-backup");
        std::fs::write(&bundled, b"sidecar-v1").unwrap();

        let dest_dir = tempfile::TempDir::new().unwrap();
        let first = sync_binary_copy_from(&bundled, dest_dir.path()).unwrap();
        let dest = match first {
            BinaryCopyOutcome::Updated(p) => p,
            other => panic!("expected Updated on first copy, got {other:?}"),
        };
        assert_eq!(std::fs::read(&dest).unwrap(), b"sidecar-v1");

        // No leftover temp siblings in dest_dir.
        let entries = || -> Vec<String> {
            std::fs::read_dir(dest_dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(entries(), vec!["ferriscribe-backup".to_string()]);

        #[cfg(unix)]
        let ino_v1 = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = std::fs::metadata(&dest).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o755);
            meta.ino()
        };

        // Already current -> no rewrite (same inode on Unix).
        let second = sync_binary_copy_from(&bundled, dest_dir.path()).unwrap();
        assert_eq!(second, BinaryCopyOutcome::AlreadyCurrent(dest.clone()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                std::fs::metadata(&dest).unwrap().ino(),
                ino_v1,
                "AlreadyCurrent must not rewrite or swap inode"
            );
        }

        // Updated bundled bytes -> atomic rename onto a fresh inode so any
        // concurrently executing launchd process keeps running off the old inode.
        std::fs::write(&bundled, b"sidecar-v2-updated").unwrap();
        let third = sync_binary_copy_from(&bundled, dest_dir.path()).unwrap();
        assert_eq!(third, BinaryCopyOutcome::Updated(dest.clone()));
        assert_eq!(std::fs::read(&dest).unwrap(), b"sidecar-v2-updated");
        assert_eq!(entries(), vec!["ferriscribe-backup".to_string()]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = std::fs::metadata(&dest).unwrap();
            assert_ne!(
                meta.ino(),
                ino_v1,
                "atomic update must replace via a new inode, never overwrite in place"
            );
            assert_eq!(meta.permissions().mode() & 0o777, 0o755);

            // A symlink at `dest` pointing at `bundled` is NOT considered a valid
            // stable copy and must be atomically replaced with a real file copy
            // without modifying `bundled`.
            std::fs::remove_file(&dest).unwrap();
            std::os::unix::fs::symlink(&bundled, &dest).unwrap();
            assert!(
                !binary_copy_matches(&bundled, &dest),
                "symlink at stable path must not count as a valid stable copy"
            );
            let fourth = sync_binary_copy_from(&bundled, dest_dir.path()).unwrap();
            assert_eq!(fourth, BinaryCopyOutcome::Updated(dest.clone()));
            assert!(
                !std::fs::symlink_metadata(&dest)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlink must be replaced with a regular file copy"
            );
            assert_eq!(std::fs::read(&bundled).unwrap(), b"sidecar-v2-updated");
            assert_eq!(std::fs::read(&dest).unwrap(), b"sidecar-v2-updated");
        }
    }
}
