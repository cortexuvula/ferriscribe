//! Durable verified recovery anchors + qualified retention for LOCAL and
//! FOLDER stores (Stage04 B1b2, DB-safety plan 2026-11-05).
//!
//! One small shared module owns the whole local/folder retention contract
//! (terminal-selected design, stage04-brief.md §"Terminal-owned
//! decisions"); job/store/snapshot participate through it instead of
//! keeping unrelated booleans:
//!
//! - **Store-wide OS lock** — every canonical recovery root has one
//!   `.ferriscribe-retention.lock` held (exclusive flock) across committed
//!   target publication, reassembly/drill, promotion and pruning/GC.
//!   RAII guard: explicit unlock then close (Stage02 inherited-descriptor
//!   lesson). The lock INODE is never removed to release ownership;
//!   identity is revalidated before destructive phases so a swapped root
//!   fails closed. Advisory only against old non-cooperating binaries —
//!   documented, not enforced here.
//! - **Durable version-1 anchor state** — `.ferriscribe-retention-v1.json`
//!   (outer `{payload, tag}`; payload is the documented canonical binary
//!   encoding, hex-embedded) plus `.ferriscribe-retention-managed-v1`.
//!   Authenticated with the EXISTING snapshot HMAC key over a distinct
//!   `FBRETENTION1-state` domain. Corrupt/truncated/future/missing-managed
//!   state, bad auth, malformed index or unresolved references disable
//!   pruning/GC and can never yield `retentionQualified=true`. Old bytes
//!   are preserved — no silent repair/reset to obtain green.
//! - **Envelope binding** — an anchor binds the EXACT verified stored
//!   envelope (receipt bytes + encrypted-manifest bytes + sorted unique
//!   payload/CAS refs with stored lengths + LOCAL/FOLDER discriminator),
//!   never a client boolean.
//! - **Qualified retention** — only eligible verified-managed points
//!   count; anchors (and their audio/blob reachability) always survive
//!   prune/GC; a refused store prunes nothing.

use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::BackupResult;
use crate::coverage::{self, BackupScope, CoverageSummary};
use crate::snapshot::{self, SnapshotManifest, SnapshotReceipt};

/// Root file holding the authenticated version-1 anchor state.
pub const STATE_FILE: &str = ".ferriscribe-retention-v1.json";
/// Marker: this root is MANAGED by the v1 retention protocol. Written
/// only after the state file is durably in place.
pub const MANAGED_MARKER: &str = ".ferriscribe-retention-managed-v1";
/// Store-wide lock file (flock; the inode is never removed to release).
pub const LOCK_FILE: &str = ".ferriscribe-retention.lock";
/// Hidden per-run private staging prefix on the destination volume.
pub const STAGING_PREFIX: &str = ".ferriscribe-job-";
/// Liveness lock inside a private staging dir (flock held by the run).
pub const STAGING_LIVE_LOCK: &str = ".staging.lock";

/// State payload version understood (and written) by this code.
pub const STATE_VERSION: u32 = 1;

/// Domain literal for the opaque recovery-domain derivation.
const DOMAIN_TAG: &[u8] = b"FBRETENTION1-domain";
/// Domain-separation literal + length-prefix scheme for the state tag.
const STATE_TAG: &[u8] = b"FBRETENTION1-state";
/// Magic + encoding tag for the canonical payload bytes.
const PAYLOAD_MAGIC: &[u8] = b"FBRETENTION1";
/// Magic for the envelope digest recipe.
const ENVELOPE_MAGIC: &[u8] = b"FBENVELOPE1";

// ── layout ───────────────────────────────────────────────────────────────

/// Which canonical recovery-root layout a snapshot is stored in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreLayout {
    /// `data_dir/backups/<snap-id>/` — self-contained snapshot dirs.
    Local,
    /// Folder store: `<root>/<snap-id>/` committed dirs + shared CAS
    /// blobs under `blobs/<xx>/<hash>` (agent layout parity).
    Folder,
}

impl StoreLayout {
    pub fn as_wire(self) -> &'static str {
        match self {
            StoreLayout::Local => "LOCAL",
            StoreLayout::Folder => "FOLDER",
        }
    }

    /// Wire value used in the PUBLIC status (`destination_kind`):
    /// "local" | "folder".
    pub fn destination_kind(self) -> &'static str {
        match self {
            StoreLayout::Local => "local",
            StoreLayout::Folder => "folder",
        }
    }
}

// ── errors ───────────────────────────────────────────────────────────────

/// Typed retention refusals. `Busy` is a bounded, retryable state — never
/// a failed backup that overwrites the running owner's status.
#[derive(Debug, thiserror::Error)]
pub enum RetentionError {
    #[error("retention store busy: another holder owns the store lock — retry when it completes")]
    Busy,
    #[error("retention store refused: {0}")]
    Refused(String),
    #[error("retention state refused: {0}")]
    State(String),
    #[error("retention I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<RetentionError> for crate::BackupError {
    fn from(e: RetentionError) -> Self {
        match e {
            RetentionError::Busy => crate::BackupError::Setup(e.to_string()),
            other => crate::BackupError::Setup(other.to_string()),
        }
    }
}

type RetentionResult<T> = Result<T, RetentionError>;

// ── store-wide lock ──────────────────────────────────────────────────────

/// Exclusive store-wide guard over one canonical recovery root. Hold it
/// across committed publication, reassembly/drill, promotion and
/// pruning/GC. Never acquire an Artifact Capture/Mutation guard or a DB
/// write transaction under it, and no network under it.
#[derive(Debug)]
pub struct StoreGuard {
    file: Option<std::fs::File>,
    lock_path: PathBuf,
    canonical_root: PathBuf,
    #[cfg(unix)]
    lock_identity: (u64, u64), // (dev, ino) of the admitted lock inode
}

impl StoreGuard {
    /// The canonical root this guard admits. Compare against a fresh
    /// canonicalization in [`Self::revalidate`].
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    /// Fail closed when the admitted root/lock identity no longer matches
    /// (drive swapped, lock inode replaced). Called before destructive
    /// and publication phases.
    pub fn revalidate(&self) -> RetentionResult<()> {
        let now = self
            .canonical_root
            .canonicalize()
            .map_err(|_| RetentionError::Refused("recovery root became unavailable".into()))?;
        if now != self.canonical_root {
            return Err(RetentionError::Refused(
                "recovery root identity changed under the store guard — refusing to continue \
                 (never recreating the store on a fallback volume)"
                    .into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&self.lock_path)
                .map_err(|_| RetentionError::Refused("store lock inode vanished".into()))?;
            if (meta.dev(), meta.ino()) != self.lock_identity {
                return Err(RetentionError::Refused(
                    "store lock inode was replaced — ownership is ambiguous, refusing".into(),
                ));
            }
        }
        #[cfg(not(unix))]
        {
            if !self.lock_path.is_file() {
                return Err(RetentionError::Refused("store lock vanished".into()));
            }
        }
        Ok(())
    }

    /// Explicit unlock then close (RAII also covers this on drop; the
    /// explicit form documents ordering for the Stage02 lesson).
    /// fs2-qualified call: std's inherent File::unlock is newer than the
    /// workspace MSRV and would shadow the fs2 trait method.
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

impl Drop for StoreGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Acquire the store-wide exclusive guard for `root`. The root must
/// already exist and be a directory — a missing mounted root is never
/// conjured (fail closed, no fallback-volume recreation). Canonical
/// aliases (symlinked parents, `a/../b` forms) share ownership because
/// the lock path is taken on the CANONICAL root.
pub fn acquire_store_guard(root: &Path) -> RetentionResult<StoreGuard> {
    let canonical = root.canonicalize().map_err(|_| {
        RetentionError::Refused(format!("recovery root {} is not available", redact(root)))
    })?;
    if !canonical.is_dir() {
        return Err(RetentionError::Refused(format!(
            "recovery root {} is not a directory",
            redact(root)
        )));
    }
    let lock_path = canonical.join(LOCK_FILE);
    use fs2::FileExt;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).mode(0o600);
        let f = opts.open(&lock_path)?;
        f.try_lock_exclusive().map_err(|_| RetentionError::Busy)?;
        f
    };
    #[cfg(not(unix))]
    let file = {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&lock_path)?;
        f.try_lock_exclusive().map_err(|_| RetentionError::Busy)?;
        f
    };
    #[cfg(unix)]
    let lock_identity = {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        (meta.dev(), meta.ino())
    };
    Ok(StoreGuard {
        file: Some(file),
        lock_path,
        canonical_root: canonical,
        #[cfg(unix)]
        lock_identity,
    })
}

// ── private per-run staging ──────────────────────────────────────────────

/// A private hidden per-run staging directory on the destination volume,
/// with a flock liveness lock. A local pre-anchor candidate built here
/// never enters the normal eligible snapshot namespace (retention only
/// ever prunes COMMITTED snapshot dirs), and no other run can wipe it
/// (unique per-run name, not a shared `.ferriscribe-job-build`). Crash
/// residue is swept by lock liveness — never by timeout/mtime alone.
pub struct StagingArea {
    dir: PathBuf,
    live: Option<std::fs::File>,
}

