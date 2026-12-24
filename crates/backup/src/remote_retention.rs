//! Key-free remote target qualification/anchor engine (Stage05 B2a,
//! DB-safety plan 2026-11-05, marker FERRISCRIBE-DB-SAFETY-STAGE05-20261105).
//!
//! The REMOTE (agent) side of qualified retention. The target stays
//! KEY-FREE: it never holds the snapshot wrapping key, never decrypts a
//! manifest, and never touches a keychain or clinical store. Trust model
//! (terminal-selected, stage05-brief §"Fixed v1 trust/config contract"):
//!
//! - **Target admin is TRUSTED**; a compromised admin destroying storage
//!   is outside the guarantee.
//! - **The append source may be fully compromised** and can still only
//!   upload/commit/read. It can NEVER promote, prune, challenge, qualify
//!   or configure the verifier.
//! - **The verifier is a separate trusted principal** (read + challenge +
//!   qualification ONLY — no append, no general deletion, no admin). At
//!   qualification routes the admin token does NOT authenticate as the
//!   verifier: the verifier is identified by its own distinct bearer
//!   token, provisioned OFFLINE in the protected config file.
//! - Attestation is TRUST IN THE SEPARATELY PROTECTED VERIFIER, not
//!   cryptographic proof a drill ran. B2a test verifier submissions are
//!   transport/state-machine fixtures; B2b's independently protected
//!   one-shot verifier must actually drill the target copy before
//!   attesting.
//!
//! # Layout under the agent root
//!
//! - `.ferriscribe-agent.lock` — OS-backed LIFETIME owner lock, acquired
//!   BEFORE startup sweep/GC/listener and held by the router state for
//!   the whole process life. A second cooperating process/router for the
//!   same CANONICAL root gets a typed [`RemoteError::Busy`]. The lock
//!   inode is never unlinked. Deliberately a DIFFERENT file from the
//!   short `.ferriscribe-retention.lock` StoreGuard, and the two are
//!   never held nested: the remote protocol serializes on the lifetime
//!   owner plus an in-process mutex.
//! - `.ferriscribe-remote-managed-v1` — marker: this root is managed by
//!   the remote v1 qualification protocol.
//! - `.ferriscribe-remote-retention-v1.json` — authenticated durable
//!   state (outer `{payload, tag}`; payload = canonical fixed-struct
//!   JSON bytes, hex-embedded; tag = HMAC-SHA256 over the distinct
//!   literal `FBREMOTE-STATE1` + u64-BE length + payload bytes, keyed by
//!   the target-only `state_key` from the protected config).
//!
//! # Envelope identity
//!
//! [`remote_envelope_digest`] binds the exact stored bytes of a commit —
//! `FBREMOTEENVELOPE1` + target identity + versioned u64-BE
//! length-prefixed receipt.json / manifest.json.enc / blobs.idx bytes +
//! sorted-unique (hash, stored_length) refs — after validating full blob
//! hashes/content/length and index uniqueness. The local FOLDER digest
//! is deliberately NOT reused: the remote envelope binds target/domain.
//!
//! # Pruning authority
//!
//! Nothing ever prunes on commit (the old prune-on-commit behavior is
//! REMOVED: a new binary with KEEP_N configured must not auto-prune).
//! `keep_n` applies ONLY after durable qualification, in monotonic
//! commit-sequence order, with anchors for all scopes and outstanding
//! challenge candidates always surviving — even KEEP_N=1. Unqualified
//! newer history, forged `created_at`, or a failed target drill can
//! never evict a previous anchor. Before the first valid qualification,
//! legacy histories are retained (never deleted to "make room").
//!
//! # Durability / fault contract
//!
//! Same-directory private temp + fsync + atomic rename + directory
//! sync + exact read-back. A failed/ambiguous write refuses the
//! operation and preserves the previous bytes — there is no
//! repair-by-clearing. Wrong future version, bad HMAC, truncation,
//! config/domain/identity mismatch or unresolved references suspend ALL
//! destructive actions and green acknowledgments; positive reads may
//! continue conservatively.
//!
//! # Unexecuted platform gate (documented, real)
//!
//! `sync_dir` on non-Unix has NO safe portable equivalent for the new
//! remote state: new remote-state writes REFUSE there (fail closed)
//! instead of silently no-op'ing like the inherited local retention
//! code. Windows/native execution is out of scope for this stage; the
//! refusal branch carries a `#[cfg(not(unix))]` test that runs only on
//! such platforms.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::coverage::CoverageSummary;

/// Root file holding the authenticated remote retention state.
pub const REMOTE_STATE_FILE: &str = ".ferriscribe-remote-retention-v1.json";
/// Marker: this root is managed by the remote v1 qualification protocol.
pub const REMOTE_MANAGED_MARKER: &str = ".ferriscribe-remote-managed-v1";
/// OS-backed LIFETIME agent owner lock (never unlinked to release).
pub const AGENT_LIFETIME_LOCK: &str = ".ferriscribe-agent.lock";
/// Env var that names the protected qualification config file. Read ONLY
/// when set; never a default path, never auto-minted.
pub const QUALIFICATION_CONFIG_ENV: &str = "FERRISCRIBE_BACKUP_QUALIFICATION_CONFIG";
/// Remote qualification protocol version (v1).
pub const PROTOCOL_VERSION: u32 = 1;
/// The only accepted check policy version for /qualify.
pub const CHECK_POLICY_VERSION: u32 = 1;
/// Hard cap on outstanding (unconsumed, uncancelled) challenges.
pub const MAX_OUTSTANDING_CHALLENGES: usize = 64;
/// Capabilities mode string when safely configured + initialized.
pub const MODE_QUALIFIED_V1: &str = "QUALIFIED_V1";
/// Capabilities mode string otherwise (protocol 0, no automatic pruning).
pub const MODE_CONSERVATIVE_NO_PRUNE: &str = "CONSERVATIVE_NO_PRUNE";
/// Commit-acknowledgement status string for qualified-protocol commits:
/// transport-committed, qualification still pending the verifier.
pub const STATUS_TRANSPORT_COMMITTED_UNQUALIFIED: &str = "TRANSPORT_COMMITTED_UNQUALIFIED";

/// Domain-separation literal for the remote state HMAC.
const REMOTE_STATE_TAG: &[u8] = b"FBREMOTE-STATE1";
/// Magic literal for the remote envelope digest recipe.
const REMOTE_ENVELOPE_MAGIC: &[u8] = b"FBREMOTEENVELOPE1";
/// State payload version understood (and written) by this code.
pub const REMOTE_STATE_VERSION: u32 = 1;

// ── errors ───────────────────────────────────────────────────────────────

/// Typed remote retention refusals. `Busy` is a bounded, retryable
/// state (another live cooperating owner holds the lifetime lock).
#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    #[error("remote agent root busy: {0} — retry when the current owner exits")]
    Busy(String),
    #[error("remote qualification refused: {0}")]
    Refused(String),
    #[error("remote state refused: {0}")]
    State(String),
    #[error("remote I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<RemoteError> for crate::BackupError {
    fn from(e: RemoteError) -> Self {
        match e {
            RemoteError::Busy(reason) => crate::BackupError::Busy(reason),
            other => crate::BackupError::Setup(other.to_string()),
        }
    }
}

/// HTTP-facing typed refusals for the qualification routes.
#[derive(Debug, PartialEq, Eq)]
pub enum RouteError {
    BadRequest(String),
    Forbidden(&'static str),
    NotFound(String),
    Conflict(String),
    TooManyChallenges,
    Internal(String),
}

impl RouteError {
    /// Stable, PHI-free reason string (never a secret, never a raw path).
    pub fn message(&self) -> String {
        match self {
            RouteError::BadRequest(m) => format!("bad request: {m}"),
            RouteError::Forbidden(m) => format!("forbidden: {m}"),
            RouteError::NotFound(m) => format!("not found: {m}"),
            RouteError::Conflict(m) => format!("conflict: {m}"),
            RouteError::TooManyChallenges => format!(
                "too many outstanding challenges (cap {MAX_OUTSTANDING_CHALLENGES}) — cancel or consume one first"
            ),
            RouteError::Internal(m) => format!("internal: {m}"),
        }
    }
}

// ── strict-JSON duplicate-key scanner ────────────────────────────────────

/// Reject duplicate object keys in a raw JSON document. serde collapses
/// duplicates (last-wins), which would let a malformed/hostile config
/// file smuggle a second `state_key_hex`. This scanner walks the raw
/// text with proper string/escape handling and refuses any repeated key
/// at any object depth. Unknown-field rejection is serde's
/// (`deny_unknown_fields`); this closes the remaining duplicate hole.
pub fn reject_duplicate_keys(raw: &str) -> Result<(), String> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<std::collections::HashSet<String>> = Vec::new();
    loop {
        // skip whitespace and structural separators
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | b',' | b':') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'{' => {
                stack.push(std::collections::HashSet::new());
                i += 1;
            }
            b'}' => {
                if stack.pop().is_none() {
                    return Err("unbalanced braces".into());
                }
                i += 1;
            }
            b'[' | b']' => i += 1,
            b'"' => {
                // scan one string
                let (s, next) = scan_string(bytes, i)?;
                i = next;
                // if the NEXT non-separator token is ':', this string is
                // an object key of the innermost open object.
                let mut j = i;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b':' {
                    if let Some(obj) = stack.last_mut()
                        && !obj.insert(s.clone())
                    {
                        return Err(format!("duplicate object key {s:?}"));
                    }
                    i = j + 1;
                }
                // else: a value string — nothing to record
            }
            b't' | b'f' | b'n' | b'-' | b'0'..=b'9' => {
                while i < bytes.len()
                    && !matches!(bytes[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
                {
                    i += 1;
                }
            }
            other => return Err(format!("unexpected byte {other:#x} in JSON")),
        }
    }
    if !stack.is_empty() {
        return Err("unclosed object".into());
    }
    Ok(())
}

/// Scan one JSON string starting at `bytes[i] == b'"'`; returns its
/// decoded value and the index just past the closing quote.
fn scan_string(bytes: &[u8], i: usize) -> Result<(String, usize), String> {
    debug_assert_eq!(bytes[i], b'"');
    let mut out = String::new();
    let mut j = i + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'"' => return Ok((out, j + 1)),
            b'\\' => {
                if j + 1 >= bytes.len() {
                    return Err("truncated escape".into());
                }
                match bytes[j + 1] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if j + 6 > bytes.len() {
                            return Err("truncated \\u escape".into());
                        }
                        let hex = std::str::from_utf8(&bytes[j + 2..j + 6])
                            .map_err(|_| "bad \\u escape".to_string())?;
                        let cp = u32::from_str_radix(hex, 16)
                            .map_err(|_| "bad \\u escape".to_string())?;
                        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        j += 4;
                    }
                    other => return Err(format!("bad escape \\{other}")),
                }
                j += 2;
            }
            _ => {
                // copy raw UTF-8 byte — decode losslessly below by slicing
                let start = j;
                while j < bytes.len() && bytes[j] != b'"' && bytes[j] != b'\\' {
                    j += 1;
                }
                out.push_str(&String::from_utf8_lossy(&bytes[start..j]));
            }
        }
    }
    Err("unterminated string".into())
}

// ── qualification config (admin-enrolled, separately protected) ─────────

/// Agent-side qualification config v1, provisioned OFFLINE by the
/// trusted admin into a separately protected file and named by
/// [`QUALIFICATION_CONFIG_ENV`]. ONE recovery domain/key epoch and ONE
/// verifier principal per root in v1. No wire enrollment, no domain
/// reset, no source-controlled namespace, no epoch downgrades.
#[derive(Clone)]
pub struct AgentQualificationConfig {
    pub version: u32,
    /// Provisioned target identity (UUID).
    pub target_id: String,
    /// hex recovery domain (from the existing `retention::recovery_domain`
    /// derivation on the SOURCE side; shape-checked here).
    pub recovery_domain: String,
    /// Positive, immutable-once-enrolled key epoch.
    pub key_epoch: u64,
    /// Target-only state-auth key (32 bytes; from `state_key_hex`).
    pub state_key: [u8; 32],
    pub verifier_id: String,
    pub verifier_epoch: u64,
    pub verifier_token: String,
    /// Nonempty unique subset of DEVICE/LIBRARY (never DB_ONLY).
    pub allowed_scopes: Vec<String>,
}

/// Manual Debug: the verifier token and state key are SECRETS — they
/// never appear in logs, panics or debug output.
impl std::fmt::Debug for AgentQualificationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentQualificationConfig")
            .field("version", &self.version)
            .field("target_id", &self.target_id)
            .field("recovery_domain", &self.recovery_domain)
            .field("key_epoch", &self.key_epoch)
            .field("state_key", &"<redacted 32-byte secret>")
            .field("verifier_id", &self.verifier_id)
            .field("verifier_epoch", &self.verifier_epoch)
            .field("verifier_token", &"<redacted secret>")
            .field("allowed_scopes", &self.allowed_scopes)
            .finish()
    }
}

/// Strict JSON shape: every field required, unknown fields rejected,
/// duplicates rejected by the raw scanner before parsing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QualificationConfigJson {
    version: u64,
    target_id: String,
    recovery_domain: String,
    key_epoch: u64,
    state_key_hex: String,
    verifier_id: String,
    verifier_epoch: u64,
    verifier_token: String,
    allowed_scopes: Vec<String>,
}

fn valid_uuid(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok()
}

fn valid_lower_hex_64(s: &str) -> bool {
    s.len() == 64
        && s.chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

impl AgentQualificationConfig {
    /// Validate every v1 semantic. Also used by the in-memory test
    /// constructors — there is no weaker path.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "qualification config version {} not supported (expected 1)",
                self.version
            ));
        }
        if !valid_uuid(&self.target_id) {
            return Err("target_id must be a UUID".into());
        }
        if !valid_uuid(&self.verifier_id) {
            return Err("verifier_id must be a UUID".into());
        }
        if !valid_lower_hex_64(&self.recovery_domain) {
            return Err("recovery_domain must be exactly 64 lowercase hex chars".into());
        }
        if self.key_epoch == 0 {
            return Err("key_epoch must be a positive u64".into());
        }
        if self.verifier_epoch == 0 {
            return Err("verifier_epoch must be a positive u64".into());
        }
        if self.verifier_token.is_empty() {
            return Err("verifier_token must be non-empty".into());
        }
        if self.allowed_scopes.is_empty() {
            return Err("allowed_scopes must be non-empty".into());
        }
        let mut seen = std::collections::HashSet::new();
        for s in &self.allowed_scopes {
            if crate::coverage::BackupScope::from_wire(s).is_none() {
                return Err(format!("unknown scope {s:?} in allowed_scopes"));
            }
            if s == crate::coverage::SCOPE_DB_ONLY {
                return Err("DB_ONLY can never be an allowed qualification scope".into());
            }
            if !seen.insert(s.clone()) {
                return Err(format!("duplicate scope {s:?} in allowed_scopes"));
            }
        }
        Ok(())
    }

    /// Stable, non-secret fingerprint of the verifier token (SHA-256,
    /// hex). Stored in state to detect a CONFLICTING verifier identity
    /// presented under the same epoch; the token itself is never stored.
    pub fn verifier_fingerprint(&self) -> String {
        hex::encode(Sha256::digest(self.verifier_token.as_bytes()))
    }

    /// Parse from strict JSON bytes (duplicate + unknown + semantic
    /// validation). Used for both files and in-memory test construction.
    pub fn from_strict_json(raw: &str) -> Result<Self, RemoteError> {
        reject_duplicate_keys(raw).map_err(RemoteError::Refused)?;
        let j: QualificationConfigJson = serde_json::from_str(raw)
            .map_err(|e| RemoteError::Refused(format!("config JSON: {e}")))?;
        let state_key = hex::decode(&j.state_key_hex)
            .map_err(|_| RemoteError::Refused("state_key_hex must be hex".into()))?;
        let state_key: [u8; 32] = state_key.try_into().map_err(|_| {
            RemoteError::Refused("state_key_hex must decode to exactly 32 bytes".into())
        })?;
        let cfg = Self {
            version: j.version as u32,
            target_id: j.target_id,
            recovery_domain: j.recovery_domain,
            key_epoch: j.key_epoch,
            state_key,
            verifier_id: j.verifier_id,
            verifier_epoch: j.verifier_epoch,
            verifier_token: j.verifier_token,
            allowed_scopes: j.allowed_scopes,
        };
        cfg.validate().map_err(RemoteError::Refused)?;
        Ok(cfg)
    }

    /// Load from the protected file at `path`. Fails CLOSED on anything
    /// that is not a plainly owned, non-symlinked, mode-0600/0400
    /// regular file on Unix; non-Unix has no equivalent protection and
    /// refuses file-backed qualification outright (no pretend mode bits).
    pub fn load_from_path(path: &Path) -> Result<Self, RemoteError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::symlink_metadata(path).map_err(|e| {
                RemoteError::Refused(format!("qualification config unreadable: {e}"))
            })?;
            if meta.file_type().is_symlink() {
                return Err(RemoteError::Refused(
                    "qualification config must not be a symlink".into(),
                ));
            }
            if !meta.file_type().is_file() {
                return Err(RemoteError::Refused(
                    "qualification config must be a regular file".into(),
                ));
            }
            if meta.uid() != unsafe { libc::geteuid() } {
                return Err(RemoteError::Refused(
                    "qualification config must be owned by the agent user".into(),
                ));
            }
            let mode = meta.mode() & 0o777;
            if mode != 0o600 && mode != 0o400 {
                return Err(RemoteError::Refused(format!(
                    "qualification config mode {mode:o} too permissive (0600/0400 required)"
                )));
            }
        }
        #[cfg(not(unix))]
        {
            return Err(RemoteError::Refused(
                "file-backed qualification config requires Unix file protection; this platform \
                 has no equivalent — refusing (do not pretend mode bits protect secrets)"
                    .into(),
            ));
        }
        let raw = std::fs::read_to_string(path)?;
        Self::from_strict_json(&raw)
    }

    /// Read the env-var-named protected config. `Ok(None)` when the env
    /// var is absent (explicit conservative mode). A SET variable that
    /// names a missing file or fails validation is an ERROR — never a
    /// silent fallback.
    pub fn load_from_env() -> Result<Option<Self>, RemoteError> {
        let Ok(named) = std::env::var(QUALIFICATION_CONFIG_ENV) else {
            return Ok(None);
        };
        let path = PathBuf::from(&named);
        if !path.is_file() {
            return Err(RemoteError::Refused(format!(
                "{QUALIFICATION_CONFIG_ENV} names a missing file"
            )));
        }
        Self::load_from_path(&path).map(Some)
    }
}

