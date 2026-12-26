pub mod audio;
pub mod backup;
pub mod chat;
pub mod chat_docs;
pub mod conditions;
pub mod content_sync;
pub mod context_templates;
pub(crate) mod edit_barrier;
pub mod edit_operations;
pub mod export;
pub mod generated_drafts;
pub mod generation;
pub mod icd;
pub mod letter_audiences;
pub mod logging;
pub mod models;
pub mod ocr;
pub mod pipeline;
pub mod providers;
pub mod quit;
pub mod recordings;
pub mod recordings_edit;
pub mod recovery;
pub mod restart;
pub mod screenshot_ocr;
pub mod settings;
pub mod sharing;
pub mod specialty;
pub(crate) mod sse_sync;
pub mod support;
pub mod training_corpus;
pub mod training_corpus_export;
pub mod transcription;
pub mod translation;
pub mod user_dictionary;
pub mod vocabulary;

use std::path::{Path, PathBuf};

use medical_core::error::{AppError, AppResult};
use medical_db::Database;

/// Convert a tokio JoinError into an AppError. Used by spawn_blocking call
/// sites to avoid repeating the format! boilerplate 36 times.
pub fn join_err(e: tokio::task::JoinError) -> AppError {
    AppError::Other(format!("Task join error: {e}"))
}

/// Strip Windows extended-length verbatim prefixes (`\\?\` and `\\?\UNC\`)
/// returned by `Path::canonicalize()` on Windows so system-directory checks
/// cannot be bypassed.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

/// Check a Windows path string (which may carry a `\\?\` verbatim prefix)
/// against Windows system directories using component-wise prefix matching.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn check_windows_system_dirs(raw: &str) -> AppResult<()> {
    let stripped = strip_windows_verbatim_prefix(raw);
    let normalized = stripped.replace('/', "\\");
    let lower = normalized.to_ascii_lowercase();
    let win_dangerous = [
        "C:\\Windows",
        "C:\\Program Files",
        "C:\\Program Files (x86)",
        "C:\\ProgramData",
    ];
    for d in &win_dangerous {
        let d_lower = d.to_ascii_lowercase();
        if lower == d_lower || lower.starts_with(&format!("{d_lower}\\")) {
            return Err(AppError::Other(format!(
                "Access denied: path targets a system directory ({d})"
            )));
        }
    }
    Ok(())
}

/// Check a canonical Unix/macOS path against dangerous system directories
/// using component-wise [`Path::starts_with`] so sibling names such as
/// `/libdata` are not falsely rejected by `/lib`.
pub(crate) fn check_unix_system_dirs(canonical: &Path) -> AppResult<()> {
    let dangerous = [
        "/etc",
        "/private/etc",
        "/var",
        "/private/var",
        "/usr",
        "/bin",
        "/sbin",
        "/boot",
        "/dev",
        "/proc",
        "/sys",
        "/root",
        "/lib",
        "/lib64",
        "/System",
        "/Library",
    ];
    for d in &dangerous {
        if canonical.starts_with(Path::new(d)) {
            return Err(AppError::Other(format!(
                "Access denied: path targets a system directory ({d})"
            )));
        }
    }
    Ok(())
}

/// Validate that a user-supplied file path is safe to read from or write to.
/// Rejects paths that traverse outside the allowed directories.
/// For SAVE operations (export), the path should be under a user-chosen directory
/// (we can't sandbox to app-data because the user picks where to save via a dialog).
/// Instead, we validate it's an absolute path with no traversal components and
/// doesn't target sensitive system files.
pub fn validate_user_path(path: &str) -> AppResult<PathBuf> {
    let p = PathBuf::from(path);

    // Must be absolute (no relative traversal).
    if !p.is_absolute() {
        return Err(AppError::Other("Path must be absolute".into()));
    }

    // Reject symlinks (including dangling symlinks, where `p.exists()` is
    // false and falling back to parent canonicalization would permit writing
    // through the dangling link into a blocked directory).
    match std::fs::symlink_metadata(&p) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(AppError::Other(
                    "Access denied: symlinks are not allowed".into(),
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(AppError::Other(format!("Invalid path: {e}")));
        }
    }

    // Normalize the path (resolves .. and .).
    let canonical = if p.exists() {
        p.canonicalize()
            .map_err(|e| AppError::Other(format!("Invalid path: {e}")))?
    } else {
        // For paths that don't exist yet (save targets), canonicalize the parent.
        let parent = p.parent().unwrap_or(&p);
        let canonical_parent = parent
            .canonicalize()
            .map_err(|e| AppError::Other(format!("Invalid directory: {e}")))?;
        canonical_parent.join(p.file_name().unwrap_or_default())
    };

    // Block known-dangerous system directories (component-wise).
    check_unix_system_dirs(&canonical)?;

    // Windows: strip `\\?\` verbatim prefix and block system directories.
    #[cfg(target_os = "windows")]
    {
        let canonical_str = canonical.to_string_lossy();
        check_windows_system_dirs(&canonical_str)?;
    }

    // Block hidden files/directories used for persistence (e.g., .bashrc, .ssh/authorized_keys)
    // using component-wise inspection.
    let blocked_components = [
        ".bashrc",
        ".bash_profile",
        ".profile",
        ".ssh",
        "authorized_keys",
    ];
    for component in canonical.components() {
        if let std::path::Component::Normal(name) = component
            && let Some(name_str) = name.to_str()
            && blocked_components.contains(&name_str)
        {
            return Err(AppError::Other(format!(
                "Access denied: path targets a sensitive file ({name_str})"
            )));
        }
    }

    Ok(canonical)
}