impl StagingArea {
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// Remove the staging tree and release the liveness lock.
    pub fn cleanup(mut self) {
        self.release();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    fn release(&mut self) {
        if let Some(f) = self.live.take() {
            let _ = fs2::FileExt::unlock(&f);
            drop(f);
        }
    }
}

impl Drop for StagingArea {
    fn drop(&mut self) {
        self.release();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Create a private staging area under `volume_root` (the selected
/// destination volume root — the folder store root for folder jobs, the
/// local backups dir for local jobs, or an explicit staging volume).
pub fn create_staging_area(volume_root: &Path) -> RetentionResult<StagingArea> {
    let canonical = volume_root.canonicalize().map_err(|_| {
        RetentionError::Refused(format!(
            "staging volume {} is not available",
            redact(volume_root)
        ))
    })?;
    if !canonical.is_dir() {
        return Err(RetentionError::Refused(format!(
            "staging volume {} is not a directory",
            redact(volume_root)
        )));
    }
    let dir = canonical.join(format!("{STAGING_PREFIX}{}", uuid::Uuid::new_v4().simple()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = std::fs::DirBuilder::new();
        b.recursive(false).mode(0o700);
        b.create(&dir)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir(&dir)?;

    let live_path = dir.join(STAGING_LIVE_LOCK);
    use fs2::FileExt;
    #[cfg(unix)]
    let live = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).mode(0o600);
        let f = opts.open(&live_path)?;
        f.try_lock_exclusive().map_err(|_| RetentionError::Busy)?;
        f
    };
    #[cfg(not(unix))]
    let live = {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&live_path)?;
        f.try_lock_exclusive().map_err(|_| RetentionError::Busy)?;
        f
    };
    Ok(StagingArea {
        dir,
        live: Some(live),
    })
}

/// Under the store guard: remove crash-abandoned staging areas whose
/// liveness lock is acquirable (owner gone). LIVE areas (lock held) are
/// never removed — this is lock liveness, not mtime expiry.
fn sweep_dead_staging(canonical_root: &Path) -> Vec<String> {
    use fs2::FileExt;
    let mut swept = Vec::new();
    let Ok(rd) = std::fs::read_dir(canonical_root) else {
        return swept;
    };
    for entry in rd.flatten() {
        let dir = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(STAGING_PREFIX) || !dir.is_dir() {
            continue;
        }
        let live = dir.join(STAGING_LIVE_LOCK);
        if !live.exists() {
            // Pre-v1 residue or a stripped dir: the store guard proves no
            // cooperating run owns the STORE right now; remove.
            let _ = std::fs::remove_dir_all(&dir);
            swept.push(name);
            continue;
        }
        let Ok(f) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&live)
        else {
            continue; // unopenable lock file — leave the area alone
        };
        if f.try_lock_exclusive().is_ok() {
            let _ = fs2::FileExt::unlock(&f);
            drop(f);
            let _ = std::fs::remove_dir_all(&dir);
            swept.push(name);
        }
        // WouldBlock/WouldLock: a live run owns it — never removed.
    }
    swept
}

// ── recovery domain + state auth ─────────────────────────────────────────

/// Opaque keyed recovery-domain id for a wrapping key:
/// hex(HMAC-SHA256(snapshot_hmac_key(wrapping), "FBRETENTION1-domain")).
/// A root belongs to ONE wrapping-key recovery domain; a different domain
/// refuses promotion/pruning — it never adopts or erases the old domain.
pub fn recovery_domain(wrapping_key: &[u8; 32]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(&crate::keys::snapshot_hmac_key(wrapping_key))
        .expect("32-byte HMAC key is always accepted");
    mac.update(DOMAIN_TAG);
    hex::encode(mac.finalize().into_bytes())
}

fn state_tag(wrapping_key: &[u8; 32], payload: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(&crate::keys::snapshot_hmac_key(wrapping_key))
        .expect("32-byte HMAC key is always accepted");
    mac.update(STATE_TAG);
    mac.update(&(payload.len() as u64).to_le_bytes());
    mac.update(payload);
    hex::encode(mac.finalize().into_bytes())
}

// ── anchor state model ───────────────────────────────────────────────────

/// One durable verified recovery anchor. At most one per BackupScope
/// (Device/Library); DB_ONLY never anchors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorRecord {
    /// BackupScope wire string ("DEVICE" | "LIBRARY").
    pub scope: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub generation: u64,
    pub verified_at: DateTime<Utc>,
    /// The EXACT public CoverageSummary verified for this point.
    pub coverage: CoverageSummary,
}

/// Strict version-1 state payload. Fixed canonical binary encoding (see
/// [`encode_payload`]); authenticated via [`state_tag`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionState {
    pub version: u32,
    /// Opaque root identity (UUID) assigned at bootstrap.
    pub root_id: String,
    /// hex recovery domain (see [`recovery_domain`]).
    pub recovery_domain: String,
    /// Checked-monotonic next commit sequence (assigned under guard).
    pub next_commit_sequence: u64,
    /// Checked-monotonic anchor generation.
    pub anchor_generation: u64,
    pub anchors: Vec<AnchorRecord>,
    /// Finite in-flight protected references (opaque ids). Empty unless
    /// a bounded phase pinned one; never used for timeout expiry deletes.
    pub in_flight: Vec<String>,
}

impl RetentionState {
    fn fresh(wrapping_key: &[u8; 32]) -> Self {
        RetentionState {
            version: STATE_VERSION,
            root_id: uuid::Uuid::new_v4().to_string(),
            recovery_domain: recovery_domain(wrapping_key),
            next_commit_sequence: 1,
            anchor_generation: 0,
            anchors: Vec::new(),
            in_flight: Vec::new(),
        }
    }

    /// Structural validation: version, domain shape, per-scope slot
    /// uniqueness, no DB_ONLY anchor, coverage identities, monotonic
    /// sanity. Rejects duplicate/unknown/contradictory entries.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != STATE_VERSION {
            return Err(format!(
                "unsupported retention state version {} (expected {STATE_VERSION})",
                self.version
            ));
        }
        let root =
            uuid::Uuid::parse_str(&self.root_id).map_err(|_| "malformed root_id".to_string())?;
        let _ = root;
        if self.recovery_domain.len() != 64
            || !self.recovery_domain.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err("malformed recovery_domain".into());
        }
        if self.next_commit_sequence == 0 || self.anchor_generation > self.next_commit_sequence {
            return Err("non-monotonic commit/generation counters".into());
        }
        let mut seen_scopes = std::collections::HashSet::new();
        let mut max_gen = 0u64;
        let mut max_seq = 0u64;
        for a in &self.anchors {
            let scope = BackupScope::from_wire(&a.scope)
                .ok_or_else(|| format!("unknown anchor scope {:?}", a.scope))?;
            if scope == BackupScope::DbOnly {
                return Err("DB_ONLY anchor is not allowed".into());
            }
            if !seen_scopes.insert(a.scope.clone()) {
                return Err(format!("duplicate anchor slot for scope {}", a.scope));
            }
            if a.snapshot_id.is_empty() || a.envelope_sha256.len() != 64 {
                return Err("malformed anchor identity".into());
            }
            if a.commit_sequence == 0 || a.commit_sequence >= self.next_commit_sequence {
                return Err("anchor commit_sequence outside state window".into());
            }
            if a.generation == 0 || a.generation > self.anchor_generation {
                return Err("anchor generation outside state window".into());
            }
            a.coverage
                .validate()
                .map_err(|e| format!("anchor coverage invalid: {e}"))?;
            if a.coverage.scope != a.scope {
                return Err("anchor scope/coverage scope mismatch".into());
            }
            if !a.coverage.qualifies() {
                return Err("anchor carries an unqualified coverage summary".into());
            }
            max_gen = max_gen.max(a.generation);
            max_seq = max_seq.max(a.commit_sequence);
        }
        if !self.anchors.is_empty() {
            if max_gen != self.anchor_generation {
                return Err("anchor_generation != newest anchor generation".into());
            }
            if max_seq >= self.next_commit_sequence {
                return Err("next_commit_sequence does not exceed anchors".into());
            }
        } else if self.anchor_generation != 0 {
            return Err("anchor_generation set with no anchors".into());
        }
        if self.in_flight.len() > 64 {
            return Err("unbounded in_flight references".into());
        }
        Ok(())
    }

    fn anchor_for(&self, scope: &str) -> Option<&AnchorRecord> {
        self.anchors.iter().find(|a| a.scope == scope)
    }
}

/// Canonical binary payload encoding (documented FIXED field order):
///
/// ```text
/// put("FBRETENTION1")                    magic
/// u32-LE version
/// put(root_id) put(recovery_domain)
/// u64-LE next_commit_sequence, anchor_generation
/// u64-LE anchor count
///   per anchor: put(scope) put(snapshot_id) put(envelope_sha256)
///               u64-LE commit_sequence, generation
///               put(verified_at rfc3339) canonical_summary_bytes(coverage)
/// u64-LE in_flight count, then put(id) each
/// ```
///
/// Any field-order/content change changes the bytes and fails the tag.
fn encode_payload(state: &RetentionState) -> Vec<u8> {
    fn put(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    fn put_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    fn put_u64(buf: &mut Vec<u8>, v: u64) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    let mut buf = Vec::new();
    put(&mut buf, PAYLOAD_MAGIC);
    put_u32(&mut buf, state.version);
    put(&mut buf, state.root_id.as_bytes());
    put(&mut buf, state.recovery_domain.as_bytes());
    put_u64(&mut buf, state.next_commit_sequence);
    put_u64(&mut buf, state.anchor_generation);
    put_u64(&mut buf, state.anchors.len() as u64);
    for a in &state.anchors {
        put(&mut buf, a.scope.as_bytes());
        put(&mut buf, a.snapshot_id.as_bytes());
        put(&mut buf, a.envelope_sha256.as_bytes());
        put_u64(&mut buf, a.commit_sequence);
        put_u64(&mut buf, a.generation);
        put(
            &mut buf,
            a.verified_at
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
                .as_bytes(),
        );
        buf.extend_from_slice(&coverage::canonical_summary_bytes(&a.coverage));
    }
    put_u64(&mut buf, state.in_flight.len() as u64);
    for id in &state.in_flight {
        put(&mut buf, id.as_bytes());
    }
    buf
}

/// Strict decode of the canonical payload bytes (rejects trailing bytes,
/// bad magic, unknown wire values, malformed summaries).
fn decode_payload(bytes: &[u8]) -> Result<RetentionState, String> {
    fn take<'a>(bytes: &mut &'a [u8], what: &str) -> Result<&'a [u8], String> {
        if bytes.len() < 8 {
            return Err(format!("truncated {what} length"));
        }
        let len = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize;
        if len > bytes.len() - 8 {
            return Err(format!("truncated {what} body"));
        }
        let (head, rest) = bytes.split_at(8 + len);
        *bytes = rest;
        Ok(&head[8..])
    }
    /// Read a RAW fixed-width little-endian u32 (no length prefix).
    fn take_u32(bytes: &mut &[u8], what: &str) -> Result<u32, String> {
        if bytes.len() < 4 {
            return Err(format!("truncated {what}"));
        }
        let (head, rest) = bytes.split_at(4);
        *bytes = rest;
        Ok(u32::from_le_bytes(head.try_into().expect("4 bytes")))
    }
    /// Read a RAW fixed-width little-endian u64 (no length prefix).
    fn take_u64(bytes: &mut &[u8], what: &str) -> Result<u64, String> {
        if bytes.len() < 8 {
            return Err(format!("truncated {what}"));
        }
        let (head, rest) = bytes.split_at(8);
        *bytes = rest;
        Ok(u64::from_le_bytes(head.try_into().expect("8 bytes")))
    }
    fn text(bytes: &mut &[u8], what: &str) -> Result<String, String> {
        let b = take(bytes, what)?;
        std::str::from_utf8(b)
            .map(|s| s.to_string())
            .map_err(|_| format!("non-utf8 {what}"))
    }
    let mut cur = bytes;
    let magic = text(&mut cur, "magic")?;
    if magic.as_bytes() != PAYLOAD_MAGIC {
        return Err("bad payload magic".into());
    }
    let version = take_u32(&mut cur, "version")?;
    let root_id = text(&mut cur, "root_id")?;
    let recovery_domain = text(&mut cur, "recovery_domain")?;
    let next_commit_sequence = take_u64(&mut cur, "next_commit_sequence")?;
    let anchor_generation = take_u64(&mut cur, "anchor_generation")?;
    let anchor_count = take_u64(&mut cur, "anchor count")? as usize;
    if anchor_count > 2 {
        return Err("impossible anchor count".into());
    }
    let mut anchors = Vec::with_capacity(anchor_count);
    for _ in 0..anchor_count {
        let scope = text(&mut cur, "anchor scope")?;
        let snapshot_id = text(&mut cur, "anchor snapshot_id")?;
        let envelope_sha256 = text(&mut cur, "anchor envelope digest")?;
        let commit_sequence = take_u64(&mut cur, "anchor commit_sequence")?;
        let generation = take_u64(&mut cur, "anchor generation")?;
        let verified_raw = text(&mut cur, "anchor verified_at")?;
        let verified_at = DateTime::parse_from_rfc3339(&verified_raw)
            .map_err(|_| "malformed anchor verified_at".to_string())?
            .with_timezone(&Utc);
        // canonical_summary_bytes: put(scope) + nine u64-LE
        let cov_scope = text(&mut cur, "coverage scope")?;
        let mut nums = [0u64; 9];
        for n in nums.iter_mut() {
            *n = take_u64(&mut cur, "coverage count")?;
        }
        let coverage = CoverageSummary {
            scope: cov_scope,
            required: nums[0],
            captured: nums[1],
            excluded_remote: nums[2],
            pending: nums[3],
            missing_required: nums[4],
            unknown: nums[5],
            audio_free: nums[6],
            pending_reservations: nums[7],
            recording_count: nums[8],
        };
        anchors.push(AnchorRecord {
            scope,
            snapshot_id,
            envelope_sha256,
            commit_sequence,
            generation,
            verified_at,
            coverage,
        });
    }
    let in_flight_count = take_u64(&mut cur, "in_flight count")? as usize;
    if in_flight_count > 64 {
        return Err("unbounded in_flight references".into());
    }
    let mut in_flight = Vec::with_capacity(in_flight_count);
    for _ in 0..in_flight_count {
        in_flight.push(text(&mut cur, "in_flight ref")?);
    }
    if !cur.is_empty() {
        return Err("trailing bytes after payload".into());
    }
    let state = RetentionState {
        version,
        root_id,
        recovery_domain,
        next_commit_sequence,
        anchor_generation,
        anchors,
        in_flight,
    };
    state.validate()?;
    Ok(state)
}

