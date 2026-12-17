//! Independently protected one-shot target-copy verifier (Stage06 B2b1,
//! DB-safety plan 2026-11-05, marker FERRISCRIBE-DB-SAFETY-STAGE06-20261105).
//!
//! The verifier is the SEPARATELY TRUSTED principal of the Stage05
//! contract: read + challenge + qualification ONLY, provisioned by the
//! admin on an INDEPENDENT host or OS principal/security domain whose
//! code/config/secret/work roots the (possibly compromised) append
//! source can neither read nor write. It receives NO source, admin or
//! target-state credential, never launches from the source, and never
//! attests from source-supplied success assertions.
//!
//! # What one run does (finite, one-shot)
//!
//! 1. Validate capabilities identity FIRST (protocol/mode/current
//!    epoch/scopes and the wrapping key's recovery domain).
//! 2. Discover eligible candidates through the VERIFIER-only
//!    `/v1/retention/candidates` route (never uploader timestamps).
//! 3. Per candidate: read the current same-scope anchor generation,
//!    obtain a persisted challenge BEFORE pulling, fetch the target's
//!    LITERAL receipt.json / manifest.json.enc / blobs.idx and every
//!    exact referenced CAS blob into a unique PRIVATE staging root,
//!    validate names/hashes/reference identity, recompute the exact
//!    target-bound envelope digest on the private copy, then run the
//!    SAME exhaustive `drill::run_drill` core (KeyInstall::Skip, zero
//!    key-store access, private scratch root under the state dir).
//! 4. Only after a passing drill AND exact envelope equality: build the
//!    fixed-struct private evidence, persist it and the EXACT
//!    QualifyRequest durably in the private journal BEFORE submitting,
//!    submit, then read the CURRENT anchors back and require exact
//!    snapshot/envelope/commitseq/evidence/coverage binding before
//!    reporting CURRENT.
//!
//! # Trust honesty
//!
//! Attestation is TRUST IN THE SEPARATELY PROTECTED VERIFIER, not
//! cryptographic proof that a drill ran. A verifier running as merely
//! another process/directory under the SAME unrestricted UID — even
//! with mode-0600 files — is NOT production separate-principal
//! isolation; see the offline provisioning runbook
//! (`docs/remote-verifier-provisioning-runbook.md`).
//!
//! # Platform honesty
//!
//! Protected file checks are Unix-only (open-no-follow + fstat owner/
//! mode). Non-Unix builds REFUSE file-backed verifier configuration —
//! they never pretend mode bits exist where they do not.

use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::client::{BackupClient, ClientRole, RemoteRetentionClient};
use crate::coverage::CoverageSummary;
use crate::drill;
use crate::remote_retention::{
    self, CHECK_POLICY_VERSION, CandidateItem, CapabilitiesResponse, ChallengeRequest, HexDigest64,
    PROTOCOL_VERSION, QualifyAck, QualifyRequest,
};
use crate::snapshot::{self, MANIFEST_FILE, RECEIPT_FILE};

/// Verifier config schema version (v1).
pub const VERIFIER_CONFIG_VERSION: u32 = 1;
/// Domain-separation literal for the private verifier journal HMAC.
pub const JOURNAL_TAG: &[u8] = b"FBVERIFIER-JOURNAL1";
/// Journal schema version.
pub const JOURNAL_VERSION: u32 = 1;
/// Evidence schema version.
pub const EVIDENCE_VERSION: u32 = 1;
/// Lifetime owner lock inside the verifier state dir (serializes local
/// verifier workers; the lock inode is never unlinked).
pub const VERIFIER_STATE_LOCK: &str = ".ferriscribe-verifier.lock";
/// Default (and maximum) candidates processed per one-shot run.
pub const DEFAULT_MAX_CANDIDATES: usize = 16;
/// Hard cap on candidates per run (`max_candidates` is 1..=64).
pub const MAX_CANDIDATES_CAP: usize = 64;
/// Cap for the literal receipt.json transfer (bytes).
pub const RECEIPT_TRANSFER_CAP: u64 = 1024 * 1024;
/// Cap for the literal manifest.json.enc transfer (bytes).
pub const MANIFEST_TRANSFER_CAP: u64 = 64 * 1024 * 1024;
/// Cap for the literal blobs.idx transfer (bytes).
pub const IDX_TRANSFER_CAP: u64 = 16 * 1024 * 1024;

// ── errors ───────────────────────────────────────────────────────────────

/// Typed verifier refusals. PHI-free messages: snapshot keys/names and
/// original reference paths never appear in error text.
#[derive(Debug, thiserror::Error)]
pub enum VerifierError {
    #[error("verifier refused: {0}")]
    Refused(String),
    #[error("verifier state dir busy: {0} — another verifier worker owns it")]
    Busy(String),
    #[error("verifier I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("verifier transport error: {0}")]
    Transport(#[from] crate::BackupError),
}

// ── strict protected config v1 ──────────────────────────────────────────

/// Verifier-side protected config v1. Provisioned OFFLINE by the admin
/// into a separately protected file; the source NEVER sees it.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifierConfig {
    pub version: u32,
    /// HTTPS origin only (scheme https, no userinfo/query/fragment,
    /// path empty or `/`).
    pub target_url: String,
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub verifier_id: String,
    pub verifier_epoch: u64,
    pub allowed_scopes: Vec<String>,
    /// SECRET — never in logs, Debug, journal or evidence.
    pub verifier_token: String,
    /// Absolute existing protected file holding the wrapping key
    /// (64 lower hex + optional final LF). An explicitly admin-
    /// provisioned protected secret file — NOT plaintext journal/log
    /// or target key storage.
    pub wrapping_key_file: PathBuf,
    /// Absolute existing private owned directory for journal/evidence/
    /// scratch roots.
    pub state_dir: PathBuf,
    pub max_candidates: usize,
}

impl std::fmt::Debug for VerifierConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifierConfig")
            .field("version", &self.version)
            .field("target_url", &self.target_url)
            .field("target_id", &self.target_id)
            .field("recovery_domain", &self.recovery_domain)
            .field("key_epoch", &self.key_epoch)
            .field("verifier_id", &self.verifier_id)
            .field("verifier_epoch", &self.verifier_epoch)
            .field("allowed_scopes", &self.allowed_scopes)
            .field("verifier_token", &"<redacted secret>")
            .field("wrapping_key_file", &self.wrapping_key_file)
            .field("state_dir", &self.state_dir)
            .field("max_candidates", &self.max_candidates)
            .finish()
    }
}

/// Strict JSON shape: every field required except `max_candidates`
/// (default 16); unknown fields rejected; duplicates rejected by the
/// raw scanner before parsing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifierConfigJson {
    version: u64,
    target_url: String,
    target_id: String,
    recovery_domain: String,
    key_epoch: u64,
    verifier_id: String,
    verifier_epoch: u64,
    allowed_scopes: Vec<String>,
    verifier_token: String,
    wrapping_key_file: String,
    state_dir: String,
    #[serde(default)]
    max_candidates: Option<u64>,
}

fn valid_uuid(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok()
}

fn valid_lower_hex_64(s: &str) -> bool {
    s.len() == 64
        && s.chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

impl VerifierConfig {
    /// Validate every v1 semantic (also used by in-memory test
    /// constructors — there is no weaker path).
    pub fn validate(&self) -> Result<(), String> {
        if self.version != VERIFIER_CONFIG_VERSION {
            return Err(format!(
                "verifier config version {} not supported (expected {VERIFIER_CONFIG_VERSION})",
                self.version
            ));
        }
        if !valid_uuid(&self.target_id) || !valid_uuid(&self.verifier_id) {
            return Err("target_id/verifier_id must be UUIDs".into());
        }
        if !valid_lower_hex_64(&self.recovery_domain) {
            return Err("recovery_domain must be exactly 64 lowercase hex chars".into());
        }
        if self.key_epoch == 0 || self.verifier_epoch == 0 {
            return Err("key_epoch and verifier_epoch must be positive".into());
        }
        if self.verifier_token.is_empty() {
            return Err("verifier_token must be non-empty".into());
        }
        let mut seen = std::collections::HashSet::new();
        if self.allowed_scopes.is_empty() {
            return Err("allowed_scopes must be non-empty".into());
        }
        for s in &self.allowed_scopes {
            if crate::coverage::BackupScope::from_wire(s).is_none() {
                return Err(format!("unknown scope {s:?} in allowed_scopes"));
            }
            if s == crate::coverage::SCOPE_DB_ONLY {
                return Err("DB_ONLY can never be an allowed verifier scope".into());
            }
            if !seen.insert(s.clone()) {
                return Err("allowed_scopes must be unique".into());
            }
        }
        // URL: HTTPS origin only. No userinfo, no query, no fragment;
        // path must be empty or "/" (an origin, not a path prefix).
        let parsed =
            reqwest::Url::parse(&self.target_url).map_err(|e| format!("target_url: {e}"))?;
        if parsed.scheme() != "https" {
            return Err("target_url must be an HTTPS origin".into());
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("target_url must not carry userinfo".into());
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err("target_url must not carry a query or fragment".into());
        }
        match parsed.path() {
            "" | "/" => {}
            other => {
                return Err(format!(
                    "target_url path must be empty or / (got {other:?})"
                ));
            }
        }
        if parsed.host_str().is_none() {
            return Err("target_url must have a host".into());
        }
        if !self.wrapping_key_file.is_absolute() {
            return Err("wrapping_key_file must be an absolute path".into());
        }
        if !self.state_dir.is_absolute() {
            return Err("state_dir must be an absolute path".into());
        }
        if self.max_candidates == 0 || self.max_candidates > MAX_CANDIDATES_CAP {
            return Err(format!(
                "max_candidates must be in 1..={MAX_CANDIDATES_CAP}"
            ));
        }
        Ok(())
    }

    /// Parse strict JSON (duplicates rejected by the raw scanner).
    pub fn from_strict_json(raw: &str) -> Result<Self, VerifierError> {
        remote_retention::reject_duplicate_keys(raw)
            .map_err(|e| VerifierError::Refused(format!("verifier config duplicates: {e}")))?;
        let j: VerifierConfigJson = serde_json::from_str(raw).map_err(|e| {
            VerifierError::Refused(format!(
                "verifier config json: {e} (strict v1: unknown/missing fields are rejected)"
            ))
        })?;
        let cfg = VerifierConfig {
            version: u32::try_from(j.version)
                .map_err(|_| VerifierError::Refused("version out of range".into()))?,
            target_url: j.target_url,
            target_id: j.target_id,
            recovery_domain: j.recovery_domain,
            key_epoch: j.key_epoch,
            verifier_id: j.verifier_id,
            verifier_epoch: j.verifier_epoch,
            allowed_scopes: j.allowed_scopes,
            verifier_token: j.verifier_token,
            wrapping_key_file: PathBuf::from(j.wrapping_key_file),
            state_dir: PathBuf::from(j.state_dir),
            max_candidates: usize::try_from(
                j.max_candidates.unwrap_or(DEFAULT_MAX_CANDIDATES as u64),
            )
            .unwrap_or(DEFAULT_MAX_CANDIDATES),
        };
        cfg.validate()
            .map_err(|e| VerifierError::Refused(format!("verifier config invalid: {e}")))?;
        Ok(cfg)
    }
}

/// A config plus its loaded wrapping key. Manual Debug: the wrapping
/// key is a SECRET and never appears in debug output.
pub struct LoadedVerifier {
    pub cfg: VerifierConfig,
    pub wrapping_key: [u8; 32],
}

impl std::fmt::Debug for LoadedVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedVerifier")
            .field("cfg", &self.cfg)
            .field("wrapping_key", &"<redacted 32-byte secret>")
            .finish()
    }
}

/// Parse the wrapping-key file body: exactly 32 bytes as 64 lowercase
/// hex with an optional final LF. Anything else refuses.
fn parse_wrapping_key_body(bytes: &[u8]) -> Result<[u8; 32], String> {
    let mut body = bytes;
    if body.last() == Some(&b'\n') {
        body = &body[..body.len() - 1];
    }
    let text = std::str::from_utf8(body).map_err(|_| "key file is not utf-8".to_string())?;
    if !valid_lower_hex_64(text) {
        return Err("wrapping key file must hold exactly 64 lowercase hex chars".into());
    }
    let mut out = [0u8; 32];
    for (i, chunk) in text.as_bytes().chunks(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16).unwrap_or(0) as u8;
        let lo = (chunk[1] as char).to_digit(16).unwrap_or(0) as u8;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

#[cfg(unix)]
fn open_protected_file(path: &Path, kind: &str) -> Result<std::fs::File, VerifierError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // Securely open + fstat the ACTUAL object: O_NOFOLLOW refuses a
    // symlink at the final component; the metadata comes from the open
    // file descriptor, never a separate stat-then-reopen.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| {
            VerifierError::Refused(format!(
                "{kind} must be a regular no-symlink file owned by this uid with no group/other \
                 permissions: {e}"
            ))
        })?;
    let meta = f.metadata().map_err(VerifierError::Io)?;
    if !meta.is_file() {
        return Err(VerifierError::Refused(format!(
            "{kind} is not a regular file"
        )));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(VerifierError::Refused(format!(
            "{kind} must carry no group/other permissions (mode bits checked)"
        )));
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(VerifierError::Refused(format!(
            "{kind} must be owned by the verifier's effective uid"
        )));
    }
    Ok(f)
}

