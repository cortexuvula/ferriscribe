//! At-rest file encryption for patient artifacts (audio recordings,
//! orphaned transcripts) using AES-256-GCM.
//!
//! The key is the existing SQLCipher database key from the OS keychain —
//! reused via a single-pass domain-separated SHA-256 derivation so there
//! is one secret to manage and a fresh keychain round-trip isn't needed
//! per file. A random 12-byte nonce is generated per encryption; the
//! on-disk format is:
//!
//! ```text
//! [magic "FE1" (3 bytes)] [nonce (12 bytes)] [ciphertext (rest)]
//! ```
//!
//! The magic lets readers distinguish encrypted files from legacy plaintext
//! ones (e.g. WAVs written before this feature shipped) and decrypt only
//! when needed.
//!
//! # PHI context
//!
//! These functions handle the most sensitive artifacts (patient voice,
//! raw transcripts). The key never leaves the keychain; nonce/ciphertext
//! are the only on-disk artifacts. Decryption is in-memory and the plaintext
//! is never logged.

use std::path::Path;

use aes_gcm::aead::consts::U12;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use rand::RngCore;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::keychain;
use crate::secret::SecretKey;
use crate::secure_fs;

/// On-disk magic prefix identifying an encrypted file: "FE1" (FerriScribe
/// Encrypted, version 1 — no AAD).
pub const MAGIC: &[u8; 3] = b"FE1";
/// On-disk magic prefix identifying an AAD-bound encrypted file: "FE2"
/// (FerriScribe Encrypted, version 2 — AES-256-GCM with caller-supplied AAD
/// binding format, purpose, and immutable artifact identity).
pub const MAGIC_V2: &[u8; 3] = b"FE2";
/// AES-256-GCM nonce length (12 bytes).
const NONCE_LEN: usize = 12;

/// Errors returned by file encryption/decryption.
#[derive(Debug, thiserror::Error)]
pub enum FileCryptoError {
    #[error("keychain error: {0}")]
    Keychain(#[from] keychain::KeychainError),
    /// The OS keychain is accessible, but no database root key is present.
    /// Artifact operations never silently mint a new root key.
    #[error("database encryption key not found in keychain")]
    KeyMissing,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("encryption failed: {0}")]
    Encrypt(String),
    #[error("decryption failed: {0}")]
    Decrypt(String),
    /// The file does not start with the encryption magic — it's plaintext
    /// (legacy) or not a FerriScribe-encrypted file.
    #[error("file is not encrypted (no magic prefix)")]
    NotEncrypted,
}

/// Derive a 32-byte AES-256-GCM key from the database key.
///
/// Reusing the DB key avoids a second keychain secret. A single-pass
/// SHA-256 of the root key concatenated with a domain-separation tag
/// produces a distinct, fixed-length key for file encryption. (This is a
/// KDF on a high-entropy 32-byte root key, so a single hash round is
/// sufficient — unlike a password, the input already has full entropy.)
///
/// Public so the backup/restore tooling (`medical-backup`) can re-derive
/// the exact WAV-file key from a restored DB key when verifying snapshot
/// contents — the derivation must never be re-implemented downstream.
pub fn derive_file_key(db_key: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(db_key);
    hasher.update(b"ferriescribe-file-v1");
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Zeroizing counterpart of [`derive_file_key`].
pub fn derive_file_secret_key(db_key: &[u8; 32]) -> SecretKey {
    let mut hasher = Sha256::new();
    hasher.update(db_key);
    hasher.update(b"ferriescribe-file-v1");
    let mut digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest[..]);
    zeroize::Zeroize::zeroize(&mut digest[..]);
    SecretKey::from_bytes(out)
}

/// Encrypt `plaintext` under an explicit 32-byte key (FE1 format:
/// magic + nonce + AES-256-GCM ciphertext). Keychain-free counterpart of
/// [`encrypt_bytes_in_memory`], used by the backup tooling where the key
/// is a domain-derived snapshot key rather than the keychain DB key.
pub fn encrypt_bytes_with_key(
    key: &[u8; 32],
    plaintext: &[u8],
) -> Result<Vec<u8>, FileCryptoError> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    encrypt_with_key(&cipher, plaintext)
}

