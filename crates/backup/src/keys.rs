//! Backup wrapping key: generation, keychain persistence, and the
//! domain-separated derivations used by snapshots and escrow artifacts.
//!
//! The wrapping key is an independent 32-byte root secret — NOT derived
//! from the DB key — so a compromised or wiped machine #1 keychain cannot
//! decrypt snapshots, and the escrowed wrapping key alone (recovery sheet
//! or USB) can. Derivations reuse the single-pass SHA-256 + domain-tag
//! pattern from `medical_security::file_crypto::derive_file_key` (valid
//! because the input is a full-entropy 32-byte key, not a password).

use std::cell::RefCell;
use std::path::Path;

use sha2::{Digest, Sha256};

use medical_security::keychain;

use crate::BackupResult;

/// Domain tag for the AES key that encrypts snapshot payloads (manifest,
/// wrapped DB key).
const DOMAIN_SNAPSHOT_AES: &[u8] = b"ferriescribe-backup-snapshot-v1";
/// Domain tag for the HMAC key that authenticates snapshot receipts.
const DOMAIN_SNAPSHOT_HMAC: &[u8] = b"ferriescribe-backup-hmac-v1";
/// Canary message HMAC'd under the HMAC key and embedded in every escrow
/// artifact, so an artifact can be verified WITHOUT any other secret
/// (R1: "each independently verifiable").
const ESCROW_CANARY_MESSAGE: &[u8] = b"ferriescribe-backup-escrow-verify-v1";

/// Generate a fresh random 32-byte wrapping key.
pub fn generate_wrapping_key() -> [u8; 32] {
    use rand::RngCore;
    let mut key = [0u8; 32];
    rand::rng().fill_bytes(&mut key);
    key
}

/// Initialize (or load existing) escrowed backup wrapping key atomically:
/// serializes concurrent GUI/CLI callers under the keychain creation locks,
/// writes and fsyncs both the recovery sheet and USB `.escrow` artifact BEFORE
/// committing a newly generated key to the OS keychain, refuses to overwrite
/// pre-existing recovery artifacts when initializing from an empty keychain,
/// and rolls back cleanly (deleting the key + confirming absence before
/// removing newly created artifacts on post-write readback failure).
pub fn init_or_load_escrowed_wrapping_key(
    sheet_path: &Path,
    usb_path: &Path,
) -> BackupResult<[u8; 32]> {
    let rollback_slot: RefCell<Option<crate::escrow::EscrowArtifactsRollback>> = RefCell::new(None);
    let res = keychain::get_or_create_secret_with_prepare(
        keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT,
        |key, is_new| {
            let rb = crate::escrow::write_escrow_artifacts_txn(sheet_path, usb_path, key, is_new)?;
            *rollback_slot.borrow_mut() = Some(rb);
            Ok(())
        },
        || {
            if let Some(rb) = rollback_slot.borrow_mut().take() {
                rb.rollback();
            }
        },
    );
    match res {
        Ok((key, _is_new)) => Ok(key),
        Err(keychain::KeychainPrepareError::Keychain(e)) => Err(crate::BackupError::Keychain(e)),
        Err(keychain::KeychainPrepareError::Prepare(e)) => Err(e),
        Err(err @ keychain::KeychainPrepareError::IncompleteRollback(_)) => {
            Err(crate::BackupError::Escrow(err.to_string()))
        }
    }
}

/// Load the wrapping key from the OS keychain, erroring if absent
/// (restore-on-clean-machine paths take an escrow artifact instead).
pub fn load_wrapping_key() -> BackupResult<[u8; 32]> {
    keychain::get_secret(keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT)?.ok_or_else(|| {
        crate::BackupError::MissingKey(
            "no backup wrapping key in keychain — provide an escrow artifact".into(),
        )
    })
}

/// AES-256 key for snapshot payload encryption, domain-separated from the
/// wrapping key (and from the HMAC key) by a single SHA-256 pass.
pub fn snapshot_aes_key(wrapping: &[u8; 32]) -> [u8; 32] {
    derive(wrapping, DOMAIN_SNAPSHOT_AES)
}

/// HMAC-SHA256 key for snapshot receipt authentication.
pub fn snapshot_hmac_key(wrapping: &[u8; 32]) -> [u8; 32] {
    derive(wrapping, DOMAIN_SNAPSHOT_HMAC)
}

/// Tag embedded in escrow artifacts: HMAC(hmac_key, canary message).
/// Recovering the key from any artifact is accepted only when the key
/// reproduces this tag, which simultaneously validates the transcription
/// (sheet) and the bytes (USB).
pub fn escrow_canary_tag(wrapping: &[u8; 32]) -> [u8; 32] {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<Sha256>::new_from_slice(&snapshot_hmac_key(wrapping))
        .expect("32-byte HMAC key is always accepted");
    mac.update(ESCROW_CANARY_MESSAGE);
    let mut out = [0u8; 32];
    out.copy_from_slice(&mac.finalize().into_bytes());
    out
}

