//! Pinned self-signed TLS client helpers shared across workspace crates.
//!
//! Office Servers run on clinic LAN IPs and Tailscale addresses where public
//! WebPKI certificates cannot be issued. Each Office Server persists a
//! self-signed ECDSA P-256 leaf certificate whose SHA-256 DER fingerprint
//! (`"sha256:<64-lowercase-hex>"`) is advertised in QR payloads (`tf`),
//! mDNS TXT records (`tf`), and `/info`.
//!
//! Clients pin that exact fingerprint using [`build_pinned_reqwest_client`] or
//! [`build_pinned_sse_client`], which:
//!
//! - Verify the server's leaf certificate SHA-256 DER digest in constant time
//!   without relying on public CA chains or DNS SAN matching.
//! - Verify TLS 1.2 and TLS 1.3 handshake signatures via rustls's `aws-lc-rs`
//!   crypto provider.
//! - Enforce [`reqwest::redirect::Policy::none()`] so 307/308 redirects can
//!   never replay bearer tokens or PHI bodies to another host.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls12_signature, verify_tls13_signature,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as RustlsError, OtherError,
    SignatureScheme,
};
use sha2::{Digest, Sha256};

/// Canonical prefix for SHA-256 certificate DER fingerprints.
pub const FINGERPRINT_PREFIX: &str = "sha256:";

/// Errors returned by pinned TLS fingerprint parsing or client construction.
#[derive(Debug, thiserror::Error)]
pub enum TlsPinError {
    #[error("invalid TLS fingerprint: {0}")]
    InvalidFingerprint(String),
    #[error("TLS configuration error: {0}")]
    Config(String),
    #[error("HTTP client builder error: {0}")]
    ClientBuilder(String),
    #[error("TLS transport error: {0}")]
    Transport(String),
}

/// Install rustls's `aws_lc_rs` crypto provider as the process default
/// idempotently.
pub fn ensure_crypto_provider() {
    let _ = aws_lc_rs::default_provider().install_default();
}

/// Compute the canonical SHA-256 DER fingerprint (`"sha256:<64-lowercase-hex>"`)
/// of a DER-encoded X.509 certificate.
pub fn fingerprint_der(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    format!("{FINGERPRINT_PREFIX}{}", hex::encode(digest))
}

/// Parse a `"sha256:<64-hex>"` fingerprint (case-insensitive prefix and hex
/// digits) into its raw 32-byte SHA-256 digest.
pub fn parse_fingerprint(raw: &str) -> Result<[u8; 32], TlsPinError> {
    let trimmed = raw.trim();
    let hex_part = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .or_else(|| {
            let (prefix, rest) = trimmed.split_once(':')?;
            prefix.eq_ignore_ascii_case("sha256").then_some(rest)
        })
        .ok_or_else(|| {
            TlsPinError::InvalidFingerprint("fingerprint must start with 'sha256:'".into())
        })?;

    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(TlsPinError::InvalidFingerprint(
            "fingerprint must contain exactly 64 hex characters".into(),
        ));
    }

    let decoded = hex::decode(hex_part)
        .map_err(|e| TlsPinError::InvalidFingerprint(format!("invalid hex digest: {e}")))?;
    let bytes: [u8; 32] = decoded
        .try_into()
        .map_err(|_| TlsPinError::InvalidFingerprint("digest must be 32 bytes".into()))?;
    Ok(bytes)
}

/// Normalize a `"sha256:<64-hex>"` fingerprint into canonical lowercase form
/// (`"sha256:<64-lowercase-hex>"`).
pub fn normalize_fingerprint(raw: &str) -> Result<String, TlsPinError> {
    let bytes = parse_fingerprint(raw)?;
    Ok(format!("{FINGERPRINT_PREFIX}{}", hex::encode(bytes)))
}

/// Constant-time equality over two 32-byte SHA-256 digests.
fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[derive(Debug)]
struct FingerprintMismatchError;

impl fmt::Display for FingerprintMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("peer TLS certificate fingerprint does not match pinned Office Server")
    }
}

impl std::error::Error for FingerprintMismatchError {}