/// Encrypt `plaintext` under an explicit 32-byte key in FE2 format, binding
/// `aad` (format + purpose + immutable artifact identity) via AES-256-GCM AAD.
pub fn encrypt_bytes_with_key_and_aad(
    key: &[u8; 32],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, FileCryptoError> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    encrypt_with_key_v2(&cipher, plaintext, aad)
}

/// Decrypt an FE1 blob under an explicit 32-byte key. Keychain-free
/// counterpart of [`decrypt_bytes`].
pub fn decrypt_bytes_with_key(key: &[u8; 32], bytes: &[u8]) -> Result<Vec<u8>, FileCryptoError> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    decrypt_bytes_with(bytes, &cipher)
}

/// Decrypt an FE2 blob (verifying `aad`) or legacy FE1 blob under an explicit
/// 32-byte key. FE2 blobs fail authentication if `aad` does not match.
pub fn decrypt_bytes_with_key_and_aad(
    key: &[u8; 32],
    bytes: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, FileCryptoError> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    decrypt_bytes_with_aad(bytes, &cipher, aad)
}

/// Obtain the AES-256-GCM cipher from the EXISTING keychain DB key.
///
/// Never creates a new root key: if the DB key is absent, returns
/// [`FileCryptoError::KeyMissing`] so artifact reads/writes cannot silently
/// mint an unrelated key behind an open database's back.
fn cipher() -> Result<Aes256Gcm, FileCryptoError> {
    let db_key = keychain::get_db_secret_key()?.ok_or(FileCryptoError::KeyMissing)?;
    let file_key = derive_file_secret_key(db_key.expose());
    Ok(Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(
        file_key.expose(),
    )))
}

