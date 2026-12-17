//! Non-`Copy`, zeroizing 32-byte secret key wrapper.
//!
//! Replaces raw `[u8; 32]` key arrays across security-critical boundaries so
//! root/derived keys cannot be silently duplicated by value and are scrubbed
//! from memory when dropped.

use rand::RngCore;
use zeroize::Zeroize;

/// A 32-byte cryptographic key that cannot be implicitly copied and is
/// automatically zeroized on drop.
#[derive(PartialEq, Eq)]
pub struct SecretKey([u8; 32]);

impl SecretKey {
    /// Wrap a 32-byte key array. The caller's binding is moved; prefer
    /// [`Self::from_slice`] when copying from a temporary slice that will be
    /// zeroized separately.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Construct from a 32-byte slice, returning `None` if `slice.len() != 32`.
    pub fn from_slice(slice: &[u8]) -> Option<Self> {
        if slice.len() != 32 {
            return None;
        }
        let mut buf = [0u8; 32];
        buf.copy_from_slice(slice);
        Some(Self(buf))
    }

    /// Generate a fresh 32-byte key from the OS CSPRNG.
    pub fn generate() -> Self {
        let mut buf = [0u8; 32];
        rand::rng().fill_bytes(&mut buf);
        Self(buf)
    }

    /// Borrow the raw 32-byte key material.
    pub fn expose(&self) -> &[u8; 32] {
        &self.0
    }

    /// Explicitly clone into a new owned `SecretKey` (intentional, never implicit `Copy`).
    pub fn clone_secret(&self) -> Self {
        Self(self.0)
    }
}

impl AsRef<[u8; 32]> for SecretKey {
    fn as_ref(&self) -> &[u8; 32] {
        &self.0
    }
}

impl AsRef<[u8]> for SecretKey {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey([REDACTED])")
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_is_redacted() {
        let key = SecretKey::from_bytes([0xAB; 32]);
        let dbg = format!("{key:?}");
        assert_eq!(dbg, "SecretKey([REDACTED])");
        assert!(!dbg.contains("ab"));
        assert!(!dbg.contains("171"));
    }

    #[test]
    fn from_slice_checks_length() {
        assert!(SecretKey::from_slice(&[1u8; 31]).is_none());
        assert!(SecretKey::from_slice(&[1u8; 33]).is_none());
        let k = SecretKey::from_slice(&[7u8; 32]).unwrap();
        assert_eq!(k.expose(), &[7u8; 32]);
    }
}
