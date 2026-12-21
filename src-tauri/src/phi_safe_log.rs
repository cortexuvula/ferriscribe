//! Shared PHI-safe structured error classifiers for tracing logs.
//!
//! `DbError`, `rusqlite::Error`, `AppError`, `ArtifactGuardError`, `PinError`,
//! and `std::io::Error` `Display`/`Debug` implementations can embed SQL,
//! bound row values, imported filenames (e.g. `{original_name}_{short_id}.wav`),
//! or filesystem paths (`data_dir`, `audio_path`). Under this repo's HIPAA
//! logging policy (AGENTS.md), raw `%e` / `?e` on those types must never reach
//! `tracing::*` in deletion, sweep, cleanup-drain, or content-sync paths.
//!
//! Every helper here returns ONLY static variant names (`&'static str`) or
//! numeric SQLite or OS error codes (`i32`) — never dynamic error text,
//! paths, or patient/file identifiers.

use std::io::ErrorKind;

use medical_core::error::AppError;
use medical_db::DbError;
use medical_db::file_identity::{PinError, UnlinkError};
use medical_db::ownership::ArtifactGuardError;
use medical_security::file_crypto::FileCryptoError;

/// Static discriminant for a [`DbError`]. Never includes message text or SQL.
pub(crate) fn db_error_kind(err: &DbError) -> &'static str {
    err.phi_safe_category()
}

/// Numeric SQLite extended result code for a [`DbError`], or `0` if none.
pub(crate) fn db_error_sqlite_code(err: &DbError) -> i32 {
    match err {
        DbError::Sqlite(e) => rusqlite_error_code(e),
        _ => 0,
    }
}

/// Static discriminant for a raw [`rusqlite::Error`].
pub(crate) fn rusqlite_error_kind(err: &rusqlite::Error) -> &'static str {
    medical_db::sqlite_error_category(err)
}

/// Numeric SQLite extended result code for a [`rusqlite::Error`], or `0` if none.
pub(crate) fn rusqlite_error_code(err: &rusqlite::Error) -> i32 {
    match err {
        rusqlite::Error::SqliteFailure(ffi, _) => ffi.extended_code,
        _ => 0,
    }
}

/// Static discriminant for an [`AppError`]. Never includes message text or SQL.
pub(crate) fn app_error_kind(err: &AppError) -> &'static str {
    err.kind_str()
}

/// Numeric SQLite extended result code buried in `err`'s source chain, if any.
/// Pure number — no engine text.
pub(crate) fn app_error_sqlite_code(err: &AppError) -> Option<i32> {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = current {
        if let Some(rusqlite::Error::SqliteFailure(ffi, _)) = e.downcast_ref::<rusqlite::Error>() {
            return Some(ffi.extended_code);
        }
        current = e.source();
    }
    None
}

/// Static discriminant for an [`ArtifactGuardError`]. Never embeds `PathBuf`.
pub(crate) fn artifact_guard_error_kind(err: &ArtifactGuardError) -> &'static str {
    match err {
        ArtifactGuardError::Busy => "busy",
        ArtifactGuardError::UnsupportedFilesystem(_, _) => "unsupported_filesystem",
        ArtifactGuardError::Io(_, _) => "io",
    }
}

/// Static `io::ErrorKind` name for an [`ArtifactGuardError`], or `"none"`.
pub(crate) fn artifact_guard_io_kind(err: &ArtifactGuardError) -> &'static str {
    match err {
        ArtifactGuardError::Busy => "none",
        ArtifactGuardError::UnsupportedFilesystem(_, e) | ArtifactGuardError::Io(_, e) => {
            io_error_kind(e)
        }
    }
}

/// Static discriminant for a [`PinError`]. Never embeds paths or OS strings.
pub(crate) fn pin_error_kind(err: &PinError) -> &'static str {
    match err {
        PinError::NotFound => "not_found",
        PinError::ParentNotFound => "parent_not_found",
        PinError::Symlink => "symlink",
        PinError::UnsupportedPlatform => "unsupported_platform",
        PinError::NoParent => "no_parent",
        PinError::Io(_) => "io",
    }
}

/// Static `io::ErrorKind` name for a [`PinError`], or `"none"`.
pub(crate) fn pin_error_io_kind(err: &PinError) -> &'static str {
    match err {
        PinError::Io(e) => io_error_kind(e),
        _ => "none",
    }
}

