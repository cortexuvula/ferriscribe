//! Pinned self-signed TLS for Office Server listeners and paired clients.
//!
//! ## Trust model
//!
//! Office Servers run on clinic LAN IPs (`192.168.x.x`, `10.x.x.x`) and
//! Tailscale addresses where public WebPKI certificates cannot be issued
//! without exposing DNS/ACME infrastructure. Instead, each Office Server
//! generates and persists a self-signed ECDSA P-256 leaf certificate + PKCS#8
//! private key in a private `0700` directory (`0600` private key written
//! atomically via `medical_security::secure_fs`).
//!
//! The certificate's SHA-256 DER fingerprint (`"sha256:<64-lowercase-hex>"`)
//! is advertised in pairing QR payloads (`tf` parameter) and `/info`. Clients
//! pin that exact fingerprint using [`build_pinned_reqwest_client`], which:
//!
//! - Verifies the server's leaf certificate SHA-256 DER digest in constant
//!   time (case-insensitive normalized hex) without requiring a public CA or
//!   matching DNS SAN (so clinic LAN IPs and Tailscale IPs work directly).
//! - Verifies TLS 1.2 and TLS 1.3 handshake signatures with rustls's
//!   `aws-lc-rs` crypto provider.
//! - Enforces [`reqwest::redirect::Policy::none()`] so 307/308 redirects can
//!   never replay bearer tokens or PHI bodies to another host.
//!
//! ## PHI / secret hygiene
//!
//! Logs record fingerprints, ports, and status only — never private keys,
//! bearer tokens, or clinical payloads.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use medical_security::secure_fs;
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls12_signature,
    verify_tls13_signature,
};
use tokio_rustls::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
    ServerName, UnixTime,
};
use tokio_rustls::rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as RustlsError, OtherError,
    ServerConfig, SignatureScheme,
};
use tokio_rustls::server::TlsStream;
use tracing::{debug, info, warn};

/// Re-exported so downstream crates (such as `src-tauri`) can pass an Office
/// Server's acceptor to TLS-aware servers without declaring a direct
/// non-dev dependency on `tokio-rustls`.
pub use tokio_rustls::TlsAcceptor;

/// Canonical prefix for SHA-256 certificate DER fingerprints.
pub const FINGERPRINT_PREFIX: &str = "sha256:";

/// Persisted leaf certificate filename inside the Office Server TLS directory.
pub const CERT_FILENAME: &str = "office-server.crt.pem";

/// Persisted PKCS#8 private key filename inside the Office Server TLS directory.
pub const KEY_FILENAME: &str = "office-server.key.pem";

/// Maximum concurrent in-flight TLS handshakes per listener.
const MAX_CONCURRENT_HANDSHAKES: usize = 64;

/// Maximum time allowed for a single inbound TLS handshake before dropping the
/// socket so slow/malicious clients cannot starve healthy connections.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors returned by Office Server TLS identity, acceptor, or pinned-client
/// operations.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("TLS I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("certificate generation failed: {0}")]
    CertGen(String),
    #[error("invalid PEM material: {0}")]
    InvalidPem(String),
    #[error("invalid TLS fingerprint: {0}")]
    InvalidFingerprint(String),
    #[error("TLS configuration error: {0}")]
    Config(String),
    #[error("HTTP client builder error: {0}")]
    ClientBuilder(String),
}

