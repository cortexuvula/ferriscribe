//! ONE intent-qualified cleanup drain, shared by every purge caller
//! (Stage10 C2 / DB-02): the automatic retention purge
//! (`purge_tombstone_batch`), the manual Purge Now path
//! (`purge_trash_snapshot`), and the boot/tick retry sweep
//! (`pending_file_removals_sweep`).
//!
//! ## Protocol (per durable immutable intent)
//!
//! 1. Acquire the EXCLUSIVE artifact mutation guard on the canonical data
//!    directory FIRST (never inside a DB write transaction; lock order
//!    stays source role → job lock → artifact guard → short DB tx). Busy
//!    defers — the intent stays durable and pending, never blocking.
//! 2. UNDER the guard, re-read the exact intent from the queue (it may
//!    have been settled concurrently) and re-check ownership: any
//!    surviving ACTIVE or TRASHED row referencing the path — by exact
//!    binding string OR by canonical-path alias — wins; the intent stays
//!    pending (a rebound owner must never lose its audio).
//! 3. Qualify the target by kind:
//!    - `unbound` has NO destructive authority: it settles only when the
//!      bound locator is demonstrably ABSENT under the guard; a present
//!      file stays durable, visible and blocked (honest, never blessed
//!      with today's object identity).
//!    - `missing` settles only while its exact locator stays absent — a
//!      later entry at the same name is a replacement, never adopted.
//!    - `file` re-verifies the pinned file-object identity against the
//!      immutable proof: pinned-parent/no-follow open, OS volume/file
//!      ids, length, streaming SHA-256 of the actual bound bytes, and
//!      byte classification. A replacement inode, different bytes, a
//!      different publication generation (a NEWER destructive intent for
//!      the same path exists in the queue), or a symlink refuses BEFORE
//!      any destructive IO.
//! 4. Destruction runs through the pinned parent (`unlinkat`), holding
//!    the guard through classification, shred (plaintext, single-link
//!    objects only — never shred shared bytes), unlink, and the exact
//!    conditional acknowledgment, which removes ONLY this `intent_id`
//!    via the serialized RMW (a newer same-path intent can never be
//!    erased by an old completion). Unlink/ack failures leave the exact
//!    intent durable for idempotent revalidation.
//!
//! ## Honest outcome categories (no false completion)
//!
//! - `Resolved` — settled (destructively removed, or demonstrably absent).
//! - `Pending` — retryable (guard busy, IO error, read failure): the
//!   drain will try again; automatic completion is a fair promise.
//! - `Blocked` — NOT expected to complete automatically (surviving
//!   owner, identity/generation conflict, replacement at the locator,
//!   symlink, unsupported platform, unbound-but-present legacy work).
//!   These surface through bounded, PHI-safe categories/counts only.

use std::path::{Component, Path};

use medical_db::cleanup_intent::{
    CleanupIntent, CleanupTarget, CryptoKind, FilePlatform, FileTarget, PreparedCleanupProof,
};
use medical_db::file_identity::{PinError, PinnedFile, UnlinkError};
use medical_db::ownership::{ArtifactAccess, ArtifactLease, try_acquire_artifact_guard};
use medical_db::{Connection, ContentSyncRepo, DbResult};
use uuid::Uuid;

use crate::phi_safe_log::{
    artifact_guard_error_kind, artifact_guard_io_kind, db_error_kind, db_error_sqlite_code,
    file_crypto_error_kind, io_error_kind, io_raw_os_error, pin_error_io_kind, pin_error_kind,
    pin_error_os_errno, unlink_error_kind,
};

/// Allowed file extensions for audio artifacts eligible for cleanup
/// qualification and destruction. Every recording capture and audio import
/// produces `.wav`; content-sync audio artifacts produce `.enc`.
const ALLOWED_AUDIO_EXTENSIONS: &[&str] = &["wav", "enc"];

/// Sensitive dotfiles/directories that must never be targeted for cleanup.
const BLOCKED_COMPONENTS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".bashrc",
    ".bash_profile",
    ".profile",
    "authorized_keys",
];

/// Returns true if `path` resides inside a protected OS system directory.
///
/// Allows temp directories (`/tmp`, `/private/tmp`, `/var/tmp`,
/// `/private/var/tmp`, `/var/folders`, `/private/var/folders`) and all user /
/// app-data / external-volume paths (including user-configured `storage_path`).
fn is_in_protected_system_dir(path: &Path) -> bool {
    #[cfg(unix)]
    {
        // macOS `tempfile` and OS temp dirs live under `/var/folders` /
        // `/private/var/folders` and `/var/tmp` / `/private/var/tmp`.
        let var_allowed = [
            "/var/folders",
            "/private/var/folders",
            "/var/tmp",
            "/private/var/tmp",
        ];
        if var_allowed.iter().any(|allowed| path.starts_with(allowed)) {
            return false;
        }
        let protected = [
            "/etc",
            "/private/etc",
            "/var",
            "/private/var",
            "/usr",
            "/bin",
            "/sbin",
            "/boot",
            "/dev",
            "/proc",
            "/sys",
            "/root",
            "/lib",
            "/lib64",
            "/System",
            "/Library",
        ];
        if protected.iter().any(|dir| path.starts_with(dir)) {
            return true;
        }
    }

    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        let normalized = raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_lowercase();
        let protected = [
            r"c:\windows",
            r"c:\program files",
            r"c:\program files (x86)",
            r"c:\programdata",
        ];
        for dir in protected {
            if normalized == dir
                || normalized
                    .strip_prefix(dir)
                    .is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('/'))
            {
                return true;
            }
        }
    }

    false
}

/// Policy check for `audio_path` before qualification or destructive drain
/// (#6-MED-6):
///
/// - Extension must be in [`ALLOWED_AUDIO_EXTENSIONS`] (`.wav` or `.enc`,
///   ASCII case-insensitive).
/// - Must not reference sensitive dot-paths (`.ssh`, `.bashrc`, etc.).
/// - Must not reside inside a protected OS system directory (checked against
///   both the lexical path and, when the parent exists, the canonicalized
///   parent so symlinks or `..` traversals cannot escape into `/etc`, etc.).
/// - Relative paths with a non-empty parent (e.g. `subdir/visit.wav` or
///   `../etc/visit.wav`) are rejected fail-closed. Bare relative filenames
///   (`parent == ""`) are allowed through here so `PinnedFile::open` reports
///   `PinError::ParentNotFound` (`DrainStatus::Pending`, never acked and never
///   destructive).
pub(crate) fn validate_audio_cleanup_path(path: &Path) -> Result<(), &'static str> {
    if path.as_os_str().is_empty() {
        return Err("empty_path");
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    if !ext
        .as_deref()
        .is_some_and(|e| ALLOWED_AUDIO_EXTENSIONS.contains(&e))
    {
        return Err("disallowed_extension");
    }
    for comp in path.components() {
        if let Component::Normal(part) = comp
            && let Some(s) = part.to_str()
            && BLOCKED_COMPONENTS.contains(&s)
        {
            return Err("protected_component");
        }
    }
    if !path.is_absolute() {
        // Bare filename (`parent == ""` or `None`) is left to
        // `PinnedFile::open` → `PinError::ParentNotFound` (Pending, never
        // acked or destroyed); any other relative path is blocked outright.
        let has_non_empty_parent = path.parent().is_some_and(|p| !p.as_os_str().is_empty());
        if has_non_empty_parent {
            return Err("relative_path");
        }
        return Ok(());
    }
    if is_in_protected_system_dir(path) {
        return Err("protected_system_dir");
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(canonical_parent) = std::fs::canonicalize(parent)
    {
        if is_in_protected_system_dir(&canonical_parent) {
            return Err("protected_system_dir");
        }
        for comp in canonical_parent.components() {
            if let Component::Normal(part) = comp
                && let Some(s) = part.to_str()
                && BLOCKED_COMPONENTS.contains(&s)
            {
                return Err("protected_component");
            }
        }
    }
    Ok(())
}

/// Per-intent drain outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainStatus {
    Resolved,
    Pending,
    Blocked,
}

/// Aggregate of one drain batch.
#[derive(Debug, Default, Clone, Copy)]
pub struct DrainSummary {
    /// Resolved this invocation (removed or settled-absent).
    pub resolved: usize,
    /// Retryable — automatic completion remains a fair promise.
    pub pending: usize,
    /// Not expected to complete automatically (bounded categories, PHI-safe).
    pub blocked: usize,
}

impl DrainSummary {
    /// Outstanding retryable AND blocked obligations after a real drain.
    #[allow(dead_code)]
    pub fn diagnostic(&self) -> Option<medical_db::diagnostics::DiagnosticRecord> {
        let count = (self.pending as u64).saturating_add(self.blocked as u64);
        (count > 0).then(|| {
            medical_db::diagnostics::DiagnosticRecord::new(
                medical_db::diagnostics::DiagnosticCategory::PendingCleanup,
                count,
            )
        })
    }

    #[allow(dead_code)]
    pub fn any_outstanding(&self) -> bool {
        self.diagnostic().is_some()
    }
}

/// Acquire the EXCLUSIVE artifact mutation guard; `None` = busy/defer.
fn mutation_guard(data_dir: &Path) -> Option<ArtifactLease> {
    match try_acquire_artifact_guard(data_dir, ArtifactAccess::Mutation) {
        Ok(guard) => Some(guard),
        Err(e) => {
            tracing::info!(
                error_kind = artifact_guard_error_kind(&e),
                io_kind = artifact_guard_io_kind(&e),
                "cleanup drain: artifact guard busy/unavailable — deferring"
            );
            None
        }
    }
}