pub(crate) fn pin_error_os_errno(err: &PinError) -> i32 {
    match err {
        PinError::Io(e) => io_raw_os_error(e),
        _ => 0,
    }
}

/// Keep the failure stage distinct from the underlying OS error kind.
pub(crate) fn unlink_error_kind(err: &UnlinkError) -> &'static str {
    match err {
        UnlinkError::PreStatFailed(_) => "pre_unlink_stat_failed",
        UnlinkError::IdentityChangedBeforeDelete => "identity_changed_before_delete",
        UnlinkError::UnlinkOs(_) => "unlink_os_failed",
        UnlinkError::PostUnlinkStatFailed(_) => "post_unlink_stat_failed",
        UnlinkError::PostUnlinkLinkCountUnchanged { .. } => "post_unlink_link_count_unchanged",
    }
}

/// A synthetic I/O error has no OS code; never fall back to its message.
pub(crate) fn io_raw_os_error(err: &std::io::Error) -> i32 {
    err.raw_os_error().unwrap_or(0)
}

/// Static discriminant for a [`FileCryptoError`].
pub(crate) fn file_crypto_error_kind(err: &FileCryptoError) -> &'static str {
    match err {
        FileCryptoError::Keychain(_) => "keychain",
        FileCryptoError::Io(_) => "io",
        FileCryptoError::Encrypt(_) => "encrypt",
        FileCryptoError::Decrypt(_) => "decrypt",
        FileCryptoError::NotEncrypted => "not_encrypted",
        FileCryptoError::KeyMissing => "key_missing",
    }
}

/// Static `io::ErrorKind` name for a [`FileCryptoError`], or `"none"`.
pub(crate) fn file_crypto_io_kind(err: &FileCryptoError) -> &'static str {
    match err {
        FileCryptoError::Io(e) => io_error_kind(e),
        _ => "none",
    }
}

/// Static discriminant for a [`std::io::Error`] via its [`ErrorKind`].
pub(crate) fn io_error_kind(err: &std::io::Error) -> &'static str {
    match err.kind() {
        ErrorKind::NotFound => "not_found",
        ErrorKind::PermissionDenied => "permission_denied",
        ErrorKind::ConnectionRefused => "connection_refused",
        ErrorKind::ConnectionReset => "connection_reset",
        ErrorKind::ConnectionAborted => "connection_aborted",
        ErrorKind::NotConnected => "not_connected",
        ErrorKind::AddrInUse => "addr_in_use",
        ErrorKind::AddrNotAvailable => "addr_not_available",
        ErrorKind::BrokenPipe => "broken_pipe",
        ErrorKind::AlreadyExists => "already_exists",
        ErrorKind::WouldBlock => "would_block",
        ErrorKind::InvalidInput => "invalid_input",
        ErrorKind::InvalidData => "invalid_data",
        ErrorKind::TimedOut => "timed_out",
        ErrorKind::WriteZero => "write_zero",
        ErrorKind::Interrupted => "interrupted",
        ErrorKind::Unsupported => "unsupported",
        ErrorKind::UnexpectedEof => "unexpected_eof",
        ErrorKind::OutOfMemory => "out_of_memory",
        ErrorKind::DirectoryNotEmpty => "directory_not_empty",
        ErrorKind::IsADirectory => "is_a_directory",
        ErrorKind::NotADirectory => "not_a_directory",
        ErrorKind::ReadOnlyFilesystem => "read_only_filesystem",
        ErrorKind::ResourceBusy => "resource_busy",
        ErrorKind::CrossesDevices => "crosses_devices",
        ErrorKind::StorageFull => "storage_full",
        _ => "other",
    }
}

/// Static discriminant for a [`tokio::task::JoinError`].
pub(crate) fn join_error_kind(err: &tokio::task::JoinError) -> &'static str {
    if err.is_cancelled() {
        "cancelled"
    } else if err.is_panic() {
        "panic"
    } else {
        "other"
    }
}

/// Static discriminant for a [`tauri::Error`].
pub(crate) fn tauri_error_kind(err: &tauri::Error) -> &'static str {
    match err {
        tauri::Error::Io(_) => "io",
        tauri::Error::Json(_) => "json",
        tauri::Error::Runtime(_) => "runtime",
        _ => "tauri_error",
    }
}
