//! Coordinated DB file-family transitions (Stage12 D2 / DB-05+DB-06,
//! DB-safety plan 2026-11-05).
//!
//! SQL cannot atomically cover `rename` + directory durability + secret-store
//! mutation. This module is the ONE narrow filesystem/identity/durability
//! coordinator governing plaintext→encrypted migration, snapshot placement
//! and native recovery/wipe. It lives in `medical_db` and therefore must NOT
//! depend on `medical_backup` or `medical_security`: backup/app callers
//! supply validation and secret operations at their existing layers through
//! the [`TransitionSecretStore`] trait and verifier closures.
//!
//! # Model
//!
//! Every transition is an *operation* identified by a fresh UUID with a
//! private, restrictive (`0700`) staging directory
//! `.ferriscribe-transitions/<UUID>/` BELOW the canonical data directory
//! (same filesystem, so member moves are renames, never copies-over). The
//! lock/root directory itself is NEVER renamed or replaced — payload members
//! park/install under a continuously stable lock identity.
//!
//! The journal (`journal.json`, schemaVersion 1) records the operation id,
//! kind, stage, generation, member identity/digest/ownership and PROTECTED
//! KEY ACCOUNT REFERENCES ONLY — never keys, plaintext bodies or clinical
//! paths beyond the relative member names. Journal transitions are durably
//! written (write→fsync→rename→dir-fsync) BEFORE and AFTER side effects, and
//! crash re-entry (`resume`) verifies ACTUAL members on disk, not only the
//! stage label.
//!
//! Stages (fixed spelling, serialized consistently):
//! `prepared`, `original-preserved`, `replacement-verified`,
//! `original-parked`, `replacement-placed`, `key-committed`,
//! `final-verified`, `needs-reconciliation`.
//!
//! # Authority rules (D1/D4/D6/D7)
//!
//! - The caller must already hold an exclusive data-directory lease
//!   (AppOwner — borrowed, e.g. startup conversion before the pool exists —
//!   or ExclusiveMaintenance for closed-app restore/recovery) or acquire one
//!   before calling. This coordinator never acquires a lease itself, so it
//!   can never nest/conflict with the caller's proof.
//! - File identity (OS object ids) plus the operation generation — not a
//!   hash alone — owns rollback: same bytes on a new inode, or an
//!   intervening writer, cannot inherit an older operation's rollback
//!   authority over the destination.
//! - Symlinked or multiply-linked (ambiguous hardlink) members are refused,
//!   never followed; source/destination/staging overlap is refused.
//! - Foreign/old writers do not obey advisory locks: immediately before
//!   destructive placement the bound members' identities AND digests are
//!   re-verified and the DB-family namespace is re-scanned for unknown
//!   members; any change refuses placement. This is deterministic
//!   detection, NOT universal malicious-writer exclusion — the residual
//!   platform/foreign-participant contract is documented in the runbook.
//! - There is no POSIX copy-over fallback for Windows sharing/rename
//!   failures; file/metadata/unlink/sync failures propagate, and a
//!   warn-only sidecar cleanup never yields success.
//! - Directory durability is explicit on Unix (dir fsync) and an honest
//!   typed refusal on platforms without a supported operation.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Name of the operations root inside the canonical data directory.
pub const TRANSITIONS_DIR_NAME: &str = ".ferriscribe-transitions";
/// Name of the journal file inside an operation directory.
pub const JOURNAL_FILE_NAME: &str = "journal.json";
/// Prefix of the protected key accounts a transition may reference.
pub const KEY_ACCOUNT_PREFIX: &str = "db-key-transition:";

/// Names of the legacy fixed transition leftovers. A new operation never
/// creates or overwrites these; their presence is an unknown existing
/// operation artifact that must be reconciled first.
pub const LEGACY_LEFTOVER_SUFFIXES: [&str; 3] =
    [".encrypting", ".pre-encryption.bak", ".recovery-tmp"];

/// Kind of family transition (serialized into the journal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionKind {
    /// Startup/first-run plaintext → SQLCipher migration.
    Migration,
    /// Snapshot restore placement into a destination data directory.
    SnapshotRestore,
    /// Native recovery from a user-picked plaintext backup.
    NativeRecovery,
    /// Recovery wipe of the clinical store.
    Wipe,
}

impl TransitionKind {
    fn as_str(self) -> &'static str {
        match self {
            TransitionKind::Migration => "migration",
            TransitionKind::SnapshotRestore => "snapshot-restore",
            TransitionKind::NativeRecovery => "native-recovery",
            TransitionKind::Wipe => "wipe",
        }
    }
}

/// Forward-progress stage of a transition (fixed serialized spelling).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Prepared,
    OriginalPreserved,
    ReplacementVerified,
    OriginalParked,
    ReplacementPlaced,
    KeyCommitted,
    FinalVerified,
    NeedsReconciliation,
}

impl Stage {
    /// The fixed serialized spelling. Consistency is load-bearing: crash
    /// re-entry parses these strings back.
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Prepared => "prepared",
            Stage::OriginalPreserved => "original-preserved",
            Stage::ReplacementVerified => "replacement-verified",
            Stage::OriginalParked => "original-parked",
            Stage::ReplacementPlaced => "replacement-placed",
            Stage::KeyCommitted => "key-committed",
            Stage::FinalVerified => "final-verified",
            Stage::NeedsReconciliation => "needs-reconciliation",
        }
    }

    fn parse(s: &str) -> Option<Stage> {
        Some(match s {
            "prepared" => Stage::Prepared,
            "original-preserved" => Stage::OriginalPreserved,
            "replacement-verified" => Stage::ReplacementVerified,
            "original-parked" => Stage::OriginalParked,
            "replacement-placed" => Stage::ReplacementPlaced,
            "key-committed" => Stage::KeyCommitted,
            "final-verified" => Stage::FinalVerified,
            "needs-reconciliation" => Stage::NeedsReconciliation,
            _ => return None,
        })
    }
}

/// Which protected key account a journal reference names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAccount {
    Old,
    New,
}

impl KeyAccount {
    fn suffix(self) -> &'static str {
        match self {
            KeyAccount::Old => "old",
            KeyAccount::New => "new",
        }
    }
}

/// Full protected account name for a transition's key material, e.g.
/// `db-key-transition:<uuid>:old`. The account NAME appears in the journal;
/// the key BYTES never do.
pub fn key_account_name(operation_id: &str, which: KeyAccount) -> String {
    format!("{KEY_ACCOUNT_PREFIX}{operation_id}:{}", which.suffix())
}

/// OS file-object identity of one member (Unix `st_dev`/`st_ino` rendered as
/// non-lossy decimal strings; link count for hardlink-ambiguity refusal).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileIdentityRec {
    pub volume_id: String,
    pub file_id: String,
    pub nlink: u64,
}

/// Role of one family member (journal metadata only — no clinical data).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberRole {
    Main,
    Wal,
    Shm,
    Audio,
    Config,
    Other,
}

/// A bound or staged family member: identity + digest + ownership.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MemberRecord {
    /// Path relative to the data directory (never absolute, never clinical
    /// content).
    pub relative_path: String,
    pub role: MemberRole,
    pub sha256: String,
    pub len: u64,
    /// OS object identity captured when the member was bound. `None` on
    /// platforms without support — those platforms cannot authorize
    /// destructive replacement and must fail closed at bind time.
    pub identity: Option<FileIdentityRec>,
}

/// The journal (schemaVersion 1). Nonsecret by construction.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Journal {
    pub schema_version: u32,
    pub operation_id: String,
    pub kind: String,
    pub stage: String,
    /// `active`, `committed`, `rolled-back` or `needs-reconciliation`.
    pub disposition: String,
    /// Monotonically increasing per journal write; rollback ownership is
    /// (generation, identity), never a hash alone.
    pub generation: u64,
    pub created_at: String,
    pub updated_at: String,
    /// Current owned destination-generation members (updated by sanctioned
    /// `rebind_destination_member` calls such as WAL checkpointing).
    pub destination_members: Vec<MemberRecord>,
    /// Immutable snapshot of the pre-sanctioned original family members copied
    /// into `original/`. Never overwritten by `rebind_destination_member`;
    /// resume and rollback validate/restore `original/` against this record.
    #[serde(default)]
    pub preserved_members: Vec<MemberRecord>,
    /// Replacement members staged under `replacement/`.
    pub replacement_members: Vec<MemberRecord>,
    /// PROTECTED ACCOUNT REFERENCES ONLY (never key bytes).
    pub key_accounts: Vec<String>,
    /// Human-readable, PHI-free note (e.g. refusal reason).
    pub note: String,
}

/// How the live (primary) key is committed after durable placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCommitPolicy {
    /// Install only when the primary account is absent or already equal.
    InstallIfAbsentOrEqual,
    /// Explicit operator overwrite of a differing primary key.
    InstallOverwrite,
}

/// Secret operations supplied BY THE CALLER at the caller's existing layer
/// (backup crate / app wrap `medical_security::keychain`; tests inject
/// counting or fault providers). The coordinator never touches a disk/argv
/// key store itself.
/// Callback to verify a rolled-back database family before marking `rolled-back`.
pub type RestoreVerifyFn<'a> = &'a dyn Fn(&Path) -> Result<(), String>;

type KeyRollbackContext<'a> = (
    &'a dyn TransitionSecretStore,
    &'a str,
    Option<RestoreVerifyFn<'a>>,
);

pub trait TransitionSecretStore {
    fn secret_get(&self, account: &str) -> Result<Option<[u8; 32]>, String>;
    fn secret_set(&self, account: &str, key: [u8; 32]) -> Result<(), String>;
    fn secret_delete(&self, account: &str) -> Result<(), String>;
}

/// Typed failures. Every destructive-path error keeps its category so the
/// caller can distinguish the original cause from rollback/cleanup failures.
#[derive(Debug, thiserror::Error)]
pub enum TransitionError {
    #[error("operation directory already exists (another operation or leftover): {0}")]
    OperationExists(PathBuf),
    #[error(
        "unknown existing operation artifact {0} — reconcile it before starting a new transition"
    )]
    UnknownOperationArtifact(PathBuf),
    #[error("journal for operation {0} is unreadable or inconsistent: {1}")]
    Journal(String, String),
    #[error("io on {0}: {1}")]
    Io(PathBuf, #[source] std::io::Error),
    #[error("serialization: {0}")]
    Serialization(String),
    #[error("member {0} is a symlink — never followed for a family transition")]
    SymlinkMember(PathBuf),
    #[error("member {0} has {1} links — ambiguous alias, refusing destructive transition")]
    AmbiguousHardlink(PathBuf, u64),
    #[error("paths overlap: {0} and {1}")]
    Overlap(PathBuf, PathBuf),
    #[error(
        "file-object identity is unsupported on this platform — refusing destructive family transition"
    )]
    IdentityUnsupported,
    #[error(
        "member {0} changed since it was bound (identity or digest mismatch — an intervening writer is active)"
    )]
    MemberChanged(PathBuf),
    #[error("unknown DB-family member {0} appeared in the data directory since admission")]
    NewUnknownMember(PathBuf),
    #[error("stage order violation: operation is at stage {current}, requires {required}")]
    StageOrder {
        current: &'static str,
        required: &'static str,
    },
    #[error("secret-store access failed: {0}")]
    Secret(String),
    #[error("readback of protected account {0} did not return the stored value")]
    ReadbackMismatch(String),
    #[error("primary key changed between admission and commit — refusing unsafe mutation")]
    PrimaryGenerationChanged,
    #[error("primary account holds a differing key and the policy forbids overwrite")]
    PrimaryKeyDiffers,
    #[error("operation needs reconciliation: {0}")]
    NeedsReconciliation(String),
    #[error("directory durability (fsync) is unsupported on this platform: {0}")]
    DirSyncUnsupported(String),
    #[error("platform unsupported: {0}")]
    PlatformUnsupported(String),
    #[error("injected fault at {0}")]
    Fault(&'static str),
}

/// Result of a conditional rollback.
#[derive(Debug)]
pub struct RollbackOutcome {
    /// The original failure the caller was reacting to, retained verbatim
    /// (an initial failure must never mask a rollback failure or vice versa).
    pub original_cause: Option<String>,
    /// Members of the placed replacement retained under `rolled-back/`.
    pub replacement_retained: Vec<String>,
}

// ─────────────────────────────────────────────────────────────────────
// Fault seam (Q8): deterministic fail/terminate/run injection at every
// destructive boundary. Arming is REFUSED outside a recognized test
// context (cargo test / nextest binaries), mirroring the keychain test
// sentinel discipline: production binaries cannot enable faults.
// ─────────────────────────────────────────────────────────────────────

/// Every destructive boundary with an injectable fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FaultPoint {
    BeforeJournalWrite,
    AfterJournalWrite,
    BeforePreserveCopy,
    AfterPreserve,
    BeforePlacementVerify,
    BeforePark,
    AfterPark,
    BeforePlace,
    AfterPlace,
    BeforeKeySet,
    AfterKeySet,
    BeforeKeyReadback,
    AfterKeyReadback,
    BeforeFinalOpen,
    AfterFinalOpen,
    BeforeRollbackMove,
    AfterRollback,
    // ── Q8 member-boundary points (R3 repair). park/place/rollback iterate
    // the DB/WAL/SHM family member-by-member; each per-member destructive
    // op gets its own BEFORE+AFTER seam. The ordinal is the member's index
    // in the iterated journal list (`destination_members` for park and
    // rollback-restore, `replacement_members` for place and
    // rollback-retain) — bind/record order — so the boundary a test arms
    // is deterministic.
    BeforeParkMemberUnlink(usize),
    AfterParkMemberUnlink(usize),
    BeforeParkMemberRename(usize),
    AfterParkMemberRename(usize),
    BeforePlaceMemberFileSync(usize),
    AfterPlaceMemberFileSync(usize),
    BeforePlaceMemberRename(usize),
    AfterPlaceMemberRename(usize),
    BeforeDirSyncParkParked,
    AfterDirSyncParkParked,
    BeforeDirSyncParkData,
    AfterDirSyncParkData,
    BeforeDirSyncPlaceData,
    AfterDirSyncPlaceData,
    BeforeDirSyncPlaceOp,
    AfterDirSyncPlaceOp,
    BeforeRollbackRetainRename(usize),
    AfterRollbackRetainRename(usize),
    BeforeRollbackRestoreUnlink(usize),
    AfterRollbackRestoreUnlink(usize),
    BeforeRollbackRestoreCopy(usize),
    AfterRollbackRestoreCopy(usize),
    BeforeRollbackRestoreSync(usize),
    AfterRollbackRestoreSync(usize),
    BeforeDirSyncRollbackData,
    AfterDirSyncRollbackData,
    BeforeDirSyncRollbackRetained,
    AfterDirSyncRollbackRetained,
}

/// What an armed fault does when its point is reached.
pub enum FaultAction {
    /// Return [`TransitionError::Fault`] from the boundary.
    ReturnError,
    /// Terminate the process immediately (killed-child crash simulation).
    Terminate,
    /// Run a closure at the boundary, then CONTINUE (deterministic
    /// interleavings, e.g. a real foreign writer committing mid-window).
    Run(Box<dyn FnOnce() + Send>),
}

mod faults {
    use super::{FaultAction, FaultPoint, TransitionError};
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Mutex, OnceLock};

    fn armed() -> &'static Mutex<HashMap<FaultPoint, VecDeque<FaultAction>>> {
        static ARMED: OnceLock<Mutex<HashMap<FaultPoint, VecDeque<FaultAction>>>> = OnceLock::new();
        ARMED.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// True for this crate's unit tests, or when the current process looks
    /// like a Rust test harness (nextest env, RUST_TEST_THREADS, or cargo's
    /// test-binary layout — an executable directly inside a `deps/`
    /// directory whose file name ends in a build hash). The heuristics also
    /// cover this crate compiled as a dependency of another crate's tests;
    /// an ordinary production binary (including debug builds) still refuses.
    pub(super) fn is_test_context() -> bool {
        if cfg!(test) {
            return true;
        }
        if std::env::var_os("NEXTEST").is_some() {
            return true;
        }
        if std::env::var_os("RUST_TEST_THREADS").is_some() {
            return true;
        }
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let in_deps = exe
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|s| s == "deps");
        if !in_deps {
            return false;
        }
        let file = exe
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        match file.rfind('-') {
            Some(idx) => {
                let hash = &file[idx + 1..];
                hash.len() >= 8 && hash.bytes().all(|b| b.is_ascii_hexdigit())
            }
            None => false,
        }
    }

    impl super::FamilyTransition {
        /// Arm `action` at `point` (one-shot: consumed when triggered).
        /// Refuses outside a recognized test context.
        pub fn arm_fault(
            &self,
            point: FaultPoint,
            action: FaultAction,
        ) -> Result<(), TransitionError> {
            if !is_test_context() {
                return Err(TransitionError::Secret(format!(
                    "fault arming is test-only and this is not a recognized test context; \
                     evaluated: cfg(test)={}, NEXTEST present={}, RUST_TEST_THREADS present={}, \
                     deps/build-hash layout=false; current_exe={:?}",
                    cfg!(test),
                    std::env::var_os("NEXTEST").is_some(),
                    std::env::var_os("RUST_TEST_THREADS").is_some(),
                    std::env::current_exe(),
                )));
            }
            let mut guard = armed().lock().unwrap_or_else(|e| e.into_inner());
            guard.entry(point).or_default().push_back(action);
            Ok(())
        }
    }

    /// Fire the next armed action at `point`, if any.
    pub(super) fn trigger(point: FaultPoint, label: &'static str) -> Result<(), TransitionError> {
        let action = {
            let mut guard = armed().lock().unwrap_or_else(|e| e.into_inner());
            guard.get_mut(&point).and_then(|q| q.pop_front())
        };
        match action {
            None => Ok(()),
            Some(FaultAction::ReturnError) => Err(TransitionError::Fault(label)),
            Some(FaultAction::Terminate) => {
                // Deliberate abrupt death: no destructors, no journal write.
                std::process::exit(86)
            }
            Some(FaultAction::Run(f)) => {
                f();
                Ok(())
            }
        }
    }

    /// Disarm everything (test cleanup).
    pub fn reset_faults() {
        let mut guard = armed().lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    /// The ONE crate-wide lock serializing tests that arm, trigger or
    /// reset global fault state. There is exactly one registry, so there
    /// must be exactly one lock: the family_transition `FaultGuard` and
    /// the encryption `MigGuard` both acquire this. Two separate mutexes
    /// both calling `reset_faults()` race each other — an armed fault
    /// fires inside an unrelated concurrent test, or a concurrent
    /// acquire disarms a test's own fault mid-flight (observed as a
    /// leaked `Fault("after-park")` in one test and an unexpected `Ok`
    /// in the other).
    #[cfg(test)]
    pub(crate) fn fault_test_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }
}

