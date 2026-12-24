//! Append-only target agent (R3): runs on the backup TARGET machine
//! (e.g. the Tailscale peer), accepts snapshot pushes, and never lets the
//! source-side credential delete or overwrite anything.
//!
//! # Credential model — the actual enforcement
//!
//! Two bearer tokens:
//! - **append token** (held by machine #1): may upload files into a NEW
//!   snapshot, commit it, and read snapshots back. That is the entire
//!   scope — there is no route this token can reach that deletes or
//!   overwrites an existing snapshot. A fully compromised source (even
//!   root on its own box) physically cannot erase history, because the
//!   capability does not exist on the wire (R3 / acceptance criterion 2).
//! - **admin token** (lives ONLY on the target): additionally may prune
//!   old snapshots (`POST /v1/admin/prune`).
//!
//! Committed snapshots are additionally chmod'd read-only (0444 files,
//! 0555 dirs) as defense-in-depth against local misuse on the target.
//!
//! # PHI
//!
//! The agent stores and serves opaque snapshot ids and payload names;
//! receipts carry only counts/sizes. Logs record ids and statuses only.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::info;

use crate::remote_retention::{
    self, AgentQualificationConfig, MODE_CONSERVATIVE_NO_PRUNE, PROTOCOL_VERSION, RouteError,
};
use crate::snapshot::{MANIFEST_FILE, PAYLOAD_DIR, RECEIPT_FILE, SnapshotReceipt};

/// Default total-bytes cap (1 TiB) — bounded growth for the append-only
/// store. Override via `FERRISCRIBE_BACKUP_MAX_BYTES`.
pub const DEFAULT_MAX_BYTES: u64 = 1024 * 1024 * 1024 * 1024;
/// Default committed-snapshot cap. Override via
/// `FERRISCRIBE_BACKUP_MAX_SNAPSHOTS`.
pub const DEFAULT_MAX_SNAPSHOTS: usize = 1000;
/// Uncommitted (in-flight) snapshot dirs older than this are swept at
/// agent startup — a crashed push must not leak disk forever.
pub const STALE_INCOMING_AFTER: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);
/// Shared content-addressed blob store directory (under the agent root).
/// Blobs live at `blobs/<first2>/<hash>` and are counted by the byte cap
/// like everything else under the root.
pub const BLOBS_DIR: &str = "blobs";
/// Plaintext reference index written at commit time inside each CAS (v3)
/// snapshot dir: the list of blob hashes the encrypted manifest refers
/// to. Hashes only — no PHI, and the agent never needs the wrapping key
/// to compute GC reachability.
pub const BLOBS_IDX_FILE: &str = "blobs.idx";

/// Idle read timeout per body chunk on `PUT /v1/blobs/{hash}` so a
/// stalled peer cannot pin an in-flight upload slot or temp file forever
/// (active slow uploads that keep delivering chunks survive).
pub const BLOB_UPLOAD_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Agent configuration: storage root + the two credentials + growth caps.
#[derive(Clone)]
pub struct AgentConfig {
    pub root: PathBuf,
    pub append_token: String,
    pub admin_token: String,
    /// Cap on total on-disk snapshot bytes (committed + incoming). Uploads
    /// and commits that would exceed it are rejected with 507.
    pub max_bytes: u64,
    /// Cap on the number of COMMITTED snapshots; the (N+1)-th commit is
    /// rejected with 507.
    pub max_snapshots: usize,
    /// Automatic retention: when set, the agent prunes to the newest N
    /// COMMITTED snapshots after every successful commit, using its OWN
    /// authority — the append credential has no say in deletion (the
    /// append-only property is untouched; a compromised source still
    /// cannot delete anything). `FERRISCRIBE_BACKUP_KEEP_N`.
    ///
    /// Stage05 B2a: keep_n NO LONGER prunes on commit. It applies only
    /// AFTER durable verifier qualification (remote-managed roots) via
    /// the qualified retention rules — a new binary must never retain
    /// the old prune-on-commit behavior merely because KEEP_N is set.
    pub keep_n: Option<usize>,
    /// Optional remote qualification/anchor protocol configuration
    /// (Stage05 B2a). `None` is an EXPLICIT conservative append/read-only
    /// mode: capability protocol 0, no automatic pruning, destructive
    /// ops on managed roots refuse. Loaded only from the protected file
    /// named by `FERRISCRIBE_BACKUP_QUALIFICATION_CONFIG`.
    pub qualification: Option<AgentQualificationConfig>,
}

impl AgentConfig {
    /// Build from environment: tokens are required; caps fall back to
    /// [`DEFAULT_MAX_BYTES`] / [`DEFAULT_MAX_SNAPSHOTS`] unless
    /// `FERRISCRIBE_BACKUP_MAX_BYTES` / `FERRISCRIBE_BACKUP_MAX_SNAPSHOTS`
    /// are set.
    pub fn from_env(root: PathBuf) -> Result<Self, String> {
        let append_token = std::env::var("FERRISCRIBE_BACKUP_APPEND_TOKEN")
            .map_err(|_| "FERRISCRIBE_BACKUP_APPEND_TOKEN is required".to_string())?;
        let admin_token = std::env::var("FERRISCRIBE_BACKUP_ADMIN_TOKEN")
            .map_err(|_| "FERRISCRIBE_BACKUP_ADMIN_TOKEN is required".to_string())?;
        let max_bytes = match std::env::var("FERRISCRIBE_BACKUP_MAX_BYTES") {
            Ok(v) => v
                .parse()
                .map_err(|_| "FERRISCRIBE_BACKUP_MAX_BYTES must be a u64".to_string())?,
            Err(_) => DEFAULT_MAX_BYTES,
        };
        let max_snapshots = match std::env::var("FERRISCRIBE_BACKUP_MAX_SNAPSHOTS") {
            Ok(v) => v
                .parse()
                .map_err(|_| "FERRISCRIBE_BACKUP_MAX_SNAPSHOTS must be a usize".to_string())?,
            Err(_) => DEFAULT_MAX_SNAPSHOTS,
        };
        let keep_n = parse_keep_n(std::env::var("FERRISCRIBE_BACKUP_KEEP_N").ok().as_deref())?;
        let qualification = AgentQualificationConfig::load_from_env()
            .map_err(|e| format!("qualification config: {e}"))?;
        Ok(Self {
            root,
            append_token,
            admin_token,
            max_bytes,
            max_snapshots,
            keep_n,
            qualification,
        })
    }
}

/// Constant-time bearer comparison (kept for parity with the digest
/// fold below; used for cross-token distinctness checks).
fn constant_time_eq_str(a: &str, b: &str) -> bool {
    constant_time_eq(a, b)
}

/// Actual on-disk usage: total bytes across ALL snapshot dirs (committed
/// AND incoming — an attacker who never commits must not be able to fill
/// the disk either) plus the count of committed snapshots. Measured from
/// the filesystem, never from client-declared receipt numbers, so lying
/// receipts cannot bypass the caps.
fn disk_usage(root: &Path) -> (u64, usize) {
    fn dir_bytes(dir: &Path) -> u64 {
        let mut total = 0u64;
        if let Ok(rd) = std::fs::read_dir(dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    total += dir_bytes(&path);
                } else if let Ok(meta) = entry.metadata() {
                    total += meta.len();
                }
            }
        }
        total
    }
    let mut bytes = 0u64;
    let mut committed = 0usize;
    if let Ok(rd) = std::fs::read_dir(root) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            bytes += dir_bytes(&path);
            if !is_blobs_dir_path(&path) && is_committed(&path) {
                committed += 1;
            }
        }
    }
    (bytes, committed)
}

/// Remove uncommitted snapshot dirs whose newest mtime is older than
/// `cutoff`. Agent-side housekeeping (the append credential has no say);
/// called at startup BEFORE the listener binds, so no push is in flight.
/// Returns the swept ids (for logging — counts only).
pub fn sweep_stale_incoming(root: &Path, cutoff: std::time::SystemTime) -> Vec<String> {
    let mut swept = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return swept;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // Skip dotfiles, the shared blob store, and any non-snapshot OS
        // directory (e.g. `lost+found`, `.fseventsd`, `.Spotlight-V100`).
        if name.starts_with('.')
            || is_blobs_dir_path(&path)
            || !crate::store::is_valid_snapshot_id(&name)
        {
            continue;
        }
        if !path.is_dir() || is_committed(&path) {
            continue;
        }
        // Newest mtime inside the dir (or the dir itself when empty).
        let newest = newest_mtime(&path).unwrap_or_else(std::time::SystemTime::now);
        if newest < cutoff && unfreeze_and_remove(&path).is_ok() {
            swept.push(
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
        }
    }
    swept
}

/// Remove `.tmp-*` leftovers from crashed blob PUTs older than `cutoff`.
/// Same startup-only discipline as [`sweep_stale_incoming`].
pub fn sweep_stale_blob_temps(root: &Path, cutoff: std::time::SystemTime) -> usize {
    let blobs = root.join(BLOBS_DIR);
    let Ok(shards) = std::fs::read_dir(&blobs) else {
        return 0;
    };
    let mut swept = 0usize;
    for shard in shards.flatten() {
        let Ok(files) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let stale = file.file_name().to_string_lossy().starts_with(".tmp-")
                && file
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .is_some_and(|t| t < cutoff);
            if stale && std::fs::remove_file(&path).is_ok() {
                swept += 1;
            }
        }
    }
    swept
}

fn newest_mtime(dir: &Path) -> Option<std::time::SystemTime> {
    let mut newest = std::fs::metadata(dir).and_then(|m| m.modified()).ok();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            if let Ok(t) = entry.metadata().and_then(|m| m.modified())
                && newest.is_none_or(|n| t > n)
            {
                newest = Some(t);
            }
        }
    }
    newest
}

/// What a request's bearer token is allowed to do. Stage05 B2a adds the
/// separate VERIFIER principal: read + challenge + qualification ONLY —
/// never upload/commit/prune/enroll/revoke/config. The admin does NOT
/// authenticate as the verifier at qualification routes (distinct
/// tokens, checked pairwise at router construction).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Append,
    Admin,
    Verifier,
}

fn auth_scope(headers: &HeaderMap, cfg: &AgentConfig, route: &'static str) -> Option<Scope> {
    let value = headers.get(axum::http::header::AUTHORIZATION)?;
    let raw = value.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?;
    // Pairwise-distinct tokens are validated at router construction, so
    // the comparison order cannot authorize whichever branch compares
    // first; each comparison is still constant-time over digests.
    if let Some(q) = cfg.qualification.as_ref()
        && constant_time_eq(token, &q.verifier_token)
    {
        return Some(Scope::Verifier);
    }
    if constant_time_eq(token, &cfg.admin_token) {
        Some(Scope::Admin)
    } else if constant_time_eq(token, &cfg.append_token) {
        Some(Scope::Append)
    } else {
        // Counts/routes only — never the token, never PHI (finding 8).
        tracing::warn!(route, "authentication failed");
        None
    }
}