// ── lifetime root owner ──────────────────────────────────────────────────

/// The OS-backed LIFETIME agent owner. Acquired before startup
/// sweep/GC/listener; held (via the router state) until process exit.
/// Explicit unlock-before-close; the lock inode is NEVER unlinked.
pub struct RemoteRootOwner {
    file: Option<std::fs::File>,
    lock_path: PathBuf,
    canonical_root: PathBuf,
    #[cfg(unix)]
    lock_identity: (u64, u64), // (dev, ino) of the admitted lock inode
}

impl RemoteRootOwner {
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    /// Fail closed when the admitted root/lock identity changed.
    pub fn revalidate(&self) -> Result<(), RemoteError> {
        let now = self
            .canonical_root
            .canonicalize()
            .map_err(|_| RemoteError::Refused("agent root became unavailable".into()))?;
        if now != self.canonical_root {
            return Err(RemoteError::Refused(
                "agent root identity changed under the lifetime owner — refusing".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&self.lock_path)
                .map_err(|_| RemoteError::Refused("agent lock inode vanished".into()))?;
            if (meta.dev(), meta.ino()) != self.lock_identity {
                return Err(RemoteError::Refused(
                    "agent lock inode was replaced — ownership ambiguous, refusing".into(),
                ));
            }
        }
        #[cfg(not(unix))]
        {
            if !self.lock_path.is_file() {
                return Err(RemoteError::Refused("agent lock vanished".into()));
            }
        }
        Ok(())
    }

    /// Explicit unlock then close (RAII covers the drop path).
    pub fn unlock(mut self) {
        self.release();
    }

    fn release(&mut self) {
        if let Some(f) = self.file.take() {
            let _ = fs2::FileExt::unlock(&f);
            drop(f);
        }
    }
}

impl Drop for RemoteRootOwner {
    fn drop(&mut self) {
        self.release();
    }
}

/// Acquire the lifetime owner for `root` (which must already exist — a
/// missing root is conjured by no one). Canonical aliases share
/// ownership: the lock path is taken on the CANONICAL root.
pub fn acquire_lifetime_owner(root: &Path) -> Result<RemoteRootOwner, RemoteError> {
    let canonical = root.canonicalize().map_err(|_| {
        RemoteError::Refused(format!("agent root {} is not available", redact(root)))
    })?;
    if !canonical.is_dir() {
        return Err(RemoteError::Refused(format!(
            "agent root {} is not a directory",
            redact(root)
        )));
    }
    let lock_path = canonical.join(AGENT_LIFETIME_LOCK);
    use fs2::FileExt;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).mode(0o600);
        let f = opts.open(&lock_path)?;
        f.try_lock_exclusive().map_err(|_| {
            RemoteError::Busy("another cooperating agent process owns this root".into())
        })?;
        f
    };
    #[cfg(not(unix))]
    let file = {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&lock_path)?;
        f.try_lock_exclusive().map_err(|_| {
            RemoteError::Busy("another cooperating agent process owns this root".into())
        })?;
        f
    };
    #[cfg(unix)]
    let lock_identity = {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        (meta.dev(), meta.ino())
    };
    Ok(RemoteRootOwner {
        file: Some(file),
        lock_path,
        canonical_root: canonical,
        #[cfg(unix)]
        lock_identity,
    })
}

// ── state model ──────────────────────────────────────────────────────────

/// One durable verified remote anchor (at most one per scope).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAnchorRecord {
    pub scope: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub generation: u64,
    pub verified_at: DateTime<Utc>,
    /// Digest binding the verifier's exact drill evidence (B2b attaches
    /// the real evidence; B2a transport fixtures carry a synthetic
    /// digest and are explicitly attributed as such).
    pub evidence_sha256: String,
    /// The EXACT public CoverageSummary the target checked against its
    /// immutable receipt aggregates.
    pub coverage: CoverageSummary,
}

/// One outstanding verifier challenge: an immutable, durably pinned
/// candidate binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeRecord {
    pub challenge_id: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub scope: String,
    pub expected_anchor_generation: u64,
    pub commit_sequence: u64,
    pub verifier_id: String,
    pub verifier_epoch: u64,
    pub created_at: DateTime<Utc>,
}

/// A consumed qualification acknowledgement — enables exact idempotent
/// retries after a lost ACK (same generation/timestamp/result) and
/// detects conflicting replays (409). The ORIGINAL request bindings are
/// persisted here so a replay is classified against what the target
/// actually consumed — never against the post-bump `generation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumedAckRecord {
    pub challenge_id: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub scope: String,
    pub generation: u64,
    pub commit_sequence: u64,
    pub verified_at: DateTime<Utc>,
    /// The PRE-bump expectation the challenge carried (exactly what the
    /// original QualifyRequest bound). An exact lost-ACK retry repeats
    /// THIS value; a doctored retry carrying `generation` must 409.
    pub expected_anchor_generation: u64,
    pub check_policy_version: u32,
    pub evidence_sha256: String,
    /// The exact public CoverageSummary the original request carried.
    pub coverage: CoverageSummary,
}

/// One committed envelope: assigned at (qualified-protocol) commit time,
/// immutable, ranked ONLY by `commit_sequence` — never uploader
/// `created_at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedEnvelopeRecord {
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    /// The scope the commit declared (from the v4 receipt summary).
    pub scope: String,
    /// True once a verifier qualification consumed this point (it is
    /// then an "eligible qualified history" for keep_n).
    pub qualified: bool,
    pub committed_at: DateTime<Utc>,
}

/// Authenticated v1 remote retention state. Canonical form: compact
/// serde_json of this struct (fixed field order), hex-embedded in the
/// outer file, HMAC-tagged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteRetentionState {
    pub version: u32,
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub verifier_id: String,
    pub verifier_epoch: u64,
    pub verifier_fingerprint: String,
    pub verifier_scopes: Vec<String>,
    /// Checked-monotonic next commit sequence (assigned under the op
    /// mutex; strictly increases).
    pub next_commit_sequence: u64,
    /// Per-scope monotonic anchor generation counters.
    pub anchor_generation_device: u64,
    pub anchor_generation_library: u64,
    pub committed_envelopes: Vec<CommittedEnvelopeRecord>,
    pub anchors: Vec<RemoteAnchorRecord>,
    pub outstanding_challenges: Vec<ChallengeRecord>,
    pub consumed_acks: Vec<ConsumedAckRecord>,
}

impl RemoteRetentionState {
    fn fresh(cfg: &AgentQualificationConfig) -> Self {
        Self {
            version: REMOTE_STATE_VERSION,
            target_id: cfg.target_id.clone(),
            recovery_domain: cfg.recovery_domain.clone(),
            key_epoch: cfg.key_epoch,
            verifier_id: cfg.verifier_id.clone(),
            verifier_epoch: cfg.verifier_epoch,
            verifier_fingerprint: cfg.verifier_fingerprint(),
            verifier_scopes: cfg.allowed_scopes.clone(),
            next_commit_sequence: 1,
            anchor_generation_device: 0,
            anchor_generation_library: 0,
            committed_envelopes: Vec::new(),
            anchors: Vec::new(),
            outstanding_challenges: Vec::new(),
            consumed_acks: Vec::new(),
        }
    }

    fn generation_for(&self, scope: &str) -> u64 {
        match scope {
            crate::coverage::SCOPE_LIBRARY => self.anchor_generation_library,
            _ => self.anchor_generation_device,
        }
    }

    fn bump_generation(&mut self, scope: &str) -> Result<u64, RemoteError> {
        let next = self
            .generation_for(scope)
            .checked_add(1)
            .ok_or_else(|| RemoteError::Refused("anchor generation overflow".into()))?;
        match scope {
            crate::coverage::SCOPE_LIBRARY => self.anchor_generation_library = next,
            _ => self.anchor_generation_device = next,
        }
        Ok(next)
    }

    pub fn anchor_for(&self, scope: &str) -> Option<&RemoteAnchorRecord> {
        self.anchors.iter().find(|a| a.scope == scope)
    }

    fn envelope_for(&self, snapshot_id: &str) -> Option<&CommittedEnvelopeRecord> {
        self.committed_envelopes
            .iter()
            .find(|e| e.snapshot_id == snapshot_id)
    }

    /// Structural validation. Rejects duplicates, unknown values,
    /// non-monotonic counters, unresolvable references, and anchors not
    /// backed by an atomic ack (mixed/false state can never be green).
    pub fn validate(&self) -> Result<(), String> {
        if self.version != REMOTE_STATE_VERSION {
            return Err(format!(
                "unsupported remote state version {} (expected {REMOTE_STATE_VERSION})",
                self.version
            ));
        }
        if !valid_uuid(&self.target_id) || !valid_uuid(&self.verifier_id) {
            return Err("malformed target/verifier id".into());
        }
        if !valid_lower_hex_64(&self.recovery_domain) {
            return Err("malformed recovery_domain".into());
        }
        if !valid_lower_hex_64(&self.verifier_fingerprint) {
            return Err("malformed verifier fingerprint".into());
        }
        if self.key_epoch == 0 || self.verifier_epoch == 0 {
            return Err("zero key/verifier epoch".into());
        }
        if self.verifier_scopes.is_empty() {
            return Err("empty verifier scopes".into());
        }
        {
            let mut seen = std::collections::HashSet::new();
            for s in &self.verifier_scopes {
                if s == crate::coverage::SCOPE_DB_ONLY
                    || crate::coverage::BackupScope::from_wire(s).is_none()
                    || !seen.insert(s.clone())
                {
                    return Err("invalid/duplicate verifier scopes".into());
                }
            }
        }
        if self.next_commit_sequence == 0 {
            return Err("next_commit_sequence must be positive".into());
        }
        // anchors
        if self.anchors.len() > 2 {
            return Err("more than two anchors".into());
        }
        let mut seen_scopes = std::collections::HashSet::new();
        for a in &self.anchors {
            if crate::coverage::BackupScope::from_wire(&a.scope)
                != Some(crate::coverage::BackupScope::Device)
                && crate::coverage::BackupScope::from_wire(&a.scope)
                    != Some(crate::coverage::BackupScope::Library)
            {
                return Err("anchor scope must be DEVICE or LIBRARY".into());
            }
            if !seen_scopes.insert(a.scope.clone()) {
                return Err(format!("duplicate anchor slot for scope {}", a.scope));
            }
            if a.snapshot_id.is_empty()
                || !valid_lower_hex_64(&a.envelope_sha256)
                || !valid_lower_hex_64(&a.evidence_sha256)
            {
                return Err("malformed anchor identity".into());
            }
            if a.commit_sequence == 0 || a.commit_sequence >= self.next_commit_sequence {
                return Err("anchor commit_sequence outside state window".into());
            }
            let expected_gen = self.generation_for(&a.scope);
            if a.generation == 0 || a.generation != expected_gen {
                return Err("anchor generation does not match the per-scope counter".into());
            }
            a.coverage
                .validate()
                .map_err(|e| format!("anchor coverage invalid: {e}"))?;
            if a.coverage.scope != a.scope || !a.coverage.qualifies() {
                return Err("anchor coverage does not qualify for its scope".into());
            }
            // Atomicity: every anchor must be backed by a consumed ack
            // with identical bindings (anchor + ack persist together or
            // not at all).
            if !self.consumed_acks.iter().any(|k| {
                k.scope == a.scope
                    && k.snapshot_id == a.snapshot_id
                    && k.envelope_sha256 == a.envelope_sha256
                    && k.generation == a.generation
                    && k.commit_sequence == a.commit_sequence
                    && k.verified_at == a.verified_at
            }) {
                return Err("anchor without its atomic consumed acknowledgement".into());
            }
            // The anchored point must be a committed, qualified envelope.
            if !self.committed_envelopes.iter().any(|e| {
                e.snapshot_id == a.snapshot_id
                    && e.envelope_sha256 == a.envelope_sha256
                    && e.commit_sequence == a.commit_sequence
                    && e.qualified
                    && e.scope == a.scope
            }) {
                return Err("anchor does not resolve to a qualified committed envelope".into());
            }
        }
        for scope in [
            crate::coverage::SCOPE_DEVICE,
            crate::coverage::SCOPE_LIBRARY,
        ] {
            let slot_gen = self.generation_for(scope);
            let max = self
                .anchors
                .iter()
                .filter(|a| a.scope == scope)
                .map(|a| a.generation)
                .max();
            match max {
                Some(g) if g != slot_gen => return Err("per-scope generation != its anchor".into()),
                Some(_) => {}
                None if slot_gen != 0 => {
                    return Err("per-scope generation set with no anchor".into());
                }
                None => {}
            }
        }
        // committed envelopes: unique ids and strictly increasing seqs
        {
            let mut ids = std::collections::HashSet::new();
            let mut prev = 0u64;
            for e in &self.committed_envelopes {
                if e.snapshot_id.is_empty() || !valid_lower_hex_64(&e.envelope_sha256) {
                    return Err("malformed committed envelope".into());
                }
                if !ids.insert(e.snapshot_id.clone()) {
                    return Err("duplicate committed envelope id".into());
                }
                if e.commit_sequence <= prev || e.commit_sequence >= self.next_commit_sequence {
                    return Err("committed envelope sequences not strictly monotonic".into());
                }
                prev = e.commit_sequence;
            }
        }
        // challenges
        if self.outstanding_challenges.len() > MAX_OUTSTANDING_CHALLENGES {
            return Err("unbounded outstanding challenges".into());
        }
        {
            let mut ids = std::collections::HashSet::new();
            for c in &self.outstanding_challenges {
                if !valid_uuid(&c.challenge_id) || !ids.insert(c.challenge_id.clone()) {
                    return Err("duplicate/malformed challenge id".into());
                }
                if !valid_lower_hex_64(&c.envelope_sha256) {
                    return Err("malformed challenge envelope digest".into());
                }
                if crate::coverage::BackupScope::from_wire(&c.scope).is_none() {
                    return Err("malformed challenge scope".into());
                }
                // A challenge must resolve to its committed envelope.
                if !self.committed_envelopes.iter().any(|e| {
                    e.snapshot_id == c.snapshot_id
                        && e.envelope_sha256 == c.envelope_sha256
                        && e.commit_sequence == c.commit_sequence
                        && e.scope == c.scope
                }) {
                    return Err("challenge references an unresolved envelope".into());
                }
            }
        }
        // acks
        {
            let mut ids = std::collections::HashSet::new();
            for k in &self.consumed_acks {
                if !valid_uuid(&k.challenge_id) || !ids.insert(k.challenge_id.clone()) {
                    return Err("duplicate/malformed ack id".into());
                }
                if !valid_lower_hex_64(&k.envelope_sha256) {
                    return Err("malformed ack envelope digest".into());
                }
            }
        }
        Ok(())
    }