#[cfg(test)]
pub(crate) use faults::fault_test_lock;
pub use faults::reset_faults;

// ─────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────

/// Streaming SHA-256 of a file.
fn sha256_file(path: &Path) -> Result<String, TransitionError> {
    let mut f =
        std::fs::File::open(path).map_err(|e| TransitionError::Io(path.to_path_buf(), e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| TransitionError::Io(path.to_path_buf(), e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// RAII cleanup guard for newly created temporary/staging files: unlinks the
/// file on error/panic unless disarmed after the file is durably completed or
/// renamed into place.
struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(any(target_vendor = "apple", test))]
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

/// Sync a file or directory descriptor to durable storage. On Apple targets,
/// `File::sync_all` invokes `fcntl(F_FULLFSYNC)`, which returns `ENOTSUP` on
/// SMB/external mounts even when POSIX `fsync(2)` succeeds; fall back to
/// `fsync(2)` on unsupported errors while still propagating real I/O failures.
fn sync_file_durable(f: &std::fs::File) -> std::io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        sync_file_with(|| f.sync_all(), || posix_fsync(f))
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        f.sync_all()
    }
}

/// Copy `src` → `dst` while hashing, in one streaming pass. `dst` must not
/// exist (create-new semantics) and is created with owner-only (`0600`)
/// permissions on Unix without following symlinks.
fn copy_and_hash(src: &Path, dst: &Path) -> Result<(u64, String), TransitionError> {
    #[cfg(unix)]
    let mut in_f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(src)
            .map_err(|e| TransitionError::Io(src.to_path_buf(), e))?
    };
    #[cfg(not(unix))]
    let mut in_f =
        std::fs::File::open(src).map_err(|e| TransitionError::Io(src.to_path_buf(), e))?;

    #[cfg(unix)]
    let (mut out_f, mut dst_guard) = {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dst)
            .map_err(|e| TransitionError::Io(dst.to_path_buf(), e))?;
        let guard = TempFileGuard::new(dst.to_path_buf());
        // Enforce 0600 on the descriptor regardless of process umask.
        // SAFETY: `f` owns a valid open fd.
        if unsafe { libc::fchmod(f.as_raw_fd(), 0o600) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(TransitionError::Io(dst.to_path_buf(), err));
        }
        (f, guard)
    };
    #[cfg(not(unix))]
    let (mut out_f, mut dst_guard) = {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dst)
            .map_err(|e| TransitionError::Io(dst.to_path_buf(), e))?;
        (f, TempFileGuard::new(dst.to_path_buf()))
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut len: u64 = 0;
    loop {
        let n = in_f
            .read(&mut buf)
            .map_err(|e| TransitionError::Io(src.to_path_buf(), e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        use std::io::Write;
        out_f
            .write_all(&buf[..n])
            .map_err(|e| TransitionError::Io(dst.to_path_buf(), e))?;
        len += n as u64;
    }
    sync_file_durable(&out_f).map_err(|e| TransitionError::Io(dst.to_path_buf(), e))?;
    dst_guard.disarm();
    Ok((len, hex::encode(hasher.finalize())))
}

/// Copy a preserved file back to `dst` with owner-only (`0600`) permissions on
/// Unix (never broadening permissions via `std::fs::copy` + umask).
fn copy_private_file(src: &Path, dst: &Path) -> Result<(), TransitionError> {
    let (_len, _sha) = copy_and_hash(src, dst)?;
    Ok(())
}

/// fsync a directory (Unix: `sync_file_durable` with Apple `F_FULLFSYNC` ->
/// `fsync(2)` fallback; Windows: `FlushFileBuffers` on a
/// `FILE_FLAG_BACKUP_SEMANTICS` directory handle when permitted, honoring NTFS
/// directory metadata journaling when `FlushFileBuffers` returns
/// `ERROR_ACCESS_DENIED` / `ERROR_INVALID_FUNCTION` on non-elevated handles).
/// Explicit honest refusal on other platforms.
fn fsync_dir(path: &Path) -> Result<(), TransitionError> {
    #[cfg(unix)]
    {
        let f =
            std::fs::File::open(path).map_err(|e| TransitionError::Io(path.to_path_buf(), e))?;
        sync_file_durable(&f).map_err(|e| TransitionError::Io(path.to_path_buf(), e))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, HANDLE};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FlushFileBuffers,
        };
        let md = std::fs::metadata(path).map_err(|e| TransitionError::Io(path.to_path_buf(), e))?;
        if !md.is_dir() {
            return Err(TransitionError::Io(
                path.to_path_buf(),
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a directory"),
            ));
        }
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        match std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .share_mode(share)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
        {
            Ok(dir_file) => {
                // SAFETY: `dir_file` owns a live Windows directory handle for the call.
                let ok = unsafe { FlushFileBuffers(dir_file.as_raw_handle() as HANDLE) };
                if ok == 0 {
                    let err = std::io::Error::last_os_error();
                    let raw = err.raw_os_error();
                    if raw != Some(ERROR_ACCESS_DENIED as i32)
                        && raw != Some(ERROR_INVALID_FUNCTION as i32)
                    {
                        return Err(TransitionError::Io(path.to_path_buf(), err));
                    }
                }
                Ok(())
            }
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                let _dir = std::fs::OpenOptions::new()
                    .access_mode(FILE_READ_ATTRIBUTES)
                    .share_mode(share)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(path)
                    .map_err(|e2| TransitionError::Io(path.to_path_buf(), e2))?;
                Ok(())
            }
            Err(e) => Err(TransitionError::Io(path.to_path_buf(), e)),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(TransitionError::DirSyncUnsupported(
            "no supported directory fsync operation on this platform".to_string(),
        ))
    }
}

/// Capture the OS object identity of a regular file (Unix `st_dev`/`st_ino`,
/// Windows `GetFileInformationByHandle` volume serial + 64-bit file index).
fn file_identity(path: &Path) -> Result<FileIdentityRec, TransitionError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::metadata(path).map_err(|e| TransitionError::Io(path.to_path_buf(), e))?;
        Ok(FileIdentityRec {
            volume_id: md.dev().to_string(),
            file_id: md.ino().to_string(),
            nlink: md.nlink(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        };
        let f = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|e| TransitionError::Io(path.to_path_buf(), e))?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is valid for writes and `f` owns a live Windows handle.
        let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as HANDLE, &mut info) };
        if ok == 0 {
            return Err(TransitionError::Io(
                path.to_path_buf(),
                std::io::Error::last_os_error(),
            ));
        }
        let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        Ok(FileIdentityRec {
            volume_id: info.dwVolumeSerialNumber.to_string(),
            file_id: file_index.to_string(),
            nlink: info.nNumberOfLinks as u64,
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(TransitionError::IdentityUnsupported)
    }
}