/// Bearer-token comparison over SHA-256 digests: both sides hash to a
/// fixed 32 bytes first, so there is no length leak and no early exit —
/// the fold runs over equal-length digests regardless of input (finding 9).
fn constant_time_eq(a: &str, b: &str) -> bool {
    use sha2::{Digest, Sha256};
    let da: [u8; 32] = Sha256::digest(a.as_bytes()).into();
    let db: [u8; 32] = Sha256::digest(b.as_bytes()).into();
    da.iter()
        .zip(db.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Router state: config plus per-snapshot in-process locks. The lock
/// serializes PUTs against the commit's validate→freeze window — without
/// it, a racing upload could slip unlisted bytes past the envelope check
/// into a just-committed snapshot (verify still fails closed on restore,
/// but a compromised source could weaponize the race to make snapshots
/// unverifiable). One agent process ⇒ an in-process mutex suffices.
///
/// Stage05 B2a: the state additionally holds (a) the LIFETIME root
/// owner (`.ferriscribe-agent.lock`, acquired BEFORE any startup sweep /
/// GC / listener bind and held until process exit — a second
/// cooperating owner of the same canonical root gets a typed Busy), and
/// (b) the optional remote qualification engine. Lock ordering: remote
/// root op guard BEFORE per-snapshot locks, never the reverse.
#[derive(Clone)]
pub struct AgentState {
    pub cfg: AgentConfig,
    locks: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    >,
    /// Remote qualification engine (when configured). Owns the lifetime
    /// root owner in that case.
    remote: Option<std::sync::Arc<remote_retention::RemoteEngine>>,
    /// Lifetime root owner when the engine is absent (conservative
    /// mode still owns the root exclusively).
    owner_only: Option<std::sync::Arc<remote_retention::RemoteRootOwner>>,
    /// Per-chunk idle timeout for `put_blob` streams (overridable in tests).
    blob_upload_idle_timeout: std::time::Duration,
}

impl AgentState {
    /// Checked construction: token validity/pairwise distinctness, then
    /// lifetime root ownership, then (when configured) engine
    /// enrollment/validation. Fails BEFORE any relevant IO on invalid
    /// enrollment — no silently continuing with invalid tokens/roots.
    pub fn try_new(cfg: AgentConfig) -> crate::BackupResult<Self> {
        if cfg.append_token.is_empty() || cfg.admin_token.is_empty() {
            return Err(crate::BackupError::Setup(
                "agent tokens must be non-empty".into(),
            ));
        }
        if constant_time_eq_str(&cfg.append_token, &cfg.admin_token) {
            return Err(crate::BackupError::Setup(
                "append and admin tokens must be pairwise distinct".into(),
            ));
        }
        let root = cfg.root.clone();
        let (remote, owner_only) = match cfg.qualification.clone() {
            Some(q) => {
                if q.verifier_token.is_empty() {
                    return Err(crate::BackupError::Setup(
                        "verifier token must be non-empty".into(),
                    ));
                }
                if constant_time_eq_str(&q.verifier_token, &cfg.append_token)
                    || constant_time_eq_str(&q.verifier_token, &cfg.admin_token)
                {
                    return Err(crate::BackupError::Setup(
                        "verifier token must be pairwise distinct from append/admin".into(),
                    ));
                }
                let owner = remote_retention::acquire_lifetime_owner(&root)?;
                let engine =
                    remote_retention::RemoteEngine::new(q, owner, cfg.max_snapshots, cfg.keep_n)?;
                (Some(std::sync::Arc::new(engine)), None)
            }
            None => {
                let owner = remote_retention::acquire_lifetime_owner(&root)?;
                (None, Some(std::sync::Arc::new(owner)))
            }
        };
        Ok(Self {
            cfg,
            locks: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            remote,
            owner_only,
            blob_upload_idle_timeout: BLOB_UPLOAD_IDLE_TIMEOUT,
        })
    }

    /// Conservative read of the managed marker (no engine needed).
    pub fn root_is_remote_managed(&self) -> bool {
        self.cfg
            .root
            .join(remote_retention::REMOTE_MANAGED_MARKER)
            .is_file()
    }

    /// The remote qualification engine, when configured.
    pub fn remote_engine(&self) -> Option<std::sync::Arc<remote_retention::RemoteEngine>> {
        self.remote.clone()
    }

    /// Revalidate the lifetime root owner (conservative mode holds it in
    /// `owner_only`; the engine path revalidates through the engine).
    pub fn revalidate_root_owner(&self) -> crate::BackupResult<()> {
        match (&self.remote, &self.owner_only) {
            (Some(engine), _) => engine.revalidate_owner().map_err(crate::BackupError::from),
            (None, Some(owner)) => owner.revalidate().map_err(crate::BackupError::from),
            (None, None) => Ok(()),
        }
    }

    /// Acquire this snapshot's lock. Blocks until any concurrent PUT or
    /// commit for the SAME id finishes; never touches other snapshots.
    /// tokio::sync::Mutex so the guard may be held across the handler's
    /// filesystem awaits (a std guard would make the handler !Send).
    fn lock_snapshot(&self, id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut map = self.locks.lock().expect("lock map not poisoned");
        let lock = map.entry(id.to_string()).or_default().clone();
        // Guard against unbounded growth: evict ONLY idle entries (those
        // referenced solely by the map itself, `strong_count == 1`). Active
        // mutexes held or awaited by in-flight handlers (`strong_count > 1`,
        // including `lock` just cloned above) are never dropped.
        if map.len() > 10_000 {
            map.retain(|_, v| std::sync::Arc::strong_count(v) > 1);
        }
        lock
    }
}

/// Parse `FERRISCRIBE_BACKUP_KEEP_N`: absent → `None` (keep everything,
/// manual pruning only); `0` is rejected (it would delete all history
/// after every commit); any other usize → `Some(n)`.
fn parse_keep_n(raw: Option<&str>) -> Result<Option<usize>, String> {
    let Some(v) = raw else { return Ok(None) };
    let n: usize = v
        .parse()
        .map_err(|_| "FERRISCRIBE_BACKUP_KEEP_N must be a usize".to_string())?;
    if n == 0 {
        return Err(
            "FERRISCRIBE_BACKUP_KEEP_N must be >= 1 (0 would delete all history)".to_string(),
        );
    }
    Ok(Some(n))
}

/// Build the agent router (public so tests can drive it in-process).
/// Stage05 B2a: CHECKED construction — returns a typed error (including
/// `BackupError::Busy` when another cooperating agent process owns the
/// same canonical root) instead of silently continuing with invalid
/// tokens/roots/enrollment.
pub fn router(cfg: AgentConfig) -> crate::BackupResult<Router> {
    let state = AgentState::try_new(cfg)?;
    Ok(router_from_state(state))
}

fn router_from_state(state: AgentState) -> Router {
    Router::new()
        .route("/v1/snapshots", get(list_snapshots))
        .route("/v1/snapshots/{id}/file", get(get_file).put(put_file))
        .route("/v1/snapshots/{id}/commit", post(commit_snapshot))
        .route(
            "/v1/blobs/{hash}",
            get(get_blob).put(put_blob).head(head_blob),
        )
        .route("/v1/admin/prune", post(prune))
        .route("/v1/retention/capabilities", get(retention_capabilities))
        .route("/v1/retention/challenges", post(retention_create_challenge))
        .route("/v1/retention/qualify", post(retention_qualify))
        .route("/v1/retention/anchors", get(retention_anchors))
        .route(
            "/v1/retention/challenges/{challenge_id}/cancel",
            post(retention_cancel_challenge),
        )
        // Stage06 B2b1: VERIFIER-only candidate discovery for the
        // independently protected one-shot verifier worker.
        .route("/v1/retention/candidates", get(retention_candidates))
        // Stage06 B2b1: literal blobs.idx read for the verifier's
        // target-copy envelope recomputation (hashes only — PHI-free).
        .route("/v1/snapshots/{id}/blobs.idx", get(get_blobs_idx))
        .with_state(state)
}

/// Serve until the process is stopped. Binds `addr` (typically a
/// Tailscale IP — see the README deployment notes).
///
/// Stage05 B2a ordering/authority:
/// 1. A qualification-enabled agent REFUSES an unprotected non-loopback
///    bind — production serves on loopback for a trusted TLS terminator
///    (the authenticated HTTPS termination/protected deployment contract
///    is B2b operator work; no proxy is configured here).
/// 2. The LIFETIME root owner is acquired (inside router construction)
///    BEFORE any startup sweep/GC and before the listener binds.
/// 3. On remote-managed roots, startup sweeps never erase
///    pinned/incoming/managed state by age alone: the stale-incoming
///    sweep is skipped (explicit admin maintenance is the documented
///    path) and blob GC defers while any admitted incoming upload
///    exists and refuses wholly on malformed survivor indexes.
pub async fn serve(cfg: AgentConfig, addr: SocketAddr) -> Result<(), std::io::Error> {
    if cfg.qualification.is_some() && !addr.ip().is_loopback() {
        return Err(std::io::Error::other(
            "qualification-enabled agent refuses an unprotected non-loopback bind — serve on \
             loopback behind a trusted TLS terminator (B2b operator contract)",
        ));
    }
    std::fs::create_dir_all(&cfg.root)?;
    // Checked construction: lifetime owner acquired here, BEFORE the
    // sweeps below and BEFORE the bind. A second cooperating owner of
    // the same canonical root fails here with a typed Busy.
    let state =
        AgentState::try_new(cfg.clone()).map_err(|e| std::io::Error::other(e.to_string()))?;
    let cutoff = std::time::SystemTime::now()
        .checked_sub(STALE_INCOMING_AFTER)
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let managed = state.root_is_remote_managed();
    if !managed {
        // Housekeeping BEFORE binding: sweep crashed in-flight uploads
        // so a dead push can't leak disk under the byte cap forever.
        // Startup-only (no request can be in flight yet).
        let swept = sweep_stale_incoming(&state.cfg.root, cutoff);
        if !swept.is_empty() {
            info!(count = swept.len(), "swept stale in-flight snapshot dirs");
        }
    } else {
        info!(
            "remote-managed root: startup stale-incoming sweep skipped (age alone never erases \
             pinned/incoming/managed state; explicit admin maintenance is the documented path)"
        );
    }
    // Crashed blob-upload temps are never referenced/pinned state; the
    // age sweep is safe on both managed and unmanaged roots.
    let swept_temps = sweep_stale_blob_temps(&state.cfg.root, cutoff);
    if swept_temps > 0 {
        info!(count = swept_temps, "swept stale blob upload temps");
    }
    match state.remote_engine() {
        Some(engine) => match engine.managed_gc().await {
            Ok(n) if n > 0 => info!(count = n, "collected aged orphaned blobs (managed)"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "startup managed blob GC refused/deferred"),
        },
        None => {
            if !managed {
                // Orphaned-blob collection (aged past the grace window,
                // unreferenced by any committed snapshot): with KEEP_N
                // unset there is no prune to trigger GC, so failed pushes
                // would otherwise leak blobs into the byte cap forever.
                // Startup-only, same as the other sweeps.
                match gc_blobs(&state.cfg.root) {
                    Ok(n) if n > 0 => info!(count = n, "collected aged orphaned blobs"),
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "startup blob GC failed"),
                }
            } else {
                tracing::warn!(
                    "remote-managed root without a qualification config: destructive startup \
                     GC disabled (conservative)"
                );
            }
        }
    }
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(%addr, max_bytes = state.cfg.max_bytes, max_snapshots = state.cfg.max_snapshots, "ferriscribe-backup agent listening");
    axum::serve(listener, router_from_state(state)).await
}

// ── handlers ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct FilePathQuery {
    path: String,
}