/// Outer JSON file shape: `{payload: <hex of canonical bytes>, tag}`.
#[derive(Serialize, Deserialize)]
struct StateFile {
    payload: String,
    tag: String,
}

/// What a read of one recovery root found.
#[derive(Debug)]
pub enum AnchorState {
    /// Managed root with authenticated, structurally valid state.
    Managed(RetentionState),
    /// No marker and no state — a genuine legacy/fresh root. Bootstrap
    /// is allowed; legacy histories are retained until a fully qualified
    /// recovery point honestly supersedes them.
    UnmanagedRoot,
    /// Pruning/GC/promotion disabled (conservative). The reason is
    /// human-readable, PHI-free.
    Refused(String),
}

impl AnchorState {
    pub fn is_refused(&self) -> bool {
        matches!(self, AnchorState::Refused(_))
    }
}

/// Read + authenticate the anchor state of one recovery root. Read-only
/// (no guard required); every destructive path MUST hold the store guard
/// and treat `Refused` as a hard stop.
pub fn read_anchor_state(root: &Path, wrapping_key: &[u8; 32]) -> AnchorState {
    let canonical = match root.canonicalize() {
        Ok(c) => c,
        Err(_) => return AnchorState::UnmanagedRoot, // root absent: nothing managed
    };
    let state_path = canonical.join(STATE_FILE);
    let marker_path = canonical.join(MANAGED_MARKER);
    let state_exists = state_path.is_file();
    let marker_exists = marker_path.is_file();
    match (state_exists, marker_exists) {
        (false, false) => AnchorState::UnmanagedRoot,
        (false, true) => AnchorState::Refused(
            "managed marker present without state file — refusing all pruning".into(),
        ),
        (true, false) => {
            // Interrupted bootstrap? Only a PRISTINE zero-anchor state can
            // be bootstrap residue (crash between the state write and the
            // marker write); anything with history is a real anomaly and
            // refuses. Never mistaken for a fresh empty store.
            match parse_state_file(&state_path, wrapping_key) {
                Ok(st) if st.anchors.is_empty() && st.next_commit_sequence == 1 => {
                    AnchorState::UnmanagedRoot // bootstrap may complete
                }
                Ok(_) => AnchorState::Refused(
                    "state file present without the managed marker — refusing all \
                     pruning (possible tampering or interrupted write)"
                        .into(),
                ),
                Err(e) => AnchorState::Refused(format!(
                    "unreadable/inauthentic state without marker: {e}"
                )),
            }
        }
        (true, true) => match parse_state_file(&state_path, wrapping_key) {
            Ok(st) => AnchorState::Managed(st),
            Err(e) => AnchorState::Refused(format!("retention state refused: {e}")),
        },
    }
}

fn parse_state_file(path: &Path, wrapping_key: &[u8; 32]) -> Result<RetentionState, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read: {e}"))?;
    let file: StateFile = serde_json::from_slice(&bytes).map_err(|e| format!("json: {e}"))?;
    let payload = hex::decode(&file.payload).map_err(|_| "payload hex".to_string())?;
    let expected = state_tag(wrapping_key, &payload);
    // Constant-time-ish compare via hmac crate is overkill for hex digests;
    // compare bytes directly.
    if !expected.eq_ignore_ascii_case(&file.tag) {
        return Err("state authentication failed (HMAC mismatch)".into());
    }
    decode_payload(&payload)
}

/// Durable state write: restrictive mode from creation, flush + fsync,
/// atomic same-directory replace, containing-directory durability, then
/// exact read-back revalidation. Returns Err when any step fails — the
/// caller must not allow prune on a failed/ambiguous write, and an
/// ambiguous post-rename success is reconciled by this exact readback
/// (never by rolling back over new work).
fn write_state_durably(
    canonical_root: &Path,
    state: &RetentionState,
    wrapping_key: &[u8; 32],
) -> RetentionResult<()> {
    let payload = encode_payload(state);
    let file = StateFile {
        payload: hex::encode(&payload),
        tag: state_tag(wrapping_key, &payload),
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|e| RetentionError::State(format!("serialize: {e}")))?;
    let final_path = canonical_root.join(STATE_FILE);
    let tmp = canonical_root.join(format!(
        "{STATE_FILE}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let prep = (|| -> RetentionResult<()> {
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
            sync_file(&out)?;
        }
        // Platform-correct directory durability for the temp creation, then
        // the atomic same-dir replace, then again for the rename.
        sync_dir(canonical_root)?;
        std::fs::rename(&tmp, &final_path)?;
        Ok(())
    })();
    if let Err(e) = prep {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(canonical_root)?;
    // Exact read-back: reconcile the post-rename state before reporting.
    let reread = parse_state_file(&final_path, wrapping_key)
        .map_err(|e| RetentionError::State(format!("read-back: {e}")))?;
    if reread != *state {
        return Err(RetentionError::State(
            "read-back mismatch after durable replace".into(),
        ));
    }
    Ok(())
}

fn write_marker_durably(canonical_root: &Path) -> RetentionResult<()> {
    let marker = canonical_root.join(MANAGED_MARKER);
    if marker.exists() {
        return Ok(());
    }
    let tmp = canonical_root.join(format!(
        "{MANAGED_MARKER}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let prep = (|| -> RetentionResult<()> {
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
            out.write_all(STATE_FILE.as_bytes())?;
            out.flush()?;
            sync_file(&out)?;
        }
        std::fs::rename(&tmp, &marker)?;
        Ok(())
    })();
    if let Err(e) = prep {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(canonical_root)?;
    Ok(())
}

#[cfg(unix)]
fn is_sync_unsupported(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    matches!(
        err.raw_os_error(),
        Some(code)
            if code == libc::ENOTSUP
                || code == libc::EOPNOTSUPP
                || code == libc::EINVAL
                || code == libc::ENOTTY
    )
}

#[cfg(any(target_vendor = "apple", test))]
#[cfg(unix)]
fn posix_fsync(f: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    loop {
        // SAFETY: `f` owns a valid open file descriptor for the duration of this call.
        let rc = unsafe { libc::fsync(f.as_raw_fd()) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(any(target_vendor = "apple", test))]
#[cfg(unix)]
fn sync_file_with<F1, F2>(try_sync_all: F1, try_posix_fsync: F2) -> std::io::Result<()>
where
    F1: FnOnce() -> std::io::Result<()>,
    F2: FnOnce() -> std::io::Result<()>,
{
    match try_sync_all() {
        Ok(()) => Ok(()),
        Err(err) if is_sync_unsupported(&err) => try_posix_fsync(),
        Err(err) => Err(err),
    }
}

/// Flush file data + metadata to durable storage. On Apple platforms,
/// `File::sync_all` uses `fcntl(F_FULLFSYNC)`, which returns `ENOTSUP`
/// (os error 45) on some non-APFS filesystems (e.g. SMB, exFAT, FAT32,
/// WebDAV); fall back to POSIX `fsync(2)` rather than failing, while still
/// propagating any `fsync` error.
pub(crate) fn sync_file(f: &std::fs::File) -> std::io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        sync_file_with(|| f.sync_all(), || posix_fsync(f))
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        f.sync_all()
    }
}