/// Validate that `raw_path` points to a safe, existing, writable directory
/// suitable for storing audio recordings or backups.
pub(crate) fn validate_writable_directory(raw_path: &str, label: &str) -> AppResult<PathBuf> {
    let canonical = validate_user_path(raw_path)?;
    if !canonical.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "{label} folder not found or is not a directory"
        )));
    }
    let probe = canonical.join(format!(".ferriscribe-probe-{}", uuid::Uuid::new_v4()));
    let write_res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(b"probe")
        });
    if write_res.is_err() {
        let _ = std::fs::remove_file(&probe);
        return Err(AppError::InvalidInput(format!(
            "FerriScribe cannot write to this {label} folder — check folder permissions"
        )));
    }
    if let Err(e) = std::fs::remove_file(&probe) {
        tracing::warn!(error = %e, "could not remove directory write probe");
        return Err(AppError::InvalidInput(format!(
            "FerriScribe cannot clean up files in this {label} folder — check folder permissions"
        )));
    }
    Ok(canonical)
}

/// Load the full `AppConfig` (with migrations applied) from the DB inside
/// `spawn_blocking`, so the SQLite pool checkout + JSON parse never stall the
/// Tokio async runtime worker. `context` names the calling feature for error
/// messages (e.g. "chat", "audio", "preflight").
///
/// Returns a hard error if the settings can't be read — a silent fallback to
/// defaults would route requests to the wrong provider/model. Best-effort
/// single-field reads (with explicit fallbacks) stay at their call sites.
pub async fn load_app_config(
    db: &std::sync::Arc<Database>,
    context: &str,
) -> AppResult<medical_core::types::settings::AppConfig> {
    let db = std::sync::Arc::clone(db);
    let context = context.to_string();
    tokio::task::spawn_blocking(
        move || -> AppResult<medical_core::types::settings::AppConfig> {
            let conn = db
                .conn()
                .map_err(|e| AppError::Config(format!("Failed to load {context} settings: {e}")))?;
            let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn)
                .map_err(|e| AppError::Config(format!("Failed to load {context} settings: {e}")))?;
            cfg.migrate();
            Ok(cfg)
        },
    )
    .await
    .map_err(join_err)?
}

/// Resolve a per-feature model override (`ocr_model`, `translation_model`)
/// to the model a request should carry: the override when set (non-empty),
/// else the global `ai_model`. Empty overrides mean "inherit" — the
/// frontend saves the sentinel as null, but hand-edited/synced configs can
/// carry `Some("")`.
pub fn feature_model_or_global(override_model: Option<&str>, global: &str) -> String {
    override_model
        .filter(|m| !m.is_empty())
        .unwrap_or(global)
        .to_string()
}

/// Cancel the SSE subscriber task tracked by `slot` and install `new_token`
/// in its place (or clear the slot when `None` — used when the sync gates
/// fail, e.g. the user unpaired, so a previous subscriber doesn't keep
/// reconnecting with stale credentials forever).
pub fn swap_sse_cancel_token(
    slot: &std::sync::Arc<std::sync::Mutex<Option<tokio_util::sync::CancellationToken>>>,
    label: &str,
    new_token: Option<tokio_util::sync::CancellationToken>,
) -> AppResult<()> {
    let mut guard = slot
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("{label}: {e}")))?;
    if let Some(old) = guard.take() {
        old.cancel();
    }
    *guard = new_token;
    Ok(())
}

/// Ensure a custom user-configured recordings directory exists without
/// clobbering permissions on an already-existing user directory (or rejecting
/// a symlinked `storage_path`). Newly created directories use `0700` on Unix.
fn ensure_custom_recordings_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(dir)
            }
        }
        Err(e) => Err(e),
    }
}