async fn put_file(
    State(state): State<AgentState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<FilePathQuery>,
    body: axum::body::Bytes,
) -> Result<StatusCode, (StatusCode, String)> {
    let cfg = &state.cfg;
    let scope = auth_scope(&headers, cfg, "put_file").ok_or(unauthorized())?;
    if scope == Scope::Verifier {
        // The verifier is read + challenge + qualification ONLY.
        return Err(forbidden("the verifier principal may not upload"));
    }
    validate_snapshot_id(&id)?;
    let rel = validate_rel_path(&q.path)?;

    // Serialize against a concurrent commit of the SAME id: hold the
    // per-snapshot lock across the committed-check and the write.
    let snapshot_lock = state.lock_snapshot(&id);
    let _guard = snapshot_lock.lock().await;

    let snap_dir = cfg.root.join(&id);
    if is_committed(&snap_dir) {
        return Err(conflict("snapshot already committed — append-only"));
    }
    // Bounded growth (R3): reject uploads that would push actual on-disk
    // bytes past the cap. Measured from the filesystem, never from
    // client-declared numbers. (Small race window between concurrent
    // PUTs is acceptable — the commit-time check re-verifies.)
    let (used_bytes, _) = disk_usage(&cfg.root);
    if used_bytes + body.len() as u64 > cfg.max_bytes {
        tracing::warn!(
            used_bytes,
            body_len = body.len(),
            max_bytes = cfg.max_bytes,
            "upload rejected: byte cap would be exceeded"
        );
        return Err(insufficient_storage("byte cap would be exceeded"));
    }
    let dest = snap_dir.join(&rel);
    if dest.exists() {
        // Overwriting within an uncommitted snapshot is allowed (retries),
        // but never after commit — handled above.
    }
    write_file_atomic_synced_async(dest, body.to_vec())
        .await
        .map_err(internal)?;
    Ok(StatusCode::CREATED)
}

/// Commit body. Legacy (v2) clients send a bare `SnapshotReceipt` JSON —
/// `serde(flatten)` + `#[serde(default)]` keeps that wire shape working
/// while CAS (v3) clients additionally send the plaintext blob-hash list.
/// v4 qualified-protocol commits (Stage05 B2a) may OPTIONALLY carry
/// `qualification_context`; an omitted context (or a v2/v3 commit)
/// stays legacy/unqualified — readable, never eligible for a v1
/// challenge.
#[derive(Deserialize)]
struct CommitBody {
    #[serde(flatten)]
    receipt: SnapshotReceipt,
    /// CAS (v3): the blob hashes referenced by the encrypted manifest.
    /// Written verbatim to `blobs.idx` as the GC reference index. The
    /// agent is key-free — this list is the ONLY way it can ever know
    /// reachability; hashes are opaque and PHI-free.
    #[serde(default)]
    blobs: Vec<String>,
    /// OPTIONAL v4 qualification context. When present it must match the
    /// agent's trusted qualification config EXACTLY; a mismatch refuses.
    #[serde(default)]
    qualification_context: Option<remote_retention::QualificationContext>,
}

async fn commit_snapshot(
    State(state): State<AgentState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: axum::body::Bytes,
) -> Result<axum::response::Response, (StatusCode, String)> {
    // Role check BEFORE body parsing (I2): a Json<T> extractor would
    // reject a malformed body with 422 before the bearer scope is
    // known, leaking validation precedence over authorization. The
    // verifier principal gets 403 whatever it sends.
    let scope = auth_scope(&headers, &state.cfg, "commit_snapshot").ok_or(unauthorized())?;
    if scope == Scope::Verifier {
        return Err(forbidden("the verifier principal may not commit"));
    }
    validate_snapshot_id(&id)?;
    let body: CommitBody = serde_json::from_slice(&body).map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("invalid commit body: {e}"),
        )
    })?;
    let receipt = body.receipt;
    let cfg = &state.cfg;
    if receipt.snapshot_id != id {
        return Err(bad_request("receipt id does not match URL id"));
    }
    // Format/transport agreement: a v3 (CAS) receipt MUST commit with the
    // blob list — otherwise the target would hold a snapshot that CAS
    // pulls (version-gated) can never fetch. Fail loudly at commit rather
    // than represent the mixed state.
    if receipt.version >= 3 && body.blobs.is_empty() {
        return Err(bad_request(
            "v3 snapshots must commit with their blob reference list",
        ));
    }
    if receipt.version < 3 && !body.blobs.is_empty() {
        return Err(bad_request("legacy v2 commits do not carry a blob list"));
    }
    // Stage05 B2a: qualification-context agreement. An omitted context is
    // an explicit legacy/unqualified commit (readable, never challenged).
    // A PRESENT context must exactly match the agent's trusted config.
    let qualified_ctx: Option<remote_retention::QualificationContext> =
        match body.qualification_context {
            Some(ctx) => {
                let Some(engine) = state.remote_engine() else {
                    return Err(conflict(
                        "commit carries qualification_context but the agent is not \
                         qualification-configured",
                    ));
                };
                if ctx.protocol_version != PROTOCOL_VERSION {
                    return Err(bad_request(&format!(
                        "unsupported qualification protocol_version {}",
                        ctx.protocol_version
                    )));
                }
                let trusted = engine.context_identity();
                if ctx != trusted {
                    return Err(conflict(
                        "qualification_context does not match this target (receipt/commit \
                         identity mismatch refuses)",
                    ));
                }
                if receipt.version < 4 {
                    return Err(bad_request(
                        "qualification_context is only valid on v4 snapshots",
                    ));
                }
                let Some(summary) = receipt.coverage_summary.as_ref() else {
                    return Err(conflict(
                        "qualified commits require the v4 coverage scope declaration",
                    ));
                };
                if !engine.scope_allowed(&summary.scope) {
                    return Err(conflict(&format!(
                        "scope {} is not an allowed qualification scope on this target",
                        summary.scope
                    )));
                }
                Some(ctx)
            }
            None => None,
        };

    // Lock ordering (Stage05 B2a): remote-root op guard BEFORE the
    // per-snapshot lock, never the reverse. A qualified commit holds
    // both across validate→freeze→envelope→durable state (no network
    // await happens under the guards).
    let engine_for_commit: Option<std::sync::Arc<remote_retention::RemoteEngine>> =
        qualified_ctx.as_ref().map(|_| {
            state
                .remote_engine()
                .expect("qualified context implies engine")
        });
    let _remote_guard = match engine_for_commit.as_ref() {
        Some(e) => Some(e.op_guard().await),
        None => None,
    };

    // Hold the SAME per-snapshot lock as put_file across the entire
    // validate→freeze window — no upload can slip past the envelope
    // check into the committed tree.
    let snapshot_lock = state.lock_snapshot(&id);
    let _guard = snapshot_lock.lock().await;

    let snap_dir = cfg.root.join(&id);
    let receipt_bytes =
        serde_json::to_vec_pretty(&receipt).map_err(|e| internal(std::io::Error::other(e)))?;
    let incoming_idx: Option<Vec<u8>> = if body.blobs.is_empty() {
        None
    } else {
        // Uniqueness is a commit invariant (the GC reference index must
        // never carry a duplicate pin).
        let mut uniq = std::collections::HashSet::new();
        for h in &body.blobs {
            if !uniq.insert(h.clone()) {
                return Err(bad_request("blob reference list carries a duplicate"));
            }
        }
        Some(
            serde_json::to_vec_pretty(&body.blobs)
                .map_err(|e| internal(std::io::Error::other(e)))?,
        )
    };

    if is_committed(&snap_dir) {
        // Idempotent exact-commit retry: the identical receipt bytes and
        // blob reference list return the EXISTING durable result; any
        // difference is a 409 (append-only — no overwriting committed
        // bytes).
        let stored_receipt = tokio::fs::read(snap_dir.join(RECEIPT_FILE))
            .await
            .map_err(internal)?;
        if stored_receipt != receipt_bytes {
            return Err(conflict(
                "snapshot already committed with DIFFERENT bytes — refusing (append-only)",
            ));
        }
        if let Some(idx) = &incoming_idx {
            let stored_idx = tokio::fs::read(snap_dir.join(BLOBS_IDX_FILE))
                .await
                .map_err(internal)?;
            if stored_idx != *idx {
                return Err(conflict(
                    "snapshot already committed with a DIFFERENT blob reference list",
                ));
            }
        }
        if let Some(_ctx) = qualified_ctx {
            // The qualified protocol returns (or durably records) the
            // envelope receipt — a state write that failed before the
            // original ACK is completed here on retry, never by
            // overwriting committed bytes. The op guard is ALREADY held
            // above; calling the re-locking wrapper here would deadlock
            // on the non-reentrant tokio mutex, so use the locked core.
            let engine = state.remote_engine().expect("engine present");
            let scope = receipt
                .coverage_summary
                .as_ref()
                .map(|s| s.scope.clone())
                .unwrap_or_default();
            let guard_ref = _remote_guard.as_ref().expect("op guard held across commit");
            let rec = engine
                .record_qualified_commit_locked(guard_ref, &id, &scope)
                .map_err(route_err)?;
            let body =
                serde_json::to_vec_pretty(&rec).map_err(|e| internal(std::io::Error::other(e)))?;
            return Ok(json_response(StatusCode::OK, body));
        }
        return Ok(text_response(
            StatusCode::OK,
            format!("committed {id} (already committed — exact retry)"),
        ));
    }
    if !snap_dir.is_dir() {
        return Err(bad_request("no files uploaded for this snapshot"));
    }

    // Bounded growth (R3): re-check both caps against actual disk usage
    // at commit time — the moment the snapshot becomes immutable history.
    // (The blob store lives under the root, so deduplicated blobs count
    // toward the cap once each, which is exactly the growth we cap.)
    let (used_bytes, committed_count) = disk_usage(&cfg.root);
    if used_bytes > cfg.max_bytes {
        tracing::warn!(
            used_bytes,
            max_bytes = cfg.max_bytes,
            "commit rejected: byte cap exceeded"
        );
        return Err(insufficient_storage("byte cap exceeded"));
    }
    if committed_count + 1 > cfg.max_snapshots {
        tracing::warn!(
            committed_count,
            max_snapshots = cfg.max_snapshots,
            "commit rejected: snapshot-count cap exceeded"
        );
        return Err(insufficient_storage(
            "committed-snapshot count cap exceeded — prune old snapshots on the target",
        ));
    }

    let cas_blobs: Option<Vec<String>> = if body.blobs.is_empty() {
        // Legacy (v2) push: envelope validation against the private
        // payload directory (finding 3a) — the receipt must describe
        // exactly the files the target actually holds. The target is
        // key-free — it cannot (and must not) verify the HMAC — but
        // count/size agreement catches truncated or corrupt pushes here,
        // and closes the lying-receipt bypass against the byte cap.
        // Receipt totals count PAYLOAD files only (manifest.json.enc is
        // not a manifest entry).
        let payload_dir = snap_dir.join(PAYLOAD_DIR);
        let mut uploaded_count: u64 = 0;
        let mut uploaded_bytes: u64 = 0;
        match std::fs::read_dir(&payload_dir) {
            Ok(rd) => {
                for entry in rd.flatten() {
                    if let Ok(meta) = entry.metadata()
                        && meta.is_file()
                    {
                        uploaded_count += 1;
                        uploaded_bytes += meta.len();
                    }
                }
            }
            Err(_) => {
                return Err(bad_request("no payload files uploaded for this snapshot"));
            }
        }
        if uploaded_count != receipt.file_count || uploaded_bytes != receipt.total_bytes {
            tracing::warn!(
                uploaded_count,
                receipt_file_count = receipt.file_count,
                uploaded_bytes,
                receipt_total_bytes = receipt.total_bytes,
                "commit rejected: receipt does not match received files"
            );
            return Err(bad_request(
                "receipt file_count/total_bytes do not match the uploaded payload files",
            ));
        }
        None
    } else {
        // CAS (v3) push: the target holds the manifest in the snapshot
        // dir and the referenced bytes in the shared blob store, so the
        // payload-dir count check does not apply. Envelope validation:
        // the manifest must be present and EVERY referenced blob must
        // already exist (hash-validated at PUT time). The byte cap stays
        // honest because it measures disk, not receipt numbers.
        for hash in &body.blobs {
            validate_blob_hash(hash)?;
            if !blob_path(&cfg.root, hash).is_file() {
                return Err(bad_request(
                    "commit references a blob the target does not hold",
                ));
            }
        }
        if !snap_dir.join(MANIFEST_FILE).is_file() {
            return Err(bad_request(
                "CAS commit requires the encrypted manifest to be uploaded",
            ));
        }
        Some(body.blobs)
    };

    // Pre-check durable retention state bounds BEFORE freezing `.committed`
    // on disk so a qualified commit at `max_snapshots + 1` refuses cleanly
    // instead of freezing a snapshot that cannot be recorded in state.
    if let (Some(engine), Some(guard_ref)) = (engine_for_commit.as_ref(), _remote_guard.as_ref()) {
        engine
            .check_commit_bounds_locked(guard_ref, &id)
            .map_err(route_err)?;
    }

    // Write receipt + optional blob index atomically via temp + sync_file +
    // rename + dir sync, sync manifest/snap_dir/root BEFORE publishing
    // `.committed`, then publish `.committed` atomically and freeze.
    // Readers and GC only ever inspect marker-bearing dirs, so a crash at any
    // point before `.committed` is renamed never produces a corrupt committed
    // snapshot that wedges GC/pruning.
    let snap_dir_commit = snap_dir.clone();
    let root_commit = cfg.root.clone();
    let receipt_bytes_commit = receipt_bytes.clone();
    let incoming_idx_commit = incoming_idx.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        write_file_atomic_synced(&snap_dir_commit.join(RECEIPT_FILE), &receipt_bytes_commit)?;
        if let Some(idx) = &incoming_idx_commit {
            write_file_atomic_synced(&snap_dir_commit.join(BLOBS_IDX_FILE), idx)?;
        }
        let manifest_path = snap_dir_commit.join(MANIFEST_FILE);
        if manifest_path.is_file() {
            let mf = std::fs::File::open(&manifest_path)?;
            crate::retention::sync_file(&mf)?;
        }
        freeze_tree(&snap_dir_commit)?;
        crate::retention::sync_dir(&snap_dir_commit)?;
        crate::retention::sync_dir(&root_commit)?;
        write_file_atomic_synced(&snap_dir_commit.join(COMMITTED_MARKER), b"1")?;
        set_readonly_file(&snap_dir_commit.join(COMMITTED_MARKER));
        set_readonly_dir(&snap_dir_commit);
        Ok(())
    })
    .await
    .map_err(|e| internal(std::io::Error::other(e)))?
    .map_err(internal)?;
    let _ = cas_blobs; // idx already written above

    if qualified_ctx.is_some() {
        // Qualified-protocol commit: compute the immutable envelope over
        // the STORED bytes (validating full blob hashes/content/length
        // and index uniqueness) and durably record envelope + monotonic
        // commit_sequence BEFORE the ACK. The commit publishes
        // TRANSPORT_COMMITTED_UNQUALIFIED only — it NEVER prunes.
        let engine = engine_for_commit.as_ref().expect("engine present").clone();
        let scope = receipt
            .coverage_summary
            .as_ref()
            .map(|s| s.scope.clone())
            .unwrap_or_default();
        // The op guard is already held above (remote-root→snapshot
        // ordering); the locked core runs synchronously under it.
        let guard_ref = _remote_guard.as_ref().expect("guard held");
        let rec = engine
            .record_qualified_commit_locked(guard_ref, &id, &scope)
            .map_err(route_err)?;
        info!(snapshot_id = %rec.snapshot_id, commit_sequence = rec.commit_sequence, "snapshot transport-committed (qualification pending verifier)");
        let body =
            serde_json::to_vec_pretty(&rec).map_err(|e| internal(std::io::Error::other(e)))?;
        return Ok(json_response(StatusCode::CREATED, body));
    }

    info!(snapshot_id = %id, cas = incoming_idx.is_some(), "snapshot committed (append-only)");
    // Stage05 B2a: the historical KEEP_N auto-prune-on-commit is
    // deliberately REMOVED. A new binary must not retain old
    // prune-on-commit behavior merely because KEEP_N is configured;
    // keep_n applies only after durable verifier qualification.
    Ok(text_response(
        StatusCode::CREATED,
        format!("committed {id}"),
    ))
}