/// Encrypt `plaintext` in FE2 format with caller-supplied AAD.
fn encrypt_with_key_v2(
    cipher: &Aes256Gcm,
    plaintext: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, FileCryptoError> {
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let mut full_aad = Vec::with_capacity(MAGIC_V2.len() + aad.len());
    full_aad.extend_from_slice(MAGIC_V2);
    full_aad.extend_from_slice(aad);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: &full_aad,
            },
        )
        .map_err(|e| FileCryptoError::Encrypt(e.to_string()))?;
    let mut out = Vec::with_capacity(MAGIC_V2.len() + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(MAGIC_V2);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Encrypt `plaintext` with a given derived file key (internal — used by
/// `encrypt_file` and by tests to avoid concurrent keychain access).
fn encrypt_with_key(cipher: &Aes256Gcm, plaintext: &[u8]) -> Result<Vec<u8>, FileCryptoError> {
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext)
        .map_err(|e| FileCryptoError::Encrypt(e.to_string()))?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Encrypt plaintext bytes in memory and return the ciphertext blob
/// (magic + nonce + ciphertext). Use when you have the plaintext already
/// in memory and want to write it without ever persisting plaintext to disk.
pub fn encrypt_bytes_in_memory(plaintext: &[u8]) -> Result<Vec<u8>, FileCryptoError> {
    let cipher = cipher()?;
    encrypt_with_key(&cipher, plaintext)
}

/// Encrypt bytes and write to `path` with the magic + nonce + ciphertext
/// format. **Atomic over in-place encryption**: writes to a sibling temp
/// file, fsyncs, then renames over the original. The original file is
/// never partially written — if encryption or I/O fails, the plaintext
/// source is left intact.
pub fn encrypt_file(path: &Path, plaintext: &[u8]) -> Result<(), FileCryptoError> {
    encrypt_file_with(path, &cipher()?, plaintext)
}

/// Keychain-free core of [`encrypt_file`] — writes atomically via
/// [`secure_fs::atomic_write_private`] (pinned parent dir, exclusive `0600`
/// unpredictable temp file, `O_NOFOLLOW`, `sync_all`, `renameat`, dir sync).
fn encrypt_file_with(
    path: &Path,
    cipher: &Aes256Gcm,
    plaintext: &[u8],
) -> Result<(), FileCryptoError> {
    let out = encrypt_with_key(cipher, plaintext)?;
    secure_fs::atomic_write_private(path, &out)?;
    Ok(())
}

/// Encrypt `plaintext` in FE2 format binding `aad` and write atomically to
/// `path` with owner-only permissions and no-follow guarantees.
pub fn encrypt_file_with_aad(
    path: &Path,
    plaintext: &[u8],
    aad: &[u8],
) -> Result<(), FileCryptoError> {
    let out = encrypt_with_key_v2(&cipher()?, plaintext, aad)?;
    secure_fs::atomic_write_private(path, &out)?;
    Ok(())
}

/// Read the plaintext file at `path`, encrypt it in place (atomic temp +
/// rename), and return. Use this when the caller already has a plaintext
/// file on disk (e.g. a freshly-captured WAV) and wants it encrypted.
///
/// Propagates read errors rather than defaulting to empty — a failed read
/// must NOT produce an empty encrypted file that destroys the original.
pub fn encrypt_file_in_place(path: &Path) -> Result<(), FileCryptoError> {
    encrypt_file_in_place_with(path, &cipher()?)
}

/// Keychain-free core of [`encrypt_file_in_place`]. Reads the source through a
/// verified no-follow regular-file handle and zeroizes the plaintext buffer on
/// drop.
fn encrypt_file_in_place_with(path: &Path, cipher: &Aes256Gcm) -> Result<(), FileCryptoError> {
    let plaintext = Zeroizing::new(secure_fs::read_file_nofollow(path)?);
    encrypt_file_with(path, cipher, &plaintext)
}

/// Read `path` (without following symlinks) and decrypt. Returns the plaintext bytes.
///
/// Returns `NotEncrypted` if the file lacks the encryption magic prefix
/// (legacy plaintext file) — callers decide whether to read it as-is or migrate.
pub fn decrypt_file(path: &Path) -> Result<Vec<u8>, FileCryptoError> {
    let bytes = secure_fs::read_file_nofollow(path)?;
    decrypt_bytes(&bytes)
}

/// Read `path` (without following symlinks) and decrypt an FE2 (verified with
/// `aad`) or legacy FE1 file.
pub fn decrypt_file_with_aad(path: &Path, aad: &[u8]) -> Result<Vec<u8>, FileCryptoError> {
    let bytes = secure_fs::read_file_nofollow(path)?;
    split_header_any(&bytes)?;
    decrypt_bytes_with_aad(&bytes, &cipher()?, aad)
}

/// Keychain-free core of [`decrypt_file`] — the cipher is supplied by the
/// caller. Internal seam for hermetic tests.
#[cfg(test)]
fn decrypt_file_with(path: &Path, cipher: &Aes256Gcm) -> Result<Vec<u8>, FileCryptoError> {
    let bytes = secure_fs::read_file_nofollow(path)?;
    decrypt_bytes_with(&bytes, cipher)
}

/// Decrypt an in-memory buffer (FE1 magic + nonce + ciphertext).
pub fn decrypt_bytes(bytes: &[u8]) -> Result<Vec<u8>, FileCryptoError> {
    // Validate the header before the keychain round-trip so malformed and
    // legacy-plaintext inputs are rejected even on machines with no
    // keychain available.
    split_header(bytes)?;
    decrypt_bytes_with(bytes, &cipher()?)
}

/// Keychain-free core of [`decrypt_bytes`].
fn decrypt_bytes_with(bytes: &[u8], cipher: &Aes256Gcm) -> Result<Vec<u8>, FileCryptoError> {
    let (nonce, ciphertext) = split_header(bytes)?;
    cipher
        .decrypt(nonce, ciphertext)
        .map_err(|e| FileCryptoError::Decrypt(e.to_string()))
}

fn decrypt_bytes_with_aad(
    bytes: &[u8],
    cipher: &Aes256Gcm,
    aad: &[u8],
) -> Result<Vec<u8>, FileCryptoError> {
    let (is_v2, nonce, ciphertext) = split_header_any(bytes)?;
    if is_v2 {
        let mut full_aad = Vec::with_capacity(MAGIC_V2.len() + aad.len());
        full_aad.extend_from_slice(MAGIC_V2);
        full_aad.extend_from_slice(aad);
        cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: &full_aad,
                },
            )
            .map_err(|e| FileCryptoError::Decrypt(e.to_string()))
    } else {
        cipher
            .decrypt(nonce, ciphertext)
            .map_err(|e| FileCryptoError::Decrypt(e.to_string()))
    }
}