/// Install rustls's `aws_lc_rs` crypto provider as the process default
/// idempotently.
///
/// Mirrors `crates/backup/src/lib.rs`: workspace feature unification can bring
/// both `aws-lc-rs` and `ring` into the dependency graph, causing rustls to
/// decline choosing a default automatically unless one is installed first.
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
pub fn parse_fingerprint(raw: &str) -> Result<[u8; 32], TlsError> {
    let trimmed = raw.trim();
    let hex_part = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .or_else(|| {
            // Case-insensitive match for mixed-case prefix (e.g. `Sha256:`).
            let (prefix, rest) = trimmed.split_once(':')?;
            prefix.eq_ignore_ascii_case("sha256").then_some(rest)
        })
        .ok_or_else(|| {
            TlsError::InvalidFingerprint("fingerprint must start with 'sha256:'".into())
        })?;

    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(TlsError::InvalidFingerprint(
            "fingerprint must contain exactly 64 hex characters".into(),
        ));
    }

    let decoded = hex::decode(hex_part)
        .map_err(|e| TlsError::InvalidFingerprint(format!("invalid hex digest: {e}")))?;
    let bytes: [u8; 32] = decoded
        .try_into()
        .map_err(|_| TlsError::InvalidFingerprint("digest must be 32 bytes".into()))?;
    Ok(bytes)
}

/// Normalize a `"sha256:<64-hex>"` fingerprint into canonical lowercase form
/// (`"sha256:<64-lowercase-hex>"`).
pub fn normalize_fingerprint(raw: &str) -> Result<String, TlsError> {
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

/// Encoding format of a loaded private key, preserved so `build_tls_acceptor`
/// reconstructs the exact [`PrivateKeyDer`] variant parsed from PEM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrivateKeyKind {
    Pkcs8,
    Pkcs1,
    Sec1,
}

/// Self-signed TLS leaf certificate and private key for an Office Server.
///
/// [`Debug`] intentionally omits all private key bytes.
#[derive(Clone)]
pub struct TlsIdentity {
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    key_kind: PrivateKeyKind,
    fingerprint: String,
}

impl fmt::Debug for TlsIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsIdentity")
            .field("fingerprint", &self.fingerprint)
            .field("cert_der_len", &self.cert_der.len())
            .field("key_der", &"<redacted>")
            .finish()
    }
}

impl Drop for TlsIdentity {
    fn drop(&mut self) {
        // Best-effort scrub of in-memory private key bytes on drop.
        for b in &mut self.key_der {
            // SAFETY: volatile write to owned Vec buffer before deallocation.
            unsafe {
                std::ptr::write_volatile(b, 0);
            }
        }
    }
}