#[cfg(unix)]
fn sync_dir_with<F1, F2>(try_sync_all: F1, try_posix_fsync: Option<F2>) -> std::io::Result<()>
where
    F1: FnOnce() -> std::io::Result<()>,
    F2: FnOnce() -> std::io::Result<()>,
{
    match try_sync_all() {
        Ok(()) => Ok(()),
        Err(err) if is_sync_unsupported(&err) => {
            if let Some(fallback) = try_posix_fsync {
                match fallback() {
                    Ok(()) => return Ok(()),
                    Err(fsync_err) if is_sync_unsupported(&fsync_err) => {
                        tracing::debug!(
                            code = ?fsync_err.raw_os_error(),
                            "directory fsync unsupported on backup store filesystem; \
                             relying on file-level syncs"
                        );
                        return Ok(());
                    }
                    Err(fsync_err) => return Err(fsync_err),
                }
            }
            tracing::debug!(
                code = ?err.raw_os_error(),
                "directory fsync unsupported on backup store filesystem; \
                 relying on file-level syncs"
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let f = std::fs::File::open(dir)?;
        #[cfg(target_vendor = "apple")]
        {
            // On macOS, `File::sync_all` invokes `fcntl(F_FULLFSYNC)`,
            // which returns `ENOTSUP` (os error 45) on directory fds over
            // `smbfs` and some external/network mounts where POSIX
            // `fsync(2)` succeeds (or where directory fsync is unsupported
            // altogether, like exFAT/FAT32/WebDAV).
            sync_dir_with(|| f.sync_all(), Some(|| posix_fsync(&f)))?;
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            sync_dir_with(|| f.sync_all(), None::<fn() -> std::io::Result<()>>)?;
        }
    }
    #[cfg(not(unix))]
    {
        // Windows/other: no portable directory fsync. Documented refusal
        // would strand valid stores on the primary supported platform;
        // file-level syncs above are the safe equivalent available here.
        let _ = dir;
    }
    Ok(())
}

/// Pre-commit check under the store guard: a root whose managed state
/// exists but does not AUTHENTICATE under this wrapping key (foreign
/// recovery domain, corrupt state, marker without state) refuses the
/// commit up front — a foreign-domain run must never publish into (or
/// later prune) a root it cannot own. A genuinely unmanaged root passes
/// (it may bootstrap).
pub fn precheck_domain(guard: &StoreGuard, wrapping_key: &[u8; 32]) -> RetentionResult<()> {
    guard.revalidate()?;
    match read_anchor_state(guard.canonical_root(), wrapping_key) {
        AnchorState::Managed(_) | AnchorState::UnmanagedRoot => Ok(()),
        AnchorState::Refused(reason) => Err(RetentionError::Refused(format!(
            "recovery root state refused ({reason}) — this wrapping key cannot own the \
             store; refusing to commit"
        ))),
    }
}

/// Ensure the root is managed, bootstrapping fresh state when genuinely
/// unmanaged. MUST be called under the store guard. A REFUSED root is
/// never bootstrapped out of its refusal.
fn ensure_managed(guard: &StoreGuard, wrapping_key: &[u8; 32]) -> RetentionResult<RetentionState> {
    match read_anchor_state(guard.canonical_root(), wrapping_key) {
        AnchorState::Managed(st) => Ok(st),
        AnchorState::UnmanagedRoot => {
            let fresh = RetentionState::fresh(wrapping_key);
            // State first (durable + read-back), THEN the marker: a crash
            // between the two leaves pristine-state-without-marker, which
            // read_anchor_state treats as bootstrap-completable, never as
            // a fresh empty store with history.
            write_state_durably(guard.canonical_root(), &fresh, wrapping_key)?;
            write_marker_durably(guard.canonical_root())?;
            guard.revalidate()?;
            Ok(fresh)
        }
        AnchorState::Refused(reason) => Err(RetentionError::Refused(reason)),
    }
}

// ── envelope binding ─────────────────────────────────────────────────────

/// One verified stored payload/CAS reference (hash + STORED length).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EnvelopeRef {
    pub hash: String,
    pub len: u64,
}

/// Envelope digest recipe (versioned length-prefix encoding):
///
/// ```text
/// put("FBENVELOPE1") put(layout wire) put(receipt bytes)
/// put(encrypted-manifest bytes)
/// u64-LE ref count; per ref (sorted unique by hash): put(hash) u64-LE len
/// ```
///
/// Hash/auth validation alone is not qualification — the exhaustive drill
/// must pass immediately before promotion; this digest then binds the
/// anchor to the exact drilled bytes.
pub fn envelope_digest(
    layout: StoreLayout,
    receipt_bytes: &[u8],
    manifest_bytes: &[u8],
    refs: &[EnvelopeRef],
) -> BackupResult<String> {
    let mut sorted: Vec<&EnvelopeRef> = refs.iter().collect();
    sorted.sort_by(|a, b| a.hash.cmp(&b.hash));
    for pair in sorted.windows(2) {
        if pair[0].hash == pair[1].hash {
            return Err(crate::BackupError::Format(
                "duplicate payload ref in envelope".into(),
            ));
        }
    }
    fn put(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    let mut buf = Vec::new();
    buf.extend_from_slice(ENVELOPE_MAGIC);
    put(&mut buf, layout.as_wire().as_bytes());
    put(&mut buf, receipt_bytes);
    put(&mut buf, manifest_bytes);
    buf.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
    for r in sorted {
        put(&mut buf, r.hash.as_bytes());
        buf.extend_from_slice(&r.len.to_le_bytes());
    }
    Ok(hex::encode(Sha256::digest(&buf)))
}

fn decrypt_manifest_bytes(
    manifest_bytes: &[u8],
    wrapping_key: &[u8; 32],
) -> BackupResult<SnapshotManifest> {
    let aes_key = crate::keys::snapshot_aes_key(wrapping_key);
    let plain = medical_security::file_crypto::decrypt_bytes_with_key(&aes_key, manifest_bytes)
        .map_err(|e| crate::BackupError::Verification(format!("manifest decrypt failed: {e}")))?;
    serde_json::from_slice(&plain)
        .map_err(|e| crate::BackupError::Format(format!("manifest parse: {e}")))
}

/// Read the EXACT stored envelope of one snapshot in a root and compute
/// its digest. LOCAL reads self-contained `payload/` files; FOLDER reads
/// the shared CAS blobs. A missing blob/payload file is an error, never a
/// skipped ref.
pub fn stored_envelope_digest(
    root: &Path,
    layout: StoreLayout,
    snapshot_id: &str,
    wrapping_key: &[u8; 32],
) -> BackupResult<(String, SnapshotReceipt)> {
    let snap_dir = root.join(snapshot_id);
    let receipt_bytes = std::fs::read(snap_dir.join(snapshot::RECEIPT_FILE))?;
    let receipt: SnapshotReceipt = serde_json::from_slice(&receipt_bytes)?;
    if receipt.snapshot_id != snapshot_id {
        return Err(crate::BackupError::Verification(
            "receipt snapshot id mismatch at stored location".into(),
        ));
    }
    let manifest_bytes = std::fs::read(snap_dir.join(snapshot::MANIFEST_FILE))?;
    let manifest = decrypt_manifest_bytes(&manifest_bytes, wrapping_key)?;
    let mut refs: Vec<EnvelopeRef> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in &manifest.entries {
        if !seen.insert(entry.sha256.clone()) {
            continue;
        }
        let stored_path = match layout {
            StoreLayout::Local => snap_dir
                .join(snapshot::PAYLOAD_DIR)
                .join(&entry.opaque_name),
            StoreLayout::Folder => folder_blob_path(root, &entry.sha256)?,
        };
        let len = stored_path
            .metadata()
            .map_err(|_| {
                crate::BackupError::Verification(format!(
                    "stored envelope incomplete: missing payload for blob {}",
                    &entry.sha256[..8.min(entry.sha256.len())]
                ))
            })?
            .len();
        refs.push(EnvelopeRef {
            hash: entry.sha256.clone(),
            len,
        });
    }
    let digest = envelope_digest(layout, &receipt_bytes, &manifest_bytes, &refs)?;
    Ok((digest, receipt))
}

/// CAS blob path (agent layout parity). `agent::blob_path` is crate-vis,
/// so this module re-derives the same two-level layout.
fn folder_blob_path(root: &Path, hash: &str) -> BackupResult<PathBuf> {
    if hash.len() < 2 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(crate::BackupError::Format(
            "manifest references a malformed blob hash".into(),
        ));
    }
    Ok(root
        .join(crate::agent::BLOBS_DIR)
        .join(&hash[..2])
        .join(hash))
}

// ── promotion ────────────────────────────────────────────────────────────

/// Facts of a durable verified recovery point (returned by promotion and
/// consumed by the persisted status).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionFacts {
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub generation: u64,
    pub verified_at: DateTime<Utc>,
    pub scope: String,
    pub coverage: CoverageSummary,
    pub root_id: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PromoteOutcome {
    Promoted(PromotionFacts),
    /// Retry of the exact already-promoted envelope — idempotent, state
    /// unchanged.
    Idempotent(PromotionFacts),
}

impl PromoteOutcome {
    pub fn facts(&self) -> &PromotionFacts {
        match self {
            PromoteOutcome::Promoted(f) | PromoteOutcome::Idempotent(f) => f,
        }
    }
}

/// Inputs to [`promote_anchor`]. The snapshot must ALREADY be committed at
/// its stored location and have JUST passed the exhaustive stored-point
/// drill (source drill alone is insufficient — local points drill the
/// COMMITTED location, folder points drill the exact reassembled copy).
pub struct PromoteArgs<'a> {
    pub layout: StoreLayout,
    pub snapshot_id: &'a str,
    /// Scope claimed by the verified run.
    pub scope: BackupScope,
    /// The run's public coverage summary (must qualify for `scope`).
    pub coverage: CoverageSummary,
    pub wrapping_key: &'a [u8; 32],
}

/// Durably promote a verified recovery point under the store guard.
///
/// - binds the anchor to the exact stored envelope (recomputed here from
///   stored bytes — never a client-supplied digest);
/// - root assigns the monotonic commit sequence (not receipt created_at
///   ranking) and a checked-monotonic generation;
/// - expected-generation compare refuses stale/regressive promotion;
///   retry of the exact already-promoted envelope is idempotent; a
///   conflicting same-id/different-envelope refuses;
/// - DEVICE never evicts a LIBRARY anchor (separate slots, both kept);
/// - a wrong recovery domain refuses (never adopts/erases another
///   domain);
/// - DB_ONLY/incomplete/legacy scopes never anchor.
pub fn promote_anchor(guard: &StoreGuard, args: &PromoteArgs) -> RetentionResult<PromoteOutcome> {
    guard.revalidate()?;
    let scope_wire = args.scope.as_wire();
    if args.scope == BackupScope::DbOnly {
        return Err(RetentionError::Refused(
            "DB_ONLY snapshots are LIMITED and never anchor-promoting".into(),
        ));
    }
    if !args.coverage.qualifies() || args.coverage.scope != scope_wire {
        return Err(RetentionError::Refused(format!(
            "coverage does not qualify for scope {scope_wire}"
        )));
    }
    let mut state = ensure_managed(guard, args.wrapping_key)?;
    if state.recovery_domain != recovery_domain(args.wrapping_key) {
        return Err(RetentionError::Refused(
            "recovery root belongs to a different wrapping-key recovery domain — \
             refusing promotion (old domain retained)"
                .into(),
        ));
    }
    // Bind to the exact stored envelope.
    let (envelope, _receipt) = crate::retention::stored_envelope_digest(
        guard.canonical_root(),
        args.layout,
        args.snapshot_id,
        args.wrapping_key,
    )
    .map_err(|e| RetentionError::State(format!("stored envelope: {e}")))?;

    if let Some(existing) = state.anchor_for(scope_wire)
        && existing.snapshot_id == args.snapshot_id
    {
        if existing.envelope_sha256 == envelope {
            return Ok(PromoteOutcome::Idempotent(PromotionFacts {
                snapshot_id: existing.snapshot_id.clone(),
                envelope_sha256: existing.envelope_sha256.clone(),
                commit_sequence: existing.commit_sequence,
                generation: existing.generation,
                verified_at: existing.verified_at,
                scope: existing.scope.clone(),
                coverage: existing.coverage.clone(),
                root_id: state.root_id.clone(),
            }));
        }
        return Err(RetentionError::Refused(
            "same snapshot id already anchored with a DIFFERENT envelope — refusing".into(),
        ));
    }
    // Different snapshot: expected-generation compare — the new
    // generation must exceed the state's current anchor generation.
    // (A stale writer replaying old state computes a generation that
    // does not and refuses.)
    let new_generation = state
        .anchor_generation
        .checked_add(1)
        .ok_or_else(|| RetentionError::Refused("anchor generation overflow".into()))?;
    let commit_sequence = state
        .next_commit_sequence
        .checked_add(0)
        .ok_or_else(|| RetentionError::Refused("commit sequence overflow".into()))?;
    let facts = PromotionFacts {
        snapshot_id: args.snapshot_id.to_string(),
        envelope_sha256: envelope,
        commit_sequence,
        generation: new_generation,
        verified_at: Utc::now(),
        scope: scope_wire.to_string(),
        coverage: args.coverage.clone(),
        root_id: state.root_id.clone(),
    };
    // Replace this scope's slot; every OTHER anchor stays (DEVICE cannot
    // overwrite LIBRARY and vice versa).
    state.anchors.retain(|a| a.scope != scope_wire);
    state.anchors.push(AnchorRecord {
        scope: facts.scope.clone(),
        snapshot_id: facts.snapshot_id.clone(),
        envelope_sha256: facts.envelope_sha256.clone(),
        commit_sequence: facts.commit_sequence,
        generation: facts.generation,
        verified_at: facts.verified_at,
        coverage: facts.coverage.clone(),
    });
    state.anchor_generation = new_generation;
    state.next_commit_sequence = commit_sequence
        .checked_add(1)
        .ok_or_else(|| RetentionError::Refused("commit sequence overflow".into()))?;
    state.validate().map_err(RetentionError::State)?;
    write_state_durably(guard.canonical_root(), &state, args.wrapping_key)?;
    Ok(PromoteOutcome::Promoted(facts))
}