/// Validate the FE1 magic + nonce header and split it from the ciphertext.
fn split_header(bytes: &[u8]) -> Result<(&Nonce<U12>, &[u8]), FileCryptoError> {
    let header = MAGIC.len() + NONCE_LEN;
    if bytes.len() < header {
        return Err(FileCryptoError::Decrypt("file too short for header".into()));
    }
    if &bytes[..MAGIC.len()] != MAGIC {
        return Err(FileCryptoError::NotEncrypted);
    }
    let nonce = Nonce::from_slice(&bytes[MAGIC.len()..header]);
    Ok((nonce, &bytes[header..]))
}

fn split_header_any(bytes: &[u8]) -> Result<(bool, &Nonce<U12>, &[u8]), FileCryptoError> {
    let header = MAGIC.len() + NONCE_LEN;
    if bytes.len() < header {
        return Err(FileCryptoError::Decrypt("file too short for header".into()));
    }
    let prefix = &bytes[..MAGIC.len()];
    let is_v2 = if prefix == MAGIC_V2 {
        true
    } else if prefix == MAGIC {
        false
    } else {
        return Err(FileCryptoError::NotEncrypted);
    };
    let nonce = Nonce::from_slice(&bytes[MAGIC.len()..header]);
    Ok((is_v2, nonce, &bytes[header..]))
}

/// Returns true if the file at `path` begins with an encryption magic (`FE1` or `FE2`).
pub fn is_encrypted(path: &Path) -> bool {
    use std::io::Read;
    let mut buf = [0u8; 3];
    let ok = secure_fs::open_readonly_nofollow(path)
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    ok && (&buf == MAGIC || &buf == MAGIC_V2)
}