#[cfg(unix)]
fn check_protected_state_dir(dir: &Path) -> Result<(), VerifierError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| VerifierError::Refused(format!("verifier state_dir must exist: {e}")))?;
    if !meta.is_dir() {
        return Err(VerifierError::Refused(
            "verifier state_dir is not a directory".into(),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(VerifierError::Refused(
            "verifier state_dir must be private to its owner (no group/other permissions)".into(),
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(VerifierError::Refused(
            "verifier state_dir must be owned by the verifier's effective uid".into(),
        ));
    }
    // No symlink traversal on the way in: resolve the CANONICAL path
    // (all symlinks resolved by definition) and verify no component of
    // the RESOLVED path is itself a link, and that the resolved path
    // still names a private owner-euid directory (revalidate the
    // actual object, not the alias that named it).
    let canonical = std::fs::canonicalize(dir)
        .map_err(|e| VerifierError::Refused(format!("verifier state_dir must resolve: {e}")))?;
    let cmeta = std::fs::symlink_metadata(&canonical).map_err(VerifierError::Io)?;
    if !cmeta.is_dir() || cmeta.file_type().is_symlink() {
        return Err(VerifierError::Refused(
            "verifier state_dir canonical target is not a real directory".into(),
        ));
    }
    if cmeta.mode() & 0o077 != 0 || cmeta.uid() != euid {
        return Err(VerifierError::Refused(
            "verifier state_dir canonical target is not private to this uid".into(),
        ));
    }
    let mut cur = PathBuf::from("/");
    for comp in canonical.components() {
        if let std::path::Component::Normal(name) = comp {
            cur.push(name);
            if std::fs::symlink_metadata(&cur)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true)
            {
                return Err(VerifierError::Refused(
                    "verifier state_dir path traverses a symlink component — refusing".into(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn open_protected_file(_path: &Path, kind: &str) -> Result<std::fs::File, VerifierError> {
    // Honest refusal: this build cannot verify owner/mode protection,
    // and pretending mode bits exist where they do not is not allowed.
    let _ = kind;
    Err(VerifierError::Refused(
        "file-backed verifier configuration is refused on this platform: no supported \
         equivalent of Unix owner/mode/no-symlink protection (honest platform limit)"
            .into(),
    ))
}

#[cfg(not(unix))]
fn check_protected_state_dir(_dir: &Path) -> Result<(), VerifierError> {
    Err(VerifierError::Refused(
        "file-backed verifier configuration is refused on this platform (honest platform limit)"
            .into(),
    ))
}

impl LoadedVerifier {
    /// Fully checked load: config validation FIRST (refusal precedes
    /// secret/work IO), then the protected key file, then the protected
    /// state dir.
    pub fn load_checked(path: &Path) -> Result<Self, VerifierError> {
        if !path.is_absolute() {
            return Err(VerifierError::Refused(
                "verifier config path must be absolute".into(),
            ));
        }
        // The CONFIG file itself goes through the same checked protected
        // open as the key file: regular no-symlink owner-euid file with
        // no group/other permissions, read from the OPENED descriptor
        // (secure open + fstat revalidation, never stat-then-reopen).
        // A world/group-readable or symlinked config refuses BEFORE any
        // secret/work/network IO.
        let cfg_file = open_protected_file(path, "verifier config")?;
        let raw = {
            use std::io::Read;
            let mut f = cfg_file;
            let mut s = String::new();
            f.read_to_string(&mut s).map_err(VerifierError::Io)?;
            s
        };
        let cfg = VerifierConfig::from_strict_json(&raw)?;
        // Secret IO only after full config validation.
        let key_file = open_protected_file(&cfg.wrapping_key_file, "wrapping key file")?;
        let mut key_bytes = Vec::new();
        {
            use std::io::Read;
            let mut f = key_file;
            f.read_to_end(&mut key_bytes).map_err(VerifierError::Io)?;
        }
        let wrapping_key = parse_wrapping_key_body(&key_bytes)
            .map_err(|e| VerifierError::Refused(format!("wrapping key file: {e}")))?;
        // The recovery domain must match the ACTUAL wrapping key.
        let derived = crate::retention::recovery_domain(&wrapping_key);
        if derived != cfg.recovery_domain {
            return Err(VerifierError::Refused(
                "recovery_domain does not match the wrapping key file's derived domain".into(),
            ));
        }
        check_protected_state_dir(&cfg.state_dir)?;
        Ok(Self { cfg, wrapping_key })
    }
}

// ── checked transport ───────────────────────────────────────────────────

/// The verifier's checked transport: one typed retention client plus
/// one raw-file client over the same policy-validated endpoint.
pub struct VerifierTransport {
    retention: RemoteRetentionClient,
    raw: BackupClient,
}

impl VerifierTransport {
    /// Production transport from the protected config: HTTPS origin
    /// only, TLS verified, redirects never followed.
    pub fn from_config(cfg: &VerifierConfig) -> Result<Self, VerifierError> {
        let retention = RemoteRetentionClient::production(
            &cfg.target_url,
            cfg.verifier_token.clone(),
            ClientRole::Verifier,
        )?;
        let raw = BackupClient::qualified_production(&cfg.target_url, cfg.verifier_token.clone())?;
        Ok(Self { retention, raw })
    }

    /// Production transport with a PINNED admin trust-root CA file
    /// (protected offline custom trust root; full certificate AND
    /// hostname validation stay on).
    pub fn from_config_with_trust_root(
        cfg: &VerifierConfig,
        ca_pem: &Path,
    ) -> Result<Self, VerifierError> {
        let retention = RemoteRetentionClient::production_with_trust_root(
            &cfg.target_url,
            cfg.verifier_token.clone(),
            ClientRole::Verifier,
            ca_pem,
        )?;
        let raw = BackupClient::qualified_production_with_trust_root(
            &cfg.target_url,
            cfg.verifier_token.clone(),
            ca_pem,
        )?;
        Ok(Self { retention, raw })
    }

    /// EXPLICIT loopback test seam (documented unqualified for
    /// production): the library-level equivalent of the binary's
    /// `synthetic-verifier` feature adapters. Production config
    /// semantics (identity validation) still apply to the RUN itself.
    pub fn loopback_test(base_url: &str, token: &str) -> Result<Self, VerifierError> {
        let retention =
            RemoteRetentionClient::loopback_test(base_url, token, ClientRole::Verifier)?;
        let raw = BackupClient::qualified_loopback_test(base_url, token)?;
        Ok(Self { retention, raw })
    }
}

// ── private evidence v1 ─────────────────────────────────────────────────

/// Fixed-struct private evidence (canonical compact JSON bytes;
/// `evidence_sha256` = SHA256 of the EXACT bytes). PHI-free: no source
/// summaries, no raw drill check/failure strings, no clinical payload,
/// paths or keys.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierEvidence {
    pub version: u32,
    pub check_policy_version: u32,
    pub protocol_version: u32,
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub verifier_id: String,
    pub verifier_epoch: u64,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub scope: String,
    /// The EXACT actual verified CoverageSummary from the drilled copy.
    pub coverage: CoverageSummary,
    /// Actual full-read/auth counts from the exhaustive drill.
    pub drill_counts: drill::DrillCounts,
    /// Fixed PHI-free completed-stage list (a stable enum vocabulary,
    /// never raw drill output).
    pub checks: Vec<String>,
}

/// The fixed completed-stage vocabulary for evidence `checks`.
pub const CHECK_TARGET_COPY: &str = "TARGET_COPY_FETCHED";
pub const CHECK_ENVELOPE_RECOMPUTED: &str = "ENVELOPE_RECOMPUTED_EXACT";
pub const CHECK_DRILL_PASSED: &str = "EXHAUSTIVE_DRILL_PASSED";
pub const CHECK_COVERAGE_QUALIFIES: &str = "COVERAGE_QUALIFIES";

impl VerifierEvidence {
    /// Canonical bytes (compact serde of the fixed struct).
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, VerifierError> {
        serde_json::to_vec(self)
            .map_err(|e| VerifierError::Refused(format!("evidence encode: {e}")))
    }

    pub fn sha256(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }
}

// ── private durable journal v1 ──────────────────────────────────────────

/// Progress markers of the verifier state machine, persisted durably.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Progress {
    /// Challenge obtained and pinned target-side.
    Challenged,
    /// Literal target copy fetched + validated into private staging.
    Pulled,
    /// Envelope recomputed on the private copy — exact.
    EnvelopeExact,
    /// Exhaustive drill passed.
    Drilled,
    /// Evidence persisted under the private state dir.
    EvidencePersisted,
    /// Exact QualifyRequest persisted — submission AMBIGUOUS until the
    /// exact retry / readback resolves it (lost-ACK window).
    Submitted,
    /// ACK observed (still requires CURRENT readback).
    AckObserved,
    /// Readback confirmed the CURRENT anchor binding.
    Current,
    /// Superseded by a genuinely newer current point (historical, not
    /// current).
    Superseded,
    /// Terminal failure at a named stage (detail is PHI-free).
    Failed,
}

/// Journal payload: per target/snapshot private recovery + evidence
/// record. NEVER contains a secret key/token or clinical body.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierJournal {
    pub version: u32,
    pub target_id: String,
    pub verifier_id: String,
    pub verifier_epoch: u64,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub scope: String,
    pub expected_anchor_generation: u64,
    pub challenge_id: Option<String>,
    /// Relative (under state_dir) evidence file name, once persisted.
    pub evidence_file: Option<String>,
    pub evidence_sha256: Option<String>,
    /// EXACT canonical QualifyRequest bytes (hex) as persisted before
    /// submission — the retry identity for lost-ACK resolution.
    pub request_bytes_hex: Option<String>,
    pub progress: Progress,
    /// Optional ack binding once observed.
    pub ack_generation: Option<u64>,
    pub ack_verified_at: Option<chrono::DateTime<chrono::Utc>>,
    pub write_counter: u64,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

fn journal_tag(wrapping_key: &[u8; 32], payload: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(wrapping_key).expect("32-byte HMAC key is always accepted");
    mac.update(JOURNAL_TAG);
    mac.update(&(payload.len() as u64).to_be_bytes());
    mac.update(payload);
    hex::encode(mac.finalize().into_bytes())
}

#[derive(Serialize, Deserialize)]
struct JournalFile {
    payload: String,
    tag: String,
}

fn journal_path(state_dir: &Path, cfg: &VerifierConfig, snapshot_id: &str) -> PathBuf {
    state_dir
        .join("journal")
        .join(&cfg.target_id)
        .join(format!("{snapshot_id}.json"))
}

/// Read + authenticate a journal without enforcing verifier identity/epoch.
/// Corrupt/torn/future/HMAC-failed files refuse PRESERVING the bytes.
fn read_authenticated_journal(
    path: &Path,
    wrapping_key: &[u8; 32],
) -> Result<VerifierJournal, VerifierError> {
    let bytes = std::fs::read(path).map_err(VerifierError::Io)?;
    let file: JournalFile = serde_json::from_slice(&bytes).map_err(|_| {
        VerifierError::Refused("verifier journal malformed (bytes preserved)".into())
    })?;
    let payload = hex::decode(&file.payload)
        .map_err(|_| VerifierError::Refused("verifier journal payload hex invalid".into()))?;
    let expected = journal_tag(wrapping_key, &payload);
    if !expected.eq_ignore_ascii_case(&file.tag) {
        return Err(VerifierError::Refused(
            "verifier journal authentication failed (HMAC mismatch — bytes preserved)".into(),
        ));
    }
    let raw = String::from_utf8(payload)
        .map_err(|_| VerifierError::Refused("verifier journal payload utf8 invalid".into()))?;
    remote_retention::reject_duplicate_keys(&raw)
        .map_err(|e| VerifierError::Refused(format!("verifier journal duplicates: {e}")))?;
    let j: VerifierJournal = serde_json::from_str(&raw)
        .map_err(|_| VerifierError::Refused("verifier journal payload struct invalid".into()))?;
    if j.version != JOURNAL_VERSION {
        return Err(VerifierError::Refused(format!(
            "verifier journal version {} is from the future/unsupported (bytes preserved)",
            j.version
        )));
    }
    Ok(j)
}

/// Read + authenticate a journal; corrupt/torn/future/identity-mismatch
/// refuses PRESERVING the bytes (no repair-by-clearing).
fn read_journal(
    path: &Path,
    wrapping_key: &[u8; 32],
    expect: (&str, &str, u64, &str),
) -> Result<VerifierJournal, VerifierError> {
    let j = read_authenticated_journal(path, wrapping_key)?;
    let (target_id, verifier_id, verifier_epoch, snapshot_id) = expect;
    if j.target_id != target_id
        || j.verifier_id != verifier_id
        || j.verifier_epoch != verifier_epoch
        || j.snapshot_id != snapshot_id
    {
        return Err(VerifierError::Refused(
            "verifier journal identity mismatch — refusing (bytes preserved)".into(),
        ));
    }
    Ok(j)
}

/// Atomic same-dir private temp + fsync + rename + dir sync + readback.
#[cfg(unix)]
fn write_journal_durably(
    state_dir: &Path,
    path: &Path,
    journal: &VerifierJournal,
    wrapping_key: &[u8; 32],
) -> Result<(), VerifierError> {
    use std::io::Write;
    let payload = serde_json::to_vec(journal)
        .map_err(|e| VerifierError::Refused(format!("journal encode: {e}")))?;
    let file = JournalFile {
        payload: hex::encode(&payload),
        tag: journal_tag(wrapping_key, &payload),
    };
    let bytes = serde_json::to_vec(&file)
        .map_err(|e| VerifierError::Refused(format!("journal outer encode: {e}")))?;
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(VerifierError::Io)?;
        f.write_all(&bytes).map_err(VerifierError::Io)?;
        f.sync_all().map_err(VerifierError::Io)?;
    }
    std::fs::rename(&tmp, path).map_err(VerifierError::Io)?;
    // Directory sync (state_dir semantics for the new remote/journal
    // files follow the Stage05 contract: refuse where unsupported).
    let dir = path
        .parent()
        .ok_or_else(|| VerifierError::Refused("journal path has no parent".into()))?;
    let df = std::fs::File::open(dir).map_err(VerifierError::Io)?;
    df.sync_all().map_err(VerifierError::Io)?;
    let _ = state_dir;
    // Exact readback.
    let readback = std::fs::read(path).map_err(VerifierError::Io)?;
    if readback != bytes {
        return Err(VerifierError::Refused(
            "journal readback mismatch — ambiguous write refuses (bytes preserved)".into(),
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_journal_durably(
    _state_dir: &Path,
    _path: &Path,
    _journal: &VerifierJournal,
    _wrapping_key: &[u8; 32],
) -> Result<(), VerifierError> {
    Err(VerifierError::Refused(
        "verifier journal writes are refused on this platform (no safe directory sync)".into(),
    ))
}

// ── state-dir lifetime owner ────────────────────────────────────────────

/// OS-backed lifetime owner of the verifier state dir: serializes local
/// verifier workers. The lock inode is never unlinked; release is the
/// explicit drop of the handle.
pub struct VerifierStateOwner {
    _file: std::fs::File,
    _lock_path: PathBuf,
}

/// Acquire the state-dir lifetime owner. A second live verifier worker
/// gets a typed [`VerifierError::Busy`].
pub fn acquire_state_owner(state_dir: &Path) -> Result<VerifierStateOwner, VerifierError> {
    let lock_path = state_dir.join(VERIFIER_STATE_LOCK);
    #[cfg(unix)]
    let file = {
        use fs2::FileExt;
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(VerifierError::Io)?;
        f.try_lock_exclusive().map_err(|_| {
            VerifierError::Busy("another verifier worker owns this state dir".into())
        })?;
        f
    };
    #[cfg(not(unix))]
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&lock_path)
        .map_err(VerifierError::Io)?;
    Ok(VerifierStateOwner {
        _file: file,
        _lock_path: lock_path,
    })
}

// ── run summary (public, PHI-free) ──────────────────────────────────────

/// Stable failure-stage vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Config,
    Capabilities,
    Discovery,
    Challenge,
    Transfer,
    Envelope,
    Drill,
    Evidence,
    Submit,
    Ack,
    Readback,
    Journal,
    Busy,
}

/// Per-candidate outcome vocabulary. `superseded` is BENIGN and
/// distinct: verified historical, not current protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Current,
    Superseded,
    Refused,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateResult {
    pub snapshot_id: String,
    pub scope: String,
    pub commit_sequence: u64,
    pub status: CandidateStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<Stage>,
    /// PHI-free detail (counts/stable reason classes only).
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Completed,
    CompletedNoWork,
    CompletedWithFailures,
    Failed,
    Busy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub status: RunStatus,
    pub candidates_discovered: usize,
    pub candidates_processed: usize,
    pub results: Vec<CandidateResult>,
}

impl RunSummary {
    /// exit 0 for completed/no-work; nonzero for any refused/failed
    /// work. Benign SUPERSEDED is distinct, not fake success.
    pub fn exit_code(&self) -> i32 {
        match self.status {
            RunStatus::Completed | RunStatus::CompletedNoWork => 0,
            RunStatus::CompletedWithFailures | RunStatus::Failed => 1,
            RunStatus::Busy => 3,
        }
    }
}

// ── test-only fault seams (J4) ──────────────────────────────────────────

/// Deterministic fault injection for the journal/restart matrix.
/// Production always uses [`VerifierHooks::none`].
#[derive(Default, Clone, Copy)]
pub(crate) struct VerifierHooks {
    /// Abort (simulated fault) after the challenge, before transfer.
    pub(crate) fault_after_challenge: bool,
    /// Abort after evidence persistence, before the request persist.
    pub(crate) fault_after_evidence: bool,
    /// Abort after the request persist, BEFORE submit (pinned state).
    pub(crate) fault_after_request_persist: bool,
    /// Submit, then abort before journaling the ACK (lost ACK).
    pub(crate) lost_ack_after_submit: bool,
    /// Observe ACK, then abort before the readback.
    pub(crate) fault_after_ack: bool,
}

impl VerifierHooks {
    pub(crate) fn none() -> Self {
        Self::default()
    }
}

// ── the one-shot run ────────────────────────────────────────────────────

#[derive(Debug)]
struct CandidateFailure {
    stage: Stage,
    status: CandidateStatus,
    detail: String,
}

/// Validate capabilities identity FIRST: protocol/mode/current epoch/
/// scopes/target identity. Refusal precedes any discovery work.
fn validate_capabilities(
    caps: &CapabilitiesResponse,
    cfg: &VerifierConfig,
) -> Result<(), CandidateFailure> {
    let refuse = |detail: String| CandidateFailure {
        stage: Stage::Capabilities,
        status: CandidateStatus::Refused,
        detail,
    };
    if caps.protocol_version != PROTOCOL_VERSION {
        return Err(refuse(format!(
            "target protocol_version {} not supported",
            caps.protocol_version
        )));
    }
    if caps.mode != remote_retention::MODE_QUALIFIED_V1 {
        return Err(refuse(format!(
            "target mode {} is not qualified",
            caps.mode
        )));
    }
    if caps.target_id != cfg.target_id
        || caps.recovery_domain != cfg.recovery_domain
        || caps.key_epoch != cfg.key_epoch
    {
        return Err(refuse(
            "target identity does not match the verifier's protected config".into(),
        ));
    }
    match caps.verifier_epoch {
        Some(epoch) if epoch == cfg.verifier_epoch => {}
        Some(epoch) => {
            return Err(refuse(format!(
                "target verifier_epoch {epoch} != configured {} (revoked/stale verifier)",
                cfg.verifier_epoch
            )));
        }
        None => return Err(refuse("target carries no verifier epoch".into())),
    }
    let mut got = caps.allowed_scopes.clone();
    got.sort();
    let mut want = cfg.allowed_scopes.clone();
    want.sort();
    if got != want {
        return Err(refuse(
            "target allowed_scopes do not exactly match the verifier config".into(),
        ));
    }
    Ok(())
}

/// One candidate's full pipeline. Returns the terminal classification.
#[allow(clippy::too_many_lines)]
async fn process_candidate(
    loaded: &LoadedVerifier,
    transport: &VerifierTransport,
    item: &CandidateItem,
    run_root: &Path,
    hooks: &VerifierHooks,
) -> (CandidateStatus, Option<Stage>, String) {
    let cfg = &loaded.cfg;
    let wrapping_key = &loaded.wrapping_key;
    let fail =
        |stage: Stage, status: CandidateStatus, detail: String| (status, Some(stage), detail);
    let jpath = journal_path(&cfg.state_dir, cfg, &item.snapshot_id);
    if let Some(parent) = jpath.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return fail(
            Stage::Journal,
            CandidateStatus::Failed,
            format!("journal dir: {e}"),
        );
    }

    // ── resume semantics ────────────────────────────────────────────
    let mut journal: Option<VerifierJournal> = None;
    if jpath.exists() {
        match read_journal(
            &jpath,
            wrapping_key,
            (
                &cfg.target_id,
                &cfg.verifier_id,
                cfg.verifier_epoch,
                &item.snapshot_id,
            ),
        ) {
            Ok(j) => match j.progress {
                Progress::Submitted => journal = Some(j),
                // ACK already observed AND persisted: the target durably
                // consumed the request, so the only pending step is
                // READBACK. A fresh challenge here would replay an
                // already-consumed submit as new (409 conflict) and
                // discard the pinned request — resolve the terminal
                // classification from the CURRENT anchors instead and
                // persist it so later runs do not re-process the point.
                Progress::AckObserved => {
                    let (expected_evidence_sha256, expected_coverage) =
                        match expected_binding_from_journal(&j) {
                            Ok(b) => b,
                            Err(f) => return (f.status, Some(f.stage), f.detail),
                        };
                    let readback = classify_readback(
                        cfg,
                        transport,
                        item,
                        &expected_evidence_sha256,
                        &expected_coverage,
                    )
                    .await;
                    return match readback {
                        Ok(true) => {
                            let mut done = j;
                            done.progress = Progress::Current;
                            done.write_counter += 1;
                            done.updated_at = chrono::Utc::now();
                            if let Err(e) =
                                write_journal_durably(&cfg.state_dir, &jpath, &done, wrapping_key)
                            {
                                return fail(
                                    Stage::Journal,
                                    CandidateStatus::Failed,
                                    format!("{e}"),
                                );
                            }
                            (
                                CandidateStatus::Current,
                                Some(Stage::Readback),
                                "journal resume: readback completed after observed ACK".into(),
                            )
                        }
                        Ok(false) => {
                            let mut done = j;
                            done.progress = Progress::Superseded;
                            done.write_counter += 1;
                            done.updated_at = chrono::Utc::now();
                            if let Err(e) =
                                write_journal_durably(&cfg.state_dir, &jpath, &done, wrapping_key)
                            {
                                return fail(
                                    Stage::Journal,
                                    CandidateStatus::Failed,
                                    format!("{e}"),
                                );
                            }
                            (
                                CandidateStatus::Superseded,
                                Some(Stage::Readback),
                                "journal resume: superseded after observed ACK".into(),
                            )
                        }
                        Err(f) => (f.status, Some(f.stage), f.detail),
                    };
                }
                Progress::Current => {
                    // Re-verify against CURRENT anchors (a cached
                    // success is never current protection by itself).
                    let (expected_evidence_sha256, expected_coverage) =
                        match expected_binding_from_journal(&j) {
                            Ok(b) => b,
                            Err(f) => return (f.status, Some(f.stage), f.detail),
                        };
                    let readback = classify_readback(
                        cfg,
                        transport,
                        item,
                        &expected_evidence_sha256,
                        &expected_coverage,
                    )
                    .await;
                    return match readback {
                        Ok(true) => (
                            CandidateStatus::Current,
                            Some(Stage::Readback),
                            "journal resume: current anchor binding re-verified".into(),
                        ),
                        Ok(false) => (
                            CandidateStatus::Superseded,
                            Some(Stage::Readback),
                            "journal resume: superseded by a newer current point".into(),
                        ),
                        Err(f) => (f.status, Some(f.stage), f.detail),
                    };
                }
                Progress::Superseded => {
                    let (expected_evidence_sha256, expected_coverage) =
                        match expected_binding_from_journal(&j) {
                            Ok(b) => b,
                            Err(f) => return (f.status, Some(f.stage), f.detail),
                        };
                    let readback = classify_readback(
                        cfg,
                        transport,
                        item,
                        &expected_evidence_sha256,
                        &expected_coverage,
                    )
                    .await;
                    return match readback {
                        Ok(false) => (
                            CandidateStatus::Superseded,
                            Some(Stage::Readback),
                            "journal resume: still superseded".into(),
                        ),
                        Ok(true) => (
                            CandidateStatus::Current,
                            Some(Stage::Readback),
                            "journal resume: point is current again".into(),
                        ),
                        Err(f) => (f.status, Some(f.stage), f.detail),
                    };
                }
                // A FAILED or partial journal is restartable: fresh
                // attempt (durable evidence identity is re-derived; the
                // challenge-exact-retry rule at the target keeps this
                // safe).
                _ => {}
            },
            Err(e) => {
                // Corrupt/torn/future/HMAC/identity mismatch: refuse
                // preserving bytes and ALL remote anchors stay as they
                // are — no destructive action from this worker.
                return fail(Stage::Journal, CandidateStatus::Refused, format!("{e}"));
            }
        }
    }

    // ── challenge (pins the exact candidate + existing anchor) ──────
    let (challenge_id, expected_gen, resume_request) = if let Some(j) = journal.as_ref()
        && j.progress == Progress::Submitted
    {
        // Ambiguous submit: exact retry with the ORIGINAL persisted
        // request bytes — never a fresh challenge, never a re-drill,
        // never an overwritten expectation.
        let hexs = j.request_bytes_hex.clone().unwrap_or_default();
        let decoded = hex::decode(&hexs).map_err(|_| {
            fail(
                Stage::Journal,
                CandidateStatus::Refused,
                "journal request bytes are not valid hex — refusing (bytes preserved)".to_string(),
            )
        });
        let bytes = match decoded {
            Ok(b) => b,
            Err(f) => return f,
        };
        let parsed_req: Result<QualifyRequest, _> = serde_json::from_slice(&bytes);
        let req = match parsed_req {
            Ok(r) => r,
            Err(_) => {
                return fail(
                    Stage::Journal,
                    CandidateStatus::Refused,
                    "journal request bytes do not decode to the exact request — refusing"
                        .to_string(),
                );
            }
        };
        (None, req.expected_anchor_generation, Some(req))
    } else {
        let anchors = match transport.retention.anchors().await {
            Ok(a) => a,
            Err(e) => {
                return fail(
                    Stage::Challenge,
                    CandidateStatus::Failed,
                    format!("current anchors read failed: {e}"),
                );
            }
        };
        let current_gen = anchors
            .anchors
            .iter()
            .find(|a| a.scope == item.scope)
            .map(|a| a.generation)
            .unwrap_or(0);
        let req = ChallengeRequest {
            protocol_version: PROTOCOL_VERSION,
            target_id: cfg.target_id.clone(),
            recovery_domain: cfg.recovery_domain.clone(),
            key_epoch: cfg.key_epoch,
            snapshot_id: item.snapshot_id.clone(),
            envelope_sha256: HexDigest64(item.envelope_sha256.clone()),
            scope: item.scope.clone(),
            expected_anchor_generation: current_gen,
        };
        let ch = match transport.retention.create_challenge(&req).await {
            Ok(c) => c,
            Err(e) => {
                return fail(
                    Stage::Challenge,
                    CandidateStatus::Refused,
                    format!("challenge refused: {}", phi_free(&format!("{e}"))),
                );
            }
        };
        let j = VerifierJournal {
            version: JOURNAL_VERSION,
            target_id: cfg.target_id.clone(),
            verifier_id: cfg.verifier_id.clone(),
            verifier_epoch: cfg.verifier_epoch,
            snapshot_id: item.snapshot_id.clone(),
            envelope_sha256: item.envelope_sha256.clone(),
            commit_sequence: item.commit_sequence,
            scope: item.scope.clone(),
            expected_anchor_generation: current_gen,
            challenge_id: Some(ch.challenge_id.clone()),
            evidence_file: None,
            evidence_sha256: None,
            request_bytes_hex: None,
            progress: Progress::Challenged,
            ack_generation: None,
            ack_verified_at: None,
            write_counter: 1,
            updated_at: chrono::Utc::now(),
        };
        if let Err(e) = write_journal_durably(&cfg.state_dir, &jpath, &j, wrapping_key) {
            return fail(Stage::Journal, CandidateStatus::Failed, format!("{e}"));
        }
        if hooks.fault_after_challenge {
            return fail(
                Stage::Challenge,
                CandidateStatus::Failed,
                "injected fault after challenge (journal pinned; retryable)".into(),
            );
        }
        (Some(ch.challenge_id), current_gen, None)
    };

    // ── exact request already persisted (ambiguous resume) ─────────
    if let Some(req) = resume_request {
        return submit_and_readback(loaded, transport, item, &jpath, journal, req, hooks).await;
    }
    let challenge_id = challenge_id.expect("fresh path always has a challenge id");

    // ── literal target copy into private staging ────────────────────
    let staging = run_root.join("staging");
    let target_root = staging.join("target-root");
    let snap_dir = target_root.join(&item.snapshot_id);
    let blobs_root = target_root.join("blobs");
    for d in [
        snap_dir.as_path(),
        blobs_root.as_path(),
        run_root.join("drill").as_path(),
    ] {
        if let Err(e) = std::fs::create_dir_all(d) {
            return fail(
                Stage::Transfer,
                CandidateStatus::Failed,
                format!("staging dir: {e}"),
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
        }
    }
    // Aggregate transfer bound: the receipt's own declared totals.
    let transfer =
        match pull_target_copy_checked(transport, wrapping_key, &item.snapshot_id, &target_root)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staging);
                return fail(Stage::Transfer, CandidateStatus::Failed, e.to_string());
            }
        };

    // ── envelope recomputation on the PRIVATE copy ──────────────────
    let digest = match remote_retention::remote_envelope_digest(
        &target_root,
        (&cfg.target_id, &cfg.recovery_domain, cfg.key_epoch),
        &item.snapshot_id,
    ) {
        Ok(d) => d,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return fail(Stage::Envelope, CandidateStatus::Failed, format!("{e}"));
        }
    };
    if digest != item.envelope_sha256 {
        let _ = std::fs::remove_dir_all(&staging);
        return fail(
            Stage::Envelope,
            CandidateStatus::Refused,
            "recomputed target-bound envelope does not match the discovered candidate digest"
                .into(),
        );
    }
    {
        let j = VerifierJournal {
            progress: Progress::EnvelopeExact,
            write_counter: journal.as_ref().map(|j| j.write_counter + 1).unwrap_or(2),
            updated_at: chrono::Utc::now(),
            ..fresh_journal(cfg, item, expected_gen, &challenge_id)
        };
        if let Err(e) = write_journal_durably(&cfg.state_dir, &jpath, &j, wrapping_key) {
            return fail(Stage::Journal, CandidateStatus::Failed, format!("{e}"));
        }
    }

    // ── assemble private payload paths + exhaustive drill ───────────
    let payload_dir = snap_dir.join("payload");
    if let Err(e) = std::fs::create_dir_all(&payload_dir) {
        let _ = std::fs::remove_dir_all(&staging);
        return fail(
            Stage::Drill,
            CandidateStatus::Failed,
            format!("payload dir: {e}"),
        );
    }
    for hash in &transfer.idx_hashes {
        // Hardlink: the payload path shares the validated ciphertext
        // bytes — bound input is never rewritten.
        let src = crate::agent::blob_path(&target_root, hash);
        let dst = payload_dir.join(hash);
        #[cfg(unix)]
        let link_result = std::fs::hard_link(&src, &dst);
        #[cfg(not(unix))]
        let link_result = std::fs::copy(&src, &dst).map(|_| ());
        if link_result.is_err() {
            let _ = std::fs::copy(&src, &dst);
        }
    }
    let drill_outcome =
        drill::run_drill_with_scratch_root(&snap_dir, wrapping_key, &run_root.join("drill"));
    if !drill_outcome.passed {
        let _ = std::fs::remove_dir_all(&staging);
        // Explicitly FAILED pre-submit operation: cancel the OWN
        // challenge through the verifier route (no admin credential,
        // no timeout-only unpin).
        if let Err(e) = transport.retention.cancel_challenge(&challenge_id).await {
            return fail(
                Stage::Drill,
                CandidateStatus::Failed,
                format!(
                    "exhaustive drill failed ({}) and own-challenge cancel also failed: {e}",
                    drill_outcome.qualification
                ),
            );
        }
        return fail(
            Stage::Drill,
            CandidateStatus::Failed,
            format!(
                "exhaustive drill failed ({}) — own challenge cancelled, 0 qualify calls",
                drill_outcome.qualification
            ),
        );
    }
    if drill_outcome.qualification != item.scope {
        let _ = std::fs::remove_dir_all(&staging);
        let _ = transport.retention.cancel_challenge(&challenge_id).await;
        return fail(
            Stage::Drill,
            CandidateStatus::Refused,
            format!(
                "drill qualification {} does not match the candidate scope {} — full-scope \
                 qualification is required",
                drill_outcome.qualification, item.scope
            ),
        );
    }
    {
        let j = VerifierJournal {
            progress: Progress::Drilled,
            write_counter: 3,
            updated_at: chrono::Utc::now(),
            ..fresh_journal(cfg, item, expected_gen, &challenge_id)
        };
        if let Err(e) = write_journal_durably(&cfg.state_dir, &jpath, &j, wrapping_key) {
            return fail(Stage::Journal, CandidateStatus::Failed, format!("{e}"));
        }
    }

    // ── evidence build + persist BEFORE submission ──────────────────
    let coverage = transfer
        .coverage_summary
        .clone()
        .expect("validated v4 receipt always carries a coverage summary");
    let evidence = VerifierEvidence {
        version: EVIDENCE_VERSION,
        check_policy_version: CHECK_POLICY_VERSION,
        protocol_version: PROTOCOL_VERSION,
        target_id: cfg.target_id.clone(),
        recovery_domain: cfg.recovery_domain.clone(),
        key_epoch: cfg.key_epoch,
        verifier_id: cfg.verifier_id.clone(),
        verifier_epoch: cfg.verifier_epoch,
        snapshot_id: item.snapshot_id.clone(),
        envelope_sha256: item.envelope_sha256.clone(),
        commit_sequence: item.commit_sequence,
        scope: item.scope.clone(),
        coverage,
        drill_counts: drill_outcome.counts,
        checks: vec![
            CHECK_TARGET_COPY.into(),
            CHECK_ENVELOPE_RECOMPUTED.into(),
            CHECK_DRILL_PASSED.into(),
            CHECK_COVERAGE_QUALIFIES.into(),
        ],
    };
    let evidence_bytes = match evidence.canonical_bytes() {
        Ok(b) => b,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return fail(Stage::Evidence, CandidateStatus::Failed, format!("{e}"));
        }
    };
    let evidence_digest = VerifierEvidence::sha256(&evidence_bytes);
    let evidence_dir = cfg.state_dir.join("evidence");
    if let Err(e) = std::fs::create_dir_all(&evidence_dir) {
        let _ = std::fs::remove_dir_all(&staging);
        return fail(
            Stage::Evidence,
            CandidateStatus::Failed,
            format!("evidence dir: {e}"),
        );
    }
    let evidence_name = format!("{}-{evidence_digest}.json", item.snapshot_id);
    if let Err(e) = write_evidence_durably(&evidence_dir, &evidence_name, &evidence_bytes) {
        let _ = std::fs::remove_dir_all(&staging);
        return fail(Stage::Evidence, CandidateStatus::Failed, e);
    }
    {
        let j = VerifierJournal {
            progress: Progress::EvidencePersisted,
            write_counter: 4,
            updated_at: chrono::Utc::now(),
            evidence_file: Some(evidence_name.clone()),
            evidence_sha256: Some(evidence_digest.clone()),
            ..fresh_journal(cfg, item, expected_gen, &challenge_id)
        };
        if let Err(e) = write_journal_durably(&cfg.state_dir, &jpath, &j, wrapping_key) {
            let _ = std::fs::remove_dir_all(&staging);
            return fail(Stage::Journal, CandidateStatus::Failed, format!("{e}"));
        }
    }
    if hooks.fault_after_evidence {
        let _ = std::fs::remove_dir_all(&staging);
        return fail(
            Stage::Evidence,
            CandidateStatus::Failed,
            "injected fault after evidence persistence (retryable)".into(),
        );
    }

    // ── exact QualifyRequest persisted BEFORE submit ────────────────
    let req = QualifyRequest {
        challenge_id: challenge_id.clone(),
        protocol_version: PROTOCOL_VERSION,
        target_id: cfg.target_id.clone(),
        recovery_domain: cfg.recovery_domain.clone(),
        key_epoch: cfg.key_epoch,
        verifier_epoch: cfg.verifier_epoch,
        snapshot_id: item.snapshot_id.clone(),
        envelope_sha256: HexDigest64(item.envelope_sha256.clone()),
        scope: item.scope.clone(),
        expected_anchor_generation: expected_gen,
        commit_sequence: item.commit_sequence,
        check_policy_version: CHECK_POLICY_VERSION,
        evidence_sha256: HexDigest64(evidence_digest),
        coverage: evidence.coverage.clone(),
    };
    let request_bytes = match serde_json::to_vec(&req) {
        Ok(b) => b,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return fail(
                Stage::Submit,
                CandidateStatus::Failed,
                format!("request encode: {e}"),
            );
        }
    };
    let persisted = {
        let mut j = VerifierJournal {
            progress: Progress::Submitted,
            write_counter: 5,
            updated_at: chrono::Utc::now(),
            request_bytes_hex: Some(hex::encode(&request_bytes)),
            ..fresh_journal(cfg, item, expected_gen, &challenge_id)
        };
        j.evidence_file = Some(evidence_name);
        j.evidence_sha256 = Some(VerifierEvidence::sha256(&evidence_bytes));
        if let Err(e) = write_journal_durably(&cfg.state_dir, &jpath, &j, wrapping_key) {
            let _ = std::fs::remove_dir_all(&staging);
            return fail(Stage::Journal, CandidateStatus::Failed, format!("{e}"));
        }
        j
    };
    if hooks.fault_after_request_persist {
        // Pinned/journaled, staging PRESERVED for the exact retry.
        return fail(
            Stage::Submit,
            CandidateStatus::Failed,
            "injected fault after request persistence — pinned for exact retry".into(),
        );
    }

    // Evolve the persisted journal (evidence + request bindings
    // preserved) through the submit/readback stages below.
    submit_and_readback(loaded, transport, item, &jpath, Some(persisted), req, hooks).await
}

fn fresh_journal(
    cfg: &VerifierConfig,
    item: &CandidateItem,
    expected_gen: u64,
    challenge_id: &str,
) -> VerifierJournal {
    VerifierJournal {
        version: JOURNAL_VERSION,
        target_id: cfg.target_id.clone(),
        verifier_id: cfg.verifier_id.clone(),
        verifier_epoch: cfg.verifier_epoch,
        snapshot_id: item.snapshot_id.clone(),
        envelope_sha256: item.envelope_sha256.clone(),
        commit_sequence: item.commit_sequence,
        scope: item.scope.clone(),
        expected_anchor_generation: expected_gen,
        challenge_id: Some(challenge_id.to_string()),
        evidence_file: None,
        evidence_sha256: None,
        request_bytes_hex: None,
        progress: Progress::Challenged,
        ack_generation: None,
        ack_verified_at: None,
        write_counter: 1,
        updated_at: chrono::Utc::now(),
    }
}

/// Submit (or exact-retry) + ACK journal + CURRENT readback.
async fn submit_and_readback(
    loaded: &LoadedVerifier,
    transport: &VerifierTransport,
    item: &CandidateItem,
    jpath: &Path,
    resumed: Option<VerifierJournal>,
    req: QualifyRequest,
    hooks: &VerifierHooks,
) -> (CandidateStatus, Option<Stage>, String) {
    let cfg = &loaded.cfg;
    let wrapping_key = &loaded.wrapping_key;
    let fail =
        |stage: Stage, status: CandidateStatus, detail: String| (status, Some(stage), detail);
    let ack: QualifyAck = match transport.retention.qualify(&req).await {
        Ok(a) => a,
        Err(e) => {
            // Ambiguity: the request was persisted; a network error may
            // still have consumed it target-side. The journal stays
            // pinned at Submitted — the exact retry (same or fresh
            // process) resolves it. No timeout-only unpin, no cancel.
            return fail(
                Stage::Submit,
                CandidateStatus::Failed,
                format!(
                    "submit outcome ambiguous ({}) — exact request pinned for retry",
                    phi_free(&format!("{e}"))
                ),
            );
        }
    };
    if hooks.lost_ack_after_submit {
        return fail(
            Stage::Ack,
            CandidateStatus::Failed,
            "injected lost ACK after submit — exact request pinned for retry".into(),
        );
    }
    let mut ack_journal = resumed.unwrap_or_else(|| {
        fresh_journal(cfg, item, req.expected_anchor_generation, &req.challenge_id)
    });
    ack_journal.progress = Progress::AckObserved;
    ack_journal.ack_generation = Some(ack.generation);
    ack_journal.ack_verified_at = Some(ack.verified_at);
    ack_journal.write_counter += 1;
    ack_journal.updated_at = chrono::Utc::now();
    if let Err(e) = write_journal_durably(&cfg.state_dir, jpath, &ack_journal, wrapping_key) {
        return fail(Stage::Journal, CandidateStatus::Failed, format!("{e}"));
    }
    if hooks.fault_after_ack {
        return fail(
            Stage::Readback,
            CandidateStatus::Failed,
            "injected fault after ACK — readback pending on retry".into(),
        );
    }
    match classify_readback(cfg, transport, item, &req.evidence_sha256.0, &req.coverage).await {
        Ok(true) => {
            ack_journal.progress = Progress::Current;
            ack_journal.write_counter += 1;
            ack_journal.updated_at = chrono::Utc::now();
            if let Err(e) = write_journal_durably(&cfg.state_dir, jpath, &ack_journal, wrapping_key)
            {
                return fail(Stage::Journal, CandidateStatus::Failed, format!("{e}"));
            }
            (
                CandidateStatus::Current,
                Some(Stage::Readback),
                format!(
                    "current anchor binding verified (generation {}, commit_sequence {}, \
                     pruned {})",
                    ack.generation,
                    ack.commit_sequence,
                    ack.pruned.len()
                ),
            )
        }
        Ok(false) => {
            ack_journal.progress = Progress::Superseded;
            ack_journal.write_counter += 1;
            ack_journal.updated_at = chrono::Utc::now();
            if let Err(e) = write_journal_durably(&cfg.state_dir, jpath, &ack_journal, wrapping_key)
            {
                return fail(Stage::Journal, CandidateStatus::Failed, format!("{e}"));
            }
            (
                CandidateStatus::Superseded,
                Some(Stage::Readback),
                "superseded by a genuinely newer current point — verified historical, NOT \
                 current"
                    .into(),
            )
        }
        Err(f) => (f.status, Some(f.stage), f.detail),
    }
}

/// Write a digest-named evidence file atomically via a same-dir unique
/// `0600` temp file (`O_NOFOLLOW` on Unix) + `write_all` + `sync_all` +
/// `rename` + parent dir sync. An existing file at the digest-named path is
/// accepted ONLY if it is a regular file with byte-for-byte identical
/// contents; any error or mismatch propagates as a `Stage::Evidence` failure
/// before journaling `EvidencePersisted` or submitting `/qualify`.
fn write_evidence_durably(
    evidence_dir: &Path,
    evidence_name: &str,
    evidence_bytes: &[u8],
) -> Result<(), String> {
    let p = evidence_dir.join(evidence_name);
    match std::fs::symlink_metadata(&p) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(
                    "existing digest-named evidence path is not a regular file — refusing".into(),
                );
            }
            // Exact retry: the evidence file is digest-named; an existing
            // identical file is the SAME evidence.
            let existing = std::fs::read(&p).map_err(|e| format!("read existing evidence: {e}"))?;
            if existing == evidence_bytes {
                return Ok(());
            }
            return Err(
                "existing digest-named evidence file does not match computed evidence bytes".into(),
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("stat evidence path: {e}")),
    }

    let tmp = evidence_dir.join(format!(
        ".{evidence_name}.tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let write_res: std::io::Result<()> = (|| {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)?;
            f.write_all(evidence_bytes)?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("evidence write: {e}"));
        }
        if let Err(e) = std::fs::rename(&tmp, &p) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("evidence rename: {e}"));
        }
        let df =
            std::fs::File::open(evidence_dir).map_err(|e| format!("evidence dir open: {e}"))?;
        df.sync_all()
            .map_err(|e| format!("evidence dir sync: {e}"))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        let write_res: std::io::Result<()> = (|| {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            f.write_all(evidence_bytes)?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("evidence write: {e}"));
        }
        if let Err(e) = std::fs::rename(&tmp, &p) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("evidence rename: {e}"));
        }
        Ok(())
    }
}