/// Plain-text response helper.
fn text_response(code: StatusCode, body: String) -> axum::response::Response {
    (code, body).into_response()
}

/// JSON response helper.
fn json_response(code: StatusCode, body: Vec<u8>) -> axum::response::Response {
    (
        code,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response()
}

/// Map engine route errors onto HTTP responses.
fn route_err(e: RouteError) -> (StatusCode, String) {
    let code = match &e {
        RouteError::BadRequest(_) => StatusCode::BAD_REQUEST,
        RouteError::Forbidden(_) => StatusCode::FORBIDDEN,
        RouteError::NotFound(_) => StatusCode::NOT_FOUND,
        RouteError::Conflict(_) => StatusCode::CONFLICT,
        RouteError::TooManyChallenges => StatusCode::TOO_MANY_REQUESTS,
        RouteError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (code, e.message())
}

async fn list_snapshots(
    State(state): State<AgentState>,
    headers: HeaderMap,
) -> Result<Json<Vec<SnapshotReceipt>>, (StatusCode, String)> {
    let cfg = &state.cfg;
    auth_scope(&headers, cfg, "list_snapshots").ok_or(unauthorized())?;
    let mut receipts = Vec::new();
    let mut rd = tokio::fs::read_dir(&cfg.root).await.map_err(internal)?;
    while let Ok(Some(entry)) = rd.next_entry().await {
        let dir = entry.path();
        if is_blobs_dir_path(&dir) || !is_committed(&dir) {
            continue;
        }
        if let Ok(bytes) = tokio::fs::read(dir.join(RECEIPT_FILE)).await
            && let Ok(receipt) = serde_json::from_slice::<SnapshotReceipt>(&bytes)
        {
            receipts.push(receipt);
        }
    }
    receipts.sort_by_key(|r| std::cmp::Reverse(r.created_at)); // newest first
    Ok(Json(receipts))
}

async fn get_file(
    State(state): State<AgentState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<FilePathQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let cfg = &state.cfg;
    auth_scope(&headers, cfg, "get_file").ok_or(unauthorized())?;
    validate_snapshot_id(&id)?;
    let rel = validate_rel_path_read(&q.path)?;
    let snap_dir = cfg.root.join(&id);
    if !is_committed(&snap_dir) {
        return Err(not_found("snapshot not found"));
    }
    let bytes = tokio::fs::read(snap_dir.join(&rel))
        .await
        .map_err(|_| not_found("file not found"))?;
    Ok((StatusCode::OK, bytes))
}

#[derive(Deserialize)]
struct PruneQuery {
    keep: usize,
}

// ── content-addressed blob store (CAS, snapshot format v3) ───────────────
//
// Blobs are shared across snapshots, keyed by the SHA-256 of their
// ciphertext bytes. Write-once: PUT on an existing hash is a no-op; no
// route reachable by the append token deletes or overwrites a blob.

/// Exactly 64 lowercase hex chars — also the only characters that can
/// appear in a blob path segment, so a validated hash can never traverse.
fn validate_blob_hash(hash: &str) -> Result<(), (StatusCode, String)> {
    let ok = hash.len() == 64
        && hash
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if ok {
        Ok(())
    } else {
        Err(bad_request(
            "blob key must be exactly 64 lowercase hex chars",
        ))
    }
}

pub(crate) fn blob_path(root: &Path, hash: &str) -> PathBuf {
    root.join(BLOBS_DIR).join(&hash[..2]).join(hash)
}

/// RAII cleanup for a `.tmp-*` file: unlinks the temp file on any failure,
/// timeout, early return, or cancelled future unless disarmed after a
/// successful atomic rename.
pub(crate) struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Crash-safe atomic file write: write to a unique same-dir `.tmp-*` file
/// guarded by [`TempFileGuard`], flush + `retention::sync_file` (`F_FULLFSYNC`
/// -> `fsync(2)` fallback on Apple mounts), rename into place, disarm guard,
/// and sync the parent directory (`retention::sync_dir`).
fn write_file_atomic_synced(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = dest.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "dest has no parent dir")
    })?;
    std::fs::create_dir_all(parent)?;
    let fname = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = parent.join(format!(".tmp-{fname}-{}", uuid::Uuid::new_v4().simple()));
    let mut guard = TempFileGuard::new(tmp.clone());
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        crate::retention::sync_file(&f)?;
    }
    std::fs::rename(&tmp, dest)?;
    guard.disarm();
    crate::retention::sync_dir(parent)?;
    Ok(())
}

async fn write_file_atomic_synced_async(dest: PathBuf, bytes: Vec<u8>) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || write_file_atomic_synced(&dest, &bytes))
        .await
        .map_err(|e| std::io::Error::other(format!("spawn_blocking join: {e}")))?
}