fn derive(root: &[u8; 32], domain: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(root);
    hasher.update(domain);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derivations_are_deterministic_and_domain_separated() {
        let wrapping = [5u8; 32];
        let aes = snapshot_aes_key(&wrapping);
        let hmac_key = snapshot_hmac_key(&wrapping);
        assert_eq!(aes, snapshot_aes_key(&wrapping), "deterministic");
        assert_ne!(aes, hmac_key, "domains must not collide");
        assert_ne!(aes, wrapping, "derived != root");
        // Distinct wrapping keys derive distinct keys.
        assert_ne!(aes, snapshot_aes_key(&[6u8; 32]));
    }

    #[test]
    fn escrow_canary_is_deterministic_and_key_sensitive() {
        let t1 = escrow_canary_tag(&[1u8; 32]);
        let t2 = escrow_canary_tag(&[1u8; 32]);
        let t3 = escrow_canary_tag(&[2u8; 32]);
        assert_eq!(t1, t2);
        assert_ne!(t1, t3);
    }

    #[test]
    fn generated_keys_are_random() {
        let a = generate_wrapping_key();
        let b = generate_wrapping_key();
        assert_ne!(a, b, "two generated wrapping keys must differ");
    }

    #[test]
    fn init_or_load_escrowed_wrapping_key_writes_before_commit_and_serializes_concurrent_init() {
        use std::sync::{Arc, Barrier};

        let _guard = keychain::serial_test_lock();

        // 1. Artifact write failure (non-existent parent dir) leaves keychain empty.
        let dir = tempfile::tempdir().unwrap();
        let bad_sheet = dir
            .path()
            .join("missing-subdir")
            .join(crate::escrow::SHEET_FILENAME);
        let bad_usb = dir
            .path()
            .join("missing-subdir")
            .join(crate::escrow::USB_FILENAME);
        let persisted_after_fail =
            keychain::with_test_provider(keychain::TestProvider::empty(), || {
                assert!(init_or_load_escrowed_wrapping_key(&bad_sheet, &bad_usb).is_err());
                keychain::get_secret(keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT).unwrap()
            });
        assert!(
            persisted_after_fail.is_none(),
            "failed artifact write must never persist a wrapping key to keychain"
        );

        // 2. Concurrent callers targeting separate output dirs converge on ONE winning key.
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let s1 = dir1.path().join(crate::escrow::SHEET_FILENAME);
        let u1 = dir1.path().join(crate::escrow::USB_FILENAME);
        let s2 = dir2.path().join(crate::escrow::SHEET_FILENAME);
        let u2 = dir2.path().join(crate::escrow::USB_FILENAME);
        let (k1, k2, stored) =
            keychain::with_test_provider(keychain::TestProvider::empty(), || {
                let barrier = Arc::new(Barrier::new(2));
                let b1 = Arc::clone(&barrier);
                let s1c = s1.clone();
                let u1c = u1.clone();
                let t1 = std::thread::spawn(move || {
                    b1.wait();
                    init_or_load_escrowed_wrapping_key(&s1c, &u1c).expect("t1 init")
                });
                let b2 = Arc::clone(&barrier);
                let s2c = s2.clone();
                let u2c = u2.clone();
                let t2 = std::thread::spawn(move || {
                    b2.wait();
                    init_or_load_escrowed_wrapping_key(&s2c, &u2c).expect("t2 init")
                });
                let k1 = t1.join().unwrap();
                let k2 = t2.join().unwrap();
                let stored = keychain::get_secret(keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT)
                    .unwrap()
                    .expect("winning key stored");
                (k1, k2, stored)
            });
        assert_eq!(k1, k2, "concurrent escrow init must adopt one winning key");
        assert_eq!(k1, stored);
        assert_eq!(crate::escrow::read_key_from_sheet(&s1).unwrap(), stored);
        assert_eq!(crate::escrow::read_key_from_usb(&u1).unwrap(), stored);
        assert_eq!(crate::escrow::read_key_from_sheet(&s2).unwrap(), stored);
        assert_eq!(crate::escrow::read_key_from_usb(&u2).unwrap(), stored);
    }

    /// Regression for P3 bug #19: `init_or_load_escrowed_wrapping_key` must preserve
    /// `KeychainPrepareError::IncompleteRollback`'s full explanatory Display prefix.
    #[test]
    fn init_or_load_escrowed_wrapping_key_preserves_incomplete_rollback_display_prefix() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _guard = keychain::serial_test_lock();

        struct IncompleteRollbackProvider {
            inner: keychain::TestProvider,
            reads: AtomicUsize,
        }
        impl keychain::SecretProvider for IncompleteRollbackProvider {
            fn get_secret(&self, account: &str) -> keychain::KeychainResult<Option<[u8; 32]>> {
                let n = self.reads.fetch_add(1, Ordering::SeqCst);
                if n == 1 {
                    return Err(keychain::KeychainError::Access(
                        "simulated readback failure".into(),
                    ));
                }
                self.inner.get_secret(account)
            }
            fn set_secret(&self, account: &str, key: [u8; 32]) -> keychain::KeychainResult<()> {
                self.inner.set_secret(account, key)
            }
            fn delete_secret(&self, _account: &str) -> keychain::KeychainResult<()> {
                Err(keychain::KeychainError::Access(
                    "simulated delete failure".into(),
                ))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let sheet = dir.path().join(crate::escrow::SHEET_FILENAME);
        let usb = dir.path().join(crate::escrow::USB_FILENAME);

        let err = keychain::with_test_provider(
            IncompleteRollbackProvider {
                inner: keychain::TestProvider::empty(),
                reads: AtomicUsize::new(0),
            },
            || {
                init_or_load_escrowed_wrapping_key(&sheet, &usb)
                    .expect_err("incomplete rollback must error")
            },
        );

        let msg = err.to_string();
        assert!(
            matches!(err, crate::BackupError::Escrow(_)),
            "expected BackupError::Escrow, got {err:?}"
        );
        assert!(
            msg.contains("keychain persistence failed and key removal could not be confirmed"),
            "missing explanatory IncompleteRollback Display prefix: {msg}"
        );
        assert!(
            msg.contains("recovery artifacts were preserved on disk"),
            "missing preserved-artifacts explanation: {msg}"
        );
        assert!(
            msg.contains("simulated readback failure"),
            "missing underlying cause in IncompleteRollback message: {msg}"
        );
        assert!(
            sheet.exists() && usb.exists(),
            "recovery artifacts must be preserved on disk on IncompleteRollback"
        );
    }
}
