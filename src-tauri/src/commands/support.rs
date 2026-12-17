//! Support bundle export — PHI-redacted log file concatenation for
//! troubleshooting. The user triggers this from Settings → About →
//! "Share logs for support".

use std::path::Path;

use medical_core::error::{AppError, AppResult};
use medical_security::audit_logger::AuditLogger;

/// Generate a PHI-redacted support bundle from all log files in `log_dir`.
///
/// Reads every `.log` file (sorted oldest-first by modified time),
/// concatenates them with `=== <filename> ===` separators, prepends a
/// bundle header with app version + timestamp, and runs the entire string
/// through [`AuditLogger::redact_for_log`].
pub fn export_support_bundle_inner(log_dir: &Path) -> AppResult<String> {
    // 1. Collect all log files sorted by modified time (oldest first).
    // tracing-appender names files `ferri-scribe.log.2026-06-27` (prefix
    // + date), so we match filenames containing `.log` rather than checking
    // the final extension (which would be the date, not "log").
    let mut log_files: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    let entries = std::fs::read_dir(log_dir)?;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_log = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.contains(".log"));
        if is_log
            && let Ok(meta) = path.metadata()
            && let Ok(modified) = meta.modified()
        {
            log_files.push((modified, path));
        }
    }

    if log_files.is_empty() {
        return Err(AppError::Other(
            "No log files found in the log directory.".into(),
        ));
    }

    log_files.sort_by_key(|(time, _)| *time);

    // 2. Concatenate with file separators.
    let mut bundle = String::new();
    bundle.push_str("FerriScribe Support Bundle\n");
    bundle.push_str(&format!("Version: {}\n", env!("CARGO_PKG_VERSION")));
    bundle.push_str(&format!(
        "Generated: {}\n",
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ")
    ));
    bundle.push_str(&format!("Log files: {}\n\n", log_files.len()));

    for (_, path) in &log_files {
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        bundle.push_str(&format!("=== {filename} ===\n"));
        match std::fs::read_to_string(path) {
            Ok(content) => bundle.push_str(&content),
            Err(e) => bundle.push_str(&format!("[read error: {e}]\n")),
        }
        bundle.push('\n');
    }

    // 3. Scrub historical log lines for sensitive key=value fields and local
    //    home paths in addition to structured PHI regex redaction (#11).
    let mut scrubbed = String::with_capacity(bundle.len());
    for line in bundle.lines() {
        let lower = line.to_ascii_lowercase();
        let has_sensitive_kv = lower.contains("filename=")
            || lower.contains("patient_name=")
            || lower.contains("transcript=")
            || lower.contains("soap_note=");
        if has_sensitive_kv {
            scrubbed.push_str("[REDACTED_SENSITIVE_LOG_LINE]\n");
        } else {
            scrubbed.push_str(&AuditLogger::redact_for_log(line));
            scrubbed.push('\n');
        }
    }
    Ok(scrubbed)
}

/// Validate `file_path` via [`crate::commands::validate_user_path`], generate
/// the redacted support bundle from `log_dir`, and write it to disk.
fn export_support_bundle_to_path(log_dir: &Path, file_path: &str) -> AppResult<()> {
    let validated_path = crate::commands::validate_user_path(file_path)?;
    let bundle = export_support_bundle_inner(log_dir)?;
    std::fs::write(&validated_path, &bundle)?;
    Ok(())
}