/// Idempotent blob upload. The body is STREAMED to a temp sibling and
/// renamed into place only after the received bytes hash to the claimed
/// key — a PUT that dies mid-body unlinks its temp file (with startup
/// sweep as fallback), never leaving a truncated blob that later HEADs
/// would report as present.
async fn put_blob(
    State(state): State<AgentState>,
    headers: HeaderMap,
    axum::extract::Path(hash): axum::extract::Path<String>,
    body: axum::body::Body,
) -> Result<StatusCode, (StatusCode, String)> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let cfg = &state.cfg;
    let scope = auth_scope(&headers, cfg, "put_blob").ok_or(unauthorized())?;
    if scope == Scope::Verifier {
        return Err(forbidden("the verifier principal may not upload blobs"));
    }
    validate_blob_hash(&hash)?;

    // Stage05 B2a, qualified mode: an orphan blob PUT with NO admitted
    // incoming upload is refused — the CAS must never accumulate
    // unreachable bytes from source-side uploads that never commit.
    // Admission runs under `op_guard`, increments an RAII in-flight
    // counter (which defers `managed_gc` for the lifetime of this upload),
    // and IMMEDIATELY releases `op_guard` before streaming the body so a
    // slow or stalled upload cannot block commits, challenges, or
    // qualifications.
    let _in_flight_guard = match state.remote_engine() {
        Some(engine) => Some(engine.admit_blob_upload().await.map_err(route_err)?),
        None => None,
    };

    let final_path = blob_path(&cfg.root, &hash);
    if final_path.is_file() {
        // Write-once (R3): an existing blob is never rewritten.
        return Ok(StatusCode::OK);
    }
    // Baseline on-disk usage before streaming so each incoming chunk can
    // be checked incrementally against `cfg.max_bytes` (prevents unbounded
    // temp-file disk exhaustion before the final post-stream check).
    let (baseline_used_bytes, _) = disk_usage(&cfg.root);
    if baseline_used_bytes > cfg.max_bytes {
        tracing::warn!(
            used_bytes = baseline_used_bytes,
            max_bytes = cfg.max_bytes,
            "blob rejected: byte cap exceeded"
        );
        return Err(insufficient_storage("byte cap would be exceeded"));
    }

    let shard = final_path.parent().expect("blob path always has a shard");
    tokio::fs::create_dir_all(shard).await.map_err(internal)?;
    let tmp = shard.join(format!(".tmp-{hash}-{}", uuid::Uuid::new_v4().simple()));
    let mut tmp_guard = TempFileGuard::new(tmp.clone());

    {
        let mut file = tokio::fs::File::create(&tmp).await.map_err(internal)?;
        let mut hasher = Sha256::new();
        let mut stream = body.into_data_stream();
        let mut written_bytes: u64 = 0;
        loop {
            let next = tokio::time::timeout(state.blob_upload_idle_timeout, stream.next())
                .await
                .map_err(|_| {
                    tracing::warn!(
                        written_bytes,
                        "blob upload timed out waiting for body chunk"
                    );
                    (
                        StatusCode::REQUEST_TIMEOUT,
                        "blob upload timed out waiting for data".to_string(),
                    )
                })?;
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk.map_err(|e| internal(std::io::Error::other(e)))?;
            written_bytes = written_bytes.saturating_add(chunk.len() as u64);
            if baseline_used_bytes.saturating_add(written_bytes) > cfg.max_bytes {
                tracing::warn!(
                    used_bytes = baseline_used_bytes,
                    written_bytes,
                    max_bytes = cfg.max_bytes,
                    "blob rejected mid-stream: byte cap would be exceeded"
                );
                return Err(insufficient_storage("byte cap would be exceeded"));
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(internal)?;
        }
        file.flush().await.map_err(internal)?;
        let std_file = file.into_std().await;
        tokio::task::spawn_blocking(move || crate::retention::sync_file(&std_file))
            .await
            .map_err(|e| internal(std::io::Error::other(e)))?
            .map_err(internal)?;
        let written = hex::encode(hasher.finalize());
        if written != hash {
            return Err(bad_request(
                "blob bytes do not hash to the claimed key — refusing to store",
            ));
        }
    }

    // Re-check byte cap (R3) against actual filesystem usage in case
    // concurrent uploads grew disk while this stream was in flight — the
    // temp file lives under the root, so it is already counted.
    let (used_bytes, _) = disk_usage(&cfg.root);
    if used_bytes > cfg.max_bytes {
        tracing::warn!(
            used_bytes,
            max_bytes = cfg.max_bytes,
            "blob rejected: byte cap exceeded"
        );
        return Err(insufficient_storage("byte cap would be exceeded"));
    }

    // A racing PUT of the same blob may have completed meanwhile. Both
    // writers validated identical content by hash, so preferring the
    // no-op (drop our temp via `tmp_guard`) is always safe — and never
    // an overwrite.
    if final_path.is_file() {
        return Ok(StatusCode::OK);
    }
    tokio::fs::rename(&tmp, &final_path)
        .await
        .map_err(internal)?;
    tmp_guard.disarm();
    set_readonly_file(&final_path);
    let shard_buf = shard.to_path_buf();
    tokio::task::spawn_blocking(move || crate::retention::sync_dir(&shard_buf))
        .await
        .map_err(|e| internal(std::io::Error::other(e)))?
        .map_err(internal)?;
    Ok(StatusCode::CREATED)
}

async fn head_blob(
    State(state): State<AgentState>,
    headers: HeaderMap,
    axum::extract::Path(hash): axum::extract::Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let cfg = &state.cfg;
    auth_scope(&headers, cfg, "head_blob").ok_or(unauthorized())?;
    validate_blob_hash(&hash)?;
    if blob_path(&cfg.root, &hash).is_file() {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(not_found("blob not found"))
    }
}

/// Stream a blob back. Never buffered whole — a blob can be ~1 GB.
async fn get_blob(
    State(state): State<AgentState>,
    headers: HeaderMap,
    axum::extract::Path(hash): axum::extract::Path<String>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let cfg = &state.cfg;
    auth_scope(&headers, cfg, "get_blob").ok_or(unauthorized())?;
    validate_blob_hash(&hash)?;
    let path = blob_path(&cfg.root, &hash);
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| not_found("blob not found"))?;
    let stream = tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024);
    let body = axum::body::Body::from_stream(stream);
    Ok((
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/octet-stream"),
        )],
        body,
    ))
}

/// Admin-only retention: keep the newest `keep` committed snapshots,
/// delete older ones. This is the ONLY deletion path in the entire
/// system, and it is unreachable with the append token.
async fn prune(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Query(q): Query<PruneQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let cfg = &state.cfg;
    let scope = auth_scope(&headers, cfg, "prune").ok_or(unauthorized())?;
    if scope != Scope::Admin {
        return Err(forbidden("prune requires the target-side admin token"));
    }
    // Same rule as parse_keep_n for the env var: 0 would delete ALL
    // committed history — including the snapshot just pushed — so a
    // fat-fingered ?keep=0 must be rejected, not obeyed.
    if q.keep == 0 {
        return Err(bad_request(
            "keep must be >= 1 (keep=0 would delete ALL committed snapshots)",
        ));
    }
    // Stage05 B2a: on a remote-managed root, ordinary admin prune
    // follows the SAME qualified-retention rules (anchors + outstanding
    // candidates always survive; no created_at fallback when metadata
    // is missing/corrupt) or refuses — there is no bypass route.
    if state.root_is_remote_managed() {
        match state.remote_engine() {
            Some(engine) => {
                let pruned = engine
                    .managed_prune(q.keep)
                    .await
                    .map_err(|e| conflict(&e.to_string()))?;
                info!(
                    count = pruned.len(),
                    keep = q.keep,
                    "managed-pruned snapshots"
                );
                return Ok((
                    StatusCode::OK,
                    format!(
                        "pruned {} snapshot(s) (managed retention rules)",
                        pruned.len()
                    ),
                ));
            }
            None => {
                return Err(conflict(
                    "remote-managed root requires the qualification config to prune \
                     (conservative refusal)",
                ));
            }
        }
    }
    state
        .revalidate_root_owner()
        .map_err(|e| conflict(&e.to_string()))?;
    let pruned = prune_to(&cfg.root, q.keep).map_err(internal)?;
    info!(count = pruned.len(), keep = q.keep, "pruned old snapshots");
    Ok((
        StatusCode::OK,
        format!("pruned {} snapshot(s)", pruned.len()),
    ))
}

/// Keep the newest `keep` COMMITTED snapshots under `root`, delete older
/// ones, then garbage-collect blobs no longer referenced by ANY retained
/// snapshot (mark-and-sweep over the `blobs.idx` reference indexes).
/// Shared by the admin prune endpoint (explicit) and the automatic
/// post-commit retention (the agent's own authority — never reachable
/// with the append credential). Returns the pruned snapshot ids.
fn prune_to(root: &Path, keep: usize) -> std::io::Result<Vec<String>> {
    let mut committed: Vec<(chrono::DateTime<chrono::Utc>, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(root)?.flatten() {
        let dir = entry.path();
        if is_blobs_dir_path(&dir) || !dir.is_dir() || !is_committed(&dir) {
            continue;
        }
        let Ok(bytes) = std::fs::read(dir.join(RECEIPT_FILE)) else {
            continue;
        };
        if let Ok(receipt) = serde_json::from_slice::<SnapshotReceipt>(&bytes) {
            committed.push((receipt.created_at, dir));
        }
    }
    committed.sort_by_key(|a| std::cmp::Reverse(a.0)); // newest first
    let mut pruned = Vec::new();
    for (_, dir) in committed.iter().skip(keep) {
        unfreeze_and_remove(dir)?;
        pruned.push(
            dir.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
    }
    let swept = gc_blobs(root)?;
    if swept > 0 {
        info!(count = swept, "blob GC removed unreferenced blobs");
    }
    Ok(pruned)
}

/// Blobs younger than this are never GC'd, even when unreferenced: an
/// in-flight push (blobs uploaded, commit pending — possibly for hours on
/// the initial full push) must survive another client's commit firing the
/// auto-prune GC, and a failed-then-retried push re-uses its already-
/// uploaded blobs via HEAD-skip.
pub const BLOB_GC_GRACE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Mark-and-sweep the blob store: a blob survives iff some committed
/// snapshot's `blobs.idx` references it, OR it is younger than
/// [`BLOB_GC_GRACE`] (in-flight push protection). Legacy (v2) snapshots
/// hold private payload copies and contribute no marks. This runs ONLY
/// inside [`prune_to`] and at startup — the admin-authority deletion
/// paths.
fn gc_blobs(root: &Path) -> std::io::Result<usize> {
    let blobs_root = root.join(BLOBS_DIR);
    if !blobs_root.is_dir() {
        return Ok(0);
    }
    let mut referenced = std::collections::HashSet::new();
    for entry in std::fs::read_dir(root)?.flatten() {
        let dir = entry.path();
        if is_blobs_dir_path(&dir) || !dir.is_dir() || !is_committed(&dir) {
            continue;
        }
        let receipt_path = dir.join(RECEIPT_FILE);
        if receipt_path.exists() {
            let receipt_bytes = std::fs::read(&receipt_path)?;
            let receipt: SnapshotReceipt =
                serde_json::from_slice(&receipt_bytes).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "committed snapshot has a corrupt receipt — aborting blob GC",
                    )
                })?;
            if receipt.version < 3 {
                continue;
            }
        }
        let idx_bytes = std::fs::read(dir.join(BLOBS_IDX_FILE)).map_err(|e| {
            std::io::Error::new(
                e.kind(),
                "committed snapshot lacks a readable blobs.idx — aborting blob GC",
            )
        })?;
        let hashes: Vec<String> = serde_json::from_slice(&idx_bytes).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "committed snapshot has a malformed blobs.idx — aborting blob GC",
            )
        })?;
        for h in &hashes {
            if h.len() != 64
                || !h
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "committed snapshot blobs.idx carries a malformed hash — aborting blob GC",
                ));
            }
        }
        referenced.extend(hashes);
    }
    let grace_cutoff = std::time::SystemTime::now()
        .checked_sub(BLOB_GC_GRACE)
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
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
            // In-flight-push protection: only collect aged orphans. (chmod
            // does not touch mtime, so a frozen blob keeps its upload
            // time.)
            let aged = blob
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .is_some_and(|t| t < grace_cutoff);
            if !aged {
                continue;
            }
            // Blobs are chmod'd read-only; make writable before unlink so
            // Windows (where readonly blocks deletion) can remove it too.
            make_writable_file(&path);
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

// ── retention qualification routes (Stage05 B2a) ─────────────────────────

/// GET /v1/retention/capabilities — append, verifier AND admin may read.
/// Mode `QUALIFIED_V1` only when safely configured + initialized;
/// `CONSERVATIVE_NO_PRUNE` (protocol 0) otherwise. No secrets.
async fn retention_capabilities(
    State(state): State<AgentState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    auth_scope(&headers, &state.cfg, "retention_capabilities").ok_or(unauthorized())?;
    match state.remote_engine() {
        Some(engine) => {
            let caps = engine.capabilities().map_err(route_err)?;
            let body =
                serde_json::to_vec_pretty(&caps).map_err(|e| internal(std::io::Error::other(e)))?;
            Ok((
                StatusCode::OK,
                [(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("application/json"),
                )],
                body,
            ))
        }
        None => {
            // Explicit conservative mode: capability protocol 0, no
            // automatic pruning, no anchor knowledge.
            let caps = remote_retention::CapabilitiesResponse {
                protocol_version: 0,
                target_id: String::new(),
                recovery_domain: String::new(),
                key_epoch: 0,
                verifier_epoch: None,
                allowed_scopes: Vec::new(),
                mode: MODE_CONSERVATIVE_NO_PRUNE.to_string(),
                anchors: Vec::new(),
            };
            let body =
                serde_json::to_vec_pretty(&caps).map_err(|e| internal(std::io::Error::other(e)))?;
            Ok((
                StatusCode::OK,
                [(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("application/json"),
                )],
                body,
            ))
        }
    }
}

