//! AES-256-GCM key storage with PBKDF2 key derivation.
//!
//! API keys are encrypted with a per-entry random 12-byte nonce and stored in
//! a JSON file (`keys.json`). The master cipher key is derived from either
//! the `MEDICAL_ASSISTANT_MASTER_KEY` environment variable or the machine ID
//! using PBKDF2-HMAC-SHA256 with 600,000 iterations over a 32-byte salt
//! persisted to `salt.bin` next to the key file.
//!
//! # Lifecycle
//!
//! 1. `KeyStorage::open(config_dir)` loads or creates `salt.bin`, derives
//!    the 32-byte cipher key, and constructs an `Aes256Gcm` instance.
//! 2. `store_key(provider, api_key)` generates a fresh 12-byte nonce via
//!    `OsRng`, encrypts, and writes `base64(nonce || ciphertext)` to
//!    `keys.json` alongside an ISO-8601 timestamp and an 8-char hex prefix
//!    of SHA-256(plaintext) used as an integrity hint.
//! 3. `get_key(provider)` decodes, splits nonce from ciphertext, and
//!    decrypts. Returns `Ok(None)` when the provider slot is empty.
//!
//! # Gotchas
//!
//! - The same plaintext stored twice yields different ciphertexts because
//!   each `store_key` call draws a fresh nonce. Equality of ciphertexts
//!   therefore does *not* leak equality of keys.
//! - Deleting `salt.bin` invalidates every stored key: a new salt produces
//!   a different PBKDF2 output, so AES-GCM's auth tag fails on decrypt.
//! - The internal `file_lock` mutex serializes writes; reads are lock-free.
//!   A poisoned mutex surfaces as `SecurityError::Other`.

// Two `RngCore` traits coexist in the dep graph: rand 0.9 (rand_core 0.9)
// and aes_gcm's re-exported rand_core 0.6. We use `aes_gcm::aead::OsRng`
// (0.6) for nonces, but `rand::rng()` (0.9) for salt generation, so both
// traits must be in scope. The 0.6 trait is aliased to disambiguate.
use aes_gcm::aead::rand_core::RngCore as AeadRngCore;
use aes_gcm::{
    Aes256Gcm, Key, Nonce,
    aead::{Aead, KeyInit, OsRng, Payload},
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

use crate::keychain::{self, KEYCHAIN_CREDENTIAL_KEY_ACCOUNT};
use crate::machine_id::get_machine_id;
use crate::secret::SecretKey;
use crate::secure_fs;
use crate::{SecurityError, SecurityResult};

// ─── Constants ────────────────────────────────────────────────────────────────

const SALT_LENGTH: usize = 32;
const NONCE_LENGTH: usize = 12;
const PBKDF2_ITERATIONS: u32 = 600_000;
const KEY_FILE_NAME: &str = "keys.json";
const SALT_FILE_NAME: &str = "salt.bin";
const ENTRY_VERSION_V2: u8 = 2;

// ─── Data structures persisted to disk ────────────────────────────────────────

/// One encrypted entry in the key file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredKey {
    /// Format version (`0`/`1` = legacy unauthenticated-slot; `2` = provider-slot AAD bound).
    #[serde(default)]
    version: u8,
    /// Base64-encoded nonce (12 bytes) concatenated with ciphertext.
    encrypted: String,
    /// ISO 8601 timestamp of when this key was stored.
    stored_at: String,
    /// First 8 hex chars of SHA-256(plaintext) for quick integrity hints.
    key_hash: String,
}

fn entry_aad(provider: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(24 + provider.len());
    aad.extend_from_slice(b"ferriscribe-keystore-v2:");
    aad.extend_from_slice(provider.as_bytes());
    aad
}

/// The on-disk JSON structure: a map of provider name -> StoredKey.
#[derive(Debug, Default, Serialize, Deserialize)]
struct KeyFile {
    keys: HashMap<String, StoredKey>,
}

// ─── Public API ───────────────────────────────────────────────────────────────

/// Manages encrypted storage of API keys for named providers.
///
/// Keys are encrypted with AES-256-GCM and persisted as JSON in a
/// caller-supplied config directory. The cipher key is derived once at
/// construction time via PBKDF2-HMAC-SHA256; subsequent `store_key` and
/// `get_key` calls reuse the same cipher instance.
///
/// Instances are cheap to construct but not `Sync` (the internal mutex is
/// `std::sync::Mutex` — wrap in `Arc` and share across threads as needed,
/// which is how `src-tauri` holds it in `AppState::keys`).
pub struct KeyStorage {
    cipher: Aes256Gcm,
    storage_path: PathBuf,
    file_lock: std::sync::Mutex<()>,
}