impl TlsIdentity {
    /// Load an existing Office Server TLS identity from `tls_dir`, or generate
    /// and atomically persist a fresh self-signed ECDSA P-256 identity when
    /// none exists yet.
    ///
    /// Security invariants:
    /// - `tls_dir` is created/verified as a non-symlink `0700` directory via
    ///   [`secure_fs::ensure_private_dir`].
    /// - Reads refuse symlinks via [`secure_fs::read_file_nofollow`].
    /// - Writes use [`secure_fs::atomic_write_private`] (`O_CREAT | O_EXCL |
    ///   O_NOFOLLOW`, `0600` permissions, fsync + atomic rename).
    /// - Loaded cert/key pairs are validated against rustls before returning.
    pub fn load_or_generate(tls_dir: &Path) -> Result<Self, TlsError> {
        ensure_crypto_provider();
        secure_fs::ensure_private_dir(tls_dir)?;

        let cert_path = tls_dir.join(CERT_FILENAME);
        let key_path = tls_dir.join(KEY_FILENAME);

        let cert_exists = match std::fs::symlink_metadata(&cert_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(TlsError::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing symlink or non-regular TLS certificate file",
                    )));
                }
                true
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(TlsError::Io(e)),
        };

        let key_exists = match std::fs::symlink_metadata(&key_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(TlsError::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing symlink or non-regular TLS private key file",
                    )));
                }
                true
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(TlsError::Io(e)),
        };

        if cert_exists && key_exists {
            let cert_pem = secure_fs::read_file_nofollow(&cert_path)?;
            let key_pem = secure_fs::read_file_nofollow(&key_path)?;
            let identity = Self::from_pem_bytes(&cert_pem, &key_pem)?;
            // Validate the cert/key pair matches cleanly before advertising it.
            let _ = build_tls_acceptor(&identity)?;
            info!(
                fingerprint = %identity.fingerprint,
                "sharing tls: loaded persisted Office Server certificate"
            );
            return Ok(identity);
        }

        if cert_exists != key_exists {
            warn!(
                cert_exists,
                key_exists,
                "sharing tls: incomplete persisted keypair detected; regenerating fresh TLS identity"
            );
        }

        let (identity, cert_pem, key_pem) = Self::generate_with_pem()?;
        // Persist private key first with atomic 0600 no-follow write, then cert.
        secure_fs::atomic_write_private(&key_path, key_pem.as_bytes())?;
        secure_fs::atomic_write_private(&cert_path, cert_pem.as_bytes())?;
        info!(
            fingerprint = %identity.fingerprint,
            "sharing tls: generated and persisted Office Server certificate"
        );
        Ok(identity)
    }

    /// Generate an ephemeral in-memory self-signed ECDSA P-256 identity
    /// without touching disk. Useful for tests and transient listeners.
    pub fn generate_ephemeral() -> Result<Self, TlsError> {
        ensure_crypto_provider();
        let (identity, _, _) = Self::generate_with_pem()?;
        Ok(identity)
    }

    /// Canonical `"sha256:<64-lowercase-hex>"` SHA-256 DER fingerprint of the
    /// leaf certificate.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Raw DER-encoded leaf certificate bytes.
    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    fn generate_with_pem() -> Result<(Self, String, String), TlsError> {
        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .map_err(|e| TlsError::CertGen(e.to_string()))?;
        let mut params = rcgen::CertificateParams::new(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "::1".to_string(),
        ])
        .map_err(|e| TlsError::CertGen(e.to_string()))?;
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, "FerriScribe Office Server");
        params.distinguished_name = dn;
        params.is_ca = rcgen::IsCa::NoCa;
        params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];

        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| TlsError::CertGen(e.to_string()))?;
        let cert_der = cert.der().to_vec();
        let key_der = key_pair.serialize_der();
        let cert_pem = cert.pem();
        let key_pem = key_pair.serialize_pem();
        let fingerprint = fingerprint_der(&cert_der);

        Ok((
            Self {
                cert_der,
                key_der,
                key_kind: PrivateKeyKind::Pkcs8,
                fingerprint,
            },
            cert_pem,
            key_pem,
        ))
    }

    fn from_pem_bytes(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, TlsError> {
        let mut cert_reader = io::Cursor::new(cert_pem);
        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| TlsError::InvalidPem(format!("certificate PEM: {e}")))?;
        let leaf = certs
            .into_iter()
            .next()
            .ok_or_else(|| TlsError::InvalidPem("no certificate found in PEM".into()))?;

        let mut key_reader = io::Cursor::new(key_pem);
        let key = rustls_pemfile::private_key(&mut key_reader)
            .map_err(|e| TlsError::InvalidPem(format!("private key PEM: {e}")))?
            .ok_or_else(|| TlsError::InvalidPem("no private key found in PEM".into()))?;

        let (key_kind, key_der) = match key {
            PrivateKeyDer::Pkcs8(k) => (PrivateKeyKind::Pkcs8, k.secret_pkcs8_der().to_vec()),
            PrivateKeyDer::Pkcs1(k) => (PrivateKeyKind::Pkcs1, k.secret_pkcs1_der().to_vec()),
            PrivateKeyDer::Sec1(k) => (PrivateKeyKind::Sec1, k.secret_sec1_der().to_vec()),
            _ => {
                return Err(TlsError::InvalidPem(
                    "unsupported private key DER format".into(),
                ));
            }
        };

        let cert_der = leaf.as_ref().to_vec();
        let fingerprint = fingerprint_der(&cert_der);
        Ok(Self {
            cert_der,
            key_der,
            key_kind,
            fingerprint,
        })
    }
}