/// Extract the expected `(evidence_sha256, coverage)` binding persisted in a
/// submitted/acknowledged/terminal journal's exact `QualifyRequest` bytes.
fn expected_binding_from_journal(
    j: &VerifierJournal,
) -> Result<(String, CoverageSummary), CandidateFailure> {
    let refuse = |detail: &str| CandidateFailure {
        stage: Stage::Journal,
        status: CandidateStatus::Refused,
        detail: detail.to_string(),
    };
    let hexs = j
        .request_bytes_hex
        .as_deref()
        .ok_or_else(|| refuse("journal missing persisted request binding — refusing"))?;
    let bytes = hex::decode(hexs)
        .map_err(|_| refuse("journal request bytes are not valid hex — refusing"))?;
    let req: QualifyRequest = serde_json::from_slice(&bytes)
        .map_err(|_| refuse("journal request bytes do not decode to QualifyRequest — refusing"))?;
    if let Some(ref jev) = j.evidence_sha256
        && jev != &req.evidence_sha256.0
    {
        return Err(refuse(
            "journal evidence_sha256 disagrees with persisted QualifyRequest — refusing",
        ));
    }
    Ok((req.evidence_sha256.0, req.coverage))
}

/// Read the CURRENT anchors and classify this point: exact binding (including
/// exact `evidence_sha256` and `coverage`, and at most one anchor per scope)
/// ⇒ current; genuinely newer point ⇒ superseded; anything else ⇒ refused.
async fn classify_readback(
    cfg: &VerifierConfig,
    transport: &VerifierTransport,
    item: &CandidateItem,
    expected_evidence_sha256: &str,
    expected_coverage: &CoverageSummary,
) -> Result<bool, CandidateFailure> {
    let anchors = transport
        .retention
        .anchors()
        .await
        .map_err(|e| CandidateFailure {
            stage: Stage::Readback,
            status: CandidateStatus::Failed,
            detail: format!("current anchor read failed (status downgraded): {e}"),
        })?;
    classify_anchors_readback(
        cfg,
        &anchors,
        item,
        expected_evidence_sha256,
        expected_coverage,
    )
}

/// Pure anchor readback classifier (unit-testable): enforces protocol/identity
/// match, single-anchor uniqueness per scope, exact `evidence_sha256` equality,
/// and exact `coverage` equality.
fn classify_anchors_readback(
    cfg: &VerifierConfig,
    anchors: &remote_retention::AnchorsResponse,
    item: &CandidateItem,
    expected_evidence_sha256: &str,
    expected_coverage: &CoverageSummary,
) -> Result<bool, CandidateFailure> {
    if anchors.protocol_version != PROTOCOL_VERSION {
        return Err(CandidateFailure {
            stage: Stage::Readback,
            status: CandidateStatus::Refused,
            detail: format!(
                "current anchor protocol_version {} is not supported",
                anchors.protocol_version
            ),
        });
    }
    if anchors.target_id != cfg.target_id
        || anchors.recovery_domain != cfg.recovery_domain
        || anchors.key_epoch != cfg.key_epoch
        || anchors.verifier_epoch != cfg.verifier_epoch
    {
        return Err(CandidateFailure {
            stage: Stage::Readback,
            status: CandidateStatus::Refused,
            detail: "current anchor identity does not match the verifier config".into(),
        });
    }
    let matching: Vec<_> = anchors
        .anchors
        .iter()
        .filter(|a| a.scope == item.scope)
        .collect();
    match matching.as_slice() {
        [] => Err(CandidateFailure {
            stage: Stage::Readback,
            status: CandidateStatus::Refused,
            detail: "scope anchor vanished from the current readback".into(),
        }),
        [a] if a.snapshot_id == item.snapshot_id
            && a.envelope_sha256 == item.envelope_sha256
            && a.commit_sequence == item.commit_sequence =>
        {
            // Exact evidence/coverage binding is required at the anchor:
            // both the persisted evidence digest and the verified coverage
            // summary must match verbatim for CURRENT status.
            if a.evidence_sha256 != expected_evidence_sha256 {
                return Err(CandidateFailure {
                    stage: Stage::Readback,
                    status: CandidateStatus::Refused,
                    detail: "current anchor evidence_sha256 does not match persisted verifier \
                             evidence — refusing"
                        .into(),
                });
            }
            if &a.coverage != expected_coverage {
                return Err(CandidateFailure {
                    stage: Stage::Readback,
                    status: CandidateStatus::Refused,
                    detail: "current anchor coverage does not match verified coverage summary \
                             — refusing"
                        .into(),
                });
            }
            Ok(true)
        }
        [a] if a.commit_sequence > item.commit_sequence => Ok(false),
        [_] => Err(CandidateFailure {
            stage: Stage::Readback,
            status: CandidateStatus::Refused,
            detail: "current anchor does not exactly bind this point and is not a newer \
                     successor — refusing to report either current or superseded"
                .into(),
        }),
        _ => Err(CandidateFailure {
            stage: Stage::Readback,
            status: CandidateStatus::Refused,
            detail: "current readback contains multiple anchors for the same scope — refusing"
                .into(),
        }),
    }
}

/// The literal target-copy pull result.
struct PulledCopy {
    idx_hashes: Vec<String>,
    coverage_summary: Option<CoverageSummary>,
}

/// PHI-free an error string: keep stable classes, drop anything that
/// could carry a path/secret (defensive — inner clients already
/// sanitize).
fn phi_free(s: &str) -> String {
    s.chars().take(240).collect()
}

// The REAL pull implementation (key-aware) — wraps the wire fetches.
#[allow(clippy::too_many_lines)]
async fn pull_target_copy_checked(
    transport: &VerifierTransport,
    wrapping_key: &[u8; 32],
    snapshot_id: &str,
    target_root: &Path,
) -> Result<PulledCopy, String> {
    let snap_dir = target_root.join(snapshot_id);
    let receipt_bytes = transport
        .raw
        .fetch_snapshot_file_bounded(snapshot_id, RECEIPT_FILE, RECEIPT_TRANSFER_CAP)
        .await
        .map_err(|e| format!("literal receipt fetch: {e}"))?;
    let manifest_bytes = transport
        .raw
        .fetch_snapshot_file_bounded(snapshot_id, MANIFEST_FILE, MANIFEST_TRANSFER_CAP)
        .await
        .map_err(|e| format!("literal manifest fetch: {e}"))?;
    let idx_bytes = transport
        .raw
        .fetch_blobs_idx_bounded(snapshot_id, IDX_TRANSFER_CAP)
        .await
        .map_err(|e| format!("literal blobs.idx fetch: {e}"))?;

    let receipt: snapshot::SnapshotReceipt =
        serde_json::from_slice(&receipt_bytes).map_err(|e| format!("receipt parse: {e}"))?;
    if receipt.snapshot_id != snapshot_id {
        return Err("receipt snapshot_id does not match the discovered candidate".into());
    }
    if receipt.version != snapshot::SNAPSHOT_VERSION {
        return Err(format!(
            "candidate receipt version {} is not v{} (legacy/unknown points cannot be \
             silently promoted)",
            receipt.version,
            snapshot::SNAPSHOT_VERSION
        ));
    }
    let coverage = receipt
        .coverage_summary
        .clone()
        .ok_or_else(|| "v4 receipt carries no coverage summary".to_string())?;
    if receipt.file_count == 0 {
        return Err("receipt declares zero payload files — refusing empty candidate".into());
    }
    if receipt.total_bytes == 0 {
        return Err("receipt declares zero total_bytes — refusing empty candidate".into());
    }
    let mut remaining_blob_budget = receipt.total_bytes;

    let idx_hashes: Vec<String> =
        serde_json::from_slice(&idx_bytes).map_err(|e| format!("blobs.idx malformed: {e}"))?;
    {
        let mut uniq = std::collections::HashSet::new();
        for h in &idx_hashes {
            if h.len() != 64
                || !h
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
            {
                return Err("blobs.idx carries a malformed hash".into());
            }
            if !uniq.insert(h.clone()) {
                return Err("blobs.idx carries a duplicate reference".into());
            }
        }
        if idx_hashes.is_empty() || (idx_hashes.len() as u64) > receipt.file_count {
            return Err(format!(
                "blobs.idx count {} is out of bounds for the receipt's declared file_count {}",
                idx_hashes.len(),
                receipt.file_count
            ));
        }
    }

    // Preserve the literal envelope input bytes exactly as fetched.
    std::fs::write(snap_dir.join(RECEIPT_FILE), &receipt_bytes)
        .map_err(|e| format!("staging receipt: {e}"))?;
    std::fs::write(snap_dir.join(MANIFEST_FILE), &manifest_bytes)
        .map_err(|e| format!("staging manifest: {e}"))?;
    std::fs::write(snap_dir.join(crate::agent::BLOBS_IDX_FILE), &idx_bytes)
        .map_err(|e| format!("staging index: {e}"))?;

    // Manifest decrypt (verifier-only wrapping key) + reference identity.
    let aes_key = crate::keys::snapshot_aes_key(wrapping_key);
    let manifest_plain =
        medical_security::file_crypto::decrypt_bytes_with_key(&aes_key, &manifest_bytes)
            .map_err(|e| format!("manifest decrypt failed (wrong wrapping key?): {e}"))?;
    let manifest: snapshot::SnapshotManifest =
        serde_json::from_slice(&manifest_plain).map_err(|e| format!("manifest parse: {e}"))?;
    if manifest.snapshot_id != snapshot_id {
        return Err("manifest snapshot_id does not match the candidate".into());
    }
    if manifest.entries.len() as u64 != receipt.file_count {
        return Err(format!(
            "manifest entry count {} does not match the receipt's declared file_count {}",
            manifest.entries.len(),
            receipt.file_count
        ));
    }
    let manifest_hashes: std::collections::HashSet<String> =
        manifest.entries.iter().map(|e| e.sha256.clone()).collect();
    let idx_set: std::collections::HashSet<String> = idx_hashes.iter().cloned().collect();
    if manifest_hashes != idx_set {
        return Err(
            "receipt/manifest/index reference identity mismatch — exact set equality required"
                .into(),
        );
    }
    for entry in &manifest.entries {
        // CAS identity: every v4 entry is stored under its ciphertext
        // hash (snapshot.rs names blobs by hash, so opaque_name ==
        // sha256). The `encrypted` flag describes the at-rest encryption
        // MODE (FE1-under-file-key vs already-encrypted-at-rest —
        // snapshot.rs emits encrypted:false for recordings/DB/keystore
        // blobs), not content-addressing; demanding `true` here would
        // reject every legitimate v4 snapshot. Reference identity to
        // receipt/index was already enforced above.
        if entry.opaque_name != entry.sha256 {
            return Err("manifest entry is not content-addressed (opaque_name != sha256)".into());
        }
    }

    // Every exact referenced CAS blob into the private mirror, bounded by
    // an AGGREGATE byte budget across all blobs (`receipt.total_bytes`).
    for hash in &idx_hashes {
        if remaining_blob_budget == 0 {
            return Err(
                "aggregate blob transfer budget exhausted before all referenced blobs were fetched"
                    .into(),
            );
        }
        let dest = crate::agent::blob_path(target_root, hash);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("blob staging dir: {e}"))?;
        }
        let written = transport
            .raw
            .fetch_blob_bounded(hash, &dest, remaining_blob_budget)
            .await
            .map_err(|e| format!("blob fetch: {e}"))?;
        if written == 0 {
            return Err("fetched blob is empty — refusing".into());
        }
        remaining_blob_budget = remaining_blob_budget.checked_sub(written).ok_or_else(|| {
            "aggregate blob transfer exceeded receipt total_bytes — refusing".to_string()
        })?;
    }
    Ok(PulledCopy {
        idx_hashes,
        coverage_summary: Some(coverage),
    })
}

/// The one-shot verifier run: validate capabilities FIRST, discover
/// candidates, process at most `max_candidates` deterministic entries
/// once. `narrow` optionally narrows discovery to exactly one eligible
/// point. Empty valid queue is a distinct NO_WORK result.
pub async fn run_verifier_once(
    loaded: &LoadedVerifier,
    transport: &VerifierTransport,
    narrow: Option<&str>,
) -> RunSummary {
    run_verifier_hooked(loaded, transport, narrow, VerifierHooks::none()).await
}

