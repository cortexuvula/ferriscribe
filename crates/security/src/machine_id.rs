//! Cross-platform machine ID derivation.
//!
//! Returns a stable 64-character lowercase hex SHA-256 string derived from a
//! platform-specific hardware/OS identifier. Used as the PBKDF2 password
//! when the `MEDICAL_ASSISTANT_MASTER_KEY` environment variable is not set,
//! which is the common case for production installations.
//!
//! # Platform sources (in order of preference)
//!
//! | Platform | Source |
//! |---|---|
//! | Linux | `/etc/machine-id`, then `/var/lib/dbus/machine-id` |
//! | macOS | `IOPlatformUUID` via `ioreg -rd1 -c IOPlatformExpertDevice` |
//! | Windows | `HKLM\SOFTWARE\Microsoft\Cryptography\MachineGuid` |
//! | Other / fallback | Persistent random ID in the app data dir |
//!
//! # Stability
//!
//! The returned hash is stable for a given machine as long as the underlying
//! OS identifier does not change. It will change across:
//! - OS reinstalls / VM clones (new `machine-id` or IOPlatformUUID)
//! - Hardware changes that alter the platform UUID
//! - CI runners with ephemeral identities (use the env-var override there)

use sha2::{Digest, Sha256};
use std::fmt::Write as FmtWrite;

use crate::{SecurityError, SecurityResult, secure_fs};

/// Returns a stable 64-character lowercase hex SHA-256 string that
/// uniquely identifies this machine.
///
/// The value is derived from a platform-specific hardware identifier (see
/// the module docs for the source on each OS). Callers should treat the
/// result as opaque — its only guaranteed property is stability across
/// calls on the same machine.
///
/// # Errors
///
/// Returns [`crate::SecurityError::Io`] only if the platform-specific
/// lookup and the [`fallback_id`] both fail, which in practice requires
/// the `USER`/`HOME` environment variables to be unset *and* the platform
/// identifier to be unreadable.
pub fn get_machine_id() -> SecurityResult<String> {
    let raw = if cfg!(feature = "synthetic-native") {
        // Compile-time-only synthetic identity: never invoke ioreg/registry
        // or consult a live machine-id fallback in native qualification.
        "FERRISCRIBE-STAGE19-SYNTHETIC-MACHINE".to_string()
    } else {
        raw_machine_id()?
    };
    Ok(sha256_hex(raw.as_bytes()))
}

/// Hashes arbitrary bytes and returns the lowercase hex string.
fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in result {
        write!(hex, "{:02x}", byte).expect("write to String is infallible");
    }
    hex
}

/// Reads the raw (un-hashed) platform identifier.
#[cfg(target_os = "linux")]
fn raw_machine_id() -> SecurityResult<String> {
    // Try /etc/machine-id first, then DBus path, then fallback.
    for path in &["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(content) = std::fs::read_to_string(path) {
            let trimmed = content.trim().to_string();
            if !trimmed.is_empty() {
                return Ok(trimmed);
            }
        }
    }
    fallback_id_result()
}

#[cfg(target_os = "macos")]
fn raw_machine_id() -> SecurityResult<String> {
    use std::process::Command;

    // ioreg -rd1 -c IOPlatformExpertDevice | grep IOPlatformUUID
    if let Ok(output) = Command::new("ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .output()
        && let Ok(text) = std::str::from_utf8(&output.stdout)
    {
        for line in text.lines() {
            if line.contains("IOPlatformUUID") {
                // The line looks like: `... "IOPlatformUUID" = "XXXX-...-XXXX"`
                // Split on double-quotes and take the last quoted value.
                let parts: Vec<&str> = line.split('"').collect();
                if parts.len() >= 4 {
                    let uuid = parts[parts.len() - 2];
                    if !uuid.is_empty() {
                        return Ok(uuid.to_string());
                    }
                }
            }
        }
    }
    fallback_id_result()
}

#[cfg(target_os = "windows")]
fn raw_machine_id() -> SecurityResult<String> {
    use std::process::Command;

    // Query registry: HKLM\SOFTWARE\Microsoft\Cryptography  /v MachineGuid
    if let Ok(output) = Command::new("reg")
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Cryptography",
            "/v",
            "MachineGuid",
        ])
        .output()
    {
        if let Ok(text) = std::str::from_utf8(&output.stdout) {
            for line in text.lines() {
                if line.contains("MachineGuid") {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if let Some(guid) = parts.last() {
                        return Ok(guid.to_string());
                    }
                }
            }
        }
    }
    fallback_id_result()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn raw_machine_id() -> SecurityResult<String> {
    fallback_id_result()
}