/// Resolve the recordings directory from settings using an already-checked-out
/// SQLite connection, avoiding a re-entrant `r2d2` pool checkout.
///
/// If the user has configured a custom `storage_path`, use it.
/// Otherwise fall back to `{data_dir}/recordings` (enforced `0700` on Unix).
pub fn resolve_recordings_dir_with_conn(
    conn: &medical_db::Connection,
    data_dir: &Path,
) -> AppResult<PathBuf> {
    let custom = medical_db::settings::SettingsRepo::load_config(conn)
        .ok()
        .map(|mut c| {
            c.migrate();
            c
        })
        .and_then(|cfg| cfg.storage_path.filter(|s| !s.is_empty()))
        .map(PathBuf::from);
    match custom {
        Some(dir) => {
            ensure_custom_recordings_dir(&dir)?;
            Ok(dir)
        }
        None => {
            let dir = data_dir.join("recordings");
            medical_security::secure_fs::ensure_private_dir(&dir)?;
            Ok(dir)
        }
    }
}

/// Resolve the recordings directory from settings.
///
/// If the user has configured a custom `storage_path`, use it.
/// Otherwise fall back to `{data_dir}/recordings` (enforced `0700` on Unix).
pub fn resolve_recordings_dir(db: &Database, data_dir: &Path) -> AppResult<PathBuf> {
    if let Ok(conn) = db.conn() {
        return resolve_recordings_dir_with_conn(&conn, data_dir);
    }
    let dir = data_dir.join("recordings");
    medical_security::secure_fs::ensure_private_dir(&dir)?;
    Ok(dir)
}

/// Extract the inner payload from an `AppError`, avoiding thiserror's
/// category-prefix (e.g., `"Processing error: "`). Used when re-wrapping
/// an existing `AppError` so we don't double-prefix the stored/emitted message.
pub(super) fn unwrap_app_error_message(err: AppError) -> String {
    match err {
        AppError::Database { message: s, .. }
        | AppError::Security { message: s, .. }
        | AppError::Audio { message: s, .. }
        | AppError::AiProvider { message: s, .. }
        | AppError::SttProvider { message: s, .. }
        | AppError::TtsProvider { message: s, .. }
        | AppError::Agent { message: s, .. }
        | AppError::Rag { message: s, .. }
        | AppError::Processing { message: s, .. }
        | AppError::Export { message: s, .. }
        | AppError::Translation { message: s, .. }
        | AppError::Config(s)
        | AppError::InvalidInput(s)
        | AppError::MutexPoisoned(s)
        | AppError::HttpClient(s)
        | AppError::Other(s) => s,
        AppError::Io(e) => e.to_string(),
        AppError::Serialization(e) => e.to_string(),
        AppError::Cancelled => "Cancelled".to_string(),
        AppError::EndpointOffline { .. } => err.to_string(),
        AppError::InvalidEndpoint { .. } => err.to_string(),
    }
}