// ── inspection (status path) ─────────────────────────────────────────────

/// Read-only anchor view for status/UI. Reads actual authenticated state
/// and revalidates the exact small stored envelope identity (receipt +
/// encrypted manifest bytes + stored blob lengths — no full-library
/// drill, no payload re-hash) for the CURRENT destination/root. A copied
/// status file or hardcoded bool cannot certify another/unavailable/
/// corrupt root.
#[derive(Debug)]
pub struct AnchorView {
    pub retention_qualified: bool,
    pub facts: Option<PromotionFacts>,
    pub reason: Option<String>,
}

pub fn inspect_anchor(root: &Path, layout: StoreLayout, wrapping_key: &[u8; 32]) -> AnchorView {
    match read_anchor_state(root, wrapping_key) {
        AnchorState::Refused(reason) => AnchorView {
            retention_qualified: false,
            facts: None,
            reason: Some(reason),
        },
        AnchorState::UnmanagedRoot => AnchorView {
            retention_qualified: false,
            facts: None,
            reason: Some("recovery history not yet anchor-managed".into()),
        },
        AnchorState::Managed(state) => {
            // The CURRENT point for this root is the highest-generation
            // anchor.
            let best = state.anchors.iter().max_by_key(|a| a.generation).cloned();
            let Some(best) = best else {
                return AnchorView {
                    retention_qualified: false,
                    facts: None,
                    reason: Some("managed root has no verified anchor yet".into()),
                };
            };
            // Exact stored-envelope revalidation (cheap, no drill).
            match stored_envelope_digest(root, layout, &best.snapshot_id, wrapping_key) {
                Ok((digest, _)) if digest == best.envelope_sha256 => AnchorView {
                    retention_qualified: true,
                    facts: Some(PromotionFacts {
                        snapshot_id: best.snapshot_id,
                        envelope_sha256: best.envelope_sha256,
                        commit_sequence: best.commit_sequence,
                        generation: best.generation,
                        verified_at: best.verified_at,
                        scope: best.scope,
                        coverage: best.coverage,
                        root_id: state.root_id,
                    }),
                    reason: None,
                },
                Ok(_) => AnchorView {
                    retention_qualified: false,
                    facts: None,
                    reason: Some(
                        "stored recovery point does not match its anchored envelope".into(),
                    ),
                },
                Err(e) => AnchorView {
                    retention_qualified: false,
                    facts: None,
                    reason: Some(format!("anchor envelope unavailable: {e}")),
                },
            }
        }
    }
}

// ── qualified retention (prune/GC) ───────────────────────────────────────

/// Managed retention over a folder store. MUST hold the store guard.
/// Only eligible committed snapshots beyond `keep` are pruned (newest by
/// receipt created_at; anchors ALWAYS survive regardless of KEEP_N or
/// forged created_at — an unqualified point can never displace them).
/// Blob GC refuses WHOLLY when any surviving snapshot's reference index
/// is missing/malformed. Dead staging is swept by lock liveness.
pub fn prune_folder_under_guard(
    guard: &StoreGuard,
    wrapping_key: &[u8; 32],
    keep: usize,
) -> RetentionResult<Vec<String>> {
    guard.revalidate()?;
    let root = guard.canonical_root();
    // Stage05 B2a: a REMOTE-managed root (agent qualification protocol)
    // refuses — local folder retention cannot authenticate remote anchor
    // state and must never try a wrong-state fallback.
    if root
        .join(crate::remote_retention::REMOTE_MANAGED_MARKER)
        .is_file()
    {
        return Err(RetentionError::Refused(
            "folder store is REMOTE-managed by the v1 qualification protocol — local folder \
             retention refuses (use the agent admin retention route)"
                .into(),
        ));
    }
    match read_anchor_state(root, wrapping_key) {
        AnchorState::Refused(reason) => Err(RetentionError::Refused(reason)),
        AnchorState::UnmanagedRoot => {
            // Legacy/unmanaged root: OLD semantics (still under the
            // guard). Legacy histories are retained until a fully
            // qualified recovery point honestly supersedes them — pruning
            // here can only follow the historical keep-N rule on an
            // entirely legacy store.
            let pruned = legacy_folder_prune(root, keep)?;
            let _ = crate::store::gc_folder_blobs(root);
            sweep_commit_temps(root);
            let _staging = sweep_dead_staging(root);
            Ok(pruned)
        }
        AnchorState::Managed(state) => {
            if state.anchors.is_empty() {
                return Err(RetentionError::Refused(
                    "managed folder store has no verified recovery anchors — refusing to prune"
                        .into(),
                ));
            }
            // Reference integrity gate BEFORE any snapshot or blob deletion:
            // every committed snapshot directory must have a well-formed,
            // non-empty blob index.
            for entry in std::fs::read_dir(root)? {
                let dir = entry?.path();
                if !dir.is_dir() {
                    continue;
                }
                let name = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if name.starts_with('.') || name.eq_ignore_ascii_case(crate::agent::BLOBS_DIR) {
                    continue;
                }
                if !dir.join(crate::agent::COMMITTED_MARKER).exists() {
                    continue;
                }
                let idx = dir.join(crate::agent::BLOBS_IDX_FILE);
                let ok = std::fs::read(&idx)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
                    .is_some_and(|v| !v.is_empty());
                if !ok {
                    return Err(RetentionError::Refused(format!(
                        "surviving snapshot has a missing/malformed blob index — \
                         refusing GC wholly ({})",
                        redact(&dir)
                    )));
                }
            }
            let mut committed = crate::store::list_folder_snapshot_entries(root)
                .map_err(|e| RetentionError::State(format!("list store: {e}")))?;
            // Anchor ids always survive.
            let anchor_ids: std::collections::HashSet<String> = state
                .anchors
                .iter()
                .map(|a| a.snapshot_id.clone())
                .collect();
            // Every anchored snapshot MUST exist and be committed —
            // a missing anchor point disables destructive ops wholly.
            for id in &anchor_ids {
                if !committed.iter().any(|(_, r)| &r.snapshot_id == id) {
                    return Err(RetentionError::Refused(format!(
                        "anchored snapshot {id} missing from the store — refusing to prune"
                    )));
                }
            }
            let mut pruned = Vec::new();
            if committed.len() > keep.max(1) {
                committed.sort_by(|(_, a), (_, b)| {
                    b.created_at
                        .cmp(&a.created_at)
                        .then_with(|| b.snapshot_id.cmp(&a.snapshot_id))
                });
                // Newest-first budgeting: anchors CONSUME the keep budget
                // but are never prunable (an unqualified point with a
                // forged newer created_at can never displace them).
                let keep = keep.max(1);
                let mut budget_used = 0usize;
                for (dir, r) in &committed {
                    if anchor_ids.contains(&r.snapshot_id) {
                        budget_used += 1;
                        continue;
                    }
                    if budget_used < keep {
                        budget_used += 1;
                        continue;
                    }
                    // Delete the actual enumerated directory PathBuf (never root.join(&r.snapshot_id)).
                    if crate::agent::unfreeze_and_remove(dir).is_ok() {
                        pruned.push(r.snapshot_id.clone());
                    }
                }
            }
            let _removed = crate::store::gc_folder_blobs(root);
            sweep_commit_temps(root);
            let _staging = sweep_dead_staging(root);
            Ok(pruned)
        }
    }
}

/// Historical keep-N folder prune (unmanaged legacy roots only).
fn legacy_folder_prune(root: &Path, keep: usize) -> RetentionResult<Vec<String>> {
    let mut committed = crate::store::list_folder_snapshot_entries(root)
        .map_err(|e| RetentionError::State(format!("list store: {e}")))?;
    let keep = keep.max(1);
    let mut pruned = Vec::new();
    while committed.len() > keep {
        let (dir, victim) = committed.pop().expect("len > keep"); // list is newest-first; pop = oldest
        if crate::agent::unfreeze_and_remove(&dir).is_ok() {
            pruned.push(victim.snapshot_id);
        }
    }
    Ok(pruned)
}

/// Managed retention over the LOCAL backups dir. MUST hold the guard.
pub fn prune_local_under_guard(
    guard: &StoreGuard,
    wrapping_key: &[u8; 32],
    keep: usize,
) -> RetentionResult<Vec<String>> {
    guard.revalidate()?;
    let root = guard.canonical_root();
    match read_anchor_state(root, wrapping_key) {
        AnchorState::Refused(reason) => Err(RetentionError::Refused(reason)),
        AnchorState::UnmanagedRoot => {
            // Entirely legacy local store: historical semantics under guard.
            let pruned = legacy_local_prune(root, keep);
            let _staging = sweep_dead_staging(root);
            Ok(pruned)
        }
        AnchorState::Managed(state) => {
            if state.anchors.is_empty() {
                return Err(RetentionError::Refused(
                    "managed local store has no verified recovery anchors — refusing to prune"
                        .into(),
                ));
            }
            let mut dated: Vec<(chrono::DateTime<Utc>, PathBuf, String)> = Vec::new();
            for entry in std::fs::read_dir(root)? {
                let dir = entry?.path();
                if !dir.is_dir() {
                    continue;
                }
                let name = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if name.starts_with('.') || !crate::store::is_valid_snapshot_id(&name) {
                    continue; // hidden or invalid snapshot dir name — never eligible
                }
                let Ok(bytes) = std::fs::read(dir.join(snapshot::RECEIPT_FILE)) else {
                    continue; // never delete what can't be dated/validated
                };
                let Ok(receipt) = serde_json::from_slice::<SnapshotReceipt>(&bytes) else {
                    continue;
                };
                if receipt.snapshot_id != name {
                    continue;
                }
                dated.push((receipt.created_at, dir, receipt.snapshot_id));
            }
            let anchor_ids: std::collections::HashSet<String> = state
                .anchors
                .iter()
                .map(|a| a.snapshot_id.clone())
                .collect();
            for id in &anchor_ids {
                if !dated.iter().any(|(_, _, d)| d == id) {
                    return Err(RetentionError::Refused(format!(
                        "anchored local snapshot {id} missing — refusing to prune"
                    )));
                }
            }
            dated.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.2.cmp(&a.2)));
            // Newest-first budgeting: anchors CONSUME the keep budget but
            // are never prunable (they survive even beyond KEEP_N); an
            // unqualified/older point beyond the budget is pruned.
            let keep = keep.max(1);
            let mut budget_used = 0usize;
            let mut pruned = Vec::new();
            for (_, dir, id) in dated {
                if anchor_ids.contains(&id) {
                    budget_used += 1;
                    continue;
                }
                if budget_used < keep {
                    budget_used += 1;
                    continue;
                }
                if std::fs::remove_dir_all(&dir).is_ok() {
                    pruned.push(id);
                }
            }
            let _staging = sweep_dead_staging(root);
            Ok(pruned)
        }
    }
}