fn read_validated_fallback_id(path: &std::path::Path) -> SecurityResult<String> {
    const RETRIES: u8 = 50;
    const SLEEP: std::time::Duration = std::time::Duration::from_millis(2);
    for _ in 0..RETRIES {
        let bytes = secure_fs::read_file_nofollow(path)?;
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let trimmed = text.trim();
            if uuid::Uuid::parse_str(trimmed).is_ok() {
                return Ok(trimmed.to_string());
            }
            if !trimmed.is_empty() {
                return Err(SecurityError::Other(
                    "persisted fallback machine ID is malformed".into(),
                ));
            }
        }
        std::thread::sleep(SLEEP);
    }
    Err(SecurityError::Other(
        "persisted fallback machine ID is incomplete or malformed".into(),
    ))
}

/// Persist or load a stable fallback machine ID inside `parent_dir` using
/// exclusive `0600` creation and winner adoption on concurrent first creation.
/// Fails closed if the ID cannot be persisted or if the stored file is malformed.
pub(crate) fn fallback_id_in(parent_dir: &std::path::Path) -> SecurityResult<String> {
    secure_fs::ensure_private_dir(parent_dir)?;
    let id_file = parent_dir.join(".machine-id");

    match std::fs::symlink_metadata(&id_file) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(SecurityError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing symlinked fallback machine-id file",
            )));
        }
        Ok(_) => return read_validated_fallback_id(&id_file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(SecurityError::Io(e)),
    }

    let random_id = uuid::Uuid::new_v4().to_string();
    #[cfg(unix)]
    let create_res = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&id_file)
    };
    #[cfg(not(unix))]
    let create_res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&id_file);

    match create_res {
        Ok(mut file) => {
            use std::io::Write;
            file.write_all(random_id.as_bytes())?;
            file.flush()?;
            secure_fs::sync_file(&file)?;
            Ok(random_id)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read_validated_fallback_id(&id_file)
        }
        Err(e) => Err(SecurityError::Io(e)),
    }
}

/// Fallible fallback machine ID lookup/creation. Refuses to return an ephemeral
/// random ID when persistence fails so callers never silently derive
/// irreproducible keys.
pub fn fallback_id_result() -> SecurityResult<String> {
    let data_dir = dirs::data_dir().ok_or_else(|| {
        SecurityError::Other("data directory unavailable for fallback machine ID".into())
    })?;
    fallback_id_in(&data_dir.join("ferriescribe"))
}

/// Generate a fallback machine ID when hardware ID lookup fails.
///
/// Retained for backward compatibility; prefer [`fallback_id_result`] in new code.
pub fn fallback_id() -> SecurityResult<String> {
    fallback_id_result()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_64_char_hex() {
        let id = get_machine_id().expect("get_machine_id failed");
        assert_eq!(id.len(), 64, "Expected 64 hex chars, got: {}", id);
        assert!(
            id.chars().all(|c| c.is_ascii_hexdigit()),
            "Expected only hex chars, got: {}",
            id
        );
    }

    #[test]
    fn is_stable() {
        let first = get_machine_id().expect("first call failed");
        let second = get_machine_id().expect("second call failed");
        assert_eq!(first, second, "machine_id should be stable across calls");
    }

    #[test]
    fn fallback_works_and_rejects_malformed_or_unwritable() {
        let dir = tempfile::TempDir::new().unwrap();
        let id1 = fallback_id_in(dir.path()).expect("first create");
        let id2 = fallback_id_in(dir.path()).expect("second read");
        assert_eq!(id1, id2, "fallback ID must stay stable");
        assert!(uuid::Uuid::parse_str(&id1).is_ok());
        let hashed = sha256_hex(id1.as_bytes());
        assert_eq!(hashed.len(), 64);

        // Malformed file must fail closed rather than returning a fresh random ID.
        let bad_dir = tempfile::TempDir::new().unwrap();
        std::fs::write(bad_dir.path().join(".machine-id"), b"not-a-uuid").unwrap();
        assert!(fallback_id_in(bad_dir.path()).is_err());
    }
}