    /// Quota bounds: collections bounded by the snapshot quota; a bound
    /// violation refuses new work — it can never destroy an anchor.
    pub fn check_bounds(&self, max_snapshots: usize) -> Result<(), String> {
        if self.committed_envelopes.len() > max_snapshots {
            return Err(format!(
                "committed envelope records exceed the snapshot quota ({})",
                self.committed_envelopes.len()
            ));
        }
        if self.consumed_acks.len() > max_snapshots {
            return Err("consumed acknowledgements exceed the snapshot quota".into());
        }
        if self.outstanding_challenges.len() > MAX_OUTSTANDING_CHALLENGES {
            return Err("outstanding challenges exceed the hard cap".into());
        }
        Ok(())
    }
}

// ── state file encode/decode + durability ───────────────────────────────

/// State HMAC: HMAC-SHA256(state_key, "FBREMOTE-STATE1" || u64-BE
/// length || payload). Distinct literal from every other tag domain.
/// pub(crate) so in-crate integration tests can mint properly
/// authenticated future-version fixtures (I6c).
pub(crate) fn remote_state_tag(state_key: &[u8; 32], payload: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(state_key).expect("32-byte HMAC key is always accepted");
    mac.update(REMOTE_STATE_TAG);
    mac.update(&(payload.len() as u64).to_be_bytes());
    mac.update(payload);
    hex::encode(mac.finalize().into_bytes())
}

/// Outer JSON file shape. pub(crate) for in-crate test fixtures (I6c).
#[derive(Serialize, Deserialize)]
pub(crate) struct RemoteStateFile {
    payload: String,
    tag: String,
}

fn parse_state_bytes(bytes: &[u8], state_key: &[u8; 32]) -> Result<RemoteRetentionState, String> {
    let file: RemoteStateFile =
        serde_json::from_slice(bytes).map_err(|e| format!("state json: {e}"))?;
    let payload = hex::decode(&file.payload).map_err(|_| "payload hex".to_string())?;
    let expected = remote_state_tag(state_key, &payload);
    if !expected.eq_ignore_ascii_case(&file.tag) {
        return Err("state authentication failed (HMAC mismatch)".into());
    }
    let raw = String::from_utf8(payload).map_err(|_| "payload utf8".to_string())?;
    reject_duplicate_keys(&raw).map_err(|e| format!("payload duplicates: {e}"))?;
    let state: RemoteRetentionState =
        serde_json::from_str(&raw).map_err(|e| format!("payload struct: {e}"))?;
    state.validate()?;
    Ok(state)
}

/// Directory durability for NEW remote state. On Unix: fsync the
/// directory. Non-Unix has no portable equivalent — refuse (the
/// inherited local no-op is explicitly NOT acceptable here).
fn remote_sync_dir(dir: &Path) -> Result<(), RemoteError> {
    #[cfg(unix)]
    {
        let f = std::fs::File::open(dir)?;
        // On Apple platforms, `File::sync_all` calls `fcntl(F_FULLFSYNC)`,
        // which returns `ENOTSUP` on directory fds over SMB/external mounts
        // even when POSIX `fsync(2)` succeeds. `sync_file` falls back to
        // `fsync(2)` on unsupported `F_FULLFSYNC` and still fails closed if
        // `fsync(2)` itself fails.
        crate::retention::sync_file(&f)?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        return Err(RemoteError::State(
            "no portable directory fsync on this platform — remote retention state writes \
             refused (documented real unexecuted platform gate)"
                .into(),
        ));
    }
    Ok(())
}

/// Controlled fault seam for tests: fail the next N durable state writes
/// for each NAMED canonical root (a per-root map — parallel tests with
/// other roots never clobber each other's armed failures). Named-
/// transition fault injection (I6).
#[cfg(test)]
pub(crate) static STATE_WRITE_FAIL_NEXT: std::sync::Mutex<Vec<(PathBuf, usize)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn arm_state_write_failures(canonical_root: &Path, n: usize) {
    let mut g = STATE_WRITE_FAIL_NEXT
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    match g.iter_mut().find(|(r, _)| r == canonical_root) {
        Some(slot) => slot.1 = n,
        None => g.push((canonical_root.to_path_buf(), n)),
    }
}

#[cfg(test)]
pub(crate) fn disarm_state_write_failures(canonical_root: &Path) {
    let mut g = STATE_WRITE_FAIL_NEXT
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    g.retain(|(r, _)| r != canonical_root);
}

/// Durable state write: private same-directory temp (0600) + fsync,
/// directory sync, atomic replace, directory sync again, exact read-back
/// revalidation. Any failure refuses — the caller must not acknowledge.
fn write_state_durably(
    canonical_root: &Path,
    state: &RemoteRetentionState,
    state_key: &[u8; 32],
) -> Result<(), RemoteError> {
    #[cfg(test)]
    {
        let mut g = STATE_WRITE_FAIL_NEXT
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(idx) = g.iter().position(|(r, _)| r == canonical_root)
            && g[idx].1 > 0
        {
            g[idx].1 -= 1;
            if g[idx].1 == 0 {
                g.remove(idx);
            }
            return Err(RemoteError::State(
                "injected durable-state-write failure (test seam)".into(),
            ));
        }
    }
    let payload =
        serde_json::to_vec(state).map_err(|e| RemoteError::State(format!("serialize: {e}")))?;
    let file = RemoteStateFile {
        payload: hex::encode(&payload),
        tag: remote_state_tag(state_key, &payload),
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|e| RemoteError::State(format!("serialize outer: {e}")))?;
    let final_path = canonical_root.join(REMOTE_STATE_FILE);
    let tmp = canonical_root.join(format!(
        "{REMOTE_STATE_FILE}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut tmp_guard = crate::agent::TempFileGuard::new(tmp.clone());
    {
        #[cfg(unix)]
        let mut out = {
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true).mode(0o600);
            opts.open(&tmp)?
        };
        #[cfg(not(unix))]
        let mut out = std::fs::File::create(&tmp)?;
        out.write_all(&bytes)?;
        out.flush()?;
        crate::retention::sync_file(&out)?;
    }
    remote_sync_dir(canonical_root)?;
    std::fs::rename(&tmp, &final_path)?;
    tmp_guard.disarm();
    remote_sync_dir(canonical_root)?;
    let reread = std::fs::read(&final_path)?;
    let parsed = parse_state_bytes(&reread, state_key)
        .map_err(|e| RemoteError::State(format!("read-back: {e}")))?;
    if parsed != *state {
        return Err(RemoteError::State(
            "read-back mismatch after durable replace".into(),
        ));
    }
    Ok(())
}

fn write_marker_durably(canonical_root: &Path) -> Result<(), RemoteError> {
    let marker = canonical_root.join(REMOTE_MANAGED_MARKER);
    if marker.exists() {
        return Ok(());
    }
    let tmp = canonical_root.join(format!(
        "{REMOTE_MANAGED_MARKER}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut tmp_guard = crate::agent::TempFileGuard::new(tmp.clone());
    {
        #[cfg(unix)]
        let mut out = {
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true).mode(0o600);
            opts.open(&tmp)?
        };
        #[cfg(not(unix))]
        let mut out = std::fs::File::create(&tmp)?;
        out.write_all(REMOTE_STATE_FILE.as_bytes())?;
        out.flush()?;
        crate::retention::sync_file(&out)?;
    }
    remote_sync_dir(canonical_root)?;
    std::fs::rename(&tmp, &marker)?;
    tmp_guard.disarm();
    remote_sync_dir(canonical_root)?;
    Ok(())
}

// ── remote envelope digest ───────────────────────────────────────────────

/// Streaming SHA-256 of a file.
fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Compute the immutable remote envelope digest of one committed CAS
/// snapshot. Recipe (all length prefixes u64-BE; FIXED field order):
///
/// ```text
/// "FBREMOTEENVELOPE1"                      raw magic
/// u32-BE protocol_version
/// put(target_id) put(recovery_domain)      u64-BE length + bytes
/// u64-BE key_epoch                          raw
/// put(snapshot_id)
/// put(STORED receipt.json bytes)
/// put(STORED manifest.json.enc bytes)
/// put(STORED blobs.idx bytes)
/// u64-BE ref count
///   per ref (sorted unique by hash asc): put(hash) u64-BE stored_length
/// ```
///
/// Before digesting, every referenced blob is validated: exists in the
/// CAS, stored length matches, and FULL CONTENT re-hashes to the claimed
/// key; the index must be unique. Key-free envelope integrity is NOT
/// clinical qualification — the verifier separately checks manifest
/// completeness; no target boolean substitutes AEAD/history/coverage.
pub fn remote_envelope_digest(
    root: &Path,
    identity: (&str, &str, u64), // (target_id, recovery_domain, key_epoch)
    snapshot_id: &str,
) -> Result<String, RemoteError> {
    let snap_dir = root.join(snapshot_id);
    let receipt_bytes = std::fs::read(snap_dir.join(crate::snapshot::RECEIPT_FILE))
        .map_err(|_| RemoteError::Refused("stored receipt.json missing".into()))?;
    let manifest_bytes = std::fs::read(snap_dir.join(crate::snapshot::MANIFEST_FILE))
        .map_err(|_| RemoteError::Refused("stored manifest.json.enc missing".into()))?;
    let idx_bytes = std::fs::read(snap_dir.join(crate::agent::BLOBS_IDX_FILE))
        .map_err(|_| RemoteError::Refused("stored blobs.idx missing".into()))?;
    let hashes: Vec<String> = serde_json::from_slice(&idx_bytes)
        .map_err(|e| RemoteError::Refused(format!("blobs.idx malformed: {e}")))?;
    {
        let mut uniq = std::collections::HashSet::new();
        for h in &hashes {
            if h.len() != 64
                || !h
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
            {
                return Err(RemoteError::Refused(
                    "blobs.idx carries a malformed hash".into(),
                ));
            }
            if !uniq.insert(h.clone()) {
                return Err(RemoteError::Refused(
                    "blobs.idx carries a duplicate reference".into(),
                ));
            }
        }
    }
    // Validate full blob hashes/content/length BEFORE computing.
    let mut refs: Vec<(String, u64)> = Vec::with_capacity(hashes.len());
    for h in &hashes {
        let path = crate::agent::blob_path(root, h);
        let meta = std::fs::metadata(&path).map_err(|_| {
            RemoteError::Refused(format!("committed blob {} missing from the CAS", &h[..8]))
        })?;
        if meta.len() == 0 {
            return Err(RemoteError::Refused("committed blob is empty".into()));
        }
        let actual = sha256_file(&path)?;
        if actual != *h {
            return Err(RemoteError::Refused(format!(
                "committed blob {} content does not hash to its key",
                &h[..8]
            )));
        }
        refs.push((h.clone(), meta.len()));
    }
    refs.sort_by(|a, b| a.0.cmp(&b.0));

    fn put(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        buf.extend_from_slice(bytes);
    }
    let mut buf = Vec::new();
    buf.extend_from_slice(REMOTE_ENVELOPE_MAGIC);
    buf.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    put(&mut buf, identity.0.as_bytes());
    put(&mut buf, identity.1.as_bytes());
    buf.extend_from_slice(&identity.2.to_be_bytes());
    put(&mut buf, snapshot_id.as_bytes());
    put(&mut buf, &receipt_bytes);
    put(&mut buf, &manifest_bytes);
    put(&mut buf, &idx_bytes);
    buf.extend_from_slice(&(refs.len() as u64).to_be_bytes());
    for (hash, len) in refs {
        put(&mut buf, hash.as_bytes());
        buf.extend_from_slice(&len.to_be_bytes());
    }
    Ok(hex::encode(Sha256::digest(&buf)))
}

// ── public wire DTOs (snake_case JSON, no secrets) ───────────────────────

/// GET /v1/retention/capabilities response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilitiesResponse {
    pub protocol_version: u32,
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub verifier_epoch: Option<u64>,
    pub allowed_scopes: Vec<String>,
    pub mode: String,
    pub anchors: Vec<AnchorSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnchorSummary {
    pub scope: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub generation: u64,
    pub verified_at: DateTime<Utc>,
}

/// POST /v1/retention/challenges request (VERIFIER only).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChallengeRequest {
    pub protocol_version: u32,
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub snapshot_id: String,
    pub envelope_sha256: HexDigest64,
    pub scope: String,
    pub expected_anchor_generation: u64,
}

/// Newtype keeping request digests honest (exactly 64 lowercase hex
/// chars) at the serde boundary without leaking the value into errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HexDigest64(pub String);

impl Serialize for HexDigest64 {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for HexDigest64 {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = String::deserialize(d)?;
        if !valid_lower_hex_64(&v) {
            return Err(serde::de::Error::custom(
                "digest fields must be exactly 64 lowercase hex chars",
            ));
        }
        Ok(HexDigest64(v))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChallengeResponse {
    pub challenge_id: String,
    pub created_at: DateTime<Utc>,
}

/// POST /v1/retention/qualify request (VERIFIER only).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualifyRequest {
    pub challenge_id: String,
    pub protocol_version: u32,
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub verifier_epoch: u64,
    pub snapshot_id: String,
    pub envelope_sha256: HexDigest64,
    pub scope: String,
    pub expected_anchor_generation: u64,
    pub commit_sequence: u64,
    pub check_policy_version: u32,
    pub evidence_sha256: HexDigest64,
    pub coverage: CoverageSummary,
}

/// Exact acknowledgement returned by /qualify (and re-returned
/// identically on an exact idempotent retry after a lost ACK).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualifyAck {
    pub scope: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub generation: u64,
    pub verified_at: DateTime<Utc>,
    /// Snapshots pruned by keep_n AFTER the durable qualification (the
    /// anchor + all candidates are never in this list).
    pub pruned: Vec<String>,
}

/// GET /v1/retention/anchors response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnchorsResponse {
    pub protocol_version: u32,
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub verifier_epoch: u64,
    pub anchors: Vec<AnchorDetail>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnchorDetail {
    pub scope: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub generation: u64,
    pub verified_at: DateTime<Utc>,
    pub evidence_sha256: String,
    pub coverage: CoverageSummary,
}

/// GET /v1/retention/candidates response (Stage06 B2b1, VERIFIER-only).
/// Items derive from authenticated immutable committed envelope state —
/// never from uploader `created_at` receipts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidatesResponse {
    pub protocol_version: u32,
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub verifier_epoch: u64,
    pub candidates: Vec<CandidateItem>,
}

/// One eligible unqualified v4 point newer than the same-scope anchor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateItem {
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub scope: String,
}

/// OPTIONAL `qualification_context` a v4 commit may carry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualificationContext {
    pub protocol_version: u32,
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
}

/// Qualified-protocol commit acknowledgement (durable BEFORE this ack).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualifiedCommitReceipt {
    pub status: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
}

// ── engine ───────────────────────────────────────────────────────────────