fn legacy_local_prune(root: &Path, keep: usize) -> Vec<String> {
    // Historical behavior (dirs without a parseable receipt are left
    // alone), but skipping hidden management files/dirs and mismatched IDs.
    let mut dated: Vec<(chrono::DateTime<Utc>, PathBuf, String)> = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with('.') || !crate::store::is_valid_snapshot_id(&name) {
            continue;
        }
        let Ok(bytes) = std::fs::read(dir.join(snapshot::RECEIPT_FILE)) else {
            continue;
        };
        let Ok(receipt) = serde_json::from_slice::<SnapshotReceipt>(&bytes) else {
            continue;
        };
        if receipt.snapshot_id != name {
            continue;
        }
        dated.push((receipt.created_at, dir, receipt.snapshot_id));
    }
    dated.sort_by_key(|a| std::cmp::Reverse(a.0));
    let keep = keep.max(1);
    dated
        .into_iter()
        .skip(keep)
        .filter_map(|(_, dir, id)| std::fs::remove_dir_all(&dir).is_ok().then_some(id))
        .collect()
}

/// Remove root-level `.tmp-<id>-*` commit temps aged past the GC grace
/// window (same rule as the agent; a live commit's temp is fresh).
fn sweep_commit_temps(root: &Path) {
    let grace_cutoff = std::time::SystemTime::now()
        .checked_sub(crate::agent::BLOB_GC_GRACE)
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        let dir = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(".tmp-") || !dir.is_dir() {
            continue;
        }
        let aged = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .is_some_and(|t| t < grace_cutoff);
        if aged {
            let _ = crate::agent::unfreeze_and_remove(&dir);
        }
    }
}