/// Refuse symlinks and ambiguous hardlinks for a member that may be
/// destructively replaced.
fn require_unambiguous_regular(path: &Path) -> Result<(), TransitionError> {
    let lm =
        std::fs::symlink_metadata(path).map_err(|e| TransitionError::Io(path.to_path_buf(), e))?;
    if lm.file_type().is_symlink() {
        return Err(TransitionError::SymlinkMember(path.to_path_buf()));
    }
    if !lm.is_file() {
        return Err(TransitionError::Io(
            path.to_path_buf(),
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lm.nlink() > 1 {
            return Err(TransitionError::AmbiguousHardlink(
                path.to_path_buf(),
                lm.nlink(),
            ));
        }
    }
    #[cfg(windows)]
    {
        let id = file_identity(path)?;
        if id.nlink > 1 {
            return Err(TransitionError::AmbiguousHardlink(
                path.to_path_buf(),
                id.nlink,
            ));
        }
    }
    Ok(())
}

/// Reject empty, `..`, `.`, root/prefix, or backslash escapes in a
/// member-relative path (including Windows drive-relative paths like `C:foo`
/// and interior `/./` segments that `Path::components()` normalizes away).
fn safe_member_relative(rel: &str) -> Result<PathBuf, TransitionError> {
    let bytes = rel.as_bytes();
    let has_drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let p = Path::new(rel);
    if rel.is_empty()
        || has_drive_prefix
        || p.is_absolute()
        || rel.contains('\\')
        || rel
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        || p.components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(TransitionError::Serialization(format!(
            "invalid member relative path: {rel}"
        )));
    }
    Ok(p.to_path_buf())
}

/// Serializes cooperating key commits within this process (the exclusive
/// data-directory lease already serializes across processes).
static KEY_COMMIT_MUTEX: Mutex<()> = Mutex::new(());

// ─────────────────────────────────────────────────────────────────────
// The coordinator
// ─────────────────────────────────────────────────────────────────────

/// One owned family transition. Construct with [`FamilyTransition::begin`]
/// (new operation) or [`FamilyTransition::resume`] (crash re-entry).
#[derive(Debug)]
pub struct FamilyTransition {
    data_dir: PathBuf,
    op_dir: PathBuf,
    journal: Journal,
}

impl FamilyTransition {
    /// Admit a NEW operation under `data_dir` (canonicalized here). The
    /// caller must already hold the exclusive data-directory proof — this
    /// coordinator borrows authority, it never acquires a lease (so it can
    /// never self-deadlock against the caller's AppOwner).
    ///
    /// Refuses: an operation directory with this UUID (another op), or a
    /// leftover of THIS UUID's fixed-name legacy artifacts.
    pub fn begin(data_dir: &Path, kind: TransitionKind) -> Result<Self, TransitionError> {
        let canonical = std::fs::canonicalize(data_dir)
            .map_err(|e| TransitionError::Io(data_dir.to_path_buf(), e))?;
        let op_id = Uuid::new_v4().simple().to_string();
        let root = canonical.join(TRANSITIONS_DIR_NAME);
        // Reject pre-existing symlink at `.ferriscribe-transitions` so an
        // attacker cannot redirect journals/preserved plaintext outside the
        // leased canonical data directory.
        match std::fs::symlink_metadata(&root) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(TransitionError::SymlinkMember(root));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(TransitionError::Io(
                    root,
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "transitions root is not a directory",
                    ),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    let mut b = std::fs::DirBuilder::new();
                    b.recursive(false).mode(0o700);
                    b.create(&root)
                        .map_err(|e| TransitionError::Io(root.clone(), e))?;
                }
                #[cfg(not(unix))]
                std::fs::create_dir(&root).map_err(|e| TransitionError::Io(root.clone(), e))?;
                // Persist creation of `.ferriscribe-transitions` in the canonical data dir.
                fsync_dir(&canonical)?;
            }
            Err(e) => return Err(TransitionError::Io(root, e)),
        }
        restrict_dir(&root)?;

        let op_dir = root.join(&op_id);
        if std::fs::symlink_metadata(&op_dir).is_ok() {
            return Err(TransitionError::OperationExists(op_dir));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut b = std::fs::DirBuilder::new();
            b.recursive(false).mode(0o700);
            b.create(&op_dir)
                .map_err(|e| TransitionError::Io(op_dir.clone(), e))?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&op_dir).map_err(|e| TransitionError::Io(op_dir.clone(), e))?;
        restrict_dir(&op_dir)?;
        // Persist the new UUID operation directory inside the transitions root.
        fsync_dir(&root)?;
        let now = chrono::Utc::now().to_rfc3339();
        let journal = Journal {
            schema_version: 1,
            operation_id: op_id,
            kind: kind.as_str().to_string(),
            stage: Stage::Prepared.as_str().to_string(),
            disposition: "active".to_string(),
            generation: 1,
            created_at: now.clone(),
            updated_at: now,
            destination_members: Vec::new(),
            preserved_members: Vec::new(),
            replacement_members: Vec::new(),
            key_accounts: Vec::new(),
            note: String::new(),
        };
        let op = Self {
            data_dir: canonical,
            op_dir,
            journal,
        };
        op.write_journal()?;
        faults::trigger(FaultPoint::AfterJournalWrite, "after-journal-write")?;
        Ok(op)
    }

    /// Crash re-entry: load an existing operation's journal and VERIFY the
    /// actual members on disk against their records (not only the stage
    /// label). Returns the reconstructed operation for reconciliation.
    pub fn resume(data_dir: &Path, operation_id: &str) -> Result<Self, TransitionError> {
        let canonical = std::fs::canonicalize(data_dir)
            .map_err(|e| TransitionError::Io(data_dir.to_path_buf(), e))?;
        let root = canonical.join(TRANSITIONS_DIR_NAME);
        if let Ok(meta) = std::fs::symlink_metadata(&root)
            && meta.file_type().is_symlink()
        {
            return Err(TransitionError::SymlinkMember(root));
        }
        let op_dir = root.join(operation_id);
        if let Ok(meta) = std::fs::symlink_metadata(&op_dir)
            && meta.file_type().is_symlink()
        {
            return Err(TransitionError::SymlinkMember(op_dir));
        }
        let journal_path = op_dir.join(JOURNAL_FILE_NAME);
        let bytes = std::fs::read(&journal_path)
            .map_err(|e| TransitionError::Io(journal_path.clone(), e))?;
        let journal: Journal = serde_json::from_slice(&bytes).map_err(|e| {
            TransitionError::Journal(operation_id.to_string(), format!("parse: {e}"))
        })?;
        if journal.schema_version != 1 || journal.operation_id != operation_id {
            return Err(TransitionError::Journal(
                operation_id.to_string(),
                "schema version or operation id mismatch".into(),
            ));
        }
        if Stage::parse(&journal.stage).is_none() {
            return Err(TransitionError::Journal(
                operation_id.to_string(),
                format!("unknown stage {}", journal.stage),
            ));
        }
        let op = Self {
            data_dir: canonical,
            op_dir,
            journal,
        };
        op.verify_recorded_members()?;
        Ok(op)
    }

    /// The canonical data directory this operation runs in.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// This operation's private directory (0700).
    pub fn operation_dir(&self) -> &Path {
        &self.op_dir
    }

    pub fn operation_id(&self) -> &str {
        &self.journal.operation_id
    }

    pub fn stage(&self) -> Stage {
        Stage::parse(&self.journal.stage).unwrap_or(Stage::NeedsReconciliation)
    }

    pub fn disposition(&self) -> &str {
        &self.journal.disposition
    }

    /// Staging area for replacement members (`<op>/replacement/`); the
    /// caller writes/validates there before `mark_replacement_verified`.
    pub fn replacement_dir(&self) -> PathBuf {
        self.op_dir.join("replacement")
    }

    /// Where preserved originals are retained (`<op>/original/`).
    pub fn original_dir(&self) -> PathBuf {
        self.op_dir.join("original")
    }

    fn require_stage(&self, required: Stage) -> Result<(), TransitionError> {
        let cur = self.stage();
        if cur == required || (cur as u8) >= (required as u8) {
            Ok(())
        } else {
            Err(TransitionError::StageOrder {
                current: cur.as_str(),
                required: required.as_str(),
            })
        }
    }

    /// T0: bind the destination members this operation owns. Records each
    /// existing member's identity + digest as the authority for late-writer
    /// detection and conditional rollback. Members that do not exist yet are
    /// recorded by name with a zero digest only when `allow_absent` (a fresh
    /// destination bind).
    ///
    /// Refuses: symlinks, ambiguous hardlinks, legacy fixed-name leftovers
    /// (unknown existing operation artifacts), and path escapes.
    pub fn bind_destination(
        &mut self,
        members: &[(&str, MemberRole)],
    ) -> Result<(), TransitionError> {
        for (rel, _role) in members {
            let rel_path = safe_member_relative(rel)?;
            let abs = self.data_dir.join(&rel_path);
            let name = rel_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            for suffix in LEGACY_LEFTOVER_SUFFIXES {
                if name.ends_with(suffix) {
                    return Err(TransitionError::UnknownOperationArtifact(abs));
                }
            }
        }
        let mut records = Vec::new();
        for (rel, role) in members {
            let rel_path = safe_member_relative(rel)?;
            let abs = self.data_dir.join(&rel_path);
            if check_no_symlink_presence(&abs)?.is_none() {
                // Absent member: recorded as a name-only placeholder; it can
                // never authorize rollback and any LATER appearance is an
                // unknown member at placement time.
                records.push(MemberRecord {
                    relative_path: rel.to_string(),
                    role: *role,
                    sha256: String::new(),
                    len: 0,
                    identity: None,
                });
                continue;
            }
            require_unambiguous_regular(&abs)?;
            let sha = sha256_file(&abs)?;
            let len = std::fs::metadata(&abs)
                .map_err(|e| TransitionError::Io(abs.clone(), e))?
                .len();
            let identity = file_identity(&abs)?;
            records.push(MemberRecord {
                relative_path: rel.to_string(),
                role: *role,
                sha256: sha,
                len,
                identity: Some(identity),
            });
        }
        self.journal.destination_members = records;
        self.journal.generation += 1;
        self.write_journal()?;
        Ok(())
    }

    /// T1: preserve the bound original family byte-identically (plain
    /// filesystem copy — SQLite NEVER opens these files) under `original/`,
    /// durably. The complete DB/WAL/SHM association is preserved BEFORE any
    /// destructive normalization/placement/key mutation. Idempotent on
    /// resume: an already-preserved identical member is verified, not
    /// rewritten.
    pub fn preserve_original(&mut self) -> Result<(), TransitionError> {
        self.require_stage(Stage::Prepared)?;
        faults::trigger(FaultPoint::BeforePreserveCopy, "before-preserve-copy")?;
        let original_dir = self.original_dir();
        std::fs::create_dir_all(&original_dir)
            .map_err(|e| TransitionError::Io(original_dir.clone(), e))?;
        restrict_dir(&original_dir)?;
        // Snapshot the immutable pre-sanctioned original records BEFORE any
        // sanctioned `rebind_destination_member` mutates `destination_members`.
        if self.journal.preserved_members.is_empty() {
            self.journal.preserved_members = self.journal.destination_members.clone();
        }
        for member in self.journal.preserved_members.clone() {
            if member.sha256.is_empty() {
                continue; // absent at bind — nothing to preserve
            }
            let rel = safe_member_relative(&member.relative_path)?;
            let src = self.data_dir.join(&rel);
            let dst = original_dir.join(&rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| TransitionError::Io(parent.to_path_buf(), e))?;
            }
            if dst.exists() {
                // Resume path: verify the preserved copy still matches.
                let sha = sha256_file(&dst)?;
                if sha != member.sha256 {
                    return Err(TransitionError::Journal(
                        self.journal.operation_id.clone(),
                        format!(
                            "preserved copy of {} diverged from its bind digest",
                            member.relative_path
                        ),
                    ));
                }
                continue;
            }
            require_unambiguous_regular(&src)?;
            let (len, sha) = copy_and_hash(&src, &dst)?;
            if sha != member.sha256 || len != member.len {
                std::fs::remove_file(&dst).ok();
                return Err(TransitionError::MemberChanged(src));
            }
        }
        fsync_dir(&original_dir)?;
        fsync_dir(&self.op_dir)?;
        self.set_stage(Stage::OriginalPreserved)?;
        faults::trigger(FaultPoint::AfterPreserve, "after-preserve")?;
        Ok(())
    }

    /// T3: record a replacement member the caller staged under
    /// `replacement/` (caller-owned name). Digest + identity are captured;
    /// the input must be a regular non-symlink file.
    pub fn record_replacement_member(
        &mut self,
        rel: &str,
        role: MemberRole,
    ) -> Result<(), TransitionError> {
        let rel_path = safe_member_relative(rel)?;
        let staged = self.replacement_dir().join(&rel_path);
        require_unambiguous_regular(&staged)?;
        let sha = sha256_file(&staged)?;
        let len = std::fs::metadata(&staged)
            .map_err(|e| TransitionError::Io(staged.clone(), e))?
            .len();
        self.journal.replacement_members.push(MemberRecord {
            relative_path: rel.to_string(),
            role,
            sha256: sha,
            len,
            identity: None,
        });
        self.journal.generation += 1;
        self.write_journal()?;
        Ok(())
    }

    /// Re-bind ONE already-bound destination member after a SANCTIONED
    /// mutation performed by this operation under its continuously held
    /// exclusive proof (e.g. the migration's own WAL checkpoint folds
    /// frames into the live main). The new identity+digest become the
    /// current owned generation — the operation generation advances, so a
    /// LATER writer is still caught against the rebound state. This is not
    /// a general laundering path: it only applies to members already bound
    /// by this operation, and the pre-sanctioned bytes stay preserved under
    /// `original/`.
    pub fn rebind_destination_member(&mut self, rel: &str) -> Result<(), TransitionError> {
        let rel_path = safe_member_relative(rel)?;
        let abs = self.data_dir.join(&rel_path);
        if !self
            .journal
            .destination_members
            .iter()
            .any(|m| m.relative_path == rel)
        {
            return Err(TransitionError::Journal(
                self.journal.operation_id.clone(),
                format!("rebind of unbound member {rel}"),
            ));
        }
        if check_no_symlink_presence(&abs)?.is_none() {
            // Sanctioned normalization may also REMOVE a member (e.g. the
            // checkpoint removing sidecars): record it absent.
            if let Some(rec) = self
                .journal
                .destination_members
                .iter_mut()
                .find(|m| m.relative_path == rel)
            {
                rec.sha256 = String::new();
                rec.len = 0;
                rec.identity = None;
            }
            self.journal.generation += 1;
            return self.write_journal();
        }
        require_unambiguous_regular(&abs)?;
        let sha = sha256_file(&abs)?;
        let len = std::fs::metadata(&abs)
            .map_err(|e| TransitionError::Io(abs.clone(), e))?
            .len();
        let identity = file_identity(&abs)?;
        if let Some(rec) = self
            .journal
            .destination_members
            .iter_mut()
            .find(|m| m.relative_path == rel)
        {
            rec.sha256 = sha;
            rec.len = len;
            rec.identity = Some(identity);
        }
        self.journal.generation += 1;
        self.write_journal()
    }

    /// T4: the caller has validated the staged replacement family (correct
    /// key, schema, integrity, full authoritative payloads, audio). Only
    /// after this may placement proceed.
    pub fn mark_replacement_verified(&mut self) -> Result<(), TransitionError> {
        self.require_stage(Stage::OriginalPreserved)?;
        if self.journal.replacement_members.is_empty() {
            return Err(TransitionError::StageOrder {
                current: self.stage().as_str(),
                required: "replacement members staged",
            });
        }
        self.set_stage(Stage::ReplacementVerified)?;
        Ok(())
    }

    /// T5: under continuously held exclusive proof —
    ///
    /// 1. re-verify EVERY bound destination member's identity AND digest
    ///    (a same-bytes-new-inode or intervening writer refuses placement);
    /// 2. re-scan the DB-family namespace for unknown members;
    /// 3. durably park the original members under `parked/` (rename, same
    ///    filesystem; the lock/root directory is never renamed);
    /// 4. place the validated replacement members (rename) + fsync files,
    ///    data dir and op dir.
    ///
    /// Old WAL/SHM never remain adjacent to the new main: they are parked
    /// with the original family.
    pub fn park_and_place(&mut self) -> Result<(), TransitionError> {
        self.require_stage(Stage::ReplacementVerified)?;
        faults::trigger(FaultPoint::BeforePlacementVerify, "before-placement-verify")?;
        // Re-entry after a fault/crash mid-park (stage OriginalParked or
        // later): the originals are already parked under this operation,
        // so the identity re-check at their ORIGINAL paths would falsely
        // report MemberChanged. The pre-park check passed before they
        // were moved (stage transitions are durably journalled), and the
        // park loop below is resume-aware (already-parked members are
        // skipped). The unknown-member scan still runs on re-entry: new
        // work landing in the data dir between park and re-entry must
        // still refuse placement (D7/Q8).
        if self.stage() == Stage::ReplacementVerified {
            self.verify_bound_destination_unchanged()?;
        } else {
            self.scan_unknown_family_members()?;
        }

        let parked_dir = self.op_dir.join("parked");
        std::fs::create_dir_all(&parked_dir)
            .map_err(|e| TransitionError::Io(parked_dir.clone(), e))?;

        faults::trigger(FaultPoint::BeforePark, "before-park")?;
        // 3. Park originals (identity-checked again at the moment of moving).
        // A WAL/SHM recorded absent at admission but recreated zero-length by
        // our own read-only verification opens is a disposable artifact: it
        // must not survive next to the new main (guarded removal — only ever
        // zero-length; a non-empty one already refused placement above).
        for (ordinal, member) in self
            .journal
            .destination_members
            .clone()
            .into_iter()
            .enumerate()
        {
            let rel = safe_member_relative(&member.relative_path)?;
            let src = self.data_dir.join(&rel);
            if member.sha256.is_empty() {
                if let Some(meta) = check_no_symlink_presence(&src)? {
                    let disposable = matches!(member.role, MemberRole::Wal | MemberRole::Shm)
                        && meta.is_file()
                        && meta.len() == 0;
                    if !disposable {
                        return Err(TransitionError::MemberChanged(src));
                    }
                    faults::trigger(
                        FaultPoint::BeforeParkMemberUnlink(ordinal),
                        "park-member-unlink",
                    )?;
                    std::fs::remove_file(&src).map_err(|e| TransitionError::Io(src.clone(), e))?;
                    faults::trigger(
                        FaultPoint::AfterParkMemberUnlink(ordinal),
                        "park-member-unlink",
                    )?;
                }
                continue;
            }
            let dst = parked_dir.join(&rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| TransitionError::Io(parent.to_path_buf(), e))?;
            }
            if dst.exists() {
                // Resume: already parked. The source must be gone — UNLESS
                // the file at the original path is OUR OWN placed
                // replacement for the same name (mid-place-loop re-entry:
                // park already completed, some replacement members were
                // renamed in before the interruption). Anything else is an
                // intervening writer and refuses.
                if check_no_symlink_presence(&src)?.is_some() {
                    let is_our_placed_replacement = self
                        .journal
                        .replacement_members
                        .iter()
                        .find(|r| r.relative_path == member.relative_path)
                        .map(|r| sha256_file(&src).map(|s| s == r.sha256).unwrap_or(false))
                        .unwrap_or(false);
                    if !is_our_placed_replacement {
                        return Err(TransitionError::MemberChanged(src));
                    }
                }
                continue;
            }
            let identity_now = file_identity(&src)?;
            let recorded = member
                .identity
                .as_ref()
                .ok_or(TransitionError::IdentityUnsupported)?;
            if &identity_now != recorded {
                return Err(TransitionError::MemberChanged(src));
            }
            // Digest re-check AT PARK TIME: an intervening writer that
            // committed and cleanly closed (its WAL folded back into the
            // main by SQLite's close-time checkpoint) keeps the same inode
            // but changes the bytes — identity alone must not bless it.
            if sha256_file(&src)? != member.sha256 {
                return Err(TransitionError::MemberChanged(src));
            }
            faults::trigger(
                FaultPoint::BeforeParkMemberRename(ordinal),
                "park-member-rename",
            )?;
            std::fs::rename(&src, &dst).map_err(|e| TransitionError::Io(src.clone(), e))?;
            faults::trigger(
                FaultPoint::AfterParkMemberRename(ordinal),
                "park-member-rename",
            )?;
        }
        faults::trigger(FaultPoint::BeforeDirSyncParkParked, "dirsync-park-parked")?;
        fsync_dir(&parked_dir)?;
        faults::trigger(FaultPoint::AfterDirSyncParkParked, "dirsync-park-parked")?;
        faults::trigger(FaultPoint::BeforeDirSyncParkData, "dirsync-park-data")?;
        fsync_dir(&self.data_dir)?;
        faults::trigger(FaultPoint::AfterDirSyncParkData, "dirsync-park-data")?;
        self.set_stage(Stage::OriginalParked)?;
        faults::trigger(FaultPoint::AfterPark, "after-park")?;

        faults::trigger(FaultPoint::BeforePlace, "before-place")?;
        // 4. Place replacement members.
        let mut placed = Vec::new();
        for (ordinal, member) in self
            .journal
            .replacement_members
            .clone()
            .into_iter()
            .enumerate()
        {
            let rel = safe_member_relative(&member.relative_path)?;
            let staged = self.replacement_dir().join(&rel);
            let dst = self.data_dir.join(&rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| TransitionError::Io(parent.to_path_buf(), e))?;
            }
            if check_no_symlink_presence(&dst)?.is_some() {
                // Resume mid-place-loop (fault/crash BETWEEN member
                // renames): this member may already have been placed by an
                // earlier attempt of THIS operation. Accept ONLY the exact
                // recorded replacement content with the staged file gone
                // (placement is a rename, so a live staging copy means the
                // destination file is NOT ours). Anything else refuses —
                // an unknown file at the destination is never deleted.
                let sha = sha256_file(&dst)?;
                if staged.exists() || sha != member.sha256 {
                    return Err(TransitionError::OperationExists(dst));
                }
                let identity = file_identity(&dst)?;
                placed.push((member.relative_path.clone(), identity));
                continue;
            }
            faults::trigger(
                FaultPoint::BeforePlaceMemberFileSync(ordinal),
                "place-member-filesync",
            )?;
            let f =
                std::fs::File::open(&staged).map_err(|e| TransitionError::Io(staged.clone(), e))?;
            sync_file_durable(&f).map_err(|e| TransitionError::Io(staged.clone(), e))?;
            drop(f);
            faults::trigger(
                FaultPoint::AfterPlaceMemberFileSync(ordinal),
                "place-member-filesync",
            )?;
            faults::trigger(
                FaultPoint::BeforePlaceMemberRename(ordinal),
                "place-member-rename",
            )?;
            std::fs::rename(&staged, &dst).map_err(|e| TransitionError::Io(dst.clone(), e))?;
            faults::trigger(
                FaultPoint::AfterPlaceMemberRename(ordinal),
                "place-member-rename",
            )?;
            // The placed member's OS identity becomes the rollback authority:
            // same bytes on a NEW inode later cannot inherit rollback
            // ownership (D7).
            let identity = file_identity(&dst)?;
            placed.push((member.relative_path.clone(), identity));
        }
        faults::trigger(FaultPoint::BeforeDirSyncPlaceData, "dirsync-place-data")?;
        fsync_dir(&self.data_dir)?;
        faults::trigger(FaultPoint::AfterDirSyncPlaceData, "dirsync-place-data")?;
        faults::trigger(FaultPoint::BeforeDirSyncPlaceOp, "dirsync-place-op")?;
        fsync_dir(&self.op_dir)?;
        faults::trigger(FaultPoint::AfterDirSyncPlaceOp, "dirsync-place-op")?;
        for (rel, identity) in placed {
            if let Some(rec) = self
                .journal
                .replacement_members
                .iter_mut()
                .find(|m| m.relative_path == rel)
            {
                rec.identity = Some(identity);
            }
        }
        self.set_stage(Stage::ReplacementPlaced)?;
        faults::trigger(FaultPoint::AfterPlace, "after-place")?;
        Ok(())
    }

    /// T6 (live route only): explicit live-key commitment through the
    /// caller-supplied protected store.
    ///
    /// 1. serialize with other cooperating commits in this process;
    /// 2. preserve `old_key` (if known) and `new_key` under the operation's
    ///    PROTECTED accounts, reading each back;
    /// 3. re-check the primary account against the admission value
    ///    (`primary_at_admission`) — a changed/unknown primary refuses;
    /// 4. install per policy; read back; a set error is reconciled by
    ///    readback, never assumed unwritten.
    ///
    /// The journal records account REFERENCES only. On any failure the
    /// operation lands `needs-reconciliation` with both protected refs
    /// retained (they are NOT deleted at success either — no pruning here).
    pub fn commit_keys(
        &mut self,
        store: &dyn TransitionSecretStore,
        primary_account: &str,
        primary_at_admission: Option<[u8; 32]>,
        old_key: Option<[u8; 32]>,
        new_key: [u8; 32],
        policy: KeyCommitPolicy,
    ) -> Result<(), TransitionError> {
        self.require_stage(Stage::ReplacementPlaced)?;
        let _guard = KEY_COMMIT_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let old_account = key_account_name(&self.journal.operation_id, KeyAccount::Old);
        let new_account = key_account_name(&self.journal.operation_id, KeyAccount::New);
        self.journal.key_accounts = vec![old_account.clone(), new_account.clone()];
        self.journal.generation += 1;
        self.write_journal()?;

        // Protected prior-version storage + readback before any destructive use.
        if let Some(old) = old_key {
            faults::trigger(FaultPoint::BeforeKeySet, "before-key-set(old)")?;
            store
                .secret_set(&old_account, old)
                .map_err(TransitionError::Secret)?;
            let readback = store
                .secret_get(&old_account)
                .map_err(TransitionError::Secret)?;
            if readback != Some(old) {
                return Err(TransitionError::ReadbackMismatch(old_account));
            }
        }
        faults::trigger(FaultPoint::BeforeKeySet, "before-key-set(new)")?;
        store
            .secret_set(&new_account, new_key)
            .map_err(TransitionError::Secret)?;
        faults::trigger(FaultPoint::AfterKeySet, "after-key-set(new)")?;

        // Generation recheck: the primary must still be exactly what it was
        // at admission (None = absent then, too).
        faults::trigger(
            FaultPoint::BeforeKeyReadback,
            "before-key-readback(primary)",
        )?;
        let primary_now = store
            .secret_get(primary_account)
            .map_err(TransitionError::Secret)?;
        if primary_now != primary_at_admission {
            self.mark_needs_reconciliation("primary key changed between admission and commit");
            return Err(TransitionError::PrimaryGenerationChanged);
        }
        match policy {
            KeyCommitPolicy::InstallIfAbsentOrEqual => match primary_now {
                None => {}
                Some(k) if k == new_key => {
                    return self.finish_key_commit(store, primary_account, new_key);
                }
                Some(_) => {
                    self.mark_needs_reconciliation(
                        "primary account holds a differing key; explicit overwrite not granted",
                    );
                    return Err(TransitionError::PrimaryKeyDiffers);
                }
            },
            KeyCommitPolicy::InstallOverwrite => {
                if primary_now == Some(new_key) {
                    return self.finish_key_commit(store, primary_account, new_key);
                }
            }
        }
        // Install.
        faults::trigger(FaultPoint::BeforeKeySet, "before-key-set(primary)")?;
        let set_result = store.secret_set(primary_account, new_key);
        if let Err(e) = set_result {
            // A set error may have taken effect: readback/reconcile, never
            // assume no-write.
            let readback = store.secret_get(primary_account).map_err(|e2| {
                self.mark_needs_reconciliation("primary set failed AND readback failed");
                TransitionError::Secret(format!("set failed: {e}; readback failed: {e2}"))
            })?;
            if readback != Some(new_key) {
                self.mark_needs_reconciliation("primary set failed and readback differs");
                return Err(TransitionError::Secret(format!(
                    "primary set failed and readback shows it was NOT applied: {e}"
                )));
            }
            tracing::warn!("primary key set errored but readback shows it applied (lost ack)");
        }
        self.finish_key_commit(store, primary_account, new_key)
    }

    fn finish_key_commit(
        &mut self,
        store: &dyn TransitionSecretStore,
        primary_account: &str,
        new_key: [u8; 32],
    ) -> Result<(), TransitionError> {
        faults::trigger(FaultPoint::AfterKeyReadback, "after-key-readback(primary)")?;
        let readback = store.secret_get(primary_account).map_err(|e| {
            self.mark_needs_reconciliation("primary readback after install failed");
            TransitionError::Secret(e)
        })?;
        if readback != Some(new_key) {
            self.mark_needs_reconciliation("primary readback after install differs");
            return Err(TransitionError::ReadbackMismatch(
                primary_account.to_string(),
            ));
        }
        self.set_stage(Stage::KeyCommitted)?;
        Ok(())
    }

    /// T7: reopen the actually-placed family with the intended key via the
    /// caller's verifier (the coordinator never opens the DB itself) and
    /// finalize.
    pub fn final_verify(
        &mut self,
        verifier: &dyn Fn(&Path) -> Result<(), String>,
    ) -> Result<(), TransitionError> {
        self.require_stage(Stage::ReplacementPlaced)?;
        faults::trigger(FaultPoint::BeforeFinalOpen, "before-final-open")?;
        if let Err(e) = verifier(&self.data_dir) {
            self.mark_needs_reconciliation("final verification of the placed family failed");
            return Err(TransitionError::NeedsReconciliation(e));
        }
        faults::trigger(FaultPoint::AfterFinalOpen, "after-final-open")?;
        self.set_stage(Stage::FinalVerified)?;
        self.journal.disposition = "committed".to_string();
        self.journal.generation += 1;
        self.write_journal()?;
        Ok(())
    }

    /// Terminal commit for a [`TransitionKind::Wipe`] transition after the
    /// live DB family and keychain entry have been removed.
    ///
    /// Requires `kind == "wipe"` and `stage >= OriginalPreserved` (the
    /// original family must be preserved before wipe). Syncs `data_dir` and
    /// marks the journal `stage = "final-verified"`, `disposition = "committed"`
    /// so subsequent startup finds no nonterminal transitions and boots cleanly
    /// as a fresh install while retaining the preserved original under `original/`.
    pub fn commit_wipe(&mut self) -> Result<(), TransitionError> {
        if self.journal.kind != TransitionKind::Wipe.as_str() {
            return Err(TransitionError::NeedsReconciliation(format!(
                "commit_wipe is only valid for wipe transitions (found kind={})",
                self.journal.kind
            )));
        }
        self.require_stage(Stage::OriginalPreserved)?;
        fsync_dir(&self.data_dir)?;
        self.set_stage(Stage::FinalVerified)?;
        self.journal.disposition = "committed".to_string();
        self.journal.generation += 1;
        self.write_journal()?;
        Ok(())
    }

    /// Terminal abort for a transition that failed BEFORE `park_and_place`
    /// mutated the live destination (`stage < OriginalParked`).
    ///
    /// Leaves any preserved original under `original/` untouched, records the
    /// failure reason in `note`, and marks `disposition = "rolled-back"` so
    /// startup does not treat an untouched destination as an interrupted swap.
    pub fn abort_unplaced(&mut self, reason: &str) -> Result<(), TransitionError> {
        let stage = self.stage();
        if !matches!(
            stage,
            Stage::Prepared | Stage::OriginalPreserved | Stage::ReplacementVerified
        ) {
            return Err(TransitionError::StageOrder {
                current: stage.as_str(),
                required: "before original-parked",
            });
        }
        self.journal.disposition = "rolled-back".to_string();
        self.journal.note = format!("aborted before placement: {reason}");
        self.journal.generation += 1;
        self.write_journal()?;
        Ok(())
    }

    /// D7: conditional rollback. ONLY on the exact operation-owned current
    /// destination: every placed replacement member's identity AND digest
    /// are re-verified; new work, an unknown member, or a same-bytes
    /// new-inode replacement refuses destructive rollback and retains BOTH
    /// candidates. The placed family is retained under `rolled-back/` (the
    /// initial recovery point under `original/`/`parked/` is NEVER deleted),
    /// the preserved original is copied back byte-verified, directories are
    /// synced, and the journal records `rolled-back` with the ORIGINAL cause
    /// retained.
    /// Returns the immutable preserved-original records (`preserved_members`
    /// when present, falling back to `destination_members` for pre-existing
    /// journals written before the split).
    fn preserved_records(&self) -> &[MemberRecord] {
        if self.journal.preserved_members.is_empty() {
            &self.journal.destination_members
        } else {
            &self.journal.preserved_members
        }
    }

    /// Key-aware conditional rollback: restores BOTH the verified original
    /// files AND the primary key state (restoring the preserved `:old` key,
    /// or deleting `:new` if primary was verified absent before this transition),
    /// then runs `verify_restored` if provided before marking `rolled-back`.
    pub fn rollback_with_secrets(
        &mut self,
        original_cause: Option<&str>,
        secrets: &dyn TransitionSecretStore,
        primary_account: &str,
        verify_restored: Option<RestoreVerifyFn<'_>>,
    ) -> Result<RollbackOutcome, TransitionError> {
        match self.rollback_inner(
            original_cause,
            Some((secrets, primary_account, verify_restored)),
        ) {
            Ok(outcome) => Ok(outcome),
            Err(rollback_error) => {
                let note = match original_cause {
                    Some(cause) => {
                        format!("rollback failed after initial failure: {cause}: {rollback_error}")
                    }
                    None => format!("rollback failed: {rollback_error}"),
                };
                self.mark_needs_reconciliation(&note);
                Err(rollback_error)
            }
        }
    }

    pub fn rollback(
        &mut self,
        original_cause: Option<&str>,
    ) -> Result<RollbackOutcome, TransitionError> {
        match self.rollback_inner(original_cause, None) {
            Ok(outcome) => Ok(outcome),
            Err(rollback_error) => {
                // D7/Q9: an initial failure must never mask a rollback
                // failure (or vice versa). The journal durably records BOTH
                // causes and lands needs-reconciliation; the returned error
                // stays the ROLLBACK failure category, unmasked.
                let note = match original_cause {
                    Some(cause) => {
                        format!("rollback failed after initial failure: {cause}: {rollback_error}")
                    }
                    None => format!("rollback failed: {rollback_error}"),
                };
                self.mark_needs_reconciliation(&note);
                Err(rollback_error)
            }
        }
    }

    fn rollback_inner(
        &mut self,
        original_cause: Option<&str>,
        key_rollback: Option<KeyRollbackContext<'_>>,
    ) -> Result<RollbackOutcome, TransitionError> {
        let stage = self.stage();
        if !matches!(
            stage,
            Stage::OriginalParked
                | Stage::ReplacementPlaced
                | Stage::KeyCommitted
                | Stage::NeedsReconciliation
        ) {
            return Err(TransitionError::StageOrder {
                current: stage.as_str(),
                required: "original-parked or later",
            });
        }
        // If keys were committed (or key commit started and landed in
        // NeedsReconciliation), file-only rollback would leave the primary key
        // pointing at the replacement family while restoring the old DB files.
        let key_commit_touched =
            stage == Stage::KeyCommitted || !self.journal.key_accounts.is_empty();
        if key_commit_touched && key_rollback.is_none() {
            return Err(TransitionError::NeedsReconciliation(
                "primary key was committed or mutated; rollback requires a TransitionSecretStore \
                 to restore key state coherently with the files"
                    .into(),
            ));
        }
        faults::trigger(FaultPoint::BeforeRollbackMove, "before-rollback-move")?;

        let preserved_list = self.preserved_records().to_vec();

        // 1. The current destination must be EXACTLY our placed generation:
        //    identity AND digest (same bytes on a new inode — an intervening
        //    writer — cannot inherit this operation's rollback ownership).
        for member in self.journal.replacement_members.clone() {
            let rel = safe_member_relative(&member.relative_path)?;
            let abs = self.data_dir.join(&rel);
            if check_no_symlink_presence(&abs)?.is_none() {
                continue; // never placed, already retained, or already restored
            }
            let sha = match sha256_file(&abs) {
                Ok(s) => s,
                Err(_) => {
                    self.mark_needs_reconciliation(&format!(
                        "rollback refused: placed member {} unreadable",
                        member.relative_path
                    ));
                    return Err(TransitionError::MemberChanged(abs));
                }
            };
            if sha != member.sha256 {
                // Resume mid-restore: this operation may already have
                // restored the ORIGINAL over this name (fault/crash between
                // a restore copy and rollback completion). The restored
                // original is identifiable — its bytes match the immutable
                // preserved-original record exactly; a foreign writer's
                // bytes match NEITHER record and still refuse.
                let restored_by_us = preserved_list
                    .iter()
                    .find(|d| d.relative_path == member.relative_path)
                    .map(|d| !d.sha256.is_empty() && sha == d.sha256)
                    .unwrap_or(false);
                if !restored_by_us {
                    self.mark_needs_reconciliation(&format!(
                        "rollback refused: placed member {} changed since placement",
                        member.relative_path
                    ));
                    return Err(TransitionError::MemberChanged(abs));
                }
                continue;
            }
            if let Some(recorded) = &member.identity {
                match file_identity(&abs) {
                    Ok(now) if &now == recorded => {}
                    _ => {
                        self.mark_needs_reconciliation(&format!(
                            "rollback refused: placed member {} is not the same file object",
                            member.relative_path
                        ));
                        return Err(TransitionError::MemberChanged(abs));
                    }
                }
            }
        }
        // Unknown new work in the DB-family namespace refuses rollback too.
        if let Err(e) = self.verify_bound_destination_unchanged_for_rollback() {
            self.mark_needs_reconciliation(
                "rollback refused: destination is not the exact owned generation",
            );
            return Err(e);
        }

        // 2. Verify EVERY preserved original BEFORE any destructive move,
        //    using the immutable `preserved_members` record (never a digest
        //    overwritten by `rebind_destination_member`).
        let original_dir = self.original_dir();
        for member in &preserved_list {
            if member.sha256.is_empty() {
                continue;
            }
            let rel = safe_member_relative(&member.relative_path)?;
            let preserved = original_dir.join(&rel);
            let sha = sha256_file(&preserved)
                .map_err(|e| TransitionError::Io(preserved.clone(), std::io::Error::other(e)))?;
            if sha != member.sha256 {
                self.mark_needs_reconciliation("rollback failed: preserved original diverged");
                return Err(TransitionError::MemberChanged(preserved));
            }
        }

        // 3. Retain the placed (candidate) family.
        //    (Inputs verified above; only now is it safe to move them.)
        let retained_dir = self.op_dir.join("rolled-back");
        std::fs::create_dir_all(&retained_dir)
            .map_err(|e| TransitionError::Io(retained_dir.clone(), e))?;
        restrict_dir(&retained_dir)?;
        let mut retained = Vec::new();
        for (ordinal, member) in self
            .journal
            .replacement_members
            .clone()
            .into_iter()
            .enumerate()
        {
            let rel = safe_member_relative(&member.relative_path)?;
            let src = self.data_dir.join(&rel);
            if !src.exists() {
                continue;
            }
            let src_sha = sha256_file(&src)?;
            if src_sha != member.sha256 {
                continue; // step 1 verified this is our restored original
            }
            let dst = retained_dir.join(&rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| TransitionError::Io(parent.to_path_buf(), e))?;
            }
            if dst.exists() {
                std::fs::remove_file(&dst).map_err(|e| TransitionError::Io(dst.clone(), e))?;
            }
            faults::trigger(
                FaultPoint::BeforeRollbackRetainRename(ordinal),
                "rollback-retain-rename",
            )?;
            std::fs::rename(&src, &dst).map_err(|e| TransitionError::Io(src.clone(), e))?;
            faults::trigger(
                FaultPoint::AfterRollbackRetainRename(ordinal),
                "rollback-retain-rename",
            )?;
            retained.push(member.relative_path.clone());
        }

        // 4. Restore the verified originals byte-for-byte with restrictive
        //    owner-only permissions (0600 on Unix — never broadening via umask).
        for (ordinal, member) in preserved_list.into_iter().enumerate() {
            if member.sha256.is_empty() {
                continue;
            }
            let rel = safe_member_relative(&member.relative_path)?;
            let preserved = original_dir.join(&rel);
            let dst = self.data_dir.join(&rel);
            let sha = sha256_file(&preserved)
                .map_err(|e| TransitionError::Io(preserved.clone(), std::io::Error::other(e)))?;
            if sha != member.sha256 {
                self.mark_needs_reconciliation("rollback failed: preserved original diverged");
                return Err(TransitionError::MemberChanged(preserved));
            }
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| TransitionError::Io(parent.to_path_buf(), e))?;
            }
            if dst.exists() {
                faults::trigger(
                    FaultPoint::BeforeRollbackRestoreUnlink(ordinal),
                    "rollback-restore-unlink",
                )?;
                std::fs::remove_file(&dst).map_err(|e| TransitionError::Io(dst.clone(), e))?;
                faults::trigger(
                    FaultPoint::AfterRollbackRestoreUnlink(ordinal),
                    "rollback-restore-unlink",
                )?;
            }
            faults::trigger(
                FaultPoint::BeforeRollbackRestoreCopy(ordinal),
                "rollback-restore-copy",
            )?;
            copy_private_file(&preserved, &dst)?;
            faults::trigger(
                FaultPoint::AfterRollbackRestoreCopy(ordinal),
                "rollback-restore-copy",
            )?;
            faults::trigger(
                FaultPoint::BeforeRollbackRestoreSync(ordinal),
                "rollback-restore-sync",
            )?;
            let f = std::fs::File::open(&dst).map_err(|e| TransitionError::Io(dst.clone(), e))?;
            sync_file_durable(&f).map_err(|e| TransitionError::Io(dst.clone(), e))?;
            faults::trigger(
                FaultPoint::AfterRollbackRestoreSync(ordinal),
                "rollback-restore-sync",
            )?;
        }
        faults::trigger(
            FaultPoint::BeforeDirSyncRollbackData,
            "dirsync-rollback-data",
        )?;
        fsync_dir(&self.data_dir)?;
        faults::trigger(
            FaultPoint::AfterDirSyncRollbackData,
            "dirsync-rollback-data",
        )?;
        faults::trigger(
            FaultPoint::BeforeDirSyncRollbackRetained,
            "dirsync-rollback-retained",
        )?;
        fsync_dir(&retained_dir)?;
        faults::trigger(
            FaultPoint::AfterDirSyncRollbackRetained,
            "dirsync-rollback-retained",
        )?;

        // 5. Coordinate primary-key rollback whenever key commit was touched.
        if let Some((secrets, primary_account, verify_restored)) = key_rollback {
            let _lock = KEY_COMMIT_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
            let old_acct = key_account_name(&self.journal.operation_id, KeyAccount::Old);
            let new_acct = key_account_name(&self.journal.operation_id, KeyAccount::New);
            let old_key = secrets
                .secret_get(&old_acct)
                .map_err(TransitionError::Secret)?;
            let new_key = secrets
                .secret_get(&new_acct)
                .map_err(TransitionError::Secret)?;
            let current_primary = secrets
                .secret_get(primary_account)
                .map_err(TransitionError::Secret)?;

            match old_key {
                Some(k_old) => {
                    // Only overwrite primary if it is currently our replacement
                    // key, already k_old, or absent — never clobber an unrelated key.
                    let safe_to_restore = current_primary.is_none()
                        || current_primary == Some(k_old)
                        || (new_key.is_some() && current_primary == new_key);
                    if !safe_to_restore {
                        return Err(TransitionError::PrimaryGenerationChanged);
                    }
                    if current_primary != Some(k_old) {
                        secrets
                            .secret_set(primary_account, k_old)
                            .map_err(TransitionError::Secret)?;
                        let rb = secrets
                            .secret_get(primary_account)
                            .map_err(TransitionError::Secret)?;
                        if rb != Some(k_old) {
                            return Err(TransitionError::ReadbackMismatch(
                                primary_account.to_string(),
                            ));
                        }
                    }
                }
                None => {
                    // Primary was verified absent before this transition: only
                    // delete primary if it currently holds our candidate `:new`.
                    if let Some(k_new) = new_key
                        && current_primary == Some(k_new)
                    {
                        secrets
                            .secret_delete(primary_account)
                            .map_err(TransitionError::Secret)?;
                        let rb = secrets
                            .secret_get(primary_account)
                            .map_err(TransitionError::Secret)?;
                        if rb.is_some() {
                            return Err(TransitionError::ReadbackMismatch(
                                primary_account.to_string(),
                            ));
                        }
                    }
                }
            }
            if let Some(verifier) = verify_restored {
                verifier(&self.data_dir).map_err(TransitionError::NeedsReconciliation)?;
            }
        }

        self.journal.disposition = "rolled-back".to_string();
        self.journal.stage = Stage::NeedsReconciliation.as_str().to_string();
        self.journal.note = original_cause
            .map(|c| format!("rolled back after: {c}"))
            .unwrap_or_else(|| "rolled back".into());
        self.journal.generation += 1;
        self.write_journal()?;
        faults::trigger(FaultPoint::AfterRollback, "after-rollback")?;
        Ok(RollbackOutcome {
            original_cause: original_cause.map(|s| s.to_string()),
            replacement_retained: retained,
        })
    }

    /// Record `needs-reconciliation` with a PHI-free reason. Both candidate
    /// families and protected key references are retained.
    pub fn mark_needs_reconciliation(&mut self, reason: &str) {
        self.journal.stage = Stage::NeedsReconciliation.as_str().to_string();
        self.journal.disposition = "needs-reconciliation".to_string();
        self.journal.note = reason.to_string();
        self.journal.generation += 1;
        let _ = self.write_journal();
    }

    // ── internals ─────────────────────────────────────────────────────

    /// Late-writer check: every bound member's identity AND digest must
    /// still match; a member recorded ABSENT at admission must still be
    /// absent (a zero-length WAL/SHM recreated by our own read-only opens
    /// is the one benign exception), and no unknown DB-family member may
    /// have appeared.
    fn verify_bound_destination_unchanged(&self) -> Result<(), TransitionError> {
        for member in &self.journal.destination_members {
            let rel = safe_member_relative(&member.relative_path)?;
            let abs = self.data_dir.join(&rel);
            if member.sha256.is_empty() {
                // Absent at admission. A WAL/SHM that reappeared ZERO-length
                // is an artifact of our own read-only verification opens;
                // anything else (including any symlink, live or dangling) refuses.
                if let Some(meta) = check_no_symlink_presence(&abs)? {
                    let benign_zero_sidecar =
                        matches!(member.role, MemberRole::Wal | MemberRole::Shm)
                            && meta.is_file()
                            && meta.len() == 0;
                    if !benign_zero_sidecar {
                        return Err(TransitionError::MemberChanged(abs));
                    }
                }
                continue;
            }
            // Resume mid-park: the member may already be parked under THIS
            // operation (crash/fault between the per-member renames and the
            // durable OriginalParked stage write). The pre-park identity +
            // digest check passed before it moved and the park loop skips
            // already-parked members — verify the parked copy against the
            // record instead of refusing on the (correctly) missing live
            // member. A member parked by anything other than this
            // operation cannot sit inside this operation's 0700 directory.
            let parked = self.op_dir.join("parked").join(&rel);
            if check_no_symlink_presence(&abs)?.is_none() && parked.exists() {
                if sha256_file(&parked)? != member.sha256 {
                    return Err(TransitionError::MemberChanged(parked));
                }
                continue;
            }
            let identity_now =
                file_identity(&abs).map_err(|_| TransitionError::MemberChanged(abs.clone()))?;
            let recorded = member
                .identity
                .as_ref()
                .ok_or(TransitionError::IdentityUnsupported)?;
            if &identity_now != recorded {
                return Err(TransitionError::MemberChanged(abs));
            }
            let sha = sha256_file(&abs)?;
            if sha != member.sha256 {
                return Err(TransitionError::MemberChanged(abs));
            }
        }
        self.scan_unknown_family_members()?;
        Ok(())
    }

    /// Variant used by rollback: identity comparison is against the PLACED
    /// members (digest check already done by the caller loop); only unknown
    /// members matter here.
    fn verify_bound_destination_unchanged_for_rollback(&self) -> Result<(), TransitionError> {
        self.scan_unknown_family_members()
    }

    /// The DB-family namespace is the set of `medical.db*` entries directly
    /// in the data directory. Any entry not part of the bound set or our
    /// own control paths is unknown new work and refuses the destructive
    /// step. Control paths (the two lock files) are distinguished, not
    /// broadly ignored hidden files.
    fn scan_unknown_family_members(&self) -> Result<(), TransitionError> {
        let bound: Vec<String> = self
            .journal
            .destination_members
            .iter()
            .map(|m| m.relative_path.clone())
            .chain(
                self.journal
                    .replacement_members
                    .iter()
                    .map(|m| m.relative_path.clone()),
            )
            .collect();
        let rd = std::fs::read_dir(&self.data_dir)
            .map_err(|e| TransitionError::Io(self.data_dir.clone(), e))?;
        for entry in rd {
            let entry = entry.map_err(|e| TransitionError::Io(self.data_dir.clone(), e))?;
            let name = entry.file_name().to_string_lossy().to_string();
            let is_control = name == medical_lock_name() || name == artifact_lock_name();
            let is_family = name.starts_with("medical.db");
            if is_family && !is_control && !bound.contains(&name) {
                return Err(TransitionError::NewUnknownMember(self.data_dir.join(name)));
            }
        }
        Ok(())
    }

    /// Verify recorded preserved/parked/staged members against the disk on
    /// resume (crash re-entry checks ACTUAL members, not the stage label).
    fn verify_recorded_members(&self) -> Result<(), TransitionError> {
        // Preserved originals must still match their immutable preserved digests.
        for member in self.preserved_records() {
            if member.sha256.is_empty() {
                continue;
            }
            let preserved = self
                .original_dir()
                .join(safe_member_relative(&member.relative_path)?);
            if preserved.exists() {
                let sha = sha256_file(&preserved)?;
                if sha != member.sha256 {
                    return Err(TransitionError::Journal(
                        self.journal.operation_id.clone(),
                        format!(
                            "preserved member {} does not match its record",
                            member.relative_path
                        ),
                    ));
                }
            }
        }
        // Staged replacement members must still match.
        for member in &self.journal.replacement_members {
            let staged = self
                .replacement_dir()
                .join(safe_member_relative(&member.relative_path)?);
            if staged.exists() {
                let sha = sha256_file(&staged)?;
                if sha != member.sha256 {
                    return Err(TransitionError::Journal(
                        self.journal.operation_id.clone(),
                        format!(
                            "staged member {} does not match its record",
                            member.relative_path
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    fn set_stage(&mut self, stage: Stage) -> Result<(), TransitionError> {
        self.journal.stage = stage.as_str().to_string();
        self.journal.generation += 1;
        self.write_journal()
    }

    /// Durable journal write: temp file → fsync → rename → dir fsync.
    fn write_journal(&self) -> Result<(), TransitionError> {
        faults::trigger(FaultPoint::BeforeJournalWrite, "before-journal-write")?;
        let json = serde_json::to_vec_pretty(&self.journal)
            .map_err(|e| TransitionError::Serialization(e.to_string()))?;
        let final_path = self.op_dir.join(JOURNAL_FILE_NAME);
        let tmp = self.op_dir.join(format!("{JOURNAL_FILE_NAME}.new"));
        if tmp.exists() {
            std::fs::remove_file(&tmp).map_err(|e| TransitionError::Io(tmp.clone(), e))?;
        }
        let mut tmp_guard = TempFileGuard::new(tmp.clone());
        std::fs::write(&tmp, &json).map_err(|e| TransitionError::Io(tmp.clone(), e))?;
        let f = std::fs::File::open(&tmp).map_err(|e| TransitionError::Io(tmp.clone(), e))?;
        sync_file_durable(&f).map_err(|e| TransitionError::Io(tmp.clone(), e))?;
        drop(f);
        std::fs::rename(&tmp, &final_path)
            .map_err(|e| TransitionError::Io(final_path.clone(), e))?;
        tmp_guard.disarm();
        fsync_dir(&self.op_dir)?;
        Ok(())
    }
}

fn medical_lock_name() -> &'static str {
    crate::ownership::LOCK_FILE_NAME
}

fn artifact_lock_name() -> &'static str {
    crate::ownership::ARTIFACT_LOCK_FILE_NAME
}

/// Restrict a directory to owner-only (0700 on Unix via `fchmod` on a
/// no-follow directory fd — never path-based `chmod` over a symlink).
fn restrict_dir(path: &Path) -> Result<(), TransitionError> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            TransitionError::Io(
                path.to_path_buf(),
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "interior NUL"),
            )
        })?;
        // SAFETY: valid NUL-terminated path and standard open flags.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ELOOP) {
                return Err(TransitionError::SymlinkMember(path.to_path_buf()));
            }
            return Err(TransitionError::Io(path.to_path_buf(), err));
        }
        // SAFETY: `fd` is open.
        let rc = unsafe { libc::fchmod(fd, 0o700) };
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        if rc != 0 {
            return Err(TransitionError::Io(path.to_path_buf(), err));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Check whether `path` exists WITHOUT following symlinks.
///
/// Unlike `Path::exists()`, a dangling symlink does NOT look absent — it is
/// immediately rejected with [`TransitionError::SymlinkMember`].
fn check_no_symlink_presence(path: &Path) -> Result<Option<std::fs::Metadata>, TransitionError> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TransitionError::Io(path.to_path_buf(), e)),
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(TransitionError::SymlinkMember(path.to_path_buf()))
        }
        Ok(meta) => Ok(Some(meta)),
    }
}