#[derive(Debug)]
struct PinnedFingerprintVerifier {
    expected_sha256: [u8; 32],
    supported_algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedFingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if constant_time_eq_32(&actual, &self.expected_sha256) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::InvalidCertificate(CertificateError::Other(
                OtherError(Arc::new(FingerprintMismatchError)),
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

/// Build a rustls [`ClientConfig`] pinned to `expected_fingerprint`
/// (`"sha256:<64-hex>"`).
pub fn build_pinned_client_config(expected_fingerprint: &str) -> Result<ClientConfig, TlsPinError> {
    ensure_crypto_provider();
    let expected_sha256 = parse_fingerprint(expected_fingerprint)?;
    let provider = Arc::new(aws_lc_rs::default_provider());
    let supported_algs = provider.signature_verification_algorithms;
    let verifier = Arc::new(PinnedFingerprintVerifier {
        expected_sha256,
        supported_algs,
    });
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsPinError::Config(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

/// Build a [`reqwest::Client`] pinned to an Office Server's exact SHA-256 DER
/// certificate fingerprint, with redirects disabled (`Policy::none()`).
pub fn build_pinned_reqwest_client(
    expected_fingerprint: &str,
    timeout: Option<Duration>,
) -> Result<reqwest::Client, TlsPinError> {
    let tls_cfg = build_pinned_client_config(expected_fingerprint)?;
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .tls_backend_preconfigured(tls_cfg);
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    builder
        .build()
        .map_err(|e| TlsPinError::ClientBuilder(e.to_string()))
}

/// Build a long-lived SSE [`reqwest::Client`] pinned to `expected_fingerprint`.
///
/// Mirrors the plaintext SSE client: no total request deadline, 10s connect
/// timeout, per-read idle timeout, 30s TCP keepalive, and `Policy::none()`.
pub fn build_pinned_sse_client(
    expected_fingerprint: &str,
    read_timeout: Duration,
) -> Result<reqwest::Client, TlsPinError> {
    let tls_cfg = build_pinned_client_config(expected_fingerprint)?;
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(read_timeout)
        .tcp_keepalive(Duration::from_secs(30))
        .tls_backend_preconfigured(tls_cfg)
        .build()
        .map_err(|e| TlsPinError::ClientBuilder(e.to_string()))
}

#[derive(Debug)]
struct LeafCapturingVerifier {
    captured: Arc<Mutex<Option<String>>>,
    supported_algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for LeafCapturingVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let fp = fingerprint_der(end_entity.as_ref());
        if let Ok(mut guard) = self.captured.lock() {
            *guard = Some(fp);
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

/// Perform a single HTTPS GET (redirects disabled) and capture the peer's
/// verified-signature leaf certificate SHA-256 DER fingerprint.
///
/// Intended exclusively for pre-pairing `/info` discovery over an authenticated
/// tunnel (such as Tailscale WireGuard), where the caller MUST compare the
/// returned fingerprint against `/info`'s `tls_fingerprint` and require user
/// confirmation (PIN + fingerprint snippet) before enrolling.
pub async fn probe_tls_leaf_fingerprint_and_get(
    url: &str,
    connect_timeout: Duration,
    total_timeout: Duration,
) -> Result<(String, reqwest::Response), TlsPinError> {
    ensure_crypto_provider();
    let captured = Arc::new(Mutex::new(None));
    let provider = Arc::new(aws_lc_rs::default_provider());
    let supported_algs = provider.signature_verification_algorithms;
    let verifier = Arc::new(LeafCapturingVerifier {
        captured: Arc::clone(&captured),
        supported_algs,
    });
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsPinError::Config(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .timeout(total_timeout)
        .tls_backend_preconfigured(cfg)
        .build()
        .map_err(|e| TlsPinError::ClientBuilder(e.to_string()))?;

    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| TlsPinError::Transport(e.to_string()))?;

    let fp = captured
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| {
            TlsPinError::Transport("TLS handshake did not yield a leaf certificate".into())
        })?;
    Ok((fp, resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_normalize_fingerprint_cases() {
        let hex64 = "a1b2c3d4".repeat(8);
        let upper = format!("SHA256:{}", hex64.to_uppercase());
        let expected = format!("sha256:{hex64}");
        assert_eq!(normalize_fingerprint(&upper).unwrap(), expected);
        assert_eq!(
            normalize_fingerprint(&format!("  Sha256:{hex64}  ")).unwrap(),
            expected
        );
        assert!(parse_fingerprint("md5:0000").is_err());
        assert!(parse_fingerprint("sha256:abcd").is_err());
        assert!(parse_fingerprint(&format!("sha256:{}", "z".repeat(64))).is_err());
    }

    #[test]
    fn build_pinned_clients_succeed_for_valid_fingerprint() {
        let fp = format!("sha256:{}", "ab".repeat(32));
        assert!(build_pinned_client_config(&fp).is_ok());
        assert!(build_pinned_reqwest_client(&fp, Some(Duration::from_secs(5))).is_ok());
        assert!(build_pinned_sse_client(&fp, Duration::from_secs(45)).is_ok());
        assert!(build_pinned_client_config("bad").is_err());
    }
}