/// Best-effort shred of a PLAINTEXT PHI file: pins the parent directory,
/// rejects symlinks, non-regular files, and multi-hardlink aliases, overwrites
/// through the verified descriptor, fsyncs, verifies `(dev, ino)` still
/// matches, and unlinks via `unlinkat`.
pub fn shred_and_unlink(path: &Path) -> std::io::Result<()> {
    secure_fs::secure_shred_and_unlink(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A deterministic cipher for exercising the file-mechanics paths.
    ///
    /// The public wrappers source their key from the real OS keychain via
    /// [`cipher`], which is untestable in-process: the keyring mock
    /// installed by the `keychain` tests is process-global and EntryOnly
    /// (a fresh empty credential per `Entry::new`), so depending on test
    /// ordering the encrypt and decrypt halves of a roundtrip can end up
    /// with different keys and fail spuriously. The `_with` seams take the
    /// cipher as a parameter, so these tests are hermetic and deterministic
    /// on every machine.
    fn fixed_test_cipher() -> Aes256Gcm {
        let raw_key = [42u8; 32];
        let file_key = derive_file_key(&raw_key);
        Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&file_key))
    }

    #[test]
    fn encrypt_then_decrypt_roundtrips() {
        let cipher = fixed_test_cipher();

        let original = b"patient audio bytes - sensitive PHI";
        let encrypted = encrypt_with_key(&cipher, original).expect("encryption must succeed");
        assert!(
            encrypted.starts_with(MAGIC),
            "encrypted output has magic prefix"
        );

        // Decrypt with the same key — simulate decrypt_bytes but with our
        // fixed cipher rather than the keychain-sourced one.
        let header = MAGIC.len() + NONCE_LEN;
        assert!(encrypted.len() > header);
        assert_eq!(&encrypted[..MAGIC.len()], MAGIC);
        let nonce = Nonce::from_slice(&encrypted[MAGIC.len()..header]);
        let ciphertext = &encrypted[header..];
        let decrypted = cipher
            .decrypt(nonce, ciphertext)
            .expect("decryption must roundtrip");
        assert_eq!(decrypted, original);
    }

    #[test]
    fn decrypt_bytes_rejects_truncated_header() {
        // Input shorter than the magic+nonce header must return a Decrypt
        // error, not panic on slicing.
        let truncated = b"FE1";
        let result = decrypt_bytes(truncated);
        assert!(
            matches!(result, Err(FileCryptoError::Decrypt(_))),
            "truncated header should error, got {result:?}"
        );
    }

    #[test]
    fn decrypt_bytes_rejects_wrong_magic() {
        // Input with a non-matching prefix should return NotEncrypted,
        // not attempt decryption.
        let not_ours = b"RIFF\x00\x00\x00\x00WAVEfmt ";
        let result = decrypt_bytes(not_ours);
        assert!(
            matches!(result, Err(FileCryptoError::NotEncrypted)),
            "non-FE1 prefix should return NotEncrypted, got {result:?}"
        );
    }

    #[test]
    fn decrypt_plain_file_returns_not_encrypted() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("plain.wav");
        std::fs::write(&path, b"RIFF....plaintext wave data").unwrap();
        let result = decrypt_file(&path);
        assert!(matches!(result, Err(FileCryptoError::NotEncrypted)));
        assert!(!is_encrypted(&path));
    }

    #[test]
    fn magic_is_distinct_and_short() {
        // 3 bytes — minimal overhead, not a common file header.
        assert_eq!(MAGIC.len(), 3);
        assert_ne!(MAGIC.as_slice(), b"RIFF"); // not confused with WAV
        assert_ne!(MAGIC.as_slice(), b"ID3"); // not confused with MP3
    }

    #[test]
    fn key_taking_roundtrip_and_wrong_key_fails() {
        let key = [7u8; 32];
        let secret = b"backup manifest bytes";
        let blob = encrypt_bytes_with_key(&key, secret).expect("encrypt");
        assert!(blob.starts_with(MAGIC));
        assert_eq!(
            decrypt_bytes_with_key(&key, &blob).expect("decrypt"),
            secret
        );
        // A different key must fail GCM authentication, not return garbage.
        let wrong = decrypt_bytes_with_key(&[8u8; 32], &blob);
        assert!(matches!(wrong, Err(FileCryptoError::Decrypt(_))));
    }

    #[test]
    fn key_taking_decrypt_rejects_tampered_ciphertext() {
        // Flip one bit of ciphertext — GCM must fail closed.
        let key = [9u8; 32];
        let mut blob = encrypt_bytes_with_key(&key, b"integrity matters").expect("encrypt");
        let last = blob.len() - 1;
        blob[last] ^= 0x01;
        let result = decrypt_bytes_with_key(&key, &blob);
        assert!(matches!(result, Err(FileCryptoError::Decrypt(_))));
    }

    #[test]
    fn derive_file_key_is_domain_separated_and_stable() {
        let db_key = [1u8; 32];
        let k1 = derive_file_key(&db_key);
        let k2 = derive_file_key(&db_key);
        assert_eq!(k1, k2, "derivation must be deterministic");
        assert_ne!(k1, db_key, "derived key must differ from root");
    }

    // ---- encrypt_file_in_place (the production PHI-at-rest path) ----

    #[test]
    fn encrypt_file_in_place_roundtrips() {
        // This is the exact path called by audio capture + import:
        // read a plaintext file, encrypt it atomically (temp+rename),
        // then decrypt to verify the round-trip. Driven with a fixed
        // cipher (see `fixed_test_cipher`) so it never touches the
        // keychain.
        let cipher = fixed_test_cipher();
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("recording.wav");
        let original = b"RIFF\x00\x00\x00\x00WAVEfmt fake-audio-data-PHI";
        std::fs::write(&path, original).unwrap();

        encrypt_file_in_place_with(&path, &cipher).expect("in-place encryption");

        // The file should now have the FE1 magic (encrypted).
        assert!(
            is_encrypted(&path),
            "file should be encrypted after in-place"
        );
        // Decrypting should recover the original plaintext.
        let decrypted = decrypt_file_with(&path, &cipher).expect("decryption must roundtrip");
        assert_eq!(decrypted, original);
    }

    #[test]
    fn encrypt_file_in_place_preserves_original_on_read_failure() {
        // encrypt_file_in_place reads the file first. If the read fails
        // (e.g. file doesn't exist), the original must NOT be destroyed —
        // the function should return an error and leave nothing behind.
        let cipher = fixed_test_cipher();
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nonexistent.wav");
        let result = encrypt_file_in_place_with(&path, &cipher);
        assert!(
            result.is_err(),
            "encrypting a nonexistent file should error"
        );
        // No temp file should be left behind (name-agnostic: the temp
        // name embeds the pid + a counter).
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .map(|e| e.file_name().to_string_lossy().contains("enc.tmp"))
                    .unwrap_or(false)
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files should be cleaned up on failure"
        );
    }

    #[test]
    fn temp_sibling_names_never_collide() {
        let cipher = fixed_test_cipher();
        let dir = TempDir::new().unwrap();
        // Old naming derived the temp from the extension: both `x.wav`
        // and a sibling literally named `x` mapped to `x.enc.tmp`, so
        // concurrent in-place encryptions in one directory clobbered each
        // other's temp file.
        let with_ext = dir.path().join("rec.wav");
        let no_ext = dir.path().join("rec");
        std::fs::write(&with_ext, b"RIFF one").unwrap();
        std::fs::write(&no_ext, b"RIFF two").unwrap();

        // Both encrypt in place without interfering.
        encrypt_file_in_place_with(&with_ext, &cipher).expect("encrypt with ext");
        encrypt_file_in_place_with(&no_ext, &cipher).expect("encrypt no ext");
        assert_eq!(decrypt_file_with(&with_ext, &cipher).unwrap(), b"RIFF one");
        assert_eq!(decrypt_file_with(&no_ext, &cipher).unwrap(), b"RIFF two");
    }

    #[test]
    fn fe2_aad_binds_artifact_identity() {
        let key = [0x33u8; 32];
        let blob = encrypt_bytes_with_key_and_aad(&key, b"audio-data", b"rec-1").unwrap();
        assert!(blob.starts_with(MAGIC_V2));
        assert_eq!(
            decrypt_bytes_with_key_and_aad(&key, &blob, b"rec-1").unwrap(),
            b"audio-data"
        );
        // Wrong AAD (e.g. swapped recording slot) must fail authentication.
        assert!(decrypt_bytes_with_key_and_aad(&key, &blob, b"rec-2").is_err());
    }

    #[test]
    fn decrypt_does_not_mint_new_db_key_when_missing() {
        let _guard = keychain::serial_test_lock();
        keychain::set_test_provider(keychain::TestProvider::empty());
        let blob = encrypt_bytes_with_key(&[0x11u8; 32], b"secret").unwrap();
        let res = decrypt_bytes(&blob);
        let key_after = keychain::get_db_key().unwrap();
        keychain::clear_test_provider();
        assert!(matches!(res, Err(FileCryptoError::KeyMissing)));
        assert!(
            key_after.is_none(),
            "decryption must never create a new DB key when keychain is empty"
        );
    }

    #[test]
    fn shred_and_unlink_removes_file_contents_and_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("plaintext-phi.wav");
        std::fs::write(&path, vec![0xAB_u8; 4096]).unwrap();

        shred_and_unlink(&path).expect("shred succeeds on a writable file");

        assert!(!path.exists(), "shredded file must be unlinked");
    }

    #[test]
    fn shred_and_unlink_reports_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("already-gone.wav");
        assert!(
            shred_and_unlink(&path).is_err(),
            "a missing file must surface as an error so callers can classify NotFound"
        );
    }
}