/// POST /v1/retention/challenges — VERIFIER ONLY (the admin token does
/// NOT authenticate as the verifier here; a forged verifier_id/role in
/// the body cannot override the bearer scope).
async fn retention_create_challenge(
    State(state): State<AgentState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    // Bearer role BEFORE body parsing (I2): authorization precedence over
    // validation — a malformed body from a non-verifier principal still
    // gets 403/401, never a 422 leak.
    let scope =
        auth_scope(&headers, &state.cfg, "retention_create_challenge").ok_or(unauthorized())?;
    if scope != Scope::Verifier {
        return Err(forbidden("challenge creation is verifier-only"));
    }
    let req: remote_retention::ChallengeRequest = serde_json::from_slice(&body).map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("invalid challenge request: {e}"),
        )
    })?;
    let Some(engine) = state.remote_engine() else {
        return Err(conflict(
            "agent is not qualification-configured (conservative mode)",
        ));
    };
    let resp = engine.create_challenge(&req).await.map_err(route_err)?;
    let body = serde_json::to_vec_pretty(&resp).map_err(|e| internal(std::io::Error::other(e)))?;
    Ok((
        StatusCode::CREATED,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        )],
        body,
    ))
}

/// POST /v1/retention/qualify — VERIFIER ONLY.
async fn retention_qualify(
    State(state): State<AgentState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    // Bearer role BEFORE body parsing (I2) — same precedence rule as the
    // challenge route.
    let scope = auth_scope(&headers, &state.cfg, "retention_qualify").ok_or(unauthorized())?;
    if scope != Scope::Verifier {
        return Err(forbidden("qualification is verifier-only"));
    }
    let req: remote_retention::QualifyRequest = serde_json::from_slice(&body).map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("invalid qualify request: {e}"),
        )
    })?;
    let Some(engine) = state.remote_engine() else {
        return Err(conflict(
            "agent is not qualification-configured (conservative mode)",
        ));
    };
    let ack = engine.qualify(&req).await.map_err(route_err)?;
    let body = serde_json::to_vec_pretty(&ack).map_err(|e| internal(std::io::Error::other(e)))?;
    Ok((
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        )],
        body,
    ))
}

/// GET /v1/retention/anchors — all three read roles.
async fn retention_anchors(
    State(state): State<AgentState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    auth_scope(&headers, &state.cfg, "retention_anchors").ok_or(unauthorized())?;
    let Some(engine) = state.remote_engine() else {
        return Err(conflict(
            "agent is not qualification-configured (conservative mode)",
        ));
    };
    let resp = engine.anchors().map_err(route_err)?;
    let body = serde_json::to_vec_pretty(&resp).map_err(|e| internal(std::io::Error::other(e)))?;
    Ok((
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        )],
        body,
    ))
}

/// POST /v1/retention/challenges/{challenge_id}/cancel — the verifier
/// owning the current challenge, or the admin. Releases ONLY that
/// candidate pin, never any anchor; idempotent; no prune implied.
async fn retention_cancel_challenge(
    State(state): State<AgentState>,
    headers: HeaderMap,
    axum::extract::Path(challenge_id): axum::extract::Path<String>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let scope =
        auth_scope(&headers, &state.cfg, "retention_cancel_challenge").ok_or(unauthorized())?;
    if scope == Scope::Append {
        return Err(forbidden(
            "cancellation is an explicit verifier/admin action — the append source has no \
             authority",
        ));
    }
    let Some(engine) = state.remote_engine() else {
        return Err(conflict(
            "agent is not qualification-configured (conservative mode)",
        ));
    };
    engine
        .cancel_challenge(&challenge_id, scope == Scope::Admin)
        .await
        .map_err(route_err)?;
    Ok((
        StatusCode::OK,
        "challenge cancelled (candidate pin released)",
    ))
}

// ── helpers ──────────────────────────────────────────────────────────────

/// GET /v1/retention/candidates — VERIFIER ONLY (Stage06 B2b1): the
/// independently protected worker's discovery surface. Append and admin
/// both get 403 (real route denial, not an enum test), unauthenticated
/// gets 401. Read-only; never challenges/promotes/prunes.
async fn retention_candidates(
    State(state): State<AgentState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    // Bearer role BEFORE anything else (same precedence rule as the
    // other verifier-only routes).
    let scope = auth_scope(&headers, &state.cfg, "retention_candidates").ok_or(unauthorized())?;
    if scope != Scope::Verifier {
        return Err(forbidden(
            "candidate discovery is verifier-only — the append source and the admin cannot \\
             drive verification",
        ));
    }
    let Some(engine) = state.remote_engine() else {
        return Err(conflict(
            "agent is not qualification-configured (conservative mode)",
        ));
    };
    let resp = engine.candidates().map_err(route_err)?;
    let body = serde_json::to_vec_pretty(&resp).map_err(|e| internal(std::io::Error::other(e)))?;
    Ok((
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        )],
        body,
    ))
}

/// GET /v1/snapshots/{id}/blobs.idx — literal stored reference index of
/// a COMMITTED snapshot, for the verifier's exact target-bound envelope
/// recomputation (the generic file route deliberately never serves
/// commit-owned files). Any authenticated read role; the index is a
/// list of opaque hashes — PHI-free.
async fn get_blobs_idx(
    State(state): State<AgentState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let cfg = &state.cfg;
    auth_scope(&headers, cfg, "get_blobs_idx").ok_or(unauthorized())?;
    validate_snapshot_id(&id)?;
    let snap_dir = cfg.root.join(&id);
    if !is_committed(&snap_dir) {
        return Err(not_found("snapshot not found"));
    }
    let bytes = tokio::fs::read(snap_dir.join(BLOBS_IDX_FILE))
        .await
        .map_err(|_| not_found("blobs.idx not found"))?;
    Ok((
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/octet-stream"),
        )],
        bytes,
    ))
}

/// Commit marker shared with the folder store (`store.rs`) — layout parity.
pub const COMMITTED_MARKER: &str = ".committed";

fn is_committed(snap_dir: &Path) -> bool {
    snap_dir.join(COMMITTED_MARKER).exists()
}

/// Same check, crate-visible for the remote retention module.
pub(crate) fn is_committed_marker_present(snap_dir: &Path) -> bool {
    is_committed(snap_dir)
}

/// True when `path`'s basename is the shared CAS blob directory (`blobs`),
/// matched ASCII case-insensitively so case-insensitive filesystems
/// (APFS/NTFS) can never alias the blob store as a snapshot directory.
pub(crate) fn is_blobs_dir_path(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case(BLOBS_DIR))
}

fn validate_snapshot_id(id: &str) -> Result<(), (StatusCode, String)> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        // The shared blob store lives at <root>/blobs — a snapshot with
        // this id (in ANY ASCII casing on case-insensitive filesystems like
        // APFS/NTFS) would alias it: put_file could write unvalidated bytes
        // straight into blob paths, and a "commit" would freeze the whole
        // store read-only. Reserved, period.
        && !id.eq_ignore_ascii_case(BLOBS_DIR);
    if ok {
        Ok(())
    } else {
        Err(bad_request("invalid snapshot id"))
    }
}

/// Relative path inside a snapshot for WRITES: no traversal, no absolute,
/// bounded charset, and not the commit marker or the receipt (the receipt
/// is written only by the commit handler).
fn validate_rel_path(rel: &str) -> Result<PathBuf, (StatusCode, String)> {
    validate_rel_path_impl(rel, false)
}

/// Relative path for READS: same constraints, but `receipt.json` is
/// readable (pulls and listing fetch it).
fn validate_rel_path_read(rel: &str) -> Result<PathBuf, (StatusCode, String)> {
    validate_rel_path_impl(rel, true)
}

fn validate_rel_path_impl(rel: &str, allow_receipt: bool) -> Result<PathBuf, (StatusCode, String)> {
    if rel.is_empty()
        || rel.len() > 128
        || rel.starts_with('/')
        || rel.ends_with('/')
        || rel.contains("//")
        || !rel
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
    {
        return Err(bad_request("invalid file path"));
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(bad_request("invalid file path"));
    }
    // Require every component to be `Component::Normal` — rejects `./`,
    // `../`, root prefixes, and any non-canonical traversal segment.
    let mut normalized = PathBuf::new();
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Normal(seg) => {
                let Some(s) = seg.to_str() else {
                    return Err(bad_request("invalid file path"));
                };
                parts.push(s);
                normalized.push(s);
            }
            _ => return Err(bad_request("invalid file path")),
        }
    }
    if parts.is_empty() {
        return Err(bad_request("invalid file path"));
    }
    let norm_str = parts.join("/");
    // `Path::components()` silently strips interior `/./` segments, so also
    // require the raw path to match the canonical `Normal`-component join
    // byte-for-byte (rejects `payload/./f.bin` as well as `./` / `//`).
    if norm_str != rel {
        return Err(bad_request("invalid file path"));
    }
    // Commit-owned files are rejected case-insensitively on the normalized
    // path so case-insensitive filesystems (APFS/NTFS) and `./` prefixes
    // can never forge commit markers, receipts, or GC reference indexes.
    if norm_str.eq_ignore_ascii_case(COMMITTED_MARKER)
        || norm_str.eq_ignore_ascii_case(BLOBS_IDX_FILE)
        || (norm_str.eq_ignore_ascii_case(RECEIPT_FILE)
            && !(allow_receipt && norm_str == RECEIPT_FILE))
    {
        return Err(bad_request("invalid file path"));
    }
    Ok(normalized)
}

fn freeze_tree(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            freeze_tree(&path)?;
            set_readonly_dir(&path);
        } else {
            set_readonly_file(&path);
        }
    }
    Ok(())
}

pub(crate) fn unfreeze_and_remove(dir: &Path) -> std::io::Result<()> {
    fn unfreeze(d: &Path) -> std::io::Result<()> {
        for entry in std::fs::read_dir(d)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                unfreeze(&path)?;
                let _ = std::fs::set_permissions(&path, writable_dir(&path)?);
            } else {
                // Frozen files are 0444 — on Windows readonly blocks
                // unlink, so clear the bit on files too, not just dirs.
                make_writable_file(&path);
            }
        }
        let _ = std::fs::set_permissions(d, writable_dir(d)?);
        Ok(())
    }
    unfreeze(dir)?;
    std::fs::remove_dir_all(dir)
}

#[cfg(unix)]
pub(crate) fn set_readonly_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444));
}

#[cfg(unix)]
fn set_readonly_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555));
}

#[cfg(unix)]
fn writable_dir(_path: &Path) -> std::io::Result<std::fs::Permissions> {
    use std::os::unix::fs::PermissionsExt;
    Ok(std::fs::Permissions::from_mode(0o755))
}

