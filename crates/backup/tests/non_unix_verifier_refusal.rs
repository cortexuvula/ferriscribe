//! Non-Unix honest-refusal gate for the file-backed verifier configuration.
//!
//! Standalone integration target: it compiles against the normal library,
//! never the crate's `#[cfg(test)]` internals, so it stays buildable on
//! hosts where the library's unit-test target is not. On non-Unix hosts
//! `LoadedVerifier::load_checked` must refuse BEFORE any filesystem access
//! with the documented platform-limit message.
//!
//! Select on hosted Windows with
//! `cargo test -p medical-backup --test non_unix_verifier_refusal --locked`.
//! On Unix hosts this file compiles to an empty test binary.
#![cfg(not(unix))]

use medical_backup::verifier::{LoadedVerifier, VerifierError};
use std::path::PathBuf;

/// Synthetic absolute path that is never created: a uuid-suffixed component
/// under the temp dir. No fixture IO — existence is not checked. Any IO
/// attempt by the library would surface as `VerifierError::Io` (NotFound),
/// never as `Refused`.
fn missing_synthetic_path(leaf: &str) -> PathBuf {
    std::env::temp_dir()
        .join(format!(
            "ferriscribe-verifier-synthetic-{}",
            uuid::Uuid::new_v4().simple()
        ))
        .join(leaf)
}

#[test]
fn non_unix_load_checked_refuses_before_io() {
    let path = missing_synthetic_path("verifier-config.json");
    assert!(path.is_absolute(), "synthetic path must be absolute");
    let err = LoadedVerifier::load_checked(&path).unwrap_err();
    match err {
        VerifierError::Refused(msg) => assert_eq!(
            msg,
            "file-backed verifier configuration is refused on this platform: no supported \
             equivalent of Unix owner/mode/no-symlink protection (honest platform limit)"
        ),
        other => panic!("expected honest platform refusal, got {other:?}"),
    }
}