impl KeyStorage {
    /// Open (or create) the key store located inside `config_dir`.
    ///
    /// Creates `config_dir` if it does not exist, loads or generates
    /// `salt.bin`, and derives the master cipher key. This is the only
    /// constructor; there is no in-memory-only variant because the salt
    /// must persist alongside the ciphertext.
    ///
    /// # Errors
    ///
    /// - [`SecurityError::Io`] if the directory cannot be created or the
    ///   salt file cannot be read/written.
    /// - [`SecurityError::MasterKeyUnavailable`] if neither the
    ///   `MEDICAL_ASSISTANT_MASTER_KEY` env var nor the machine-id lookup
    ///   yields a non-empty password.
    pub fn open(config_dir: &Path) -> SecurityResult<Self> {
        secure_fs::ensure_private_dir(config_dir)?;

        let salt = load_or_create_salt(config_dir)?;
        let master_key = derive_master_key(&salt)?;
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(master_key.expose()));

        let ks = Self {
            cipher,
            storage_path: config_dir.join(KEY_FILE_NAME),
            file_lock: std::sync::Mutex::new(()),
        };
        ks.migrate_legacy_entries_if_needed(&salt)?;
        Ok(ks)
    }

    /// Re-encrypt any legacy v1 entries (whether encrypted under the current
    /// key without AAD, or under the legacy machine-ID PBKDF2 key prior to
    /// keychain-rooted storage) into v2 slot-bound entries.
    fn migrate_legacy_entries_if_needed(&self, salt: &[u8]) -> SecurityResult<()> {
        if !self.storage_path.exists() {
            return Ok(());
        }
        let mut file = self.load_file()?;
        let has_legacy = file.keys.values().any(|e| e.version < ENTRY_VERSION_V2);
        if !has_legacy {
            return Ok(());
        }
        // Lazily compute legacy machine-ID cipher only if an entry fails under
        // the current cipher (avoiding unnecessary 600k PBKDF2 when already on
        // the current key).
        let mut legacy_cipher: Option<Option<Aes256Gcm>> = None;
        let mut migrated = false;
        let providers: Vec<String> = file.keys.keys().cloned().collect();
        for provider in providers {
            let Some(entry) = file.keys.get(&provider) else {
                continue;
            };
            if entry.version >= ENTRY_VERSION_V2 {
                continue;
            }
            let plaintext = match decrypt_stored_entry(&self.cipher, &provider, entry) {
                Ok(pt) => pt,
                Err(_) => {
                    let lc = legacy_cipher.get_or_insert_with(|| {
                        derive_legacy_machine_key(salt)
                            .ok()
                            .map(|k| Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(k.expose())))
                    });
                    let Some(lc_ref) = lc.as_ref() else {
                        continue;
                    };
                    match decrypt_stored_entry(lc_ref, &provider, entry) {
                        Ok(pt) => pt,
                        Err(_) => continue,
                    }
                }
            };
            let upgraded = encrypt_stored_entry_v2(&self.cipher, &provider, &plaintext)?;
            file.keys.insert(provider, upgraded);
            migrated = true;
        }
        if migrated {
            self.save_file(&file)?;
        }
        Ok(())
    }

    /// Encrypt `api_key` and store it under `provider`.
    ///
    /// Generates a fresh 12-byte nonce via `OsRng` and binds `provider` via
    /// AES-256-GCM AAD so ciphertexts cannot be swapped across slots.
    pub fn store_key(&self, provider: &str, api_key: &str) -> SecurityResult<()> {
        let _lock = self
            .file_lock
            .lock()
            .map_err(|e| SecurityError::Other(format!("mutex poisoned in store_key: {e}")))?;
        let entry = encrypt_stored_entry_v2(&self.cipher, provider, api_key)?;

        let mut file = self.load_file()?;
        file.keys.insert(provider.to_string(), entry);
        self.save_file(&file)
    }

    /// Decrypt and return the key for `provider`, or `Ok(None)` if no
    /// entry exists under that name.
    pub fn get_key(&self, provider: &str) -> SecurityResult<Option<String>> {
        let file = self.load_file()?;
        let Some(entry) = file.keys.get(provider) else {
            return Ok(None);
        };
        let plaintext = decrypt_stored_entry(&self.cipher, provider, entry)?;
        Ok(Some((*plaintext).clone()))
    }

    /// Remove the key for `provider`. Returns `true` if an entry existed
    /// and was deleted, `false` if the slot was already empty.
    ///
    /// # Errors
    ///
    /// - [`SecurityError::Io`] on filesystem failure.
    /// - [`SecurityError::Other`] if the internal mutex is poisoned.
    pub fn remove_key(&self, provider: &str) -> SecurityResult<bool> {
        let _lock = self
            .file_lock
            .lock()
            .map_err(|e| SecurityError::Other(format!("mutex poisoned in remove_key: {e}")))?;
        let mut file = self.load_file()?;
        let existed = file.keys.remove(provider).is_some();
        if existed {
            self.save_file(&file)?;
        }
        Ok(existed)
    }

    /// List all stored provider names (unordered).
    ///
    /// # Errors
    ///
    /// - [`SecurityError::Io`] if `keys.json` cannot be read.
    pub fn list_providers(&self) -> SecurityResult<Vec<String>> {
        let file = self.load_file()?;
        Ok(file.keys.keys().cloned().collect())
    }

    // ─── Internal helpers ─────────────────────────────────────────────────────

    fn load_file(&self) -> SecurityResult<KeyFile> {
        match std::fs::symlink_metadata(&self.storage_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(KeyFile::default()),
            Err(e) => return Err(SecurityError::Io(e)),
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(SecurityError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing symlinked keys.json",
                )));
            }
            Ok(_) => {}
        }
        let bytes = secure_fs::read_file_nofollow(&self.storage_path)?;
        serde_json::from_slice(&bytes)
            .map_err(|e| SecurityError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
    }

    fn save_file(&self, key_file: &KeyFile) -> SecurityResult<()> {
        let json = serde_json::to_vec_pretty(key_file)
            .map_err(|e| SecurityError::Io(std::io::Error::other(e)))?;
        atomic_write(&self.storage_path, &json)?;
        Ok(())
    }
}