/// Does any recordings row (active OR trashed) still own this audio path?
/// Exact binding string first; then a canonical-alias sweep over rows
/// sharing the same basename (lexical aliases such as `/tmp` vs
/// `/private/tmp` or `dir/../dir` must not dodge the ownership check).
fn audio_path_owned(conn: &Connection, path: &str) -> DbResult<bool> {
    let exact: i64 = conn.query_row(
        "SELECT COUNT(*) FROM recordings WHERE audio_path = ?1",
        rusqlite::params![path],
        |r| r.get(0),
    )?;
    if exact > 0 {
        return Ok(true);
    }
    let p = Path::new(path);
    let (Some(base), Ok(canonical)) = (p.file_name(), std::fs::canonicalize(p)) else {
        return Ok(false);
    };
    let mut stmt = conn.prepare(
        "SELECT DISTINCT audio_path FROM recordings
          WHERE audio_path IS NOT NULL AND audio_path != ?1
            AND (audio_path LIKE '%/' || ?2 OR audio_path LIKE '%\\' || ?2)",
    )?;
    let candidates = stmt.query_map(rusqlite::params![path, base.to_string_lossy()], |row| {
        row.get::<_, String>(0)
    })?;
    for candidate in candidates.flatten() {
        if let Ok(other) = std::fs::canonicalize(Path::new(&candidate))
            && other == canonical
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Acknowledge ONE immutable intent: remove exactly `intent_id` (and its
/// byte-identical duplicates) via the serialized RMW. Never a path-based
/// retain — a newer same-path intent cannot be erased by an old
/// completion.
fn ack_intent(conn: &Connection, intent_id: &str) -> DbResult<()> {
    let target = intent_id.to_string();
    ContentSyncRepo::update_pending_file_removals(conn, |queue| {
        queue.retain(|i| i.intent_id != target);
        Ok(())
    })
}

/// Is there a NEWER destructive obligation for the same path later in
/// queue order? Queue order is enqueue order, so a later same-path intent
/// with a different generation is a distinct, newer obligation: an OLD
/// intent must not destroy or ack what the newer generation owns — the
/// same object/hash is not the same authority (in-place same-content
/// republish under a NEW generation).
///
/// Destructive authority is what participates: file/missing targets and
/// EVIDENCE-bearing unbound intents (the authorized-evidence route
/// destroys). PLAIN unbound intents never destroy (absence-observe only)
/// and are exempt on both sides — an evidence intent is never blocked by
/// a plain unbound, and a plain unbound has nothing to supersede.
fn superseded_by_newer_intent(queue: &[CleanupIntent], index: usize) -> bool {
    let me = &queue[index];
    if matches!(me.target, CleanupTarget::Unbound) && me.authorized_evidence.is_none() {
        return false; // plain unbound never destroys anyway
    }
    queue[index + 1..].iter().any(|later| {
        later.path == me.path
            && later.generation != me.generation
            && (later.authorized_evidence.is_some()
                || matches!(
                    later.target,
                    CleanupTarget::File(_) | CleanupTarget::Missing { .. }
                ))
    })
}

/// Process ONE intent through the full guarded protocol. `_guard` is
/// held for the whole function — through owner read, identity
/// qualification, destructive IO, and the exact conditional ack.
fn process_intent(
    conn: &Connection,
    _guard: &ArtifactLease,
    queue: &[CleanupIntent],
    index: usize,
) -> DrainStatus {
    let intent = &queue[index];

    // Path/extension confinement (#6-MED-6): fail closed BEFORE any
    // filesystem operation or absence acknowledgment.
    if let Err(reason) = validate_audio_cleanup_path(Path::new(&intent.path)) {
        tracing::warn!(
            category = "path_policy_blocked",
            reason,
            "cleanup drain: bound path violates audio cleanup policy — blocked"
        );
        return DrainStatus::Blocked;
    }

    // ABA ordering: an older same-path intent with a different generation
    // must not act while a newer destructive obligation exists.
    if superseded_by_newer_intent(queue, index) {
        tracing::info!(
            category = "superseded_order",
            "cleanup drain: newer same-path intent holds authority — older intent blocked"
        );
        return DrainStatus::Blocked;
    }

    // Ownership revalidation under the guard: a surviving active/trashed
    // owner of this path (exact or canonical alias) wins.
    match audio_path_owned(conn, &intent.path) {
        Ok(false) => {}
        Ok(true) => {
            tracing::info!(
                category = "surviving_owner",
                "cleanup drain: surviving owner references the bound path — intent stays"
            );
            return DrainStatus::Blocked;
        }
        Err(e) => {
            tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                category = "owner_read_failed",
                "cleanup drain: ownership check failed — intent stays pending"
            );
            return DrainStatus::Pending;
        }
    }

    match &intent.target {
        CleanupTarget::Unbound => match intent.authorized_evidence.as_ref() {
            // An unbound obligation carrying the purge's AUTHORIZED
            // publication evidence (captured pre-cascade, FINALIZED only)
            // may be qualified UNDER the guard by matching today's file
            // bytes against the authorized bytes. This is verification
            // against durable authority — never a legacy today's-object
            // blessing (legacy entries never carry evidence).
            Some(evidence) => drain_authorized_evidence(conn, intent, evidence),
            None => drain_plain_unbound(conn, intent),
        },
        CleanupTarget::Missing {
            canonical_parent,
            entry_name,
        } => {
            // #6-HIGH-3: verify parent is non-empty and exists as a directory
            // before treating a missing entry as Resolved — an unmounted
            // volume or bare relative path must stay Pending, never acked.
            if canonical_parent.is_empty() || entry_name.is_empty() {
                tracing::warn!(
                    category = "parent_not_found",
                    "cleanup drain: missing-target has empty parent or entry name — stays pending"
                );
                return DrainStatus::Pending;
            }
            let parent = Path::new(canonical_parent);
            let entry = parent.join(entry_name);
            if let Err(reason) = validate_audio_cleanup_path(&entry) {
                tracing::warn!(
                    category = "path_policy_blocked",
                    reason,
                    "cleanup drain: missing-target violates audio cleanup policy — blocked"
                );
                return DrainStatus::Blocked;
            }
            match std::fs::metadata(parent) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    tracing::warn!(
                        category = "parent_not_dir",
                        "cleanup drain: missing-target parent is not a directory — stays pending"
                    );
                    return DrainStatus::Pending;
                }
                Err(e) => {
                    tracing::warn!(
                        io_kind = io_error_kind(&e),
                        os_errno = io_raw_os_error(&e),
                        category = "parent_not_found",
                        "cleanup drain: missing-target parent unavailable — stays pending"
                    );
                    return DrainStatus::Pending;
                }
            }
            match std::fs::symlink_metadata(&entry) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match ack_intent(conn, &intent.intent_id) {
                        Ok(()) => DrainStatus::Resolved,
                        Err(e) => {
                            tracing::warn!(
                                error_kind = db_error_kind(&e),
                                sqlite_extended_code = db_error_sqlite_code(&e),
                                category = "ack_failed",
                                "cleanup drain: missing-target ack failed — stays queued"
                            );
                            DrainStatus::Pending
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        io_kind = io_error_kind(&e),
                        os_errno = io_raw_os_error(&e),
                        category = "missing_stat_failed",
                        "cleanup drain: missing-target stat failed — stays pending"
                    );
                    DrainStatus::Pending
                }
                // Present (file, symlink, anything): a later entry at the
                // same name is a replacement — never adopted, never
                // destroyed by a missing-target proof.
                Ok(_) => {
                    tracing::info!(
                        category = "missing_replaced",
                        "cleanup drain: missing-target locator now occupied — blocked"
                    );
                    DrainStatus::Blocked
                }
            }
        }
        CleanupTarget::File(proof) => drain_file_target(conn, intent, proof),
    }
}

/// A plain (legacy or unqualified) unbound obligation: NO destructive
/// authority. It settles ONLY on guarded demonstrable absence.
fn drain_plain_unbound(conn: &Connection, intent: &CleanupIntent) -> DrainStatus {
    match PinnedFile::open(Path::new(&intent.path)) {
        Err(PinError::NotFound) => {
            // Demonstrably absent under the guard: settle this exact
            // legacy obligation. Never adopts a present file.
            match ack_intent(conn, &intent.intent_id) {
                Ok(()) => DrainStatus::Resolved,
                Err(e) => {
                    tracing::warn!(
                        error_kind = db_error_kind(&e),
                        sqlite_extended_code = db_error_sqlite_code(&e),
                        category = "ack_failed",
                        "cleanup drain: absent-unbound ack failed — stays queued"
                    );
                    DrainStatus::Pending
                }
            }
        }
        Err(PinError::ParentNotFound) => {
            // #6-HIGH-3: parent directory missing/unmounted (or bare relative
            // path) — absence of the file is NOT proven; stay Pending.
            tracing::warn!(
                category = "parent_not_found",
                "cleanup drain: unbound parent directory unavailable — stays pending"
            );
            DrainStatus::Pending
        }
        Err(PinError::Symlink) => {
            tracing::info!(
                category = "unbound_symlink",
                "cleanup drain: unbound target is a symlink — never followed, blocked"
            );
            DrainStatus::Blocked
        }
        Err(PinError::Io(e)) => {
            tracing::warn!(
                io_kind = io_error_kind(&e),
                os_errno = io_raw_os_error(&e),
                category = "unbound_read_failed",
                "cleanup drain: unbound target unreadable — stays pending"
            );
            DrainStatus::Pending
        }
        Err(e) => {
            tracing::info!(
                error_kind = pin_error_kind(&e),
                io_kind = pin_error_io_kind(&e),
                category = "unbound_unresolvable",
                "cleanup drain: unbound locator unresolvable — blocked"
            );
            DrainStatus::Blocked
        }
        Ok(_) => {
            // Present file with NO destructive authority: durable,
            // visible, honestly blocked. Never today's-object promotion.
            tracing::info!(
                category = "unbound_present",
                "cleanup drain: legacy unbound intent with present file — no destructive authority"
            );
            DrainStatus::Blocked
        }
    }
}

/// An unbound obligation carrying AUTHORIZED publication evidence: the
/// purge transaction captured the FINALIZED ciphertext SHA-256/length
/// from the B row BEFORE the cascade deleted it (e.g. the preflight
/// guard was busy on a real capture). Qualify UNDER the guard: today's
/// bound file must classify and hash EXACTLY to the authorized bytes —
/// then destruction runs through the same pinned-parent protocol as a
/// file-target proof. Any difference refuses BEFORE destructive IO.
fn drain_authorized_evidence(
    conn: &Connection,
    intent: &CleanupIntent,
    evidence: &medical_db::cleanup_intent::AuthorizedEvidence,
) -> DrainStatus {
    let mut pinned = match PinnedFile::open(Path::new(&intent.path)) {
        Ok(p) => p,
        Err(PinError::NotFound) => {
            // The obligation is already satisfied by absence: settle the
            // exact intent (a replacement would be PRESENT and refused).
            return match ack_intent(conn, &intent.intent_id) {
                Ok(()) => DrainStatus::Resolved,
                Err(e) => {
                    tracing::warn!(
                        error_kind = db_error_kind(&e),
                        sqlite_extended_code = db_error_sqlite_code(&e),
                        category = "ack_failed",
                        "cleanup drain: absent-evidence ack failed — stays queued"
                    );
                    DrainStatus::Pending
                }
            };
        }
        Err(PinError::ParentNotFound) => {
            // #6-HIGH-3: unmounted/missing parent directory — never falsely ack.
            tracing::warn!(
                category = "parent_not_found",
                "cleanup drain: evidence parent directory unavailable — stays pending"
            );
            return DrainStatus::Pending;
        }
        Err(PinError::Symlink) => {
            tracing::info!(
                category = "target_symlink",
                "cleanup drain: evidence target is a symlink — never followed, blocked"
            );
            return DrainStatus::Blocked;
        }
        Err(PinError::Io(e)) => {
            tracing::warn!(
                io_kind = io_error_kind(&e),
                os_errno = io_raw_os_error(&e),
                category = "open_failed",
                "cleanup drain: evidence target open failed — stays pending"
            );
            return DrainStatus::Pending;
        }
        Err(e) => {
            tracing::info!(
                error_kind = pin_error_kind(&e),
                io_kind = pin_error_io_kind(&e),
                category = "open_unsupported",
                "cleanup drain: evidence target unopenable — blocked"
            );
            return DrainStatus::Blocked;
        }
    };
    let (sha, len, class) = match pinned.hash_and_classify() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                io_kind = io_error_kind(&e),
                os_errno = io_raw_os_error(&e),
                category = "bytes_read_failed",
                "cleanup drain: evidence target unreadable — stays pending"
            );
            return DrainStatus::Pending;
        }
    };
    let classified_kind = match class {
        medical_db::file_identity::ByteClass::AeadCiphertext => CryptoKind::FinalizedAead,
        medical_db::file_identity::ByteClass::Plaintext => CryptoKind::LegacyPlaintext,
    };
    // Today's bytes must match the AUTHORIZED publication bytes exactly:
    // hash, length, and classification. A replacement (different bytes)
    // or an in-place byte change is refused — never destroyed.
    if sha != evidence.content_sha256
        || len != evidence.content_len
        || classified_kind != evidence.crypto_kind
    {
        tracing::info!(
            category = "evidence_mismatch",
            "cleanup drain: today's bytes differ from the authorized publication evidence — refused"
        );
        return DrainStatus::Blocked;
    }
    // Shared plaintext bytes are never shredded (link count > 1).
    if evidence.crypto_kind == CryptoKind::LegacyPlaintext && pinned.pre_nlink() > 1 {
        tracing::info!(
            category = "shared_bytes",
            "cleanup drain: plaintext object has multiple links — never shredded, blocked"
        );
        return DrainStatus::Blocked;
    }
    destroy_and_ack(conn, intent, pinned, evidence.crypto_kind)
}