/// Clear the read-only bit so a frozen file can be unlinked (GC). The
/// blob shard directories are never frozen, so directory writability is
/// not a concern here.
#[cfg(unix)]
pub(crate) fn make_writable_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
}

#[cfg(not(unix))]
pub(crate) fn set_readonly_file(_path: &Path) {}
#[cfg(not(unix))]
fn set_readonly_dir(_path: &Path) {}
#[cfg(not(unix))]
pub(crate) fn make_writable_file(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(path, perms);
    }
}
// Windows Permissions only exposes the readonly bit — clone the
// directory's current permissions with readonly cleared. (Permissions
// has no portable constructor; that was the Windows build failure.)
#[cfg(not(unix))]
fn writable_dir(path: &Path) -> std::io::Result<std::fs::Permissions> {
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_readonly(false);
    Ok(perms)
}

fn unauthorized() -> (StatusCode, String) {
    (
        StatusCode::UNAUTHORIZED,
        "invalid or missing bearer token".into(),
    )
}
fn forbidden(msg: &str) -> (StatusCode, String) {
    (StatusCode::FORBIDDEN, msg.into())
}
fn conflict(msg: &str) -> (StatusCode, String) {
    (StatusCode::CONFLICT, msg.into())
}
fn insufficient_storage(msg: &str) -> (StatusCode, String) {
    (StatusCode::INSUFFICIENT_STORAGE, msg.into())
}
fn bad_request(msg: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.into())
}
fn not_found(msg: &str) -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, msg.into())
}
fn internal(e: std::io::Error) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_path_validation_blocks_traversal_and_marker_files() {
        assert!(validate_rel_path("payload/f000000.bin").is_ok());
        assert!(validate_rel_path("manifest.json.enc").is_ok());
        assert!(validate_rel_path("../escape").is_err());
        assert!(validate_rel_path("/absolute").is_err());
        assert!(validate_rel_path("payload/../../x").is_err());
        assert!(
            validate_rel_path(RECEIPT_FILE).is_err(),
            "receipt is commit-owned"
        );
        assert!(validate_rel_path(".committed").is_err());
        assert!(validate_rel_path("payload/a b.bin").is_err(), "no spaces");
    }

    #[test]
    fn snapshot_id_validation() {
        assert!(validate_snapshot_id("snap-20260820T010203Z-ab12cd").is_ok());
        assert!(validate_snapshot_id("../etc").is_err());
        assert!(validate_snapshot_id("a b").is_err());
        assert!(validate_snapshot_id("").is_err());
    }

    #[test]
    fn sweep_removes_stale_incoming_but_never_committed() {
        let root = tempfile::TempDir::new().unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60 * 24 * 8);

        // A committed snapshot (marker + receipt).
        let committed = root.path().join("snap-committed");
        std::fs::create_dir_all(committed.join("payload")).unwrap();
        std::fs::write(committed.join(".committed"), b"1").unwrap();
        std::fs::write(committed.join("receipt.json"), b"{}").unwrap();
        // Age it past the cutoff — committed history is never swept.
        set_mtime_old(&committed.join(".committed"), old);

        // A crashed in-flight upload, stale (every path inside aged —
        // the sweep judges by the NEWEST mtime, dirs included).
        let incoming = root.path().join("snap-crashed");
        std::fs::create_dir_all(incoming.join("payload")).unwrap();
        std::fs::write(incoming.join("payload/f000000.bin"), b"bytes").unwrap();
        set_mtime_old(&incoming, old);
        set_mtime_old(&incoming.join("payload"), old);
        set_mtime_old(&incoming.join("payload/f000000.bin"), old);

        // A FRESH in-flight upload — recent, must survive.
        let fresh = root.path().join("snap-inprogress");
        std::fs::create_dir_all(fresh.join("payload")).unwrap();
        std::fs::write(fresh.join("payload/f000000.bin"), b"bytes").unwrap();

        let swept = sweep_stale_incoming(
            root.path(),
            std::time::SystemTime::now() - STALE_INCOMING_AFTER,
        );
        assert_eq!(swept, vec!["snap-crashed".to_string()]);
        assert!(committed.join(".committed").exists(), "committed survives");
        assert!(fresh.join("payload/f000000.bin").exists(), "fresh survives");
        assert!(!incoming.exists(), "stale incoming removed");
    }

    fn set_mtime_old(path: &Path, t: std::time::SystemTime) {
        // Read-only handle works for directories too (futimens checks
        // ownership, not fd access mode; the test owns everything).
        let f = std::fs::File::open(path).unwrap();
        f.set_modified(t).unwrap();
    }
    #[test]
    fn reserved_names_are_rejected() {
        // The blob store must not be addressable as a snapshot id…
        assert!(
            validate_snapshot_id(BLOBS_DIR).is_err(),
            "'blobs' aliases the blob store"
        );
        assert!(validate_snapshot_id("snap-ok-1").is_ok());
        // …and the GC reference index is commit-owned.
        assert!(
            validate_rel_path(BLOBS_IDX_FILE).is_err(),
            "blobs.idx is commit-owned"
        );
        assert!(validate_rel_path_read(BLOBS_IDX_FILE).is_err());
    }

    #[test]
    fn gc_respects_grace_window_and_references() {
        let root = tempfile::TempDir::new().unwrap();
        let mk_blob = |hash: &str| {
            let p = root.path().join(BLOBS_DIR).join(&hash[..2]).join(hash);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"blob").unwrap();
            set_readonly_file(&p);
            p
        };
        let referenced = mk_blob(&"a".repeat(64));
        let fresh_orphan = mk_blob(&"b".repeat(64));
        let aged_orphan = mk_blob(&"c".repeat(64));
        // A committed snapshot referencing the first blob.
        let snap = root.path().join("snap-ref");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join(".committed"), b"1").unwrap();
        std::fs::write(
            snap.join(BLOBS_IDX_FILE),
            serde_json::to_vec(&vec!["a".repeat(64)]).unwrap(),
        )
        .unwrap();
        // Age the third blob past the grace window (clear readonly first;
        // futimens needs ownership only, but be tidy).
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            #[cfg(unix)]
            std::fs::set_permissions(&aged_orphan, std::fs::Permissions::from_mode(0o644)).unwrap();
            let f = std::fs::File::open(&aged_orphan).unwrap();
            f.set_modified(
                std::time::SystemTime::now() - BLOB_GC_GRACE - std::time::Duration::from_secs(60),
            )
            .unwrap();
        }

        let removed = gc_blobs(root.path()).unwrap();
        assert_eq!(removed, 1, "only the aged orphan is collected");
        assert!(referenced.is_file(), "referenced blob survives");
        assert!(
            fresh_orphan.is_file(),
            "fresh orphan survives (in-flight push protection)"
        );
        assert!(!aged_orphan.exists(), "aged orphan collected");
    }

    #[test]
    fn keep_n_parsing() {
        // Absent → keep everything (manual pruning only).
        assert_eq!(parse_keep_n(None).unwrap(), None);
        // Normal value.
        assert_eq!(parse_keep_n(Some("90")).unwrap(), Some(90));
        // Zero would delete ALL history after every commit — rejected.
        assert!(parse_keep_n(Some("0")).is_err());
        // Non-numeric junk — rejected with a clear message.
        assert!(parse_keep_n(Some("many")).is_err());
    }

    #[test]
    fn rel_path_rejects_dot_slash_uppercase_and_non_normal_components() {
        for bad_write in [
            "./.committed",
            "./receipt.json",
            "./blobs.idx",
            "RECEIPT.JSON",
            "Receipt.Json",
            ".COMMITTED",
            ".Committed",
            "BLOBS.IDX",
            "Blobs.Idx",
            "payload//f.bin",
            "payload/",
            "/manifest.json.enc",
            "payload/./f.bin",
            "payload/../receipt.json",
            ".",
            "..",
        ] {
            assert!(
                validate_rel_path(bad_write).is_err(),
                "write path {bad_write:?} must be rejected"
            );
        }
        // Reads allow exact lowercase `receipt.json`, but still reject
        // `./receipt.json`, uppercase `RECEIPT.JSON`, `.committed`, `blobs.idx`, etc.
        assert!(validate_rel_path_read(RECEIPT_FILE).is_ok());
        for bad_read in [
            "./receipt.json",
            "RECEIPT.JSON",
            "./.committed",
            ".COMMITTED",
            "./blobs.idx",
            "BLOBS.IDX",
            "payload//f.bin",
            "payload/./f.bin",
        ] {
            assert!(
                validate_rel_path_read(bad_read).is_err(),
                "read path {bad_read:?} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn blobs_case_insensitive_rejected_on_upload_commit_and_prune() {
        for alias in ["blobs", "BLOBS", "Blobs", "bLoBs"] {
            assert!(
                validate_snapshot_id(alias).is_err(),
                "snapshot id {alias:?} must be rejected"
            );
        }

        let root = tempfile::TempDir::new().unwrap();
        let cfg = AgentConfig {
            root: root.path().to_path_buf(),
            append_token: "append-tok".into(),
            admin_token: "admin-tok".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_snapshots: 10,
            keep_n: None,
            qualification: None,
        };
        let app = router(cfg).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Attempt to upload into snapshot id `BLOBS` — must fail with 400.
        let r = http
            .put(format!("{base}/v1/snapshots/BLOBS/file?path=payload/f.bin"))
            .bearer_auth("append-tok")
            .body(b"evil".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);

        // Attempt to commit snapshot id `BLOBS` — must fail with 400.
        let fake_receipt = SnapshotReceipt {
            version: 2,
            snapshot_id: "BLOBS".into(),
            created_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            file_count: 0,
            total_bytes: 0,
            recording_count: 0,
            hmac_tag: "b".repeat(64),
            coverage_summary: None,
        };
        let r = http
            .post(format!("{base}/v1/snapshots/BLOBS/commit"))
            .bearer_auth("append-tok")
            .json(&fake_receipt)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);

        // Also test `./.committed`, `./receipt.json`, `./blobs.idx`, `RECEIPT.JSON`, `.COMMITTED`
        // over HTTP PUT to a valid snapshot id — all must return 400.
        for bad_path in [
            "./.committed",
            "./receipt.json",
            "./blobs.idx",
            "RECEIPT.JSON",
            ".COMMITTED",
        ] {
            let r = http
                .put(format!(
                    "{base}/v1/snapshots/snap-valid-1/file?path={bad_path}"
                ))
                .bearer_auth("append-tok")
                .body(b"forged".to_vec())
                .send()
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                reqwest::StatusCode::BAD_REQUEST,
                "PUT path={bad_path} must return 400"
            );
        }

        // Defense-in-depth: even if `blobs/` contains a stray `.committed`
        // and `receipt.json` alongside a real blob, `list_snapshots`,
        // `prune_to`, `gc_blobs`, and `sweep_stale_incoming` must skip it
        // and never delete the shared blob store.
        let blobs_dir = root.path().join(BLOBS_DIR);
        let blob_hash = "c".repeat(64);
        let blob_file = blob_path(root.path(), &blob_hash);
        std::fs::create_dir_all(blob_file.parent().unwrap()).unwrap();
        std::fs::write(&blob_file, b"precious-blob").unwrap();
        std::fs::write(blobs_dir.join(COMMITTED_MARKER), b"1").unwrap();
        std::fs::write(
            blobs_dir.join(RECEIPT_FILE),
            serde_json::to_vec(&fake_receipt).unwrap(),
        )
        .unwrap();

        // Also plant one real committed snapshot so `prune_to(keep=1)` would
        // delete any older committed dir if `blobs` were not skipped.
        let real_snap = root.path().join("snap-real-1");
        std::fs::create_dir_all(&real_snap).unwrap();
        let real_receipt = SnapshotReceipt {
            version: 3,
            snapshot_id: "snap-real-1".into(),
            created_at: chrono::Utc::now(),
            file_count: 1,
            total_bytes: 13,
            recording_count: 1,
            hmac_tag: "e".repeat(64),
            coverage_summary: None,
        };
        std::fs::write(
            real_snap.join(RECEIPT_FILE),
            serde_json::to_vec(&real_receipt).unwrap(),
        )
        .unwrap();
        std::fs::write(
            real_snap.join(BLOBS_IDX_FILE),
            serde_json::to_vec(&vec![blob_hash.clone()]).unwrap(),
        )
        .unwrap();
        std::fs::write(real_snap.join(COMMITTED_MARKER), b"1").unwrap();

        let listed: Vec<SnapshotReceipt> = http
            .get(format!("{base}/v1/snapshots"))
            .bearer_auth("append-tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].snapshot_id, "snap-real-1");

        let pruned = prune_to(root.path(), 1).unwrap();
        assert!(pruned.is_empty(), "blobs must never be pruned: {pruned:?}");
        assert!(blob_file.is_file(), "shared blob store must survive prune");

        server.abort();
    }

    #[test]
    fn lock_snapshot_evicts_only_idle_entries() {
        let root = tempfile::TempDir::new().unwrap();
        let state = AgentState::try_new(AgentConfig {
            root: root.path().to_path_buf(),
            append_token: "append-tok".into(),
            admin_token: "admin-tok".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_snapshots: 100,
            keep_n: None,
            qualification: None,
        })
        .unwrap();

        // Hold an active reference to `active-snap` across the 10,000-entry eviction.
        let active = state.lock_snapshot("active-snap");
        for i in 0..10_005 {
            let _idle = state.lock_snapshot(&format!("idle-{i}"));
        }
        let map_len = state.locks.lock().unwrap().len();
        assert!(
            map_len <= 10,
            "idle entries should have been evicted, found {map_len}"
        );
        let active_again = state.lock_snapshot("active-snap");
        assert!(
            std::sync::Arc::ptr_eq(&active, &active_again),
            "active snapshot lock must not be evicted while held"
        );
    }

    #[tokio::test]
    async fn put_blob_releases_op_guard_defers_gc_enforces_cap_and_timeout() {
        use sha2::{Digest, Sha256};

        let root = tempfile::TempDir::new().unwrap();
        let qcfg = remote_retention::AgentQualificationConfig {
            version: 1,
            target_id: "0f0e0d0c-0b0a-4901-8201-030405060708".to_string(),
            recovery_domain: "ab".repeat(32),
            key_epoch: 1,
            state_key: [0x22; 32],
            verifier_id: "1f0e0d0c-0b0a-4901-8201-030405060709".to_string(),
            verifier_epoch: 1,
            verifier_token: "verifier-tok".to_string(), // foreman:allow — fixture token literal
            allowed_scopes: vec!["DEVICE".to_string()],
        };
        let mut state = AgentState::try_new(AgentConfig {
            root: root.path().to_path_buf(),
            append_token: "append-tok".into(),
            admin_token: "admin-tok".into(),
            max_bytes: 512 * 1024,
            max_snapshots: 10,
            keep_n: None,
            qualification: Some(qcfg),
        })
        .unwrap();
        state.blob_upload_idle_timeout = std::time::Duration::from_millis(250);
        let engine = state.remote_engine().unwrap();

        // Create an admitted incoming snapshot dir so qualified-mode blob PUTs are admitted.
        let incoming = root.path().join("snap-incoming-1");
        std::fs::create_dir_all(&incoming).unwrap();

        // Plant an aged orphan blob so we can verify managed_gc defers while an upload is active.
        let aged_hash = "9".repeat(64);
        let aged_path = blob_path(root.path(), &aged_hash);
        std::fs::create_dir_all(aged_path.parent().unwrap()).unwrap();
        std::fs::write(&aged_path, b"old-orphan").unwrap();
        {
            let f = std::fs::File::open(&aged_path).unwrap();
            f.set_modified(
                std::time::SystemTime::now() - BLOB_GC_GRACE - std::time::Duration::from_secs(60),
            )
            .unwrap();
        }

        let app = router_from_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let http = reqwest::Client::new();

        // 1. Streaming upload paused mid-body: op_guard must NOT be held,
        //    in_flight counter == 1, and managed_gc defers!
        let part1 = b"hello-part-1-";
        let part2 = b"hello-part-2";
        let mut full = Vec::new();
        full.extend_from_slice(part1);
        full.extend_from_slice(part2);
        let hash = hex::encode(Sha256::digest(&full));

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
        let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
        let put_url = format!("{base}/v1/blobs/{hash}");
        let client_clone = http.clone();
        let upload_task = tokio::spawn(async move {
            client_clone
                .put(put_url)
                .bearer_auth("append-tok")
                .body(reqwest::Body::wrap_stream(stream))
                .send()
                .await
                .unwrap()
                .status()
        });

        tx.send(Ok(part1.to_vec())).await.unwrap();
        // Wait until the server admits the upload and increments in_flight_blob_uploads.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while engine.in_flight_blob_uploads() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for in_flight_blob_uploads > 0"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // Remove the incoming dir while the blob PUT is still in flight so we
        // prove the RAII counter alone defers managed_gc AND op_guard is NOT held!
        std::fs::remove_dir_all(&incoming).unwrap();
        let guard_res =
            tokio::time::timeout(std::time::Duration::from_millis(100), engine.op_guard()).await;
        assert!(
            guard_res.is_ok(),
            "op_guard must NOT be held across put_blob upload stream"
        );
        drop(guard_res);

        let gc_count = engine.managed_gc().await.unwrap();
        assert_eq!(
            gc_count, 0,
            "managed_gc must defer while blob PUT is active"
        );
        assert!(aged_path.is_file(), "aged orphan must survive deferred GC");

        // Finish the stream.
        tx.send(Ok(part2.to_vec())).await.unwrap();
        drop(tx);
        let status = upload_task.await.unwrap();
        assert_eq!(status, reqwest::StatusCode::CREATED);
        assert_eq!(engine.in_flight_blob_uploads(), 0);
        assert!(blob_path(root.path(), &hash).is_file());

        // 2. Idle timeout test: stalled stream returns 408 and cleans up `.tmp-*`.
        std::fs::create_dir_all(&incoming).unwrap();
        let stalled_hash = "d".repeat(64);
        let (tx_stall, mut rx_stall) =
            tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(2);
        let stall_stream = futures_util::stream::poll_fn(move |cx| rx_stall.poll_recv(cx));
        let stall_resp = http
            .put(format!("{base}/v1/blobs/{stalled_hash}"))
            .bearer_auth("append-tok")
            .body(reqwest::Body::wrap_stream(stall_stream))
            .send();
        // Send one small chunk then stall past the 250ms idle timeout.
        tx_stall.send(Ok(b"partial".to_vec())).await.unwrap();
        let resp = stall_resp.await.unwrap();
        drop(tx_stall);
        assert_eq!(resp.status(), reqwest::StatusCode::REQUEST_TIMEOUT);
        assert_eq!(engine.in_flight_blob_uploads(), 0);
        let shard_d = root.path().join(BLOBS_DIR).join("dd");
        if shard_d.is_dir() {
            let temps: Vec<_> = std::fs::read_dir(&shard_d)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
                .collect();
            assert!(
                temps.is_empty(),
                "timed-out upload must unlink .tmp-* files: {temps:?}"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn put_blob_enforces_incremental_max_bytes_and_unlinks_temp() {
        use sha2::{Digest, Sha256};

        let root = tempfile::TempDir::new().unwrap();
        let cfg = AgentConfig {
            root: root.path().to_path_buf(),
            append_token: "append-tok".into(),
            admin_token: "admin-tok".into(),
            max_bytes: 128,
            max_snapshots: 10,
            keep_n: None,
            qualification: None,
        };
        let app = router(cfg).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let payload = vec![0x5Au8; 512];
        let hash = hex::encode(Sha256::digest(&payload));
        let resp = reqwest::Client::new()
            .put(format!("http://{addr}/v1/blobs/{hash}"))
            .bearer_auth("append-tok")
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::INSUFFICIENT_STORAGE);
        let shard = root.path().join(BLOBS_DIR).join(&hash[..2]);
        if shard.is_dir() {
            let leftovers: Vec<_> = std::fs::read_dir(&shard).unwrap().flatten().collect();
            assert!(
                leftovers.is_empty(),
                "oversize upload must leave no .tmp-* or blob files: {leftovers:?}"
            );
        }
        server.abort();
    }

    #[test]
    fn p2_7_agent_gc_blobs_aborts_on_corrupt_or_missing_blobs_idx() {
        let root = tempfile::TempDir::new().unwrap();
        let hash = "d".repeat(64);
        let blob = blob_path(root.path(), &hash);
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, b"aged-blob-data").unwrap();
        {
            let f = std::fs::File::open(&blob).unwrap();
            f.set_modified(
                std::time::SystemTime::now() - BLOB_GC_GRACE - std::time::Duration::from_secs(60),
            )
            .unwrap();
        }
        let snap = root.path().join("snap-corrupt-idx");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join(COMMITTED_MARKER), b"1").unwrap();
        std::fs::write(snap.join(BLOBS_IDX_FILE), b"{corrupt").unwrap();

        assert!(
            gc_blobs(root.path()).is_err(),
            "corrupt blobs.idx must fail closed and abort agent blob GC"
        );
        assert!(blob.is_file(), "aged blob must survive aborted agent GC");
    }

    #[test]
    fn p2_8_sweep_stale_incoming_ignores_os_and_dot_directories() {
        let root = tempfile::TempDir::new().unwrap();
        let old = std::time::SystemTime::now()
            - STALE_INCOMING_AFTER
            - std::time::Duration::from_secs(3600);
        for non_snap in ["lost+found", ".fseventsd", ".Spotlight-V100"] {
            let d = root.path().join(non_snap);
            std::fs::create_dir_all(&d).unwrap();
            set_mtime_old(&d, old);
        }
        let stale_snap = root.path().join("snap-20260909T120000Z-stale1");
        std::fs::create_dir_all(&stale_snap).unwrap();
        set_mtime_old(&stale_snap, old);

        let swept = sweep_stale_incoming(
            root.path(),
            std::time::SystemTime::now() - STALE_INCOMING_AFTER,
        );
        assert_eq!(swept, vec!["snap-20260909T120000Z-stale1".to_string()]);
        for non_snap in ["lost+found", ".fseventsd", ".Spotlight-V100"] {
            assert!(
                root.path().join(non_snap).is_dir(),
                "OS/dot directory {non_snap} must not be swept"
            );
        }
    }

    #[test]
    fn write_file_atomic_synced_replaces_cleanly_and_unlinks_temp_on_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("manifest.json.enc");

        write_file_atomic_synced(&target, b"first").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        write_file_atomic_synced(&target, b"second").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"second");

        // Obstruct rename by placing a directory at the target path: temp must be unlinked.
        let blocked = dir.path().join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        assert!(write_file_atomic_synced(&blocked, b"payload").is_err());

        let temps: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .collect();
        assert!(temps.is_empty(), "must not leak .tmp-* files: {temps:?}");
    }
}