fn encrypt_stored_entry_v2(
    cipher: &Aes256Gcm,
    provider: &str,
    api_key: &str,
) -> SecurityResult<StoredKey> {
    let mut nonce_bytes = [0u8; NONCE_LENGTH];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let aad = entry_aad(provider);

    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: api_key.as_bytes(),
                aad: &aad,
            },
        )
        .map_err(|e| SecurityError::Encryption(e.to_string()))?;

    let mut combined = Vec::with_capacity(NONCE_LENGTH + ciphertext.len());
    combined.extend_from_slice(&nonce_bytes);
    combined.extend_from_slice(&ciphertext);

    Ok(StoredKey {
        version: ENTRY_VERSION_V2,
        encrypted: STANDARD.encode(&combined),
        stored_at: Utc::now().to_rfc3339(),
        key_hash: key_hash_hex(api_key.as_bytes()),
    })
}

fn decrypt_stored_entry(
    cipher: &Aes256Gcm,
    provider: &str,
    entry: &StoredKey,
) -> SecurityResult<Zeroizing<String>> {
    let combined = STANDARD
        .decode(&entry.encrypted)
        .map_err(|e| SecurityError::Decryption(e.to_string()))?;

    if combined.len() < NONCE_LENGTH {
        return Err(SecurityError::InvalidFormat);
    }

    let (nonce_bytes, ciphertext) = combined.split_at(NONCE_LENGTH);
    let nonce = Nonce::from_slice(nonce_bytes);

    let plaintext = if entry.version >= ENTRY_VERSION_V2 {
        let aad = entry_aad(provider);
        Zeroizing::new(
            cipher
                .decrypt(
                    nonce,
                    Payload {
                        msg: ciphertext,
                        aad: &aad,
                    },
                )
                .map_err(|e| SecurityError::Decryption(e.to_string()))?,
        )
    } else {
        Zeroizing::new(
            cipher
                .decrypt(nonce, ciphertext)
                .map_err(|e| SecurityError::Decryption(e.to_string()))?,
        )
    };

    String::from_utf8(plaintext.to_vec())
        .map(Zeroizing::new)
        .map_err(|e| SecurityError::Decryption(e.to_string()))
}