/// Build a [`TlsAcceptor`] configured with the given Office Server
/// [`TlsIdentity`], safe TLS 1.2/1.3 defaults, and `http/1.1` ALPN.
pub fn build_tls_acceptor(identity: &TlsIdentity) -> Result<TlsAcceptor, TlsError> {
    ensure_crypto_provider();
    let provider: Arc<CryptoProvider> = Arc::new(aws_lc_rs::default_provider());
    let cert_chain = vec![CertificateDer::from(identity.cert_der.clone())];
    let key = match identity.key_kind {
        PrivateKeyKind::Pkcs8 => {
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()))
        }
        PrivateKeyKind::Pkcs1 => {
            PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(identity.key_der.clone()))
        }
        PrivateKeyKind::Sec1 => {
            PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(identity.key_der.clone()))
        }
    };
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsError::Config(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)
        .map_err(|e| TlsError::Config(e.to_string()))?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

/// Custom error wrapped inside `rustls::Error::InvalidCertificate` when a peer
/// certificate's SHA-256 DER digest does not match the pinned fingerprint.
#[derive(Debug)]
struct FingerprintMismatchError;

impl fmt::Display for FingerprintMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("peer TLS certificate fingerprint does not match pinned Office Server")
    }
}

impl std::error::Error for FingerprintMismatchError {}