/// List operation IDs under `<data_dir>/.ferriscribe-transitions/` that are in
/// a nonterminal state (`active` or `needs-reconciliation`) or have unreadable
/// journals. Used at startup before treating a missing `medical.db` as a fresh
/// install so a crash between parking the old main and placing the replacement
/// never silently creates an empty clinical database.
pub fn find_nonterminal_transitions(data_dir: &Path) -> Result<Vec<String>, TransitionError> {
    let canonical = match std::fs::canonicalize(data_dir) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(TransitionError::Io(data_dir.to_path_buf(), e)),
    };
    let root = canonical.join(TRANSITIONS_DIR_NAME);
    match std::fs::symlink_metadata(&root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(TransitionError::Io(root, e)),
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(TransitionError::SymlinkMember(root));
        }
        Ok(meta) if !meta.is_dir() => return Ok(Vec::new()),
        Ok(_) => {}
    }
    let mut nonterminal = Vec::new();
    let rd = std::fs::read_dir(&root).map_err(|e| TransitionError::Io(root.clone(), e))?;
    for entry in rd {
        let entry = entry.map_err(|e| TransitionError::Io(root.clone(), e))?;
        let op_dir = entry.path();
        if std::fs::symlink_metadata(&op_dir)
            .map(|m| m.file_type().is_symlink() || !m.is_dir())
            .unwrap_or(true)
        {
            continue;
        }
        let op_id = entry.file_name().to_string_lossy().to_string();
        let journal_path = op_dir.join(JOURNAL_FILE_NAME);
        let Ok(bytes) = std::fs::read(&journal_path) else {
            nonterminal.push(op_id);
            continue;
        };
        match serde_json::from_slice::<Journal>(&bytes) {
            Ok(j) if j.disposition == "committed" || j.disposition == "rolled-back" => {}
            _ => nonterminal.push(op_id),
        }
    }
    nonterminal.sort();
    Ok(nonterminal)
}