/// Borrowing variant of [`unwrap_app_error_message`] for sites that only
/// hold a reference (e.g., progress-emit strings inspecting a `&AppError`
/// from a `Result<_, AppError>`). `AppError` does not derive `Clone`
/// (because `std::io::Error` is not `Clone`), so we avoid moving/cloning
/// the error and return an owned `String` from the borrowed variants.
pub(super) fn unwrap_app_error_message_ref(err: &AppError) -> String {
    match err {
        AppError::Database { message: s, .. }
        | AppError::Security { message: s, .. }
        | AppError::Audio { message: s, .. }
        | AppError::AiProvider { message: s, .. }
        | AppError::SttProvider { message: s, .. }
        | AppError::TtsProvider { message: s, .. }
        | AppError::Agent { message: s, .. }
        | AppError::Rag { message: s, .. }
        | AppError::Processing { message: s, .. }
        | AppError::Export { message: s, .. }
        | AppError::Translation { message: s, .. }
        | AppError::Config(s)
        | AppError::InvalidInput(s)
        | AppError::MutexPoisoned(s)
        | AppError::HttpClient(s)
        | AppError::Other(s) => s.clone(),
        AppError::Io(e) => e.to_string(),
        AppError::Serialization(e) => e.to_string(),
        AppError::Cancelled => "Cancelled".to_string(),
        AppError::EndpointOffline { .. } => err.to_string(),
        AppError::InvalidEndpoint { .. } => err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_model_prefers_override_and_treats_empty_as_inherit() {
        // Set override wins; unset and empty-string both inherit the global.
        assert_eq!(
            feature_model_or_global(Some("qwen3:1.7b"), "qwen3:8b"),
            "qwen3:1.7b"
        );
        assert_eq!(feature_model_or_global(None, "qwen3:8b"), "qwen3:8b");
        assert_eq!(feature_model_or_global(Some(""), "qwen3:8b"), "qwen3:8b");
        // Both unset — empty on the wire (Ollama rejects with a clear error).
        assert_eq!(feature_model_or_global(None, ""), "");
    }

    #[test]
    fn unwrap_app_error_message_strips_all_category_prefixes() {
        assert_eq!(
            unwrap_app_error_message(AppError::ai_provider("bad key".to_string())),
            "bad key"
        );
        assert_eq!(
            unwrap_app_error_message(AppError::database("db down")),
            "db down"
        );
        assert_eq!(unwrap_app_error_message(AppError::Cancelled), "Cancelled");
    }

    #[test]
    fn unwrap_app_error_message_ref_strips_all_category_prefixes() {
        assert_eq!(
            unwrap_app_error_message_ref(&AppError::ai_provider("bad key".to_string())),
            "bad key"
        );
        assert_eq!(
            unwrap_app_error_message_ref(&AppError::database("db down")),
            "db down"
        );
        assert_eq!(
            unwrap_app_error_message_ref(&AppError::Cancelled),
            "Cancelled"
        );
    }

    #[test]
    fn strip_windows_verbatim_prefix_handles_drive_and_unc() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Windows\System32"),
            r"C:\Windows\System32"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\file"),
            r"\\server\share\file"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"C:\Users\dr"),
            r"C:\Users\dr"
        );
    }

    #[test]
    fn check_windows_system_dirs_blocks_verbatim_system_paths_and_allows_siblings() {
        assert!(check_windows_system_dirs(r"\\?\C:\Windows\System32\cmd.exe").is_err());
        assert!(check_windows_system_dirs(r"\\?\c:\windows").is_err());
        assert!(check_windows_system_dirs(r"\\?\C:\Program Files\App").is_err());
        assert!(check_windows_system_dirs(r"\\?\C:\ProgramData\Secret").is_err());
        // Sibling prefix must NOT be falsely rejected.
        assert!(check_windows_system_dirs(r"\\?\C:\WindowsBackup\recordings").is_ok());
        assert!(check_windows_system_dirs(r"\\?\C:\Users\clinician\Recordings").is_ok());
    }

    #[test]
    fn check_unix_system_dirs_blocks_macos_private_and_system_but_allows_siblings() {
        for blocked in [
            "/etc",
            "/etc/hosts",
            "/private/etc/hosts",
            "/var/log",
            "/private/var/log",
            "/System/Library/CoreServices",
            "/Library/Preferences",
            "/lib/x86_64-linux-gnu",
        ] {
            assert!(
                check_unix_system_dirs(Path::new(blocked)).is_err(),
                "{blocked} must be blocked"
            );
        }
        for allowed in [
            "/libdata/ferriscribe",
            "/etcetera/notes",
            "/private/tmp/ferriscribe-test",
            "/Users/clinician/Recordings",
            "/Volumes/ClinicBackup",
        ] {
            assert!(
                check_unix_system_dirs(Path::new(allowed)).is_ok(),
                "{allowed} must NOT be falsely blocked"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn validate_user_path_blocks_relative_system_and_dotfiles_and_allows_tmp() {
        assert!(validate_user_path("relative/path").is_err());
        assert!(validate_user_path("/etc/hosts").is_err());
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let ok_file = dir.path().join("notes.pdf");
        assert!(validate_user_path(&ok_file.to_string_lossy()).is_ok());

        let ssh_dir = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let auth_keys = ssh_dir.join("authorized_keys");
        assert!(validate_user_path(&auth_keys.to_string_lossy()).is_err());
        let bashrc = dir.path().join(".bashrc");
        assert!(validate_user_path(&bashrc.to_string_lossy()).is_err());

        // P1-20 regression: reject both live and dangling symlinks.
        let target_file = dir.path().join("real.txt");
        std::fs::write(&target_file, "ok").unwrap();
        let live_link = dir.path().join("live_link.txt");
        std::os::unix::fs::symlink(&target_file, &live_link).unwrap();
        assert!(
            validate_user_path(&live_link.to_string_lossy()).is_err(),
            "live symlink must be rejected"
        );

        let dangling_link = dir.path().join("dangling_link.txt");
        std::os::unix::fs::symlink("/etc/ferriscribe_nonexistent_target", &dangling_link).unwrap();
        assert!(
            validate_user_path(&dangling_link.to_string_lossy()).is_err(),
            "dangling symlink pointing into a blocked directory must be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_recordings_dir_creates_owner_only_0700_default_directory() {
        use std::os::unix::fs::PermissionsExt;
        let db = Database::open_in_memory().expect("db");
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = resolve_recordings_dir(&db, tmp.path()).expect("resolve recordings dir");
        assert_eq!(dir, tmp.path().join("recordings"));
        let mode = std::fs::symlink_metadata(&dir)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "default recordings dir must be 0700 on Unix");
    }
}