/// The `file`-target leg: re-verify the pinned object identity against
/// the immutable proof, refuse before ANY destructive IO on mismatch,
/// then shred (single-link plaintext only) / unlink through the pinned
/// parent and ack exactly this intent.
fn drain_file_target(conn: &Connection, intent: &CleanupIntent, proof: &FileTarget) -> DrainStatus {
    if proof.platform != FilePlatform::current() {
        tracing::info!(
            category = "platform_unsupported",
            "cleanup drain: proof platform not supported on this build — blocked, no guessing"
        );
        return DrainStatus::Blocked;
    }
    if let Err(reason) =
        validate_audio_cleanup_path(&Path::new(&proof.canonical_parent).join(&proof.entry_name))
    {
        tracing::warn!(
            category = "path_policy_blocked",
            reason,
            "cleanup drain: file-target proof violates audio cleanup policy — blocked"
        );
        return DrainStatus::Blocked;
    }
    let mut pinned = match PinnedFile::open(Path::new(&intent.path)) {
        Ok(p) => p,
        Err(PinError::NotFound) => {
            // Same-intent absence (our earlier unlink whose ack failed, or
            // removal by other means): settle idempotently. A replacement
            // would be PRESENT and fail identity below, never adopted.
            return match ack_intent(conn, &intent.intent_id) {
                Ok(()) => DrainStatus::Resolved,
                Err(e) => {
                    tracing::warn!(
                        error_kind = db_error_kind(&e),
                        sqlite_extended_code = db_error_sqlite_code(&e),
                        category = "ack_failed",
                        "cleanup drain: absent-file ack failed — stays queued"
                    );
                    DrainStatus::Pending
                }
            };
        }
        Err(PinError::ParentNotFound) => {
            // #6-HIGH-3: unmounted/missing parent directory — stay Pending,
            // never falsely ack.
            tracing::warn!(
                category = "parent_not_found",
                "cleanup drain: bound file parent directory unavailable — stays pending"
            );
            return DrainStatus::Pending;
        }
        Err(PinError::Symlink) => {
            tracing::info!(
                category = "target_symlink",
                "cleanup drain: bound path is a symlink — never followed, blocked"
            );
            return DrainStatus::Blocked;
        }
        Err(PinError::Io(e)) => {
            tracing::warn!(
                io_kind = io_error_kind(&e),
                os_errno = io_raw_os_error(&e),
                category = "open_failed",
                "cleanup drain: bound file open failed — stays pending"
            );
            return DrainStatus::Pending;
        }
        Err(e) => {
            tracing::info!(
                error_kind = pin_error_kind(&e),
                io_kind = pin_error_io_kind(&e),
                category = "open_unsupported",
                "cleanup drain: bound file unopenable — blocked"
            );
            return DrainStatus::Blocked;
        }
    };

    // Identity re-verification: OS object ids + length…
    let identity = match pinned.identity() {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(
                io_kind = io_error_kind(&e),
                os_errno = io_raw_os_error(&e),
                category = "identity_read_failed",
                "cleanup drain: identity read failed — stays pending"
            );
            return DrainStatus::Pending;
        }
    };
    if identity.volume_id != proof.volume_id
        || identity.file_id != proof.file_id
        || identity.len != proof.content_len
    {
        tracing::info!(
            category = "identity_mismatch",
            "cleanup drain: bound file object differs from the immutable proof — replacement refused"
        );
        return DrainStatus::Blocked;
    }
    // …and the actual bound bytes: streaming hash + classification.
    let (sha, len, class) = match pinned.hash_and_classify() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                io_kind = io_error_kind(&e),
                os_errno = io_raw_os_error(&e),
                category = "bytes_read_failed",
                "cleanup drain: bound bytes unreadable — stays pending"
            );
            return DrainStatus::Pending;
        }
    };
    if sha != proof.content_sha256 || len != proof.content_len {
        tracing::info!(
            category = "content_mismatch",
            "cleanup drain: bound bytes differ from the authorized proof — refused"
        );
        return DrainStatus::Blocked;
    }
    let classified_kind = match class {
        medical_db::file_identity::ByteClass::AeadCiphertext => CryptoKind::FinalizedAead,
        medical_db::file_identity::ByteClass::Plaintext => CryptoKind::LegacyPlaintext,
    };
    if classified_kind != proof.crypto_kind {
        tracing::info!(
            category = "classification_mismatch",
            "cleanup drain: byte classification changed since proof — refused"
        );
        return DrainStatus::Blocked;
    }

    // Shared bytes are never shredded: a hardlinked plaintext object
    // (link count > 1) belongs to every name that references it.
    if proof.crypto_kind == CryptoKind::LegacyPlaintext && pinned.pre_nlink() > 1 {
        tracing::info!(
            category = "shared_bytes",
            "cleanup drain: plaintext object has multiple links — never shredded, blocked"
        );
        return DrainStatus::Blocked;
    }

    destroy_and_ack(conn, intent, pinned, proof.crypto_kind)
}

fn log_unlink_error(err: &UnlinkError) {
    let category = unlink_error_kind(err);
    match err {
        UnlinkError::PreStatFailed(e) => tracing::warn!(
            category,
            io_kind = io_error_kind(e),
            os_errno = io_raw_os_error(e),
            "cleanup drain: pre-delete stat failed — intent stays pending"
        ),
        UnlinkError::IdentityChangedBeforeDelete => tracing::warn!(
            category,
            "cleanup drain: file identity changed before delete — refused; intent stays pending"
        ),
        UnlinkError::UnlinkOs(e) => tracing::warn!(
            category,
            io_kind = io_error_kind(e),
            os_errno = io_raw_os_error(e),
            "cleanup drain: OS deletion failed — intent stays pending"
        ),
        UnlinkError::PostUnlinkStatFailed(e) => tracing::warn!(
            category,
            io_kind = io_error_kind(e),
            os_errno = io_raw_os_error(e),
            "cleanup drain: unlink succeeded but open-handle stat failed — intent stays pending for verification"
        ),
        UnlinkError::PostUnlinkLinkCountUnchanged {
            pre_nlink,
            post_nlink,
        } => tracing::warn!(
            category,
            pre_nlink,
            post_nlink,
            "cleanup drain: unlink succeeded but open-handle link count did not drop — intent stays pending for verification"
        ),
    }
}

/// Both proof routes retain the exact intent on any failed or unverified deletion.
fn destroy_and_ack(
    conn: &Connection,
    intent: &CleanupIntent,
    pinned: PinnedFile,
    kind: CryptoKind,
) -> DrainStatus {
    // Destruct: AEAD ciphertext → unlink; plaintext → shred then unlink.
    // Both go through the pinned parent, and the open handle verifies the
    // removed link was the verified object's.
    #[cfg(all(test, unix))]
    stage10_tests::before_unlink(Path::new(&intent.path));
    let destroy = if kind == CryptoKind::LegacyPlaintext {
        pinned.shred_and_unlink()
    } else {
        pinned.unlink()
    };
    if let Err(e) = destroy {
        log_unlink_error(&e);
        return DrainStatus::Pending;
    }
    match ack_intent(conn, &intent.intent_id) {
        Ok(()) => DrainStatus::Resolved,
        Err(e) => {
            tracing::warn!(
                error_kind = db_error_kind(&e),
                sqlite_extended_code = db_error_sqlite_code(&e),
                category = "ack_failed",
                "cleanup drain: ack persist failed — exact intent stays durable for idempotent retry"
            );
            DrainStatus::Pending
        }
    }
}

/// Drain a batch of committed intents. Each intent takes its own mutation
/// guard (per-intent granularity keeps a busy publisher from deferring
/// the whole batch); the guard is held through queue re-read, owner read,
/// identity qualification, destructive IO and the exact conditional ack —
/// with NO DB write transaction held across any filesystem IO (the acks
/// use their own short serialized RMW).
pub fn drain_cleanup_intents(
    conn: &Connection,
    data_dir: &Path,
    intents: &[CleanupIntent],
) -> DrainSummary {
    // Deterministic per-path ordering (#6-LOW-9): full file proofs first,
    // missing locators next, evidence-bearing unbound intents next, and
    // plain unbound last. Within one guard-holding batch this lets a
    // qualified or evidence-authorized removal of a path settle older
    // plain-unbound obligations for the same path by observed ABSENCE
    // (never adoption).
    let mut order: Vec<usize> = (0..intents.len()).collect();
    order.sort_by_key(|&i| match &intents[i].target {
        CleanupTarget::File(_) => 0,
        CleanupTarget::Missing { .. } => 1,
        CleanupTarget::Unbound if intents[i].authorized_evidence.is_some() => 2,
        CleanupTarget::Unbound => 3,
    });
    let mut summary = DrainSummary::default();
    let mut processed = 0usize;
    for &i in &order {
        processed += 1;
        let intent = &intents[i];
        // #6-LOW-9: Acquire the mutation guard FIRST, then re-read the
        // durable queue UNDER the guard so `superseded_by_newer_intent`
        // cannot observe a stale snapshot across a concurrent commit.
        let Some(guard) = mutation_guard(data_dir) else {
            summary.pending += 1;
            continue;
        };
        let queue = match ContentSyncRepo::get_pending_file_removals(conn) {
            Ok(q) => q,
            Err(e) => {
                tracing::warn!(
                    error_kind = db_error_kind(&e),
                    sqlite_extended_code = db_error_sqlite_code(&e),
                    category = "queue_read_failed",
                    "cleanup drain: queue read failed — batch defers"
                );
                // Every not-yet-processed intent stays retryable-pending.
                summary.pending += intents.len() - processed + 1;
                return summary;
            }
        };
        let Some(index) = queue.iter().position(|q| q.intent_id == intent.intent_id) else {
            // Already settled elsewhere (idempotent).
            summary.resolved += 1;
            continue;
        };
        match process_intent(conn, &guard, &queue, index) {
            DrainStatus::Resolved => summary.resolved += 1,
            DrainStatus::Pending => summary.pending += 1,
            DrainStatus::Blocked => summary.blocked += 1,
        }
    }
    summary
}

// ─── Preflight qualification (production orchestration) ───────────────