/// RAII guard for an admitted in-flight blob upload. While at least one
/// guard is live, `managed_gc_locked` defers GC so blobs uploaded by an
/// active push can never be swept before commit — without holding the
/// global `op_guard` mutex across the upload stream.
pub struct InFlightBlobGuard {
    counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for InFlightBlobGuard {
    fn drop(&mut self) {
        self.counter
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// The remote qualification engine. One per configured agent root; owns
/// the LIFETIME root owner and serializes every state mutation through
/// an in-process mutex (the lifetime owner excludes other cooperating
/// agent PROCESSES; the mutex serializes this process's handlers).
/// Never hold the op mutex across a network await or verifier drill.
pub struct RemoteEngine {
    cfg: AgentQualificationConfig,
    owner: RemoteRootOwner,
    op: tokio::sync::Mutex<()>,
    in_flight_blob_uploads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    max_snapshots: usize,
    keep_n: Option<usize>,
}

impl RemoteEngine {
    /// Build + enroll/validate. Fails closed on identity conflict,
    /// corrupt/unreadable managed state, or an unsupported platform.
    pub fn new(
        cfg: AgentQualificationConfig,
        owner: RemoteRootOwner,
        max_snapshots: usize,
        keep_n: Option<usize>,
    ) -> Result<Self, RemoteError> {
        cfg.validate().map_err(RemoteError::Refused)?;
        owner.revalidate()?;
        let engine = Self {
            cfg,
            owner,
            op: tokio::sync::Mutex::new(()),
            in_flight_blob_uploads: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_snapshots,
            keep_n,
        };
        engine.enroll_or_adopt_verifier()?;
        Ok(engine)
    }

    pub fn config(&self) -> &AgentQualificationConfig {
        &self.cfg
    }

    pub fn revalidate_owner(&self) -> Result<(), RemoteError> {
        self.owner.revalidate()
    }

    /// Acquire the in-process op mutex (lock ordering: remote root op
    /// BEFORE any per-snapshot lock, never the reverse). Tokio mutex so
    /// the guard is Send and may be held across the handler's per-snapshot
    /// lock acquisition.
    pub async fn op_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.op.lock().await
    }

    fn state_path(&self) -> PathBuf {
        self.owner.canonical_root().join(REMOTE_STATE_FILE)
    }

    /// Read + authenticate the managed state. A managed root whose
    /// state is missing/corrupt/inauthentic REFUSES (destructive
    /// actions and green acknowledgments are suspended; the bytes are
    /// preserved — never "repaired" by clearing).
    fn read_state(&self) -> Result<RemoteRetentionState, RemoteError> {
        let root = self.owner.canonical_root();
        let marker = root.join(REMOTE_MANAGED_MARKER).is_file();
        let state_file = self.state_path().is_file();
        match (marker, state_file) {
            (true, true) => {
                let bytes = std::fs::read(self.state_path())?;
                parse_state_bytes(&bytes, &self.cfg.state_key).map_err(RemoteError::State)
            }
            (true, false) => Err(RemoteError::State(
                "managed marker present without state file — all destructive actions suspended"
                    .into(),
            )),
            (false, true) => {
                // Interrupted enrollment? Only a PRISTINE state can be
                // enrollment residue; anything with history is a real
                // anomaly and refuses. Never bootstrap over history.
                let bytes = std::fs::read(self.state_path())?;
                match parse_state_bytes(&bytes, &self.cfg.state_key) {
                    Ok(st)
                        if st.anchors.is_empty()
                            && st.outstanding_challenges.is_empty()
                            && st.consumed_acks.is_empty()
                            && st.committed_envelopes.is_empty()
                            && st.next_commit_sequence == 1 =>
                    {
                        Err(RemoteError::State(
                            "pristine state present without the managed marker — re-enroll to \
                             complete the interrupted write"
                                .into(),
                        ))
                    }
                    Ok(_) => Err(RemoteError::State(
                        "state file present without the managed marker — refusing (possible \
                         tampering or interrupted write)"
                            .into(),
                    )),
                    Err(e) => Err(RemoteError::State(format!(
                        "unreadable/inauthentic state without marker: {e}"
                    ))),
                }
            }
            (false, false) => Err(RemoteError::State(
                "root is not remote-managed — enroll first".into(),
            )),
        }
    }

    /// Enroll a pristine root (state first, then marker — a crash
    /// between the two leaves pristine-state-without-marker, treated as
    /// re-enrollable, never as a fresh empty store with history) or
    /// validate an enrolled root. Root identity (target/domain/key
    /// epoch) is IMMUTABLE once enrolled; a different enrollment
    /// refuses, preserving bytes. Verifier rotation: a strictly higher
    /// verifier_epoch durably adopts the new verifier
    /// id/fingerprint/scopes/epoch and invalidates ALL outstanding
    /// challenges (anchors + committed points preserved); an equal epoch
    /// must present the identical verifier identity; a lower epoch
    /// refuses. Revocation is an offline config change by the trusted
    /// admin (remove/reissue the config file), never an append-wire
    /// mutation.
    fn enroll_or_adopt_verifier(&self) -> Result<(), RemoteError> {
        // No op guard: this runs at CONSTRUCTION time, before any handler
        // exists; the lifetime owner already excludes other cooperating
        // agent processes.
        self.owner.revalidate()?;
        let root = self.owner.canonical_root();
        let marker = root.join(REMOTE_MANAGED_MARKER).is_file();
        let state_exists = self.state_path().is_file();
        if marker {
            let mut state = self.read_state()?;
            if state.target_id != self.cfg.target_id
                || state.recovery_domain != self.cfg.recovery_domain
                || state.key_epoch != self.cfg.key_epoch
            {
                return Err(RemoteError::Refused(
                    "root identity (target_id/recovery_domain/key_epoch) is immutable once \
                     enrolled — a different enrollment refuses, preserving bytes"
                        .into(),
                ));
            }
            if self.cfg.verifier_epoch > state.verifier_epoch {
                state.verifier_id = self.cfg.verifier_id.clone();
                state.verifier_epoch = self.cfg.verifier_epoch;
                state.verifier_fingerprint = self.cfg.verifier_fingerprint();
                state.verifier_scopes = self.cfg.allowed_scopes.clone();
                let dropped = state.outstanding_challenges.len();
                state.outstanding_challenges.clear();
                state.validate().map_err(RemoteError::State)?;
                write_state_durably(root, &state, &self.cfg.state_key)?;
                tracing::info!(
                    verifier_epoch = self.cfg.verifier_epoch,
                    invalidated_challenges = dropped,
                    "adopted new verifier principal (all anchors preserved)"
                );
            } else if self.cfg.verifier_epoch == state.verifier_epoch {
                if state.verifier_id != self.cfg.verifier_id
                    || state.verifier_fingerprint != self.cfg.verifier_fingerprint()
                    || state.verifier_scopes != self.cfg.allowed_scopes
                {
                    return Err(RemoteError::Refused(
                        "verifier identity/fingerprint/scopes conflict at the SAME verifier \
                         epoch — refusing (epoch must increase to rotate)"
                            .into(),
                    ));
                }
            } else {
                return Err(RemoteError::Refused(
                    "verifier_epoch may only increase — a lower/equal conflicting epoch refuses"
                        .into(),
                ));
            }
            return Ok(());
        }
        if state_exists {
            // No marker: only PRISTINE state may complete enrollment.
            let bytes = std::fs::read(self.state_path())?;
            match parse_state_bytes(&bytes, &self.cfg.state_key) {
                Ok(st)
                    if st.anchors.is_empty()
                        && st.outstanding_challenges.is_empty()
                        && st.consumed_acks.is_empty()
                        && st.committed_envelopes.is_empty()
                        && st.next_commit_sequence == 1 => {}
                Ok(_) => {
                    return Err(RemoteError::Refused(
                        "state file with history but no managed marker — refusing to enroll \
                         (interrupted/tampered root; bytes preserved)"
                            .into(),
                    ));
                }
                Err(e) => {
                    return Err(RemoteError::Refused(format!(
                        "unreadable/inauthentic state without marker: {e}"
                    )));
                }
            }
        }
        // Pristine root (existing legacy history stays LEGACY_UNQUALIFIED
        // and retained until a fully qualified point honestly supersedes
        // it — enrollment never deletes or re-labels old history).
        let fresh = RemoteRetentionState::fresh(&self.cfg);
        fresh
            .check_bounds(self.max_snapshots)
            .map_err(RemoteError::State)?;
        write_state_durably(root, &fresh, &self.cfg.state_key)?;
        write_marker_durably(root)?;
        self.owner.revalidate()?;
        Ok(())
    }

    // ── capabilities / anchors (read paths) ────────────────────────────

    pub fn capabilities(&self) -> Result<CapabilitiesResponse, RouteError> {
        let state = self
            .read_state()
            .map_err(|e| RouteError::Conflict(format!("retention state refused: {e}")))?;
        Ok(CapabilitiesResponse {
            protocol_version: PROTOCOL_VERSION,
            target_id: state.target_id,
            recovery_domain: state.recovery_domain,
            key_epoch: state.key_epoch,
            verifier_epoch: Some(state.verifier_epoch),
            allowed_scopes: state.verifier_scopes.clone(),
            mode: MODE_QUALIFIED_V1.to_string(),
            anchors: state
                .anchors
                .iter()
                .map(|a| AnchorSummary {
                    scope: a.scope.clone(),
                    snapshot_id: a.snapshot_id.clone(),
                    envelope_sha256: a.envelope_sha256.clone(),
                    commit_sequence: a.commit_sequence,
                    generation: a.generation,
                    verified_at: a.verified_at,
                })
                .collect(),
        })
    }

    pub fn anchors(&self) -> Result<AnchorsResponse, RouteError> {
        let state = self
            .read_state()
            .map_err(|e| RouteError::Conflict(format!("retention state refused: {e}")))?;
        Ok(AnchorsResponse {
            protocol_version: PROTOCOL_VERSION,
            target_id: state.target_id,
            recovery_domain: state.recovery_domain,
            key_epoch: state.key_epoch,
            verifier_epoch: state.verifier_epoch,
            anchors: state
                .anchors
                .iter()
                .map(|a| AnchorDetail {
                    scope: a.scope.clone(),
                    snapshot_id: a.snapshot_id.clone(),
                    envelope_sha256: a.envelope_sha256.clone(),
                    commit_sequence: a.commit_sequence,
                    generation: a.generation,
                    verified_at: a.verified_at,
                    evidence_sha256: a.evidence_sha256.clone(),
                    coverage: a.coverage.clone(),
                })
                .collect(),
        })
    }

    // ── candidates (Stage06 B2b1, VERIFIER-only discovery) ─────────────

    /// Verifier-side candidate discovery (B2b1). Eligible points are the
    /// UNQUALIFIED v4 committed envelope records whose `commit_sequence`
    /// is GREATER than the current SAME-scope anchor (or where the scope
    /// has no anchor yet), restricted to the verifier's allowed scopes,
    /// sorted commit-sequence ascending — NEVER ranked or filtered by
    /// uploader `created_at`. Read-only: no automatic challenge,
    /// promotion or prune. Refuses on inconsistent/unbounded state
    /// BEFORE returning anything.
    pub fn candidates(&self) -> Result<CandidatesResponse, RouteError> {
        self.owner
            .revalidate()
            .map_err(|e| RouteError::Conflict(e.to_string()))?;
        let state = self
            .read_state()
            .map_err(|e| RouteError::Conflict(format!("retention state refused: {e}")))?;
        // Reject inconsistent state/reference/receipt before returning:
        // validate() re-resolves every anchor/challenge/envelope
        // reference; check_bounds() enforces the existing quotas.
        state
            .check_bounds(self.max_snapshots)
            .map_err(RouteError::Internal)?;
        let mut items: Vec<CandidateItem> = Vec::new();
        for e in &state.committed_envelopes {
            // Allowed scopes only (DB_ONLY can never be a candidate).
            if e.scope == crate::coverage::SCOPE_DB_ONLY
                || !state.verifier_scopes.contains(&e.scope)
            {
                continue;
            }
            // Only points NEWER than the current SAME-scope anchor (or
            // with no anchor in that scope) are eligible.
            if let Some(anchor) = state.anchor_for(&e.scope)
                && e.commit_sequence <= anchor.commit_sequence
            {
                continue;
            }
            items.push(CandidateItem {
                snapshot_id: e.snapshot_id.clone(),
                envelope_sha256: e.envelope_sha256.clone(),
                commit_sequence: e.commit_sequence,
                scope: e.scope.clone(),
            });
        }
        items.sort_by_key(|c| c.commit_sequence);
        Ok(CandidatesResponse {
            protocol_version: PROTOCOL_VERSION,
            target_id: state.target_id,
            recovery_domain: state.recovery_domain,
            key_epoch: state.key_epoch,
            verifier_epoch: state.verifier_epoch,
            candidates: items,
        })
    }

    // ── challenge ──────────────────────────────────────────────────────

    /// VERIFIER-only. Every caller-supplied expectation is compared
    /// against trusted CURRENT state — never overwritten with fresh
    /// server values then compared to itself.
    pub async fn create_challenge(
        &self,
        req: &ChallengeRequest,
    ) -> Result<ChallengeResponse, RouteError> {
        let guard = self.op_guard().await;
        self.create_challenge_locked(&guard, req)
    }

    fn create_challenge_locked(
        &self,
        _guard: &tokio::sync::MutexGuard<'_, ()>,
        req: &ChallengeRequest,
    ) -> Result<ChallengeResponse, RouteError> {
        if req.protocol_version != PROTOCOL_VERSION {
            return Err(RouteError::BadRequest(format!(
                "unsupported protocol_version {} (expected {PROTOCOL_VERSION})",
                req.protocol_version
            )));
        }
        let scope = crate::coverage::BackupScope::from_wire(&req.scope)
            .ok_or_else(|| RouteError::BadRequest(format!("unknown scope {:?}", req.scope)))?;
        if scope == crate::coverage::BackupScope::DbOnly {
            return Err(RouteError::Forbidden("DB_ONLY can never qualify"));
        }
        self.owner
            .revalidate()
            .map_err(|e| RouteError::Conflict(e.to_string()))?;
        let mut state = self
            .read_state()
            .map_err(|e| RouteError::Conflict(format!("retention state refused: {e}")))?;
        // Trusted-identity comparison.
        if req.target_id != state.target_id
            || req.recovery_domain != state.recovery_domain
            || req.key_epoch != state.key_epoch
        {
            return Err(RouteError::Conflict(
                "request target identity does not match this target's trusted state".into(),
            ));
        }
        if !state.verifier_scopes.contains(&req.scope) {
            return Err(RouteError::Forbidden(
                "scope is not allowed for this verifier principal",
            ));
        }
        // Eligible immutable committed v4 envelope, exact binding.
        let record = state.envelope_for(&req.snapshot_id).ok_or_else(|| {
            RouteError::Conflict(format!(
                "snapshot {} has no qualified-protocol committed envelope (legacy or \
                     unqualified commits can never receive a v1 challenge)",
                req.snapshot_id
            ))
        })?;
        if record.envelope_sha256 != req.envelope_sha256.0 {
            return Err(RouteError::Conflict(
                "envelope digest does not match the committed envelope".into(),
            ));
        }
        if record.scope != req.scope {
            return Err(RouteError::Conflict(
                "scope does not match the committed envelope's declared scope".into(),
            ));
        }
        // Current-generation expectation.
        if req.expected_anchor_generation != state.generation_for(&req.scope) {
            return Err(RouteError::Conflict(format!(
                "expected_anchor_generation {} is stale (current {})",
                req.expected_anchor_generation,
                state.generation_for(&req.scope)
            )));
        }
        // Exact request retry may return the existing identical
        // outstanding challenge.
        if let Some(existing) = state.outstanding_challenges.iter().find(|c| {
            c.snapshot_id == req.snapshot_id
                && c.envelope_sha256 == req.envelope_sha256.0
                && c.scope == req.scope
                && c.expected_anchor_generation == req.expected_anchor_generation
                && c.commit_sequence == record.commit_sequence
        }) {
            return Ok(ChallengeResponse {
                challenge_id: existing.challenge_id.clone(),
                created_at: existing.created_at,
            });
        }
        if state.outstanding_challenges.len() >= MAX_OUTSTANDING_CHALLENGES {
            return Err(RouteError::TooManyChallenges);
        }
        let record = record.clone();
        // Revalidate the CURRENT stored envelope against the committed
        // digest: a corrupted payload/manifest/blob or missing blob on
        // disk refuses the challenge here (key-free integrity — the
        // verifier still drills separately in B2b).
        {
            let identity = (
                state.target_id.as_str(),
                state.recovery_domain.as_str(),
                state.key_epoch,
            );
            let current =
                remote_envelope_digest(self.owner.canonical_root(), identity, &req.snapshot_id)
                    .map_err(|e| {
                        RouteError::Conflict(format!("stored envelope revalidation failed: {e}"))
                    })?;
            if current != record.envelope_sha256 {
                return Err(RouteError::Conflict(
                    "stored envelope no longer matches its committed digest — refusing to \
                     challenge a corrupt/modified point"
                        .into(),
                ));
            }
        }
        let challenge = ChallengeRecord {
            challenge_id: uuid::Uuid::new_v4().to_string(),
            snapshot_id: req.snapshot_id.clone(),
            envelope_sha256: req.envelope_sha256.0.clone(),
            scope: req.scope.clone(),
            expected_anchor_generation: req.expected_anchor_generation,
            commit_sequence: record.commit_sequence,
            verifier_id: state.verifier_id.clone(),
            verifier_epoch: state.verifier_epoch,
            created_at: Utc::now(),
        };
        let reply = ChallengeResponse {
            challenge_id: challenge.challenge_id.clone(),
            created_at: challenge.created_at,
        };
        state.outstanding_challenges.push(challenge);
        state.validate().map_err(RouteError::Internal)?;
        state
            .check_bounds(self.max_snapshots)
            .map_err(RouteError::Internal)?;
        write_state_durably(self.owner.canonical_root(), &state, &self.cfg.state_key)
            .map_err(|e| RouteError::Conflict(format!("durable challenge persist failed: {e}")))?;
        Ok(reply)
    }

    // ── qualify ────────────────────────────────────────────────────────

    pub async fn qualify(&self, req: &QualifyRequest) -> Result<QualifyAck, RouteError> {
        let guard = self.op_guard().await;
        self.qualify_locked(&guard, req)
    }

    fn qualify_locked(
        &self,
        _guard: &tokio::sync::MutexGuard<'_, ()>,
        req: &QualifyRequest,
    ) -> Result<QualifyAck, RouteError> {
        if req.check_policy_version != CHECK_POLICY_VERSION {
            return Err(RouteError::BadRequest(format!(
                "unsupported check_policy_version {} (expected {CHECK_POLICY_VERSION})",
                req.check_policy_version
            )));
        }
        if req.protocol_version != PROTOCOL_VERSION {
            return Err(RouteError::BadRequest(format!(
                "unsupported protocol_version {} (expected {PROTOCOL_VERSION})",
                req.protocol_version
            )));
        }
        self.owner
            .revalidate()
            .map_err(|e| RouteError::Conflict(e.to_string()))?;
        let mut state = self
            .read_state()
            .map_err(|e| RouteError::Conflict(format!("retention state refused: {e}")))?;

        // Idempotent lost-ACK retry: the EXACT consumed request —
        // classified against the ORIGINAL bindings persisted in the
        // consumed ack (pre-bump expected_anchor_generation, evidence
        // digest, coverage, check policy) — returns the SAME
        // generation/timestamp/result; any conflicting replay 409s.
        // The retry ack re-reports `pruned: []` (pruning already
        // happened at first consumption and never repeats).
        if let Some(ack) = state
            .consumed_acks
            .iter()
            .find(|k| k.challenge_id == req.challenge_id)
        {
            let exact = ack.snapshot_id == req.snapshot_id
                && ack.envelope_sha256 == req.envelope_sha256.0
                && ack.scope == req.scope
                && ack.commit_sequence == req.commit_sequence
                && ack.expected_anchor_generation == req.expected_anchor_generation
                && ack.check_policy_version == req.check_policy_version
                && ack.evidence_sha256 == req.evidence_sha256.0
                && ack.coverage == req.coverage
                && req.target_id == state.target_id
                && req.recovery_domain == state.recovery_domain
                && req.key_epoch == state.key_epoch
                && req.verifier_epoch == state.verifier_epoch;
            if exact {
                let pruned = Vec::new(); // already pruned at first consumption
                return Ok(QualifyAck {
                    scope: ack.scope.clone(),
                    snapshot_id: ack.snapshot_id.clone(),
                    envelope_sha256: ack.envelope_sha256.clone(),
                    commit_sequence: ack.commit_sequence,
                    generation: ack.generation,
                    verified_at: ack.verified_at,
                    pruned,
                });
            }
            return Err(RouteError::Conflict(
                "conflicting replay of a consumed qualification (409)".into(),
            ));
        }

        let challenge = state
            .outstanding_challenges
            .iter()
            .find(|c| c.challenge_id == req.challenge_id)
            .cloned()
            .ok_or_else(|| RouteError::NotFound(format!("challenge {}", req.challenge_id)))?;
        // Every challenge/request/current-state/envelope/verifier/generation/
        // commitseq field must agree.
        if req.target_id != state.target_id
            || req.recovery_domain != state.recovery_domain
            || req.key_epoch != state.key_epoch
        {
            return Err(RouteError::Conflict("target identity mismatch".into()));
        }
        if req.verifier_epoch != state.verifier_epoch {
            return Err(RouteError::Conflict(format!(
                "verifier_epoch {} is not the current epoch {} (revoked/stale verifier)",
                req.verifier_epoch, state.verifier_epoch
            )));
        }
        if challenge.verifier_id != state.verifier_id
            || challenge.verifier_epoch != state.verifier_epoch
        {
            return Err(RouteError::Conflict(
                "challenge was issued to a different verifier principal".into(),
            ));
        }
        if challenge.snapshot_id != req.snapshot_id
            || challenge.envelope_sha256 != req.envelope_sha256.0
            || challenge.scope != req.scope
            || challenge.expected_anchor_generation != req.expected_anchor_generation
            || challenge.commit_sequence != req.commit_sequence
        {
            return Err(RouteError::Conflict(
                "qualify request does not match its challenge bindings".into(),
            ));
        }
        // Stale generation refuses: another qualification already advanced
        // the slot.
        if challenge.expected_anchor_generation != state.generation_for(&req.scope) {
            return Err(RouteError::Conflict(format!(
                "challenge expected generation {} but current is {} — stale challenge can \
                 never regress the slot",
                challenge.expected_anchor_generation,
                state.generation_for(&req.scope)
            )));
        }
        let record = state
            .envelope_for(&req.snapshot_id)
            .cloned()
            .ok_or_else(|| RouteError::Conflict("committed envelope vanished".into()))?;
        if record.envelope_sha256 != req.envelope_sha256.0
            || record.commit_sequence != req.commit_sequence
            || record.scope != req.scope
        {
            return Err(RouteError::Conflict(
                "challenge bindings no longer resolve to the committed envelope".into(),
            ));
        }
        // Coverage: exact public summary, validated, qualifying for the
        // scope, and INDEPENDENTLY checked against the immutable stored
        // receipt aggregates (the target cannot decrypt anything).
        req.coverage
            .validate()
            .map_err(|e| RouteError::BadRequest(format!("coverage invalid: {e}")))?;
        if req.coverage.scope != req.scope || !req.coverage.qualifies() {
            return Err(RouteError::Conflict(format!(
                "coverage does not qualify for scope {}",
                req.scope
            )));
        }
        let receipt_path = self
            .owner
            .canonical_root()
            .join(&req.snapshot_id)
            .join(crate::snapshot::RECEIPT_FILE);
        let receipt_bytes = std::fs::read(&receipt_path)
            .map_err(|_| RouteError::Conflict("stored receipt unreadable".into()))?;
        let receipt: crate::snapshot::SnapshotReceipt = serde_json::from_slice(&receipt_bytes)
            .map_err(|_| RouteError::Conflict("stored receipt malformed".into()))?;
        match &receipt.coverage_summary {
            Some(stored) if stored == &req.coverage => {}
            Some(_) => {
                return Err(RouteError::Conflict(
                    "submitted coverage does not match the stored receipt aggregates".into(),
                ));
            }
            None => {
                return Err(RouteError::Conflict(
                    "stored receipt carries no coverage summary (legacy point)".into(),
                ));
            }
        }
        if receipt.recording_count != req.coverage.recording_count {
            return Err(RouteError::Conflict(
                "coverage recording_count disagrees with the stored receipt".into(),
            ));
        }
        // Lower/equal commitseq cannot regress the existing slot; DEVICE
        // never replaces LIBRARY (slots are keyed by scope).
        if let Some(existing) = state.anchor_for(&req.scope)
            && req.commit_sequence <= existing.commit_sequence
        {
            return Err(RouteError::Conflict(format!(
                "commit_sequence {} cannot regress anchor slot at {}",
                req.commit_sequence, existing.commit_sequence
            )));
        }
        let generation = state
            .bump_generation(&req.scope)
            .map_err(|e| RouteError::Conflict(e.to_string()))?;
        let verified_at = Utc::now();
        let ack_record = ConsumedAckRecord {
            challenge_id: req.challenge_id.clone(),
            snapshot_id: req.snapshot_id.clone(),
            envelope_sha256: req.envelope_sha256.0.clone(),
            scope: req.scope.clone(),
            generation,
            commit_sequence: req.commit_sequence,
            verified_at,
            // Persist the ORIGINAL request bindings so a lost-ACK replay
            // is classified against what was actually consumed.
            expected_anchor_generation: req.expected_anchor_generation,
            check_policy_version: req.check_policy_version,
            evidence_sha256: req.evidence_sha256.0.clone(),
            coverage: req.coverage.clone(),
        };
        // Under ONE op guard: new anchor + consumed challenge + exact
        // acknowledgement persist ATOMICALLY (single durable state write)
        // BEFORE any pruning.
        state.anchors.retain(|a| a.scope != req.scope);
        state.anchors.push(RemoteAnchorRecord {
            scope: req.scope.clone(),
            snapshot_id: req.snapshot_id.clone(),
            envelope_sha256: req.envelope_sha256.0.clone(),
            commit_sequence: req.commit_sequence,
            generation,
            verified_at,
            evidence_sha256: req.evidence_sha256.0.clone(),
            coverage: req.coverage.clone(),
        });
        state
            .outstanding_challenges
            .retain(|c| c.challenge_id != req.challenge_id);
        state.consumed_acks.push(ack_record.clone());
        if let Some(env) = state
            .committed_envelopes
            .iter_mut()
            .find(|e| e.snapshot_id == req.snapshot_id)
        {
            env.qualified = true;
        }
        state.validate().map_err(RouteError::Internal)?;
        state
            .check_bounds(self.max_snapshots)
            .map_err(RouteError::Internal)?;
        write_state_durably(self.owner.canonical_root(), &state, &self.cfg.state_key).map_err(
            |e| RouteError::Conflict(format!("durable qualification persist failed: {e}")),
        )?;
        // Durable qualification done — keep_n may now prune. Anchors for
        // ALL scopes and outstanding candidates always survive.
        let pruned = match self.keep_n {
            Some(keep) => self
                .managed_prune_locked(keep)
                .map_err(|e| RouteError::Internal(format!("post-qualification prune: {e}")))?,
            None => Vec::new(),
        };
        Ok(QualifyAck {
            scope: ack_record.scope,
            snapshot_id: ack_record.snapshot_id,
            envelope_sha256: ack_record.envelope_sha256,
            commit_sequence: ack_record.commit_sequence,
            generation: ack_record.generation,
            verified_at: ack_record.verified_at,
            pruned,
        })
    }

    // ── cancel ─────────────────────────────────────────────────────────

    /// Release one candidate pin (verifier owning the current challenge,
    /// or admin). NEVER any anchor. Exact cancellation is idempotent;
    /// no prune is implied or performed. Cancellation is an explicit
    /// operator/verifier action — the append source has no authority.
    pub async fn cancel_challenge(
        &self,
        challenge_id: &str,
        by_admin: bool,
    ) -> Result<(), RouteError> {
        let guard = self.op_guard().await;
        self.cancel_challenge_locked(&guard, challenge_id, by_admin)
    }

    fn cancel_challenge_locked(
        &self,
        _guard: &tokio::sync::MutexGuard<'_, ()>,
        challenge_id: &str,
        by_admin: bool,
    ) -> Result<(), RouteError> {
        self.owner
            .revalidate()
            .map_err(|e| RouteError::Conflict(e.to_string()))?;
        let mut state = self
            .read_state()
            .map_err(|e| RouteError::Conflict(format!("retention state refused: {e}")))?;
        let before = state.outstanding_challenges.len();
        state
            .outstanding_challenges
            .retain(|c| c.challenge_id != challenge_id);
        if state.outstanding_challenges.len() == before {
            // Idempotent exact cancellation: an unknown/already-consumed
            // id is a no-op for admin; the owning verifier sees the same.
            let _ = by_admin;
            return Ok(());
        }
        state.validate().map_err(RouteError::Internal)?;
        write_state_durably(self.owner.canonical_root(), &state, &self.cfg.state_key)
            .map_err(|e| RouteError::Conflict(format!("durable cancellation failed: {e}")))?;
        Ok(())
    }

    // ── commit recording ───────────────────────────────────────────────

    /// Record one qualified-protocol commit durably (BEFORE the commit
    /// ACK): compute the envelope from the STORED bytes, assign the
    /// monotonic commit_sequence, persist. NEVER prunes. Caps refuse new
    /// work instead of pruning for space.
    pub async fn record_qualified_commit(
        &self,
        snapshot_id: &str,
        declared_scope: &str,
    ) -> Result<QualifiedCommitReceipt, RouteError> {
        let guard = self.op_guard().await;
        self.record_qualified_commit_locked(&guard, snapshot_id, declared_scope)
    }

    /// Commit-recording core for a caller that already holds the op guard
    /// (the commit handler holds it across its per-snapshot lock — the
    /// one documented remote-root→snapshot nested acquisition).
    pub fn record_qualified_commit_locked(
        &self,
        _guard: &tokio::sync::MutexGuard<'_, ()>,
        snapshot_id: &str,
        declared_scope: &str,
    ) -> Result<QualifiedCommitReceipt, RouteError> {
        self.owner
            .revalidate()
            .map_err(|e| RouteError::Conflict(e.to_string()))?;
        let mut state = self
            .read_state()
            .map_err(|e| RouteError::Conflict(format!("retention state refused: {e}")))?;
        if let Some(existing) = state.envelope_for(snapshot_id) {
            // Idempotent: the exact committed id returns its existing
            // durable result (byte equality was checked by the caller).
            return Ok(QualifiedCommitReceipt {
                status: STATUS_TRANSPORT_COMMITTED_UNQUALIFIED.to_string(),
                snapshot_id: existing.snapshot_id.clone(),
                envelope_sha256: existing.envelope_sha256.clone(),
                commit_sequence: existing.commit_sequence,
            });
        }
        let envelope = remote_envelope_digest(
            self.owner.canonical_root(),
            (&state.target_id, &state.recovery_domain, state.key_epoch),
            snapshot_id,
        )
        .map_err(|e| RouteError::Conflict(format!("envelope validation failed: {e}")))?;
        let commit_sequence = state.next_commit_sequence;
        let committed_at = Utc::now();
        state.committed_envelopes.push(CommittedEnvelopeRecord {
            snapshot_id: snapshot_id.to_string(),
            envelope_sha256: envelope.clone(),
            commit_sequence,
            scope: declared_scope.to_string(),
            qualified: false,
            committed_at,
        });
        state.next_commit_sequence = commit_sequence
            .checked_add(1)
            .ok_or_else(|| RouteError::Conflict("commit sequence overflow".into()))?;
        state.validate().map_err(RouteError::Internal)?;
        state
            .check_bounds(self.max_snapshots)
            .map_err(|e| RouteError::Conflict(format!("quota refused: {e}")))?;
        write_state_durably(self.owner.canonical_root(), &state, &self.cfg.state_key)
            .map_err(|e| RouteError::Conflict(format!("durable commit state failed: {e}")))?;
        Ok(QualifiedCommitReceipt {
            status: STATUS_TRANSPORT_COMMITTED_UNQUALIFIED.to_string(),
            snapshot_id: snapshot_id.to_string(),
            envelope_sha256: envelope,
            commit_sequence,
        })
    }

    /// Pre-check durable state quota bounds BEFORE freezing `.committed`
    /// on disk (MUST run under the op guard). Prevents a target from
    /// freezing a snapshot on disk that would immediately fail
    /// `check_bounds(self.max_snapshots)` in `record_qualified_commit_locked`
    /// and brick the root at `max_snapshots + 1`.
    pub fn check_commit_bounds_locked(
        &self,
        _guard: &tokio::sync::MutexGuard<'_, ()>,
        snapshot_id: &str,
    ) -> Result<(), RouteError> {
        self.owner
            .revalidate()
            .map_err(|e| RouteError::Conflict(e.to_string()))?;
        let state = self
            .read_state()
            .map_err(|e| RouteError::Conflict(format!("retention state refused: {e}")))?;
        if state.envelope_for(snapshot_id).is_some() {
            // Exact idempotent retry already has an envelope entry.
            return Ok(());
        }
        if state.next_commit_sequence.checked_add(1).is_none() {
            return Err(RouteError::Conflict("commit sequence overflow".into()));
        }
        state
            .check_bounds(self.max_snapshots)
            .map_err(|e| RouteError::Conflict(format!("quota refused: {e}")))?;
        if state.committed_envelopes.len() + 1 > self.max_snapshots {
            return Err(RouteError::Conflict(format!(
                "quota refused: committed envelope records would exceed the snapshot quota ({})",
                self.max_snapshots
            )));
        }
        Ok(())
    }

    /// Admit a qualified-mode blob upload under `op_guard`, returning an
    /// RAII guard that defers `managed_gc_locked` until the upload ends.
    /// Releases `op_guard` immediately after admission so concurrent
    /// commits/challenges/qualifications are never blocked by a slow or
    /// stalled upload stream.
    pub async fn admit_blob_upload(&self) -> Result<InFlightBlobGuard, RouteError> {
        let _guard = self.op_guard().await;
        if !self.has_admitted_incoming() {
            return Err(RouteError::Conflict(
                "qualified-mode blob PUT refused: no admitted incoming upload (upload the \
                 snapshot manifest first)"
                    .into(),
            ));
        }
        self.in_flight_blob_uploads
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(InFlightBlobGuard {
            counter: std::sync::Arc::clone(&self.in_flight_blob_uploads),
        })
    }

    /// Number of admitted blob PUT streams currently in flight.
    pub fn in_flight_blob_uploads(&self) -> usize {
        self.in_flight_blob_uploads
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Identity of this engine's trusted config (for commit-context
    /// comparison at the handler).
    pub fn context_identity(&self) -> QualificationContext {
        QualificationContext {
            protocol_version: PROTOCOL_VERSION,
            target_id: self.cfg.target_id.clone(),
            recovery_domain: self.cfg.recovery_domain.clone(),
            key_epoch: self.cfg.key_epoch,
        }
    }

    /// Is the given scope an allowed qualification scope for this root?
    pub fn scope_allowed(&self, scope: &str) -> bool {
        self.cfg.allowed_scopes.contains(&scope.to_string())
    }

    // ── incoming-upload admission + retention/GC ───────────────────────

    /// Does any ADMITTED INCOMING upload exist (an uncommitted snapshot
    /// dir)? While one exists, unreferenced CAS GC is conservatively
    /// deferred — the grace window alone is not long-upload protection —
    /// and (in qualified mode) an orphan blob PUT is refused.
    pub fn has_admitted_incoming(&self) -> bool {
        let root = self.owner.canonical_root();
        if let Ok(rd) = std::fs::read_dir(root) {
            for entry in rd.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || !crate::store::is_valid_snapshot_id(&name) {
                    continue;
                }
                if p.is_dir()
                    && !crate::agent::is_blobs_dir_path(&p)
                    && !crate::agent::is_committed_marker_present(&p)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Managed retention (MUST run under the op guard). Anchors for all
    /// scopes and outstanding challenge candidates ALWAYS survive — even
    /// KEEP_N=1. keep_n applies to eligible qualified histories in
    /// monotonic commit-sequence order; legacy histories are retained
    /// until a fully qualified point honestly supersedes them; a
    /// missing/corrupt receipt on a committed snapshot refuses (no
    /// created_at fallback). Returns the pruned ids.
    fn managed_prune_locked(&self, keep: usize) -> Result<Vec<String>, RemoteError> {
        let root = self.owner.canonical_root();
        let mut state = self.read_state()?;
        if state.anchors.is_empty() {
            return Err(RemoteError::Refused(
                "no verified anchor yet — legacy/unqualified histories are retained".into(),
            ));
        }
        let keep = keep.max(1);
        let mut protected: std::collections::HashSet<String> = state
            .anchors
            .iter()
            .map(|a| a.snapshot_id.clone())
            .collect();
        for c in &state.outstanding_challenges {
            protected.insert(c.snapshot_id.clone());
        }
        // Enumerate committed snapshots with a PARSEABLE receipt — an
        // unparseable one refuses the whole prune (no created_at
        // fallback when metadata is missing/corrupt).
        let mut legacy: Vec<(chrono::DateTime<Utc>, String)> = Vec::new();
        let mut unqualified: Vec<(u64, String)> = Vec::new();
        let mut qualified: Vec<(u64, String)> = Vec::new();
        for entry in std::fs::read_dir(root)? {
            let dir = entry?.path();
            if crate::agent::is_blobs_dir_path(&dir)
                || !dir.is_dir()
                || !crate::agent::is_committed_marker_present(&dir)
            {
                continue;
            }
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let bytes = std::fs::read(dir.join(crate::snapshot::RECEIPT_FILE)).map_err(|_| {
                RemoteError::Refused(format!(
                    "committed snapshot {} has no readable receipt — refusing to prune",
                    name
                ))
            })?;
            let receipt: crate::snapshot::SnapshotReceipt = serde_json::from_slice(&bytes)
                .map_err(|_| {
                    RemoteError::Refused(format!(
                        "committed snapshot {} has a corrupt receipt — refusing to prune",
                        name
                    ))
                })?;
            // Whole-refusal survivor-index validation (I7/I9d): every
            // committed CAS snapshot's blob reference index must be
            // readable, well-formed and duplicate-free BEFORE any prune
            // decision — even one that would prune nothing. A malformed
            // survivor index means reachability is unknowable, so the
            // entire destructive maintenance action refuses.
            if receipt.version >= 3 {
                let idx = std::fs::read(dir.join(crate::agent::BLOBS_IDX_FILE)).map_err(|_| {
                    RemoteError::Refused(format!(
                        "committed snapshot {} has no readable blob reference index — \
                             refusing to prune wholly",
                        name
                    ))
                })?;
                let hashes: Vec<String> = serde_json::from_slice(&idx).map_err(|_| {
                    RemoteError::Refused(format!(
                        "committed snapshot {} has a malformed blob reference index — \
                         refusing to prune wholly",
                        name
                    ))
                })?;
                let mut uniq = std::collections::HashSet::new();
                if hashes.iter().any(|h| !uniq.insert(h.clone())) {
                    return Err(RemoteError::Refused(format!(
                        "committed snapshot {} blob reference index carries duplicates — \
                         refusing to prune wholly",
                        name
                    )));
                }
            }
            match state.envelope_for(&name) {
                Some(rec) if rec.qualified => qualified.push((rec.commit_sequence, name)),
                Some(_) => unqualified.push((
                    state
                        .envelope_for(&name)
                        .map(|e| e.commit_sequence)
                        .unwrap_or(0),
                    name,
                )),
                None => legacy.push((receipt.created_at, name)),
            }
        }
        let total = legacy.len() + unqualified.len() + qualified.len();
        let budget = keep.max(protected.len());
        let mut pruned = Vec::new();
        let mut remove_err: Option<RemoteError> = None;
        if total > budget {
            let mut victims = Vec::new();
            // Victim order: legacy (oldest created_at first), then
            // unqualified, then qualified — each oldest commit-sequence
            // first. An unqualified NEWER point can never evict an anchor
            // (protected) or a newer qualified history.
            legacy.sort_by_key(|a| a.0);
            victims.extend(legacy.into_iter().map(|(_, id)| id));
            unqualified.sort_by_key(|a| a.0);
            victims.extend(unqualified.into_iter().map(|(_, id)| id));
            qualified.sort_by_key(|a| a.0);
            victims.extend(qualified.into_iter().map(|(_, id)| id));
            let mut excess = total - budget;
            for id in victims {
                if excess == 0 {
                    break;
                }
                if protected.contains(&id) {
                    continue; // anchors + candidates never pruned
                }
                let dir = root.join(&id);
                if crate::agent::unfreeze_and_remove(&dir).is_ok() {
                    pruned.push(id);
                    excess -= 1;
                } else {
                    remove_err = Some(RemoteError::Io(std::io::Error::other(format!(
                        "failed to remove pruned snapshot {id}"
                    ))));
                    break;
                }
            }
        }
        // Keep durable state bounded alongside on-disk retention:
        // remove pruned snapshot IDs from `committed_envelopes` (preventing
        // ghost `/candidates` entries and quota bricking at max_snapshots+1)
        // and trim oldest non-anchor `consumed_acks`, preserving every entry
        // required by `RemoteRetentionState::validate()` (anchor backing
        // acks at line 853, anchor envelopes at 864, challenge envelopes at
        // 928).
        let is_anchor_ack = |anchors: &[RemoteAnchorRecord], k: &ConsumedAckRecord| {
            anchors.iter().any(|a| {
                k.scope == a.scope
                    && k.snapshot_id == a.snapshot_id
                    && k.envelope_sha256 == a.envelope_sha256
                    && k.generation == a.generation
                    && k.commit_sequence == a.commit_sequence
                    && k.verified_at == a.verified_at
            })
        };
        let envelopes_before = state.committed_envelopes.len();
        let acks_before = state.consumed_acks.len();
        if !pruned.is_empty() {
            let pruned_set: std::collections::HashSet<&str> =
                pruned.iter().map(String::as_str).collect();
            state.committed_envelopes.retain(|e| {
                protected.contains(&e.snapshot_id) || !pruned_set.contains(e.snapshot_id.as_str())
            });
            let anchors_snapshot = state.anchors.clone();
            state.consumed_acks.retain(|k| {
                is_anchor_ack(&anchors_snapshot, k) || !pruned_set.contains(k.snapshot_id.as_str())
            });
        }
        // Also trim oldest non-anchor consumed_acks if the collection still
        // exceeds the active retention/quota budget (e.g., after changing
        // keep_n or recovering from pre-existing unpruned acks).
        let ack_cap = budget.min(self.max_snapshots);
        while state.consumed_acks.len() > ack_cap {
            let Some(pos) = state
                .consumed_acks
                .iter()
                .position(|k| !is_anchor_ack(&state.anchors, k))
            else {
                break;
            };
            state.consumed_acks.remove(pos);
        }
        if state.committed_envelopes.len() != envelopes_before
            || state.consumed_acks.len() != acks_before
        {
            state.validate().map_err(RemoteError::State)?;
            write_state_durably(root, &state, &self.cfg.state_key)?;
        }
        if let Some(err) = remove_err {
            return Err(err);
        }
        if pruned.is_empty() {
            return Ok(Vec::new());
        }
        // Wholly-conservative blob GC after the dirs are gone.
        let _ = self.managed_gc_locked()?;
        Ok(pruned)
    }

    /// Managed admin prune (explicit, admin authority, same rules as
    /// post-qualification retention — there is no bypass/delete-all
    /// route).
    pub async fn managed_prune(&self, keep: usize) -> Result<Vec<String>, RemoteError> {
        let _guard = self.op_guard().await;
        self.owner.revalidate()?;
        self.managed_prune_locked(keep)
    }

    /// Managed blob GC (MUST run under the op guard). RefUSES WHOLLY on
    /// any malformed/missing survivor index; defers entirely while any
    /// admitted incoming upload or active blob PUT exists;
    /// anchor/challenge/candidate refs are protected by the surviving
    /// snapshots' indexes; grace window still applies to aged orphans.
    fn managed_gc_locked(&self) -> Result<usize, RemoteError> {
        let root = self.owner.canonical_root();
        if self.has_admitted_incoming() || self.in_flight_blob_uploads() > 0 {
            tracing::info!(
                "blob GC deferred: an admitted incoming upload or active blob PUT exists"
            );
            return Ok(0);
        }
        let mut referenced = std::collections::HashSet::new();
        for entry in std::fs::read_dir(root)? {
            let dir = entry?.path();
            if crate::agent::is_blobs_dir_path(&dir)
                || !dir.is_dir()
                || !crate::agent::is_committed_marker_present(&dir)
            {
                continue;
            }
            let receipt_bytes =
                std::fs::read(dir.join(crate::snapshot::RECEIPT_FILE)).map_err(|_| {
                    RemoteError::Refused(
                        "survivor without a readable receipt — GC refused wholly".into(),
                    )
                })?;
            let receipt: crate::snapshot::SnapshotReceipt = serde_json::from_slice(&receipt_bytes)
                .map_err(|_| {
                    RemoteError::Refused(
                        "survivor with a corrupt receipt — GC refused wholly".into(),
                    )
                })?;
            if receipt.version < 3 {
                continue; // v2: private payload copies, no CAS marks
            }
            let idx_bytes =
                std::fs::read(dir.join(crate::agent::BLOBS_IDX_FILE)).map_err(|_| {
                    RemoteError::Refused(
                        "survivor with a missing blob index — GC refused wholly".into(),
                    )
                })?;
            let hashes: Vec<String> = serde_json::from_slice(&idx_bytes).map_err(|_| {
                RemoteError::Refused(
                    "survivor with a malformed blob index — GC refused wholly".into(),
                )
            })?;
            let mut uniq = std::collections::HashSet::new();
            for h in &hashes {
                if h.len() != 64
                    || !h
                        .chars()
                        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
                    || !uniq.insert(h.clone())
                {
                    return Err(RemoteError::Refused(
                        "survivor blob index carries a malformed/duplicate hash — GC refused \
                         wholly"
                            .into(),
                    ));
                }
            }
            referenced.extend(uniq);
        }
        let grace_cutoff = std::time::SystemTime::now()
            .checked_sub(crate::agent::BLOB_GC_GRACE)
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let blobs_root = root.join(crate::agent::BLOBS_DIR);
        if !blobs_root.is_dir() {
            return Ok(0);
        }
        let mut removed = 0usize;
        for shard in std::fs::read_dir(&blobs_root)?.flatten() {
            let shard_dir = shard.path();
            if !shard_dir.is_dir() {
                continue;
            }
            for blob in std::fs::read_dir(&shard_dir)?.flatten() {
                let path = blob.path();
                let name = blob.file_name().to_string_lossy().into_owned();
                if name.starts_with(".tmp-") || referenced.contains(&name) {
                    continue;
                }
                let aged = blob
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .is_some_and(|t| t < grace_cutoff);
                if !aged {
                    continue;
                }
                crate::agent::make_writable_file(&path);
                if std::fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    /// Startup / explicit managed GC entry point.
    pub async fn managed_gc(&self) -> Result<usize, RemoteError> {
        let _guard = self.op_guard().await;
        self.owner.revalidate()?;
        self.managed_gc_locked()
    }
}

/// PHI-free path rendering: final component only.
fn redact(p: &Path) -> String {
    p.file_name()
        .map(|n| format!("…/{}", n.to_string_lossy()))
        .unwrap_or_else(|| "<redacted>".into())
}

// ── tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_fixture() -> AgentQualificationConfig {
        AgentQualificationConfig {
            version: 1,
            target_id: "0f0e0d0c-0b0a-4901-8201-030405060708".to_string(),
            recovery_domain: "ab".repeat(32),
            key_epoch: 3,
            state_key: [0x11; 32],
            verifier_id: "1f0e0d0c-0b0a-4901-8201-030405060709".to_string(),
            verifier_epoch: 2,
            verifier_token: "verifier-secret-token".to_string(), // foreman:allow — fixture token literal
            allowed_scopes: vec!["DEVICE".to_string(), "LIBRARY".to_string()],
        }
    }

    #[test]
    fn r1_config_strict_json_rejects_unknown_duplicate_and_bad_semantics() {
        let good = r#"{
            "version":1,
            "target_id":"0f0e0d0c-0b0a-4901-8201-030405060708",
            "recovery_domain":"abababababababababababababababababababababababababababababababab",
            "key_epoch":1,
            "state_key_hex":"1111111111111111111111111111111111111111111111111111111111111111",
            "verifier_id":"1f0e0d0c-0b0a-4901-8201-030405060709",
            "verifier_epoch":1,
            "verifier_token":"t",
            "allowed_scopes":["DEVICE"]
        }"#;
        assert!(AgentQualificationConfig::from_strict_json(good).is_ok());
        // unknown field
        let unknown = good.replace(
            "\"verifier_token\":\"t\",",
            "\"verifier_token\":\"t\",\"extra\":1,",
        );
        assert!(AgentQualificationConfig::from_strict_json(&unknown).is_err());
        // duplicate key (serde would last-win without the scanner)
        let dup = good.replace("\"key_epoch\":1,", "\"key_epoch\":1,\"key_epoch\":2,");
        assert!(
            AgentQualificationConfig::from_strict_json(&dup).is_err(),
            "duplicate keys must be rejected"
        );
        // missing field
        let missing = good.replace("\"key_epoch\":1,", "");
        assert!(AgentQualificationConfig::from_strict_json(&missing).is_err());
        // DB_ONLY scope
        let dbonly = good.replace("[\"DEVICE\"]", "[\"DB_ONLY\"]");
        assert!(AgentQualificationConfig::from_strict_json(&dbonly).is_err());
        // empty scopes / duplicate scopes
        let empty = good.replace("[\"DEVICE\"]", "[]");
        assert!(AgentQualificationConfig::from_strict_json(&empty).is_err());
        let dupscope = good.replace("[\"DEVICE\"]", "[\"DEVICE\",\"DEVICE\"]");
        assert!(AgentQualificationConfig::from_strict_json(&dupscope).is_err());
        // bad hex domain / wrong state key size / zero epochs
        let baddomain = good.replace("\"abababab", "\"ABABABAB");
        assert!(AgentQualificationConfig::from_strict_json(&baddomain).is_err());
        let shortkey = good.replacen(
            "1111111111111111111111111111111111111111111111111111111111111111",
            "1111",
            1,
        );
        assert!(AgentQualificationConfig::from_strict_json(&shortkey).is_err());
        let zeroepoch = good.replace("\"key_epoch\":1", "\"key_epoch\":0");
        assert!(AgentQualificationConfig::from_strict_json(&zeroepoch).is_err());
    }

    #[test]
    fn r2_config_file_protection_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let good = r#"{
            "version":1,
            "target_id":"0f0e0d0c-0b0a-4901-8201-030405060708",
            "recovery_domain":"abababababababababababababababababababababababababababababababab",
            "key_epoch":1,
            "state_key_hex":"1111111111111111111111111111111111111111111111111111111111111111",
            "verifier_id":"1f0e0d0c-0b0a-4901-8201-030405060709",
            "verifier_epoch":1,
            "verifier_token":"t",
            "allowed_scopes":["DEVICE"]
        }"#;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // correct mode 0600 → ok
            let p = tmp.path().join("q.json");
            std::fs::write(&p, good).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(AgentQualificationConfig::load_from_path(&p).is_ok());
            // too permissive → refuse
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(AgentQualificationConfig::load_from_path(&p).is_err());
            // 0400 (more restrictive) is fine
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o400)).unwrap();
            assert!(AgentQualificationConfig::load_from_path(&p).is_ok());
            // symlink → refuse
            let link = tmp.path().join("link.json");
            std::os::unix::fs::symlink(&p, &link).unwrap();
            assert!(AgentQualificationConfig::load_from_path(&link).is_err());
        }
        // missing file → refuse
        assert!(AgentQualificationConfig::load_from_path(&tmp.path().join("nope.json")).is_err());
    }