// ─── Key derivation ───────────────────────────────────────────────────────────

/// Derive the 32-byte master key from an independent OS-keychain root secret
/// (or explicit `MEDICAL_ASSISTANT_MASTER_KEY` env override). Never derives
/// production keys from a readable machine identifier.
fn derive_master_key(salt: &[u8]) -> SecurityResult<SecretKey> {
    derive_master_key_from(
        salt,
        || std::env::var("MEDICAL_ASSISTANT_MASTER_KEY").ok(),
        resolve_keychain_root_secret,
    )
}

/// Read-only check verifying whether every entry in `candidate_keys_json` can
/// be decrypted using `config_dir`'s existing `salt.bin` and the destination
/// machine's existing credential root (either `MEDICAL_ASSISTANT_MASTER_KEY`
/// or `KEYCHAIN_CREDENTIAL_KEY_ACCOUNT` via `keychain::get_secret`).
///
/// Strictly read-only: NEVER creates `config_dir`, `salt.bin`, or any keychain
/// secret. Returns `true` for a valid empty `keys` map, and `false` for
/// missing/unreadable/symlinked/invalid files or any entry decryption failure.
pub fn can_decrypt_keystore_readonly(config_dir: &Path, candidate_keys_json: &Path) -> bool {
    let Ok(cand_meta) = std::fs::symlink_metadata(candidate_keys_json) else {
        return false;
    };
    if cand_meta.file_type().is_symlink() || !cand_meta.is_file() {
        return false;
    }
    let Ok(raw_json) = secure_fs::read_file_nofollow(candidate_keys_json) else {
        return false;
    };
    let Ok(key_file) = serde_json::from_slice::<KeyFile>(&raw_json) else {
        return false;
    };
    if key_file.keys.is_empty() {
        return true;
    }

    let salt_path = config_dir.join(SALT_FILE_NAME);
    let Ok(salt_meta) = std::fs::symlink_metadata(&salt_path) else {
        return false;
    };
    if salt_meta.file_type().is_symlink() || !salt_meta.is_file() {
        return false;
    }
    let Ok(salt) = secure_fs::read_file_nofollow(&salt_path) else {
        return false;
    };
    if salt.len() != SALT_LENGTH {
        return false;
    }

    let master_cipher = derive_master_key_from(
        &salt,
        || std::env::var("MEDICAL_ASSISTANT_MASTER_KEY").ok(),
        resolve_keychain_root_secret_readonly,
    )
    .ok()
    .map(|k| Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(k.expose())));

    let mut legacy_cipher: Option<Option<Aes256Gcm>> = None;
    for (provider, entry) in &key_file.keys {
        if let Some(ref cipher) = master_cipher
            && decrypt_stored_entry(cipher, provider, entry).is_ok()
        {
            continue;
        }
        if entry.version < ENTRY_VERSION_V2 {
            let lc = legacy_cipher.get_or_insert_with(|| {
                derive_legacy_machine_key(&salt)
                    .ok()
                    .map(|k| Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(k.expose())))
            });
            if let Some(lc_ref) = lc.as_ref()
                && decrypt_stored_entry(lc_ref, provider, entry).is_ok()
            {
                continue;
            }
        }
        return false;
    }
    true
}

fn resolve_keychain_root_secret_readonly() -> SecurityResult<SecretKey> {
    if keychain::is_test_provider_active() || !keychain::is_test_harness_context() {
        return match keychain::get_secret(KEYCHAIN_CREDENTIAL_KEY_ACCOUNT) {
            Ok(Some(bytes)) => Ok(SecretKey::from_bytes(bytes)),
            Ok(None) => Err(SecurityError::MasterKeyUnavailable {
                reason: "OS keychain credential root not yet initialized".into(),
            }),
            Err(e) => Err(SecurityError::MasterKeyUnavailable {
                reason: format!("OS keychain credential root lookup failed: {e}"),
            }),
        };
    }
    Ok(SecretKey::from_bytes([0x5Au8; 32]))
}