/// Result of preflight qualification for a batch of purge candidates.
#[derive(Debug, Default)]
pub struct QualifyBatch {
    /// Prepared file/missing proofs for qualified candidates.
    pub proofs: Vec<PreparedCleanupProof>,
    /// Legacy FE1 candidates (lacking `Finalized` `audio_artifact_state`
    /// evidence) whose AEAD verification failed solely due to a transient
    /// keychain error (`FileCryptoError::Keychain`). Callers MUST defer/abort
    /// purging these candidates rather than letting them downgrade into
    /// permanently unrecoverable plain `Unbound` intents (#6-LOW-12).
    pub deferred_keychain_ids: Vec<Uuid>,
}

/// Internal outcome of qualifying one candidate path.
enum QualifyOneOutcome {
    Qualified(CleanupTarget),
    Unqualified,
    TransientKeychainUnavailable,
}

/// Prepare deletion-identity proofs for CURRENT purge candidates while
/// holding the artifact mutation guard, OUTSIDE any DB write
/// transaction. For each candidate the CURRENT row binding (path + B
/// audio-artifact generation) is re-read from the database; then the
/// bound file object is qualified:
///
/// - absent (with existing parent dir) → a `missing` locator proof;
/// - present + FE1-magic + FULL AEAD authentication of the exact bytes
///   → a `finalizedAead` file proof;
/// - present plaintext → a `legacyPlaintext` file proof;
/// - transient keychain failure on a legacy FE1 file (no finalized
///   `audio_artifact_state`) → recorded in `deferred_keychain_ids` so
///   the caller defers/aborts rather than stranding an unrecoverable
///   plain `Unbound` intent (#6-LOW-12);
/// - symlink / out-of-policy path / unverifiable ciphertext / unreadable
///   → NO proof (the purge transaction will enqueue an explicit unbound
///   intent: durable, honest, no destructive authority, no false completion).
///
/// Guard acquisition uses a short bounded retry (preflight is rarely
/// contended; a concurrent publisher must not fail the whole purge); on
/// persistent busy the unqualified candidates get unbound intents.
pub fn qualify_cleanup_proofs(
    conn: &Connection,
    data_dir: &Path,
    candidates: &[Uuid],
) -> QualifyBatch {
    let mut batch = QualifyBatch {
        proofs: Vec::with_capacity(candidates.len()),
        deferred_keychain_ids: Vec::new(),
    };
    for id in candidates {
        // Current binding + generation + finalized evidence presence (the
        // purge transaction revalidates eligibility; preflight only needs
        // what WOULD be bound).
        type PreflightRow = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
        );
        let binding: Option<PreflightRow> = conn
            .query_row(
                "SELECT r.audio_path, a.generation, a.lifecycle, a.ciphertext_sha256, a.ciphertext_len
                 FROM recordings r
                 LEFT JOIN audio_artifact_state a ON a.recording_id = r.id
                 WHERE r.id = ?1",
                [&id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .ok();
        let Some((Some(path), generation, lifecycle, ct_sha, ct_len)) = binding else {
            continue; // no current binding → no-audio semantics preserved
        };
        if path.is_empty() {
            continue;
        }
        let has_finalized_evidence = lifecycle.as_deref()
            == Some(medical_db::audio_artifacts::AudioLifecycle::Finalized.as_str())
            && ct_sha.is_some()
            && ct_len.is_some();

        let mut outcome = QualifyOneOutcome::Unqualified;
        for _ in 0..3 {
            if let Some(guard) = mutation_guard(data_dir) {
                outcome = qualify_one(&path, *id, generation.clone());
                drop(guard);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        match outcome {
            QualifyOneOutcome::Qualified(target) => batch.proofs.push(PreparedCleanupProof {
                recording_id: *id,
                path: path.clone(),
                generation,
                target,
            }),
            QualifyOneOutcome::TransientKeychainUnavailable => {
                if has_finalized_evidence {
                    // The purge tx will attach durable `authorized_evidence`
                    // from `audio_artifact_state`, which drains via SHA-256
                    // without needing the keychain.
                    tracing::info!(
                        category = "preflight_keychain_fallback_evidence",
                        recording_id = %id,
                        "cleanup preflight: keychain unavailable but finalized evidence exists — deferring to authorized-evidence drain"
                    );
                } else {
                    tracing::warn!(
                        category = "preflight_keychain_unavailable",
                        recording_id = %id,
                        "cleanup preflight: keychain unavailable for legacy encrypted audio — deferring candidate to avoid unrecoverable unbound intent"
                    );
                    batch.deferred_keychain_ids.push(*id);
                }
            }
            QualifyOneOutcome::Unqualified => tracing::info!(
                category = "preflight_unqualified",
                recording_id = %id,
                "cleanup preflight: candidate unqualified — will enqueue unbound (no destructive authority)"
            ),
        }
    }
    batch
}

/// Qualify one bound path under an ALREADY-HELD mutation guard.
fn qualify_one(path: &str, recording_id: Uuid, generation: Option<String>) -> QualifyOneOutcome {
    let p = Path::new(path);
    // #6-MED-6: out-of-policy or non-absolute paths are never qualified.
    if !p.is_absolute() {
        tracing::warn!(
            category = "preflight_path_policy_blocked",
            reason = "non_absolute_path",
            recording_id = %recording_id,
            "cleanup preflight: non-absolute path — unqualified"
        );
        return QualifyOneOutcome::Unqualified;
    }
    if let Err(reason) = validate_audio_cleanup_path(p) {
        tracing::warn!(
            category = "preflight_path_policy_blocked",
            reason,
            recording_id = %recording_id,
            "cleanup preflight: path violates audio cleanup policy — unqualified"
        );
        return QualifyOneOutcome::Unqualified;
    }

    match PinnedFile::open(p) {
        Err(PinError::NotFound) => {
            // Qualified absence: canonical parent must exist and resolve; if
            // even the parent is gone the locator is unqualifiable.
            let Some(parent) = p.parent().filter(|parent| !parent.as_os_str().is_empty()) else {
                return QualifyOneOutcome::Unqualified;
            };
            let Ok(canonical) = std::fs::canonicalize(parent) else {
                return QualifyOneOutcome::Unqualified;
            };
            let Some(entry) = p.file_name() else {
                return QualifyOneOutcome::Unqualified;
            };
            QualifyOneOutcome::Qualified(CleanupTarget::Missing {
                canonical_parent: canonical.to_string_lossy().into_owned(),
                entry_name: entry.to_string_lossy().into_owned(),
            })
        }
        Err(PinError::ParentNotFound) => {
            tracing::warn!(
                category = "preflight_parent_not_found",
                recording_id = %recording_id,
                "cleanup preflight: parent directory unavailable — unqualified"
            );
            QualifyOneOutcome::Unqualified
        }
        Err(PinError::Symlink) => {
            tracing::info!(
                category = "preflight_symlink",
                recording_id = %recording_id,
                "cleanup preflight: bound path is a symlink — unqualified"
            );
            QualifyOneOutcome::Unqualified
        }
        Err(e) => {
            tracing::warn!(
                error_kind = pin_error_kind(&e),
                io_kind = pin_error_io_kind(&e),
                os_errno = pin_error_os_errno(&e),
                recording_id = %recording_id,
                category = "preflight_open_failed",
                "cleanup preflight: open failed — unqualified"
            );
            QualifyOneOutcome::Unqualified
        }
        Ok(mut pinned) => {
            let Ok(identity) = pinned.identity() else {
                return QualifyOneOutcome::Unqualified;
            };
            let Ok((sha, len, class)) = pinned.hash_and_classify() else {
                return QualifyOneOutcome::Unqualified;
            };
            let crypto_kind = match class {
                medical_db::file_identity::ByteClass::AeadCiphertext => {
                    // Full AEAD authentication of the exact bound bytes —
                    // an FE1 magic prefix alone can NEVER qualify.
                    let Ok(bytes) = pinned.read_all() else {
                        return QualifyOneOutcome::Unqualified;
                    };
                    match medical_security::file_crypto::decrypt_bytes(&bytes) {
                        Ok(_) => CryptoKind::FinalizedAead,
                        Err(medical_security::file_crypto::FileCryptoError::Keychain(_)) => {
                            return QualifyOneOutcome::TransientKeychainUnavailable;
                        }
                        Err(e) => {
                            tracing::info!(
                                error_kind = file_crypto_error_kind(&e),
                                category = "preflight_unverifiable_ciphertext",
                                recording_id = %recording_id,
                                "cleanup preflight: ciphertext failed full AEAD — unqualified"
                            );
                            return QualifyOneOutcome::Unqualified;
                        }
                    }
                }
                medical_db::file_identity::ByteClass::Plaintext => CryptoKind::LegacyPlaintext,
            };
            let _ = generation;
            QualifyOneOutcome::Qualified(CleanupTarget::File(FileTarget {
                canonical_parent: pinned.canonical_parent().to_string_lossy().into_owned(),
                entry_name: pinned.entry_name().to_string(),
                platform: FilePlatform::current(),
                volume_id: identity.volume_id,
                file_id: identity.file_id,
                content_sha256: sha,
                content_len: len,
                crypto_kind,
            }))
        }
    }
}

// ─── Stage10 C2 acceptance tests: N6 identity matrix, N7 crash/IO
// windows, N8 concurrency — real filesystem objects, real guards. ──────
#[cfg(test)]
mod stage10_tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::cleanup_intent::{
        AuthorizedEvidence, CleanupIntent, CleanupTarget, CryptoKind, FilePlatform, FileTarget,
    };
    use medical_db::file_identity::{ByteClass, PinnedFile};

    /// Build a full file-target proof for a real on-disk file (the same
    /// qualification the guarded preflight performs).
    fn file_proof(path: &Path) -> FileTarget {
        let mut pinned = PinnedFile::open(path).expect("pin");
        let identity = pinned.identity().expect("identity");
        let (sha, len, class) = pinned.hash_and_classify().expect("hash");
        FileTarget {
            canonical_parent: pinned.canonical_parent().to_string_lossy().into_owned(),
            entry_name: pinned.entry_name().to_string(),
            platform: FilePlatform::current(),
            volume_id: identity.volume_id,
            file_id: identity.file_id,
            content_sha256: sha,
            content_len: len,
            crypto_kind: match class {
                ByteClass::AeadCiphertext => CryptoKind::FinalizedAead,
                ByteClass::Plaintext => CryptoKind::LegacyPlaintext,
            },
        }
    }

    fn intent(path: &Path, generation: Option<&str>, target: CleanupTarget) -> CleanupIntent {
        CleanupIntent {
            intent_id: CleanupIntent::mint_intent_id(),
            recording_id: Some(uuid::Uuid::new_v4()),
            path: path.to_string_lossy().into_owned(),
            generation: generation.map(str::to_string),
            target,
            authorized_evidence: None,
        }
    }

    fn file_intent(path: &Path, generation: Option<&str>) -> CleanupIntent {
        intent(path, generation, CleanupTarget::File(file_proof(path)))
    }

    fn enqueue(conn: &Connection, intents: &[CleanupIntent]) {
        let mut queue = ContentSyncRepo::get_pending_file_removals(conn).expect("queue");
        queue.extend(intents.iter().cloned());
        ContentSyncRepo::set_pending_file_removals(conn, &queue).expect("enqueue");
    }

    fn queue_ids(conn: &Connection) -> Vec<String> {
        ContentSyncRepo::get_pending_file_removals(conn)
            .expect("queue")
            .into_iter()
            .map(|i| i.intent_id)
            .collect()
    }

    fn db_with_row(path: &std::path::Path) -> (medical_db::Database, uuid::Uuid) {
        let db = medical_db::Database::open_in_memory().expect("db");
        let rec = Recording::new("m.wav", path.to_path_buf());
        let id = rec.id;
        {
            let conn = db.conn().expect("conn");
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("row");
        }
        (db, id)
    }

    /// N6-1/positive + N4-style: an ordinary qualified intent on a real
    /// single-link file, no surviving owner: removed + exactly acked
    /// through the RETRY drain (pending_file_removals_sweep path).
    #[test]
    fn n6_ordinary_qualified_file_removed_via_retry_drain() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("plain.wav");
        std::fs::write(&audio, b"RIFF ordinary").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        // Purge the owner row first (as the purge transaction would).
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = file_intent(&audio, Some("g1"));
        enqueue(&conn, std::slice::from_ref(&i));
        crate::sweeps::pending_file_removals_sweep(&conn, tmp.path());
        assert!(!audio.exists(), "file removed");
        assert!(
            !queue_ids(&conn).contains(&i.intent_id),
            "exact intent acked"
        );
    }

    /// N6-2 lexical/canonical alias: a surviving owner whose binding is a
    /// lexical alias of the intent path (one resolves through /private on
    /// macOS) still owns the file — blocked, bytes intact.
    #[test]
    fn n6_alias_owner_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("alias.wav");
        std::fs::write(&audio, b"RIFF alias").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        // An alias path string for the SAME file (.. segment resolved by
        // canonicalize).
        std::fs::create_dir(tmp.path().join("dot")).unwrap();
        let alias = tmp.path().join("dot/../alias.wav");
        assert_eq!(
            std::fs::canonicalize(&alias).unwrap(),
            std::fs::canonicalize(&audio).unwrap(),
            "fixture: alias must canonically match"
        );
        let i = file_intent(&audio, Some("g1"));
        enqueue(&conn, &[i]);
        let summary = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(summary.blocked, 1, "alias owner blocks");
        assert!(audio.exists(), "owner's file preserved");
    }

    // helper: re-read queue as intents for drain input
    fn queue_ids_ids(conn: &Connection) -> Vec<CleanupIntent> {
        ContentSyncRepo::get_pending_file_removals(conn).expect("queue")
    }

    /// N6-3 symlink at the bound path: never followed, target bytes
    /// survive, intent blocked.
    ///
    /// Unix-only fixture: the symlink is planted through
    /// `std::os::unix::fs::symlink`, which has no Windows counterpart (an
    /// ungated call is E0433 there and breaks the whole lib-test target).
    /// The refusal under test (`symlink_metadata` + `is_symlink`) is
    /// platform-independent.
    #[cfg(unix)]
    #[test]
    fn n6_symlink_never_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim-real.wav");
        std::fs::write(&victim, b"RIFF real target").unwrap();
        let link = tmp.path().join("link.wav");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        // The proof is taken while the path is a REAL file first, then an
        // attacker replaces it with a symlink before the drain runs.
        let real = tmp.path().join("authorized.wav");
        std::fs::write(&real, b"RIFF authorized").unwrap();
        let mut i = file_intent(&real, Some("g1"));
        i.path = link.to_string_lossy().into_owned();
        let (db, _id) = db_with_row(&real);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        enqueue(&conn, &[i]);
        let summary = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(summary.blocked, 1, "symlink refused");
        assert!(victim.exists(), "symlink target NEVER destroyed");
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"RIFF real target",
            "target bytes intact"
        );
    }

    /// N6-4 hardlink shared object: a qualified intent whose file object
    /// has another name (nlink > 1) never shreds shared plaintext bytes;
    /// both names survive, intent blocked.
    #[test]
    fn n6_hardlink_shared_bytes_never_shredded() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("shared-a.wav");
        std::fs::write(&a, b"RIFF shared plaintext").unwrap();
        let b = tmp.path().join("shared-b.wav");
        std::fs::hard_link(&a, &b).unwrap();
        let (db, _id) = db_with_row(&a);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = file_intent(&a, Some("g1"));
        assert_eq!(i.target, CleanupTarget::File(file_proof(&a)));
        enqueue(&conn, &[i]);
        let summary = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(summary.blocked, 1, "shared object refused");
        assert!(a.exists() && b.exists(), "both names survive");
        assert_eq!(std::fs::read(&b).unwrap(), b"RIFF shared plaintext");
    }

    /// N6-5 replacement inode: the bound file was replaced AFTER the
    /// proof (different object + bytes): refused before destructive IO,
    /// replacement intact, intent blocked.
    #[test]
    fn n6_replacement_inode_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("replaced.wav");
        std::fs::write(&audio, b"RIFF original bytes").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = file_intent(&audio, Some("g1"));
        // Replace the object after the proof was taken.
        std::fs::remove_file(&audio).unwrap();
        std::fs::write(&audio, b"RIFF REPLACEMENT").unwrap();
        enqueue(&conn, &[i]);
        let summary = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(summary.blocked, 1, "replacement refused");
        assert_eq!(
            std::fs::read(&audio).unwrap(),
            b"RIFF REPLACEMENT",
            "replacement bytes intact"
        );
    }

    /// N6-6/7 same path, SAME bytes, NEW generation: an in-place
    /// republish is DIFFERENT authority — the older intent must not
    /// destroy or ack it (superseded ordering), and byte-hash equality is
    /// never conflated with generation authority.
    #[test]
    fn n6_same_bytes_new_generation_is_new_authority() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("gen.wav");
        std::fs::write(&audio, b"RIFF generation dance").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let old = file_intent(&audio, Some("gen-old"));
        let mut new = file_intent(&audio, Some("gen-new"));
        // Same bytes/object (nothing republished on disk in this fixture —
        // the QUEUE carries the newer obligation, which alone is the
        // newer authority).
        new.target = old.target.clone();
        enqueue(&conn, &[old.clone(), new.clone()]);
        let summary = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        // The OLD intent is superseded → blocked; the NEW one resolves.
        assert_eq!(summary.blocked, 1, "old generation superseded");
        assert_eq!(summary.resolved, 1, "new generation completes");
        let ids = queue_ids(&conn);
        assert!(!ids.contains(&new.intent_id), "new intent settled");
        assert!(
            ids.contains(&old.intent_id),
            "old intent NOT settled by the new completion (no path-wide ack)"
        );
        assert!(!audio.exists(), "new authority removed the file");
    }

    /// N6-8 ABA on the ack: completing one intent never erases a NEWER
    /// same-path obligation; unrelated entries survive too.
    #[test]
    fn n6_ack_never_path_wide() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("aba.wav");
        std::fs::write(&audio, b"RIFF aba").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let older = file_intent(&audio, Some("g1"));
        let mut newer = file_intent(&audio, Some("g2"));
        newer.target = older.target.clone();
        let unrelated = intent(
            &tmp.path().join("unrelated.wav"),
            None,
            CleanupTarget::Unbound,
        );
        enqueue(&conn, &[older.clone(), newer, unrelated.clone()]);
        // Ack ONLY the older intent directly (exact conditional ack).
        ack_intent(&conn, &older.intent_id).expect("ack");
        let ids = queue_ids(&conn);
        assert!(!ids.contains(&older.intent_id), "exact intent removed");
        assert_eq!(ids.len(), 2, "newer same-path + unrelated survive");
    }

    /// N6-9 owner purged later: while the owner row survives the intent
    /// blocks; once the owner is gone (its own purge) the retry drain
    /// completes — no permanent refusal for healthy work.
    #[test]
    fn n6_owner_later_purged_lets_drain_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("late.wav");
        std::fs::write(&audio, b"RIFF late owner").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        let i = file_intent(&audio, Some("g1"));
        enqueue(&conn, std::slice::from_ref(&i));
        let s1 = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(s1.blocked, 1, "surviving owner wins");
        assert!(audio.exists());
        // Owner purged elsewhere.
        conn.execute("DELETE FROM recordings", []).unwrap();
        crate::sweeps::pending_file_removals_sweep(&conn, tmp.path());
        assert!(!audio.exists(), "drain completes after the owner is gone");
        assert!(!queue_ids(&conn).contains(&i.intent_id));
    }

    /// N7-ack window: unlink succeeded but the ACK write fails (aborting
    /// trigger) — the exact intent stays durable; after the trigger is
    /// dropped the same drain settles it idempotently by absence.
    #[test]
    fn n7_ack_failure_then_idempotent_absent_settle() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("SYNTHETIC_E18_PATH_NOTE_ID_KEY.wav");
        std::fs::write(&audio, b"RIFF ackwin").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = file_intent(&audio, Some("g1"));
        enqueue(&conn, std::slice::from_ref(&i));
        conn.execute(
            "CREATE TRIGGER block_ack BEFORE INSERT ON sync_state
             WHEN NEW.key = 'pending_file_removals'
             BEGIN SELECT RAISE(ABORT, 'SYNTHETIC_E18_ERROR_SQL'); END",
            [],
        )
        .unwrap();
        let s = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert!(!audio.exists(), "unlink itself succeeded");
        assert_eq!(s.pending, 1, "ack failure leaves the exact intent durable");
        assert_eq!(
            serde_json::to_value(s.diagnostic().unwrap()).unwrap(),
            serde_json::json!({"category":"pending_cleanup","count":1}),
            "E18_CLEANUP_NO_RAW_FIELDS"
        );
        assert!(queue_ids(&conn).contains(&i.intent_id));
        conn.execute("DROP TRIGGER block_ack", []).unwrap();
        crate::sweeps::pending_file_removals_sweep(&conn, tmp.path());
        assert!(
            !queue_ids(&conn).contains(&i.intent_id),
            "idempotent absent settle after recovery"
        );
    }

    /// N7 republished replacement between unlink and ack: a new file at
    /// the path while the OLD intent is unacked — the absent-settle must
    /// refuse (present replacement) and keep the intent blocked, never
    /// destroy the replacement.
    #[test]
    fn n7_replacement_between_unlink_and_ack_preserved() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("rep.wav");
        std::fs::write(&audio, b"RIFF rep old").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = file_intent(&audio, Some("g1"));
        enqueue(&conn, std::slice::from_ref(&i));
        // Simulate: unlink happened, ack crashed, someone re-published.
        std::fs::remove_file(&audio).unwrap();
        std::fs::write(&audio, b"RIFF rep NEW").unwrap();
        let s = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(s.blocked, 1, "replacement refused, not adopted");
        assert_eq!(
            std::fs::read(&audio).unwrap(),
            b"RIFF rep NEW",
            "replacement preserved"
        );
        assert!(
            queue_ids(&conn).contains(&i.intent_id),
            "intent stays visible"
        );
    }

    /// N8 concurrency/RMW on a REAL shared on-disk DB: two independent
    /// connections enqueue same-path intents with DIFFERENT generations
    /// plus an equivalent duplicate — no lost queue updates, no ack of a
    /// foreign intent, exact conditional ack only.
    #[test]
    fn n8_concurrent_enqueue_no_lost_updates_exact_ack() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("conc.wav");
        std::fs::write(&audio, b"RIFF conc").unwrap();
        let db_path = tmp.path().join("conc.db");
        let key = [0x5fu8; 32];
        let db1 = medical_db::Database::open(&db_path, Some(key)).unwrap();
        let db2 = medical_db::Database::open(&db_path, Some(key)).unwrap();
        let i1 = file_intent(&audio, Some("g1"));
        let mut i2 = file_intent(&audio, Some("g2"));
        i2.target = i1.target.clone();
        {
            let c1 = db1.conn().unwrap();
            let mut q = ContentSyncRepo::get_pending_file_removals(&c1).unwrap();
            q.push(i1.clone());
            ContentSyncRepo::set_pending_file_removals(&c1, &q).unwrap();
        }
        {
            let c2 = db2.conn().unwrap();
            let mut q = ContentSyncRepo::get_pending_file_removals(&c2).unwrap();
            q.push(i2.clone());
            // An equivalent duplicate of i1's obligation (same
            // path+gen+target) enters through the CONTRACT merge (the
            // same path every enqueue uses): dedup keeps ONE, never
            // drops the other generation.
            let mut dup = i1.clone();
            dup.intent_id = CleanupIntent::mint_intent_id();
            medical_db::cleanup_intent::merge_intents(&mut q, vec![dup]);
            ContentSyncRepo::set_pending_file_removals(&c2, &q).unwrap();
        }
        {
            let c1 = db1.conn().unwrap();
            let q = ContentSyncRepo::get_pending_file_removals(&c1).unwrap();
            let paths_g1 = q
                .iter()
                .filter(|i| i.generation.as_deref() == Some("g1"))
                .count();
            let paths_g2 = q
                .iter()
                .filter(|i| i.generation.as_deref() == Some("g2"))
                .count();
            assert_eq!(paths_g1, 1, "equivalent duplicate deduped to one");
            assert_eq!(paths_g2, 1, "no lost update for the other generation");
            // Exact conditional ack from a DIFFERENT connection: removes
            // only g2's intent, never g1's.
            ContentSyncRepo::update_pending_file_removals(&c1, |queue| {
                queue.retain(|i| i.intent_id != i2.intent_id);
                Ok(())
            })
            .unwrap();
            let after = ContentSyncRepo::get_pending_file_removals(&c1).unwrap();
            assert!(after.iter().any(|i| i.intent_id == i1.intent_id));
            assert!(!after.iter().any(|i| i.intent_id == i2.intent_id));
        }
    }

    // ─── N6/proof-variant: the authorized_evidence route ──────────────

    /// Helper: an unbound intent carrying AUTHORIZED publication evidence
    /// — the exact shape the purge transaction enqueues when the guarded
    /// preflight could not qualify (guard busy), capturing the FINALIZED
    /// binding's ciphertext sha/len from the B row BEFORE the destructive
    /// cascade (see crates/db/tests/purge_db02_c2_stage10.rs N2). The
    /// evidence's crypto kind is taken from the ACTUAL bytes, exactly as
    /// the purge capture classifies them.
    fn evidence_intent(path: &Path, generation: &str) -> CleanupIntent {
        let mut pinned = PinnedFile::open(path).expect("pin");
        let (sha, len, class) = pinned.hash_and_classify().expect("hash");
        let kind = match class {
            ByteClass::AeadCiphertext => CryptoKind::FinalizedAead,
            ByteClass::Plaintext => CryptoKind::LegacyPlaintext,
        };
        let mut i = intent(path, Some(generation), CleanupTarget::Unbound);
        i.authorized_evidence = Some(AuthorizedEvidence {
            content_sha256: sha,
            content_len: len,
            crypto_kind: kind,
        });
        i
    }

    /// N6/evidence positive (no permanent refusal): a busy-preflight
    /// purge left an evidence-bearing unbound intent; once the guard is
    /// free, the retry drain qualifies today's bytes against the
    /// authorized bytes and completes — removed + exactly acked.
    #[test]
    fn n6_evidence_route_positive_completes_after_release() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("ev-pos.wav");
        std::fs::write(&audio, b"RIFF evidence positive").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = evidence_intent(&audio, "g1");
        enqueue(&conn, std::slice::from_ref(&i));
        let s = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(
            s.resolved, 1,
            "authorized evidence qualifies — no permanent refusal"
        );
        assert_eq!(s.blocked, 0);
        assert!(!audio.exists(), "authorized bytes removed");
        assert!(!queue_ids(&conn).contains(&i.intent_id), "exactly acked");
    }

    /// N6/evidence mismatch: the locator was REPLACED after the capture —
    /// today's bytes differ from the authorized publication bytes. The
    /// evidence route must refuse BEFORE destructive IO; the replacement
    /// is preserved and the intent stays visible/blocked.
    #[test]
    fn n6_evidence_route_refuses_replaced_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("ev-rep.wav");
        std::fs::write(&audio, b"RIFF evidence original").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = evidence_intent(&audio, "g1");
        // A foreign writer replaces the object with different bytes.
        std::fs::remove_file(&audio).unwrap();
        std::fs::write(&audio, b"RIFF REPLACEMENT BYTES").unwrap();
        enqueue(&conn, std::slice::from_ref(&i));
        let s = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(
            s.blocked, 1,
            "replaced bytes refused against authorized evidence"
        );
        assert_eq!(
            std::fs::read(&audio).unwrap(),
            b"RIFF REPLACEMENT BYTES",
            "replacement preserved"
        );
        assert!(queue_ids(&conn).contains(&i.intent_id), "intent visible");
    }

    /// N6/evidence symlink: the bound path became a symlink after the
    /// capture — never followed, target bytes survive, blocked.
    ///
    /// Unix-only fixture for the same reason as `n6_symlink_never_followed`:
    /// planted via `std::os::unix::fs::symlink`, which does not exist on
    /// Windows.
    #[cfg(unix)]
    #[test]
    fn n6_evidence_route_symlink_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("ev-real.wav");
        std::fs::write(&real, b"RIFF evidence real").unwrap();
        let bound = tmp.path().join("ev-bound.wav");
        std::fs::write(&bound, b"RIFF evidence bound original").unwrap();
        let (db, _id) = db_with_row(&bound);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = evidence_intent(&bound, "g1");
        std::fs::remove_file(&bound).unwrap();
        std::os::unix::fs::symlink(&real, &bound).unwrap();
        enqueue(&conn, std::slice::from_ref(&i));
        let s = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(s.blocked, 1, "symlink refused on the evidence route");
        assert_eq!(
            std::fs::read(&real).unwrap(),
            b"RIFF evidence real",
            "symlink target NEVER destroyed"
        );
        assert!(queue_ids(&conn).contains(&i.intent_id));
    }

    /// N6/evidence vs surviving owner: the ownership recheck UNDER the
    /// guard precedes evidence qualification — a rebound owner (new
    /// publication generation at the same path) wins, bytes intact.
    #[test]
    fn n6_evidence_route_surviving_owner_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("ev-owner.wav");
        std::fs::write(&audio, b"RIFF evidence owner").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        // The owner row SURVIVES (the intent came from an earlier purge
        // whose row binding was rebound to the same path).
        let i = evidence_intent(&audio, "g1");
        enqueue(&conn, std::slice::from_ref(&i));
        let s = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(s.blocked, 1, "surviving owner beats authorized evidence");
        assert!(audio.exists(), "owner's bytes preserved");
        assert!(queue_ids(&conn).contains(&i.intent_id));
    }

    /// N6/evidence + newer typed generation at the same path: the newer
    /// FILE intent is the current destructive authority (processed
    /// first); the older evidence intent then settles by observed
    /// ABSENCE — never path-wide, never adoption of a replacement.
    #[test]
    fn n6_evidence_route_settles_by_absence_after_newer_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("ev-new.wav");
        std::fs::write(&audio, b"RIFF evidence newer").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let old = evidence_intent(&audio, "gen-old");
        let newer = file_intent(&audio, Some("gen-new"));
        enqueue(&conn, &[old.clone(), newer.clone()]);
        let s = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(
            s.resolved, 2,
            "newer authority removes; old settles by absence"
        );
        assert_eq!(s.blocked, 0);
        assert!(!audio.exists());
        let ids = queue_ids(&conn);
        assert!(!ids.contains(&old.intent_id) && !ids.contains(&newer.intent_id));
    }

    // ─── N6/C1 (Codie R1): generation authority on the evidence route ──

    /// N6/C1, probe-A2 shape: an OLD evidence-bearing unbound intent must
    /// not act while a NEWER different-generation FILE obligation for the
    /// same path stays durable. A selected-only drain of the OLD intent
    /// (the newer obligation remains in the durable queue) must keep the
    /// locator AND its actual bytes alive until the newer authority itself
    /// acts — byte-hash equality never crosses generations, and no hostile
    /// writer is involved: every queue entry is a cooperating purge.
    #[test]
    fn n6_old_evidence_vs_newer_file_selected_only_survives() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("c1-a2.wav");
        std::fs::write(&audio, b"RIFF c1 a2 shared bytes").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let old = evidence_intent(&audio, "gen-1");
        let newer = file_intent(&audio, Some("gen-2"));
        enqueue(&conn, &[old.clone(), newer.clone()]);
        let s = drain_cleanup_intents(&conn, tmp.path(), std::slice::from_ref(&old));
        assert!(
            audio.exists(),
            "C1 RED: old gen-1 evidence intent destroyed the locator while the newer gen-2 obligation stayed durable"
        );
        assert_eq!(
            std::fs::read(&audio).unwrap(),
            b"RIFF c1 a2 shared bytes",
            "actual bytes survive until the newer authority acts"
        );
        assert_eq!(s.blocked, 1, "old evidence intent superseded → blocked");
        let ids = queue_ids(&conn);
        assert!(ids.contains(&old.intent_id), "old obligation stays durable");
        assert!(
            ids.contains(&newer.intent_id),
            "newer obligation stays durable"
        );
        // The NEWER authority then completes on its own selected drain:
        // no permanent hold — authorized cleanup works.
        let s2 = drain_cleanup_intents(&conn, tmp.path(), std::slice::from_ref(&newer));
        assert_eq!(
            s2.resolved, 1,
            "newer generation completes (no universal hold)"
        );
        assert!(!audio.exists(), "newer authority removed the object");
        assert!(
            queue_ids(&conn).contains(&old.intent_id),
            "older obligation still not settled by the newer completion"
        );
    }

    /// N6/C1, probe-C2 shape: TWO evidence-bearing intents, same path,
    /// SAME bytes, DIFFERENT generations. Selected-only old drain must
    /// keep the object; the NEWEST generation is its own authority and
    /// completes on the full drain; the older then settles by observed
    /// absence on a later drain — no generation-blind double act, no
    /// permanent hold.
    #[test]
    fn n6_two_evidence_intents_diff_generation_ordered() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("c1-c2.wav");
        std::fs::write(&audio, b"RIFF c1 c2 two evidence").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let e_old = evidence_intent(&audio, "gen-1");
        let e_new = evidence_intent(&audio, "gen-2");
        enqueue(&conn, &[e_old.clone(), e_new.clone()]);
        // Selected-only OLD: object and bytes survive.
        let s1 = drain_cleanup_intents(&conn, tmp.path(), std::slice::from_ref(&e_old));
        assert!(
            audio.exists(),
            "C2 RED: older gen-1 evidence intent destroyed the locator while the newer gen-2 evidence obligation existed"
        );
        assert_eq!(
            std::fs::read(&audio).unwrap(),
            b"RIFF c1 c2 two evidence",
            "actual bytes survive until the newest authority acts"
        );
        assert_eq!(s1.blocked, 1, "older evidence superseded → blocked");
        assert_eq!(s1.resolved, 0);
        // Full drain: the NEWEST generation acts; the older stays durable.
        let s2 = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert!(!audio.exists(), "newest generation removed the object");
        assert_eq!(s2.resolved, 1, "newest evidence settles");
        assert_eq!(s2.blocked, 1, "older evidence still superseded");
        let ids = queue_ids(&conn);
        assert!(ids.contains(&e_old.intent_id), "older stays durable");
        assert!(!ids.contains(&e_new.intent_id), "newest exactly acked");
        // Follow-up: the older settles by observed absence — no permanent hold.
        let s3 = drain_cleanup_intents(&conn, tmp.path(), std::slice::from_ref(&e_old));
        assert_eq!(s3.resolved, 1, "older settles by absence afterward");
        assert!(!queue_ids(&conn).contains(&e_old.intent_id));
    }

    /// N6/C1, later-side pairing (file→evidence): an OLD FILE intent must
    /// not act while a NEWER evidence-bearing obligation for the same path
    /// stays durable — the later-side unbound exclusion may not blind the
    /// guard to destructive evidence authority (inverse of the A2 shape;
    /// the file→file control is `n6_same_bytes_new_generation_is_new_authority`).
    #[test]
    fn n6_old_file_vs_newer_evidence_selected_only_survives() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("c1-inv.wav");
        std::fs::write(&audio, b"RIFF c1 inverse pairing").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let old = file_intent(&audio, Some("gen-1"));
        let newer = evidence_intent(&audio, "gen-2");
        enqueue(&conn, &[old.clone(), newer.clone()]);
        let s = drain_cleanup_intents(&conn, tmp.path(), std::slice::from_ref(&old));
        assert!(
            audio.exists(),
            "later-side RED: old file intent destroyed the locator while a newer evidence obligation stayed durable"
        );
        assert_eq!(
            std::fs::read(&audio).unwrap(),
            b"RIFF c1 inverse pairing",
            "actual bytes survive until the newer authority acts"
        );
        assert_eq!(s.blocked, 1, "old file intent superseded → blocked");
        let ids = queue_ids(&conn);
        assert!(ids.contains(&old.intent_id));
        assert!(ids.contains(&newer.intent_id));
        // The newer evidence authority completes on its own drain.
        let s2 = drain_cleanup_intents(&conn, tmp.path(), std::slice::from_ref(&newer));
        assert_eq!(s2.resolved, 1, "newer evidence authority completes");
        assert!(!audio.exists());
        assert!(queue_ids(&conn).contains(&old.intent_id));
    }

    // ─── N7 fault matrix supplements ──────────────────────────────────

    /// N7 owner-query failure: the ownership read itself fails (damaged
    /// catalog) — the drain must defer DESTRUCTIVELY: pending (retryable
    /// category), never blocked-as-complete, never destroyed bytes.
    #[test]
    fn n7_owner_read_failure_is_pending_never_destructive() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("ownerfail.wav");
        std::fs::write(&audio, b"RIFF ownerfail").unwrap();
        let (db, _id) = db_with_row(&audio);
        let conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = file_intent(&audio, Some("g1"));
        enqueue(&conn, std::slice::from_ref(&i));
        // Damage the owner catalog so the ownership query errors (the
        // recordings relation no longer exposes audio_path).
        conn.execute("DROP TABLE recordings", []).unwrap();
        conn.execute("CREATE VIEW recordings AS SELECT 1 AS id", [])
            .unwrap();
        let s = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(
            s.pending, 1,
            "owner read failure defers — pending, not blocked"
        );
        assert!(
            audio.exists(),
            "bytes never touched on an unreadable owner catalog"
        );
        assert!(
            queue_ids(&conn).contains(&i.intent_id),
            "intent stays durable"
        );
    }

    /// N7 ack COMMIT failure (distinct from the ack WRITE failure above):
    /// a one-shot SQLite commit hook fails the ack RMW's COMMIT after the
    /// unlink already ran. The exact intent stays durable, the connection
    /// stays usable, and the SAME process settles it idempotently by
    /// absence on the next sweep.
    #[test]
    fn n7_ack_commit_failure_keeps_exact_intent_retryable() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("ackcommit.wav");
        std::fs::write(&audio, b"RIFF ackcommit").unwrap();
        let (db, _id) = db_with_row(&audio);
        // rusqlite 0.42: commit_hook takes &mut self and reports failure.
        let mut conn = db.conn().unwrap();
        conn.execute("DELETE FROM recordings", []).unwrap();
        let i = file_intent(&audio, Some("g1"));
        enqueue(&conn, std::slice::from_ref(&i));
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let armed = flag.clone();
        conn.commit_hook(Some(Box::new(move || {
            armed.swap(false, std::sync::atomic::Ordering::SeqCst)
        })))
        .expect("install commit hook");
        let s = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        conn.commit_hook(None::<fn() -> bool>)
            .expect("remove commit hook");
        assert!(
            !audio.exists(),
            "unlink completed before the ack commit failed"
        );
        assert_eq!(
            s.pending, 1,
            "ack COMMIT failure leaves the exact intent durable"
        );
        assert!(queue_ids(&conn).contains(&i.intent_id));
        // SAME-process recovery: connection reusable, idempotent settle.
        crate::sweeps::pending_file_removals_sweep(&conn, tmp.path());
        assert!(
            !queue_ids(&conn).contains(&i.intent_id),
            "idempotent absent settle after commit recovery"
        );
    }

    // ─── N5: publication vs the drain's own window ────────────────────

    /// N5: a REAL production publication (stopped-recording in-place
    /// replacement) launched AFTER the drain acquired its exclusive
    /// Mutation guard — i.e. after the drain's last owner read, before
    /// the unlink — defers safely (bytes and pending flag untouched) and
    /// completes once the drain window closes. The drain's guard is the
    /// same `try_acquire_artifact_guard(Mutation)` lease every publisher
    /// must take, so no cooperating FerriScribe publisher can interleave
    /// inside the check→unlink window.
    #[test]
    fn n5_real_publication_defers_inside_drain_window_then_completes() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let db_key = [0x5Du8; 32];
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key(db_key);
        let db = medical_db::Database::open(&data_dir.join("n5.db"), Some(db_key)).unwrap();
        let plain = data_dir.join("n5-pub.wav");
        std::fs::write(&plain, b"RIFF n5 plaintext publication bytes").unwrap();
        let rec = Recording::new("n5", plain.clone());
        let id = rec.id;
        let generation: String = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                [&id.to_string()],
            )
            .unwrap();
            let res = medical_db::audio_artifacts::AudioArtifactsRepo::reserve(
                &conn,
                &id,
                medical_db::audio_artifacts::AudioObligation::Required,
                medical_db::audio_artifacts::AudioPlacement::RequiredHere,
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            medical_db::audio_artifacts::AudioArtifactsRepo::publish_binding(
                &conn,
                &id,
                &plain,
                Some(std::fs::metadata(&plain).unwrap().len()),
                &res.generation,
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            conn.query_row(
                "SELECT generation FROM audio_artifact_state WHERE recording_id = ?1",
                [&id.to_string()],
                |r| r.get(0),
            )
            .unwrap()
        };

        // The drain's window: exclusive Mutation guard held after the
        // last owner read, through qualification and unlink.
        let window = try_acquire_artifact_guard(&data_dir, ArtifactAccess::Mutation)
            .expect("drain window guard");
        crate::commands::audio::encrypt_stopped_recording(&db, id, &plain, &generation, &data_dir);
        assert_eq!(
            std::fs::read(&plain).unwrap(),
            b"RIFF n5 plaintext publication bytes",
            "publication deferred inside the drain window — bytes untouched"
        );
        {
            let conn = db.conn().unwrap();
            let pending: i64 = conn
                .query_row(
                    "SELECT encryption_pending FROM recordings WHERE id = ?1",
                    [&id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(pending, 1, "pending flag kept for the retry sweep");
        }
        drop(window); // the drain window closes
        crate::commands::audio::encrypt_stopped_recording(&db, id, &plain, &generation, &data_dir);
        assert!(
            medical_security::file_crypto::is_encrypted(&plain),
            "publication completes after the drain window"
        );
    }

    // ── Trash deletion pipeline audit fixes (#6-HIGH-3, #6-HIGH-5, #6-MED-6, #6-LOW-9) ──

    /// #6-HIGH-3: Unmounted/missing parent directory or bare relative path
    /// must stay `Pending` (NEVER falsely acked as `Resolved`) across ALL
    /// four target legs: `File`, `Unbound` (plain), `Unbound` (evidence), and
    /// `Missing`.
    #[test]
    fn unmounted_parent_and_bare_relative_path_stay_pending_never_acked() {
        let tmp = tempfile::tempdir().unwrap();
        let db = medical_db::Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();

        let unmounted_dir = tmp.path().join("unmounted-volume-xyz");
        let unmounted_file = unmounted_dir.join("file-visit.wav");
        let unmounted_unbound = unmounted_dir.join("unbound-visit.wav");
        let unmounted_evidence = unmounted_dir.join("evidence-visit.wav");
        let unmounted_missing = unmounted_dir.join("missing-visit.wav");

        let file_target_intent = intent(
            &unmounted_file,
            Some("g1"),
            CleanupTarget::File(FileTarget {
                canonical_parent: unmounted_dir.to_string_lossy().into_owned(),
                entry_name: "file-visit.wav".into(),
                platform: FilePlatform::current(),
                volume_id: "1".into(),
                file_id: "2".into(),
                content_sha256: "00".repeat(32),
                content_len: 10,
                crypto_kind: CryptoKind::LegacyPlaintext,
            }),
        );
        let plain_unbound_unmounted = intent(&unmounted_unbound, None, CleanupTarget::Unbound);
        let mut evidence_unbound_unmounted =
            intent(&unmounted_evidence, Some("g2"), CleanupTarget::Unbound);
        evidence_unbound_unmounted.authorized_evidence = Some(AuthorizedEvidence {
            content_sha256: "11".repeat(32),
            content_len: 10,
            crypto_kind: CryptoKind::FinalizedAead,
        });
        let missing_unmounted = intent(
            &unmounted_missing,
            Some("g3"),
            CleanupTarget::Missing {
                canonical_parent: unmounted_dir.to_string_lossy().into_owned(),
                entry_name: "missing-visit.wav".into(),
            },
        );
        let bare_relative_unbound =
            intent(Path::new("bare-relative.wav"), None, CleanupTarget::Unbound);

        let intents = vec![
            file_target_intent,
            plain_unbound_unmounted,
            evidence_unbound_unmounted,
            missing_unmounted,
            bare_relative_unbound,
        ];
        enqueue(&conn, &intents);

        let summary = drain_cleanup_intents(&conn, tmp.path(), &intents);
        assert_eq!(
            summary.resolved, 0,
            "missing parent / bare relative path must NEVER falsely ack"
        );
        assert_eq!(
            summary.pending,
            intents.len(),
            "all unmounted-parent and bare-relative intents must stay Pending"
        );
        assert_eq!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .unwrap()
                .len(),
            intents.len(),
            "all intents must remain durably queued"
        );

        // Also directly pin `process_intent` on a `Missing` target with an
        // empty `canonical_parent` (defense-in-depth beyond queue validation).
        let missing_empty_parent = intent(
            Path::new("bare-relative.wav"),
            Some("g4"),
            CleanupTarget::Missing {
                canonical_parent: String::new(),
                entry_name: "bare-relative.wav".into(),
            },
        );
        let guard = mutation_guard(tmp.path()).expect("guard");
        assert_eq!(
            process_intent(&conn, &guard, &[missing_empty_parent], 0),
            DrainStatus::Pending,
            "empty canonical_parent on Missing must stay Pending, never Resolved"
        );
    }

    /// #6-MED-6: Out-of-policy paths (disallowed extensions, protected system
    /// dirs, sensitive dot components, relative subdirs) fail closed in BOTH
    /// `qualify_cleanup_proofs` and `drain_cleanup_intents`, leaving files
    /// untouched on disk.
    #[test]
    fn path_and_extension_confinement_blocks_out_of_policy_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let db = medical_db::Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();

        // Non-audio file in temp dir: must NEVER be qualified or destroyed.
        let non_audio = tmp.path().join("clinical-notes.txt");
        std::fs::write(&non_audio, b"important non-audio file").unwrap();
        let rec = Recording::new("notes.txt", non_audio.clone());
        medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();

        let qualified = qualify_cleanup_proofs(&conn, tmp.path(), &[rec.id]);
        assert!(
            qualified.proofs.is_empty(),
            "non-audio extension must never qualify"
        );

        // Even if a crafted intent targets the non-audio file directly, drain
        // must block and preserve the file.
        let crafted_txt = file_intent(&non_audio, Some("g1"));
        let crafted_sys = intent(Path::new("/etc/passwd.wav"), None, CleanupTarget::Unbound);
        let crafted_dot = intent(
            &tmp.path().join(".ssh").join("id_rsa.wav"),
            None,
            CleanupTarget::Unbound,
        );
        let crafted_rel = intent(Path::new("subdir/visit.wav"), None, CleanupTarget::Unbound);

        // Delete DB row so ownership doesn't mask policy check.
        conn.execute("DELETE FROM recordings WHERE id = ?1", [rec.id.to_string()])
            .unwrap();

        let intents = vec![crafted_txt, crafted_sys, crafted_dot, crafted_rel];
        enqueue(&conn, &intents);

        let summary = drain_cleanup_intents(&conn, tmp.path(), &intents);
        assert_eq!(summary.resolved, 0);
        assert_eq!(summary.blocked, intents.len());
        assert!(
            non_audio.exists(),
            "out-of-policy non-audio file must never be deleted"
        );

        // Positive control: `.wav` and `.enc` under a user/temp directory pass.
        assert!(validate_audio_cleanup_path(&tmp.path().join("visit.wav")).is_ok());
        assert!(validate_audio_cleanup_path(&tmp.path().join("visit.ENC")).is_ok());
        assert!(validate_audio_cleanup_path(Path::new("/etc/visit.wav")).is_err());
        assert!(validate_audio_cleanup_path(Path::new("/usr/bin/visit.wav")).is_err());
        assert!(validate_audio_cleanup_path(&tmp.path().join("notes.pdf")).is_err());
    }

    /// #6-LOW-9: When a plain `Unbound` intent and an evidence-bearing
    /// `Unbound` intent share the same path, drain sorts evidence-bearing
    /// FIRST so it removes the file and the plain `Unbound` settles by
    /// observed absence in a SINGLE pass (zero spurious `Blocked`).
    #[test]
    fn drain_orders_evidence_unbound_before_plain_unbound_same_path() {
        let tmp = tempfile::tempdir().unwrap();
        let db = medical_db::Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();

        let audio = tmp.path().join("ev-sort.wav");
        let bytes = b"RIFF evidence sort order test";
        std::fs::write(&audio, bytes).unwrap();
        let mut pinned = PinnedFile::open(&audio).unwrap();
        let (sha, len, _) = pinned.hash_and_classify().unwrap();
        drop(pinned);

        // Plain unbound appears FIRST in the queue; evidence-bearing SECOND.
        let plain_unbound = intent(&audio, None, CleanupTarget::Unbound);
        let mut evidence_unbound = intent(&audio, Some("g-ev"), CleanupTarget::Unbound);
        evidence_unbound.authorized_evidence = Some(AuthorizedEvidence {
            content_sha256: sha,
            content_len: len,
            crypto_kind: CryptoKind::LegacyPlaintext,
        });
        let intents = vec![plain_unbound, evidence_unbound];
        enqueue(&conn, &intents);

        let summary = drain_cleanup_intents(&conn, tmp.path(), &intents);
        assert_eq!(summary.resolved, 2, "both intents settle in one pass");
        assert_eq!(summary.blocked, 0, "no spurious Blocked on plain unbound");
        assert!(
            !audio.exists(),
            "authorized evidence removed the audio file"
        );
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .unwrap()
                .is_empty()
        );
    }

    fn capture_logs(run: impl FnOnce()) -> String {
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct BufWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer_buf = Arc::clone(&buf);
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || BufWriter(Arc::clone(&writer_buf)))
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        String::from_utf8(buf.lock().unwrap().clone()).unwrap()
    }

    // Introduce the race only after pinning and byte verification. The drain is
    // synchronous, so a one-shot thread-local hook cannot affect sibling tests.
    #[cfg(unix)]
    thread_local! {
        static BEFORE_UNLINK: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
    }

    #[cfg(unix)]
    pub(super) fn before_unlink(path: &Path) {
        if let Some(hook) = BEFORE_UNLINK.take() {
            hook(path);
        }
    }

    #[cfg(unix)]
    fn capture_unlink_race(hook: fn(&Path), make_intent: fn(&Path) -> CleanupIntent) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("PATIENT_SMITH_SECRET_999.enc");
        std::fs::write(&audio, b"FE1 synthetic fixture").unwrap();
        let db = medical_db::Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let intent = make_intent(&audio);
        enqueue(&conn, std::slice::from_ref(&intent));
        let captured = capture_logs(|| {
            BEFORE_UNLINK.set(Some(hook));
            let first = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
            assert_eq!((first.pending, first.resolved, first.blocked), (1, 0, 0));
        });
        assert!(!captured.contains("PATIENT_SMITH_SECRET_999"));
        assert!(!audio.try_exists().unwrap());
        assert_eq!(queue_ids(&conn), [intent.intent_id]);
        let retry = drain_cleanup_intents(&conn, tmp.path(), &queue_ids_ids(&conn));
        assert_eq!(retry.resolved, 1);
        assert!(queue_ids(&conn).is_empty());
        captured
    }

    #[cfg(unix)]
    #[test]
    fn unlink_link_count_warning_keeps_evidence_pending_until_absent() {
        let log = capture_unlink_race(
            |path| std::fs::hard_link(path, path.with_extension("alias")).unwrap(),
            |path| evidence_intent(path, "g1"),
        );
        assert!(
            log.contains("category=\"post_unlink_link_count_unchanged\""),
            "{log}"
        );
        assert!(log.contains("pre_nlink=1") && log.contains("post_nlink=1"));
        assert!(!log.contains("unlink_failed") && !log.contains("unlink_os_failed"));
    }

    #[cfg(unix)]
    #[test]
    fn unlink_os_warning_includes_errno_and_keeps_file_intent_pending() {
        let log = capture_unlink_race(
            |path| std::fs::remove_file(path).unwrap(),
            |path| file_intent(path, None),
        );
        assert!(log.contains("category=\"unlink_os_failed\""), "{log}");
        assert!(log.contains("io_kind=\"not_found\""));
        assert!(log.contains(&format!("os_errno={}", libc::ENOENT)));
    }

    /// #6-HIGH-5: PHI-safe logging in `cleanup_drain` must never leak raw
    /// `DbError` / SQLite trigger messages / `PathBuf`s / filenames into logs.
    #[test]
    fn cleanup_drain_phi_safe_logging_emits_no_raw_error_or_path() {
        const PHI_SENTINEL: &str = "PHI-SENTINEL-JaneDoe-2026-visit";

        let tmp = tempfile::tempdir().unwrap();
        let phi_data_dir = tmp.path().join(format!("{PHI_SENTINEL}-missing-dir"));
        let audio = tmp.path().join(format!("{PHI_SENTINEL}.wav"));
        std::fs::write(&audio, b"RIFF phi log test").unwrap();

        let db = medical_db::Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let target_intent = file_intent(&audio, Some("g1"));
        enqueue(&conn, std::slice::from_ref(&target_intent));

        // Trigger an ack DB error containing PHI_SENTINEL in the SQLite message.
        conn.execute(
            &format!(
                "CREATE TRIGGER fail_ack_phi BEFORE INSERT ON sync_state
                 WHEN NEW.key = 'pending_file_removals'
                 BEGIN SELECT RAISE(ABORT, '{PHI_SENTINEL}-sqlite-error'); END"
            ),
            [],
        )
        .unwrap();

        let captured = capture_logs(|| {
            // 1. ArtifactGuardError on nonexistent PHI-named data_dir.
            let _ = mutation_guard(&phi_data_dir);
            // 2. Drain triggers ack failure with PHI_SENTINEL in rusqlite error.
            let summary =
                drain_cleanup_intents(&conn, tmp.path(), std::slice::from_ref(&target_intent));
            assert_eq!(summary.pending, 1);
        });

        assert!(
            !captured.contains(PHI_SENTINEL),
            "cleanup_drain logs must NEVER emit PHI paths or raw SQLite error strings, got:\n{captured}"
        );
        assert!(
            captured.contains("error_kind="),
            "PHI-safe error_kind discriminant must still be logged, got:\n{captured}"
        );
    }

    /// P2-20 regression: `audio_path_owned`'s canonical-alias SQL query must
    /// match both Unix `'/'` and Windows `'\\'` separators when selecting
    /// same-basename candidate rows.
    #[test]
    fn audio_path_owned_query_matches_both_unix_and_windows_separators() {
        let db = medical_db::Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();

        let mut unix_rec = Recording::new(
            "visit.wav",
            std::path::PathBuf::from("/clinic/recordings/visit.wav"),
        );
        unix_rec.id = uuid::Uuid::new_v4();
        medical_db::recordings::RecordingsRepo::insert(&conn, &unix_rec).unwrap();

        let mut win_rec = Recording::new(
            "visit.wav",
            std::path::PathBuf::from(r"C:\Clinic\Recordings\visit.wav"),
        );
        win_rec.id = uuid::Uuid::new_v4();
        medical_db::recordings::RecordingsRepo::insert(&conn, &win_rec).unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT audio_path FROM recordings
                  WHERE audio_path IS NOT NULL AND audio_path != ?1
                    AND (audio_path LIKE '%/' || ?2 OR audio_path LIKE '%\\' || ?2)",
            )
            .unwrap();
        let rows: Vec<String> = stmt
            .query_map(
                rusqlite::params![r"\\?\C:\Clinic\Recordings\visit.wav", "visit.wav"],
                |r| r.get(0),
            )
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            rows.contains(&r"C:\Clinic\Recordings\visit.wav".to_string()),
            "Windows backslash path must be returned as a canonical-alias candidate: {rows:?}"
        );
        assert!(
            rows.contains(&"/clinic/recordings/visit.wav".to_string()),
            "Unix slash path must still be returned as a candidate: {rows:?}"
        );
    }
}