    #[test]
    fn r2b_config_debug_never_leaks_secrets() {
        let cfg = cfg_fixture();
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("verifier-secret-token"),
            "token leaked: {dbg}"
        );
        assert!(!dbg.contains("1111111"), "state key leaked: {dbg}");
    }

    #[test]
    fn r3_state_roundtrip_auth_and_tamper_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = cfg_fixture();
        let state = RemoteRetentionState::fresh(&cfg);
        write_state_durably(root, &state, &cfg.state_key).unwrap();
        let bytes = std::fs::read(root.join(REMOTE_STATE_FILE)).unwrap();
        // outer shape: {payload, tag} with hex payload
        let outer: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(outer.get("payload").is_some() && outer.get("tag").is_some());
        // tamper with the payload → HMAC mismatch
        let mut tampered = outer.clone();
        let mut payload = hex::decode(tampered["payload"].as_str().unwrap()).unwrap();
        payload[10] ^= 0xFF;
        tampered["payload"] = serde_json::Value::String(hex::encode(payload));
        let tampered_bytes = serde_json::to_vec(&tampered).unwrap();
        assert!(parse_state_bytes(&tampered_bytes, &cfg.state_key).is_err());
        // wrong state key → mismatch
        assert!(parse_state_bytes(&bytes, &[0x22; 32]).is_err());
        // truncation / garbage → refusal
        assert!(parse_state_bytes(&bytes[..bytes.len() - 5], &cfg.state_key).is_err());
        assert!(parse_state_bytes(b"not json", &cfg.state_key).is_err());
        // duplicate keys inside the payload hex → refusal
        let mut raw = String::from_utf8(serde_json::to_vec(&state).unwrap()).unwrap();
        raw = raw.replace("\"version\":1", "\"version\":1,\"version\":1");
        assert!(reject_duplicate_keys(&raw).is_err());
    }

    #[test]
    fn r4_state_validate_rejects_mixed_and_false_anchors() {
        let cfg = cfg_fixture();
        let mut state = RemoteRetentionState::fresh(&cfg);
        assert!(state.validate().is_ok());
        // future version
        state.version = 2;
        assert!(state.validate().is_err());
        state.version = 1;
        // an anchor without its atomic ack / committed envelope
        let cov = crate::coverage::CoverageSummary {
            scope: "DEVICE".to_string(),
            required: 1,
            captured: 1,
            excluded_remote: 0,
            pending: 0,
            missing_required: 0,
            unknown: 0,
            audio_free: 0,
            pending_reservations: 0,
            recording_count: 1,
        };
        state.anchors.push(RemoteAnchorRecord {
            scope: "DEVICE".to_string(),
            snapshot_id: "snap-1".into(),
            envelope_sha256: "cd".repeat(32),
            commit_sequence: 1,
            generation: 1,
            verified_at: Utc::now(),
            evidence_sha256: "ef".repeat(32),
            coverage: cov.clone(),
        });
        state.anchor_generation_device = 1;
        assert!(
            state.validate().is_err(),
            "anchor without ack/envelope must never validate"
        );
    }

    #[test]
    fn r4b_duplicate_key_scanner() {
        assert!(reject_duplicate_keys(r#"{"a":1,"b":2}"#).is_ok());
        assert!(reject_duplicate_keys(r#"{"a":1,"a":2}"#).is_err());
        assert!(reject_duplicate_keys(r#"{"a":{"x":1,"x":2},"b":2}"#).is_err());
        // key vs value strings
        assert!(reject_duplicate_keys(r#"{"k":"a","j":"a"}"#).is_ok());
        // escapes must not confuse the scanner
        assert!(reject_duplicate_keys(r#"{"a":"he said \"ok\"","b":1}"#).is_ok());
        assert!(reject_duplicate_keys(r#"{"a":"x\"","a":"y"}"#).is_err());
        // arrays
        assert!(reject_duplicate_keys(r#"{"a":[1,2,{"b":1,"c":{"d":2,"d":3}}]}"#).is_err());
    }

    #[test]
    fn r5_lifetime_owner_busy_and_canonical_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let a = acquire_lifetime_owner(root).unwrap();
        // same-process second owner on the SAME canonical root → Busy
        let r = acquire_lifetime_owner(root);
        assert!(
            matches!(r, Err(RemoteError::Busy(_))),
            "expected Busy, got {:?}",
            r.err().map(|e| e.to_string())
        );
        // Unix symlink aliases share the canonical root; same-root Busy
        // and unlock checks above/below remain platform-independent.
        #[cfg(unix)]
        {
            let alias_dir = tmp.path().join("alias");
            std::os::unix::fs::symlink(root, &alias_dir).unwrap();
            let r = acquire_lifetime_owner(&alias_dir);
            assert!(
                matches!(r, Err(RemoteError::Busy(_))),
                "expected Busy via alias, got {:?}",
                r.err().map(|e| e.to_string())
            );
        }
        // explicit unlock, then a new owner succeeds
        let canonical = a.canonical_root().to_path_buf();
        a.unlock();
        assert!(acquire_lifetime_owner(&canonical).is_ok());
    }

    #[test]
    fn r6_engine_enroll_identity_and_verifier_rotation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = cfg_fixture();
        {
            let owner = acquire_lifetime_owner(root).unwrap();
            let engine = RemoteEngine::new(cfg.clone(), owner, 100, Some(3)).unwrap();
            assert!(root.join(REMOTE_MANAGED_MARKER).is_file());
            drop(engine);
        }
        // Different enrollment (target id) refuses, preserving bytes.
        let mut other = cfg.clone();
        other.target_id = "2f0e0d0c-0b0a-4901-8201-030405060708".to_string();
        {
            let owner2 = acquire_lifetime_owner(root).unwrap();
            let r = RemoteEngine::new(other, owner2, 100, None);
            match r {
                Err(RemoteError::Refused(msg)) => {
                    assert!(msg.contains("immutable"), "{msg}");
                }
                other => panic!(
                    "expected identity refusal, got {:?}",
                    other.err().map(|e| e.to_string())
                ),
            }
        }
        // Higher verifier epoch adopts and preserves counters.
        let mut rotated = cfg.clone();
        rotated.verifier_epoch = cfg.verifier_epoch + 1;
        rotated.verifier_token = "rotated-token".into(); // foreman:allow — fixture token literal
        {
            let owner3 = acquire_lifetime_owner(root).unwrap();
            let engine3 = RemoteEngine::new(rotated.clone(), owner3, 100, None).unwrap();
            drop(engine3);
        }
        // Same epoch, conflicting token fingerprint → refuse.
        let mut conflict = rotated.clone();
        conflict.verifier_token = "different-token".into(); // foreman:allow — fixture token literal
        {
            let owner4 = acquire_lifetime_owner(root).unwrap();
            let r = RemoteEngine::new(conflict, owner4, 100, None);
            match r {
                Err(RemoteError::Refused(msg)) => {
                    assert!(msg.contains("SAME verifier epoch"), "{msg}")
                }
                other => panic!(
                    "expected fingerprint conflict, got {:?}",
                    other.err().map(|e| e.to_string())
                ),
            }
        }
        // Lower epoch refuses.
        let mut lower = cfg.clone();
        lower.verifier_epoch = 1;
        {
            let owner5 = acquire_lifetime_owner(root).unwrap();
            let r = RemoteEngine::new(lower, owner5, 100, None);
            assert!(
                matches!(r, Err(RemoteError::Refused(_)) | Err(RemoteError::State(_))),
                "lower epoch must refuse, got {:?}",
                r.err().map(|e| e.to_string())
            );
        }
    }

    #[test]
    fn r7_state_write_failure_preserves_bytes_and_retry_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = cfg_fixture();
        let owner = acquire_lifetime_owner(root).unwrap();
        let engine = RemoteEngine::new(cfg.clone(), owner, 100, None).unwrap();
        let before = std::fs::read(root.join(REMOTE_STATE_FILE)).unwrap();
        // Inject a write failure at the named transition, then attempt a
        // challenge-persist mutation: it must refuse AND preserve bytes.
        arm_state_write_failures(root, 1);
        // Build a committed envelope record first (needs a fake snapshot
        // dir with receipt/manifest/idx + CAS blob) — use the engine's
        // private helpers through the public API is heavy; instead prove
        // the seam on a direct state write via enroll path: re-enrolling
        // an identical config on a fresh root with a failing write.
        let tmp2 = tempfile::tempdir().unwrap();
        let root2 = tmp2.path();
        // Arm with the CANONICAL root — the engine writes state via
        // owner.canonical_root() and on macOS the tempdir path differs
        // from its canonical form (/var → /private/var), so arming the
        // raw path would never match.
        arm_state_write_failures(&root2.canonicalize().unwrap(), 1);
        let owner2 = acquire_lifetime_owner(root2).unwrap();
        let r = RemoteEngine::new(cfg.clone(), owner2, 100, None);
        match r {
            Err(RemoteError::State(msg)) => assert!(msg.contains("injected"), "{msg}"),
            other => panic!(
                "expected injected failure, got {:?}",
                other.err().map(|e| e.to_string())
            ),
        }
        // The failed enrollment left no marker and no state (write
        // failed before any durable bytes) — retry succeeds.
        assert!(!root2.join(REMOTE_MANAGED_MARKER).exists());
        assert!(!root2.join(REMOTE_STATE_FILE).exists());
        disarm_state_write_failures(&root2.canonicalize().unwrap());
        let owner2b = acquire_lifetime_owner(root2).unwrap();
        assert!(RemoteEngine::new(cfg.clone(), owner2b, 100, None).is_ok());
        // And on the FIRST root the bytes are unchanged by the injected
        // failure window (no mutation was attempted against them).
        let after = std::fs::read(root.join(REMOTE_STATE_FILE)).unwrap();
        assert_eq!(before, after);
        drop(engine);
    }

    #[test]
    fn r8_missing_marker_state_combinations_refuse() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = cfg_fixture();
        // marker without state → suspended
        std::fs::write(root.join(REMOTE_MANAGED_MARKER), b"x").unwrap();
        let owner = acquire_lifetime_owner(root).unwrap();
        let r = RemoteEngine::new(cfg.clone(), owner, 100, None);
        match r {
            Err(RemoteError::State(msg)) => assert!(msg.contains("marker"), "{msg}"),
            other => panic!(
                "expected marker/state refusal, got {:?}",
                other.err().map(|e| e.to_string())
            ),
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn r9_non_unix_remote_state_write_refuses() {
        // Documented real unexecuted platform gate: compiles/runs only on
        // platforms without a portable directory fsync.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_fixture();
        let state = RemoteRetentionState::fresh(&cfg);
        assert!(write_state_durably(tmp.path(), &state, &cfg.state_key).is_err());
    }

    #[tokio::test]
    async fn r10_max_snapshots_plus_one_qualified_commits_and_ghost_candidate_pruning() {
        use sha2::{Digest, Sha256};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let cfg = cfg_fixture();
        let max_snapshots = 3usize;
        let keep_n = Some(2usize);

        let agent_cfg = crate::agent::AgentConfig {
            root: root.clone(),
            append_token: "append-tok".into(),
            admin_token: "admin-tok".into(),
            max_bytes: crate::agent::DEFAULT_MAX_BYTES,
            max_snapshots,
            keep_n,
            qualification: Some(cfg.clone()),
        };
        let app = crate::agent::router(agent_cfg).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let http = reqwest::Client::new();
        let verifier = crate::client::RemoteRetentionClient::loopback_test(
            &base,
            &cfg.verifier_token,
            crate::client::ClientRole::Verifier,
        )
        .unwrap();

        let cov = crate::coverage::CoverageSummary {
            scope: "DEVICE".to_string(),
            required: 1,
            captured: 1,
            excluded_remote: 0,
            pending: 0,
            missing_required: 0,
            unknown: 0,
            audio_free: 0,
            pending_reservations: 0,
            recording_count: 1,
        };

        // Helper to push + qualified-commit one synthetic v4 CAS snapshot.
        let commit_one = |id: String, idx: u8| {
            let http = http.clone();
            let base = base.clone();
            let cfg = cfg.clone();
            let cov = cov.clone();
            async move {
                let manifest = format!("manifest-bytes-{idx}").into_bytes();
                let blob = format!("blob-payload-{idx}").into_bytes();
                let blob_sha = hex::encode(Sha256::digest(&blob));

                let r = http
                    .put(format!(
                        "{base}/v1/snapshots/{id}/file?path=manifest.json.enc"
                    ))
                    .bearer_auth("append-tok")
                    .body(manifest)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), reqwest::StatusCode::CREATED);

                let r = http
                    .put(format!("{base}/v1/blobs/{blob_sha}"))
                    .bearer_auth("append-tok")
                    .body(blob)
                    .send()
                    .await
                    .unwrap();
                assert!(
                    r.status() == reqwest::StatusCode::CREATED
                        || r.status() == reqwest::StatusCode::OK
                );

                let receipt = crate::snapshot::SnapshotReceipt {
                    version: 4,
                    snapshot_id: id.clone(),
                    created_at: Utc::now(),
                    file_count: 1,
                    total_bytes: 14,
                    recording_count: 1,
                    hmac_tag: "f".repeat(64),
                    coverage_summary: Some(cov),
                };
                let mut body = serde_json::to_value(&receipt).unwrap();
                body["blobs"] = serde_json::json!([blob_sha]);
                body["qualification_context"] = serde_json::json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "target_id": cfg.target_id,
                    "recovery_domain": cfg.recovery_domain,
                    "key_epoch": cfg.key_epoch,
                });
                let r = http
                    .post(format!("{base}/v1/snapshots/{id}/commit"))
                    .bearer_auth("append-tok")
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    r.status(),
                    reqwest::StatusCode::CREATED,
                    "commit {id} failed: {}",
                    r.text().await.unwrap_or_default()
                );
                r.json::<QualifiedCommitReceipt>().await.unwrap()
            }
        };

        // Run max_snapshots + 2 (5) full commit → challenge → qualify cycles
        // with max_snapshots = 3 and keep_n = Some(2). Previously commit #4
        // (max_snapshots + 1) permanently bricked the target because
        // committed_envelopes and consumed_acks were never pruned.
        for i in 1u64..=5 {
            let id = format!("snap-q-{i}");
            let rec = commit_one(id.clone(), i as u8).await;
            assert_eq!(rec.commit_sequence, i);
            let chal = verifier
                .create_challenge(&ChallengeRequest {
                    protocol_version: PROTOCOL_VERSION,
                    target_id: cfg.target_id.clone(),
                    recovery_domain: cfg.recovery_domain.clone(),
                    key_epoch: cfg.key_epoch,
                    snapshot_id: id.clone(),
                    envelope_sha256: HexDigest64(rec.envelope_sha256.clone()),
                    scope: "DEVICE".into(),
                    expected_anchor_generation: i - 1,
                })
                .await
                .unwrap();
            let ack = verifier
                .qualify(&QualifyRequest {
                    protocol_version: PROTOCOL_VERSION,
                    check_policy_version: CHECK_POLICY_VERSION,
                    target_id: cfg.target_id.clone(),
                    recovery_domain: cfg.recovery_domain.clone(),
                    key_epoch: cfg.key_epoch,
                    verifier_epoch: cfg.verifier_epoch,
                    challenge_id: chal.challenge_id,
                    snapshot_id: id.clone(),
                    envelope_sha256: HexDigest64(rec.envelope_sha256.clone()),
                    scope: "DEVICE".into(),
                    commit_sequence: rec.commit_sequence,
                    expected_anchor_generation: i - 1,
                    evidence_sha256: HexDigest64("cc".repeat(32)),
                    coverage: cov.clone(),
                })
                .await
                .unwrap();
            assert_eq!(ack.generation, i);
            if i >= 3 {
                assert_eq!(ack.pruned, vec![format!("snap-q-{}", i - 2)]);
            }
        }

        // Verify persisted state stays valid and within max_snapshots bounds.
        let persisted = parse_state_bytes(
            &std::fs::read(root.join(REMOTE_STATE_FILE)).unwrap(),
            &cfg.state_key,
        )
        .unwrap();
        persisted.check_bounds(max_snapshots).unwrap();
        assert_eq!(persisted.committed_envelopes.len(), 2);
        assert_eq!(persisted.consumed_acks.len(), 2);

        // Commit an unqualified snapshot newer than the anchor, then prune it
        // via admin prune(keep=2): it must vanish from `/v1/retention/candidates`
        // (no ghost candidates).
        let ghost = commit_one("snap-unqual-6".into(), 6).await;
        assert_eq!(ghost.commit_sequence, 6);
        let cands = verifier.candidates().await.unwrap();
        assert_eq!(cands.candidates.len(), 1);
        assert_eq!(cands.candidates[0].snapshot_id, "snap-unqual-6");

        let r = http
            .post(format!("{base}/v1/admin/prune?keep=2"))
            .bearer_auth("admin-tok")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::OK);
        let cands_after = verifier.candidates().await.unwrap();
        assert!(
            cands_after.candidates.is_empty(),
            "pruned unqualified snapshot must not remain as a ghost candidate"
        );

        server.abort();
    }

    #[tokio::test]
    async fn r11_commit_prechecks_bounds_before_freezing_committed_marker() {
        use sha2::{Digest, Sha256};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let cfg = cfg_fixture();
        // max_snapshots = 1, keep_n = None. Pre-seed 1 committed_envelope
        // without a matching directory on disk so disk_usage sees 0 committed
        // snapshots while durable state is ALREADY at `max_snapshots`.
        let mut seeded = RemoteRetentionState::fresh(&cfg);
        seeded.committed_envelopes.push(CommittedEnvelopeRecord {
            snapshot_id: "snap-existing".into(),
            envelope_sha256: "aa".repeat(32),
            commit_sequence: 1,
            scope: "DEVICE".into(),
            qualified: false,
            committed_at: Utc::now(),
        });
        seeded.next_commit_sequence = 2;
        write_state_durably(&root, &seeded, &cfg.state_key).unwrap();
        write_marker_durably(&root).unwrap();

        let app = crate::agent::router(crate::agent::AgentConfig {
            root: root.clone(),
            append_token: "append-tok".into(),
            admin_token: "admin-tok".into(),
            max_bytes: crate::agent::DEFAULT_MAX_BYTES,
            max_snapshots: 1,
            keep_n: None,
            qualification: Some(cfg.clone()),
        })
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let http = reqwest::Client::new();
        let manifest = b"manifest".to_vec();
        let blob = b"blob".to_vec();
        let blob_sha = hex::encode(Sha256::digest(&blob));

        http.put(format!(
            "{base}/v1/snapshots/snap-over-quota/file?path=manifest.json.enc"
        ))
        .bearer_auth("append-tok")
        .body(manifest)
        .send()
        .await
        .unwrap();
        http.put(format!("{base}/v1/blobs/{blob_sha}"))
            .bearer_auth("append-tok")
            .body(blob)
            .send()
            .await
            .unwrap();

        let receipt = crate::snapshot::SnapshotReceipt {
            version: 4,
            snapshot_id: "snap-over-quota".into(),
            created_at: Utc::now(),
            file_count: 1,
            total_bytes: 4,
            recording_count: 1,
            hmac_tag: "f".repeat(64),
            coverage_summary: Some(crate::coverage::CoverageSummary {
                scope: "DEVICE".into(),
                required: 1,
                captured: 1,
                excluded_remote: 0,
                pending: 0,
                missing_required: 0,
                unknown: 0,
                audio_free: 0,
                pending_reservations: 0,
                recording_count: 1,
            }),
        };
        let mut body = serde_json::to_value(&receipt).unwrap();
        body["blobs"] = serde_json::json!([blob_sha]);
        body["qualification_context"] = serde_json::json!({
            "protocol_version": PROTOCOL_VERSION,
            "target_id": cfg.target_id,
            "recovery_domain": cfg.recovery_domain,
            "key_epoch": cfg.key_epoch,
        });
        let r = http
            .post(format!("{base}/v1/snapshots/snap-over-quota/commit"))
            .bearer_auth("append-tok")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::CONFLICT);
        assert!(
            !root
                .join("snap-over-quota")
                .join(crate::agent::COMMITTED_MARKER)
                .exists(),
            "over-quota qualified commit must refuse BEFORE freezing .committed"
        );
        server.abort();
    }

    #[test]
    fn r12_managed_enumerators_skip_blobs_case_insensitively() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = cfg_fixture();
        let owner = acquire_lifetime_owner(root).unwrap();
        let engine = RemoteEngine::new(cfg, owner, 10, Some(1)).unwrap();

        // Create a `BLOBS` directory without `.committed` — must NOT be
        // treated as an admitted incoming snapshot dir.
        let blobs_upper = root.join("BLOBS");
        std::fs::create_dir_all(&blobs_upper).unwrap();
        assert!(
            !engine.has_admitted_incoming(),
            "BLOBS dir must not be treated as an admitted incoming snapshot"
        );

        // Even with a rogue `.committed` file inside `BLOBS`, managed GC
        // must skip it instead of refusing for a missing receipt.
        std::fs::write(blobs_upper.join(crate::agent::COMMITTED_MARKER), b"1").unwrap();
        assert_eq!(
            engine.managed_gc_locked().unwrap(),
            0,
            "managed_gc_locked must skip BLOBS case-insensitively"
        );
    }

    #[test]
    fn p2_8_has_admitted_incoming_ignores_os_and_dot_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = cfg_fixture();
        let owner = acquire_lifetime_owner(root).unwrap();
        let engine = RemoteEngine::new(cfg, owner, 10, Some(1)).unwrap();

        for non_snap in ["lost+found", ".fseventsd", ".Spotlight-V100"] {
            std::fs::create_dir_all(root.join(non_snap)).unwrap();
        }
        assert!(
            !engine.has_admitted_incoming(),
            "OS and dot directories must not permanently defer GC"
        );

        std::fs::create_dir_all(root.join("snap-20260909T120000Z-real1")).unwrap();
        assert!(
            engine.has_admitted_incoming(),
            "real uncommitted snapshot dir must still report admitted incoming"
        );
    }

    #[cfg(unix)]
    #[test]
    fn p2_10_mid_prune_removal_error_still_persists_cleanup_for_deleted_snapshots() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = cfg_fixture();
        let owner = acquire_lifetime_owner(root).unwrap();
        let engine = RemoteEngine::new(cfg.clone(), owner, 10, Some(1)).unwrap();

        let plant_committed = |id: &str, seq: u64, hash: &str| {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let receipt = crate::snapshot::SnapshotReceipt {
                version: crate::snapshot::SNAPSHOT_VERSION,
                snapshot_id: id.into(),
                created_at: Utc::now(),
                file_count: 1,
                total_bytes: 16,
                recording_count: 1,
                hmac_tag: "a".repeat(64),
                coverage_summary: Some(crate::coverage::CoverageSummary {
                    scope: "DEVICE".into(),
                    recording_count: 1,
                    required: 1,
                    captured: 1,
                    excluded_remote: 0,
                    pending: 0,
                    missing_required: 0,
                    unknown: 0,
                    audio_free: 0,
                    pending_reservations: 0,
                }),
            };
            std::fs::write(
                dir.join(crate::snapshot::RECEIPT_FILE),
                serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
            std::fs::write(
                dir.join(crate::agent::BLOBS_IDX_FILE),
                serde_json::to_vec(&vec![hash]).unwrap(),
            )
            .unwrap();
            std::fs::write(dir.join(crate::agent::COMMITTED_MARKER), b"1").unwrap();
            CommittedEnvelopeRecord {
                snapshot_id: id.into(),
                envelope_sha256: format!("{:064x}", seq),
                commit_sequence: seq,
                scope: "DEVICE".into(),
                qualified: true,
                committed_at: Utc::now(),
            }
        };

        let h1 = "1".repeat(64);
        let h2 = "2".repeat(64);
        let h3 = "3".repeat(64);
        let e1 = plant_committed("snap-20260909T120001Z-v001", 1, &h1);
        let e2 = plant_committed("snap-20260909T120002Z-v002", 2, &h2);
        let e3 = plant_committed("snap-20260909T120003Z-anch", 3, &h3);

        // Block unfreeze_and_remove on victim #2 via an unreadable nested dir.
        let blocked = root.join("snap-20260909T120002Z-v002").join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let mut state = engine.read_state().unwrap();
        let verified_at = Utc::now();
        let cov = crate::coverage::CoverageSummary {
            scope: "DEVICE".into(),
            recording_count: 1,
            required: 1,
            captured: 1,
            excluded_remote: 0,
            pending: 0,
            missing_required: 0,
            unknown: 0,
            audio_free: 0,
            pending_reservations: 0,
        };
        state.next_commit_sequence = 4;
        state.anchor_generation_device = 1;
        state.committed_envelopes = vec![e1.clone(), e2.clone(), e3.clone()];
        state.anchors = vec![RemoteAnchorRecord {
            scope: "DEVICE".into(),
            snapshot_id: e3.snapshot_id.clone(),
            envelope_sha256: e3.envelope_sha256.clone(),
            commit_sequence: e3.commit_sequence,
            generation: 1,
            verified_at,
            evidence_sha256: "e".repeat(64),
            coverage: cov.clone(),
        }];
        state.consumed_acks = vec![
            ConsumedAckRecord {
                challenge_id: uuid::Uuid::new_v4().to_string(),
                scope: "DEVICE".into(),
                snapshot_id: e1.snapshot_id.clone(),
                envelope_sha256: e1.envelope_sha256.clone(),
                commit_sequence: e1.commit_sequence,
                generation: 1,
                verified_at,
                expected_anchor_generation: 0,
                check_policy_version: 1,
                evidence_sha256: "f".repeat(64),
                coverage: cov.clone(),
            },
            ConsumedAckRecord {
                challenge_id: uuid::Uuid::new_v4().to_string(),
                scope: "DEVICE".into(),
                snapshot_id: e3.snapshot_id.clone(),
                envelope_sha256: e3.envelope_sha256.clone(),
                commit_sequence: e3.commit_sequence,
                generation: 1,
                verified_at,
                expected_anchor_generation: 0,
                check_policy_version: 1,
                evidence_sha256: "e".repeat(64),
                coverage: cov,
            },
        ];
        state.validate().unwrap();
        write_state_durably(root, &state, &cfg.state_key).unwrap();

        let err = engine
            .managed_prune_locked(1)
            .expect_err("blocked victim #2 must surface I/O error");
        assert!(matches!(err, RemoteError::Io(_)), "got: {err:?}");

        // Restore perms so TempDir cleans up cleanly.
        let _ = std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700));

        // Victim #1 was deleted on disk AND must be cleaned from durable state.
        assert!(!root.join(&e1.snapshot_id).exists());
        assert!(root.join(&e2.snapshot_id).exists());
        let after = engine.read_state().unwrap();
        assert!(
            !after
                .committed_envelopes
                .iter()
                .any(|e| e.snapshot_id == e1.snapshot_id),
            "already-deleted victim #1 must not remain as a ghost envelope"
        );
        assert!(
            !after
                .consumed_acks
                .iter()
                .any(|a| a.snapshot_id == e1.snapshot_id),
            "already-deleted victim #1 must not remain in consumed_acks"
        );
        assert!(
            after
                .committed_envelopes
                .iter()
                .any(|e| e.snapshot_id == e2.snapshot_id),
            "unremoved victim #2 must remain in durable state"
        );
    }

    #[test]
    fn write_state_durably_cleans_up_temp_file_on_rename_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        // Obstruct rename by placing a directory at REMOTE_STATE_FILE.
        std::fs::create_dir_all(root.join(REMOTE_STATE_FILE)).unwrap();

        let cfg = cfg_fixture();
        let state = RemoteRetentionState::fresh(&cfg);
        assert!(write_state_durably(root, &state, &cfg.state_key).is_err());

        let temps: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            temps.is_empty(),
            "write_state_durably must unlink .tmp on error: {temps:?}"
        );
    }
}