/// Export all app logs as a PHI-redacted plain-text file.
///
/// Reads every `.log` file from the log directory, concatenates them,
/// redacts PHI (phone numbers, SSNs, emails, DOBs, MRNs, addresses),
/// and writes the result to `file_path`. The user chooses the path via
/// a frontend save-file dialog.
#[tauri::command]
pub async fn export_support_bundle(file_path: String) -> AppResult<()> {
    let log_dir = crate::log_dir();

    // Same in-flight tracking as export_audio: the bundle is
    // PHI-REDACTED before this write (not PHI-bearing), but the write is
    // a single non-atomic fs::write to a user-chosen path, so the quit
    // path refuses while it runs rather than truncate it.
    let _export = crate::commands::quit::track_file_export();

    // Path validation, log reading, AND file write all run on spawn_blocking
    // so none block the Tauri IPC thread (P1-20).
    tokio::task::spawn_blocking(move || export_support_bundle_to_path(&log_dir, &file_path))
        .await
        .map_err(crate::commands::join_err)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn bundle_includes_header_and_file_separators() {
        let dir = TempDir::new().unwrap();
        // tracing-appender names files `ferri-scribe.log.2026-06-27` (the
        // .log prefix + date suffix), so the test must use that pattern.
        fs::write(
            dir.path().join("ferri-scribe.log.2026-06-26"),
            "2026-06-26 INFO Old log entry\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("ferri-scribe.log.2026-06-27"),
            "2026-06-27 INFO New log entry\n",
        )
        .unwrap();

        let bundle = export_support_bundle_inner(dir.path()).unwrap();

        assert!(
            bundle.contains("FerriScribe Support Bundle"),
            "must have bundle header"
        );
        assert!(bundle.contains("=== "), "must have file separators");
        assert!(
            bundle.contains("Old log entry"),
            "must include older file content"
        );
        assert!(
            bundle.contains("New log entry"),
            "must include newer file content"
        );
    }

    #[test]
    fn bundle_redacts_phi() {
        let dir = TempDir::new().unwrap();
        let phi_line = "2026-06-27 INFO Called patient at (604) 555-0199\n";
        fs::write(dir.path().join("ferri-scribe.log.2026-06-27"), phi_line).unwrap();

        let bundle = export_support_bundle_inner(dir.path()).unwrap();

        assert!(
            !bundle.contains("(604) 555-0199"),
            "phone number must be redacted: got:\n{bundle}"
        );
    }

    #[test]
    fn bundle_errors_when_no_logs() {
        let dir = TempDir::new().unwrap();
        let result = export_support_bundle_inner(dir.path());
        assert!(result.is_err(), "empty directory should error");
    }

    /// P1-20 regression: support bundle export must enforce `validate_user_path`
    /// on IPC-supplied output paths (rejecting relative, system, dotfile, and
    /// dangling symlink targets while allowing normal user paths).
    #[cfg(unix)]
    #[test]
    fn export_support_bundle_validates_destination_path() {
        let log_dir = TempDir::new().unwrap();
        fs::write(
            log_dir.path().join("ferri-scribe.log.2026-06-27"),
            "2026-06-27 INFO test\n",
        )
        .unwrap();

        assert!(
            export_support_bundle_to_path(log_dir.path(), "relative/bundle.txt").is_err(),
            "relative path must be rejected"
        );
        assert!(
            export_support_bundle_to_path(log_dir.path(), "/etc/ferriscribe-bundle.txt").is_err(),
            "system path must be rejected"
        );

        let out_dir = tempfile::tempdir_in("/tmp").unwrap();
        let bashrc = out_dir.path().join(".bashrc");
        assert!(
            export_support_bundle_to_path(log_dir.path(), &bashrc.to_string_lossy()).is_err(),
            "blocked dotfile must be rejected"
        );

        let dangling = out_dir.path().join("dangling.txt");
        std::os::unix::fs::symlink("/etc/ferriscribe_dangling_bundle", &dangling).unwrap();
        assert!(
            export_support_bundle_to_path(log_dir.path(), &dangling.to_string_lossy()).is_err(),
            "dangling symlink must be rejected"
        );

        let good = out_dir.path().join("support-bundle.txt");
        export_support_bundle_to_path(log_dir.path(), &good.to_string_lossy())
            .expect("valid user path should succeed");
        let written = fs::read_to_string(&good).unwrap();
        assert!(written.contains("FerriScribe Support Bundle"));
    }
}