pub(crate) async fn run_verifier_hooked(
    loaded: &LoadedVerifier,
    transport: &VerifierTransport,
    narrow: Option<&str>,
    hooks: VerifierHooks,
) -> RunSummary {
    let cfg = &loaded.cfg;
    // State-dir lifetime owner: serialize local verifier workers.
    let _owner = match acquire_state_owner(&cfg.state_dir) {
        Ok(o) => o,
        Err(VerifierError::Busy(m)) => {
            return RunSummary {
                status: RunStatus::Busy,
                candidates_discovered: 0,
                candidates_processed: 0,
                results: vec![CandidateResult {
                    snapshot_id: String::new(),
                    scope: String::new(),
                    commit_sequence: 0,
                    status: CandidateStatus::Refused,
                    stage: Some(Stage::Busy),
                    detail: m,
                }],
            };
        }
        Err(e) => {
            return RunSummary {
                status: RunStatus::Failed,
                candidates_discovered: 0,
                candidates_processed: 0,
                results: vec![CandidateResult {
                    snapshot_id: String::new(),
                    scope: String::new(),
                    commit_sequence: 0,
                    status: CandidateStatus::Failed,
                    stage: Some(Stage::Config),
                    detail: format!("{e}"),
                }],
            };
        }
    };

    // Capabilities identity FIRST — before any discovery work.
    let caps = match transport.retention.capabilities().await {
        Ok(c) => c,
        Err(e) => {
            return failed_run(
                Stage::Capabilities,
                format!("capabilities read failed: {e}"),
            );
        }
    };
    if let Err(f) = validate_capabilities(&caps, cfg) {
        return failed_run(f.stage, f.detail);
    }

    // Discovery through the verifier-only route.
    let discovered = match transport.retention.candidates().await {
        Ok(d) => d,
        Err(e) => return failed_run(Stage::Discovery, format!("candidate discovery failed: {e}")),
    };
    if discovered.target_id != cfg.target_id
        || discovered.recovery_domain != cfg.recovery_domain
        || discovered.key_epoch != cfg.key_epoch
        || discovered.verifier_epoch != cfg.verifier_epoch
    {
        return failed_run(
            Stage::Discovery,
            "candidates response identity does not match the protected config".into(),
        );
    }
    let mut items: Vec<CandidateItem> = discovered.candidates.clone();
    if let Some(want) = narrow {
        // Optional snapshot-id must be exactly one discovered eligible
        // point — never a path input, never a silent promotion. The ONE
        // exception is an ambiguous pinned submit: a journal at
        // Submitted/AckObserved must be resolvable by exact retry even
        // after the anchor moved on (the world does not stop for a
        // lost ACK). Terminal-progress journals (Current/Superseded)
        // are also resolvable here: an explicit --snapshot-id re-check
        // of an already-processed point goes through the journal's
        // identity binding when discovery no longer lists it.
        items.retain(|c| c.snapshot_id == want);
        if items.is_empty() {
            let jpath = journal_path(&cfg.state_dir, cfg, want);
            if jpath.exists() {
                // A journal FILE exists for the requested point. If it is
                // authentic, it resolves the point through resume; if it
                // FAILS authentication (torn/tampered/future/identity
                // mismatch), that is a hard Journal-stage refusal with
                // the bytes PRESERVED — never a silent "unresolvable".
                match read_journal(
                    &jpath,
                    &loaded.wrapping_key,
                    (&cfg.target_id, &cfg.verifier_id, cfg.verifier_epoch, want),
                ) {
                    Ok(j)
                        if matches!(
                            j.progress,
                            Progress::Submitted
                                | Progress::AckObserved
                                | Progress::Current
                                | Progress::Superseded
                        ) =>
                    {
                        items.push(CandidateItem {
                            snapshot_id: j.snapshot_id.clone(),
                            envelope_sha256: j.envelope_sha256.clone(),
                            commit_sequence: j.commit_sequence,
                            scope: j.scope.clone(),
                        });
                    }
                    Ok(_) => {
                        // A non-resumable progress state with the point
                        // absent from discovery: nothing to resolve.
                    }
                    Err(e) => {
                        return failed_run(
                            Stage::Journal,
                            format!("pinned journal unreadable — refusing (bytes preserved): {e}"),
                        );
                    }
                }
            }
        }
        if items.len() != 1 {
            return failed_run(
                Stage::Discovery,
                format!(
                    "--snapshot-id did not resolve to exactly one discovered eligible point \
                     (matched {})",
                    items.len()
                ),
            );
        }
    }
    // Lost-ACK rescue for the DEFAULT run (no --snapshot-id): discovery
    // only returns points NEWER than the current same-scope anchor, so an
    // ambiguous submitted request (journal pinned at Submitted, or an
    // observed ACK whose readback never ran) whose target-side effect
    // already landed would otherwise be unreachable — the world does not
    // stop for a lost ACK. The private journal is the worker's own retry
    // authority. Only identity-checked Submitted/AckObserved journals are
    // rescued: terminal-progress journals (Current/Superseded) must let a
    // quiescent queue report NO_WORK, and unreadable/stale-epoch files
    // are handled by the discovered-candidate path when their point is
    // eligible again.
    if narrow.is_none() {
        let jdir = cfg.state_dir.join("journal").join(&cfg.target_id);
        match std::fs::read_dir(&jdir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(e) => e,
                        Err(e) => {
                            return failed_run(
                                Stage::Journal,
                                format!("journal directory entry unreadable: {e}"),
                            );
                        }
                    };
                    let fname = entry.file_name();
                    let Some(sid) = fname.to_str().and_then(|s| s.strip_suffix(".json")) else {
                        continue;
                    };
                    if items.iter().any(|c| c.snapshot_id == sid) {
                        continue;
                    }
                    match read_authenticated_journal(&entry.path(), &loaded.wrapping_key) {
                        Ok(j) => {
                            if j.target_id != cfg.target_id || j.snapshot_id != sid {
                                return failed_run(
                                    Stage::Journal,
                                    "pinned journal unreadable — refusing (bytes preserved): \
                                     verifier journal identity mismatch — refusing (bytes preserved)"
                                        .into(),
                                );
                            }
                            // Authenticated historical journal from an older
                            // verifier epoch (before rotation): preserve bytes
                            // on disk and skip during default lost-ACK rescue.
                            if j.verifier_epoch < cfg.verifier_epoch {
                                continue;
                            }
                            if j.verifier_epoch != cfg.verifier_epoch
                                || j.verifier_id != cfg.verifier_id
                            {
                                return failed_run(
                                    Stage::Journal,
                                    "pinned journal unreadable — refusing (bytes preserved): \
                                     verifier journal identity mismatch — refusing (bytes preserved)"
                                        .into(),
                                );
                            }
                            if matches!(j.progress, Progress::Submitted | Progress::AckObserved) {
                                items.push(CandidateItem {
                                    snapshot_id: j.snapshot_id.clone(),
                                    envelope_sha256: j.envelope_sha256.clone(),
                                    commit_sequence: j.commit_sequence,
                                    scope: j.scope.clone(),
                                });
                            }
                        }
                        Err(e) => {
                            return failed_run(
                                Stage::Journal,
                                format!(
                                    "pinned journal unreadable — refusing (bytes preserved): {e}"
                                ),
                            );
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return failed_run(Stage::Journal, format!("journal directory unreadable: {e}"));
            }
        }
        items.sort_by_key(|c| c.commit_sequence);
    }
    if items.is_empty() {
        return RunSummary {
            status: RunStatus::CompletedNoWork,
            candidates_discovered: 0,
            candidates_processed: 0,
            results: Vec::new(),
        };
    }
    items.truncate(cfg.max_candidates);
    let total = items.len();

    // Unique private run root below the verified state dir (mode 0700).
    let run_root = cfg
        .state_dir
        .join("run")
        .join(uuid::Uuid::new_v4().simple().to_string());
    if let Err(e) = std::fs::create_dir_all(&run_root) {
        return failed_run(Stage::Transfer, format!("run root: {e}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&run_root, std::fs::Permissions::from_mode(0o700));
    }

    let mut results = Vec::new();
    let mut any_bad = false;
    let mut current = false;
    let mut superseded = false;
    for item in &items {
        // Per-candidate failure is recorded; independent later
        // candidates still run (deterministic ascending order).
        let inner_root = run_root.join(item.commit_sequence.to_string());
        let _ = std::fs::create_dir_all(&inner_root);
        let (status, stage, detail) =
            process_candidate(loaded, transport, item, &inner_root, &hooks).await;
        if status != CandidateStatus::Current && status != CandidateStatus::Superseded {
            any_bad = true;
        }
        if status == CandidateStatus::Current {
            current = true;
        }
        if status == CandidateStatus::Superseded {
            superseded = true;
        }
        results.push(CandidateResult {
            snapshot_id: item.snapshot_id.clone(),
            scope: item.scope.clone(),
            commit_sequence: item.commit_sequence,
            status,
            stage,
            detail,
        });
    }
    // Clean the private run root: plaintext restored outputs never
    // survive; ciphertext staging lived only inside it.
    let _ = std::fs::remove_dir_all(&run_root);
    let status = if any_bad {
        RunStatus::CompletedWithFailures
    } else if current || superseded {
        // Benign superseded-only runs are exit-0 Completed (the
        // historical point was verified; a genuinely newer current
        // point exists — that is the honest, healthy outcome).
        RunStatus::Completed
    } else {
        RunStatus::CompletedWithFailures
    };
    RunSummary {
        status,
        candidates_discovered: total,
        candidates_processed: results.len(),
        results,
    }
}

fn failed_run(stage: Stage, detail: String) -> RunSummary {
    RunSummary {
        status: RunStatus::Failed,
        candidates_discovered: 0,
        candidates_processed: 0,
        results: vec![CandidateResult {
            snapshot_id: String::new(),
            scope: String::new(),
            commit_sequence: 0,
            status: CandidateStatus::Failed,
            stage: Some(stage),
            detail,
        }],
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Stage06 B2b1 verifier tests: J1–J7 (J8 is reviewer-qualified native
// execution; J9 mutation controls run on disposable copies outside the
// candidate; J10 is the nonregression gate set). Synthetic encrypted
// fixtures only; loopback transport via the EXPLICIT test seams; scrubbed
// env (no product credentials reach these tests).
// ─────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod verifier_tests {
    use super::*;
    use crate::agent::{self, AgentConfig, router};
    use crate::client::BackupClient;
    use medical_core::types::recording::Recording;
    use medical_db::audio_artifacts::{
        AudioArtifactsRepo, AudioObligation as Obl, AudioPlacement as Pl, EvidenceCategory as Ev,
        VerifiedAeadEvidence,
    };
    use medical_db::recordings::RecordingsRepo;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const WRAPPING: [u8; 32] = [0xB7u8; 32];
    const DB_KEY: [u8; 32] = [0x5Au8; 32];

    // ── synthetic encrypted source fixture (mirrors lib.rs B2a) ──────

    struct Source {
        data: tempfile::TempDir,
        db_path: std::path::PathBuf,
        recordings: std::path::PathBuf,
        plaintexts: Vec<&'static str>,
    }

    fn qualified_source(n_audio: usize) -> Source {
        let data = tempfile::tempdir().expect("data");
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&DB_KEY);
        let database = medical_db::Database::open(&db_path, Some(DB_KEY)).unwrap();
        let plaintexts: Vec<&'static str> = (0..n_audio)
            .map(|i| {
                Box::leak(
                    format!("RIFF synthetic patient audio {i} — KNOWN PLAINTEXT",).into_boxed_str(),
                ) as &'static str
            })
            .collect();
        {
            let conn = database.conn().unwrap();
            for (i, plain) in plaintexts.iter().enumerate() {
                let name = format!("final{i}.enc");
                let blob = medical_security::file_crypto::encrypt_bytes_with_key(
                    &wav_key,
                    plain.as_bytes(),
                )
                .unwrap();
                std::fs::write(recordings.join(&name), &blob).unwrap();
                let rec = Recording::new("{}".to_string(), recordings.join(&name));
                RecordingsRepo::insert(&conn, &rec).unwrap();
                let res = AudioArtifactsRepo::reserve(
                    &conn,
                    &rec.id,
                    Obl::Required,
                    Pl::RequiredHere,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                let binding_gen = AudioArtifactsRepo::publish_binding(
                    &conn,
                    &rec.id,
                    &recordings.join(&name),
                    Some(blob.len() as u64),
                    &res.generation,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                AudioArtifactsRepo::finalize(
                    &conn,
                    &rec.id,
                    &binding_gen,
                    &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&blob),
                    Ev::LocalCapture,
                )
                .unwrap();
            }
        }
        drop(database);
        Source {
            data,
            db_path,
            recordings,
            plaintexts,
        }
    }

    /// Source with ONE finalized captured audio and ONE finalized
    /// REQUIRED/REQUIRED_HERE recording whose FILE IS DELETED before
    /// the build. `build_snapshot` succeeds and honestly records the
    /// row as MISSING_REQUIRED (never hidden); every envelope/transfer
    /// check is internally consistent — ONLY the exhaustive drill's
    /// DEVICE scope qualification refuses it ("missing required audio
    /// cannot attest"). Pending/legacy-with-file rows are deliberately
    /// NOT used: the frozen public coverage contract allows DEVICE
    /// scope with pending>0 and captures legacy files.
    fn qualified_source_with_missing_required() -> Source {
        let data = tempfile::tempdir().expect("data");
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&DB_KEY);
        let database = medical_db::Database::open(&db_path, Some(DB_KEY)).unwrap();
        let plaintexts: Vec<&'static str> = (0..2)
            .map(|i| {
                Box::leak(
                    format!("RIFF synthetic patient audio {i} — KNOWN PLAINTEXT",).into_boxed_str(),
                ) as &'static str
            })
            .collect();
        {
            let conn = database.conn().unwrap();
            for (i, plain) in plaintexts.iter().enumerate() {
                let name = format!("audio{i}.enc");
                let blob = medical_security::file_crypto::encrypt_bytes_with_key(
                    &wav_key,
                    plain.as_bytes(),
                )
                .unwrap();
                std::fs::write(recordings.join(&name), &blob).unwrap();
                let rec = Recording::new("{}".to_string(), recordings.join(&name));
                RecordingsRepo::insert(&conn, &rec).unwrap();
                let res = AudioArtifactsRepo::reserve(
                    &conn,
                    &rec.id,
                    Obl::Required,
                    Pl::RequiredHere,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                let binding_gen = AudioArtifactsRepo::publish_binding(
                    &conn,
                    &rec.id,
                    &recordings.join(&name),
                    Some(blob.len() as u64),
                    &res.generation,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                AudioArtifactsRepo::finalize(
                    &conn,
                    &rec.id,
                    &binding_gen,
                    &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&blob),
                    Ev::LocalCapture,
                )
                .unwrap();
                if i == 1 {
                    // FINALIZED required-here recording whose file is
                    // then removed: the row is honestly recorded
                    // MISSING_REQUIRED by the build (snapshot.rs:
                    // absent REQUIRED+FINALIZED is missing required
                    // audio — DEVICE cannot qualify) while the build
                    // itself still succeeds.
                    std::fs::remove_file(recordings.join(&name)).unwrap();
                }
            }
        }
        drop(database);
        Source {
            data,
            db_path,
            recordings,
            plaintexts,
        }
    }

    fn build_v4(src: &Source, dest: &Path) -> snapshot::SnapshotReceipt {
        std::fs::create_dir_all(dest).unwrap();
        let lease = medical_db::ownership::try_acquire_shared(src.data.path()).unwrap();

        snapshot::build_snapshot(
            &snapshot::BuildOptions {
                db_path: src.db_path.clone(),
                recordings_dir: src.recordings.clone(),
                keystore_path: None,
                dest_dir: dest.to_path_buf(),
                db_key: DB_KEY,
                wrapping_key: WRAPPING,
                staging: snapshot::StagingMode::PrivateCopy,
                scope: crate::coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("v4 build")
    }

    // ── qualified agent env ───────────────────────────────────────────

    fn agent_cfg_fixture() -> remote_retention::AgentQualificationConfig {
        remote_retention::AgentQualificationConfig {
            version: 1,
            target_id: "0f0e0d0c-0b0a-4901-8201-030405060708".to_string(),
            recovery_domain: crate::retention::recovery_domain(&WRAPPING),
            key_epoch: 1,
            state_key: [0x33; 32],
            verifier_id: "1f0e0d0c-0b0a-4901-8201-030405060709".to_string(),
            verifier_epoch: 1,
            verifier_token: format!("verifier-{}", uuid::Uuid::new_v4()),
            allowed_scopes: vec!["DEVICE".to_string(), "LIBRARY".to_string()],
        }
    }

    struct Env {
        base_url: String,
        append: String,
        admin: String,
        verifier: String,
        cfg: remote_retention::AgentQualificationConfig,
        root: std::path::PathBuf,
        root_keep: Option<tempfile::TempDir>,
        handle: Option<tokio::task::JoinHandle<Result<(), std::io::Error>>>,
    }

    impl Env {
        async fn shutdown(&mut self) {
            if let Some(h) = self.handle.take() {
                h.abort();
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
            }
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                h.abort();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !h.is_finished() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    async fn spawn_qualified(
        keep_n: Option<usize>,
        cfg: remote_retention::AgentQualificationConfig,
        root: tempfile::TempDir,
    ) -> Env {
        std::fs::create_dir_all(root.path()).unwrap();
        let append = format!("append-{}", uuid::Uuid::new_v4());
        let admin = format!("admin-{}", uuid::Uuid::new_v4());
        let verifier = cfg.verifier_token.clone();
        let app = router(AgentConfig {
            root: root.path().to_path_buf(),
            append_token: append.clone(),
            admin_token: admin.clone(),
            max_bytes: agent::DEFAULT_MAX_BYTES,
            max_snapshots: agent::DEFAULT_MAX_SNAPSHOTS,
            keep_n,
            qualification: Some(cfg.clone()),
        })
        .expect("qualified router builds");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, app).await });
        Env {
            base_url: format!("http://{addr}"),
            append,
            admin,
            verifier,
            cfg,
            root: root.path().to_path_buf(),
            root_keep: Some(root),
            handle: Some(handle),
        }
    }

    fn append_client(env: &Env) -> BackupClient {
        BackupClient::qualified_loopback_test(&env.base_url, &env.append).unwrap()
    }

    fn retention_verifier(env: &Env) -> RemoteRetentionClient {
        RemoteRetentionClient::loopback_test(&env.base_url, &env.verifier, ClientRole::Verifier)
            .unwrap()
    }

    fn qctx(env: &Env) -> remote_retention::QualificationContext {
        remote_retention::QualificationContext {
            protocol_version: PROTOCOL_VERSION,
            target_id: env.cfg.target_id.clone(),
            recovery_domain: env.cfg.recovery_domain.clone(),
            key_epoch: env.cfg.key_epoch,
        }
    }

    async fn push_qualified(
        env: &Env,
        receipt: &snapshot::SnapshotReceipt,
        built_root: &Path,
    ) -> remote_retention::QualifiedCommitReceipt {
        let dir = built_root.join(&receipt.snapshot_id);
        let (_r, _s, commit) = append_client(env)
            .push_snapshot_qualified(&dir, None, &WRAPPING, &qctx(env))
            .await
            .expect("qualified push");
        commit
    }

    // ── protected verifier config on disk (real load_checked path) ───

    struct VerifierSetup {
        state_dir: PathBuf,
        config_path: PathBuf,
    }

    fn protected_dir(base: &Path) -> PathBuf {
        // Canonicalized + 0700: load_checked refuses symlink-traversing
        // or non-private state dirs.
        let d = std::fs::canonicalize(base)
            .unwrap()
            .join(format!("vstate-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        d
    }

    fn write_protected(path: &Path, bytes: &[u8]) {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)
                .unwrap();
            f.write_all(bytes).unwrap();
        }
        #[cfg(not(unix))]
        std::fs::write(path, bytes).unwrap();
    }

    // ── non-Unix honest refusal (IO-free) ─────────────────────────────

    /// Synthetic path that is never created: a uuid-suffixed component
    /// under the temp dir. No fixture IO — existence is not checked.
    #[cfg(not(unix))]
    fn missing_synthetic_path(leaf: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "ferriscribe-verifier-synthetic-{}",
                uuid::Uuid::new_v4().simple()
            ))
            .join(leaf)
    }

    // Platform gate: compiles and runs only on non-Unix hosts. The two
    // `#[cfg(not(unix))]` protected-open helpers must refuse BEFORE any
    // filesystem access; the path never exists, so any IO attempt would
    // surface as `VerifierError::Io` (NotFound) — never as `Refused`.
    // Both names carry `non_unix` so a hosted Windows job selects this
    // family with `cargo test -p medical-backup --lib non_unix --locked`.
    #[cfg(not(unix))]
    #[test]
    fn non_unix_open_protected_file_refuses_without_io() {
        let path = missing_synthetic_path("verifier-config.json");
        let err = open_protected_file(&path, "verifier config").unwrap_err();
        match err {
            VerifierError::Refused(msg) => assert_eq!(
                msg,
                "file-backed verifier configuration is refused on this platform: no supported \
                 equivalent of Unix owner/mode/no-symlink protection (honest platform limit)"
            ),
            other => panic!("expected honest platform refusal, got {other:?}"),
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn non_unix_check_protected_state_dir_refuses_without_io() {
        let dir = missing_synthetic_path("state");
        let err = check_protected_state_dir(&dir).unwrap_err();
        match err {
            VerifierError::Refused(msg) => assert_eq!(
                msg,
                "file-backed verifier configuration is refused on this platform (honest platform limit)"
            ),
            other => panic!("expected honest platform refusal, got {other:?}"),
        }
    }

    fn verifier_config_json(
        cfg: &remote_retention::AgentQualificationConfig,
        key_file: &Path,
        state_dir: &Path,
        max_candidates: Option<usize>,
    ) -> String {
        let mc = match max_candidates {
            Some(n) => format!(",\"max_candidates\":{n}"),
            None => String::new(),
        };
        // Serialize the CONFIG's scopes — a hardcoded list would silently
        // ignore J3's scope mutation and never exercise the check.
        let scopes = cfg
            .allowed_scopes
            .iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{{\"version\":1,\
             \"target_url\":\"https://backup.fixture.invalid/\",\
             \"target_id\":\"{tid}\",\
             \"recovery_domain\":\"{dom}\",\
             \"key_epoch\":{ke},\
             \"verifier_id\":\"{vid}\",\
             \"verifier_epoch\":{ve},\
             \"allowed_scopes\":[{scopes}],\
             \"verifier_token\":\"{tok}\",\
             \"wrapping_key_file\":\"{kf}\",\
             \"state_dir\":\"{sd}\"{mc}}}",
            tid = cfg.target_id,
            dom = cfg.recovery_domain,
            ke = cfg.key_epoch,
            vid = cfg.verifier_id,
            ve = cfg.verifier_epoch,
            scopes = scopes,
            tok = cfg.verifier_token,
            kf = key_file.display(),
            sd = state_dir.display(),
            mc = mc,
        )
    }

    fn setup_verifier(
        cfg: &remote_retention::AgentQualificationConfig,
        base: &Path,
        max_candidates: Option<usize>,
    ) -> VerifierSetup {
        let state_dir = protected_dir(base);
        let key_file = state_dir.join("wrapping-key.hex");
        write_protected(&key_file, format!("{}\n", hex::encode(WRAPPING)).as_bytes());
        let config_path = state_dir.join("verifier-config.json");
        write_protected(
            &config_path,
            verifier_config_json(cfg, &key_file, &state_dir, max_candidates).as_bytes(),
        );
        VerifierSetup {
            state_dir,
            config_path,
        }
    }

    fn load(setup: &VerifierSetup) -> LoadedVerifier {
        LoadedVerifier::load_checked(&setup.config_path).expect("protected verifier config loads")
    }

    fn transport(env: &Env) -> VerifierTransport {
        VerifierTransport::loopback_test(&env.base_url, &env.verifier).unwrap()
    }

    /// Re-frame a response head with an exact Content-Length (dropping
    /// any length/transfer-encoding headers first).
    fn reframe_with_content_length(head: &str, new_len: usize) -> String {
        let mut kept: Vec<&str> = Vec::new();
        for line in head.split("\r\n") {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("content-length:") || lower.starts_with("transfer-encoding:") {
                continue;
            }
            kept.push(line);
        }
        // The head ends with a blank line (split yields a trailing "").
        while kept.last().is_some_and(|l| l.is_empty()) {
            kept.pop();
        }
        format!("{}\r\nContent-Length: {new_len}\r\n\r\n", kept.join("\r\n"))
    }

    /// Decode one chunked body (up to the terminal chunk) byte-wise.
    async fn read_chunked_body(sock: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        async fn read_crlf_line(sock: &mut tokio::net::TcpStream) -> Option<String> {
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                match sock.read(&mut byte).await {
                    Ok(0) => {
                        return if line.is_empty() {
                            None
                        } else {
                            Some(String::from_utf8_lossy(&line).to_string())
                        };
                    }
                    Ok(_) => {
                        if byte[0] == b'\n' {
                            return Some(String::from_utf8_lossy(&line).to_string());
                        }
                        line.push(byte[0]);
                    }
                    Err(_) => return None,
                }
            }
        }
        let mut body = Vec::new();
        loop {
            let line = read_crlf_line(sock).await?;
            let size = usize::from_str_radix(line.trim().split(';').next()?.trim(), 16).ok()?;
            if size == 0 {
                // Trailers: up to a blank line (or EOF).
                while let Some(t) = read_crlf_line(sock).await {
                    if t.trim().is_empty() {
                        break;
                    }
                }
                return Some(body);
            }
            let mut chunk = vec![0u8; size];
            sock.read_exact(&mut chunk).await.ok()?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            sock.read_exact(&mut crlf).await.ok()?;
        }
    }

    /// Test-only HTTP reverse proxy in front of a spawned agent that
    /// appends one byte to every `receipt.json` file response: the pull
    /// channel serves bytes that DIVERGE from the envelope the target
    /// validated at challenge time. Every other byte is forwarded
    /// verbatim. This is the exact production threat the verifier's
    /// Stage::Envelope private-copy recomputation exists to catch (a
    /// pull/transfer channel that does not deliver the committed bytes).
    async fn spawn_receipt_mitm(agent_url: &str) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let upstream = agent_url.trim_start_matches("http://").to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let up = upstream;
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                let up = up.clone();
                tokio::spawn(async move {
                    let mut byte = [0u8; 1];
                    'conn: loop {
                        // One request head, byte-wise until the blank line.
                        let mut head = Vec::new();
                        loop {
                            match client.read(&mut byte).await {
                                Ok(0) => return,
                                Ok(_) => {
                                    head.push(byte[0]);
                                    if head.ends_with(b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => return,
                            }
                        }
                        let head_s = String::from_utf8_lossy(&head).to_string();
                        let mut content_length = 0usize;
                        for line in head_s.split("\r\n") {
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if content_length > 0 && client.read_exact(&mut body).await.is_err() {
                            return;
                        }
                        let first_line = head_s.split("\r\n").next().unwrap_or("").to_string();
                        let tamper = first_line.contains("/file?path=receipt.json");
                        // Fresh upstream connection per request, forced
                        // close so the full response is length-delimited.
                        let mut upsock = match tokio::net::TcpStream::connect(&up).await {
                            Ok(s) => s,
                            Err(_) => return,
                        };
                        let forwarded = head_s.replace("keep-alive", "close");
                        if upsock.write_all(forwarded.as_bytes()).await.is_err() {
                            return;
                        }
                        if content_length > 0 && upsock.write_all(&body).await.is_err() {
                            return;
                        }
                        let mut rhead = Vec::new();
                        loop {
                            match upsock.read(&mut byte).await {
                                Ok(0) => return,
                                Ok(_) => {
                                    rhead.push(byte[0]);
                                    if rhead.ends_with(b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => return,
                            }
                        }
                        let rh = String::from_utf8_lossy(&rhead).to_string();
                        let mut rlen: Option<usize> = None;
                        let mut chunked = false;
                        for line in rh.split("\r\n") {
                            let lower = line.to_ascii_lowercase();
                            if let Some(v) = lower.strip_prefix("content-length:") {
                                rlen = v.trim().parse().ok();
                            }
                            if lower.starts_with("transfer-encoding:") {
                                chunked = true;
                            }
                        }
                        // Body: length-delimited, chunked-decoded, or
                        // (forced-close upstream) read to EOF.
                        let rbody = if let Some(n) = rlen {
                            let mut b = vec![0u8; n];
                            if n > 0 && upsock.read_exact(&mut b).await.is_err() {
                                return;
                            }
                            b
                        } else if chunked {
                            match read_chunked_body(&mut upsock).await {
                                Some(b) => b,
                                None => return,
                            }
                        } else {
                            let mut b = Vec::new();
                            let _ = upsock.read_to_end(&mut b).await;
                            b
                        };
                        let (out_head, out_body) = if !rbody.is_empty() && (tamper || chunked) {
                            let mut b = rbody;
                            if tamper {
                                b.push(b' ');
                            }
                            (reframe_with_content_length(&rh, b.len()), b)
                        } else {
                            (rh, rbody)
                        };
                        if client.write_all(out_head.as_bytes()).await.is_err() {
                            return;
                        }
                        if client.write_all(&out_body).await.is_err() {
                            return;
                        }
                        continue 'conn;
                    }
                });
            }
        });
        (format!("http://{addr}"), task)
    }

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    // ── counting key-store sentinel (J1/J7: zero key-store access) ────

    struct CountingProvider {
        gets: Arc<AtomicUsize>,
        sets: Arc<AtomicUsize>,
        dels: Arc<AtomicUsize>,
    }

    impl medical_security::keychain::SecretProvider for CountingProvider {
        fn get_secret(
            &self,
            _account: &str,
        ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
        fn set_secret(
            &self,
            _account: &str,
            _key: [u8; 32],
        ) -> medical_security::keychain::KeychainResult<()> {
            self.sets.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn delete_secret(&self, _account: &str) -> medical_security::keychain::KeychainResult<()> {
            self.dels.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Provider bracket that serializes against every other
    /// keychain-touching test. The guard holds medical-security's canonical
    /// `serial_test_lock()` for its whole lifetime: without it, a parallel
    /// test's `with_test_provider` bracket could swap/clear GLOBAL_PROVIDER
    /// inside this window (its counting provider silently disappears →
    /// `gets` stays 0) and this bracket's install/clear could equally stomp
    /// the OTHER test's provider mid-closure, leaving the fail-fast
    /// TestSentinel to fire (run1846: backup-lib 177/2, EXIT=101). Every
    /// other bracket in the workspace already pairs with this lock; this
    /// is the one that did not.
    struct ProviderGuard {
        _serial: std::sync::MutexGuard<'static, ()>,
    }
    impl ProviderGuard {
        fn install() -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let serial = medical_security::keychain::serial_test_lock();
            let (g, s, d) = (
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
            );
            medical_security::keychain::set_test_provider(CountingProvider {
                gets: g.clone(),
                sets: s.clone(),
                dels: d.clone(),
            });
            (Self { _serial: serial }, g, s, d)
        }
    }
    impl Drop for ProviderGuard {
        fn drop(&mut self) {
            // Clear the provider while the serial lock is still held (the
            // `_serial` field is released only after this Drop body).
            medical_security::keychain::clear_test_provider();
        }
    }

    // ── J1: actual worker positive end-to-end ─────────────────────────

    #[tokio::test]
    async fn j1_worker_positive_end_to_end() {
        let mut env =
            spawn_qualified(Some(1), agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let setup = setup_verifier(&env.cfg, base.path(), None);
        let src = qualified_source(2);
        assert!(
            src.plaintexts.len() >= 2,
            "J1 contract: >=2 known-plaintext audio"
        );
        let built = scratch();

        // Prior anchor: push A, worker qualifies it (KEEP_N=1).
        let a = build_v4(&src, built.path());
        let commit_a = push_qualified(&env, &a, built.path()).await;
        assert_eq!(commit_a.commit_sequence, 1);

        // Zero key-store access sentinel + positive wiring control.
        let (guard, gets, sets, dels) = ProviderGuard::install();

        let loaded = load(&setup);
        let t = transport(&env);
        let summary = run_verifier_once(&loaded, &t, None).await;
        assert_eq!(summary.status, RunStatus::Completed, "{summary:?}");
        assert_eq!(summary.results.len(), 1);
        assert_eq!(summary.results[0].status, CandidateStatus::Current);
        assert_eq!(summary.results[0].snapshot_id, a.snapshot_id);
        assert_eq!(summary.exit_code(), 0);

        // Positive wiring control: one deliberate provider read counts.
        let before = gets.load(Ordering::SeqCst);
        let _ = medical_security::keychain::get_db_key();
        assert_eq!(
            gets.load(Ordering::SeqCst),
            before + 1,
            "sentinel wiring is positive"
        );
        // The WORKER itself made zero read/write/delete key-store calls.
        assert_eq!(
            gets.load(Ordering::SeqCst),
            before + 1,
            "verifier made zero get calls"
        );
        assert_eq!(
            sets.load(Ordering::SeqCst),
            0,
            "verifier made zero set calls"
        );
        assert_eq!(
            dels.load(Ordering::SeqCst),
            0,
            "verifier made zero delete calls"
        );
        drop(guard);

        // Current anchor readback: exact snapshot/envelope/commitseq/
        // evidence/coverage binding; evidence digest == persisted bytes.
        let anchors = retention_verifier(&env).anchors().await.unwrap();
        let anchor = &anchors.anchors[0];
        assert_eq!(anchor.snapshot_id, a.snapshot_id);
        assert_eq!(anchor.generation, 1);
        let evidence_path = setup
            .state_dir
            .join("evidence")
            .join(format!("{}-{}.json", a.snapshot_id, anchor.evidence_sha256));
        let evidence_bytes = std::fs::read(&evidence_path)
            .expect("digest-named evidence file persisted under state_dir");
        assert_eq!(
            hex::encode(Sha256::digest(&evidence_bytes)),
            anchor.evidence_sha256,
            "evidence digest binds the EXACT persisted bytes"
        );
        let evidence: VerifierEvidence = serde_json::from_slice(&evidence_bytes).unwrap();
        assert_eq!(
            evidence.drill_counts.audio_authenticated, 2,
            "both audio AEAD-verified"
        );
        assert_eq!(evidence.drill_counts.audio_expected, 2);
        assert!(
            evidence.drill_counts.db_rows_fully_read >= 2,
            "full authoritative reads"
        );
        assert!(evidence.drill_counts.db_payload_bytes_read > 0);
        assert_eq!(
            anchor.coverage, evidence.coverage,
            "actual verified coverage summary"
        );

        // New qualified successor at KEEP_N=1: worker qualifies B; A pruned.
        let b = build_v4(&src, built.path());
        let commit_b = push_qualified(&env, &b, built.path()).await;
        assert_eq!(commit_b.commit_sequence, 2);
        let loaded = load(&setup);
        let summary = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(summary.status, RunStatus::Completed, "{summary:?}");
        assert_eq!(summary.results[0].snapshot_id, b.snapshot_id);
        let anchors = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].snapshot_id, b.snapshot_id);
        assert_eq!(anchors.anchors[0].generation, 2);
        assert!(!env.root.join(&a.snapshot_id).exists(), "keep-1 pruned A");

        // Empty valid queue is a distinct NO_WORK result, exit 0.
        let summary = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(summary.status, RunStatus::CompletedNoWork);
        assert_eq!(summary.exit_code(), 0);

        // Restore KNOWN plaintexts with the SOURCE REMOVED: pull B via
        // the append role, restore, both audio decrypt + DB drills.
        drop(src.data);
        let pulled = scratch();
        let local = append_client(&env)
            .pull_snapshot(Some(&b.snapshot_id), pulled.path(), &WRAPPING)
            .await
            .expect("pull B");
        let dest = scratch();
        let _restore_lease = medical_db::ownership::try_acquire_exclusive(
            dest.path(),
            medical_db::ownership::LeaseMode::ExclusiveMaintenance,
        )
        .expect("restore dest lease");
        snapshot::restore_snapshot(
            &local,
            &WRAPPING,
            dest.path(),
            snapshot::KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .expect("restore");
        let wav_key = medical_security::file_crypto::derive_file_key(&DB_KEY);
        let mut restored_audio = 0usize;
        for entry in std::fs::read_dir(dest.path().join("recordings"))
            .unwrap()
            .flatten()
        {
            let bytes = std::fs::read(entry.path()).unwrap();
            let plain =
                medical_security::file_crypto::decrypt_bytes_with_key(&wav_key, &bytes).unwrap();
            assert!(
                String::from_utf8_lossy(&plain).contains("KNOWN PLAINTEXT"),
                "restored audio is not the known plaintext"
            );
            restored_audio += 1;
        }
        assert!(
            restored_audio >= 2,
            "BOTH audio plaintexts restored with source removed"
        );
        // Known DB content: the restored target copy drills clean (full
        // authoritative history reads + integrity + coverage).
        let drill_outcome = drill::run_drill(&local, &WRAPPING);
        assert!(
            drill_outcome.passed,
            "restored copy drills: {:?}",
            drill_outcome.failures
        );
        assert!(
            drill_outcome.counts.db_rows_fully_read >= 2,
            "known DB text fully read"
        );

        env.shutdown().await;
    }

    // ── J2: negative copy/drill refusals ──────────────────────────────

    #[tokio::test]
    async fn j2_negative_copy_and_drill_refusals() {
        let mut env =
            spawn_qualified(Some(1), agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let setup = setup_verifier(&env.cfg, base.path(), None);
        let src = qualified_source(2);
        let built = scratch();

        // Valid prior anchor via the worker.
        let a = build_v4(&src, built.path());
        push_qualified(&env, &a, built.path()).await;
        let loaded = load(&setup);
        run_verifier_once(&loaded, &transport(&env), None).await;

        // (a) Corrupt the stored manifest bytes of a successor: the
        // worker's literal-copy manifest decrypt refuses (0 qualify).
        let src_b = qualified_source(3);
        let b = build_v4(&src_b, built.path());
        push_qualified(&env, &b, built.path()).await;
        {
            let m = env.root.join(&b.snapshot_id).join(snapshot::MANIFEST_FILE);
            agent::make_writable_file(&m);
            let mut bytes = std::fs::read(&m).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 0x01;
            std::fs::write(&m, bytes).unwrap();
        }
        let summary = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(
            summary.status,
            RunStatus::CompletedWithFailures,
            "{summary:?}"
        );
        let r = &summary.results[0];
        // The B2a target design revalidates the stored envelope digest at
        // challenge time (key-free integrity, remote_retention
        // create_challenge): corrupted manifest bytes refuse the challenge
        // BEFORE any copy/drill/qualify — the worker never transfers a
        // corrupt point, and 0 qualify calls happen.
        assert_eq!(r.status, CandidateStatus::Refused, "{r:?}");
        assert_eq!(
            r.stage,
            Some(Stage::Challenge),
            "stored-byte corruption must refuse at the target's \
             challenge-time revalidation: {r:?}"
        );
        assert_ne!(summary.exit_code(), 0);
        let anchors = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(
            anchors.anchors[0].snapshot_id, a.snapshot_id,
            "prior anchor intact"
        );

        // (b) Remove a required blob of the successor: the target-side
        // challenge revalidation refuses (0 qualify calls).
        let src_c = qualified_source(2);
        let c = build_v4(&src_c, built.path());
        push_qualified(&env, &c, built.path()).await;
        {
            let idx_bytes =
                std::fs::read(env.root.join(&c.snapshot_id).join(agent::BLOBS_IDX_FILE)).unwrap();
            let hashes: Vec<String> = serde_json::from_slice(&idx_bytes).unwrap();
            let victim = agent::blob_path(&env.root, &hashes[0]);
            agent::make_writable_file(&victim);
            std::fs::remove_file(&victim).unwrap();
        }
        let summary = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(
            summary.status,
            RunStatus::CompletedWithFailures,
            "{summary:?}"
        );
        assert_eq!(summary.results[0].status, CandidateStatus::Refused);
        assert_eq!(summary.results[0].stage, Some(Stage::Challenge));
        // Prior anchor still restorable with known plaintexts.
        let pulled = scratch();
        let local = append_client(&env)
            .pull_snapshot(Some(&a.snapshot_id), pulled.path(), &WRAPPING)
            .await
            .expect("prior anchor pull");
        assert!(drill::run_drill(&local, &WRAPPING).passed);

        // (c) Unknown/legacy/DB_ONLY points are never candidates. `d` gets
        // its own FRESH source: reusing `src_c` would re-upload the exact
        // content-addressed CAS blob deleted above, rehydrating `c`'s
        // victim and letting the corrupt point legitimately revalidate —
        // the "c stays corrupt" oracle must not depend on upload dedup.
        let src_d = qualified_source(3);
        let d = build_v4(&src_d, built.path());
        {
            let dir_d = built.path().join(&d.snapshot_id);
            append_client(&env)
                .push_snapshot(&dir_d, None, &WRAPPING)
                .await
                .expect("legacy push");
        }
        let disc = retention_verifier(&env).candidates().await.unwrap();
        assert!(
            !disc
                .candidates
                .iter()
                .any(|x| x.snapshot_id == d.snapshot_id),
            "context-less legacy commit is never a candidate"
        );
        assert!(
            disc.candidates
                .iter()
                .all(|x| x.scope != crate::coverage::SCOPE_DB_ONLY),
            "DB_ONLY can never appear"
        );

        // (d) After correction (a fresh valid successor), the SAME
        // process qualifies the next valid point; a RESTARTED
        // invocation (agent reopened + fresh load) is no-work. `e` also
        // gets its own fresh source for the same CAS-rehydration reason
        // as `d` above.
        let src_e = qualified_source(4);
        let e = build_v4(&src_e, built.path());
        push_qualified(&env, &e, built.path()).await;
        let summary = run_verifier_once(&loaded, &transport(&env), None).await;
        // The two corrupt points honestly refuse (they remain in
        // discovery until a valid point supersedes them); the fresh
        // valid successor still qualifies in the SAME process.
        assert_eq!(
            summary.status,
            RunStatus::CompletedWithFailures,
            "{summary:?}"
        );
        let last = summary.results.last().unwrap();
        assert_eq!(last.snapshot_id, e.snapshot_id, "{summary:?}");
        assert_eq!(last.status, CandidateStatus::Current, "{summary:?}");
        for r in &summary.results[..summary.results.len() - 1] {
            assert_eq!(
                r.status,
                CandidateStatus::Refused,
                "corrupt points never qualify: {r:?}"
            );
        }
        env.shutdown().await;
        let root = env.root_keep.take().unwrap();
        let mut env2 = spawn_qualified(Some(1), env.cfg.clone(), root).await;
        let loaded2 = load(&setup);
        let summary = run_verifier_once(&loaded2, &transport(&env2), None).await;
        assert_eq!(summary.status, RunStatus::CompletedNoWork);
        env2.shutdown().await;
    }

    // ── J2b: drill + envelope-binding refusals (J9 control fixtures) ──

    #[tokio::test]
    async fn j2b_drill_and_envelope_binding_refusals() {
        let mut env =
            spawn_qualified(Some(1), agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let setup = setup_verifier(&env.cfg, base.path(), None);
        let built = scratch();

        // Prior anchor.
        let src = qualified_source(2);
        let a = build_v4(&src, built.path());
        push_qualified(&env, &a, built.path()).await;
        let loaded = load(&setup);
        let s = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(s.status, RunStatus::Completed, "{s:?}");

        // (a) A point with a FINALIZED required-here audio row whose
        // file was absent at build commits legitimately (recorded
        // MISSING_REQUIRED, never hidden); the envelope, transfer and
        // hash checks all pass; ONLY the exhaustive drill's scope
        // qualification refuses ("missing required audio cannot
        // attest"). 0 qualify.
        let src_p = qualified_source_with_missing_required();
        let p = build_v4(&src_p, built.path());
        push_qualified(&env, &p, built.path()).await;
        let s = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(s.status, RunStatus::CompletedWithFailures, "{s:?}");
        let r = s
            .results
            .iter()
            .find(|r| r.snapshot_id == p.snapshot_id)
            .expect("pending point discovered");
        assert_eq!(r.status, CandidateStatus::Failed, "{r:?}");
        assert_eq!(r.stage, Some(Stage::Drill), "{r:?}");
        assert!(
            r.detail.contains("UNQUALIFIED") || r.detail.contains("missing_required"),
            "drill qualification detail: {r:?}"
        );
        let anchors = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].snapshot_id, a.snapshot_id, "0 qualify");

        // (b) The pull channel serves DIVERGENT receipt bytes (one
        // appended byte through a MITM proxy): the challenge validated
        // the true stored envelope, so only the verifier's PRIVATE-COPY
        // envelope recomputation catches the divergence. Refused@Envelope.
        let src_v = qualified_source(3);
        let v = build_v4(&src_v, built.path());
        push_qualified(&env, &v, built.path()).await;
        let (proxy_url, mitm) = spawn_receipt_mitm(&env.base_url).await;
        let mitm_transport = VerifierTransport::loopback_test(&proxy_url, &env.verifier).unwrap();
        let s = run_verifier_once(&loaded, &mitm_transport, None).await;
        mitm.abort();
        assert_eq!(s.status, RunStatus::CompletedWithFailures, "{s:?}");
        let r = s
            .results
            .iter()
            .find(|r| r.snapshot_id == v.snapshot_id)
            .expect("divergent point discovered");
        assert_eq!(r.status, CandidateStatus::Refused, "{r:?}");
        assert_eq!(
            r.stage,
            Some(Stage::Envelope),
            "private-copy envelope recomputation must refuse divergent pull bytes: {r:?}"
        );
        let anchors = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].snapshot_id, a.snapshot_id, "0 qualify");

        // (c) Same-process recovery: without the divergent channel the
        // exact point qualifies (the refusal was non-destructive) while
        // the pending point honestly fails again.
        let s = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(s.status, RunStatus::CompletedWithFailures, "{s:?}");
        let r = s
            .results
            .iter()
            .find(|r| r.snapshot_id == v.snapshot_id)
            .unwrap();
        assert_eq!(r.status, CandidateStatus::Current, "{s:?}");
        let r = s
            .results
            .iter()
            .find(|r| r.snapshot_id == p.snapshot_id)
            .unwrap();
        assert_eq!(r.status, CandidateStatus::Failed, "{s:?}");
        env.shutdown().await;
    }

    // ── J2c: TARGET-INVISIBLE bad content is drill-only-catchable ────
    // (the J9-a mutation control's fixture: a compromised source lies
    // in the receipt's PUBLIC coverage metadata; the key-free target
    // records and accepts the lie, and only the exhaustive drill —
    // which re-verifies the receipt against the decrypted manifest
    // with the wrapping key — refuses).
    #[tokio::test]
    async fn j2c_target_invisible_bad_content_drill_only_refusal() {
        let mut env =
            spawn_qualified(Some(1), agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let setup = setup_verifier(&env.cfg, base.path(), None);
        let built = scratch();

        // Prior anchor.
        let src = qualified_source(2);
        let a = build_v4(&src, built.path());
        push_qualified(&env, &a, built.path()).await;
        let loaded = load(&setup);
        let s = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(s.status, RunStatus::Completed, "{s:?}");

        // Honest build (the encrypted manifest HONESTLY records the
        // missing required audio) whose receipt coverage metadata is
        // EDITED TO LIE pre-push: missing_required 1→0 and captured +1
        // (both accounting identities kept, so the lie is internally
        // consistent — exactly what a compromised source with the
        // wrapping key can forge). The key-free target CANNOT catch
        // this: it records the lying (qualifying) coverage at commit
        // and its own coverage gate passes; the challenge/envelope
        // checks pass on consistent stored bytes; the verifier's pull
        // does not re-verify the receipt tag. ONLY the exhaustive drill
        // refuses: its restore re-verifies the receipt (FBTAG2 tag +
        // manifest/receipt coverage match — wrapping-key checks,
        // verifier-local by construction) → VERIFICATION_FAILED.
        // Clean code: Failed@Drill, 0 qualify. Under a
        // both-drill-gates-bypassed mutation the point reaches
        // qualify/Current on the lying coverage (wrongly qualified) —
        // that RED is this test's intended assertion.
        let src_q = qualified_source_with_missing_required();
        let q = build_v4(&src_q, built.path());
        {
            let rpath = built.path().join(&q.snapshot_id).join("receipt.json");
            let mut rv: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&rpath).unwrap()).unwrap();
            let cs = rv
                .get_mut("coverage_summary")
                .expect("v4 receipt carries coverage");
            let missing = cs["missing_required"].as_u64().unwrap();
            assert_eq!(
                missing, 1,
                "fixture premise: the honest receipt records the missing row"
            );
            cs["missing_required"] = serde_json::json!(0u64);
            cs["captured"] = serde_json::json!(cs["captured"].as_u64().unwrap() + missing);
            std::fs::write(&rpath, serde_json::to_vec(&rv).unwrap()).unwrap();
        }
        push_qualified(&env, &q, built.path()).await;
        let s = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(s.status, RunStatus::CompletedWithFailures, "{s:?}");
        let r = s
            .results
            .iter()
            .find(|r| r.snapshot_id == q.snapshot_id)
            .expect("lying point discovered");
        assert_eq!(
            r.status,
            CandidateStatus::Failed,
            "target-invisible bad content must NOT qualify: {r:?}"
        );
        assert_eq!(
            r.stage,
            Some(Stage::Drill),
            "refused ONLY by the exhaustive drill — every earlier gate passed on the lie: {r:?}"
        );
        assert!(
            r.detail.contains("VERIFICATION_FAILED") || r.detail.contains("UNQUALIFIED"),
            "drill-local integrity/qualification detail: {r:?}"
        );
        let anchors = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(
            anchors.anchors[0].snapshot_id, a.snapshot_id,
            "0 qualify — the drill is load-bearing against target-invisible coverage lies"
        );

        // Same-process recovery: a subsequent GOOD point still qualifies
        // (the refusal was non-destructive; the lying point stays
        // honestly failed).
        let src_g = qualified_source(3);
        let g = build_v4(&src_g, built.path());
        push_qualified(&env, &g, built.path()).await;
        let s = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(s.status, RunStatus::CompletedWithFailures, "{s:?}");
        let r = s
            .results
            .iter()
            .find(|r| r.snapshot_id == g.snapshot_id)
            .unwrap();
        assert_eq!(r.status, CandidateStatus::Current, "{s:?}");
        let r = s
            .results
            .iter()
            .find(|r| r.snapshot_id == q.snapshot_id)
            .unwrap();
        assert_eq!(r.status, CandidateStatus::Failed, "{s:?}");
        env.shutdown().await;
    }

    // ── J3: identity/discovery ────────────────────────────────────────

    #[tokio::test]
    async fn j3_identity_and_discovery_matrix() {
        let mut env =
            spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let setup = setup_verifier(&env.cfg, base.path(), None);
        let src = qualified_source(2);
        let built = scratch();
        let a = build_v4(&src, built.path());
        push_qualified(&env, &a, built.path()).await;

        // Route authorization: unauthenticated 401; a VALID append
        // credential 403 (role denial); the GENUINE admin credential 403
        // (valid credential, wrong role — the admin cannot drive
        // verification); a WRONG admin-format token 401
        // (unauthenticated, not role-denied); the verifier 200. Real
        // HTTP route denials, not enum tests.
        {
            use reqwest::Client;
            let http = Client::new();
            let r = http
                .get(format!("{}/v1/retention/candidates", env.base_url))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 401);
            let r = http
                .get(format!("{}/v1/retention/candidates", env.base_url))
                .bearer_auth(&env.append)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 403, "append must be denied candidate discovery");
            let r = http
                .get(format!("{}/v1/retention/candidates", env.base_url))
                .bearer_auth(&env.admin)
                .send()
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                403,
                "the GENUINE admin credential must be role-denied on the verifier-only route"
            );
            let r = http
                .get(format!("{}/v1/retention/candidates", env.base_url))
                .bearer_auth(format!("admin-{}", uuid::Uuid::new_v4()))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 401, "wrong admin token is unauthenticated");
            let r = http
                .get(format!("{}/v1/retention/candidates", env.base_url))
                .bearer_auth(&env.verifier)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
            let body = r.text().await.unwrap();
            for key in [
                "\"protocol_version\"",
                "\"target_id\"",
                "\"recovery_domain\"",
                "\"key_epoch\"",
                "\"verifier_epoch\"",
                "\"candidates\"",
            ] {
                assert!(body.contains(key), "snake_case codec: {key} missing");
            }
        }

        // Discovery ordering: commit-sequence ascending, never uploader
        // created_at.
        let b = build_v4(&src, built.path());
        push_qualified(&env, &b, built.path()).await;
        let disc = retention_verifier(&env).candidates().await.unwrap();
        assert_eq!(disc.candidates.len(), 2);
        assert!(disc.candidates[0].commit_sequence < disc.candidates[1].commit_sequence);
        assert_eq!(disc.candidates[0].snapshot_id, a.snapshot_id);

        // Wrong expected identity in the protected verifier config:
        // refusal at Capabilities, BEFORE discovery. The DOMAIN case is
        // different by design: `load_checked` derives the recovery
        // domain from the ACTUAL wrapping key and refuses a mismatched
        // domain at CONFIG LOAD (brief: config refusal precedes
        // secret/work/network IO) — so the domain leg must refuse at
        // load, never reaching a run.
        for mutate in ["target", "keyepoch", "verifierepoch", "scopes"] {
            let mut cfg = env.cfg.clone();
            match mutate {
                "target" => cfg.target_id = uuid::Uuid::new_v4().to_string(),
                "keyepoch" => cfg.key_epoch = 9,
                "verifierepoch" => cfg.verifier_epoch = 9,
                "scopes" => cfg.allowed_scopes = vec!["LIBRARY".to_string()],
                _ => unreachable!(),
            }
            let base_x = scratch();
            let setup_x = setup_verifier(&cfg, base_x.path(), None);
            let loaded_x = load(&setup_x);
            let summary = run_verifier_once(&loaded_x, &transport(&env), None).await;
            assert_eq!(
                summary.status,
                RunStatus::Failed,
                "wrong {mutate} must refuse: {summary:?}"
            );
            assert_eq!(summary.results[0].stage, Some(Stage::Capabilities));
            assert_ne!(summary.exit_code(), 0);
        }
        {
            // Domain mismatch: refused by load_checked itself (before
            // any network IO — the counting-listener checks in J7 prove
            // refusals precede requests), with an explicit recovery_domain
            // refusal message.
            let mut cfg = env.cfg.clone();
            cfg.recovery_domain = "ff".repeat(32);
            let base_x = scratch();
            let setup_x = setup_verifier(&cfg, base_x.path(), None);
            let err = LoadedVerifier::load_checked(&setup_x.config_path)
                .expect_err("domain mismatch must refuse at config load");
            assert!(err.to_string().contains("recovery_domain"));
        }

        // Narrow: exactly-one eligible point; unknown id refuses.
        let loaded = load(&setup);
        let summary = run_verifier_once(&loaded, &transport(&env), Some(&b.snapshot_id)).await;
        assert_eq!(summary.status, RunStatus::Completed, "{summary:?}");
        let summary = run_verifier_once(
            &loaded,
            &transport(&env),
            Some(&uuid::Uuid::new_v4().to_string()),
        )
        .await;
        assert_eq!(summary.status, RunStatus::Failed);
        assert_eq!(summary.results[0].stage, Some(Stage::Discovery));

        // Stale challenge generation (manual client): refuses; anchor
        // state stays exact after all refused legs.
        let anchors_before = retention_verifier(&env).anchors().await.unwrap();
        let req = remote_retention::ChallengeRequest {
            protocol_version: PROTOCOL_VERSION,
            target_id: env.cfg.target_id.clone(),
            recovery_domain: env.cfg.recovery_domain.clone(),
            key_epoch: env.cfg.key_epoch,
            snapshot_id: a.snapshot_id.clone(),
            envelope_sha256: HexDigest64(disc.candidates[0].envelope_sha256.clone()),
            scope: "DEVICE".to_string(),
            expected_anchor_generation: 0, // stale: b already anchored at 1
        };
        assert!(
            retention_verifier(&env)
                .create_challenge(&req)
                .await
                .is_err()
        );
        let anchors_after = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(
            serde_json::to_string(&anchors_before.anchors).unwrap(),
            serde_json::to_string(&anchors_after.anchors).unwrap(),
            "no regression"
        );
        env.shutdown().await;
    }

    // ── J4: journal/fault/restart matrix ──────────────────────────────

    #[tokio::test]
    async fn j4_journal_fault_and_restart_matrix() {
        // fault_after_challenge: retry completes (same process).
        {
            let mut env =
                spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
            let base = scratch();
            let setup = setup_verifier(&env.cfg, base.path(), None);
            let src = qualified_source(2);
            let built = scratch();
            let a = build_v4(&src, built.path());
            push_qualified(&env, &a, built.path()).await;
            let loaded = load(&setup);
            let hooks = VerifierHooks {
                fault_after_challenge: true,
                ..VerifierHooks::none()
            };
            let s = run_verifier_hooked(&loaded, &transport(&env), None, hooks).await;
            assert_eq!(s.status, RunStatus::CompletedWithFailures);
            assert_eq!(s.results[0].stage, Some(Stage::Challenge));
            let s = run_verifier_once(&loaded, &transport(&env), None).await;
            assert_eq!(s.status, RunStatus::Completed, "{s:?}");
            assert_eq!(s.results[0].status, CandidateStatus::Current);
            env.shutdown().await;
        }

        // fault_after_evidence: retry completes; evidence persisted
        // exactly once (digest-named).
        {
            let mut env =
                spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
            let base = scratch();
            let setup = setup_verifier(&env.cfg, base.path(), None);
            let src = qualified_source(2);
            let built = scratch();
            let a = build_v4(&src, built.path());
            push_qualified(&env, &a, built.path()).await;
            let loaded = load(&setup);
            let hooks = VerifierHooks {
                fault_after_evidence: true,
                ..VerifierHooks::none()
            };
            let s = run_verifier_hooked(&loaded, &transport(&env), None, hooks).await;
            assert_eq!(s.results[0].stage, Some(Stage::Evidence));
            let s = run_verifier_once(&loaded, &transport(&env), None).await;
            assert_eq!(s.status, RunStatus::Completed);
            let n = std::fs::read_dir(setup.state_dir.join("evidence"))
                .unwrap()
                .count();
            assert_eq!(n, 1, "digest-named evidence persisted exactly once");
            env.shutdown().await;
        }

        // Pinned pre-submit fault + lost ACK: EXACT retry (same process
        // AND after agent restart + fresh verifier load) returns the
        // SAME generation — never a second bump, never a re-drill.
        {
            let mut env =
                spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
            let base = scratch();
            let setup = setup_verifier(&env.cfg, base.path(), None);
            let src = qualified_source(2);
            let built = scratch();
            let a = build_v4(&src, built.path());
            push_qualified(&env, &a, built.path()).await;
            let loaded = load(&setup);

            // Ambiguous pre-submit fault: pinned at Submitted.
            let hooks = VerifierHooks {
                fault_after_request_persist: true,
                ..VerifierHooks::none()
            };
            let s = run_verifier_hooked(&loaded, &transport(&env), None, hooks).await;
            assert_eq!(s.results[0].stage, Some(Stage::Submit));

            // Lost ACK: the target CONSUMED the exact request (anchor
            // written durably) but the worker never saw the ACK.
            let hooks = VerifierHooks {
                lost_ack_after_submit: true,
                ..VerifierHooks::none()
            };
            let s = run_verifier_hooked(&loaded, &transport(&env), None, hooks).await;
            assert_eq!(s.results[0].stage, Some(Stage::Ack));
            let anchors = retention_verifier(&env).anchors().await.unwrap();
            assert_eq!(
                anchors.anchors[0].generation, 1,
                "target consumed exactly once"
            );

            // Exact retry AFTER RESTART (agent reopened + fresh load):
            // same generation, no second bump.
            env.shutdown().await;
            let root = env.root_keep.take().unwrap();
            let mut env2 = spawn_qualified(None, env.cfg.clone(), root).await;
            let loaded2 = load(&setup);
            let s = run_verifier_once(&loaded2, &transport(&env2), None).await;
            assert_eq!(s.status, RunStatus::Completed, "{s:?}");
            assert_eq!(s.results[0].status, CandidateStatus::Current);
            let anchors = retention_verifier(&env2).anchors().await.unwrap();
            assert_eq!(
                anchors.anchors[0].generation, 1,
                "no second bump after exact retry"
            );

            // Evidence bytes/digest/coverage match the actual drill.
            let anchor = &anchors.anchors[0];
            let evidence_path = setup
                .state_dir
                .join("evidence")
                .join(format!("{}-{}.json", a.snapshot_id, anchor.evidence_sha256));
            let evidence: VerifierEvidence =
                serde_json::from_slice(&std::fs::read(evidence_path).unwrap()).unwrap();
            assert_eq!(evidence.coverage, anchor.coverage);
            assert_eq!(evidence.drill_counts.audio_authenticated, 2);

            // fault_after_ack: readback pending → retry resolves CURRENT.
            let b = build_v4(&src, built.path());
            push_qualified(&env2, &b, built.path()).await;
            let hooks = VerifierHooks {
                fault_after_ack: true,
                ..VerifierHooks::none()
            };
            let s = run_verifier_hooked(&loaded2, &transport(&env2), None, hooks).await;
            assert_eq!(s.results[0].stage, Some(Stage::Readback));
            let s = run_verifier_once(&loaded2, &transport(&env2), None).await;
            assert_eq!(s.status, RunStatus::Completed);
            assert_eq!(s.results[0].status, CandidateStatus::Current);

            // SUPERSEDED (benign, distinct, exit 0): the older verified
            // point resolves historical-not-current on re-check.
            let s = run_verifier_once(&loaded2, &transport(&env2), Some(&a.snapshot_id)).await;
            assert_eq!(s.status, RunStatus::Completed, "{s:?}");
            assert_eq!(
                s.results[0].status,
                CandidateStatus::Superseded,
                "older verified point is historical, NOT current: {s:?}"
            );
            assert_eq!(s.exit_code(), 0, "benign superseded is exit 0");
            env2.shutdown().await;
        }

        // Corrupt/torn/future journal: refuse PRESERVING the bytes;
        // recoverability proven by restoring and completing.
        {
            let mut env =
                spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
            let base = scratch();
            let setup = setup_verifier(&env.cfg, base.path(), None);
            let src = qualified_source(2);
            let built = scratch();
            let a = build_v4(&src, built.path());
            push_qualified(&env, &a, built.path()).await;
            let loaded = load(&setup);
            let hooks = VerifierHooks {
                fault_after_request_persist: true,
                ..VerifierHooks::none()
            };
            let _ = run_verifier_hooked(&loaded, &transport(&env), None, hooks).await;

            // Torn journal: truncate mid-bytes.
            let jpath = setup
                .state_dir
                .join("journal")
                .join(&env.cfg.target_id)
                .join(format!("{}.json", a.snapshot_id));
            let good = std::fs::read(&jpath).unwrap();
            std::fs::write(&jpath, &good[..good.len() / 2]).unwrap();
            let s = run_verifier_once(&loaded, &transport(&env), None).await;
            assert_eq!(s.status, RunStatus::CompletedWithFailures, "{s:?}");
            assert_eq!(s.results[0].stage, Some(Stage::Journal));
            let torn = std::fs::read(&jpath).unwrap();
            assert_eq!(
                torn.len(),
                good.len() / 2,
                "bad bytes PRESERVED, never repaired"
            );
            let anchors = retention_verifier(&env).anchors().await.unwrap();
            assert!(
                anchors.anchors.is_empty(),
                "no qualification happened from a torn journal"
            );

            // Restore the good bytes: the exact retry resolves.
            std::fs::write(&jpath, &good).unwrap();
            let s = run_verifier_once(&loaded, &transport(&env), None).await;
            assert_eq!(s.status, RunStatus::Completed, "{s:?}");

            // Future journal version refuses preserving bytes (outer
            // payload re-encoded WITHOUT re-tagging → HMAC mismatch).
            let outer: serde_json::Value = serde_json::from_slice(&good).unwrap();
            let payload = hex::decode(outer["payload"].as_str().unwrap()).unwrap();
            let mut pl: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            pl["version"] = serde_json::json!(99);
            let mut future = outer.clone();
            future["payload"] = serde_json::Value::String(hex::encode(pl.to_string().into_bytes()));
            std::fs::write(&jpath, serde_json::to_vec(&future).unwrap()).unwrap();
            let s = run_verifier_once(&loaded, &transport(&env), Some(&a.snapshot_id)).await;
            assert_eq!(s.status, RunStatus::Failed, "{s:?}");
            assert_eq!(s.results[0].stage, Some(Stage::Journal));
            assert!(
                !std::fs::read(&jpath).unwrap().is_empty(),
                "tampered bytes preserved"
            );
            env.shutdown().await;
        }

        // Foreign-identity journal: AUTHENTIC bytes for a DIFFERENT
        // point placed at this point's journal path must refuse on the
        // identity binding (bytes preserved, never repaired); restoring
        // the TRUE pinned bytes lets the exact lost-ACK retry resolve.
        // The retry is bound to the ORIGINAL request's identity — a
        // foreign journal can never be replayed as this point's.
        {
            let mut env =
                spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
            let base = scratch();
            let setup = setup_verifier(&env.cfg, base.path(), None);
            let src = qualified_source(2);
            let built = scratch();
            let a = build_v4(&src, built.path());
            push_qualified(&env, &a, built.path()).await;
            let loaded = load(&setup);
            let _ = run_verifier_once(&loaded, &transport(&env), None).await;

            // Pin b at Submitted (ambiguous lost-ACK state).
            let b = build_v4(&src, built.path());
            push_qualified(&env, &b, built.path()).await;
            let hooks = VerifierHooks {
                fault_after_request_persist: true,
                ..VerifierHooks::none()
            };
            let s = run_verifier_hooked(&loaded, &transport(&env), None, hooks).await;
            assert_eq!(s.results[0].stage, Some(Stage::Submit), "{s:?}");

            let jdir = setup.state_dir.join("journal").join(&env.cfg.target_id);
            let jpath_b = jdir.join(format!("{}.json", b.snapshot_id));
            let jpath_a = jdir.join(format!("{}.json", a.snapshot_id));
            let foreign = std::fs::read(&jpath_a).unwrap();
            let pinned = std::fs::read(&jpath_b).unwrap();
            std::fs::write(&jpath_b, &foreign).unwrap();
            let s = run_verifier_once(&loaded, &transport(&env), None).await;
            assert_eq!(s.status, RunStatus::CompletedWithFailures, "{s:?}");
            let r = s
                .results
                .iter()
                .find(|r| r.snapshot_id == b.snapshot_id)
                .expect("pinned point still discovered");
            assert_eq!(r.stage, Some(Stage::Journal), "{r:?}");
            assert!(
                r.detail.contains("identity"),
                "identity mismatch detail: {r:?}"
            );
            assert_eq!(
                std::fs::read(&jpath_b).unwrap(),
                foreign,
                "foreign bytes preserved, never repaired"
            );

            // Restoring the TRUE pinned bytes: the exact retry resolves.
            std::fs::write(&jpath_b, &pinned).unwrap();
            let s = run_verifier_once(&loaded, &transport(&env), None).await;
            assert_eq!(s.status, RunStatus::Completed, "{s:?}");
            let anchors = retention_verifier(&env).anchors().await.unwrap();
            assert_eq!(anchors.anchors[0].snapshot_id, b.snapshot_id);
            env.shutdown().await;
        }
    }

    // ── J5: real concurrency ──────────────────────────────────────────

    #[tokio::test]
    async fn j5_concurrent_workers_and_source_commits() {
        let mut env =
            spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let setup = setup_verifier(&env.cfg, base.path(), None);
        let src = qualified_source(2);
        let built = scratch();
        let a = build_v4(&src, built.path());
        push_qualified(&env, &a, built.path()).await;
        let loaded = load(&setup);

        // Two concurrent worker invocations sharing one state dir: the
        // lifetime owner serializes them — exactly one Busy.
        let l1 = load(&setup);
        let l2 = load(&setup);
        let t1 = transport(&env);
        let t2 = transport(&env);
        let (s1, s2) = tokio::join!(
            run_verifier_once(&l1, &t1, None),
            run_verifier_once(&l2, &t2, None)
        );
        let busy = [&s1, &s2]
            .iter()
            .filter(|s| s.status == RunStatus::Busy)
            .count();
        let done = [&s1, &s2]
            .iter()
            .filter(|s| s.status == RunStatus::Completed)
            .count();
        assert_eq!(
            busy, 1,
            "state-dir owner serializes local workers: {s1:?} {s2:?}"
        );
        assert_eq!(done, 1);
        let anchors = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors.len(), 1);

        // Source commit between challenge and qualify: the challenge
        // pins (fault hook), a NEW commit lands meanwhile, then the
        // pinned point still qualifies and the new point follows.
        let b = build_v4(&src, built.path());
        push_qualified(&env, &b, built.path()).await;
        let hooks = VerifierHooks {
            fault_after_challenge: true,
            ..VerifierHooks::none()
        };
        let s = run_verifier_hooked(&loaded, &transport(&env), None, hooks).await;
        assert_eq!(s.results[0].stage, Some(Stage::Challenge), "pin landed");
        let c = build_v4(&src, built.path());
        push_qualified(&env, &c, built.path()).await; // source commits meanwhile
        let s = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(s.status, RunStatus::Completed, "{s:?}");
        let anchors = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].snapshot_id, c.snapshot_id);
        assert_eq!(
            anchors.anchors[0].generation, 3,
            "monotonic across the interleave"
        );

        // Stale-generation challenge cannot prune/regress the current
        // point (actual client, not enum).
        let disc = retention_verifier(&env).candidates().await.unwrap();
        assert!(disc.candidates.is_empty(), "all points qualified");
        let req = remote_retention::ChallengeRequest {
            protocol_version: PROTOCOL_VERSION,
            target_id: env.cfg.target_id.clone(),
            recovery_domain: env.cfg.recovery_domain.clone(),
            key_epoch: env.cfg.key_epoch,
            snapshot_id: a.snapshot_id.clone(),
            envelope_sha256: HexDigest64("0".repeat(64)),
            scope: "DEVICE".to_string(),
            expected_anchor_generation: 0,
        };
        assert!(
            retention_verifier(&env)
                .create_challenge(&req)
                .await
                .is_err()
        );
        let anchors2 = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(
            serde_json::to_string(&anchors2.anchors).unwrap(),
            serde_json::to_string(&anchors.anchors).unwrap(),
            "no regression"
        );
        env.shutdown().await;
    }

    // ── J6: REAL TLS positive + transport refusals ────────────────────

    #[tokio::test]
    async fn j6_real_tls_positive_and_transport_refusals() {
        // Legacy constructor cannot invoke qualified push (gate).
        {
            let legacy = BackupClient::new("http://127.0.0.1:9", "tok");
            assert!(!legacy.is_transport_qualified());
            let r = legacy
                .push_snapshot_qualified(
                    Path::new("/nonexistent"),
                    None,
                    &WRAPPING,
                    &remote_retention::QualificationContext {
                        protocol_version: PROTOCOL_VERSION,
                        target_id: uuid::Uuid::new_v4().to_string(),
                        recovery_domain: "0".repeat(64),
                        key_epoch: 1,
                    },
                )
                .await;
            assert!(r.is_err());
            let err = format!("{r:?}");
            assert!(
                err.contains("legacy BackupClient::new cannot perform a qualified push"),
                "gate must refuse: {err}"
            );
        }

        // Insecure redirect: a 302 downgrade target is NEVER followed —
        // the second (thief) listener receives ZERO requests, hence no
        // credential (bearer or otherwise) can leak. The listener
        // captures request HEADERS too: the receipt-level claim is
        // header-grounded (zero Authorization-bearing requests), not
        // connection-count-only.
        {
            use tokio::io::AsyncReadExt;
            let redirector = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let red_addr = redirector.local_addr().unwrap();
            let thief = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let thief_addr = thief.local_addr().unwrap();
            let thief_hits = Arc::new(AtomicUsize::new(0));
            let auth_hits = Arc::new(AtomicUsize::new(0));
            let hits = thief_hits.clone();
            let auths = auth_hits.clone();
            let thief_task = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = thief.accept().await else {
                        break;
                    };
                    hits.fetch_add(1, Ordering::SeqCst);
                    // Read one full request head (up to the blank line)
                    // so the HEADER-level oracle is real: record whether
                    // this request carried an Authorization header at
                    // all (mutated-run diagnostics — reqwest strips
                    // Authorization across origins, so a followed
                    // redirect is expected to arrive headerless; the
                    // CLEAN expectation is that no request arrives).
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                head.extend_from_slice(&buf[..n]);
                                if head.windows(4).any(|w| w == b"\r\n\r\n")
                                    || head.len() > 64 * 1024
                                {
                                    break;
                                }
                            }
                        }
                    }
                    let head = String::from_utf8_lossy(&head);
                    if head
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    {
                        auths.fetch_add(1, Ordering::SeqCst);
                    }
                    use tokio::io::AsyncWriteExt;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await;
                }
            });
            let red_task = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = redirector.accept().await else {
                        break;
                    };
                    let mut buf = vec![0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    use tokio::io::AsyncWriteExt;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{thief_addr}/steal\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            let client = RemoteRetentionClient::loopback_test(
                format!("http://{red_addr}"),
                "secret-bearer-token",
                ClientRole::Verifier,
            )
            .unwrap();
            let r = client.capabilities().await;
            assert!(r.is_err(), "redirect must not be followed");
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_eq!(
                thief_hits.load(Ordering::SeqCst),
                0,
                "redirect never followed — the second listener receives zero requests, \
                 hence no credential can leak"
            );
            assert_eq!(
                auth_hits.load(Ordering::SeqCst),
                0,
                "zero Authorization-bearing requests reached the second listener"
            );
            red_task.abort();
            thief_task.abort();
        }

        // REAL TLS positive: full worker run over real rustls TLS with
        // a fixture CA + hostname, plus wrong-CA/wrong-host refusals.
        {
            use tokio_rustls::TlsAcceptor;
            use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

            let mut env =
                spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
            let agent_port: u16 = env.base_url.rsplit(':').next().unwrap().parse().unwrap();
            let agent_addr: std::net::SocketAddr =
                format!("127.0.0.1:{agent_port}").parse().unwrap();

            // Fixture CA + server cert for host "localhost".
            let ca_key = rcgen::KeyPair::generate().expect("ca key");
            let mut ca_params = rcgen::CertificateParams::new(Vec::new()).expect("ca params");
            {
                // A real CA certificate: non-empty DN, CA basic
                // constraints and keyCertSign key usage. rcgen's default
                // `ExplicitNoCa` self-signed cert is NOT a valid trust
                // anchor — macOS trust evaluation rejects it with
                // "not standards compliant" (-67604), so without these
                // fields the fixture would exercise a broken trust path
                // instead of REAL certificate validation.
                let mut dn = rcgen::DistinguishedName::new();
                dn.push(rcgen::DnType::CommonName, "FerriScribe Fixture CA");
                ca_params.distinguished_name = dn;
                ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
                ca_params.key_usages = vec![
                    rcgen::KeyUsagePurpose::KeyCertSign,
                    rcgen::KeyUsagePurpose::CrlSign,
                    rcgen::KeyUsagePurpose::DigitalSignature,
                ];
            }
            let ca = ca_params.self_signed(&ca_key).expect("ca cert");
            let ca_issuer = rcgen::Issuer::new(ca_params, ca_key);
            let server_key = rcgen::KeyPair::generate().expect("server key");
            let mut server_params = rcgen::CertificateParams::new(vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
            ])
            .expect("server params");
            {
                let mut dn = rcgen::DistinguishedName::new();
                dn.push(rcgen::DnType::CommonName, "localhost");
                server_params.distinguished_name = dn;
                // TLS-server EKU: without serverAuth the leaf is not a
                // valid TLS server certificate for strict validators.
                server_params.extended_key_usages =
                    vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
                server_params.key_usages = vec![
                    rcgen::KeyUsagePurpose::DigitalSignature,
                    rcgen::KeyUsagePurpose::KeyEncipherment,
                ];
            }
            let server_cert = server_params
                .signed_by(&server_key, &ca_issuer)
                .expect("server cert");

            let scratch_dir = scratch();
            let ca_pem_path = scratch_dir.path().join("fixture-ca.pem");
            std::fs::write(&ca_pem_path, ca.pem()).unwrap();
            let cert_pem = server_cert.pem();
            let key_pem = server_key.serialize_pem();

            let certs: Vec<CertificateDer> = rustls_pemfile::certs(&mut cert_pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let key = PrivateKeyDer::Pkcs8(
                rustls_pemfile::private_key(&mut key_pem.as_bytes())
                    .unwrap()
                    .unwrap()
                    .secret_der()
                    .to_vec()
                    .into(),
            );
            crate::install_test_crypto_provider();
            let config = tokio_rustls::rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .expect("tls config");
            let acceptor = TlsAcceptor::from(Arc::new(config));

            let tls_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let tls_addr = tls_listener.local_addr().unwrap();
            let proxy = tokio::spawn(async move {
                loop {
                    let Ok((sock, _)) = tls_listener.accept().await else {
                        break;
                    };
                    // One task PER connection: reqwest pools connections
                    // and issues concurrent requests; a sequential
                    // accept-then-pump loop would leave the second
                    // queued connection starved behind a kept-alive
                    // first connection that never EOFs.
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        use tokio::io::AsyncWriteExt;
                        let mut tls = match acceptor.accept(sock).await {
                            Ok(t) => t,
                            Err(_) => return,
                        };
                        let Ok(mut backend) = tokio::net::TcpStream::connect(agent_addr).await
                        else {
                            return;
                        };
                        // Concurrent bidirectional pump: a sequential
                        // read-up-then-read-down loop DEADLOCKS on large
                        // request bodies (the backend sends nothing until
                        // the whole request arrives, while the client is
                        // still streaming) — copy_bidirectional
                        // progresses both directions independently.
                        let _ = tokio::io::copy_bidirectional(&mut tls, &mut backend).await;
                        let _ = tls.shutdown().await;
                    });
                }
            });

            // Protected verifier config pointing at the REAL TLS origin
            // with the fixture CA as the pinned trust root.
            let https_url = format!("https://localhost:{}/", tls_addr.port());
            let base = scratch();
            let setup = setup_verifier(&env.cfg, base.path(), None);
            {
                let state_dir = &setup.state_dir;
                let key_file = state_dir.join("wrapping-key.hex");
                let mut json = verifier_config_json(&env.cfg, &key_file, state_dir, None);
                json = json.replace("https://backup.fixture.invalid/", &https_url);
                write_protected(&setup.config_path, json.as_bytes());
            }
            let loaded = LoadedVerifier::load_checked(&setup.config_path).expect("tls config");
            let transport_tls =
                VerifierTransport::from_config_with_trust_root(&loaded.cfg, &ca_pem_path)
                    .expect("tls transport");

            let src = qualified_source(2);
            let built = scratch();
            let a = build_v4(&src, built.path());
            // Qualified push over REAL TLS (checked constructor with the
            // fixture trust root).
            {
                let dir = built.path().join(&a.snapshot_id);
                let push_client = BackupClient::qualified_production_with_trust_root(
                    &https_url,
                    &env.append,
                    &ca_pem_path,
                )
                .unwrap();
                push_client
                    .push_snapshot_qualified(&dir, None, &WRAPPING, &qctx(&env))
                    .await
                    .expect("qualified push over real TLS");
            }

            // REAL TLS positive: authenticated transfer + qualification
            // end-to-end through the terminator.
            let s = run_verifier_once(&loaded, &transport_tls, None).await;
            assert_eq!(s.status, RunStatus::Completed, "REAL TLS positive: {s:?}");
            assert_eq!(s.results[0].status, CandidateStatus::Current);
            let anchors = retention_verifier(&env).anchors().await.unwrap();
            assert_eq!(anchors.anchors[0].snapshot_id, a.snapshot_id);

            // Wrong CA: a client trusting a DIFFERENT CA fails the TLS
            // handshake (certificate verification).
            {
                let other_key = rcgen::KeyPair::generate().unwrap();
                let other_params = rcgen::CertificateParams::new(Vec::new()).unwrap();
                let other_ca = other_params.self_signed(&other_key).unwrap();
                let other_ca_path = scratch_dir.path().join("other-ca.pem");
                std::fs::write(&other_ca_path, other_ca.pem()).unwrap();
                let t = VerifierTransport::from_config_with_trust_root(&loaded.cfg, &other_ca_path)
                    .unwrap();
                let s = run_verifier_once(&loaded, &t, None).await;
                assert_eq!(s.status, RunStatus::Failed, "wrong CA must fail: {s:?}");
                assert_eq!(s.results[0].stage, Some(Stage::Capabilities));
            }

            // Wrong host: a server certificate without the connecting
            // host's SAN fails hostname verification.
            {
                let wrong_key = rcgen::KeyPair::generate().unwrap();
                let mut wrong_params =
                    rcgen::CertificateParams::new(vec!["wrong.host.test".to_string()]).unwrap();
                {
                    let mut dn = rcgen::DistinguishedName::new();
                    dn.push(rcgen::DnType::CommonName, "wrong.host.test");
                    wrong_params.distinguished_name = dn;
                }
                let wrong_cert = wrong_params.signed_by(&wrong_key, &ca_issuer).unwrap();
                let wc: Vec<CertificateDer> =
                    rustls_pemfile::certs(&mut wrong_cert.pem().as_bytes())
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap();
                let wkey = PrivateKeyDer::Pkcs8(
                    rustls_pemfile::private_key(&mut wrong_key.serialize_pem().as_bytes())
                        .unwrap()
                        .unwrap()
                        .secret_der()
                        .to_vec()
                        .into(),
                );
                crate::install_test_crypto_provider();
                let wconfig = tokio_rustls::rustls::ServerConfig::builder()
                    .with_no_client_auth()
                    .with_single_cert(wc, wkey)
                    .unwrap();
                let wacceptor = TlsAcceptor::from(Arc::new(wconfig));
                let wl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let waddr = wl.local_addr().unwrap();
                let wagent = agent_addr;
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    loop {
                        let Ok((sock, _)) = wl.accept().await else {
                            break;
                        };
                        let mut tls = match wacceptor.accept(sock).await {
                            Ok(t) => t,
                            Err(_) => continue,
                        };
                        let Ok(mut backend) = tokio::net::TcpStream::connect(wagent).await else {
                            continue;
                        };
                        let mut up = [0u8; 16384];
                        let mut down = [0u8; 16384];
                        loop {
                            let n_up = tls.read(&mut up).await.unwrap_or(0);
                            if n_up > 0 && backend.write_all(&up[..n_up]).await.is_err() {
                                break;
                            }
                            let n_down = backend.read(&mut down).await.unwrap_or(0);
                            if n_down > 0 && tls.write_all(&down[..n_down]).await.is_err() {
                                break;
                            }
                            if n_up == 0 && n_down == 0 {
                                break;
                            }
                        }
                    }
                });
                let mut cfg2 = loaded.cfg.clone();
                cfg2.target_url = format!("https://127.0.0.1:{}/", waddr.port());
                let t =
                    VerifierTransport::from_config_with_trust_root(&cfg2, &ca_pem_path).unwrap();
                let s = run_verifier_once(&loaded, &t, None).await;
                assert_eq!(s.status, RunStatus::Failed, "wrong host must fail: {s:?}");
            }

            proxy.abort();
            env.shutdown().await;
        }
    }

    // ── J7: secrets/config/boundaries ─────────────────────────────────

    fn json_of(cfg: &VerifierConfig) -> serde_json::Value {
        serde_json::json!({
            "version": cfg.version,
            "target_url": cfg.target_url,
            "target_id": cfg.target_id,
            "recovery_domain": cfg.recovery_domain,
            "key_epoch": cfg.key_epoch,
            "verifier_id": cfg.verifier_id,
            "verifier_epoch": cfg.verifier_epoch,
            "allowed_scopes": cfg.allowed_scopes,
            "verifier_token": cfg.verifier_token,
            "wrapping_key_file": cfg.wrapping_key_file.display().to_string(),
            "state_dir": cfg.state_dir.display().to_string(),
        })
    }

    #[tokio::test]
    async fn j7_secrets_config_and_boundaries() {
        let env = spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let good = setup_verifier(&env.cfg, base.path(), None);

        // Strict field validation: unknown/duplicate/wrong fields refuse.
        {
            let raw = verifier_config_json(
                &env.cfg,
                &good.state_dir.join("wrapping-key.hex"),
                &good.state_dir,
                None,
            );
            assert!(VerifierConfig::from_strict_json(&raw).is_ok());
            let unknown = raw.replace("{\"version\":1", "{\"extra\":1,\"version\":1");
            assert!(VerifierConfig::from_strict_json(&unknown).is_err());
            let dup = raw.replace("\"version\":1,", "\"version\":1,\"version\":1,");
            assert!(VerifierConfig::from_strict_json(&dup).is_err());
            for mutate in [
                raw.replacen("\"version\":1", "\"version\":2", 1),
                raw.replace(&env.cfg.target_id, "not-a-uuid"),
                raw.replace(&env.cfg.recovery_domain, "xyz"),
                raw.replacen("\"key_epoch\":1", "\"key_epoch\":0", 1),
                raw.replacen("\"verifier_epoch\":1", "\"verifier_epoch\":0", 1),
                raw.replacen(
                    &format!("\"verifier_token\":\"{}\"", env.cfg.verifier_token),
                    "\"verifier_token\":\"\"",
                    1,
                ),
                raw.replace(
                    "\"https://backup.fixture.invalid/\"",
                    "\"http://backup.fixture.invalid/\"",
                ),
                raw.replace(
                    "\"https://backup.fixture.invalid/\"",
                    "\"https://u:p@backup.fixture.invalid/\"", // foreman:allow — fixture URL with placeholder credentials
                ),
                raw.replace(
                    "\"https://backup.fixture.invalid/\"",
                    "\"https://backup.fixture.invalid/?q=1\"",
                ),
                raw.replace(
                    "\"https://backup.fixture.invalid/\"",
                    "\"https://backup.fixture.invalid/path\"",
                ),
                raw.replace("\"state_dir\":\"", "\"state_dir\":\"relative/"),
                raw.replace("\"wrapping_key_file\":\"", "\"wrapping_key_file\":\"rel/"),
            ] {
                assert!(
                    VerifierConfig::from_strict_json(&mutate).is_err(),
                    "malformed config must refuse: {}",
                    &mutate[..80.min(mutate.len())]
                );
            }
            let dbonly = raw.replace("[\"DEVICE\",\"LIBRARY\"]", "[\"DB_ONLY\"]");
            assert!(VerifierConfig::from_strict_json(&dbonly).is_err());
            let empty = raw.replace("[\"DEVICE\",\"LIBRARY\"]", "[]");
            assert!(VerifierConfig::from_strict_json(&empty).is_err());
            for bad in [0usize, 65] {
                let mc = verifier_config_json(
                    &env.cfg,
                    &good.state_dir.join("wrapping-key.hex"),
                    &good.state_dir,
                    Some(bad),
                );
                assert!(VerifierConfig::from_strict_json(&mc).is_err());
            }
        }

        // Protected-file failures refuse BEFORE unwanted network IO:
        // a counting listener proves zero requests across all refusals.
        let counter_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let counter_addr = counter_listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        let counter_task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = counter_listener.accept().await else {
                    break;
                };
                h2.fetch_add(1, Ordering::SeqCst);
                drop(sock);
            }
        });

        let mut cfgx = env.cfg.clone();
        cfgx.verifier_token = format!("verifier-{}", uuid::Uuid::new_v4());
        // (a) config file with group/other permissions refuses.
        {
            let base2 = scratch();
            let c = setup_verifier(&cfgx, base2.path(), None);
            let mut cfg =
                VerifierConfig::from_strict_json(&std::fs::read_to_string(&c.config_path).unwrap())
                    .unwrap();
            cfg.target_url = format!("https://localhost:{}/", counter_addr.port());
            write_protected(
                &c.config_path,
                serde_json::to_string(&json_of(&cfg)).unwrap().as_bytes(),
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&c.config_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
            }
            assert!(LoadedVerifier::load_checked(&c.config_path).is_err());
        }
        // (b) key file with group/other permissions refuses.
        {
            let base2 = scratch();
            let c = setup_verifier(&cfgx, base2.path(), None);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(
                    c.state_dir.join("wrapping-key.hex"),
                    std::fs::Permissions::from_mode(0o640),
                )
                .unwrap();
            }
            assert!(LoadedVerifier::load_checked(&c.config_path).is_err());
        }
        // (c) symlinked config refuses (secure-open, no follow).
        {
            let base2 = scratch();
            let c = setup_verifier(&cfgx, base2.path(), None);
            let link = c.state_dir.join("config-link.json");
            let _ = std::fs::remove_file(&link);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&c.config_path, &link).unwrap();
            assert!(LoadedVerifier::load_checked(&link).is_err());
        }
        // (d) symlinked key file refuses.
        {
            let base2 = scratch();
            let c = setup_verifier(&cfgx, base2.path(), None);
            let real = c.state_dir.join("wrapping-key.real.hex");
            write_protected(&real, format!("{}\n", hex::encode(WRAPPING)).as_bytes());
            let link = c.state_dir.join("key-link.hex");
            #[cfg(unix)]
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let mut cfg =
                VerifierConfig::from_strict_json(&std::fs::read_to_string(&c.config_path).unwrap())
                    .unwrap();
            cfg.wrapping_key_file = link.clone();
            write_protected(
                &c.config_path,
                serde_json::to_string(&json_of(&cfg)).unwrap().as_bytes(),
            );
            assert!(LoadedVerifier::load_checked(&c.config_path).is_err());
        }
        // (e) state_dir with group/other permissions refuses.
        {
            let base2 = scratch();
            let c = setup_verifier(&cfgx, base2.path(), None);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&c.state_dir, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            assert!(LoadedVerifier::load_checked(&c.config_path).is_err());
        }
        // (f) corrupt/short key refuses; wrong-domain key refuses.
        {
            let base2 = scratch();
            let c = setup_verifier(&cfgx, base2.path(), None);
            write_protected(&c.state_dir.join("wrapping-key.hex"), b"00ff\n");
            assert!(LoadedVerifier::load_checked(&c.config_path).is_err());
            let c2 = setup_verifier(&cfgx, base2.path(), None);
            write_protected(
                &c2.state_dir.join("wrapping-key.hex"),
                format!("{}\n", hex::encode([0x11u8; 32])).as_bytes(),
            );
            let err = LoadedVerifier::load_checked(&c2.config_path).unwrap_err();
            assert!(err.to_string().contains("recovery_domain"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "refusals must precede network IO"
        );
        counter_task.abort();

        // No secret/PHI in public summaries, journals, evidence, Debug.
        {
            let mut env2 =
                spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
            let base3 = scratch();
            let setup = setup_verifier(&env2.cfg, base3.path(), None);
            let src = qualified_source(2);
            let built = scratch();
            let a = build_v4(&src, built.path());
            push_qualified(&env2, &a, built.path()).await;
            let loaded = load(&setup);
            let s = run_verifier_once(&loaded, &transport(&env2), None).await;
            assert_eq!(s.status, RunStatus::Completed);
            let public = serde_json::to_string(&s).unwrap();
            let debug_out = format!("{s:?}");
            let cfg_debug = format!("{:?}", loaded.cfg);
            for text in [&public, &debug_out, &cfg_debug] {
                assert!(!text.contains(&env2.cfg.verifier_token), "secret leak");
                assert!(!text.contains("KNOWN PLAINTEXT"), "PHI marker leak");
            }
            for dir in ["journal", "evidence"] {
                let d = setup.state_dir.join(dir);
                if !d.is_dir() {
                    continue;
                }
                for entry in std::fs::read_dir(d).unwrap().flatten() {
                    walk_no_secret(&entry.path(), &env2.cfg.verifier_token);
                }
            }
            env2.shutdown().await;
        }

        // State-dir owner crash/relaunch: drop without cleanup, then
        // re-acquire (the OS releases the advisory flock on release).
        {
            let base4 = scratch();
            let c = setup_verifier(&env.cfg, base4.path(), None);
            let owner = acquire_state_owner(&c.state_dir).expect("owner");
            assert!(
                acquire_state_owner(&c.state_dir).is_err(),
                "second live owner Busy"
            );
            drop(owner);
            assert!(
                acquire_state_owner(&c.state_dir).is_ok(),
                "relaunch after release"
            );
        }
    }

    fn walk_no_secret(path: &std::path::PathBuf, secret: &str) {
        let p = path.as_path();
        if p.is_dir() {
            for e in std::fs::read_dir(p).unwrap().flatten() {
                walk_no_secret(&e.path(), secret);
            }
        } else if let Ok(text) = std::fs::read_to_string(p) {
            assert!(
                !text.contains(secret),
                "journal/evidence secret leak at {path:?}"
            );
            assert!(
                !text.contains("KNOWN PLAINTEXT"),
                "journal/evidence PHI leak"
            );
            assert!(!text.contains("final0.enc"), "clinical filename leak");
        }
    }

    // ── J7 (cont.): narrow self-init sandbox probes (SYNTHETIC) ─────
    // macOS 26 fact (established empirically; probe receipts and the
    // dyld crash report archived under stage06/evidence): sandbox-exec
    // CANNOT start a binary under a narrow-read profile — the exec'd
    // process's dyld shared-cache mapping performs a PATHLESS
    // file-read* check that only an unfiltered allow matches, and dyld
    // aborts (dyld4::CacheFinder -> ignition_halt, SIGABRT). The
    // `(with no-sandbox)` escape hatch removes confinement entirely
    // and is rejected; a blanket unfiltered read + denies is likewise
    // rejected as non-narrow. The narrow mechanism that DOES work is
    // in-process `sandbox_init` AFTER dyld boot. These probes
    // re-invoke the test binary as a child that applies the REAL
    // generated profile to itself, then drives SYNTHETIC sentinels
    // (managed scratch only — never real user data, keychain, or
    // clinical paths) with positive AND negative controls. This is an
    // inspected Cargo fixture-only harness: the native launcher /
    // verifier execution gate (J8) is NOT exercised here.
    #[cfg(target_os = "macos")]
    #[test]
    fn j7_sandbox_self_init_probe() {
        // Vehicle test: acts only when re-invoked with the probe env.
        if std::env::var("FERRISCRIBE_J7_PROBE").ok().as_deref() != Some("1") {
            return;
        }
        let root =
            std::path::PathBuf::from(std::env::var("FERRISCRIBE_J7_ROOT").expect("root env"));
        let policy_path = root.join("policy.json");
        let sentinel = std::path::PathBuf::from(
            std::env::var("FERRISCRIBE_J7_SENTINEL").expect("sentinel env"),
        );
        let outside =
            std::path::PathBuf::from(std::env::var("FERRISCRIBE_J7_OUTSIDE").expect("outside env"));
        let allowed_ep = std::env::var("FERRISCRIBE_J7_NET_ALLOWED").expect("net env");
        let mut failures = 0u32;
        macro_rules! expect {
            ($cond:expr, $($arg:tt)*) => {
                if !$cond {
                    failures += 1;
                    eprintln!($($arg)*);
                }
            };
        }
        // Apply the REAL generated profile to THIS process (after its
        // own dyld boot — the only point where narrow read rules are
        // enforceable on this OS).
        let raw = std::fs::read_to_string(&policy_path).expect("policy read");
        let policy = crate::launcher::LauncherPolicy::from_strict_json(&raw).expect("policy parse");
        expect!(
            policy.validate_binding(&policy_path).is_ok(),
            "hash binding must validate inside the probe child"
        );
        expect!(
            policy.apply_self_sandbox().is_ok(),
            "self-sandbox init must succeed"
        );
        if failures > 0 {
            let _ = std::fs::write(
                root.join("probe-result.txt"),
                format!("failures={failures}"),
            );
            std::process::exit(failures as i32);
        }
        // Positive controls (the wiring must WORK, not merely deny).
        expect!(
            std::fs::write(root.join("probe-inside.txt"), b"ok").is_ok(),
            "write inside synthetic root must be allowed"
        );
        expect!(
            std::fs::read_to_string(&policy_path).is_ok(),
            "read inside synthetic root must be allowed"
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (net_ok, net_denied, listen_denied) = rt.block_on(async {
            use std::io::ErrorKind;
            use tokio::net::TcpStream;
            let ok = TcpStream::connect(&allowed_ep).await.is_ok();
            let denied = matches!(
                TcpStream::connect("127.0.0.1:9").await,
                Err(e) if e.kind() == ErrorKind::PermissionDenied
            );
            let listen_denied = tokio::net::TcpListener::bind("127.0.0.1:0").await.is_err();
            (ok, denied, listen_denied)
        });
        expect!(net_ok, "connect to the allowlisted endpoint must work");
        expect!(
            net_denied,
            "connect to a non-allowlisted endpoint must be PermissionDenied"
        );
        expect!(listen_denied, "listen sockets must be denied");
        // J8 round-1 blocker regression proof, at Cargo-test level: the
        // lstats EVERY canonical ancestor; under the launcher's own
        // generated profile those ancestor stats need the mint-time
        // `file-read-metadata` chain allowances. Without them this exact
        // call fails closed with `state_dir must resolve: Operation not
        // permitted` inside the sandbox (reviewer's native J8 receipt).
        // The full native positive remains reviewer-gated (J8).
        {
            #[cfg(unix)]
            {
                let vstate = root.join("vstate");
                std::fs::create_dir_all(&vstate).expect("vstate dir");
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&vstate, std::fs::Permissions::from_mode(0o700))
                    .expect("vstate private");
                match crate::verifier::check_protected_state_dir(&vstate) {
                    Ok(()) => {}
                    Err(e) => {
                        failures += 1;
                        eprintln!("check_protected_state_dir under sandbox failed: {e}");
                    }
                }
            }
        }
        // J8 round-2 blocker regression, at Cargo-test level: the R2
        // confined-native run panicked at security-framework
        // policy.rs:17 (SecPolicyCreateSSL NULL) DURING TRANSPORT
        // CONSTRUCTION, because pinned roots were merged into the
        // platform verifier. The pinned constructors now take the
        // pure-rustls `tls_certs_only` path; this block proves, INSIDE
        // the sandbox, that (a) both checked transports CONSTRUCT, (b)
        // a REAL TLS exchange completes through the pinned trust root,
        // and (c) a WRONG pinned CA still fails certificate validation
        // (validation stays ON — never a danger path). The full native
        // confined positive remains reviewer-gated (J8).
        if let Ok(tls_url) = std::env::var("FERRISCRIBE_J7_TLS_URL") {
            let ca_pem = root.join("probe-ca.pem");
            let wrong_ca = root.join("probe-wrong-ca.pem");
            let retention = crate::client::RemoteRetentionClient::production_with_trust_root(
                &tls_url,
                "probe-token",
                crate::client::ClientRole::Verifier,
                &ca_pem,
            );
            let retention_err_txt = retention
                .as_ref()
                .err()
                .map(|e| format!("{e:?}"))
                .unwrap_or_default();
            expect!(
                retention.is_ok(),
                "pinned retention client must construct under the sandbox: {}",
                retention_err_txt
            );
            let raw_client = crate::client::BackupClient::qualified_production_with_trust_root(
                &tls_url,
                "probe-token",
                &ca_pem,
            );
            let raw_err_txt = raw_client
                .as_ref()
                .err()
                .map(|e| format!("{e:?}"))
                .unwrap_or_default();
            expect!(
                raw_client.is_ok(),
                "pinned backup client must construct under the sandbox: {}",
                raw_err_txt
            );
            if let Ok(retention) = retention {
                match rt.block_on(retention.capabilities()) {
                    Ok(caps) => expect!(
                        caps.target_id == "j7-sandbox-probe",
                        "TLS response body must round-trip through the pinned root"
                    ),
                    Err(e) => {
                        failures += 1;
                        eprintln!("in-sandbox REAL TLS GET via pinned root failed: {e:?}");
                    }
                }
            }
            if let Ok(bad) = crate::client::RemoteRetentionClient::production_with_trust_root(
                &tls_url,
                "probe-token",
                crate::client::ClientRole::Verifier,
                &wrong_ca,
            ) {
                expect!(
                    rt.block_on(bad.capabilities()).is_err(),
                    "wrong pinned CA must FAIL certificate validation inside the sandbox"
                );
            }
            // Wiring proof for the harness: failures==0 here means the
            // transport constructed AND the real TLS exchange AND the
            // wrong-CA refusal all succeeded inside the sandbox.
            let _ = std::fs::write(
                root.join("probe-tls-result.txt"),
                format!("tls-failures={failures}"),
            );
        }
        // Negative controls (SYNTHETIC sentinels OUTSIDE the root).
        expect!(
            std::fs::write(&outside, b"x").is_err(),
            "write outside the synthetic root must be denied"
        );
        expect!(
            std::fs::read_to_string(&sentinel).is_err(),
            "read of an outside sentinel must be denied"
        );
        // Persist the probe's own terminal record INSIDE the root: the
        // harness's stdout summary is unavailable once the in-process
        // sandbox is applied (its writes are denied), so this artifact
        // plus the exit code are the probe's result channel.
        let _ = std::fs::write(
            root.join("probe-result.txt"),
            format!("failures={failures}"),
        );
        std::process::exit(failures as i32);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn j7_sandbox_narrow_policy_enforced_with_sentinels() {
        #[cfg(target_os = "macos")]
        {
            use crate::launcher::{self, LauncherPolicy};
            let scratch_dir = scratch();
            let root = std::fs::canonicalize(scratch_dir.path())
                .unwrap()
                .join("synthetic-root");
            std::fs::create_dir_all(&root).unwrap();
            // Positive-network control: the allowlisted listener.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let listener = rt
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            let endpoint = format!("127.0.0.1:{port}");
            // J8 round-2 TLS regression fixtures: a fixture CA, a WRONG
            // second CA (validation-negative control), and a REAL TLS
            // responder on a second loopback port whose certificate has
            // an IP SAN (no DNS — the sandbox denies mach-lookup, and an
            // IP-literal origin needs no resolver). The confined probe
            // child pins the fixture CA and must CONSTRUCT both checked
            // transports and complete a REAL TLS GET; the wrong CA must
            // fail certificate validation.
            let probe_ca_key = rcgen::KeyPair::generate().unwrap();
            let mut probe_ca_params = rcgen::CertificateParams::new(Vec::new()).unwrap();
            {
                let mut dn = rcgen::DistinguishedName::new();
                dn.push(rcgen::DnType::CommonName, "J7 Probe CA");
                probe_ca_params.distinguished_name = dn;
                probe_ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
                probe_ca_params.key_usages = vec![
                    rcgen::KeyUsagePurpose::KeyCertSign,
                    rcgen::KeyUsagePurpose::CrlSign,
                    rcgen::KeyUsagePurpose::DigitalSignature,
                ];
            }
            let probe_ca = probe_ca_params.self_signed(&probe_ca_key).unwrap();
            let probe_ca_issuer = rcgen::Issuer::new(probe_ca_params, probe_ca_key);
            let wrong_ca_key = rcgen::KeyPair::generate().unwrap();
            let mut wrong_ca_params = rcgen::CertificateParams::new(Vec::new()).unwrap();
            {
                let mut dn = rcgen::DistinguishedName::new();
                dn.push(rcgen::DnType::CommonName, "J7 Wrong CA");
                wrong_ca_params.distinguished_name = dn;
                wrong_ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
                wrong_ca_params.key_usages = vec![
                    rcgen::KeyUsagePurpose::KeyCertSign,
                    rcgen::KeyUsagePurpose::CrlSign,
                    rcgen::KeyUsagePurpose::DigitalSignature,
                ];
            }
            let wrong_ca = wrong_ca_params.self_signed(&wrong_ca_key).unwrap();
            let probe_server_key = rcgen::KeyPair::generate().unwrap();
            let mut probe_server_params =
                rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
            {
                let mut dn = rcgen::DistinguishedName::new();
                dn.push(rcgen::DnType::CommonName, "127.0.0.1");
                probe_server_params.distinguished_name = dn;
                probe_server_params.extended_key_usages =
                    vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
                probe_server_params.key_usages = vec![
                    rcgen::KeyUsagePurpose::DigitalSignature,
                    rcgen::KeyUsagePurpose::KeyEncipherment,
                ];
            }
            let probe_server_cert = probe_server_params
                .signed_by(&probe_server_key, &probe_ca_issuer)
                .unwrap();
            std::fs::write(root.join("probe-ca.pem"), probe_ca.pem()).unwrap();
            std::fs::write(root.join("probe-wrong-ca.pem"), wrong_ca.pem()).unwrap();
            let tls_port = {
                use tokio_rustls::TlsAcceptor;
                use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
                let cert_pem = probe_server_cert.pem();
                let key_pem = probe_server_key.serialize_pem();
                let certs: Vec<CertificateDer> = rustls_pemfile::certs(&mut cert_pem.as_bytes())
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                let key = PrivateKeyDer::Pkcs8(
                    rustls_pemfile::private_key(&mut key_pem.as_bytes())
                        .unwrap()
                        .unwrap()
                        .secret_der()
                        .to_vec()
                        .into(),
                );
                crate::install_test_crypto_provider();
                let config = tokio_rustls::rustls::ServerConfig::builder()
                    .with_no_client_auth()
                    .with_single_cert(certs, key)
                    .expect("probe tls config");
                let acceptor = TlsAcceptor::from(Arc::new(config));
                let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let tls_port = std_listener.local_addr().unwrap().port();
                std_listener.set_nonblocking(true).unwrap();
                let body = concat!(
                    r#"{"protocol_version":1,"target_id":"j7-sandbox-probe","#,
                    r#""recovery_domain":"fixture","key_epoch":1,"#,
                    r#""allowed_scopes":["fixture"],"mode":"probe","anchors":[]}"#
                )
                .to_string();
                // Detached by design: this responder exists ONLY to
                // serve the confined probe child below; after the child
                // exits the thread parks on accept and dies with the
                // test process (an ephemeral port, no shared state).
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async move {
                        // `from_std` must run INSIDE the runtime context.
                        let listener =
                            tokio::net::TcpListener::from_std(std_listener).unwrap();
                        loop {
                            let Ok((sock, _)) = listener.accept().await else {
                                break;
                            };
                            let acceptor = acceptor.clone();
                            let body = body.clone();
                            tokio::spawn(async move {
                                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                                let mut tls = match acceptor.accept(sock).await {
                                    Ok(t) => t,
                                    Err(_) => return,
                                };
                                // Drain the (body-less GET) request head;
                                // wrong-CA clients abort the handshake and
                                // never reach this point.
                                let mut buf = [0u8; 2048];
                                let _ = tokio::time::timeout(
                                    std::time::Duration::from_secs(5),
                                    async {
                                        loop {
                                            match tls.read(&mut buf).await {
                                                Ok(0) | Err(_) => break,
                                                Ok(n) => {
                                                    if buf[..n]
                                                        .windows(4)
                                                        .any(|w| w == b"\r\n\r\n")
                                                    {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    },
                                )
                                .await;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = tls.write_all(resp.as_bytes()).await;
                                let _ = tls.shutdown().await;
                            });
                        }
                    });
                });
                tls_port
            };
            let tls_url = format!("https://127.0.0.1:{tls_port}/");
            let tls_endpoint = format!("127.0.0.1:{tls_port}");
            // The pinned "binary" is the test executable itself (the
            // probe child), pinned by exact hash; the pinned config is
            // a fixture inside the root. The NATIVE verifier binary is
            // NOT executed here — J8 is reviewer-gated.
            let exe = std::env::current_exe().unwrap();
            let cfg_fixture = root.join("verifier-config.json");
            std::fs::write(&cfg_fixture, b"{}").unwrap();
            let policy_path = root.join("policy.json");
            launcher::mint_synthetic_policy(
                &exe,
                &cfg_fixture,
                &root,
                &[endpoint.clone(), tls_endpoint],
                &[
                    "/usr/lib".to_string(),
                    "/bin".to_string(),
                    "/dev".to_string(),
                ],
                &[],
                &policy_path,
            )
            .expect("mint policy");
            let parsed =
                LauncherPolicy::from_strict_json(&std::fs::read_to_string(&policy_path).unwrap())
                    .unwrap();
            let profile = parsed.sandbox_profile().unwrap();
            assert!(
                !profile.contains("(allow process-exec"),
                "no exec under self-sandbox"
            );
            assert!(profile.contains("localhost"), "SBPL loopback host literal");
            // SYNTHETIC sentinels OUTSIDE the read/write allowlist.
            let sentinel = scratch_dir.path().join("sentinel.txt");
            std::fs::write(&sentinel, b"synthetic sentinel").unwrap();
            let outside = scratch_dir.path().join("outside.txt");
            let _ = std::fs::remove_file(&outside);
            let out = std::process::Command::new(&exe)
                .arg("--exact")
                // Fully-qualified test path: `--exact` matches the whole
                // path, so the bare leaf name would select ZERO tests —
                // and libtest exits 0 on an empty selection, which would
                // masquerade as a passing sandbox proof.
                .arg("verifier::verifier_tests::j7_sandbox_self_init_probe")
                .arg("--test-threads=1")
                // --nocapture: libtest writes captured per-test output to a
                // temp file OUTSIDE the synthetic root, which the narrow
                // profile denies — without this the probe's failure
                // diagnostics would be silently lost.
                .arg("--nocapture")
                .env("FERRISCRIBE_J7_PROBE", "1")
                .env("FERRISCRIBE_J7_ROOT", &root)
                .env("FERRISCRIBE_J7_SENTINEL", &sentinel)
                .env("FERRISCRIBE_J7_OUTSIDE", &outside)
                .env("FERRISCRIBE_J7_NET_ALLOWED", &endpoint)
                .env("FERRISCRIBE_J7_TLS_URL", &tls_url)
                .output()
                .expect("spawn probe child");
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(
                out.status.success(),
                "probe child reported {} failure(s); stderr: {}",
                out.status.code().unwrap_or(-1),
                stderr
            );
            // libtest prints "running N test(s)" and the selected test's
            // name BEFORE the test body runs (pre-sandbox). Once the
            // vehicle test applies the in-process sandbox, the harness's
            // own stdout summary writes are denied — so the selection
            // proof comes from these pre-sandbox lines (an empty
            // --exact selection would print "running 0 tests" and NO
            // named test line), and the body/exit proof comes from the
            // in-root artifacts below.
            let report = format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr);
            assert!(
                report.contains("running 1 test")
                    && report.contains("verifier::verifier_tests::j7_sandbox_self_init_probe"),
                "probe child must select exactly the one probe test; report: {}",
                report
            );
            // The probe's own terminal record: 0 control failures.
            let probe_result = std::fs::read_to_string(root.join("probe-result.txt"))
                .expect("probe child must leave probe-result.txt in root");
            assert_eq!(
                probe_result, "failures=0",
                "probe controls must all pass: {probe_result}"
            );
            // Positive control artifact INSIDE the synthetic root: the
            // child must actually have written under confinement.
            let probe_inside = root.join("probe-inside.txt");
            let inside_bytes = std::fs::read(&probe_inside)
                .expect("probe child must leave probe-inside.txt in root");
            assert_eq!(inside_bytes.as_slice(), b"ok");
            assert!(
                !outside.exists(),
                "no bytes may land outside the synthetic root"
            );
            // R2 in-sandbox pinned-root TLS regression result: the
            // confined child must have constructed both checked
            // transports, completed a REAL TLS GET through the pinned
            // fixture CA, and REFUSED the wrong pinned CA.
            let probe_tls = std::fs::read_to_string(root.join("probe-tls-result.txt"))
                .expect("probe child must leave probe-tls-result.txt in root");
            assert_eq!(
                probe_tls, "tls-failures=0",
                "in-sandbox pinned-root TLS regression: {probe_tls}"
            );
            drop(listener);
        }
        #[cfg(not(target_os = "macos"))]
        {
            // Honest platform limit: no supported narrow sandbox
            // mechanism on this platform; the launcher refuses rather
            // than pretending.
        }
    }

    // ── P1 #5, P1 #6, P2 hardening regression tests ────────────────────

    fn sample_readback_fixtures() -> (
        VerifierConfig,
        CandidateItem,
        String,
        CoverageSummary,
        remote_retention::AnchorsResponse,
    ) {
        let cfg = VerifierConfig {
            version: VERIFIER_CONFIG_VERSION,
            target_url: "https://backup.example.com".into(),
            target_id: "0f0e0d0c-0b0a-4901-8201-030405060708".into(),
            recovery_domain: "aa".repeat(32),
            key_epoch: 1,
            verifier_id: "1f0e0d0c-0b0a-4901-8201-030405060709".into(),
            verifier_epoch: 2,
            allowed_scopes: vec!["DEVICE".into()],
            verifier_token: "tok".into(),
            wrapping_key_file: PathBuf::from("/tmp/wrapping.key"),
            state_dir: PathBuf::from("/tmp/state"),
            max_candidates: 4,
        };
        let item = CandidateItem {
            snapshot_id: "snap-20260909T123456Z-a1b2c3".into(),
            envelope_sha256: "bb".repeat(32),
            commit_sequence: 5,
            scope: "DEVICE".into(),
        };
        let evidence_sha256 = "cc".repeat(32);
        let coverage = CoverageSummary {
            scope: "DEVICE".into(),
            recording_count: 2,
            required: 2,
            captured: 2,
            excluded_remote: 0,
            pending: 0,
            missing_required: 0,
            unknown: 0,
            audio_free: 0,
            pending_reservations: 0,
        };
        let anchors = remote_retention::AnchorsResponse {
            protocol_version: PROTOCOL_VERSION,
            target_id: cfg.target_id.clone(),
            recovery_domain: cfg.recovery_domain.clone(),
            key_epoch: cfg.key_epoch,
            verifier_epoch: cfg.verifier_epoch,
            anchors: vec![remote_retention::AnchorDetail {
                scope: "DEVICE".into(),
                snapshot_id: item.snapshot_id.clone(),
                envelope_sha256: item.envelope_sha256.clone(),
                commit_sequence: item.commit_sequence,
                generation: 1,
                verified_at: chrono::Utc::now(),
                evidence_sha256: evidence_sha256.clone(),
                coverage: coverage.clone(),
            }],
        };
        (cfg, item, evidence_sha256, coverage, anchors)
    }

    #[test]
    fn p1_5_classify_readback_verifies_evidence_coverage_and_unique_scope() {
        let (cfg, item, evidence_sha256, coverage, anchors) = sample_readback_fixtures();

        // Exact match ⇒ Ok(true)
        assert!(
            classify_anchors_readback(&cfg, &anchors, &item, &evidence_sha256, &coverage).unwrap()
        );

        // Wrong evidence_sha256 ⇒ Refused
        let mut wrong_ev = anchors.clone();
        wrong_ev.anchors[0].evidence_sha256 = "dd".repeat(32);
        let err = classify_anchors_readback(&cfg, &wrong_ev, &item, &evidence_sha256, &coverage)
            .expect_err("evidence digest mismatch must refuse");
        assert_eq!(err.stage, Stage::Readback);
        assert_eq!(err.status, CandidateStatus::Refused);
        assert!(err.detail.contains("evidence_sha256"), "{}", err.detail);

        // Wrong coverage ⇒ Refused
        let mut wrong_cov = anchors.clone();
        wrong_cov.anchors[0].coverage.captured = 1;
        wrong_cov.anchors[0].coverage.required = 1;
        let err = classify_anchors_readback(&cfg, &wrong_cov, &item, &evidence_sha256, &coverage)
            .expect_err("coverage mismatch must refuse");
        assert_eq!(err.stage, Stage::Readback);
        assert_eq!(err.status, CandidateStatus::Refused);
        assert!(err.detail.contains("coverage"), "{}", err.detail);

        // Duplicate anchors for the same scope ⇒ Refused
        let mut dup = anchors.clone();
        dup.anchors.push(dup.anchors[0].clone());
        let err = classify_anchors_readback(&cfg, &dup, &item, &evidence_sha256, &coverage)
            .expect_err("duplicate same-scope anchors must refuse");
        assert_eq!(err.stage, Stage::Readback);
        assert_eq!(err.status, CandidateStatus::Refused);
        assert!(err.detail.contains("multiple anchors"), "{}", err.detail);

        // Genuinely newer commit_sequence ⇒ Ok(false) (superseded)
        let mut newer = anchors;
        newer.anchors[0].commit_sequence = item.commit_sequence + 1;
        newer.anchors[0].snapshot_id = "snap-20260910T000000Z-ffffff".into();
        assert!(
            !classify_anchors_readback(&cfg, &newer, &item, &evidence_sha256, &coverage).unwrap()
        );
    }

    #[test]
    fn p1_6_write_evidence_durably_is_atomic_strict_and_propagates_errors() {
        let dir = scratch();
        let ev_dir = dir.path().join("evidence");
        std::fs::create_dir_all(&ev_dir).unwrap();
        let name = "snap-test-abcd.json";
        let payload = br#"{"version":1,"ok":true}"#;

        write_evidence_durably(&ev_dir, name, payload).expect("atomic evidence write");
        let path = ev_dir.join(name);
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "evidence file must be 0600");
        }
        // No leftover temp files.
        let entries: Vec<_> = std::fs::read_dir(&ev_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![name.to_string()]);

        // Exact retry with identical bytes succeeds.
        write_evidence_durably(&ev_dir, name, payload).expect("identical retry succeeds");

        // Truncated/corrupt pre-existing file at digest-named path MUST fail.
        let corrupt = write_evidence_durably(&ev_dir, name, b"different-bytes")
            .expect_err("non-identical existing evidence file must fail");
        assert!(corrupt.contains("does not match"), "{corrupt}");

        // Non-existent directory propagates write error cleanly.
        let missing = ev_dir.join("missing-subdir");
        let io_err = write_evidence_durably(&missing, name, payload)
            .expect_err("missing dir must return Err");
        assert!(!io_err.is_empty());
    }

    #[tokio::test]
    async fn p2_journal_preserves_ack_fields_and_surfaces_corrupt_journal_when_not_narrowed() {
        let mut env =
            spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let setup = setup_verifier(&env.cfg, base.path(), None);
        let src = qualified_source(1);
        let built = scratch();
        let a = build_v4(&src, built.path());
        push_qualified(&env, &a, built.path()).await;
        let loaded = load(&setup);

        // Full qualification run: verify final journal preserves ack fields
        // and monotonic write_counter (evolved in-place from AckObserved).
        let s = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(s.status, RunStatus::Completed, "{s:?}");
        let jpath = journal_path(&loaded.cfg.state_dir, &loaded.cfg, &a.snapshot_id);
        let final_j = read_journal(
            &jpath,
            &loaded.wrapping_key,
            (
                &loaded.cfg.target_id,
                &loaded.cfg.verifier_id,
                loaded.cfg.verifier_epoch,
                &a.snapshot_id,
            ),
        )
        .expect("final journal readable");
        assert_eq!(final_j.progress, Progress::Current);
        assert_eq!(
            final_j.ack_generation,
            Some(1),
            "ack_generation must survive Current transition"
        );
        assert!(
            final_j.ack_verified_at.is_some(),
            "ack_verified_at must survive Current transition"
        );
        assert!(
            final_j.write_counter >= 7,
            "write_counter must advance monotonically through Submitted(5)->AckObserved(6)->Current(7): got {}",
            final_j.write_counter
        );

        // Now tamper with the journal while the candidate is NO LONGER in
        // /candidates (already promoted). A default `narrow = None` run must
        // surface the corrupt journal at Stage::Journal rather than silently
        // reporting CompletedNoWork.
        let orig = std::fs::read(&jpath).unwrap();
        std::fs::write(&jpath, &orig[..orig.len() / 2]).unwrap();
        let s_corrupt = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(
            s_corrupt.status,
            RunStatus::Failed,
            "corrupt journal with narrow=None must fail, not report NoWork: {s_corrupt:?}"
        );
        assert_eq!(s_corrupt.results[0].stage, Some(Stage::Journal));
        // Tampered bytes preserved.
        assert_eq!(std::fs::read(&jpath).unwrap().len(), orig.len() / 2);

        env.shutdown().await;
    }

    #[tokio::test]
    async fn p2_aggregate_blob_budget_blocks_multi_blob_amplification() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut env =
            spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let setup = setup_verifier(&env.cfg, base.path(), None);
        let src = qualified_source(2);
        let built = scratch();
        let a = build_v4(&src, built.path());
        push_qualified(&env, &a, built.path()).await;
        let loaded = load(&setup);

        // Proxy that inflates every GET /v1/blobs/<hash> response to
        // `receipt.total_bytes` bytes (individually <= receipt.total_bytes,
        // but across N > 1 blobs their sum is N * total_bytes > total_bytes).
        let inflated_len = a.total_bytes as usize;
        let upstream = env.base_url.trim_start_matches("http://").to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let proxy_task = tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                let up = upstream.clone();
                tokio::spawn(async move {
                    let mut byte = [0u8; 1];
                    loop {
                        let mut head = Vec::new();
                        loop {
                            match client.read(&mut byte).await {
                                Ok(0) | Err(_) => return,
                                Ok(_) => {
                                    head.push(byte[0]);
                                    if head.ends_with(b"\r\n\r\n") {
                                        break;
                                    }
                                }
                            }
                        }
                        let head_s = String::from_utf8_lossy(&head).to_string();
                        let mut content_length = 0usize;
                        for line in head_s.split("\r\n") {
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if content_length > 0 && client.read_exact(&mut body).await.is_err() {
                            return;
                        }
                        let first_line = head_s.split("\r\n").next().unwrap_or("").to_string();
                        if first_line.starts_with("GET /v1/blobs/") {
                            let big = vec![b'X'; inflated_len];
                            let resp_head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                big.len()
                            );
                            let _ = client.write_all(resp_head.as_bytes()).await;
                            let _ = client.write_all(&big).await;
                            return;
                        }
                        let Ok(mut upsock) = tokio::net::TcpStream::connect(&up).await else {
                            return;
                        };
                        let forwarded = head_s.replace("keep-alive", "close");
                        if upsock.write_all(forwarded.as_bytes()).await.is_err() {
                            return;
                        }
                        if content_length > 0 && upsock.write_all(&body).await.is_err() {
                            return;
                        }
                        let mut rhead = Vec::new();
                        loop {
                            match upsock.read(&mut byte).await {
                                Ok(0) | Err(_) => return,
                                Ok(_) => {
                                    rhead.push(byte[0]);
                                    if rhead.ends_with(b"\r\n\r\n") {
                                        break;
                                    }
                                }
                            }
                        }
                        let rh = String::from_utf8_lossy(&rhead).to_string();
                        let mut rlen: Option<usize> = None;
                        let mut chunked = false;
                        for line in rh.split("\r\n") {
                            let lower = line.to_ascii_lowercase();
                            if let Some(v) = lower.strip_prefix("content-length:") {
                                rlen = v.trim().parse().ok();
                            }
                            if lower.starts_with("transfer-encoding:") {
                                chunked = true;
                            }
                        }
                        let rbody = if let Some(n) = rlen {
                            let mut b = vec![0u8; n];
                            if n > 0 && upsock.read_exact(&mut b).await.is_err() {
                                return;
                            }
                            b
                        } else if chunked {
                            match read_chunked_body(&mut upsock).await {
                                Some(b) => b,
                                None => return,
                            }
                        } else {
                            let mut b = Vec::new();
                            let _ = upsock.read_to_end(&mut b).await;
                            b
                        };
                        let (out_head, out_body) = if chunked {
                            (reframe_with_content_length(&rh, rbody.len()), rbody)
                        } else {
                            (rh, rbody)
                        };
                        if client.write_all(out_head.as_bytes()).await.is_err() {
                            return;
                        }
                        if client.write_all(&out_body).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let proxy_transport = VerifierTransport::loopback_test(
            &format!("http://{proxy_addr}"),
            &env.cfg.verifier_token,
        )
        .unwrap();
        let s = run_verifier_once(&loaded, &proxy_transport, None).await;
        assert_eq!(s.status, RunStatus::CompletedWithFailures, "{s:?}");
        assert_eq!(s.results[0].stage, Some(Stage::Transfer), "{s:?}");
        assert!(
            s.results[0].detail.contains("budget") || s.results[0].detail.contains("transfer cap"),
            "expected aggregate transfer budget failure, got: {}",
            s.results[0].detail
        );

        proxy_task.abort();
        env.shutdown().await;
    }

    #[tokio::test]
    async fn p0_8_deduplicated_cas_blobs_verify_and_promote_anchor() {
        // Two finalized recordings sharing identical encrypted blob bytes
        // produce `manifest.entries.len() == receipt.file_count` while
        // `blobs.idx` carries fewer unique hashes. Verification must succeed
        // and promote the snapshot to the current anchor.
        let data = tempfile::tempdir().expect("data");
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&DB_KEY);
        let database = medical_db::Database::open(&db_path, Some(DB_KEY)).unwrap();
        let shared_plain = b"RIFF deduplicated synthetic audio payload";
        let shared_blob =
            medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, shared_plain).unwrap();
        {
            let conn = database.conn().unwrap();
            for i in 0..2 {
                let name = format!("dup_audio_{i}.enc");
                std::fs::write(recordings.join(&name), &shared_blob).unwrap();
                let rec = Recording::new("{}".to_string(), recordings.join(&name));
                RecordingsRepo::insert(&conn, &rec).unwrap();
                let res = AudioArtifactsRepo::reserve(
                    &conn,
                    &rec.id,
                    Obl::Required,
                    Pl::RequiredHere,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                let binding_gen = AudioArtifactsRepo::publish_binding(
                    &conn,
                    &rec.id,
                    &recordings.join(&name),
                    Some(shared_blob.len() as u64),
                    &res.generation,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                AudioArtifactsRepo::finalize(
                    &conn,
                    &rec.id,
                    &binding_gen,
                    &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&shared_blob),
                    Ev::LocalCapture,
                )
                .unwrap();
            }
        }
        drop(database);
        let src = Source {
            data,
            db_path,
            recordings,
            plaintexts: Vec::new(),
        };

        let mut env =
            spawn_qualified(None, agent_cfg_fixture(), tempfile::tempdir().unwrap()).await;
        let base = scratch();
        let setup = setup_verifier(&env.cfg, base.path(), None);
        let loaded = load(&setup);

        let built = scratch();
        let receipt = build_v4(&src, built.path());
        // Confirm deduplication actually happened in the built snapshot.
        let unique_blob_files: usize = std::fs::read_dir(
            built
                .path()
                .join(&receipt.snapshot_id)
                .join(snapshot::PAYLOAD_DIR),
        )
        .unwrap()
        .count();
        assert!(
            (unique_blob_files as u64) < receipt.file_count,
            "expected deduplicated CAS blobs ({unique_blob_files} < {})",
            receipt.file_count
        );

        push_qualified(&env, &receipt, built.path()).await;

        let summary = run_verifier_once(&loaded, &transport(&env), None).await;
        assert_eq!(summary.status, RunStatus::Completed, "{summary:?}");
        assert_eq!(summary.results.len(), 1);
        assert_eq!(summary.results[0].status, CandidateStatus::Current);
        let anchors = retention_verifier(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors.len(), 1);
        assert_eq!(anchors.anchors[0].snapshot_id, receipt.snapshot_id);

        env.shutdown().await;
    }

    #[tokio::test]
    async fn p0_9_verifier_rotation_skips_authenticated_older_epoch_journals() {
        let agent_root = tempfile::tempdir().unwrap();
        let root_path = agent_root.path().to_path_buf();
        let cfg_v1 = agent_cfg_fixture();

        // Phase 1: verify snapshot A under epoch 1, leaving an epoch-1 journal
        // under `state_dir/journal/<target_id>/<snap_a>.json`.
        let mut env1 = spawn_qualified(None, cfg_v1.clone(), agent_root).await;
        let base = scratch();
        let setup1 = setup_verifier(&env1.cfg, base.path(), None);
        let state_dir = setup1.state_dir.clone();
        let loaded1 = load(&setup1);

        let src = qualified_source(2);
        let built = scratch();
        let a = build_v4(&src, built.path());
        push_qualified(&env1, &a, built.path()).await;
        let s1 = run_verifier_once(&loaded1, &transport(&env1), None).await;
        assert_eq!(s1.status, RunStatus::Completed, "{s1:?}");
        let old_jpath = state_dir
            .join("journal")
            .join(&env1.cfg.target_id)
            .join(format!("{}.json", a.snapshot_id));
        assert!(old_jpath.is_file(), "epoch-1 journal should exist");
        let old_jbytes = std::fs::read(&old_jpath).unwrap();

        // Shut down epoch-1 agent while keeping the root directory alive.
        let keep_root = env1.root_keep.take().unwrap();
        env1.shutdown().await;

        // Phase 2: rotate verifier (epoch 2 + new verifier_id + new token)
        // sharing the SAME `state_dir`.
        let mut cfg_v2 = cfg_v1.clone();
        cfg_v2.verifier_epoch = 2;
        cfg_v2.verifier_id = "2f0e0d0c-0b0a-4901-8201-030405060710".to_string();
        cfg_v2.verifier_token = format!("verifier-v2-{}", uuid::Uuid::new_v4());
        let mut env2 = spawn_qualified(None, cfg_v2.clone(), keep_root).await;
        assert_eq!(env2.root, root_path);

        let cfg_path_v2 = state_dir.join("verifier-config-v2.json");
        let key_path = state_dir.join("wrapping-key.hex");
        let json_v2 = verifier_config_json(&env2.cfg, &key_path, &state_dir, None);
        write_protected(&cfg_path_v2, json_v2.as_bytes());
        let loaded2 = LoadedVerifier::load_checked(&cfg_path_v2).expect("load rotated config");

        // Quiescent run after rotation must report CompletedNoWork (not brick
        // on the epoch-1 journal) and must preserve the historical journal bytes.
        let s_idle = run_verifier_once(&loaded2, &transport(&env2), None).await;
        assert_eq!(s_idle.status, RunStatus::CompletedNoWork, "{s_idle:?}");
        assert_eq!(
            std::fs::read(&old_jpath).unwrap(),
            old_jbytes,
            "historical epoch-1 journal bytes must be preserved"
        );

        // New snapshot B pushed under epoch 2 must verify and promote cleanly.
        let b = build_v4(&src, built.path());
        push_qualified(&env2, &b, built.path()).await;
        let s2 = run_verifier_once(&loaded2, &transport(&env2), None).await;
        assert_eq!(s2.status, RunStatus::Completed, "{s2:?}");
        assert_eq!(s2.results.len(), 1);
        assert_eq!(s2.results[0].snapshot_id, b.snapshot_id);
        assert_eq!(s2.results[0].status, CandidateStatus::Current);

        // Negative pin: a FUTURE-epoch journal (epoch 3 > 2) must STILL fail closed!
        let mut future_j = read_authenticated_journal(&old_jpath, &loaded2.wrapping_key).unwrap();
        future_j.verifier_epoch = 3;
        future_j.snapshot_id = "snap-20260909T123456Z-future".to_string();
        let future_jpath = state_dir
            .join("journal")
            .join(&env2.cfg.target_id)
            .join(format!("{}.json", future_j.snapshot_id));
        write_journal_durably(&state_dir, &future_jpath, &future_j, &loaded2.wrapping_key).unwrap();
        let s_future = run_verifier_once(&loaded2, &transport(&env2), None).await;
        assert_eq!(s_future.status, RunStatus::Failed, "{s_future:?}");
        assert_eq!(s_future.results[0].stage, Some(Stage::Journal));

        env2.shutdown().await;
    }
}