/// Refuse overlap between the canonical data directory and any other
/// participant path (source, destination, staging): a path that is the data
/// dir itself or inside it (other than the operation's own directory)
/// cannot simultaneously play another role.
pub fn ensure_disjoint(data_dir: &Path, others: &[&Path]) -> Result<(), TransitionError> {
    let canonical_data = std::fs::canonicalize(data_dir)
        .map_err(|e| TransitionError::Io(data_dir.to_path_buf(), e))?;
    for other in others {
        let canonical_other = match std::fs::canonicalize(other) {
            Ok(p) => p,
            // A not-yet-existing staging path still must not lexically
            // sit inside the data dir.
            Err(_) => {
                let lex = other
                    .parent()
                    .and_then(|p| std::fs::canonicalize(p).ok())
                    .map(|p| p.join(other.file_name().unwrap_or_default()))
                    .unwrap_or_else(|| other.to_path_buf());
                if lex.starts_with(&canonical_data) {
                    return Err(TransitionError::Overlap(canonical_data.clone(), lex));
                }
                continue;
            }
        };
        if canonical_other == canonical_data || canonical_other.starts_with(&canonical_data) {
            return Err(TransitionError::Overlap(
                canonical_data.clone(),
                canonical_other,
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[test]
    fn unit_test_context_does_not_require_environment_or_hashed_executable() {
        let exe = std::env::current_exe().unwrap();
        println!("fault test current_exe={}", exe.display());
        assert!(faults::is_test_context());

        // Re-execute without the dependency-test heuristics: no runner env,
        // no deps/ parent and no build-hash suffix. cfg(test) must suffice.
        const PROBE_NAME: &str = "fault-context-probe";
        if exe.file_stem().is_some_and(|name| name == PROBE_NAME) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let probe = dir
            .path()
            .join(format!("{PROBE_NAME}{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(&exe, &probe).unwrap();
        let output = std::process::Command::new(probe)
            .env_remove("NEXTEST")
            .env_remove("RUST_TEST_THREADS")
            .args([
                "--exact",
                "family_transition::tests::unit_test_context_does_not_require_environment_or_hashed_executable",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "hashless unit-test probe failed: {output:?}"
        );
    }

    /// Serialize tests that arm global fault state. ONE crate-wide
    /// lock (`faults::fault_test_lock`, shared with the encryption
    /// `MigGuard`) — the registry it protects is global, so a private
    /// second mutex here raced it.
    struct FaultGuard {
        _guard: std::sync::MutexGuard<'static, ()>,
    }
    impl FaultGuard {
        fn acquire() -> Self {
            let guard = fault_test_lock().lock().unwrap_or_else(|e| e.into_inner());
            reset_faults();
            FaultGuard { _guard: guard }
        }
    }
    impl Drop for FaultGuard {
        fn drop(&mut self) {
            reset_faults();
        }
    }

    /// In-memory secret store with optional fault behaviors for Q10:
    /// - `fail_set_after_write`: set() PERSISTS then returns Err (lost-ACK).
    /// - `primary_readback_from_nth_get`: once the primary account has been
    ///   read `n` times, later reads return this value instead (models a
    ///   post-install readback that disagrees with what was written).
    struct TestStore {
        secrets: Mutex<HashMap<String, [u8; 32]>>,
        fail_set_after_write: bool,
        primary_readback_from_nth_get: Option<([u8; 32], usize)>,
        primary_get_count: std::cell::Cell<usize>,
        primary_account: &'static str,
    }

    impl TestStore {
        fn new() -> Self {
            Self {
                secrets: Mutex::new(HashMap::new()),
                fail_set_after_write: false,
                primary_readback_from_nth_get: None,
                primary_get_count: std::cell::Cell::new(0),
                primary_account: "db-key",
            }
        }
        fn with_primary(account: &'static str, key: Option<[u8; 32]>) -> Self {
            let s = Self::new();
            if let Some(k) = key {
                s.secrets.lock().unwrap().insert(account.to_string(), k);
            }
            s
        }
        fn stored(&self, account: &str) -> Option<[u8; 32]> {
            self.secrets.lock().unwrap().get(account).copied()
        }
    }

    impl TransitionSecretStore for TestStore {
        fn secret_get(&self, account: &str) -> Result<Option<[u8; 32]>, String> {
            if account == self.primary_account {
                let n = self.primary_get_count.get();
                self.primary_get_count.set(n + 1);
                if let Some((value, from)) = self.primary_readback_from_nth_get
                    && n >= from
                {
                    return Ok(Some(value));
                }
            }
            Ok(self.secrets.lock().unwrap().get(account).copied())
        }
        fn secret_set(&self, account: &str, key: [u8; 32]) -> Result<(), String> {
            self.secrets
                .lock()
                .unwrap()
                .insert(account.to_string(), key);
            if self.fail_set_after_write && account == self.primary_account {
                return Err("synthetic keychain set failure AFTER the write".into());
            }
            Ok(())
        }
        fn secret_delete(&self, account: &str) -> Result<(), String> {
            self.secrets.lock().unwrap().remove(account);
            Ok(())
        }
    }

    fn fixture_data_dir(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join(format!("data-{tag}"));
        std::fs::create_dir_all(&data).unwrap();
        (dir, data)
    }

    fn write_main(data: &Path, bytes: &[u8]) {
        std::fs::write(data.join("medical.db"), bytes).unwrap();
    }

    /// Build an operation admitted against a simple DB family and driven to
    /// `replacement-verified` with one staged replacement member.
    fn op_to_verified(data: &Path, original: &[u8], replacement: &[u8]) -> FamilyTransition {
        write_main(data, original);
        let mut op = FamilyTransition::begin(data, TransitionKind::Migration).expect("begin");
        op.bind_destination(&[
            ("medical.db", MemberRole::Main),
            ("medical.db-wal", MemberRole::Wal),
            ("medical.db-shm", MemberRole::Shm),
        ])
        .expect("bind");
        op.preserve_original().expect("preserve");
        std::fs::create_dir_all(op.replacement_dir()).unwrap();
        std::fs::write(op.replacement_dir().join("medical.db"), replacement).unwrap();
        op.record_replacement_member("medical.db", MemberRole::Main)
            .expect("record replacement");
        op.mark_replacement_verified().expect("verified");
        op
    }

    #[test]
    fn begin_creates_private_operation_directory_and_durable_journal() {
        let (_g, data) = fixture_data_dir("begin");
        let op = FamilyTransition::begin(&data, TransitionKind::Migration).expect("begin");
        let op_dir = op.operation_dir().to_path_buf();
        assert!(op_dir.join(JOURNAL_FILE_NAME).is_file());
        assert_eq!(op.stage(), Stage::Prepared);
        assert_eq!(op.disposition(), "active");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&op_dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "operation dir must be 0700");
        }
        // The transitions root also exists, private, under the data dir.
        let root = data.join(TRANSITIONS_DIR_NAME);
        assert!(root.is_dir());
        // Distinct operations get distinct directories.
        let op2 = FamilyTransition::begin(&data, TransitionKind::Wipe).expect("begin 2");
        assert_ne!(op.operation_id(), op2.operation_id());
    }

    #[test]
    fn resume_verifies_actual_members_not_only_stage_label() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("resume");
        let op = op_to_verified(&data, b"original-bytes", b"replacement-bytes");
        // Tamper with the STAGED member: resume must detect the divergence
        // even though the journal's stage label says replacement-verified.
        std::fs::write(
            op.replacement_dir().join("medical.db"),
            b"tampered-replacement",
        )
        .unwrap();
        let err = FamilyTransition::resume(&data, op.operation_id());
        assert!(
            matches!(err, Err(TransitionError::Journal(_, _))),
            "resume must verify actual members: {err:?}"
        );
        // Untampered: resume reconstructs at the recorded stage.
        std::fs::write(
            op.replacement_dir().join("medical.db"),
            b"replacement-bytes",
        )
        .unwrap();
        let resumed = FamilyTransition::resume(&data, op.operation_id()).expect("resume");
        assert_eq!(resumed.stage(), Stage::ReplacementVerified);
    }

    #[test]
    fn bind_refuses_symlinks_hardlinks_and_legacy_leftovers() {
        let (_g, data) = fixture_data_dir("bind-refuse");
        write_main(&data, b"main-bytes");
        // Symlink member.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(data.join("medical.db"), data.join("medical.db-wal"))
                .unwrap();
            let mut op = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
            let err = op.bind_destination(&[("medical.db-wal", MemberRole::Wal)]);
            assert!(
                matches!(err, Err(TransitionError::SymlinkMember(_))),
                "symlink member must be refused: {err:?}"
            );
            std::fs::remove_file(data.join("medical.db-wal")).unwrap();
            // Hardlink member: same file object under two names.
            std::fs::hard_link(data.join("medical.db"), data.join("medical.db-shm")).unwrap();
            let mut op2 = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
            let err2 = op2.bind_destination(&[("medical.db-shm", MemberRole::Shm)]);
            assert!(
                matches!(err2, Err(TransitionError::AmbiguousHardlink(_, 2))),
                "hardlink member must be refused as ambiguous: {err2:?}"
            );
            std::fs::remove_file(data.join("medical.db-shm")).unwrap();
        }
        // Legacy fixed-name leftover: unknown existing operation artifact.
        std::fs::write(data.join("medical.db.pre-encryption.bak"), b"leftover").unwrap();
        let mut op3 = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
        let err3 = op3.bind_destination(&[("medical.db.pre-encryption.bak", MemberRole::Other)]);
        assert!(
            matches!(err3, Err(TransitionError::UnknownOperationArtifact(_))),
            "legacy leftover must be refused: {err3:?}"
        );
    }

    #[test]
    fn preserve_original_keeps_bytes_identical_and_is_idempotent() {
        let (_g, data) = fixture_data_dir("preserve");
        write_main(&data, b"plaintext-main");
        std::fs::write(data.join("medical.db-wal"), b"wal-evidence").unwrap();
        let mut op = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
        op.bind_destination(&[
            ("medical.db", MemberRole::Main),
            ("medical.db-wal", MemberRole::Wal),
        ])
        .unwrap();
        op.preserve_original().unwrap();
        assert_eq!(op.stage(), Stage::OriginalPreserved);
        assert_eq!(
            std::fs::read(op.original_dir().join("medical.db")).unwrap(),
            b"plaintext-main",
            "preserved main must be byte-identical"
        );
        assert_eq!(
            std::fs::read(op.original_dir().join("medical.db-wal")).unwrap(),
            b"wal-evidence",
            "the complete DB/WAL association is preserved"
        );
        // Idempotent: preserving again verifies instead of rewriting.
        op.preserve_original().unwrap();
        assert_eq!(
            std::fs::read(op.original_dir().join("medical.db")).unwrap(),
            b"plaintext-main"
        );
        // Originals untouched in place.
        assert_eq!(
            std::fs::read(data.join("medical.db")).unwrap(),
            b"plaintext-main"
        );
    }

    #[test]
    fn full_transition_parks_original_and_places_validated_replacement() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("full");
        let op = op_to_verified(&data, b"old-family", b"new-family");
        let op_dir = op.operation_dir().to_path_buf();
        let mut op = op;
        op.park_and_place().expect("park and place");
        assert_eq!(op.stage(), Stage::ReplacementPlaced);
        assert_eq!(
            std::fs::read(data.join("medical.db")).unwrap(),
            b"new-family",
            "validated replacement placed"
        );
        // Old family parked whole, never adjacent to the new main.
        assert_eq!(
            std::fs::read(op_dir.join("parked").join("medical.db")).unwrap(),
            b"old-family"
        );
        assert!(!data.join("medical.db-wal").exists());
        // Preserved originals retained as the recovery point.
        assert_eq!(
            std::fs::read(op_dir.join("original").join("medical.db")).unwrap(),
            b"old-family"
        );
    }

    #[test]
    fn late_writer_modification_refuses_placement_and_keeps_original() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("latewriter");
        let mut op = op_to_verified(&data, b"old-family", b"new-family");
        // An intervening writer modifies the bound main after admission.
        write_main(&data, b"old-family-PLUS-NEW-COMMITS");
        let err = op.park_and_place();
        assert!(
            matches!(err, Err(TransitionError::MemberChanged(_))),
            "an intervening writer must refuse placement: {err:?}"
        );
        // The destination is untouched: the new work survives.
        assert_eq!(
            std::fs::read(data.join("medical.db")).unwrap(),
            b"old-family-PLUS-NEW-COMMITS"
        );
    }

    #[test]
    fn unknown_family_member_refuses_placement() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("unknown-member");
        let mut op = op_to_verified(&data, b"old-family", b"new-family");
        // A foreign artifact appears in the DB-family namespace.
        std::fs::write(data.join("medical.db.extra"), b"foreign").unwrap();
        let err = op.park_and_place();
        assert!(
            matches!(err, Err(TransitionError::NewUnknownMember(_))),
            "unknown DB-family member must refuse placement: {err:?}"
        );
    }

    #[test]
    fn rollback_known_generation_restores_original_and_retains_both() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("rollback-ok");
        let mut op = op_to_verified(&data, b"old-family", b"new-family");
        let op_dir = op.operation_dir().to_path_buf();
        op.park_and_place().expect("place");
        let outcome = op
            .rollback(Some("synthetic placement-time failure"))
            .expect("rollback");
        assert_eq!(
            outcome.original_cause.as_deref(),
            Some("synthetic placement-time failure")
        );
        // Original family restored byte-identically.
        assert_eq!(
            std::fs::read(data.join("medical.db")).unwrap(),
            b"old-family"
        );
        // BOTH candidates retained: the placed replacement under rolled-back/
        // and the preserved original — the recovery point is never deleted.
        assert_eq!(
            std::fs::read(op_dir.join("rolled-back").join("medical.db")).unwrap(),
            b"new-family"
        );
        assert_eq!(
            std::fs::read(op_dir.join("original").join("medical.db")).unwrap(),
            b"old-family"
        );
        assert_eq!(op.disposition(), "rolled-back");
    }

    #[test]
    fn rollback_refuses_when_intervening_work_changed_the_placed_family() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("rollback-refuse-mod");
        let mut op = op_to_verified(&data, b"old-family", b"new-family");
        let op_dir = op.operation_dir().to_path_buf();
        op.park_and_place().expect("place");
        // New durable work lands in the placed family.
        std::fs::write(data.join("medical.db"), b"new-family-PLUS-USER-WORK").unwrap();
        let err = op.rollback(None);
        assert!(
            matches!(err, Err(TransitionError::MemberChanged(_))),
            "rollback must refuse to overwrite new work: {err:?}"
        );
        // No destructive action: the new work SURVIVES.
        assert_eq!(
            std::fs::read(data.join("medical.db")).unwrap(),
            b"new-family-PLUS-USER-WORK"
        );
        assert_eq!(op.disposition(), "needs-reconciliation");
        // Both candidates still retained.
        assert!(op_dir.join("original").join("medical.db").is_file());
    }

    #[test]
    fn rollback_refuses_same_bytes_on_a_new_inode() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("rollback-refuse-inode");
        let mut op = op_to_verified(&data, b"old-family", b"new-family");
        op.park_and_place().expect("place");
        // Replace the placed member with IDENTICAL bytes on a new inode —
        // a hash check alone would bless this as unchanged; identity must
        // refuse it.
        let abs = data.join("medical.db");
        let tmp = data.join("medical.db.newinode");
        std::fs::write(&tmp, b"new-family").unwrap();
        std::fs::remove_file(&abs).unwrap();
        std::fs::rename(&tmp, &abs).unwrap();
        let err = op.rollback(None);
        assert!(
            matches!(err, Err(TransitionError::MemberChanged(_))),
            "same bytes on a new inode cannot inherit rollback ownership: {err:?}"
        );
    }

    // ── Q10: protected key fault matrix ────────────────────────────────

    #[test]
    fn key_commit_stores_both_accounts_and_installs_primary_with_readback() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("keys-positive");
        let mut op = op_to_verified(&data, b"o", b"n");
        op.park_and_place().unwrap();
        let store = TestStore::new();
        let old = [0x01u8; 32];
        let new = [0x02u8; 32];
        op.commit_keys(
            &store,
            "db-key",
            None,
            Some(old),
            new,
            KeyCommitPolicy::InstallIfAbsentOrEqual,
        )
        .expect("commit");
        assert_eq!(op.stage(), Stage::KeyCommitted);
        // Old + new preserved under separate protected accounts, read back.
        assert_eq!(
            store.stored(&key_account_name(op.operation_id(), KeyAccount::Old)),
            Some(old)
        );
        assert_eq!(
            store.stored(&key_account_name(op.operation_id(), KeyAccount::New)),
            Some(new)
        );
        assert_eq!(store.stored("db-key"), Some(new));
        // Journal carries account REFERENCES ONLY — never key bytes.
        let journal_bytes = std::fs::read(op.operation_dir().join(JOURNAL_FILE_NAME)).unwrap();
        let text = String::from_utf8(journal_bytes).unwrap();
        assert!(text.contains(KEY_ACCOUNT_PREFIX), "references recorded");
        assert!(!text.contains(&hex::encode(old)), "no key bytes in journal");
        assert!(!text.contains(&hex::encode(new)), "no key bytes in journal");
    }

    #[test]
    fn key_commit_if_absent_or_equal_refuses_a_differing_primary() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("keys-differ");
        let mut op = op_to_verified(&data, b"o", b"n");
        op.park_and_place().unwrap();
        let differing = [0xAAu8; 32];
        let store = TestStore::with_primary("db-key", Some(differing));
        let err = op.commit_keys(
            &store,
            "db-key",
            Some(differing),
            Some(differing),
            [0x02u8; 32],
            KeyCommitPolicy::InstallIfAbsentOrEqual,
        );
        assert!(
            matches!(err, Err(TransitionError::PrimaryKeyDiffers)),
            "{err:?}"
        );
        assert_eq!(op.disposition(), "needs-reconciliation");
        // Primary NOT wiped/overwritten; candidates preserved.
        assert_eq!(store.stored("db-key"), Some(differing));
    }

    #[test]
    fn key_commit_generation_recheck_refuses_a_changed_primary() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("keys-gen");
        let mut op = op_to_verified(&data, b"o", b"n");
        op.park_and_place().unwrap();
        let store = TestStore::with_primary("db-key", Some([0xBBu8; 32]));
        // Admission recorded the primary as ABSENT; it changed since.
        let err = op.commit_keys(
            &store,
            "db-key",
            None,
            None,
            [0x02u8; 32],
            KeyCommitPolicy::InstallIfAbsentOrEqual,
        );
        assert!(
            matches!(err, Err(TransitionError::PrimaryGenerationChanged)),
            "{err:?}"
        );
        assert_eq!(
            store.stored("db-key"),
            Some([0xBBu8; 32]),
            "primary untouched"
        );
    }

    #[test]
    fn key_commit_overwrite_installs_a_differing_primary() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("keys-overwrite");
        let mut op = op_to_verified(&data, b"o", b"n");
        op.park_and_place().unwrap();
        let differing = [0xCCu8; 32];
        let store = TestStore::with_primary("db-key", Some(differing));
        let new = [0x03u8; 32];
        op.commit_keys(
            &store,
            "db-key",
            Some(differing),
            Some(differing),
            new,
            KeyCommitPolicy::InstallOverwrite,
        )
        .expect("explicit overwrite installs");
        assert_eq!(store.stored("db-key"), Some(new));
        // The overwritten key remains recoverable under the old account.
        assert_eq!(
            store.stored(&key_account_name(op.operation_id(), KeyAccount::Old)),
            Some(differing)
        );
    }

    #[test]
    fn key_commit_lost_ack_is_reconciled_by_readback_not_assumed_unwritten() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("keys-lostack");
        let mut op = op_to_verified(&data, b"o", b"n");
        op.park_and_place().unwrap();
        let mut store = TestStore::new();
        store.fail_set_after_write = true; // set persists, then errors
        let new = [0x04u8; 32];
        op.commit_keys(
            &store,
            "db-key",
            None,
            None,
            new,
            KeyCommitPolicy::InstallIfAbsentOrEqual,
        )
        .expect("a set error whose readback shows the write applied is a lost ACK, not a failure");
        assert_eq!(store.stored("db-key"), Some(new));
        assert_eq!(op.stage(), Stage::KeyCommitted);
    }

    #[test]
    fn key_commit_readback_mismatch_lands_needs_reconciliation() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("keys-readback");
        let mut op = op_to_verified(&data, b"o", b"n");
        op.park_and_place().unwrap();
        let mut store = TestStore::new();
        // Get #0 is the generation recheck; gets #1+ (post-install readback)
        // disagree with what was written.
        store.primary_readback_from_nth_get = Some(([0xEEu8; 32], 1));
        let err = op.commit_keys(
            &store,
            "db-key",
            None,
            None,
            [0x05u8; 32],
            KeyCommitPolicy::InstallIfAbsentOrEqual,
        );
        assert!(
            matches!(err, Err(TransitionError::ReadbackMismatch(_))),
            "{err:?}"
        );
        assert_eq!(op.disposition(), "needs-reconciliation");
    }

    #[test]
    fn key_commit_requires_placement_stage() {
        let (_g, data) = fixture_data_dir("keys-stage");
        let mut op = op_to_verified(&data, b"o", b"n");
        let store = TestStore::new();
        let err = op.commit_keys(
            &store,
            "db-key",
            None,
            None,
            [0x06u8; 32],
            KeyCommitPolicy::InstallIfAbsentOrEqual,
        );
        assert!(
            matches!(err, Err(TransitionError::StageOrder { .. })),
            "keys commit only after durable placement: {err:?}"
        );
    }

    // ── Q8: deterministic fault injection at the boundaries ────────────

    #[test]
    fn fault_return_error_and_run_interleaving_are_deterministic() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("faults");
        let mut op = op_to_verified(&data, b"o", b"n");
        op.arm_fault(FaultPoint::BeforePlace, FaultAction::ReturnError)
            .expect("arm in test context");
        let err = op.park_and_place();
        assert!(
            matches!(err, Err(TransitionError::Fault("before-place"))),
            "{err:?}"
        );
        reset_faults();
        // Run-mode: a closure executes at the boundary, then the operation
        // CONTINUES (deterministic real interleaving seam).
        let mut op2 = op_to_verified(&data, b"o2", b"n2");
        let marker = data.join("interleaving-marker");
        let marker2 = marker.clone();
        op2.arm_fault(
            FaultPoint::BeforePark,
            FaultAction::Run(Box::new(move || {
                std::fs::write(&marker2, b"foreign-actor-ran").unwrap();
            })),
        )
        .unwrap();
        op2.park_and_place()
            .expect("Run faults continue the operation");
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            b"foreign-actor-ran",
            "the closure ran at the boundary"
        );
        assert_eq!(std::fs::read(data.join("medical.db")).unwrap(), b"n2");
    }

    // ── Q8: REAL killed-child reconstruct/resume on a synthetic fixture.
    // The child is this same test binary (the reviewed seam: cargo test's
    // own child-process entry with an env marker), never a production app.
    #[test]
    fn killed_child_mid_transition_entry() {
        let Ok(spec) = std::env::var("FERRISCRIBE_FAMILY_TRANSITION_TEST_DIR") else {
            return;
        };
        // Child body: build the fixture, drive to replacement-verified, then
        // TERMINATE at BeforePark (crash between preserve and placement).
        let data = PathBuf::from(&spec);
        let mut op = op_to_verified(&data, b"child-original", b"child-replacement");
        op.arm_fault(FaultPoint::BeforePark, FaultAction::Terminate)
            .expect("arm");
        // Hand the operation id to the parent before dying.
        std::fs::write(
            std::env::var("FERRISCRIBE_FAMILY_TRANSITION_TEST_OPID").unwrap(),
            op.operation_id(),
        )
        .unwrap();
        let _ = op.park_and_place(); // Terminate exits the process here.
    }

    #[test]
    fn killed_child_process_is_reconstructed_and_completed_by_resume() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data-child");
        std::fs::create_dir_all(&data).unwrap();
        let opid_path = dir.path().join("opid.txt");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "family_transition::tests::killed_child_mid_transition_entry",
                "--nocapture",
            ])
            .env("FERRISCRIBE_FAMILY_TRANSITION_TEST_DIR", &data)
            .env("FERRISCRIBE_FAMILY_TRANSITION_TEST_OPID", &opid_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child");
        let status = child.wait().expect("wait child");
        assert_eq!(
            status.code(),
            Some(86),
            "the child must have died at the injected termination fault"
        );
        let opid = std::fs::read_to_string(&opid_path).expect("child handed off its op id");
        // Crash re-entry: the journal reconstructs the operation, verifying
        // the ACTUAL members on disk (not only the stage label).
        let mut resumed = FamilyTransition::resume(&data, opid.trim()).expect("resume after crash");
        assert_eq!(resumed.stage(), Stage::ReplacementVerified);
        // The preserved original survived the crash.
        assert_eq!(
            std::fs::read(resumed.original_dir().join("medical.db")).unwrap(),
            b"child-original"
        );
        // Completion after the crash: park + place works from the journal.
        resumed.park_and_place().expect("complete after resume");
        assert_eq!(
            std::fs::read(data.join("medical.db")).unwrap(),
            b"child-replacement"
        );
        assert_eq!(
            std::fs::read(resumed.operation_dir().join("parked").join("medical.db")).unwrap(),
            b"child-original"
        );
    }

    #[test]
    fn stage_order_is_enforced() {
        let (_g, data) = fixture_data_dir("stage-order");
        write_main(&data, b"o");
        let mut op = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
        op.bind_destination(&[("medical.db", MemberRole::Main)])
            .unwrap();
        let err = op.mark_replacement_verified();
        assert!(
            matches!(err, Err(TransitionError::StageOrder { .. })),
            "verification requires preservation first: {err:?}"
        );
    }

    #[test]
    fn ensure_disjoint_refuses_data_dir_overlap() {
        let (_g, data) = fixture_data_dir("overlap");
        let inside = data.join("staging");
        std::fs::create_dir_all(&inside).unwrap();
        let err = ensure_disjoint(&data, &[&inside]);
        assert!(
            matches!(err, Err(TransitionError::Overlap(_, _))),
            "a path inside the data dir cannot play another role: {err:?}"
        );
        let outside = tempfile::tempdir().unwrap();
        assert!(ensure_disjoint(&data, &[outside.path()]).is_ok());
    }

    #[test]
    fn member_paths_cannot_escape_the_data_dir() {
        let (_g, data) = fixture_data_dir("escape");
        let mut op = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
        let err = op.bind_destination(&[("../medical.db", MemberRole::Main)]);
        assert!(
            matches!(err, Err(TransitionError::Serialization(_))),
            "traversal in member names must be refused: {err:?}"
        );
        let err2 = op.bind_destination(&[("/etc/passwd", MemberRole::Main)]);
        assert!(err2.is_err(), "absolute member paths must be refused");
    }

    // ── Q8: EXHAUSTIVE boundary matrix. Every FaultPoint in the enum
    // fires deterministically (Err(Fault(name))) when armed, and after
    // fault removal the SAME process has a valid next action: retry of
    // the same step (stage-ordered re-entry) or continuation past it.
    // Together with killed_child_mid_transition_entry (real process
    // termination + resume) this maps EVERY destructive boundary.
    #[test]
    fn q8_every_boundary_fault_is_deterministic_then_retry_or_resume_works() {
        // phase: 0=begin 1=preserve 2=park_and_place 3=commit_keys
        //        4=final_verify 5=rollback
        let matrix: [(FaultPoint, &str, u8); 17] = [
            (FaultPoint::BeforeJournalWrite, "before-journal-write", 0),
            (FaultPoint::AfterJournalWrite, "after-journal-write", 0),
            (FaultPoint::BeforePreserveCopy, "before-preserve-copy", 1),
            (FaultPoint::AfterPreserve, "after-preserve", 1),
            (
                FaultPoint::BeforePlacementVerify,
                "before-placement-verify",
                2,
            ),
            (FaultPoint::BeforePark, "before-park", 2),
            (FaultPoint::AfterPark, "after-park", 2),
            (FaultPoint::BeforePlace, "before-place", 2),
            (FaultPoint::AfterPlace, "after-place", 2),
            (FaultPoint::BeforeKeySet, "before-key-set", 3),
            (FaultPoint::AfterKeySet, "after-key-set", 3),
            (FaultPoint::BeforeKeyReadback, "before-key-readback", 3),
            (FaultPoint::AfterKeyReadback, "after-key-readback", 3),
            (FaultPoint::BeforeFinalOpen, "before-final-open", 4),
            (FaultPoint::AfterFinalOpen, "after-final-open", 4),
            (FaultPoint::BeforeRollbackMove, "before-rollback-move", 5),
            (FaultPoint::AfterRollback, "after-rollback", 5),
        ];
        for (point, name, phase) in matrix {
            let _fg = FaultGuard::acquire();
            let (_g, data) = fixture_data_dir(&format!("q8-{name}"));
            // Arm globally through a probe op on throwaway space (faults
            // are process-global; the probe only registers the fault).
            let scratch = tempfile::tempdir().unwrap();
            let probe = FamilyTransition::begin(scratch.path(), TransitionKind::Migration).unwrap();
            probe
                .arm_fault(point, FaultAction::ReturnError)
                .expect("arm in test context");
            drop(probe);

            let assert_fault = |err: &TransitionError, step: &str| match err {
                TransitionError::Fault(f) => assert!(
                    f.starts_with(name),
                    "fault {f:?} at {step}, expected prefix {name:?}"
                ),
                other => panic!("expected Fault({name}) at {step}, got {other:?}"),
            };

            match phase {
                0 => {
                    let err =
                        FamilyTransition::begin(&data, TransitionKind::Migration).unwrap_err();
                    assert_fault(&err, "begin");
                    reset_faults();
                    FamilyTransition::begin(&data, TransitionKind::Migration)
                        .expect("retry begin after fault removal");
                }
                1 => {
                    write_main(&data, b"q8-original");
                    let mut op = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
                    op.bind_destination(&[
                        ("medical.db", MemberRole::Main),
                        ("medical.db-wal", MemberRole::Wal),
                        ("medical.db-shm", MemberRole::Shm),
                    ])
                    .unwrap();
                    let err = op.preserve_original().unwrap_err();
                    assert_fault(&err, "preserve_original");
                    reset_faults();
                    op.preserve_original()
                        .expect("retry preserve (idempotent) after fault removal");
                }
                2 => {
                    let mut op = op_to_verified(&data, b"q8-original", b"q8-replacement");
                    let err = op.park_and_place().unwrap_err();
                    assert_fault(&err, "park_and_place");
                    reset_faults();
                    if name == "after-place" {
                        // The placement already completed before the fault
                        // fired; the valid next action is to CONTINUE the
                        // operation (key commit + final verify), not to
                        // re-place (dest exists — OperationExists refusal).
                        assert_eq!(
                            std::fs::read(data.join("medical.db")).unwrap(),
                            b"q8-replacement",
                            "after-place fault fired with the family placed"
                        );
                        let store = TestStore::new();
                        op.commit_keys(
                            &store,
                            "db-key",
                            None,
                            Some([0x01u8; 32]),
                            [0x02u8; 32],
                            KeyCommitPolicy::InstallIfAbsentOrEqual,
                        )
                        .expect("continue to key commit after after-place fault");
                        op.final_verify(&|_| Ok(()))
                            .expect("final verify after after-place fault");
                    } else {
                        // Same-process re-entry: require_stage is
                        // stage-ordered (>=) and the park/place loops are
                        // resume-aware (already-parked members are skipped).
                        op.park_and_place()
                            .expect("retry/resume park_and_place after fault removal");
                        assert_eq!(
                            std::fs::read(data.join("medical.db")).unwrap(),
                            b"q8-replacement"
                        );
                        assert_eq!(
                            std::fs::read(op.operation_dir().join("parked").join("medical.db"))
                                .unwrap(),
                            b"q8-original"
                        );
                    }
                }
                3 => {
                    let mut op = op_to_verified(&data, b"q8-original", b"q8-replacement");
                    op.park_and_place().unwrap();
                    let store = TestStore::new();
                    let err = op
                        .commit_keys(
                            &store,
                            "db-key",
                            None,
                            Some([0x01u8; 32]),
                            [0x02u8; 32],
                            KeyCommitPolicy::InstallIfAbsentOrEqual,
                        )
                        .unwrap_err();
                    assert_fault(&err, "commit_keys");
                    reset_faults();
                    // D6 safe retry: a fault may have PARTIALLY applied
                    // (set taken effect), so the retry re-admits against
                    // the CURRENT primary generation (readback/reconcile,
                    // never assume-unwritten). Stale admission is refused
                    // with PrimaryGenerationChanged by design.
                    let primary_now = store.stored("db-key");
                    op.commit_keys(
                        &store,
                        "db-key",
                        primary_now,
                        Some([0x01u8; 32]),
                        [0x02u8; 32],
                        KeyCommitPolicy::InstallIfAbsentOrEqual,
                    )
                    .expect("re-admitted commit_keys retry after fault removal");
                    assert_eq!(store.stored("db-key"), Some([0x02u8; 32]));
                }
                4 => {
                    let mut op = op_to_verified(&data, b"q8-original", b"q8-replacement");
                    op.park_and_place().unwrap();
                    let err = op.final_verify(&|_| Ok(())).unwrap_err();
                    assert_fault(&err, "final_verify");
                    reset_faults();
                    op.final_verify(&|_| Ok(()))
                        .expect("retry final_verify after fault removal");
                }
                5 => {
                    let mut op = op_to_verified(&data, b"q8-original", b"q8-replacement");
                    op.park_and_place().unwrap();
                    let err = op.rollback(None).unwrap_err();
                    assert_fault(&err, "rollback");
                    reset_faults();
                    if name == "after-rollback" {
                        // The rollback COMPLETED before the fault fired
                        // (lost-ACK shape): the dest already holds the
                        // original and the placed family is retained.
                        // Re-issuing rollback is correctly refused (the
                        // dest is no longer the recorded placed
                        // generation); the valid next action is a NEW
                        // operation on the reconciled directory.
                        assert_eq!(
                            std::fs::read(data.join("medical.db")).unwrap(),
                            b"q8-original",
                            "the completed rollback restored the original"
                        );
                        assert!(
                            op.operation_dir()
                                .join("rolled-back")
                                .join("medical.db")
                                .is_file()
                        );
                        FamilyTransition::begin(&data, TransitionKind::Migration)
                            .expect("a new operation on the reconciled dir works");
                    } else {
                        op.rollback(None)
                            .expect("retry rollback after fault removal");
                        assert_eq!(
                            std::fs::read(data.join("medical.db")).unwrap(),
                            b"q8-original",
                            "rollback restored the original family"
                        );
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    // ── Q8 (R3 repair): MEMBER-boundary seams. The park/place/rollback
    // loops iterate the DB/WAL/SHM family member-by-member; every
    // per-member rename/unlink/filesync and every flanking directory
    // fsync now has its own BEFORE+AFTER FaultPoint. These matrices arm
    // each member point on a THREE-member family (db+wal+shm), assert the
    // deterministic Err(Fault(name)) fired at the member boundary, then —
    // after fault removal — re-enter the interrupted step and prove the
    // retry reaches a fully coherent end state (every member accounted
    // for: replaced at the destination, original under parked/, nothing
    // duplicated, staging empty).
    const Q8M_ORIG_MAIN: &[u8] = b"q8m-orig-main";
    const Q8M_ORIG_WAL: &[u8] = b"q8m-orig-wal";
    const Q8M_ORIG_SHM: &[u8] = b"q8m-orig-shm";
    const Q8M_NEW_MAIN: &[u8] = b"q8m-new-main";
    const Q8M_NEW_WAL: &[u8] = b"q8m-new-wal";
    const Q8M_NEW_SHM: &[u8] = b"q8m-new-shm";

    /// Three-member family (db+wal+shm all live) bound, preserved, and a
    /// three-member replacement staged + verified.
    fn op_three_members_to_verified(data: &Path) -> FamilyTransition {
        std::fs::write(data.join("medical.db"), Q8M_ORIG_MAIN).unwrap();
        std::fs::write(data.join("medical.db-wal"), Q8M_ORIG_WAL).unwrap();
        std::fs::write(data.join("medical.db-shm"), Q8M_ORIG_SHM).unwrap();
        let mut op = FamilyTransition::begin(data, TransitionKind::Migration).expect("begin");
        op.bind_destination(&[
            ("medical.db", MemberRole::Main),
            ("medical.db-wal", MemberRole::Wal),
            ("medical.db-shm", MemberRole::Shm),
        ])
        .expect("bind");
        op.preserve_original().expect("preserve");
        std::fs::create_dir_all(op.replacement_dir()).unwrap();
        std::fs::write(op.replacement_dir().join("medical.db"), Q8M_NEW_MAIN).unwrap();
        std::fs::write(op.replacement_dir().join("medical.db-wal"), Q8M_NEW_WAL).unwrap();
        std::fs::write(op.replacement_dir().join("medical.db-shm"), Q8M_NEW_SHM).unwrap();
        op.record_replacement_member("medical.db", MemberRole::Main)
            .expect("record main");
        op.record_replacement_member("medical.db-wal", MemberRole::Wal)
            .expect("record wal");
        op.record_replacement_member("medical.db-shm", MemberRole::Shm)
            .expect("record shm");
        op.mark_replacement_verified().expect("verified");
        op
    }

    /// Full-family coherence: destination holds exactly the replacement
    /// bytes, parked/ holds exactly the original bytes, staging is empty.
    fn assert_three_member_coherence(op: &FamilyTransition, data: &Path) {
        assert_eq!(
            &std::fs::read(data.join("medical.db")).unwrap(),
            Q8M_NEW_MAIN
        );
        assert_eq!(
            &std::fs::read(data.join("medical.db-wal")).unwrap(),
            Q8M_NEW_WAL
        );
        assert_eq!(
            &std::fs::read(data.join("medical.db-shm")).unwrap(),
            Q8M_NEW_SHM
        );
        let parked = op.operation_dir().join("parked");
        assert_eq!(
            &std::fs::read(parked.join("medical.db")).unwrap(),
            Q8M_ORIG_MAIN
        );
        assert_eq!(
            &std::fs::read(parked.join("medical.db-wal")).unwrap(),
            Q8M_ORIG_WAL
        );
        assert_eq!(
            &std::fs::read(parked.join("medical.db-shm")).unwrap(),
            Q8M_ORIG_SHM
        );
        for name in ["medical.db", "medical.db-wal", "medical.db-shm"] {
            assert!(
                !op.replacement_dir().join(name).exists(),
                "staging must be empty after placement: {name}"
            );
        }
    }

    fn assert_rollback_coherence(op: &FamilyTransition, data: &Path) {
        assert_eq!(
            &std::fs::read(data.join("medical.db")).unwrap(),
            Q8M_ORIG_MAIN
        );
        assert_eq!(
            &std::fs::read(data.join("medical.db-wal")).unwrap(),
            Q8M_ORIG_WAL
        );
        assert_eq!(
            &std::fs::read(data.join("medical.db-shm")).unwrap(),
            Q8M_ORIG_SHM
        );
        let retained = op.operation_dir().join("rolled-back");
        assert_eq!(
            &std::fs::read(retained.join("medical.db")).unwrap(),
            Q8M_NEW_MAIN
        );
        assert_eq!(
            &std::fs::read(retained.join("medical.db-wal")).unwrap(),
            Q8M_NEW_WAL
        );
        assert_eq!(
            &std::fs::read(retained.join("medical.db-shm")).unwrap(),
            Q8M_NEW_SHM
        );
        // The initial recovery point is never deleted.
        let original = op.operation_dir().join("original");
        assert_eq!(
            &std::fs::read(original.join("medical.db")).unwrap(),
            Q8M_ORIG_MAIN
        );
    }

    #[test]
    fn q8_member_boundary_matrix_multi_member_is_deterministic_then_resumable() {
        // phase 0: full three-member park/place drive; phase 1: the
        // disposable zero-length sidecar unlink class; phase 2: rollback
        // member boundaries.
        let matrix: Vec<(FaultPoint, &str, u8)> = vec![
            (
                FaultPoint::BeforeParkMemberRename(0),
                "park-member-rename",
                0,
            ),
            (
                FaultPoint::AfterParkMemberRename(0),
                "park-member-rename",
                0,
            ),
            (
                FaultPoint::BeforeParkMemberRename(1),
                "park-member-rename",
                0,
            ),
            (
                FaultPoint::AfterParkMemberRename(1),
                "park-member-rename",
                0,
            ),
            (
                FaultPoint::BeforeParkMemberRename(2),
                "park-member-rename",
                0,
            ),
            (
                FaultPoint::AfterParkMemberRename(2),
                "park-member-rename",
                0,
            ),
            (
                FaultPoint::BeforeDirSyncParkParked,
                "dirsync-park-parked",
                0,
            ),
            (FaultPoint::AfterDirSyncParkParked, "dirsync-park-parked", 0),
            (FaultPoint::BeforeDirSyncParkData, "dirsync-park-data", 0),
            (FaultPoint::AfterDirSyncParkData, "dirsync-park-data", 0),
            (
                FaultPoint::BeforePlaceMemberFileSync(0),
                "place-member-filesync",
                0,
            ),
            (
                FaultPoint::AfterPlaceMemberFileSync(0),
                "place-member-filesync",
                0,
            ),
            (
                FaultPoint::BeforePlaceMemberFileSync(1),
                "place-member-filesync",
                0,
            ),
            (
                FaultPoint::AfterPlaceMemberFileSync(1),
                "place-member-filesync",
                0,
            ),
            (
                FaultPoint::BeforePlaceMemberFileSync(2),
                "place-member-filesync",
                0,
            ),
            (
                FaultPoint::AfterPlaceMemberFileSync(2),
                "place-member-filesync",
                0,
            ),
            (
                FaultPoint::BeforePlaceMemberRename(0),
                "place-member-rename",
                0,
            ),
            (
                FaultPoint::AfterPlaceMemberRename(0),
                "place-member-rename",
                0,
            ),
            (
                FaultPoint::BeforePlaceMemberRename(1),
                "place-member-rename",
                0,
            ),
            (
                FaultPoint::AfterPlaceMemberRename(1),
                "place-member-rename",
                0,
            ),
            (
                FaultPoint::BeforePlaceMemberRename(2),
                "place-member-rename",
                0,
            ),
            (
                FaultPoint::AfterPlaceMemberRename(2),
                "place-member-rename",
                0,
            ),
            (FaultPoint::BeforeDirSyncPlaceData, "dirsync-place-data", 0),
            (FaultPoint::AfterDirSyncPlaceData, "dirsync-place-data", 0),
            (FaultPoint::BeforeDirSyncPlaceOp, "dirsync-place-op", 0),
            (FaultPoint::AfterDirSyncPlaceOp, "dirsync-place-op", 0),
            // Disposable zero-length sidecar unlinks (wal ordinal 1, shm
            // ordinal 2; absent at bind, reappeared zero-length).
            (
                FaultPoint::BeforeParkMemberUnlink(1),
                "park-member-unlink",
                1,
            ),
            (
                FaultPoint::AfterParkMemberUnlink(1),
                "park-member-unlink",
                1,
            ),
            (
                FaultPoint::BeforeParkMemberUnlink(2),
                "park-member-unlink",
                1,
            ),
            (
                FaultPoint::AfterParkMemberUnlink(2),
                "park-member-unlink",
                1,
            ),
            // Rollback member boundaries.
            (
                FaultPoint::BeforeRollbackRetainRename(0),
                "rollback-retain-rename",
                2,
            ),
            (
                FaultPoint::AfterRollbackRetainRename(0),
                "rollback-retain-rename",
                2,
            ),
            (
                FaultPoint::BeforeRollbackRetainRename(1),
                "rollback-retain-rename",
                2,
            ),
            (
                FaultPoint::AfterRollbackRetainRename(1),
                "rollback-retain-rename",
                2,
            ),
            (
                FaultPoint::BeforeRollbackRetainRename(2),
                "rollback-retain-rename",
                2,
            ),
            (
                FaultPoint::AfterRollbackRetainRename(2),
                "rollback-retain-rename",
                2,
            ),
            (
                FaultPoint::BeforeRollbackRestoreCopy(0),
                "rollback-restore-copy",
                2,
            ),
            (
                FaultPoint::AfterRollbackRestoreCopy(0),
                "rollback-restore-copy",
                2,
            ),
            (
                FaultPoint::BeforeRollbackRestoreCopy(1),
                "rollback-restore-copy",
                2,
            ),
            (
                FaultPoint::AfterRollbackRestoreCopy(1),
                "rollback-restore-copy",
                2,
            ),
            (
                FaultPoint::BeforeRollbackRestoreCopy(2),
                "rollback-restore-copy",
                2,
            ),
            (
                FaultPoint::AfterRollbackRestoreCopy(2),
                "rollback-restore-copy",
                2,
            ),
            (
                FaultPoint::BeforeRollbackRestoreSync(0),
                "rollback-restore-sync",
                2,
            ),
            (
                FaultPoint::AfterRollbackRestoreSync(0),
                "rollback-restore-sync",
                2,
            ),
            (
                FaultPoint::BeforeRollbackRestoreSync(1),
                "rollback-restore-sync",
                2,
            ),
            (
                FaultPoint::AfterRollbackRestoreSync(1),
                "rollback-restore-sync",
                2,
            ),
            (
                FaultPoint::BeforeRollbackRestoreSync(2),
                "rollback-restore-sync",
                2,
            ),
            (
                FaultPoint::AfterRollbackRestoreSync(2),
                "rollback-restore-sync",
                2,
            ),
            (
                FaultPoint::BeforeDirSyncRollbackData,
                "dirsync-rollback-data",
                2,
            ),
            (
                FaultPoint::AfterDirSyncRollbackData,
                "dirsync-rollback-data",
                2,
            ),
            (
                FaultPoint::BeforeDirSyncRollbackRetained,
                "dirsync-rollback-retained",
                2,
            ),
            (
                FaultPoint::AfterDirSyncRollbackRetained,
                "dirsync-rollback-retained",
                2,
            ),
        ];
        for (idx, (point, name, phase)) in matrix.into_iter().enumerate() {
            let _fg = FaultGuard::acquire();
            let (_g, data) = fixture_data_dir(&format!("q8m-{idx}"));
            let scratch = tempfile::tempdir().unwrap();
            let probe = FamilyTransition::begin(scratch.path(), TransitionKind::Migration).unwrap();
            probe
                .arm_fault(point, FaultAction::ReturnError)
                .expect("arm in test context");
            drop(probe);

            match phase {
                0 => {
                    let mut op = op_three_members_to_verified(&data);
                    let err = op.park_and_place().unwrap_err();
                    assert!(
                        matches!(&err, TransitionError::Fault(f) if f.starts_with(name)),
                        "entry {idx}: expected Fault({name}) mid park/place, got {err:?}"
                    );
                    reset_faults();
                    op.park_and_place().unwrap_or_else(|e| {
                        panic!("entry {idx} ({name}): member-boundary resume failed: {e:?}")
                    });
                    assert_three_member_coherence(&op, &data);
                    let store = TestStore::new();
                    op.commit_keys(
                        &store,
                        "db-key",
                        None,
                        Some([0x01u8; 32]),
                        [0x02u8; 32],
                        KeyCommitPolicy::InstallIfAbsentOrEqual,
                    )
                    .unwrap_or_else(|e| panic!("entry {idx} ({name}): commit after resume: {e:?}"));
                    op.final_verify(&|_| Ok(()))
                        .unwrap_or_else(|e| panic!("entry {idx} ({name}): final verify: {e:?}"));
                }
                1 => {
                    // Absent-at-bind sidecars that reappear ZERO-length are
                    // disposable artifacts of our own read-only opens; the
                    // park loop unlinks them — that unlink is a member
                    // boundary with its own seams.
                    std::fs::write(data.join("medical.db"), Q8M_ORIG_MAIN).unwrap();
                    let mut op = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
                    op.bind_destination(&[
                        ("medical.db", MemberRole::Main),
                        ("medical.db-wal", MemberRole::Wal),
                        ("medical.db-shm", MemberRole::Shm),
                    ])
                    .unwrap();
                    op.preserve_original().unwrap();
                    std::fs::create_dir_all(op.replacement_dir()).unwrap();
                    std::fs::write(op.replacement_dir().join("medical.db"), Q8M_NEW_MAIN).unwrap();
                    op.record_replacement_member("medical.db", MemberRole::Main)
                        .unwrap();
                    op.mark_replacement_verified().unwrap();
                    std::fs::write(data.join("medical.db-wal"), b"").unwrap();
                    std::fs::write(data.join("medical.db-shm"), b"").unwrap();
                    let err = op.park_and_place().unwrap_err();
                    assert!(
                        matches!(&err, TransitionError::Fault(f) if f.starts_with(name)),
                        "entry {idx}: expected Fault({name}) at disposable unlink, got {err:?}"
                    );
                    // The main was parked BEFORE the sidecar unlink boundary
                    // was reached (park iterates db, wal, shm in order), so
                    // the live main is already under parked/ — untouched
                    // means "moved intact", not "still live".
                    let parked_main = std::fs::read(
                        op.operation_dir().join("parked").join("medical.db"),
                    )
                    .unwrap_or_else(|e| {
                        panic!(
                            "entry {idx}: parked main unreadable after sidecar-unlink fault: {e:?}"
                        )
                    });
                    assert_eq!(&parked_main, Q8M_ORIG_MAIN);
                    reset_faults();
                    op.park_and_place().unwrap_or_else(|e| {
                        panic!("entry {idx} ({name}): resume after unlink fault: {e:?}")
                    });
                    assert_eq!(
                        &std::fs::read(data.join("medical.db")).unwrap(),
                        Q8M_NEW_MAIN
                    );
                    assert!(!data.join("medical.db-wal").exists());
                    assert!(!data.join("medical.db-shm").exists());
                }
                2 => {
                    let mut op = op_three_members_to_verified(&data);
                    op.park_and_place().unwrap();
                    let err = op.rollback(None).unwrap_err();
                    assert!(
                        matches!(&err, TransitionError::Fault(f) if f.starts_with(name)),
                        "entry {idx}: expected Fault({name}) mid rollback, got {err:?}"
                    );
                    reset_faults();
                    op.rollback(None).unwrap_or_else(|e| {
                        panic!("entry {idx} ({name}): rollback resume failed: {e:?}")
                    });
                    assert_rollback_coherence(&op, &data);
                }
                _ => unreachable!(),
            }
        }
    }

    /// The restore-loop defensive unlink is reached deterministically by
    /// re-entering rollback after a fault BETWEEN the copy and the filesync
    /// of a member: the retry finds the half-restored member at the
    /// destination and must remove it before re-copying.
    #[test]
    fn q8_rollback_restore_unlink_boundary_is_reachable_and_deterministic() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("q8m-restore-unlink");
        let mut op = op_three_members_to_verified(&data);
        op.park_and_place().unwrap();
        // Phase 1: die between the member-0 copy and its filesync.
        let scratch = tempfile::tempdir().unwrap();
        let probe = FamilyTransition::begin(scratch.path(), TransitionKind::Migration).unwrap();
        probe
            .arm_fault(
                FaultPoint::AfterRollbackRestoreCopy(0),
                FaultAction::ReturnError,
            )
            .unwrap();
        drop(probe);
        let err = op.rollback(None).unwrap_err();
        assert!(matches!(&err, TransitionError::Fault(f) if *f == "rollback-restore-copy"));
        reset_faults();
        // The half-restored member IS at the destination now.
        assert_eq!(
            &std::fs::read(data.join("medical.db")).unwrap(),
            Q8M_ORIG_MAIN
        );
        // Phase 2: the retry's remove of that half-restored member is the
        // BEFORE-seam under test.
        let probe = FamilyTransition::begin(scratch.path(), TransitionKind::Migration).unwrap();
        probe
            .arm_fault(
                FaultPoint::BeforeRollbackRestoreUnlink(0),
                FaultAction::ReturnError,
            )
            .unwrap();
        drop(probe);
        let err = op.rollback(None).unwrap_err();
        assert!(
            matches!(&err, TransitionError::Fault(f) if *f == "rollback-restore-unlink"),
            "expected the restore-loop member unlink seam to fire, got {err:?}"
        );
        reset_faults();
        op.rollback(None).expect("retry rollback completes");
        assert_rollback_coherence(&op, &data);
    }

    /// Headline multi-member interruption/reentry proof: interrupt BETWEEN
    /// member renames mid-park (db parked, wal/shm still live), re-enter,
    /// then interrupt BETWEEN member renames mid-place (new db placed,
    /// wal/shm parked, staged wal/shm untouched), re-enter again, and land
    /// in a fully coherent state — every member accounted for exactly once.
    #[test]
    fn q8_mid_member_interruption_reentry_is_coherent_and_retry_completes() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("q8m-midloop");
        let mut op = op_three_members_to_verified(&data);
        let scratch = tempfile::tempdir().unwrap();
        // Interrupt after the FIRST member (main) is parked.
        let probe = FamilyTransition::begin(scratch.path(), TransitionKind::Migration).unwrap();
        probe
            .arm_fault(
                FaultPoint::AfterParkMemberRename(0),
                FaultAction::ReturnError,
            )
            .unwrap();
        drop(probe);
        let err = op.park_and_place().unwrap_err();
        assert!(matches!(&err, TransitionError::Fault(f) if *f == "park-member-rename"));
        // Exact intermediate state: main parked (moved intact), wal/shm
        // still live.
        let parked = op.operation_dir().join("parked");
        assert_eq!(
            &std::fs::read(parked.join("medical.db")).unwrap(),
            Q8M_ORIG_MAIN
        );
        assert!(!data.join("medical.db").exists());
        assert_eq!(
            &std::fs::read(data.join("medical.db-wal")).unwrap(),
            Q8M_ORIG_WAL
        );
        assert_eq!(
            &std::fs::read(data.join("medical.db-shm")).unwrap(),
            Q8M_ORIG_SHM
        );
        reset_faults();
        // Re-entry completes the park and interrupts BETWEEN place renames
        // (after the new main is placed, before wal/shm).
        let probe = FamilyTransition::begin(scratch.path(), TransitionKind::Migration).unwrap();
        probe
            .arm_fault(
                FaultPoint::AfterPlaceMemberRename(0),
                FaultAction::ReturnError,
            )
            .unwrap();
        drop(probe);
        let err = op.park_and_place().unwrap_err();
        assert!(matches!(&err, TransitionError::Fault(f) if *f == "place-member-rename"));
        // Exact intermediate state: new main placed, originals fully
        // parked, staged wal/shm untouched.
        assert_eq!(
            &std::fs::read(data.join("medical.db")).unwrap(),
            Q8M_NEW_MAIN
        );
        assert!(!data.join("medical.db-wal").exists());
        assert!(!data.join("medical.db-shm").exists());
        assert_eq!(
            &std::fs::read(parked.join("medical.db-wal")).unwrap(),
            Q8M_ORIG_WAL
        );
        assert_eq!(
            &std::fs::read(parked.join("medical.db-shm")).unwrap(),
            Q8M_ORIG_SHM
        );
        assert!(op.replacement_dir().join("medical.db-wal").is_file());
        assert!(op.replacement_dir().join("medical.db-shm").is_file());
        reset_faults();
        // Second re-entry lands fully coherent and the operation completes.
        op.park_and_place()
            .expect("second re-entry completes placement");
        assert_three_member_coherence(&op, &data);
        let store = TestStore::new();
        op.commit_keys(
            &store,
            "db-key",
            None,
            Some([0x01u8; 32]),
            [0x02u8; 32],
            KeyCommitPolicy::InstallIfAbsentOrEqual,
        )
        .expect("commit after mid-member re-entries");
        // File-only rollback after KeyCommitted must refuse so primary key and
        // restored files can never diverge; key-aware rollback restores both.
        assert!(
            op.rollback(Some("file-only attempt")).is_err(),
            "file-only rollback must refuse after KeyCommitted"
        );
        let outcome = op
            .rollback_with_secrets(Some("post-commit change of plans"), &store, "db-key", None)
            .expect("key-aware rollback");
        assert_eq!(outcome.replacement_retained.len(), 3);
        assert_rollback_coherence(&op, &data);
        assert_eq!(
            store.secret_get("db-key").unwrap(),
            Some([0x01u8; 32]),
            "primary key must be restored coherently with the original files"
        );
    }

    // ── Q9: an initial failure cannot mask a rollback failure. The
    // returned error keeps the ROLLBACK category; the journal durably
    // records BOTH causes; both candidate families are retained.
    #[test]
    fn q9_initial_failure_cannot_mask_rollback_failure() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("q9-compound");
        let mut op = op_to_verified(&data, b"q9-old", b"q9-new");
        op.park_and_place().unwrap();
        let op_dir = op.operation_dir().to_path_buf();
        // Corrupt the PRESERVED ORIGINAL so rollback itself fails at the
        // byte-verify step while a caller-recorded initial cause exists.
        std::fs::write(op.original_dir().join("medical.db"), b"corrupted-original").unwrap();
        let err = op.rollback(Some("initial placement failure: disk full"));
        assert!(
            matches!(err, Err(TransitionError::MemberChanged(_))),
            "the ROLLBACK failure category must surface unmasked: {err:?}"
        );
        // BOTH causes durably recorded in the journal.
        let journal = std::fs::read_to_string(op_dir.join(JOURNAL_FILE_NAME)).unwrap();
        assert!(
            journal.contains("initial placement failure"),
            "the initial cause is retained: {journal}"
        );
        assert!(
            journal.contains("rollback failed"),
            "the rollback failure is recorded: {journal}"
        );
        assert_eq!(op.disposition(), "needs-reconciliation");
        // Nothing masked, nothing destroyed: the placed family is intact
        // and the (corrupted) preserved original is retained for
        // reconciliation — both candidates survive.
        assert_eq!(std::fs::read(data.join("medical.db")).unwrap(), b"q9-new");
        assert!(op_dir.join("original").join("medical.db").is_file());
    }

    // ── Q9: a REAL OS errno through the rollback retain/cleanup path
    // (not a triggered stage fault) must surface deterministically as
    // the unmasked Io category, land needs-reconciliation, and retain
    // BOTH candidates with the live destination untouched.
    #[test]
    fn q9_rollback_cleanup_failure_surfaces_real_os_errno_and_retains_both() {
        let _fg = FaultGuard::acquire();
        let (_g, data) = fixture_data_dir("q9-errno");
        let mut op = op_to_verified(&data, b"q9-old", b"q9-new");
        op.park_and_place().unwrap();
        // Hostile artifact: a DIRECTORY where the retain step expects
        // remove-file-then-rename of a file. remove_file on a directory
        // fails with a REAL platform errno (EISDIR/EPERM), exercising
        // the actual cleanup error path rather than a triggered fault.
        let hostile = op.operation_dir().join("rolled-back").join("medical.db");
        std::fs::create_dir_all(&hostile).unwrap();
        let err = op.rollback(None).unwrap_err();
        assert!(
            matches!(err, TransitionError::Io(_, _)),
            "the REAL OS errno must surface unmasked as Io: {err:?}"
        );
        let msg = format!("{err}");
        assert!(
            msg.contains("rolled-back"),
            "the failing member path is named: {msg}"
        );
        assert!(
            msg.contains("os error"),
            "the underlying OS errno is propagated: {msg}"
        );
        assert_eq!(op.disposition(), "needs-reconciliation");
        // The live destination still holds the placed family untouched
        // (inputs were verified before any move), and the preserved
        // original is retained — both candidates survive a cleanup
        // failure.
        assert_eq!(
            std::fs::read(data.join("medical.db")).unwrap(),
            b"q9-new",
            "placed family intact at the destination"
        );
        assert!(op.original_dir().join("medical.db").is_file());
    }

    #[test]
    fn safe_member_relative_rejects_prefix_root_and_traversal() {
        for bad in [
            "",
            ".",
            "..",
            "../medical.db",
            "recordings/../medical.db",
            "recordings/./a.enc",
            "/etc/passwd",
            "\\Windows\\System32",
            "C:medical.db",
            "C:/medical.db",
            "d:recordings/a.enc",
        ] {
            assert!(
                safe_member_relative(bad).is_err(),
                "expected safe_member_relative to reject {bad:?}"
            );
        }
        for good in ["medical.db", "recordings/a.enc", "config/keys.json"] {
            assert!(
                safe_member_relative(good).is_ok(),
                "expected safe_member_relative to accept {good:?}"
            );
        }
    }

    #[test]
    fn commit_wipe_marks_wipe_transition_terminal_and_clears_nonterminal_list() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("medical.db"), b"encrypted-db").unwrap();

        let mut op = FamilyTransition::begin(&data, TransitionKind::Wipe).unwrap();
        op.bind_destination(&[
            ("medical.db", MemberRole::Main),
            ("medical.db-wal", MemberRole::Wal),
            ("medical.db-shm", MemberRole::Shm),
        ])
        .unwrap();
        op.preserve_original().unwrap();
        assert_eq!(find_nonterminal_transitions(&data).unwrap().len(), 1);

        std::fs::remove_file(data.join("medical.db")).unwrap();
        op.commit_wipe().expect("commit_wipe succeeds");
        assert_eq!(op.stage(), Stage::FinalVerified);
        assert_eq!(op.disposition(), "committed");
        assert!(
            find_nonterminal_transitions(&data).unwrap().is_empty(),
            "committed wipe must leave zero nonterminal transitions"
        );

        // Non-wipe transition must reject commit_wipe.
        let mut non_wipe = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
        non_wipe
            .bind_destination(&[("medical.db", MemberRole::Main)])
            .unwrap();
        non_wipe.preserve_original().unwrap();
        assert!(non_wipe.commit_wipe().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_rejected_by_bind_destination_and_park_and_place() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();

        // 1. Dangling symlink at medical.db-wal during bind_destination must
        // fail with SymlinkMember rather than being treated as absent.
        let dangling_target = dir.path().join("does-not-exist");
        std::fs::write(data.join("medical.db"), b"real-main").unwrap();
        std::os::unix::fs::symlink(&dangling_target, data.join("medical.db-wal")).unwrap();

        let mut op1 = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
        let err = op1
            .bind_destination(&[
                ("medical.db", MemberRole::Main),
                ("medical.db-wal", MemberRole::Wal),
                ("medical.db-shm", MemberRole::Shm),
            ])
            .expect_err("dangling symlink must be rejected at bind_destination");
        assert!(
            matches!(err, TransitionError::SymlinkMember(_)),
            "expected SymlinkMember, got: {err:?}"
        );
        std::fs::remove_file(data.join("medical.db-wal")).unwrap();

        // 2. Dangling symlink appearing at absent-at-admission medical.db-wal
        // before park_and_place must fail with SymlinkMember in
        // verify_bound_destination_unchanged / park_and_place.
        let mut op2 = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
        op2.bind_destination(&[
            ("medical.db", MemberRole::Main),
            ("medical.db-wal", MemberRole::Wal),
            ("medical.db-shm", MemberRole::Shm),
        ])
        .unwrap();
        op2.preserve_original().unwrap();
        std::fs::create_dir_all(op2.replacement_dir()).unwrap();
        std::fs::write(op2.replacement_dir().join("medical.db"), b"new-main").unwrap();
        op2.record_replacement_member("medical.db", MemberRole::Main)
            .unwrap();
        op2.mark_replacement_verified().unwrap();

        std::os::unix::fs::symlink(&dangling_target, data.join("medical.db-wal")).unwrap();
        let err2 = op2
            .park_and_place()
            .expect_err("dangling symlink appearing before park_and_place must be rejected");
        assert!(
            matches!(err2, TransitionError::SymlinkMember(_)),
            "expected SymlinkMember, got: {err2:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sync_file_durable_falls_back_from_enotsup_and_fails_closed_on_eio() {
        let mut fsync_called = false;
        sync_file_with(
            || Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
            || {
                fsync_called = true;
                Ok(())
            },
        )
        .expect("ENOTSUP from F_FULLFSYNC must fall back to POSIX fsync");
        assert!(fsync_called);

        let err = sync_file_with(
            || Err(std::io::Error::from_raw_os_error(libc::EIO)),
            || panic!("real EIO must not fall back"),
        )
        .expect_err("EIO must propagate");
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        let err2 = sync_file_with(
            || Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
            || Err(std::io::Error::from_raw_os_error(libc::EIO)),
        )
        .expect_err("fsync EIO must propagate");
        assert_eq!(err2.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn temp_file_guard_unlinks_unless_disarmed() {
        let dir = tempfile::tempdir().unwrap();
        let leaked = dir.path().join("leaked.new");
        std::fs::write(&leaked, b"partial").unwrap();
        {
            let _guard = TempFileGuard::new(leaked.clone());
        }
        assert!(!leaked.exists(), "armed guard must unlink temp on drop");

        let kept = dir.path().join("kept.new");
        std::fs::write(&kept, b"complete").unwrap();
        {
            let mut guard = TempFileGuard::new(kept.clone());
            guard.disarm();
        }
        assert!(kept.exists(), "disarmed guard must preserve file");
    }
}