fn resolve_keychain_root_secret() -> SecurityResult<SecretKey> {
    // In production (or whenever a test keychain provider is installed),
    // always source an independent 32-byte random root from the OS keychain
    // and fail closed on keychain errors.
    if keychain::is_test_provider_active() || !keychain::is_test_harness_context() {
        return keychain::get_or_create_secret_key(KEYCHAIN_CREDENTIAL_KEY_ACCOUNT).map_err(|e| {
            SecurityError::MasterKeyUnavailable {
                reason: format!("OS keychain credential root unavailable: {e}"),
            }
        });
    }
    // Unmocked unit-test harness fallback (never compiled/reached in production):
    // allows tests in downstream crates that open a temp KeyStorage without
    // setting up a mock keychain to run deterministically.
    Ok(SecretKey::from_bytes([0x5Au8; 32]))
}

/// Legacy v1 PBKDF2 key derived from machine ID — used ONLY for read-only
/// migration of pre-existing v1 `keys.json` entries into keychain-rooted v2.
fn derive_legacy_machine_key(salt: &[u8]) -> SecurityResult<SecretKey> {
    let password = Zeroizing::new(get_machine_id()?);
    let mut key = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, PBKDF2_ITERATIONS, &mut key);
    Ok(SecretKey::from_bytes(key))
}

/// Testable core of `derive_master_key`: accepts injectable env-var and
/// keychain-root resolvers so error and override paths can be exercised
/// deterministically.
fn derive_master_key_from<E, K>(
    salt: &[u8],
    env_var: E,
    keychain_root: K,
) -> SecurityResult<SecretKey>
where
    E: FnOnce() -> Option<String>,
    K: FnOnce() -> SecurityResult<SecretKey>,
{
    if let Some(raw_pw) = env_var()
        && !raw_pw.is_empty()
    {
        let password = Zeroizing::new(raw_pw);
        let mut key = [0u8; 32];
        pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, PBKDF2_ITERATIONS, &mut key);
        return Ok(SecretKey::from_bytes(key));
    }

    let root = keychain_root().map_err(|e| match e {
        SecurityError::MasterKeyUnavailable { .. } => e,
        other => SecurityError::MasterKeyUnavailable {
            reason: format!(
                "MEDICAL_ASSISTANT_MASTER_KEY not set and keychain root lookup failed: {other}"
            ),
        },
    })?;

    // Domain-separated SHA-256 over the full-entropy 32-byte keychain root + salt.
    let mut hasher = Sha256::new();
    hasher.update(b"ferriscribe-keystore-master-v2");
    hasher.update(root.expose());
    hasher.update(salt);
    let mut digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest[..]);
    zeroize::Zeroize::zeroize(&mut digest[..]);
    Ok(SecretKey::from_bytes(key))
}

/// Load an existing salt or create and persist a new random one with owner-only
/// (`0600`) permissions and no-follow handling.
fn load_or_create_salt(config_dir: &Path) -> SecurityResult<Vec<u8>> {
    let path = config_dir.join(SALT_FILE_NAME);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(SecurityError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing symlinked salt.bin",
            )));
        }
        Ok(_) => {
            if let Ok(bytes) = secure_fs::read_file_nofollow(&path)
                && bytes.len() == SALT_LENGTH
            {
                return Ok(bytes);
            }
            return read_complete_salt_or_wait(&path);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(SecurityError::Io(e)),
    }
    let mut salt = vec![0u8; SALT_LENGTH];
    rand::rng().fill_bytes(&mut salt);
    #[cfg(unix)]
    let open_res = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
    };
    #[cfg(not(unix))]
    let open_res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path);

    match open_res {
        Ok(mut file) => {
            std::io::Write::write_all(&mut file, &salt)?;
            std::io::Write::flush(&mut file)?;
            secure_fs::sync_file(&file)?;
            Ok(salt)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read_complete_salt_or_wait(&path)
        }
        Err(e) => Err(SecurityError::Io(e)),
    }
}

/// Read the salt file, tolerating a concurrent winner that has created
/// but not yet finished writing it.
fn read_complete_salt_or_wait(path: &Path) -> SecurityResult<Vec<u8>> {
    const RETRIES: u8 = 50;
    const SLEEP: std::time::Duration = std::time::Duration::from_millis(2);
    for _ in 0..RETRIES {
        let bytes = secure_fs::read_file_nofollow(path)?;
        if bytes.len() == SALT_LENGTH {
            return Ok(bytes);
        }
        std::thread::sleep(SLEEP);
    }
    Err(SecurityError::Other(format!(
        "salt file is corrupt (expected {SALT_LENGTH} bytes)"
    )))
}