/// Rustls `ServerCertVerifier` that pins the exact SHA-256 DER fingerprint of
/// the Office Server's leaf certificate and verifies TLS 1.2 / 1.3 handshake
/// signatures without relying on public CA chains or DNS SAN matching.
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
pub fn build_pinned_client_config(expected_fingerprint: &str) -> Result<ClientConfig, TlsError> {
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
        .map_err(|e| TlsError::Config(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

/// Build a [`reqwest::Client`] pinned to an Office Server's exact SHA-256 DER
/// certificate fingerprint, with redirects disabled
/// ([`reqwest::redirect::Policy::none()`]) so 307/308 responses can never
/// replay bearer tokens or PHI bodies to another endpoint.
pub fn build_pinned_reqwest_client(
    expected_fingerprint: &str,
    timeout: Option<Duration>,
) -> Result<reqwest::Client, TlsError> {
    let tls_cfg = build_pinned_client_config(expected_fingerprint)?;
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .tls_backend_preconfigured(tls_cfg);
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    builder
        .build()
        .map_err(|e| TlsError::ClientBuilder(e.to_string()))
}

/// An [`axum::serve::Listener`] that terminates TLS on top of a bound
/// [`TcpListener`] without head-of-line blocking: each incoming TCP connection
/// runs its TLS handshake concurrently (bounded by [`MAX_CONCURRENT_HANDSHAKES`]
/// and [`HANDSHAKE_TIMEOUT`]) before being handed to `axum::serve`.
///
/// Preserves `Addr = SocketAddr`. On Axum 0.8, pair with `.tap_io(|_| {})`
/// (from `axum::serve::ListenerExt`) when using
/// `into_make_service_with_connect_info::<SocketAddr>()`, because Axum's
/// blanket `Connected<IncomingStream<TapIo<L, F>>>` impl is required for
/// custom `Listener` types.
///
/// Owns `TcpListener` directly (no detached background accept task), so
/// dropping `TlsListener` closes the listening socket **synchronously** and
/// aborts any in-flight handshake tasks in its `JoinSet`, eliminating
/// `EADDRINUSE` races on fast Office Server restarts.
pub struct TlsListener {
    listener: TcpListener,
    local_addr: SocketAddr,
    acceptor: TlsAcceptor,
    handshakes: JoinSet<Option<(TlsStream<TcpStream>, SocketAddr)>>,
}

impl TlsListener {
    /// Wrap a pre-bound `TcpListener` with `acceptor` for use with `axum::serve`.
    pub fn new(listener: TcpListener, acceptor: TlsAcceptor) -> io::Result<Self> {
        let local_addr = listener.local_addr()?;
        Ok(Self {
            listener,
            local_addr,
            acceptor,
            handshakes: JoinSet::new(),
        })
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let can_accept = self.handshakes.len() < MAX_CONCURRENT_HANDSHAKES;
            let has_handshakes = !self.handshakes.is_empty();
            tokio::select! {
                Some(joined) = self.handshakes.join_next(), if has_handshakes => {
                    if let Ok(Some(pair)) = joined {
                        return pair;
                    }
                }
                accepted = self.listener.accept(), if can_accept => {
                    match accepted {
                        Ok((tcp, peer_addr)) => {
                            let _ = tcp.set_nodelay(true);
                            let acceptor = self.acceptor.clone();
                            self.handshakes.spawn(async move {
                                match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                                    Ok(Ok(tls_stream)) => Some((tls_stream, peer_addr)),
                                    Ok(Err(e)) => {
                                        debug!(
                                            peer = %peer_addr,
                                            error = %e,
                                            "sharing tls: inbound TLS handshake failed"
                                        );
                                        None
                                    }
                                    Err(_) => {
                                        debug!(
                                            peer = %peer_addr,
                                            "sharing tls: inbound TLS handshake timed out"
                                        );
                                        None
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            if is_connection_error(&e) {
                                continue;
                            }
                            debug!(error = %e, "sharing tls: transient TCP accept error");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            }
        }
    }

    #[inline]
    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local_addr)
    }
}

fn is_connection_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;

    #[test]
    fn load_or_generate_persists_deterministically_with_private_permissions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tls_dir = dir.path().join("tls");

        let first = TlsIdentity::load_or_generate(&tls_dir).expect("generate identity");
        assert!(first.fingerprint().starts_with(FINGERPRINT_PREFIX));
        assert_eq!(first.fingerprint().len(), FINGERPRINT_PREFIX.len() + 64);
        assert!(
            first
                .fingerprint()
                .strip_prefix(FINGERPRINT_PREFIX)
                .unwrap()
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );

        let key_path = tls_dir.join(KEY_FILENAME);
        let cert_path = tls_dir.join(CERT_FILENAME);
        assert!(key_path.is_file());
        assert!(cert_path.is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&tls_dir).unwrap().permissions().mode() & 0o777;
            let key_mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "TLS directory must be 0700");
            assert_eq!(key_mode, 0o600, "TLS private key must be 0600");
        }

        // Reloading from disk must yield the exact same certificate & fingerprint.
        let second = TlsIdentity::load_or_generate(&tls_dir).expect("reload identity");
        assert_eq!(first.fingerprint(), second.fingerprint());
        assert_eq!(first.cert_der(), second.cert_der());

        // Debug representation must never leak key material.
        let dbg = format!("{first:?}");
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains(first.fingerprint()));
    }

    #[test]
    fn parse_and_normalize_fingerprint_handles_case_and_rejects_malformed() {
        let id = TlsIdentity::generate_ephemeral().expect("ephemeral");
        let upper = id.fingerprint().to_ascii_uppercase();
        assert_eq!(
            normalize_fingerprint(&upper).expect("normalize uppercase"),
            id.fingerprint()
        );
        assert_eq!(
            normalize_fingerprint(&format!("  {}  ", id.fingerprint())).expect("trim"),
            id.fingerprint()
        );
        assert!(parse_fingerprint("md5:0000").is_err());
        assert!(parse_fingerprint("sha256:abcd").is_err());
        assert!(parse_fingerprint(&format!("sha256:{}", "z".repeat(64))).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn load_or_generate_rejects_symlinked_dir_and_key() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("tempdir");
        let real_dir = dir.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let sym_dir = dir.path().join("sym-tls");
        symlink(&real_dir, &sym_dir).unwrap();
        assert!(
            TlsIdentity::load_or_generate(&sym_dir).is_err(),
            "must refuse symlinked TLS directory"
        );

        let tls_dir = dir.path().join("tls-with-sym-key");
        std::fs::create_dir(&tls_dir).unwrap();
        let dummy = dir.path().join("dummy");
        std::fs::write(&dummy, b"not-a-key").unwrap();
        symlink(&dummy, tls_dir.join(KEY_FILENAME)).unwrap();
        assert!(
            TlsIdentity::load_or_generate(&tls_dir).is_err(),
            "must refuse symlinked private key file"
        );
    }

    #[tokio::test]
    async fn pinned_client_accepts_matching_cert_rejects_mismatch_and_refuses_redirects() {
        let server_id = TlsIdentity::generate_ephemeral().expect("server identity");
        let mitm_id = TlsIdentity::generate_ephemeral().expect("mitm identity");
        assert_ne!(server_id.fingerprint(), mitm_id.fingerprint());

        let acceptor = build_tls_acceptor(&server_id).expect("acceptor");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let tls_listener = TlsListener::new(listener, acceptor).expect("tls listener");

        let app = Router::new()
            .route("/ok", get(|| async { "secure-ok" }))
            .route(
                "/redir-307",
                get(|| async {
                    let mut resp = (StatusCode::TEMPORARY_REDIRECT, "").into_response();
                    resp.headers_mut().insert(
                        "location",
                        HeaderValue::from_static("https://evil.example/leak"),
                    );
                    resp
                }),
            )
            .route(
                "/redir-308",
                get(|| async {
                    let mut resp = (StatusCode::PERMANENT_REDIRECT, "").into_response();
                    resp.headers_mut().insert(
                        "location",
                        HeaderValue::from_static("https://evil.example/leak"),
                    );
                    resp
                }),
            );

        let server = tokio::spawn(async move {
            let _ = axum::serve(tls_listener, app).await;
        });

        // 1. Matching fingerprint succeeds (even uppercase hex) over raw IP.
        let pinned = build_pinned_reqwest_client(
            &server_id.fingerprint().to_ascii_uppercase(),
            Some(Duration::from_secs(5)),
        )
        .expect("build pinned client");
        let resp = pinned
            .get(format!("https://{addr}/ok"))
            .send()
            .await
            .expect("pinned HTTPS GET must succeed");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "secure-ok");

        // 2. Mismatched / MITM fingerprint MUST fail TLS verification.
        let wrong_pin =
            build_pinned_reqwest_client(mitm_id.fingerprint(), Some(Duration::from_secs(5)))
                .expect("build wrong-pin client");
        let err = wrong_pin
            .get(format!("https://{addr}/ok"))
            .send()
            .await
            .expect_err("mismatched fingerprint must be rejected");
        assert!(
            err.is_connect() || err.is_request(),
            "expected TLS handshake error, got: {err}"
        );

        // 3. Redirects (307 and 308) must NOT be followed (Policy::none()).
        for (path, expected_status) in [
            ("/redir-307", StatusCode::TEMPORARY_REDIRECT),
            ("/redir-308", StatusCode::PERMANENT_REDIRECT),
        ] {
            let r = pinned
                .get(format!("https://{addr}{path}"))
                .send()
                .await
                .expect("redirect response should return directly without following");
            assert_eq!(r.status(), expected_status);
        }

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn tls_listener_drops_tcp_listener_synchronously_for_immediate_rebind() {
        let server_id = TlsIdentity::generate_ephemeral().expect("server identity");
        let acceptor = build_tls_acceptor(&server_id).expect("acceptor");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let tls_listener = TlsListener::new(listener, acceptor.clone()).expect("tls listener");

        // Dropping TlsListener must close the underlying TcpListener
        // synchronously — no sleep or yield needed before re-binding the port.
        drop(tls_listener);
        let rebound = TcpListener::bind(addr)
            .await
            .expect("immediate re-bind after drop(TlsListener) must not hit EADDRINUSE");

        // Also verify fast stop -> rebind when running under axum::serve.
        let tls_listener = TlsListener::new(rebound, acceptor).expect("tls listener 2");
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let app = Router::new().route("/ping", get(|| async { "pong" }));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(tls_listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });

        let pinned =
            build_pinned_reqwest_client(server_id.fingerprint(), Some(Duration::from_secs(5)))
                .expect("pinned client");
        let resp = pinned
            .get(format!("https://{addr}/ping"))
            .send()
            .await
            .expect("GET /ping");
        assert_eq!(resp.status(), StatusCode::OK);
        drop(pinned);

        let _ = tx.send(());
        handle.await.expect("graceful shutdown joined");

        // Port must be immediately re-bindable once the serve task completes.
        let rebound_again = TcpListener::bind(addr)
            .await
            .expect("immediate re-bind after graceful shutdown must not hit EADDRINUSE");
        drop(rebound_again);
    }

    #[test]
    fn from_pem_bytes_preserves_private_key_der_variant() {
        // Generate a PKCS#8 ECDSA P-256 identity and verify PKCS#8 round-trip,
        // then unwrap the inner SEC1 ECPrivateKey OCTET STRING from PKCS#8 and
        // verify SEC1 (`BEGIN EC PRIVATE KEY`) is preserved and accepted by rustls.
        let (identity, cert_pem, pkcs8_pem) = TlsIdentity::generate_with_pem().expect("generate");
        let loaded_pkcs8 =
            TlsIdentity::from_pem_bytes(cert_pem.as_bytes(), pkcs8_pem.as_bytes()).expect("pkcs8");
        assert_eq!(loaded_pkcs8.key_kind, PrivateKeyKind::Pkcs8);
        assert!(build_tls_acceptor(&loaded_pkcs8).is_ok());

        // Minimal ASN.1 DER extractor for the OCTET STRING (tag 0x04) holding
        // the SEC1 ECPrivateKey inside PKCS#8 PrivateKeyInfo:
        // SEQUENCE { INTEGER(0), SEQUENCE(algId), OCTET STRING(sec1) }
        fn read_der_len(buf: &[u8]) -> (usize, usize) {
            if buf[0] & 0x80 == 0 {
                (buf[0] as usize, 1)
            } else {
                let n = (buf[0] & 0x7f) as usize;
                let mut len = 0usize;
                for &b in &buf[1..=n] {
                    len = (len << 8) | (b as usize);
                }
                (len, 1 + n)
            }
        }
        let der = &identity.key_der;
        assert_eq!(der[0], 0x30, "outer SEQUENCE");
        let (_, outer_hdr) = read_der_len(&der[1..]);
        let mut pos = 1 + outer_hdr;
        // Skip version INTEGER
        assert_eq!(der[pos], 0x02);
        let (vlen, vhdr) = read_der_len(&der[pos + 1..]);
        pos += 1 + vhdr + vlen;
        // Skip algorithmIdentifier SEQUENCE
        assert_eq!(der[pos], 0x30);
        let (alen, ahdr) = read_der_len(&der[pos + 1..]);
        pos += 1 + ahdr + alen;
        // Read privateKey OCTET STRING (SEC1 DER)
        assert_eq!(der[pos], 0x04);
        let (slen, shdr) = read_der_len(&der[pos + 1..]);
        let sec1_der = &der[pos + 1 + shdr..pos + 1 + shdr + slen];

        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(sec1_der);
        let sec1_pem =
            format!("-----BEGIN EC PRIVATE KEY-----\n{b64}\n-----END EC PRIVATE KEY-----\n");

        let loaded_sec1 =
            TlsIdentity::from_pem_bytes(cert_pem.as_bytes(), sec1_pem.as_bytes()).expect("sec1");
        assert_eq!(
            loaded_sec1.key_kind,
            PrivateKeyKind::Sec1,
            "SEC1 private key variant must be preserved"
        );
        assert_eq!(loaded_sec1.fingerprint(), identity.fingerprint());
        assert!(
            build_tls_acceptor(&loaded_sec1).is_ok(),
            "rustls must accept preserved SEC1 PrivateKeyDer"
        );
    }
}