/// PHI-free path rendering for errors: keep only the final component.
fn redact(p: &Path) -> String {
    p.file_name()
        .map(|n| format!("…/{}", n.to_string_lossy()))
        .unwrap_or_else(|| "<redacted>".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::recordings::RecordingsRepo;

    /// Build one real v4 snapshot into `dest` and return its receipt.
    fn build_one(dest: &Path, salt: u8) -> (SnapshotReceipt, [u8; 32]) {
        let db_key = [salt; 32];
        let wrapping = [salt ^ 0x5A; 32];
        let db_path = dest.join("medical.db");
        {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            RecordingsRepo::insert(
                &conn,
                &Recording::new(format!("r{salt}.enc"), dest.join(format!("r{salt}.enc"))),
            )
            .unwrap();
        }
        let recordings = dest.join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        std::fs::write(
            recordings.join(format!("r{salt}.enc")),
            medical_security::file_crypto::encrypt_bytes_with_key(
                &wav_key,
                format!("RIFF retention {salt}").as_bytes(),
            )
            .unwrap(),
        )
        .unwrap();
        let lease = medical_db::ownership::try_acquire_shared(dest).expect("fixture lease");
        let receipt = snapshot::build_snapshot(
            &snapshot::BuildOptions {
                db_path,
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: dest.to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: snapshot::StagingMode::PrivateCopy,
                scope: crate::coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .unwrap();
        (receipt, wrapping)
    }

    fn device_summary(captured: u64) -> crate::coverage::CoverageSummary {
        crate::coverage::CoverageSummary {
            scope: crate::coverage::SCOPE_DEVICE.into(),
            required: captured,
            captured,
            excluded_remote: 0,
            pending: 0,
            missing_required: 0,
            unknown: 0,
            audio_free: 0,
            pending_reservations: 0,
            recording_count: captured,
        }
    }

    fn promote(guard: &StoreGuard, root: &Path, layout: StoreLayout, id: &str, key: &[u8; 32]) {
        let args = PromoteArgs {
            layout,
            snapshot_id: id,
            scope: BackupScope::Device,
            coverage: device_summary(1),
            wrapping_key: key,
        };
        // _root unused: guard already carries the canonical root.
        let _ = root;
        promote_anchor(guard, &args).expect("promotion");
    }

    // ── H4: durable state, corruption, refusal ──────────────────────────

    #[test]
    fn h4_state_roundtrip_and_tampered_tag_refuses() {
        let dest = tempfile::tempdir().unwrap();
        let (receipt, wrapping) = build_one(dest.path(), 0x11);
        let root = dest.path().to_path_buf();
        let guard = acquire_store_guard(&root).unwrap();
        promote(
            &guard,
            &root,
            StoreLayout::Local,
            &receipt.snapshot_id,
            &wrapping,
        );
        drop(guard);

        // Managed + authenticated on reopen.
        match read_anchor_state(&root, &wrapping) {
            AnchorState::Managed(st) => {
                assert_eq!(st.anchors.len(), 1);
                assert_eq!(st.anchors[0].snapshot_id, receipt.snapshot_id);
                assert_eq!(st.anchor_generation, 1);
                assert_eq!(st.next_commit_sequence, 2);
            }
            other => panic!("managed expected, got {other:?}"),
        }

        // Tamper one byte of the state file → conservative Refused, old
        // bytes preserved.
        let state_path = root.join(STATE_FILE);
        let original = std::fs::read(&state_path).unwrap();
        let mut tampered = original.clone();
        let idx = tampered.len() - 5;
        tampered[idx] ^= 0xFF;
        std::fs::write(&state_path, &tampered).unwrap();
        match read_anchor_state(&root, &wrapping) {
            AnchorState::Refused(reason) => {
                assert!(reason.contains("refused"), "{reason}");
            }
            other => panic!("refused expected, got {other:?}"),
        }
        // Prune under guard refuses wholly; nothing deleted.
        let guard = acquire_store_guard(&root).unwrap();
        assert!(prune_local_under_guard(&guard, &wrapping, 1).is_err());
        drop(guard);
        assert!(root.join(&receipt.snapshot_id).exists());

        // A wrong (foreign) key also cannot authenticate the state.
        std::fs::write(&state_path, &original).unwrap();
        assert!(matches!(
            read_anchor_state(&root, &[0x99u8; 32]),
            AnchorState::Refused(_)
        ));
    }

    #[test]
    fn h4_future_version_state_refuses_even_when_well_authenticated() {
        let dest = tempfile::tempdir().unwrap();
        let (receipt, wrapping) = build_one(dest.path(), 0x22);
        let root = dest.path().to_path_buf();
        let guard = acquire_store_guard(&root).unwrap();
        promote(
            &guard,
            &root,
            StoreLayout::Local,
            &receipt.snapshot_id,
            &wrapping,
        );
        drop(guard);

        // Craft a WELL-AUTHENTICATED future-version state (v2): decode of
        // the current payload, patch version, re-sign. Must still refuse.
        let state_path = root.join(STATE_FILE);
        let file_bytes = std::fs::read(&state_path).unwrap();
        let file: StateFile = serde_json::from_slice(&file_bytes).unwrap();
        let mut payload = hex::decode(&file.payload).unwrap();
        // magic is length-prefixed: 8-byte len + 12-byte magic + 4-byte
        // version — patch the 4 bytes at offset 20.
        let version_at = 8 + PAYLOAD_MAGIC.len();
        payload[version_at..version_at + 4].copy_from_slice(&2u32.to_le_bytes());
        let signed = StateFile {
            payload: hex::encode(&payload),
            tag: state_tag(&wrapping, &payload),
        };
        std::fs::write(&state_path, serde_json::to_vec(&signed).unwrap()).unwrap();
        match read_anchor_state(&root, &wrapping) {
            AnchorState::Refused(reason) => {
                assert!(reason.contains("version"), "{reason}");
            }
            other => panic!("future version must refuse, got {other:?}"),
        }
    }

    #[test]
    fn h4_marker_removed_with_history_refuses_and_pristine_bootstrap_resumes() {
        let dest = tempfile::tempdir().unwrap();
        let (receipt, wrapping) = build_one(dest.path(), 0x33);
        let root = dest.path().to_path_buf();
        let guard = acquire_store_guard(&root).unwrap();
        promote(
            &guard,
            &root,
            StoreLayout::Local,
            &receipt.snapshot_id,
            &wrapping,
        );
        drop(guard);
        // Remove ONLY the marker (state has history) → refused, never a
        // fresh empty store.
        std::fs::remove_file(root.join(MANAGED_MARKER)).unwrap();
        assert!(matches!(
            read_anchor_state(&root, &wrapping),
            AnchorState::Refused(_)
        ));

        // A PRISTINE zero-anchor state without marker is bootstrap
        // residue and may complete: simulate by removing anchors is
        // impossible without the key — write a fresh bootstrap state and
        // delete the marker again.
        let root2 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root2.path()).unwrap();
        let key2 = [0x44u8 ^ 0x5A; 32];
        let g2 = acquire_store_guard(root2.path()).unwrap();
        let st = RetentionState::fresh(&key2);
        write_state_durably(g2.canonical_root(), &st, &key2).unwrap();
        // (no marker yet)
        match read_anchor_state(root2.path(), &key2) {
            AnchorState::UnmanagedRoot => {}
            other => panic!("pristine bootstrap residue, got {other:?}"),
        }
        // Completing bootstrap under the guard works and promotes.
        let (receipt2, wrapping2) = build_one(root2.path(), 0x44);
        assert_eq!(wrapping2, key2);
        promote(
            &g2,
            root2.path(),
            StoreLayout::Local,
            &receipt2.snapshot_id,
            &key2,
        );
        drop(g2);
        assert!(root2.path().join(MANAGED_MARKER).is_file());
    }

    // The injected write failure relies on Unix directory mode bits.
    #[cfg(unix)]
    #[test]
    fn h4_write_failure_preserves_old_state_and_blocks_prune() {
        let dest = tempfile::tempdir().unwrap();
        let (receipt, wrapping) = build_one(dest.path(), 0x55);
        let root = dest.path().to_path_buf();
        {
            let guard = acquire_store_guard(&root).unwrap();
            promote(
                &guard,
                &root,
                StoreLayout::Local,
                &receipt.snapshot_id,
                &wrapping,
            );
        }
        let state_before = std::fs::read(root.join(STATE_FILE)).unwrap();

        // Second snapshot built in a SEPARATE dir and moved into the
        // local root (as a committed candidate), then make the root
        // read-only so the durable state write fails deterministically
        // (real IO fault at temp-create time).
        let built2 = tempfile::tempdir().unwrap();
        // Same salt ⇒ same wrapping key as the anchored point.
        let (receipt2, _) = build_one(built2.path(), 0x55);
        std::fs::rename(
            built2.path().join(&receipt2.snapshot_id),
            root.join(&receipt2.snapshot_id),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o500)).unwrap();
        let guard = acquire_store_guard(&root).unwrap();
        let args = PromoteArgs {
            layout: StoreLayout::Local,
            snapshot_id: &receipt2.snapshot_id,
            scope: BackupScope::Device,
            coverage: device_summary(1),
            wrapping_key: &wrapping,
        };
        let result = promote_anchor(&guard, &args);
        assert!(result.is_err(), "write must fail on a read-only root");
        drop(guard);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Old bytes preserved exactly; still authenticated.
        assert_eq!(std::fs::read(root.join(STATE_FILE)).unwrap(), state_before);
        assert!(matches!(
            read_anchor_state(&root, &wrapping),
            AnchorState::Managed(_)
        ));
    }

    // ── H5: identity, scope slots, idempotency, conflicts ───────────────

    #[test]
    fn h5_idempotent_retry_and_conflicting_envelope_refuses() {
        let dest = tempfile::tempdir().unwrap();
        let (receipt, wrapping) = build_one(dest.path(), 0x66);
        let root = dest.path().to_path_buf();
        let guard = acquire_store_guard(&root).unwrap();
        let args = PromoteArgs {
            layout: StoreLayout::Local,
            snapshot_id: &receipt.snapshot_id,
            scope: BackupScope::Device,
            coverage: device_summary(1),
            wrapping_key: &wrapping,
        };
        let first = promote_anchor(&guard, &args).unwrap();
        let second = promote_anchor(&guard, &args).unwrap();
        assert_eq!(
            first.facts(),
            second.facts(),
            "exact retry keeps the same facts"
        );
        assert!(
            matches!(second, PromoteOutcome::Idempotent(_)),
            "retry must be idempotent"
        );

        // Same id, DIFFERENT envelope (mutate the stored receipt bytes)
        // → refuse.
        let receipt_path = root.join(&receipt.snapshot_id).join(snapshot::RECEIPT_FILE);
        let original = std::fs::read(&receipt_path).unwrap();
        let mut mutated = original.clone();
        mutated[10] ^= 0x01;
        std::fs::write(&receipt_path, &mutated).unwrap();
        assert!(promote_anchor(&guard, &args).is_err());
        std::fs::write(&receipt_path, &original).unwrap();
    }

    #[test]
    fn h5_device_and_library_slots_coexist_and_db_only_refuses() {
        let dest = tempfile::tempdir().unwrap();
        let (receipt, wrapping) = build_one(dest.path(), 0x77);
        let root = dest.path().to_path_buf();
        let guard = acquire_store_guard(&root).unwrap();
        promote(
            &guard,
            &root,
            StoreLayout::Local,
            &receipt.snapshot_id,
            &wrapping,
        );

        // LIBRARY promotion on the same point: separate slot, both kept.
        let lib_args = PromoteArgs {
            layout: StoreLayout::Local,
            snapshot_id: &receipt.snapshot_id,
            scope: BackupScope::Library,
            coverage: crate::coverage::CoverageSummary {
                scope: crate::coverage::SCOPE_LIBRARY.into(),
                ..device_summary(1)
            },
            wrapping_key: &wrapping,
        };
        promote_anchor(&guard, &lib_args).unwrap();
        match read_anchor_state(&root, &wrapping) {
            AnchorState::Managed(st) => {
                assert_eq!(st.anchors.len(), 2, "DEVICE and LIBRARY coexist");
            }
            other => panic!("{other:?}"),
        }

        // DB_ONLY never anchors.
        let db_only = PromoteArgs {
            layout: StoreLayout::Local,
            snapshot_id: &receipt.snapshot_id,
            scope: BackupScope::DbOnly,
            coverage: crate::coverage::CoverageSummary {
                scope: crate::coverage::SCOPE_DB_ONLY.into(),
                ..device_summary(1)
            },
            wrapping_key: &wrapping,
        };
        assert!(promote_anchor(&guard, &db_only).is_err());
    }

    #[test]
    fn h5_missing_payload_blob_disables_envelope_and_inspect() {
        let dest = tempfile::tempdir().unwrap();
        let (receipt, wrapping) = build_one(dest.path(), 0x88);
        let root = dest.path().to_path_buf();
        let guard = acquire_store_guard(&root).unwrap();
        promote(
            &guard,
            &root,
            StoreLayout::Local,
            &receipt.snapshot_id,
            &wrapping,
        );
        drop(guard);

        // Qualified view while intact.
        let view = inspect_anchor(&root, StoreLayout::Local, &wrapping);
        assert!(view.retention_qualified);
        assert!(view.facts.is_some());

        // Remove one payload blob: envelope can no longer be validated →
        // retention degrades safely (never green).
        let payload_dir = root.join(&receipt.snapshot_id).join(snapshot::PAYLOAD_DIR);
        let mut blobs: Vec<_> = std::fs::read_dir(&payload_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        blobs.sort();
        std::fs::remove_file(blobs.last().unwrap()).unwrap();
        let view = inspect_anchor(&root, StoreLayout::Local, &wrapping);
        assert!(!view.retention_qualified, "missing blob must degrade");
        assert!(view.reason.is_some());
    }

    // ── H6: manual/low-level bypass ─────────────────────────────────────

    #[test]
    fn h6_low_level_manual_prunes_refuse_on_managed_roots() {
        let dest = tempfile::tempdir().unwrap();
        let (receipt, wrapping) = build_one(dest.path(), 0x99);
        let root = dest.path().to_path_buf();
        let guard = acquire_store_guard(&root).unwrap();
        promote(
            &guard,
            &root,
            StoreLayout::Local,
            &receipt.snapshot_id,
            &wrapping,
        );
        drop(guard);

        // The low-level local prune refuses the managed root.
        let err = snapshot::prune_local_snapshots(&root, 1);
        assert!(err.is_err(), "managed local root must refuse");
        // And the anchored point survives.
        assert!(root.join(&receipt.snapshot_id).exists());

        // Folder store: same refusal through the public folder prune.
        let store = tempfile::tempdir().unwrap();
        let built = tempfile::tempdir().unwrap();
        let (receipt2, wrapping2) = build_one(built.path(), 0x9A);
        crate::store::push_to_folder(
            &built.path().join(&receipt2.snapshot_id),
            store.path(),
            None,
            &wrapping2,
        )
        .unwrap();
        let guard = acquire_store_guard(store.path()).unwrap();
        promote(
            &guard,
            store.path(),
            StoreLayout::Folder,
            &receipt2.snapshot_id,
            &wrapping2,
        );
        drop(guard);
        let err = crate::store::prune_folder_store(store.path(), 1);
        assert!(err.is_err(), "managed folder root must refuse");
        assert!(store.path().join(&receipt2.snapshot_id).exists());
    }

    #[test]
    fn h6_folder_gc_preserves_anchor_refs_and_reclaims_aged_orphans() {
        let store = tempfile::tempdir().unwrap();
        let built = tempfile::tempdir().unwrap();
        let (receipt, wrapping) = build_one(built.path(), 0xAB);
        crate::store::push_to_folder(
            &built.path().join(&receipt.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();
        let guard = acquire_store_guard(store.path()).unwrap();
        promote(
            &guard,
            store.path(),
            StoreLayout::Folder,
            &receipt.snapshot_id,
            &wrapping,
        );

        // Anchor-only audio refs: delete the committed snapshot dir copy?
        // No — the anchor references the committed point. Instead age ALL
        // blobs past grace and add an unreferenced orphan; the qualified
        // prune must keep every anchor-referenced blob and reclaim the
        // orphan (positive control).
        let blobs_root = store.path().join(crate::agent::BLOBS_DIR);
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            let old = std::time::SystemTime::now()
                - crate::agent::BLOB_GC_GRACE
                - std::time::Duration::from_secs(60);
            for shard in std::fs::read_dir(&blobs_root).unwrap() {
                let shard = shard.unwrap().path();
                for blob in std::fs::read_dir(&shard).unwrap() {
                    let p = blob.unwrap().path();
                    #[cfg(unix)]
                    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
                    std::fs::File::open(&p).unwrap().set_modified(old).unwrap();
                }
            }
        }
        let orphan = blobs_root
            .join("zz")
            .join("deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
        std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        std::fs::write(&orphan, b"unreferenced garbage").unwrap();
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            let old = std::time::SystemTime::now()
                - crate::agent::BLOB_GC_GRACE
                - std::time::Duration::from_secs(60);
            std::fs::File::open(&orphan)
                .unwrap()
                .set_modified(old)
                .unwrap();
            #[cfg(unix)]
            let _ = std::fs::Permissions::from_mode(0o644);
        }

        let pruned = prune_folder_under_guard(&guard, &wrapping, 30).unwrap();
        assert!(pruned.is_empty(), "nothing beyond budget");
        drop(guard);

        assert!(!orphan.exists(), "aged orphan actually reclaimed");
        // Every anchor-referenced blob still present: the point still
        // assembles + verifies end-to-end.
        let out = tempfile::tempdir().unwrap();
        assert!(
            crate::store::assemble_from_folder(
                store.path(),
                Some(&receipt.snapshot_id),
                out.path(),
                &wrapping
            )
            .is_ok()
        );

        // Malformed index on a SURVIVING snapshot ⇒ GC refuses wholly:
        // corrupt blobs.idx then re-prune with an orphan present.
        let idx = store
            .path()
            .join(&receipt.snapshot_id)
            .join(crate::agent::BLOBS_IDX_FILE);
        crate::agent::make_writable_file(&idx);
        std::fs::write(&idx, b"not json").unwrap();
        std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        std::fs::write(&orphan, b"unreferenced garbage 2").unwrap();
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            let old = std::time::SystemTime::now()
                - crate::agent::BLOB_GC_GRACE
                - std::time::Duration::from_secs(60);
            std::fs::File::open(&orphan)
                .unwrap()
                .set_modified(old)
                .unwrap();
            #[cfg(unix)]
            let _ = std::fs::Permissions::from_mode(0o644);
        }
        let guard = acquire_store_guard(store.path()).unwrap();
        assert!(prune_folder_under_guard(&guard, &wrapping, 30).is_err());
        drop(guard);
        assert!(orphan.exists(), "refusal deleted nothing");
    }

    // ── H3: lock semantics, aliases, cross-process ──────────────────────

    #[test]
    fn h3_guard_busy_and_canonical_aliases_share_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let guard = acquire_store_guard(dir.path()).unwrap();
        // Same root via a NON-canonical alias: same lock inode ⇒ Busy.
        let aliased = dir.path().join(".").join("..").join(
            dir.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
        assert!(matches!(
            acquire_store_guard(&aliased),
            Err(RetentionError::Busy)
        ));
        // A different root is independent.
        let other = tempfile::tempdir().unwrap();
        assert!(acquire_store_guard(other.path()).is_ok());
        drop(guard);
        // Release ⇒ re-acquire succeeds.
        assert!(acquire_store_guard(dir.path()).is_ok());
    }

    // Cross-process (H3): a REAL second process holds the guard; this
    // process must observe deterministic Busy, then acquire after the
    // child exits. The child is the same test binary re-execed with a
    // filter matching the holder "test" below — a test harness child
    // with owned private paths and an explicit synthetic key, not a
    // native app/CLI launch.
    #[test]
    fn h3_cross_process_holder_is_busy_then_released() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let exe = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(exe)
            .arg("retention::tests::h3_child_hold_store_guard")
            .arg("--exact")
            .arg("--nocapture")
            .env("FERRISCRIBE_HOLD_ROOT", dir.path())
            .env("FERRISCRIBE_HOLD_READY", &ready)
            .spawn()
            .expect("child");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(ready.exists(), "child signaled readiness");
        // Deterministic Busy while the child owns the guard.
        assert!(matches!(
            acquire_store_guard(dir.path()),
            Err(RetentionError::Busy)
        ));
        let status = child.wait().unwrap();
        assert!(status.success(), "child exited cleanly");
        // Released by process exit (OS-backed) ⇒ acquire works.
        assert!(acquire_store_guard(dir.path()).is_ok());
    }

    // The child side of h3_cross_process_holder_is_busy_then_released.
    // Selected by name via the test-binary filter; does nothing when the
    // env contract is absent.
    #[test]
    fn h3_child_hold_store_guard() {
        let Some(root) = std::env::var_os("FERRISCRIBE_HOLD_ROOT") else {
            return;
        };
        let ready = std::env::var_os("FERRISCRIBE_HOLD_READY").expect("ready path");
        let root = std::path::PathBuf::from(root);
        let _guard = acquire_store_guard(&root).expect("child acquires");
        std::fs::write(std::path::PathBuf::from(&ready), b"1").unwrap();
        // Hold briefly; the parent observes Busy in that window.
        std::thread::sleep(std::time::Duration::from_millis(1200));
    }

    // ── staging liveness ────────────────────────────────────────────────

    #[test]
    fn live_staging_is_never_swept_and_dead_staging_is() {
        let dir = tempfile::tempdir().unwrap();
        let live = create_staging_area(dir.path()).unwrap();
        std::fs::write(live.path().join("candidate.txt"), b"active").unwrap();

        let guard = acquire_store_guard(dir.path()).unwrap();
        // Sweep runs inside prune on an unmanaged root (legacy path).
        let _ = prune_local_under_guard(&guard, &[0u8; 32], 14).unwrap();
        drop(guard);
        assert!(
            live.path().join("candidate.txt").exists(),
            "a LIVE staging area is never removed (lock liveness, not mtime)"
        );

        // A dead area (lock released by simulating an abandoned process:
        // drop the liveness lock without removing the dir) is swept.
        let dead_dir = dir.path().join(format!("{STAGING_PREFIX}deadbeef"));
        std::fs::create_dir_all(&dead_dir).unwrap();
        {
            use fs2::FileExt;
            let f = std::fs::File::create(dead_dir.join(STAGING_LIVE_LOCK)).unwrap();
            f.lock_exclusive().unwrap();
            f.unlock().unwrap();
        }
        let guard = acquire_store_guard(dir.path()).unwrap();
        let _ = prune_local_under_guard(&guard, &[0u8; 32], 14).unwrap();
        drop(guard);
        assert!(!dead_dir.exists(), "dead staging swept");
        live.cleanup();
    }

    #[test]
    fn p0_crafted_receipt_snapshot_id_cannot_delete_outside_store_root() {
        let outer = tempfile::tempdir().unwrap();
        let store_root = outer.path().join("store");
        let victim_rel = outer.path().join("victim-rel");
        let victim_abs_tmp = tempfile::tempdir().unwrap();
        let victim_abs = victim_abs_tmp.path().join("victim-abs");
        std::fs::create_dir_all(&store_root).unwrap();
        std::fs::create_dir_all(&victim_rel).unwrap();
        std::fs::create_dir_all(&victim_abs).unwrap();
        std::fs::write(victim_rel.join("keep.txt"), b"important-rel").unwrap();
        std::fs::write(victim_abs.join("keep.txt"), b"important-abs").unwrap();

        // Push a legitimate snapshot so keep=1 would prune older entries.
        let built = tempfile::tempdir().unwrap();
        let (real_receipt, wrapping) = build_one(built.path(), 0x71);
        crate::store::push_to_folder(
            &built.path().join(&real_receipt.snapshot_id),
            &store_root,
            None,
            &wrapping,
        )
        .unwrap();

        // Plant crafted committed dirs with ancient created_at and traversal/absolute snapshot_ids.
        for (dir_name, crafted_id) in [
            ("evil-rel", "../victim-rel".to_string()),
            ("evil-abs", victim_abs.to_string_lossy().into_owned()),
        ] {
            let d = store_root.join(dir_name);
            std::fs::create_dir_all(&d).unwrap();
            let crafted = SnapshotReceipt {
                version: 3,
                snapshot_id: crafted_id,
                created_at: chrono::DateTime::from_timestamp(100, 0).unwrap(),
                file_count: 1,
                total_bytes: 1,
                recording_count: 0,
                hmac_tag: "00".repeat(32),
                coverage_summary: None,
            };
            std::fs::write(
                d.join(snapshot::RECEIPT_FILE),
                serde_json::to_vec(&crafted).unwrap(),
            )
            .unwrap();
            std::fs::write(
                d.join(crate::agent::BLOBS_IDX_FILE),
                serde_json::to_vec(&vec!["00".repeat(32)]).unwrap(),
            )
            .unwrap();
            std::fs::write(d.join(crate::agent::COMMITTED_MARKER), b"1").unwrap();
        }

        // Unmanaged (legacy_folder_prune) must NOT delete either victim.
        let guard = acquire_store_guard(&store_root).unwrap();
        let _ = prune_folder_under_guard(&guard, &wrapping, 1).unwrap();
        assert!(
            victim_rel.join("keep.txt").is_file(),
            "relative traversal victim survived"
        );
        assert!(
            victim_abs.join("keep.txt").is_file(),
            "absolute path victim survived"
        );

        // Promote to Managed and prune again with keep=1: still must NOT touch victims.
        promote(
            &guard,
            &store_root,
            StoreLayout::Folder,
            &real_receipt.snapshot_id,
            &wrapping,
        );
        let _ = prune_folder_under_guard(&guard, &wrapping, 1).unwrap();
        drop(guard);
        assert!(
            victim_rel.join("keep.txt").is_file(),
            "relative victim survived managed prune"
        );
        assert!(
            victim_abs.join("keep.txt").is_file(),
            "absolute victim survived managed prune"
        );
    }

    #[test]
    fn managed_prune_refuses_when_anchors_empty() {
        let wrapping = [0x42u8; 32];
        for layout in [StoreLayout::Folder, StoreLayout::Local] {
            let dir = tempfile::tempdir().unwrap();
            let guard = acquire_store_guard(dir.path()).unwrap();
            let root = guard.canonical_root();
            let empty_state = RetentionState {
                version: STATE_VERSION,
                root_id: uuid::Uuid::new_v4().to_string(),
                recovery_domain: recovery_domain(&wrapping),
                next_commit_sequence: 2,
                anchor_generation: 0,
                anchors: Vec::new(),
                in_flight: Vec::new(),
            };
            write_state_durably(root, &empty_state, &wrapping).unwrap();
            std::fs::write(root.join(MANAGED_MARKER), b"v1\n").unwrap();

            let res = match layout {
                StoreLayout::Folder => prune_folder_under_guard(&guard, &wrapping, 1),
                StoreLayout::Local => prune_local_under_guard(&guard, &wrapping, 1),
            };
            assert!(
                matches!(res, Err(RetentionError::Refused(_))),
                "managed store with empty anchors must refuse pruning ({layout:?}): {res:?}"
            );
        }
    }

    #[test]
    fn managed_folder_prune_runs_blobs_idx_check_before_deleting_snapshots() {
        let store = tempfile::tempdir().unwrap();
        let built1 = tempfile::tempdir().unwrap();
        let built2 = tempfile::tempdir().unwrap();
        let (r1, wrapping) = build_one(built1.path(), 0x81);
        crate::store::push_to_folder(
            &built1.path().join(&r1.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let (r2, _) = build_one(built2.path(), 0x81);
        crate::store::push_to_folder(
            &built2.path().join(&r2.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();

        let guard = acquire_store_guard(store.path()).unwrap();
        promote(
            &guard,
            store.path(),
            StoreLayout::Folder,
            &r2.snapshot_id,
            &wrapping,
        );

        // Corrupt the anchor's blobs.idx; keep=1 would otherwise delete r1.
        let idx = store
            .path()
            .join(&r2.snapshot_id)
            .join(crate::agent::BLOBS_IDX_FILE);
        crate::agent::make_writable_file(&idx);
        std::fs::write(&idx, b"not-valid-json").unwrap();

        let res = prune_folder_under_guard(&guard, &wrapping, 1);
        assert!(
            matches!(res, Err(RetentionError::Refused(_))),
            "corrupt blobs.idx must refuse prune wholly: {res:?}"
        );
        assert!(
            store.path().join(&r1.snapshot_id).is_dir(),
            "older snapshot r1 must NOT be deleted when blobs.idx integrity gate fails"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sync_dir_falls_back_from_enotsup_to_posix_fsync_and_fails_closed_on_real_io_errors() {
        let mut fallback_called = false;
        sync_dir_with(
            || Ok(()),
            Some(|| {
                fallback_called = true;
                Ok(())
            }),
        )
        .unwrap();
        assert!(
            !fallback_called,
            "fallback must not run when sync_all succeeds"
        );

        // macOS smbfs shape: F_FULLFSYNC returns ENOTSUP (os error 45), POSIX fsync succeeds.
        let mut fallback_called = false;
        sync_dir_with(
            || Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
            Some(|| {
                fallback_called = true;
                Ok(())
            }),
        )
        .unwrap();
        assert!(fallback_called, "ENOTSUP must invoke POSIX fsync fallback");

        // Filesystems without directory fsync (e.g. exFAT/FAT32/WebDAV): both return unsupported/EINVAL.
        sync_dir_with(
            || Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
            Some(|| Err(std::io::Error::from_raw_os_error(libc::EINVAL))),
        )
        .unwrap();

        // Non-Apple Unix where sync_all IS fsync and returns EINVAL/ENOTSUP.
        sync_dir_with(
            || Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
            None::<fn() -> std::io::Result<()>>,
        )
        .unwrap();

        // Real I/O errors (EIO) must fail closed immediately without invoking fallback.
        let mut fallback_called = false;
        let err = sync_dir_with(
            || Err(std::io::Error::from_raw_os_error(libc::EIO)),
            Some(|| {
                fallback_called = true;
                Ok(())
            }),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(!fallback_called, "real EIO must not invoke fallback");

        // Real I/O error from POSIX fsync fallback must also fail closed.
        let err = sync_dir_with(
            || Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
            Some(|| Err(std::io::Error::from_raw_os_error(libc::EIO))),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
    }

    #[cfg(unix)]
    #[test]
    fn sync_file_falls_back_from_enotsup_to_posix_fsync_but_never_swallows_fsync_errors() {
        let mut fallback_called = false;
        sync_file_with(
            || Ok(()),
            || {
                fallback_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(!fallback_called);

        let mut fallback_called = false;
        sync_file_with(
            || Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
            || {
                fallback_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(fallback_called);

        // Regular files must propagate errors if POSIX fsync also fails.
        let err = sync_file_with(
            || Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
            || Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTSUP));

        let err = sync_file_with(
            || Err(std::io::Error::from_raw_os_error(libc::EIO)),
            || Ok(()),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        // Real dir + file posix_fsync smoke check.
        let dir = tempfile::tempdir().unwrap();
        let df = std::fs::File::open(dir.path()).unwrap();
        posix_fsync(&df).unwrap();
        let fp = dir.path().join("probe");
        let f = std::fs::File::create(&fp).unwrap();
        posix_fsync(&f).unwrap();
    }
}