/// Write `content` to `path` atomically with owner-only (`0600`) permissions,
/// no-follow directory pinning, file fsync, and parent-dir sync.
fn atomic_write(path: &Path, content: &[u8]) -> SecurityResult<()> {
    secure_fs::atomic_write_private(path, content)?;
    Ok(())
}

// ─── Utility ──────────────────────────────────────────────────────────────────

/// Returns the first 8 hex characters of SHA-256(data).
fn key_hash_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    let mut hex = String::with_capacity(8);
    for byte in &result[..4] {
        // fmt::Write for String is infallible: it appends to the buffer and
        // never returns Err. The `let _ =` explicitly discards the Ok(()) value.
        let _ = write!(hex, "{:02x}", byte);
    }
    hex
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn open_temp_store() -> (TempDir, KeyStorage) {
        let _guard = keychain::serial_test_lock();
        let dir = TempDir::new().unwrap();
        let ks = KeyStorage::open(dir.path()).unwrap();
        (dir, ks)
    }

    #[test]
    fn store_and_retrieve() {
        let (_dir, ks) = open_temp_store();
        ks.store_key("openai", "sk-test-1234").unwrap();
        let val = ks.get_key("openai").unwrap();
        assert_eq!(val, Some("sk-test-1234".to_string()));
    }

    #[test]
    fn get_nonexistent_none() {
        let (_dir, ks) = open_temp_store();
        assert_eq!(ks.get_key("does_not_exist").unwrap(), None);
    }

    #[test]
    fn overwrite_key() {
        let (_dir, ks) = open_temp_store();
        ks.store_key("provider", "first_key").unwrap();
        ks.store_key("provider", "second_key").unwrap();
        assert_eq!(
            ks.get_key("provider").unwrap(),
            Some("second_key".to_string())
        );
    }

    #[test]
    fn remove_key() {
        let (_dir, ks) = open_temp_store();
        ks.store_key("anthropic", "sk-ant-123").unwrap();
        assert!(ks.remove_key("anthropic").unwrap());
        assert_eq!(ks.get_key("anthropic").unwrap(), None);
    }

    #[test]
    fn remove_nonexistent_false() {
        let (_dir, ks) = open_temp_store();
        assert!(!ks.remove_key("ghost").unwrap());
    }

    #[test]
    fn list_providers() {
        let (_dir, ks) = open_temp_store();
        ks.store_key("openai", "a").unwrap();
        ks.store_key("anthropic", "b").unwrap();
        let mut providers = ks.list_providers().unwrap();
        providers.sort();
        assert_eq!(providers, vec!["anthropic", "openai"]);
    }

    #[test]
    fn salt_persists_across_instances() {
        let _guard = keychain::serial_test_lock();
        let dir = TempDir::new().unwrap();
        {
            let ks = KeyStorage::open(dir.path()).unwrap();
            ks.store_key("svc", "my_secret").unwrap();
        }
        {
            let ks2 = KeyStorage::open(dir.path()).unwrap();
            let val = ks2.get_key("svc").unwrap();
            assert_eq!(val, Some("my_secret".to_string()));
        }
    }

    #[test]
    fn different_nonces_per_encryption() {
        let (_dir, ks) = open_temp_store();
        ks.store_key("p1", "same_value").unwrap();
        ks.store_key("p2", "same_value").unwrap();

        let file = ks.load_file().unwrap();
        let enc1 = &file.keys["p1"].encrypted;
        let enc2 = &file.keys["p2"].encrypted;
        // Even for the same plaintext the nonces differ, so ciphertexts differ.
        assert_ne!(enc1, enc2);
    }

    #[test]
    fn derive_master_key_from_errors_when_env_empty_and_keychain_fails() {
        let result = derive_master_key_from(
            &[0u8; 16],
            || None,
            || Err(SecurityError::Io(std::io::Error::other("simulated"))),
        );
        assert!(matches!(
            result,
            Err(SecurityError::MasterKeyUnavailable { .. })
        ));
    }

    #[test]
    fn derive_master_key_from_uses_env_when_present() {
        let result = derive_master_key_from(
            &[0u8; 16],
            || Some("explicit".to_string()),
            || panic!("keychain root should not be called"),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn v2_entries_reject_provider_slot_swap() {
        let (_dir, ks) = open_temp_store();
        ks.store_key("office_bearer", "tok-secret-1").unwrap();
        let mut file = ks.load_file().unwrap();
        let stolen = file.keys["office_bearer"].clone();
        file.keys.insert("other_provider".into(), stolen);
        ks.save_file(&file).unwrap();

        // Decryption under the wrong provider slot must fail AEAD authentication.
        assert!(matches!(
            ks.get_key("other_provider"),
            Err(SecurityError::Decryption(_))
        ));
        assert_eq!(
            ks.get_key("office_bearer").unwrap(),
            Some("tok-secret-1".to_string())
        );
    }

    #[test]
    fn legacy_machine_id_entries_migrate_to_keychain_v2() {
        let _guard = keychain::serial_test_lock();
        let dir = TempDir::new().unwrap();
        let salt = load_or_create_salt(dir.path()).unwrap();

        // Seed a legacy v1 keys.json encrypted with the machine-ID PBKDF2 key.
        let legacy_key = derive_legacy_machine_key(&salt).unwrap();
        let legacy_cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(legacy_key.expose()));
        let mut nonce_bytes = [0u8; NONCE_LENGTH];
        OsRng.fill_bytes(&mut nonce_bytes);
        let ct = legacy_cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                b"legacy-bearer-token".as_ref(),
            )
            .unwrap();
        let mut combined = Vec::new();
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&ct);
        let mut kf = KeyFile::default();
        kf.keys.insert(
            "sharing_worker".into(),
            StoredKey {
                version: 0,
                encrypted: STANDARD.encode(&combined),
                stored_at: Utc::now().to_rfc3339(),
                key_hash: key_hash_hex(b"legacy-bearer-token"),
            },
        );
        atomic_write(
            &dir.path().join(KEY_FILE_NAME),
            &serde_json::to_vec_pretty(&kf).unwrap(),
        )
        .unwrap();

        // Install a mock OS keychain: KeyStorage::open must migrate legacy entries
        // to keychain-rooted v2 and bind the provider slot via AAD.
        keychain::with_test_provider(keychain::TestProvider::empty(), || {
            let ks = KeyStorage::open(dir.path()).unwrap();
            assert_eq!(
                ks.get_key("sharing_worker").unwrap(),
                Some("legacy-bearer-token".to_string())
            );
            let upgraded = ks.load_file().unwrap();
            assert_eq!(upgraded.keys["sharing_worker"].version, ENTRY_VERSION_V2);
            // Independent random keychain root must now be persisted.
            assert!(
                keychain::get_secret(KEYCHAIN_CREDENTIAL_KEY_ACCOUNT)
                    .unwrap()
                    .is_some()
            );
        });
    }

    /// Poison the file_lock mutex so subsequent lock() calls return an error.
    fn poison_mutex(ks: &KeyStorage) {
        let lock = ks.file_lock.lock().unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock;
            panic!("intentional panic to poison mutex");
        }));
        assert!(result.is_err());
    }

    #[test]
    fn store_key_returns_error_when_mutex_poisoned() {
        let (_dir, ks) = open_temp_store();
        poison_mutex(&ks);
        let result = ks.store_key("provider", "key");
        assert!(
            result.is_err(),
            "store_key should return Err on poisoned mutex"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("mutex poisoned") || err_msg.contains("poisoned"),
            "error should mention mutex poison, got: {err_msg}"
        );
    }

    #[test]
    fn remove_key_returns_error_when_mutex_poisoned() {
        let (_dir, ks) = open_temp_store();
        ks.store_key("provider", "key").unwrap();
        poison_mutex(&ks);
        let result = ks.remove_key("provider");
        assert!(
            result.is_err(),
            "remove_key should return Err on poisoned mutex"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("mutex poisoned") || err_msg.contains("poisoned"),
            "error should mention mutex poison, got: {err_msg}"
        );
    }

    #[test]
    fn key_hash_hex_produces_correct_output() {
        // SHA-256 of empty slice, first 4 bytes -> 8 hex chars
        let hash = key_hash_hex(b"");
        assert_eq!(hash.len(), 8);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        // Known value: SHA-256("") starts with e3b0c442
        assert_eq!(hash, "e3b0c442");
    }

    /// Regression for the salt TOCTOU race: concurrent first-time opens
    /// must all converge on ONE salt. With the old exists()-then-write
    /// sequence, the loser kept its own in-memory salt while the winner's
    /// landed on disk — every key the loser encrypted became permanently
    /// undecryptable.
    #[test]
    fn concurrent_first_open_adopts_single_salt() {
        use std::collections::HashSet;
        use std::sync::Arc;
        use std::sync::Barrier;

        const RACERS: usize = 8;
        let dir = TempDir::new().unwrap();
        let config_dir = Arc::new(dir.path().to_path_buf());
        let barrier = Arc::new(Barrier::new(RACERS));

        let handles: Vec<_> = (0..RACERS)
            .map(|_| {
                let config_dir = Arc::clone(&config_dir);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    load_or_create_salt(&config_dir)
                })
            })
            .collect();

        let salts: HashSet<Vec<u8>> = handles
            .into_iter()
            .map(|h| h.join().expect("racer thread"))
            .map(|r| r.expect("load_or_create_salt"))
            .collect();
        assert_eq!(salts.len(), 1, "all racers must adopt the same salt");
        // And the disk holds that same salt for the next open.
        let on_disk = load_or_create_salt(&config_dir).unwrap();
        assert!(salts.contains(&on_disk));
    }

    #[test]
    fn can_decrypt_keystore_readonly_verifies_without_minting_salt_or_keychain() {
        let _guard = keychain::serial_test_lock();
        let src_dir = TempDir::new().unwrap();
        let src_key = [0x11u8; 32];
        let src_provider = keychain::TestProvider::with_secrets(HashMap::from([(
            KEYCHAIN_CREDENTIAL_KEY_ACCOUNT.to_string(),
            src_key,
        )]));

        keychain::with_test_provider(src_provider, || {
            let ks = KeyStorage::open(src_dir.path()).expect("open source keystore");
            ks.store_key("ollama", "secret-token-123")
                .expect("store key");
        });
        let candidate = src_dir.path().join(KEY_FILE_NAME);

        // 1. Clean machine (missing salt.bin and empty keychain): returns false
        //    and MUST NOT create salt.bin or mint any keychain entry.
        let clean_dest = TempDir::new().unwrap();
        let empty_provider = keychain::TestProvider::empty();
        let (ok, minted_key) = keychain::with_test_provider(empty_provider, || {
            let ok = can_decrypt_keystore_readonly(clean_dest.path(), &candidate);
            let k = keychain::get_secret(KEYCHAIN_CREDENTIAL_KEY_ACCOUNT).unwrap();
            (ok, k)
        });
        assert!(!ok, "clean machine must reject foreign keys.json");
        assert!(
            !clean_dest.path().join(SALT_FILE_NAME).exists(),
            "readonly check must never create salt.bin"
        );
        assert!(
            minted_key.is_none(),
            "readonly check must never mint keychain credential root"
        );

        // 2. Same machine (matching salt.bin + matching keychain root): returns true.
        let same_provider = keychain::TestProvider::with_secrets(HashMap::from([(
            KEYCHAIN_CREDENTIAL_KEY_ACCOUNT.to_string(),
            src_key,
        )]));
        let same_ok = keychain::with_test_provider(same_provider, || {
            can_decrypt_keystore_readonly(src_dir.path(), &candidate)
        });
        assert!(same_ok, "same machine must accept decryptable keys.json");

        // 3. Same salt.bin but wrong keychain root: returns false.
        let wrong_provider = keychain::TestProvider::with_secrets(HashMap::from([(
            KEYCHAIN_CREDENTIAL_KEY_ACCOUNT.to_string(),
            [0x22u8; 32],
        )]));
        let wrong_ok = keychain::with_test_provider(wrong_provider, || {
            can_decrypt_keystore_readonly(src_dir.path(), &candidate)
        });
        assert!(!wrong_ok, "wrong keychain root must fail decrypt check");

        // 4. Valid empty keys map returns true; corrupt JSON returns false.
        let empty_json = clean_dest.path().join("empty.json");
        std::fs::write(&empty_json, br#"{"keys":{}}"#).unwrap();
        assert!(can_decrypt_keystore_readonly(
            clean_dest.path(),
            &empty_json
        ));

        let bad_json = clean_dest.path().join("bad.json");
        std::fs::write(&bad_json, b"not-json").unwrap();
        assert!(!can_decrypt_keystore_readonly(clean_dest.path(), &bad_json));
    }
}
