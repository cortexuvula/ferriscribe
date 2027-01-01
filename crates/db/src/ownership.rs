//! Data-directory ownership leases (A/DB07, DB-safety plan 2026-11-05).
//!
//! FerriScribe has several processes that touch the canonical data
//! directory (`rust-medical-assistant/`): the desktop app, the
//! `ferriscribe-backup` sidecar, and future maintenance/restore tooling.
//! Before this module existed, nothing excluded a second full app
//! instance from the window between process start and the Tauri
//! single-instance plugin — a window in which `AppState::initialize`
//! already creates keys, migrates the DB and runs destructive sweeps
//! (DB-07).
//!
//! ## Contract
//!
//! An OS file lock (`flock`/`LockFileEx` via `fs2`) on
//! `<data-dir>/.ferriscribe.lock` implements three access modes:
//!
//! | Mode                   | Lock      | Taken by                          |
//! |------------------------|-----------|-----------------------------------|
//! | [`LeaseMode::AppOwner`]| exclusive | the full app, for the whole runtime |
//! | [`LeaseMode::ExclusiveMaintenance`] | exclusive | migration/restore tooling, only while the app is closed |
//! | [`LeaseMode::BackupReader`] | shared | the backup sidecar's read/snapshot paths |
//!
//! Rules (the interface contract later stages consume):
//!
//! 1. **Ownership precedes initialization.** The app acquires the
//!    exclusive lease BEFORE any keychain lookup/creation,
//!    `AppState::initialize`, migration or sweep. A launch that cannot
//!    get the lease must not perform any of those steps.
//! 2. **App owner and exclusive maintenance are the same exclusivity
//!    class**: they can never coexist. Backup readers may coexist with
//!    each other but never with an exclusive holder.
//! 3. **Process death releases the lease.** The lock lives on an open
//!    file descriptor; the OS drops it when the process dies. No PID
//!    files, no manual cleanup after a crash.
//! 4. **Canonical identity.** The lock path is derived from the
//!    canonicalized data directory, so alias paths (symlinks, `/var`
//!    vs `/private/var`) cannot bypass exclusion. Independent data
//!    directories hold independent leases.
//! 5. **Lock ordering.** The data-directory lease is ALWAYS acquired
//!    before, and released after, any finer-grained lock (e.g. the
//!    backup job lock). Never hold the lease-acquisition path while
//!    waiting on another lock.
//! 6. **This is advisory.** Only cooperating FerriScribe binaries obey
//!    it. Old installed binaries and foreign SQLite tools do not;
//!    release/maintenance preflight and the D-stage connection guards
//!    remain necessary (explicitly retained D2 integration gate).
//!
//! The OCR delegate shell (`lib.rs::delegate_capture_ocr`) deliberately
//! does NOT take any lease: it never initializes AppState and must never
//! steal or destroy the real owner's lease.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use fs2::FileExt;
use thiserror::Error;

/// Name of the lock file inside the data directory.
pub const LOCK_FILE_NAME: &str = ".ferriscribe.lock";

/// Access mode of a [`DataDirLease`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseMode {
    /// The full app: exclusive, held for the whole process runtime.
    AppOwner,
    /// Destructive file-family maintenance (migration/restore): exclusive,
    /// only valid while the app is closed.
    ExclusiveMaintenance,
    /// Non-initializing reads/snapshots by the backup sidecar: shared.
    BackupReader,
}

impl LeaseMode {
    fn is_exclusive(self) -> bool {
        matches!(self, LeaseMode::AppOwner | LeaseMode::ExclusiveMaintenance)
    }
}

/// Typed failure categories for lease acquisition.
#[derive(Debug, Error)]
pub enum OwnershipError {
    /// Another process already holds an incompatible lease (an exclusive
    /// holder exists, or an exclusive request met any holder).
    #[error("the data directory is already owned by another FerriScribe process")]
    AlreadyHeld,
    /// A read-only/shared acquisition was asked for a data directory that
    /// does not exist. Readers must never conjure a data directory.
    #[error("data directory does not exist")]
    DataDirMissing(PathBuf),
    /// The data directory could not be canonicalized (it could not be
    /// created, or is not accessible).
    #[error("cannot canonicalize data directory for lease: {1}")]
    Canonicalize(PathBuf, #[source] std::io::Error),
    /// The lock file could not be opened or locked.
    #[error("cannot acquire data directory lease: {1}")]
    Io(PathBuf, #[source] std::io::Error),
}

/// An owned data-directory lease. Dropping it (or process death) releases
/// the OS lock.
#[derive(Debug)]
pub struct DataDirLease {
    _file: std::fs::File,
    mode: LeaseMode,
    canonical_dir: PathBuf,
}

/// An owned `'static` proof witness minted exclusively from a held
/// [`DataDirLease`]. Allows async callers (such as `spawn_blocking` workers
/// while `AppState` holds the live lease) to pass verified canonical-directory
/// ownership across threads without cloning or dropping the underlying OS lock.
#[derive(Debug, Clone)]
pub struct DataDirOwnershipToken {
    canonical_dir: PathBuf,
}

impl DataDirOwnershipToken {
    /// The canonical data directory covered by the originating lease.
    pub fn canonical_dir(&self) -> &Path {
        &self.canonical_dir
    }
}

impl DataDirLease {
    /// The mode this lease was acquired under.
    pub fn mode(&self) -> LeaseMode {
        self.mode
    }

    /// The canonical data directory this lease covers.
    pub fn canonical_dir(&self) -> &Path {
        &self.canonical_dir
    }

    /// Mint an owned `'static` ownership token proving this lease covers
    /// `self.canonical_dir()`. The caller must keep `self` alive for the
    /// duration of any blocking work using the returned token.
    pub fn ownership_token(&self) -> DataDirOwnershipToken {
        DataDirOwnershipToken {
            canonical_dir: self.canonical_dir.clone(),
        }
    }

    /// Duplicate the actual locked description for the native lifetime probe.
    /// Closing the lease must not unlock a description still owned by a worker.
    /// Absent from default builds; acquisition and close-only Drop are unchanged.
    #[cfg(all(unix, feature = "synthetic-native"))]
    pub fn qualification_descriptor(&self) -> std::io::Result<std::fs::File> {
        self._file.try_clone()
    }
}

/// Path of the lock file for `data_dir` (canonicalized first).
fn lock_path_for(data_dir: &Path) -> Result<PathBuf, OwnershipError> {
    // Canonicalize so alias paths (symlinks such as /var → /private/var on
    // macOS) map to the same lock file and cannot bypass exclusion. Fails
    // when the directory does not exist — callers decide whether creating
    // it is legitimate (exclusive holders may; readers may not).
    let canonical = std::fs::canonicalize(data_dir)
        .map_err(|e| OwnershipError::Canonicalize(data_dir.to_path_buf(), e))?;
    Ok(canonical.join(LOCK_FILE_NAME))
}

/// Map a failed `try_lock_*` to the typed categories. fs2 surfaces a held
/// lock as `ErrorKind::WouldBlock` on every supported platform.
fn map_lock_err(lock_path: PathBuf, e: std::io::Error) -> OwnershipError {
    if e.kind() == std::io::ErrorKind::WouldBlock {
        OwnershipError::AlreadyHeld
    } else {
        OwnershipError::Io(lock_path, e)
    }
}

/// Try to acquire the EXCLUSIVE lease (app owner or maintenance) on
/// `data_dir`, creating the directory and lock file if needed.
///
/// Returns [`OwnershipError::AlreadyHeld`] without blocking when any
/// incompatible holder exists. This is the acquisition the app's `run()`
/// must complete BEFORE keychain access, `AppState::initialize`,
/// migrations or sweeps (DB-07).
fn open_lock_file_nofollow(lock_path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(lock_path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "lock file entry is not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = std::fs::symlink_metadata(lock_path)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing symlinked or non-regular lock file",
            ));
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
    }
}

pub fn try_acquire_exclusive(
    data_dir: &Path,
    mode: LeaseMode,
) -> Result<DataDirLease, OwnershipError> {
    debug_assert!(
        mode.is_exclusive(),
        "try_acquire_exclusive requires an exclusive mode"
    );
    // Creating the data directory is an initialization act — legitimate
    // only for exclusive holders (the app first launch, maintenance).
    std::fs::create_dir_all(data_dir).map_err(|e| OwnershipError::Io(data_dir.to_path_buf(), e))?;
    let lock_path = lock_path_for(data_dir)?;
    let file = open_lock_file_nofollow(&lock_path)
        .map_err(|e| OwnershipError::Io(lock_path.clone(), e))?;
    file.try_lock_exclusive()
        .map_err(|e| map_lock_err(lock_path.clone(), e))?;
    Ok(DataDirLease {
        _file: file,
        mode,
        canonical_dir: lock_path
            .parent()
            .expect("lock path always has a parent")
            .to_path_buf(),
    })
}

/// Try to acquire the SHARED backup-reader lease on an EXISTING
/// `data_dir`. Never creates the data directory or its lock file's parent;
/// a missing directory is [`OwnershipError::DataDirMissing`] — a reader
/// must not conjure a clinical source tree into existence. (The empty
/// lock file itself is created if absent; it carries no clinical data.)
pub fn try_acquire_shared(data_dir: &Path) -> Result<DataDirLease, OwnershipError> {
    let lock_path = lock_path_for(data_dir).map_err(|err| match err {
        // Canonicalize fails for a missing dir — classify it precisely.
        OwnershipError::Canonicalize(p, _) => OwnershipError::DataDirMissing(p),
        other => other,
    })?;
    let file = open_lock_file_nofollow(&lock_path)
        .map_err(|e| OwnershipError::Io(lock_path.clone(), e))?;
    file.try_lock_shared()
        .map_err(|e| map_lock_err(lock_path.clone(), e.into()))?;
    Ok(DataDirLease {
        _file: file,
        mode: LeaseMode::BackupReader,
        canonical_dir: lock_path
            .parent()
            .expect("lock path always has a parent")
            .to_path_buf(),
    })
}

// ─────────────────────────────────────────────────────────────────────
// Artifact guard (Stage02 B1a, DB-safety plan 2026-11-05)
//
// The data-directory lease (above) answers "who may touch this data
// directory at all". The artifact guard answers a finer question:
// "who is reading (capturing) or mutating (publishing/replacing/
// unlinking) the audio artifact FILES right now". It is what lets a
// backup pin stable audio bytes without holding a DB write
// transaction, and what stops a purge/orphan sweep from unlinking a
// file a capture just published.
//
// ## Contract (selected-backup-contract.md 2026-11-05)
//
// | Access                  | Lock      | Taken by |
// |-------------------------|-----------|----------|
// | [`ArtifactAccess::Capture`]  | shared    | snapshot membership + staged capture reads |
// | [`ArtifactAccess::Mutation`] | exclusive | binding publication, source replacement, finalizer/failure/cancel/orphan cleanup, unlink |
//
// 1. **Lock ordering**: source role (DataDirLease) → backup-job
//    serialization (when applicable) → artifact guard → short DB
//    transaction. Never wait for the artifact guard from inside a DB
//    write transaction, and never hold it across network I/O.
// 2. **Cross-process, death-released**: same fs2 descriptor mechanism
//    as the data-directory lease, on a separate lock file so Backup
//    Readers and app-owned capture work can coexist.
// 3. **Typed busy**: a refused acquisition is
//    [`ArtifactGuardError::Busy`] — callers retry or defer; they must
//    not treat it as a failed backup that overwrites a running
//    owner's status.
// 4. **Canonical scope**: the guard is keyed by the CANONICAL data
//    directory; a caller-supplied alias resolves to the same lock
//    file, and an uncanonicalizable path is a typed
//    [`ArtifactGuardError::UnsupportedFilesystem`] refusal, never a
//    silent no-lock fallback.
// 5. **No reentrancy**: pass the held guard through the operation
//    rather than re-acquiring.
// 6. Advisory, like the data-directory lease: only cooperating
//    FerriScribe binaries obey it.
// ─────────────────────────────────────────────────────────────────────

/// Name of the artifact lock file inside the data directory. Separate
/// from [`LOCK_FILE_NAME`] so a shared capture guard does not need the
/// exclusive data-directory lease.
pub const ARTIFACT_LOCK_FILE_NAME: &str = ".ferriscribe-artifacts.lock";

/// Which kind of artifact coordination a caller needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactAccess {
    /// Shared/read guard: snapshot membership and staged capture reads.
    /// Multiple captures may coexist; no mutation may proceed while any
    /// capture is held.
    Capture,
    /// Exclusive guard: binding publication, source replacement,
    /// finalizer/failure/cancel/orphan cleanup and unlink. Refused while
    /// any capture (or another mutation) is held.
    Mutation,
}

/// Typed failure categories for artifact-guard acquisition. `Busy` is a
/// deferral signal, not a backup failure: callers must not overwrite a
/// running owner's status with it.
#[derive(Debug, Error)]
pub enum ArtifactGuardError {
    /// An incompatible holder exists (a mutation vs any holder, or any
    /// capture vs a mutation). Retry/defer; do not deadlock waiting.
    #[error("artifact files are busy with an incompatible holder")]
    Busy,
    /// The data directory cannot be canonicalized (missing, or on a
    /// filesystem the guard cannot key on — e.g. an unavailable network
    /// mount). Refuse rather than run unguarded.
    #[error("cannot canonicalize data directory for the artifact guard: {1}")]
    UnsupportedFilesystem(PathBuf, #[source] std::io::Error),
    /// The lock file could not be opened or locked.
    #[error("cannot acquire artifact guard: {1}")]
    Io(PathBuf, #[source] std::io::Error),
}

/// An held artifact guard. Dropping it (or process death) releases the
/// OS lock. Carry this through the coordinated operation; do not
/// re-acquire reentrantly.
#[derive(Debug)]
pub struct ArtifactLease {
    _file: std::fs::File,
    access: ArtifactAccess,
    canonical_dir: PathBuf,
}

impl Drop for ArtifactLease {
    fn drop(&mut self) {
        // Stage02 R1 (PARENT-STAGE02-FORK-LIFETIME-DISCRIMINATOR-20261105):
        // release EXPLICITLY, not by close() alone. flock locks live on
        // the open file DESCRIPTION, which fork inherits — FD_CLOEXEC
        // only closes at exec, so a child spawned while this lease was
        // held keeps the description (and the flock) alive across the
        // fork-exec window, and any child that retains the descriptor
        // past exec keeps the lock indefinitely. close() releases only
        // when the LAST reference to the description closes, so a drop
        // racing a concurrent spawn left the guard apparently held
        // (observed as transient Busy on immediate retry under full-suite
        // concurrency). LOCK_UN releases the lock on the SHARED
        // description deterministically, independent of inherited
        // holders; the subsequent File drop still closes our reference.
        let _ = FileExt::unlock(&self._file);
    }
}

impl ArtifactLease {
    /// The access mode this guard was acquired under.
    pub fn access(&self) -> ArtifactAccess {
        self.access
    }

    /// The canonical data directory this guard covers.
    pub fn canonical_dir(&self) -> &Path {
        &self.canonical_dir
    }
}

/// Try to acquire the artifact guard on `data_dir` (canonicalized
/// first, so aliases map to the same lock and cannot bypass
/// coordination). Returns without blocking: an incompatible holder is
/// [`ArtifactGuardError::Busy`].
pub fn try_acquire_artifact_guard(
    data_dir: &Path,
    access: ArtifactAccess,
) -> Result<ArtifactLease, ArtifactGuardError> {
    let canonical = std::fs::canonicalize(data_dir)
        .map_err(|e| ArtifactGuardError::UnsupportedFilesystem(data_dir.to_path_buf(), e))?;
    let lock_path = canonical.join(ARTIFACT_LOCK_FILE_NAME);
    let file = open_lock_file_nofollow(&lock_path)
        .map_err(|e| ArtifactGuardError::Io(lock_path.clone(), e))?;
    // Invoke fs2::FileExt EXPLICITLY for both modes (parent note
    // PARENT-STAGE02-LOCK-ERROR-DELTA-20261105): the inherent
    // `std::fs::File::try_lock_shared` (newer std) returns
    // `TryLockError`, whose `Error::other` conversion would lose the
    // WouldBlock kind and route capture contention to `Io` instead of
    // the required typed `Busy`. The trait-qualified fs2 calls preserve
    // `io::ErrorKind` for both lock modes, exactly as the predecessor
    // data-dir lease does.
    let lock_result = match access {
        ArtifactAccess::Capture => FileExt::try_lock_shared(&file),
        ArtifactAccess::Mutation => FileExt::try_lock_exclusive(&file),
    };
    lock_result.map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            ArtifactGuardError::Busy
        } else {
            ArtifactGuardError::Io(lock_path, e)
        }
    })?;
    Ok(ArtifactLease {
        _file: file,
        access,
        canonical_dir: canonical,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::io::Write as _;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    fn owned_dir() -> (TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    /// Bounded reacquire after a close-only release (t_a5d5f356).
    ///
    /// This test binary forks itself from several fixtures (the ownership
    /// process-death probes and the family_transition child probes). A
    /// fork that lands while a data-dir lease is held duplicates the
    /// locked open file DESCRIPTION into the child, and until that child
    /// execs — FD_CLOEXEC then closes the inherited fd — the description
    /// and its `flock` stay alive. A close-only drop therefore releases
    /// the lease only when the LAST description reference closes, so an
    /// IMMEDIATE reacquire can be refused with `AlreadyHeld` for the
    /// fork→exec window: exactly the transient `lease after release:
    /// AlreadyHeld` observed under full-suite concurrency (run3482 at
    /// 63431242, review3490 run4 at 4e136cd2; deterministic reproduction
    /// in `exclusive_reacquire_tolerates_concurrent_fork_window`).
    ///
    /// `DataDirLease` stays close-only ON PURPOSE: an explicit `LOCK_UN`
    /// on drop would release the SHARED description while a worker still
    /// holds a duplicated reference, regressing the synthetic-native
    /// `close_only_worker_held` guarantee
    /// (src-tauri/src/synthetic_native/descriptors.rs). The suite bounds
    /// the transient instead: retry while the window is open, then
    /// surface the real error. The bounds themselves are pinned by tests:
    /// a genuinely stuck lease still fails at the deadline
    /// (`reacquire_helper_exhausts_its_deadline_on_persistent_contention`)
    /// and non-contention errors are never retried
    /// (`reacquire_helper_passes_non_contention_errors_through_without_retry`).
    fn reacquire_after_release(
        dir: &Path,
        acquire: impl Fn(&Path) -> Result<DataDirLease, OwnershipError>,
    ) -> Result<DataDirLease, OwnershipError> {
        reacquire_until(dir, acquire, Duration::from_secs(5))
    }

    /// Deadline-parameterized core of [`reacquire_after_release`]
    /// (review3502 finding 1): retries only `AlreadyHeld`, at a 10 ms
    /// cadence, until `deadline`. Every other outcome — success, a
    /// non-contention error, or the deadline passing — returns
    /// immediately with that outcome. The suite-facing wrapper above
    /// fixes the 5 s deadline; the helper-coverage tests exercise short
    /// deadlines here, so exhaustion is observable without a 5 s test.
    fn reacquire_until(
        dir: &Path,
        acquire: impl Fn(&Path) -> Result<DataDirLease, OwnershipError>,
        deadline: Duration,
    ) -> Result<DataDirLease, OwnershipError> {
        let deadline = Instant::now() + deadline;
        loop {
            match acquire(dir) {
                Err(OwnershipError::AlreadyHeld) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                outcome => return outcome,
            }
        }
    }

    #[test]
    fn exclusive_excludes_exclusive() {
        let (_g, dir) = owned_dir();
        let first = try_acquire_exclusive(&dir, LeaseMode::AppOwner).expect("first lease");
        let second = try_acquire_exclusive(&dir, LeaseMode::AppOwner);
        assert!(
            matches!(second, Err(OwnershipError::AlreadyHeld)),
            "a second exclusive acquisition must be refused: {second:?}"
        );
        drop(first);
        // Released on drop: the next acquisition succeeds. Bounded rather
        // than immediate — see `reacquire_after_release` for the fork→exec
        // window a concurrent spawn in this process can open.
        reacquire_after_release(&dir, |d| try_acquire_exclusive(d, LeaseMode::AppOwner))
            .expect("lease after release");
    }

    #[test]
    fn app_owner_and_maintenance_are_the_same_exclusivity_class() {
        let (_g, dir) = owned_dir();
        let app = try_acquire_exclusive(&dir, LeaseMode::AppOwner).expect("app lease");
        let maintenance = try_acquire_exclusive(&dir, LeaseMode::ExclusiveMaintenance);
        assert!(
            matches!(maintenance, Err(OwnershipError::AlreadyHeld)),
            "maintenance cannot start while the app owns the directory"
        );
        drop(app);
        reacquire_after_release(&dir, |d| {
            try_acquire_exclusive(d, LeaseMode::ExclusiveMaintenance)
        })
        .expect("maintenance after app exit");
    }

    #[test]
    fn exclusive_excludes_shared_reader() {
        let (_g, dir) = owned_dir();
        let app = try_acquire_exclusive(&dir, LeaseMode::AppOwner).expect("app lease");
        let reader = try_acquire_shared(&dir);
        assert!(
            matches!(reader, Err(OwnershipError::AlreadyHeld)),
            "a backup reader must not attach while the app runs"
        );
        drop(app);
        reacquire_after_release(&dir, try_acquire_shared).expect("reader after app exit");
    }

    #[test]
    fn shared_readers_coexist() {
        let (_g, dir) = owned_dir();
        let _r1 = try_acquire_shared(&dir).expect("first reader");
        let _r2 = try_acquire_shared(&dir).expect("second reader");
        let excl = try_acquire_exclusive(&dir, LeaseMode::AppOwner);
        assert!(
            matches!(excl, Err(OwnershipError::AlreadyHeld)),
            "an exclusive holder must wait for readers to finish"
        );
    }

    #[test]
    fn process_death_releases_lease() {
        // Simulated by dropping the lease handle in a spawned thread: the
        // lock is bound to the file description, not a PID file, so OS
        // descriptor reclamation (what process death does) frees it.
        //
        // Synchronization is DETERMINISTIC (Stage08 C1 / L7): the parent
        // cannot observe acquisition before the thread signals it, and the
        // thread cannot drop the lease before the parent has finished its
        // "still held" assertion — no sleeps, no timing assumptions. This
        // still only simulates process death with a thread; ACTUAL native
        // child-process death/reacquisition belongs to D2.
        let (_g, dir) = owned_dir();
        let dir2 = dir.clone();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let lease = try_acquire_exclusive(&dir2, LeaseMode::AppOwner).expect("lease in thread");
            acquired_tx.send(()).expect("signal acquired");
            release_rx.recv().expect("release signal"); // deterministic barrier
            drop(lease); // "process death"
        });
        // The parent provably runs AFTER the thread holds the lease.
        acquired_rx
            .recv()
            .expect("thread acquired before parent asserts");
        let blocked = try_acquire_exclusive(&dir, LeaseMode::AppOwner);
        assert!(
            matches!(blocked, Err(OwnershipError::AlreadyHeld)),
            "lease must be held while the owner thread lives"
        );
        release_tx.send(()).expect("release the thread's lease");
        holder.join().unwrap();
        reacquire_after_release(&dir, |d| try_acquire_exclusive(d, LeaseMode::AppOwner))
            .expect("lease must be free after owner death");
    }

    #[test]
    fn independent_directories_hold_independent_leases() {
        let (_g1, dir_a) = owned_dir();
        let (_g2, dir_b) = owned_dir();
        let _a = try_acquire_exclusive(&dir_a, LeaseMode::AppOwner).expect("lease A");
        try_acquire_exclusive(&dir_b, LeaseMode::AppOwner).expect("lease B is independent");
    }

    #[test]
    fn alias_paths_cannot_bypass_exclusion() {
        let (_g, dir) = owned_dir();
        let real = dir.join("real");
        std::fs::create_dir(&real).unwrap();
        // Stage02 B1a portability: symlink creation is Unix-only; the
        // Windows alias story (junctions) is a retained platform gate,
        // not an executed one.
        #[cfg(unix)]
        {
            let alias = dir.join("alias");
            std::os::unix::fs::symlink(&real, &alias).unwrap();

            let owner =
                try_acquire_exclusive(&real, LeaseMode::AppOwner).expect("lease via real path");
            assert_eq!(
                owner.canonical_dir(),
                std::fs::canonicalize(&real).unwrap(),
                "the lease records the canonical directory"
            );
            let via_alias = try_acquire_exclusive(&alias, LeaseMode::AppOwner);
            assert!(
                matches!(via_alias, Err(OwnershipError::AlreadyHeld)),
                "acquiring through an alias path must hit the same lock: {via_alias:?}"
            );
        }
        #[cfg(not(unix))]
        {
            // Non-Unix platforms still verify canonical identity on the
            // direct path; true alias exclusion is an unexecuted gate there.
            let owner =
                try_acquire_exclusive(&real, LeaseMode::AppOwner).expect("lease via real path");
            assert_eq!(
                owner.canonical_dir(),
                std::fs::canonicalize(&real).unwrap(),
                "the lease records the canonical directory"
            );
        }
    }

    #[test]
    fn shared_reader_never_conjures_a_missing_data_dir() {
        let (_g, dir) = owned_dir();
        let missing = dir.join("does-not-exist");
        let result = try_acquire_shared(&missing);
        assert!(
            matches!(result, Err(OwnershipError::DataDirMissing(_))),
            "a read-only acquisition on a missing data dir must refuse, not create it"
        );
        assert!(!missing.exists(), "no directory may be created by a reader");
    }

    // ── Artifact guard (Stage02 B1a) ────────────────────────────────────

    #[test]
    fn artifact_capture_coexists_with_capture_and_excludes_mutation() {
        let (_g, dir) = owned_dir();
        let c1 = try_acquire_artifact_guard(&dir, ArtifactAccess::Capture).expect("capture 1");
        let _c2 = try_acquire_artifact_guard(&dir, ArtifactAccess::Capture).expect("capture 2");
        let m = try_acquire_artifact_guard(&dir, ArtifactAccess::Mutation);
        assert!(
            matches!(m, Err(ArtifactGuardError::Busy)),
            "a mutation must be refused while captures are held"
        );
        drop(c1);
        drop(_c2);
        try_acquire_artifact_guard(&dir, ArtifactAccess::Mutation)
            .expect("mutation after releases");
    }

    #[test]
    fn artifact_mutation_excludes_everything() {
        let (_g, dir) = owned_dir();
        let m = try_acquire_artifact_guard(&dir, ArtifactAccess::Mutation).expect("mutation");
        let c = try_acquire_artifact_guard(&dir, ArtifactAccess::Capture);
        assert!(
            matches!(c, Err(ArtifactGuardError::Busy)),
            "a capture must be refused while a mutation is held"
        );
        let m2 = try_acquire_artifact_guard(&dir, ArtifactAccess::Mutation);
        assert!(
            matches!(m2, Err(ArtifactGuardError::Busy)),
            "a second mutation must be refused"
        );
        drop(m);
        try_acquire_artifact_guard(&dir, ArtifactAccess::Capture).expect("capture after release");
    }

    #[test]
    fn artifact_guard_is_independent_of_the_data_dir_lease() {
        // A BackupReader (shared data-dir lease) and a Capture artifact
        // guard must coexist: staged capture under a read role is the
        // whole point of the separate lock file.
        let (_g, dir) = owned_dir();
        let _reader = try_acquire_shared(&dir).expect("backup reader lease");
        let _capture =
            try_acquire_artifact_guard(&dir, ArtifactAccess::Capture).expect("capture guard");
    }

    #[test]
    fn artifact_guard_missing_dir_is_unsupported_not_created() {
        let (_g, dir) = owned_dir();
        let missing = dir.join("nope");
        let err = try_acquire_artifact_guard(&missing, ArtifactAccess::Capture);
        assert!(
            matches!(err, Err(ArtifactGuardError::UnsupportedFilesystem(_, _))),
            "an uncanonicalizable data dir must be a typed refusal: {err:?}"
        );
        assert!(!missing.exists(), "the guard must not create the directory");
    }

    #[cfg(unix)]
    #[test]
    fn artifact_guard_alias_paths_share_one_lock() {
        let (_g, dir) = owned_dir();
        let real = dir.join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let m = try_acquire_artifact_guard(&real, ArtifactAccess::Mutation).expect("guard");
        assert_eq!(m.canonical_dir(), std::fs::canonicalize(&real).unwrap());
        let via_alias = try_acquire_artifact_guard(&alias, ArtifactAccess::Capture);
        assert!(
            matches!(via_alias, Err(ArtifactGuardError::Busy)),
            "alias acquisition must hit the same artifact lock: {via_alias:?}"
        );
    }

    /// Two REAL processes sharing one canonical data dir: the child
    /// (this same test binary, invoked with the marker env) acquires the
    /// mutation guard, signals readiness through a side-channel file, and
    /// parks; the parent must observe Busy, then succeed after the child
    /// actually EXITS — process death, not a dropped thread handle (the
    /// Stage01 erratum).
    #[test]
    fn artifact_guard_child_parks_on_mutation() {
        // Parent-process invocation (no marker): nothing to assert here;
        // `artifact_guard_process_death_releases_for_next_process` is the
        // real assertion and spawns this test as the child.
        let Ok(dir) = std::env::var("FERRISCRIBE_ARTIFACT_GUARD_TEST_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        // Test-harness fault injection (t_49a08a7f / run3495 controls):
        // the parent-side controls can restore the HISTORICAL one-shot
        // acquire, add a scheduler-fault startup delay, or suppress the
        // readiness signal — deterministically, without changing the
        // shipping default path below.
        let fault = std::env::var("FERRISCRIBE_GUARD_CHILD_FAULT").unwrap_or_default();
        let one_shot = fault.contains("one-shot");
        let delayed = fault.contains("delay");
        let never_ready = fault.contains("never-ready");
        if delayed {
            // Scheduler fault (run3495 W1 control): the child is not
            // scheduled until well after spawn. Under the
            // acknowledgment-synchronized fixture this cannot dodge the
            // contention window — the parent's shared probe stays held
            // until this child's first attempt is acknowledged,
            // whenever that happens.
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
        // First attempt + ACKNOWLEDGMENT: publish what the FIRST real
        // non-blocking Mutation attempt returned, before any retry. The
        // contention-fixture parent holds its shared Capture probe
        // until this marker appears, so the first attempt provably
        // meets the held probe no matter when the child was scheduled,
        // and the parent observes the actual outcome before releasing
        // the probe — the event-driven replacement for the old fixed
        // 2s contention window.
        let first = match try_acquire_artifact_guard(&dir, ArtifactAccess::Mutation) {
            Ok(guard) => Some(guard),
            Err(ArtifactGuardError::Busy) => None,
            Err(other) => panic!("unexpected artifact guard error: {other:?}"),
        };
        let first_outcome = if first.is_some() { "acquired" } else { "busy" };
        if never_ready {
            // Timeout-path probe (run3495 W2): hold the guard but never
            // signal readiness. The sentinel is printed BEFORE the
            // acknowledgment marker below (stderr is unbuffered), so a
            // parent synchronized on that marker is guaranteed the
            // sentinel is already in the pipe — the timeout path's
            // retained evidence is checkable deterministically.
            eprintln!(
                "{GUARD_CHILD_NEVER_READY_SENTINEL}: holding the mutation guard, \
                 never signaling readiness (pid {})",
                std::process::id()
            );
        }
        std::fs::write(
            dir.join(GUARD_CHILD_ATTEMPT_MARKER),
            format!("pid={} first={first_outcome}\n", std::process::id()),
        )
        .expect("guard child writes its first-attempt acknowledgment");
        let _guard = match first {
            Some(guard) => guard,
            None if one_shot => panic!("child acquires mutation guard: Busy"),
            None => {
                // Bounded retry (t_49a08a7f repair) instead of the
                // historical one-shot attempt: in this test's fresh
                // private tempdir a Busy can only be a transient
                // foreign window, so retrying until it clears is the
                // correct test-boundary semantics; a guard that stays
                // busy past the deadline still fails LOUDLY (the parent
                // captures this panic as raw evidence), never silently
                // passes.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    match try_acquire_artifact_guard(&dir, ArtifactAccess::Mutation) {
                        Ok(guard) => break guard,
                        Err(ArtifactGuardError::Busy) => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "child could not acquire the mutation guard within 10s: \
                                 the artifact lock stayed busy (unexpected holder)"
                            );
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        Err(other) => panic!("unexpected artifact guard error: {other:?}"),
                    }
                }
            }
        };
        if never_ready {
            // Park WITHOUT the readiness marker: the parent's readiness
            // wait must time out, terminate, reap, and RETAIN this
            // child's raw evidence (run3495 W2).
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
        // Readiness handshake: signal ONLY after the guard is held, so
        // the parent never has to probe the lock (and race this acquire)
        // to learn the child is ready.
        std::fs::write(
            dir.join(GUARD_CHILD_READY_MARKER),
            format!("pid={} holds the mutation guard\n", std::process::id()),
        )
        .expect("guard child writes its readiness marker");
        // Park until the parent kills us.
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    #[test]
    fn artifact_guard_process_death_releases_for_next_process() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = SupervisedChild::spawn_guard_child(dir.path());
        // Readiness: wait for the child's explicit marker. NEVER probe
        // the lock while waiting — the original blind Capture polling
        // held transient shared locks that the child's one-shot Mutation
        // acquire could collide with (the run3490 initial failure; the
        // regression test above pins that collision deterministically).
        wait_for_guard_child_readiness(&mut child, dir.path(), std::time::Duration::from_secs(15));
        // A live child holding the mutation guard excludes every other
        // actor, shared and exclusive alike.
        assert_live_child_excludes_every_actor(dir.path());
        // Kill the child (simulated process death) and verify the OS
        // releases the guard for the next process. kill_and_reap reaps
        // and retains the raw status/stdout/stderr; the Drop guard
        // covers every other exit path, including panic unwind.
        let outcome = child.kill_and_reap();
        assert_child_died_by_kill(outcome);
        eprintln!(
            "[artifact_guard_process_death] raw child exit evidence: {:?} (stdout {} bytes, stderr {} bytes)",
            outcome.status,
            outcome.stdout.len(),
            outcome.stderr.len()
        );
        try_acquire_artifact_guard(dir.path(), ArtifactAccess::Mutation)
            .expect("guard must be free after process death");
    }

    /// Stage02 R1 (PARENT-STAGE02-FORK-LIFETIME-DISCRIMINATOR-20261105):
    /// flock locks live on the open file DESCRIPTION, which `fork`
    /// inherits (FD_CLOEXEC only closes at exec). A child spawned while a
    /// lease is held therefore keeps the lock alive past the parent's
    /// close-only drop — a concurrent `Command::spawn` in the same
    /// process is enough to hit the fork-exec window. Dropping a lease
    /// must release the guard DETERMINISTICALLY (explicit LOCK_UN on the
    /// shared description), not only when the last description reference
    /// closes.
    ///
    /// Deterministic shape: `pre_exec` clears FD_CLOEXEC on the lease's
    /// descriptor so a live sleeping child RETAINS the inherited
    /// description and its flock; the parent then drops the lease and
    /// must be able to re-acquire immediately.
    #[cfg(unix)]
    #[test]
    fn artifact_guard_release_survives_inherited_descriptions() {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        let (_g, dir) = owned_dir();
        let lease = try_acquire_artifact_guard(&dir, ArtifactAccess::Mutation)
            .expect("initial mutation guard");

        let raw_fd = lease._file.as_raw_fd();
        let mut child = {
            let mut cmd = std::process::Command::new("/bin/sleep");
            cmd.arg("30");
            // Async-signal-safe: fcntl only. The child keeps the lease's
            // file description (and its flock) open past exec.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::fcntl(raw_fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            cmd.spawn()
                .expect("spawn child holding the inherited description")
        };

        // Parent releases the lease while the child still holds the
        // inherited description.
        drop(lease);
        let reacquired = try_acquire_artifact_guard(&dir, ArtifactAccess::Mutation);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            reacquired.is_ok(),
            "dropping a lease must release the guard even while an inherited \
             file description lives in a forked child: {:?}",
            reacquired.err()
        );
    }

    // ─────────────────────────────────────────────────────────────────
    // t_49a08a7f: real-child supervision harness for the process-death
    // tests. The original harness had three defects, all at the TEST
    // boundary (production acquisition semantics are untouched):
    //
    // 1. READINESS BY COLLISION: the parent waited for the child by
    //    probing the SAME lock with transient shared Capture
    //    acquisitions. The child made a ONE-SHOT non-blocking Mutation
    //    attempt; whenever that single attempt landed inside a
    //    parent-held probe window it returned Busy, the child panicked
    //    and exited, and the parent timed out with "child never
    //    acquired the artifact guard" (run3490 initial failure,
    //    ownership.rs:660, exact frozen 6b43bb86).
    // 2. DISCARDED EVIDENCE: child stdout/stderr were Stdio::null(),
    //    so the child's panic and exit status were never observable —
    //    the root cause of the initial failure could not be confirmed.
    // 3. NO REAP ON FAILURE: when the parent timed out or panicked, the
    //    parked child was never killed or reaped (wait() was only
    //    reached on the success path), leaking a process that holds the
    //    guard in the tempdir.
    // ─────────────────────────────────────────────────────────────────

    /// Marker file the guard child writes ONLY after it holds the
    /// mutation guard, so the parent can wait for readiness without
    /// touching the lock (and without racing the child's acquire).
    /// Distinct from [`ARTIFACT_LOCK_FILE_NAME`].
    const GUARD_CHILD_READY_MARKER: &str = ".ferriscribe-guard-test-ready";

    /// Marker file the guard child writes right after its FIRST real
    /// non-blocking Mutation attempt, recording that attempt's outcome
    /// (`first=acquired` / `first=busy`). The contention-fixture parent
    /// holds its shared probe until this acknowledgment appears, making
    /// the parent/child collision window event-driven instead of a
    /// fixed sleep (run3495 W1): a late-scheduled child still meets the
    /// held probe, and the parent observes the actual Busy outcome
    /// before releasing the probe.
    const GUARD_CHILD_ATTEMPT_MARKER: &str = ".ferriscribe-guard-test-attempted";

    /// Identifiable line the never-ready fault child prints to stderr
    /// (unbuffered, before its attempt marker), so the
    /// readiness-timeout path can be proven to RETAIN the raw child
    /// evidence instead of discarding it (run3495 W2).
    const GUARD_CHILD_NEVER_READY_SENTINEL: &str = "guard-child-never-ready-sentinel";

    /// Test-harness fault injection for the guard child (t_49a08a7f /
    /// run3495 controls). The shipping default is `Shipping`; the other
    /// variants restore, deterministically, the historical failure
    /// shapes the parent-side controls must keep catching.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum GuardChildFault {
        /// Shipping path: first-attempt acknowledgment + bounded retry.
        Shipping,
        /// The historical defect (frozen 6b43bb86): ONE non-blocking
        /// Mutation attempt; a Busy collision panics and exits 101.
        OneShot,
        /// Scheduler fault: the child is not scheduled until 3s in —
        /// then one-shot. Under the acknowledgment-synchronized fixture
        /// this must still collide (the run3495 W1 false-GREEN control).
        OneShotDelayed,
        /// Holds the guard but never signals readiness — drives the
        /// readiness-timeout path (the run3495 W2 diagnostics probe).
        NeverReady,
    }

    impl GuardChildFault {
        fn env_value(self) -> Option<&'static str> {
            match self {
                Self::Shipping => None,
                Self::OneShot => Some("one-shot"),
                Self::OneShotDelayed => Some("one-shot-delayed"),
                Self::NeverReady => Some("never-ready"),
            }
        }
    }

    /// Raw exit evidence for a supervised guard child: the reaped exit
    /// status plus everything the child wrote to its piped stdio.
    #[derive(Clone)]
    struct GuardChildOutcome {
        status: std::process::ExitStatus,
        stdout: String,
        stderr: String,
    }

    /// Test-boundary supervision for the real guard-child process: piped
    /// stdio (raw evidence instead of `Stdio::null()`), non-blocking
    /// exit detection that reaps and drains, a timeout path that
    /// terminates and RETAINS the raw evidence (run3495 W2), and a `Drop`
    /// that ALWAYS kills and reaps, so a panicking parent can never leak
    /// a parked child holding the guard.
    struct SupervisedChild {
        pid: u32,
        child: Option<std::process::Child>,
        outcome: Option<GuardChildOutcome>,
    }

    impl SupervisedChild {
        /// Spawn the real test binary as the guard child (the same
        /// command shape the process-death test has always used).
        fn spawn_guard_child(dir: &std::path::Path) -> Self {
            Self::spawn_guard_child_with_fault(dir, GuardChildFault::Shipping)
        }

        /// Spawn the guard child with optional deterministic fault
        /// injection (see [`GuardChildFault`]).
        fn spawn_guard_child_with_fault(dir: &std::path::Path, fault: GuardChildFault) -> Self {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "ownership::tests::artifact_guard_child_parks_on_mutation",
                    "--nocapture",
                ])
                .env("FERRISCRIBE_ARTIFACT_GUARD_TEST_DIR", dir);
            if let Some(value) = fault.env_value() {
                command.env("FERRISCRIBE_GUARD_CHILD_FAULT", value);
            }
            let child = command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn guard child");
            Self {
                pid: child.id(),
                child: Some(child),
                outcome: None,
            }
        }

        /// The child's PID, stable whether or not it has been reaped.
        fn pid(&self) -> u32 {
            self.pid
        }

        /// Drain the exited child's piped stdio into retained evidence.
        /// The caller must already have observed the exit status (via
        /// `try_wait`/`wait`, which reap the child on unix).
        fn finish(
            &mut self,
            mut child: std::process::Child,
            status: std::process::ExitStatus,
        ) -> &GuardChildOutcome {
            let (stdout, stderr) = drain_child_stdio(&mut child);
            self.outcome.insert(GuardChildOutcome {
                status,
                stdout,
                stderr,
            })
        }

        /// Terminate (kill), reap, and RETAIN the raw
        /// status/stdout/stderr. The readiness-TIMEOUT path uses this so
        /// its failure panic carries the child's raw evidence instead of
        /// killing via `Drop` and discarding it (run3495 W2: the old
        /// timeout path reaped correctly but lost every diagnostic).
        /// Idempotent: returns the already-retained outcome if any.
        fn terminate_and_collect(&mut self) -> &GuardChildOutcome {
            if self.outcome.is_none() {
                let mut child = self
                    .child
                    .take()
                    .expect("guard child present or already collected");
                // The child may already have exited unreaped; kill(2) on
                // a zombie succeeds, and wait() then reaps its true
                // status.
                let _ = child.kill();
                let status = child.wait().expect("reap terminated guard child");
                self.finish(child, status);
            }
            self.outcome
                .as_ref()
                .expect("guard child outcome retained after termination")
        }

        /// Non-blocking: if the child has exited, reap it and retain its
        /// raw status/stdout/stderr for failure messages.
        fn try_exit(&mut self) -> Option<&GuardChildOutcome> {
            if self.outcome.is_some() {
                return self.outcome.as_ref();
            }
            let status = self
                .child
                .as_mut()
                .expect("guard child already reaped")
                .try_wait()
                .expect("try_wait guard child");
            match status {
                None => None,
                Some(status) => {
                    let child = self.child.take().expect("guard child present");
                    Some(self.finish(child, status))
                }
            }
        }

        /// Kill (simulated process death) and reap, retaining the raw
        /// status/stdout/stderr as evidence.
        fn kill_and_reap(&mut self) -> &GuardChildOutcome {
            let mut child = self.child.take().expect("guard child still running");
            child.kill().expect("kill parked guard child");
            let status = child.wait().expect("reap killed guard child");
            self.finish(child, status)
        }
    }

    impl Drop for SupervisedChild {
        fn drop(&mut self) {
            // ALWAYS kill and reap on any exit path — including panic
            // unwind — so a failing parent can never leak a parked child
            // that holds the guard (and its tempdir) forever. This is
            // the last-resort path: the timeout and early-exit paths
            // retain their own evidence, so here we EMIT whatever raw
            // evidence can still be collected. The destructor never
            // panics (run3495 W2): all fallible steps are ignored and
            // the report write is checked explicitly.
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let status = match child.wait() {
                    Ok(status) => format!("{status:?}"),
                    Err(error) => format!("<wait failed: {error}>"),
                };
                let (stdout, stderr) = drain_child_stdio(&mut child);
                let _ = writeln!(
                    std::io::stderr(),
                    "[supervised-guard-child] abnormal-exit cleanup (pid {}): \
                     status={status}, stdout:\n{stdout}\nstderr:\n{stderr}",
                    self.pid
                );
            }
        }
    }

    /// Drain a terminated (and preferably reaped) child's piped stdio.
    /// Reading to EOF is safe once the writer process is dead.
    fn drain_child_stdio(child: &mut std::process::Child) -> (String, String) {
        let mut stdout = String::new();
        if let Some(mut pipe) = child.stdout.take() {
            let _ = pipe.read_to_string(&mut stdout);
        }
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        (stdout, stderr)
    }

    /// Wait for the child's readiness marker WITHOUT touching the
    /// artifact lock. If the child exits first, fail immediately with
    /// its raw status and piped output. On timeout, terminate, reap,
    /// and RETAIN the raw child evidence in the panic message (run3495
    /// W2: the old path killed via Drop and reaped correctly but
    /// discarded status/stdout/stderr, leaving the central timeout
    /// branch opaque); the non-panicking `Drop` remains the last-resort
    /// reaper only.
    fn wait_for_guard_child_readiness(
        child: &mut SupervisedChild,
        dir: &std::path::Path,
        timeout: std::time::Duration,
    ) {
        let marker = dir.join(GUARD_CHILD_READY_MARKER);
        let deadline = std::time::Instant::now() + timeout;
        while !marker.exists() {
            if let Some(outcome) = child.try_exit() {
                panic!(
                    "guard child exited before signaling readiness — \
                     raw child evidence: status={:?}, stdout:\n{}\nstderr:\n{}",
                    outcome.status, outcome.stdout, outcome.stderr
                );
            }
            if std::time::Instant::now() >= deadline {
                let outcome = child.terminate_and_collect();
                panic!(
                    "guard child never signaled readiness within {timeout:?} \
                     (marker {} absent) — raw child evidence: status={:?}, \
                     stdout:\n{}\nstderr:\n{}",
                    marker.display(),
                    outcome.status,
                    outcome.stdout,
                    outcome.stderr
                );
            }
            // Poll pacing only: the synchronization is the marker
            // handshake, not this sleep.
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Wait for the child's first-acquire ACKNOWLEDGMENT marker: proof
    /// that a real Mutation acquisition attempt happened and what it
    /// returned. The contention-fixture parent holds its shared probe
    /// until this returns — the event-driven replacement for the old
    /// fixed 2s contention window (run3495 W1: a late-scheduled child
    /// could dodge a timed window and false-GREEN; under this
    /// handshake it cannot, because the probe is only released after
    /// the attempt's outcome has been observed).
    fn wait_for_guard_child_first_attempt(
        child: &mut SupervisedChild,
        dir: &std::path::Path,
        timeout: std::time::Duration,
    ) -> String {
        let marker = dir.join(GUARD_CHILD_ATTEMPT_MARKER);
        let deadline = std::time::Instant::now() + timeout;
        loop {
            // A complete marker carries "first="; an empty or partial
            // read means the write has not landed yet, so keep waiting.
            match std::fs::read_to_string(&marker) {
                Ok(content) if content.contains("first=") => return content,
                _ => {}
            }
            if let Some(outcome) = child.try_exit() {
                panic!(
                    "guard child exited before acknowledging its first \
                     acquisition attempt — raw child evidence: status={:?}, \
                     stdout:\n{}\nstderr:\n{}",
                    outcome.status, outcome.stdout, outcome.stderr
                );
            }
            assert!(
                std::time::Instant::now() < deadline,
                "guard child never acknowledged a first acquisition attempt \
                 within {timeout:?} (marker {} absent, child still running)",
                marker.display()
            );
            // Poll pacing only, as above.
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Wait (bounded, event-driven) for the child to EXIT on its own and
    /// retain its raw evidence. The one-shot fault controls EXPECT the
    /// historical defect to kill the child (exit 101 with a Busy panic)
    /// and assert on exactly that evidence.
    fn wait_for_guard_child_exit(
        child: &mut SupervisedChild,
        timeout: std::time::Duration,
    ) -> GuardChildOutcome {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(outcome) = child.try_exit() {
                return outcome.clone();
            }
            if std::time::Instant::now() >= deadline {
                let outcome = child.terminate_and_collect();
                panic!(
                    "guard child did not exit within {timeout:?} — raw child \
                     evidence: status={:?}, stdout:\n{}\nstderr:\n{}",
                    outcome.status, outcome.stdout, outcome.stderr
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Extract the message from a caught panic payload (String or &str),
    /// for asserting that a failure path's diagnostics survived.
    fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
        if let Some(message) = payload.downcast_ref::<String>() {
            return message.clone();
        }
        if let Some(message) = payload.downcast_ref::<&str>() {
            return (*message).to_string();
        }
        "<non-string panic payload>".to_string()
    }

    /// Independent proof that no guard-child process remains after the
    /// harness reaped it: the PID must be GONE (ESRCH), not merely
    /// un-waited. Unix-only; other platforms rely on the reaped
    /// `ExitStatus`.
    #[cfg(unix)]
    fn assert_child_process_gone(pid: u32) {
        let rc = unsafe { libc::kill(pid as i32, 0) };
        let errno = std::io::Error::last_os_error().raw_os_error();
        assert!(
            rc == -1 && errno == Some(libc::ESRCH),
            "no guard-child process may remain after cleanup: \
             kill(pid {pid}, 0) => rc={rc}, errno={errno:?}"
        );
    }

    /// The preserved production assertion: a live child holding the
    /// mutation guard must exclude every other actor, shared and
    /// exclusive alike.
    fn assert_live_child_excludes_every_actor(dir: &std::path::Path) {
        for access in [ArtifactAccess::Capture, ArtifactAccess::Mutation] {
            let refused = try_acquire_artifact_guard(dir, access);
            assert!(
                matches!(refused, Err(ArtifactGuardError::Busy)),
                "a live guard child holding Mutation must exclude {access:?}: {refused:?}"
            );
        }
    }

    /// The child must die by the parent's kill signal — actual process
    /// death, not a graceful exit or a dropped handle.
    fn assert_child_died_by_kill(outcome: &GuardChildOutcome) {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert!(
                outcome.status.signal() == Some(libc::SIGKILL),
                "child must have died by SIGKILL (actual process death), got {:?}",
                outcome.status
            );
        }
        #[cfg(not(unix))]
        {
            // Windows TerminateProcess has no signal concept; a recorded
            // exit status still proves termination rather than parking.
            assert!(
                outcome.status.code().is_some(),
                "child must have terminated, got {:?}",
                outcome.status
            );
        }
    }

    /// Regression (t_49a08a7f): deterministic witness for the run3490
    /// harness defect. The parent HOLDS a shared Capture probe until the
    /// child's first Mutation attempt is ACKNOWLEDGED (a marker carrying
    /// the attempt's actual outcome) — the event-driven replacement for
    /// the original fixed 2s contention window (run3495 W1: a
    /// late-scheduled child could dodge a timed window and false-GREEN;
    /// under this handshake it cannot, because the probe is released
    /// only after the Busy outcome has been observed). The child's first
    /// attempt therefore provably meets the held probe: a one-shot child
    /// dies here (pinned by the one-shot controls below, with the
    /// collision witnessed by the child's own acknowledgment, never by a
    /// bare marker timeout); only a child that retries until the probe
    /// is released AND signals readiness through the side-channel marker
    /// can pass.
    #[test]
    fn artifact_guard_child_readiness_survives_parent_transient_shared_probe() {
        let dir = tempfile::tempdir().unwrap();
        // Contention fixture (fault injection, not synchronization): a
        // parent-held transient shared probe.
        let probe = try_acquire_artifact_guard(dir.path(), ArtifactAccess::Capture)
            .expect("parent transient shared probe");
        let mut child = SupervisedChild::spawn_guard_child(dir.path());
        // Hold the probe until the child's first attempt is ACKNOWLEDGED
        // and its outcome observed: the collision window is defined by
        // the child's real attempt, not by a fixed sleep.
        let first_attempt = wait_for_guard_child_first_attempt(
            &mut child,
            dir.path(),
            std::time::Duration::from_secs(15),
        );
        eprintln!("[contention-fixture] child first-attempt acknowledgment: {first_attempt}");
        assert!(
            first_attempt.contains("first=busy"),
            "the child's first Mutation attempt must collide with the held \
             shared probe (this is the regression's contention witness): \
             {first_attempt}"
        );
        // The "transient" probe goes away, as each real poll iteration
        // did; the child must acquire after — never inside — it.
        drop(probe);
        wait_for_guard_child_readiness(&mut child, dir.path(), std::time::Duration::from_secs(15));
        // The live child now holds Mutation: it must exclude every
        // other actor.
        assert_live_child_excludes_every_actor(dir.path());
        // Actual process death releases the guard for the next process.
        let outcome = child.kill_and_reap();
        assert_child_died_by_kill(outcome);
        try_acquire_artifact_guard(dir.path(), ArtifactAccess::Mutation)
            .expect("guard must be free after the child's process death");
    }

    /// run3495 W1 control, in-suite: the HISTORICAL one-shot child
    /// (injected fault — the exact acquire semantics of frozen
    /// 6b43bb86) meeting the held shared probe must die loudly with exit
    /// 101 and a Busy panic, with the collision witnessed by the child's
    /// own first-attempt acknowledgment (first=busy) — never by a bare
    /// readiness-marker timeout — and with full cleanup: no orphaned
    /// process, guard free for the next actor.
    #[test]
    fn artifact_guard_one_shot_child_fails_loudly_under_held_probe() {
        let dir = tempfile::tempdir().unwrap();
        let probe = try_acquire_artifact_guard(dir.path(), ArtifactAccess::Capture)
            .expect("parent transient shared probe");
        let mut child =
            SupervisedChild::spawn_guard_child_with_fault(dir.path(), GuardChildFault::OneShot);
        let first_attempt = wait_for_guard_child_first_attempt(
            &mut child,
            dir.path(),
            std::time::Duration::from_secs(15),
        );
        assert!(
            first_attempt.contains("first=busy"),
            "the collision witness must be the child's acknowledged Busy \
             attempt against the held probe, got: {first_attempt}"
        );
        // Only now — the Busy attempt observed — may the probe go away.
        drop(probe);
        let outcome = wait_for_guard_child_exit(&mut child, std::time::Duration::from_secs(15));
        assert_eq!(
            outcome.status.code(),
            Some(101),
            "the one-shot child must die with the test panic exit code: {:?}",
            outcome.status
        );
        assert!(
            outcome
                .stderr
                .contains("child acquires mutation guard: Busy"),
            "raw child stderr must be retained for the failure path:\n{}",
            outcome.stderr
        );
        #[cfg(unix)]
        assert_child_process_gone(child.pid());
        try_acquire_artifact_guard(dir.path(), ArtifactAccess::Mutation)
            .expect("guard must be free after the one-shot child's death");
    }

    /// run3495 W1 delayed-start control, in-suite: the same one-shot
    /// child, but not scheduled until 3s after spawn. Under the OLD
    /// fixed 2s contention window this evaded the probe entirely (the
    /// reviewer's false-GREEN at 62b5cfd7); under the
    /// acknowledgment-synchronized fixture the probe is STILL held when
    /// the late child finally attempts, so the collision is still
    /// witnessed and the child still fails loudly with full cleanup.
    #[test]
    fn artifact_guard_delayed_one_shot_child_still_meets_the_held_probe() {
        let dir = tempfile::tempdir().unwrap();
        let probe = try_acquire_artifact_guard(dir.path(), ArtifactAccess::Capture)
            .expect("parent transient shared probe");
        let mut child = SupervisedChild::spawn_guard_child_with_fault(
            dir.path(),
            GuardChildFault::OneShotDelayed,
        );
        let first_attempt = wait_for_guard_child_first_attempt(
            &mut child,
            dir.path(),
            std::time::Duration::from_secs(15),
        );
        assert!(
            first_attempt.contains("first=busy"),
            "a delayed child must still meet the held probe (the window is \
             acknowledgment-synchronized, not timed): {first_attempt}"
        );
        drop(probe);
        let outcome = wait_for_guard_child_exit(&mut child, std::time::Duration::from_secs(15));
        assert_eq!(
            outcome.status.code(),
            Some(101),
            "the delayed one-shot child must still fail: {:?}",
            outcome.status
        );
        assert!(
            outcome
                .stderr
                .contains("child acquires mutation guard: Busy"),
            "raw child stderr must be retained for the failure path:\n{}",
            outcome.stderr
        );
        #[cfg(unix)]
        assert_child_process_gone(child.pid());
        try_acquire_artifact_guard(dir.path(), ArtifactAccess::Mutation)
            .expect("guard must be free after the delayed child's death");
    }

    /// run3495 W2: the readiness-TIMEOUT path must terminate and reap
    /// the child AND retain/emit its raw exit evidence. The never-ready
    /// fault child holds the real mutation guard, prints a sentinel to
    /// stderr (before its attempt marker, so the synchronized parent is
    /// guaranteed it is already in the pipe), and never signals
    /// readiness; the timeout panic must carry the sentinel (raw child
    /// stderr) plus the reaped status, and the cleanup must leave no
    /// process and free the guard the child was holding.
    #[test]
    fn artifact_guard_readiness_timeout_preserves_raw_child_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let mut child =
            SupervisedChild::spawn_guard_child_with_fault(dir.path(), GuardChildFault::NeverReady);
        let pid = child.pid();
        // Synchronize on the child's first attempt: in this
        // uncontended fixture it ACQUIRES the guard, so from here on
        // the child holds Mutation, is alive, and its stderr sentinel
        // is already in the pipe.
        let first_attempt = wait_for_guard_child_first_attempt(
            &mut child,
            dir.path(),
            std::time::Duration::from_secs(15),
        );
        assert!(
            first_attempt.contains("first=acquired"),
            "the never-ready child must be holding the guard: {first_attempt}"
        );
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_for_guard_child_readiness(
                &mut child,
                dir.path(),
                std::time::Duration::from_millis(300),
            );
        }))
        .expect_err("a never-ready child must trip the readiness timeout");
        let message = panic_message(panic);
        assert!(
            message.contains("never signaled readiness"),
            "the timeout panic must identify the timeout: {message}"
        );
        assert!(
            message.contains(GUARD_CHILD_NEVER_READY_SENTINEL),
            "the timeout panic must RETAIN the child's raw stderr \
             diagnostics: {message}"
        );
        // The timeout path itself reaped the child and retained the
        // outcome (not just the last-resort Drop).
        assert!(
            child.child.is_none(),
            "the timeout path must have reaped the child itself"
        );
        let outcome = child
            .outcome
            .as_ref()
            .expect("the timeout path must retain the child outcome");
        assert_child_died_by_kill(outcome);
        assert!(
            outcome.stderr.contains(GUARD_CHILD_NEVER_READY_SENTINEL),
            "the retained outcome must carry the raw child stderr:\n{}",
            outcome.stderr
        );
        #[cfg(unix)]
        assert_child_process_gone(pid);
        // The never-ready child HELD the mutation guard; the timeout
        // kill must have released it for the next actor.
        try_acquire_artifact_guard(dir.path(), ArtifactAccess::Mutation)
            .expect("the timeout kill must release the never-ready child's guard");
    }
    /// DB-07 fork-window tolerance (t_a5d5f356, 2026-11-30), data-dir
    /// lease counterpart of the R1 discriminator above. A fork that lands
    /// while a data-dir lease is held (this binary's own ownership and
    /// family_transition fixtures fork it constantly) duplicates the
    /// locked open file DESCRIPTION into the child; until the child
    /// execs, FD_CLOEXEC keeps that reference alive, so a close-only
    /// drop followed by an IMMEDIATE reacquire is refused with
    /// `AlreadyHeld` — the transient `lease after release: AlreadyHeld`
    /// from run3482 / review3490 run4.
    ///
    /// Causal shape (review3502 finding 1): the child stays PARKED
    /// pre-exec while the parent drops the lease and enters
    /// `reacquire_after_release`. The acquisition closure releases the
    /// child only upon its FIRST observed `AlreadyHeld`, then returns
    /// that error to the helper, which must retry and succeed. The first
    /// attempt therefore provably meets a held description regardless of
    /// parent/child scheduling — no schedule can let the child exec
    /// before the helper observes contention — so a helper with its
    /// retry loop removed fails this test deterministically, and the
    /// tolerance is bounded: the retry succeeds only after the child
    /// execs, and a lease that never frees still fails at the deadline
    /// (see the helper-coverage tests below).
    ///
    /// The test pins BOTH sides: the immediate reacquire MUST be refused
    /// while the forked child holds the description (an explicit unlock
    /// in `DataDirLease::drop` would make it succeed and regress the
    /// synthetic-native worker-descriptor guarantee), and the bounded
    /// reacquire must succeed once the child is released to exec.
    ///
    /// Fixture ownership (review3502 finding 3): every parent pipe
    /// endpoint is closed exactly once by RAII on every path, and a reap
    /// guard releases, joins and reaps the spawner thread and its child
    /// on both success and unwind — a stranded parked child would hold
    /// every description it inherited, including OTHER tests' leases,
    /// hostage for its whole life.
    #[cfg(unix)]
    #[test]
    fn exclusive_reacquire_tolerates_concurrent_fork_window() {
        use std::cell::Cell;
        use std::os::unix::process::CommandExt;

        let (_g, dir) = owned_dir();
        let first = try_acquire_exclusive(&dir, LeaseMode::AppOwner).expect("first lease");

        // `go`: the child signals "forked, pre-exec" with one byte.
        // `park`: the child blocks in read() (async-signal-safe) until
        // the parent releases it with one byte.
        let mut fds = [0i32; 4]; // go_rd, go_wr, park_rd, park_wr
        unsafe {
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0, "go pipe");
            assert_eq!(libc::pipe(fds.as_mut_ptr().add(2)), 0, "park pipe");
        }
        let (go_rd, go_wr, park_rd, park_wr) = (fds[0], fds[1], fds[2], fds[3]);

        // Owns ALL parent pipe endpoints plus the spawner/child handles.
        // `release_child` is idempotent (the child reads exactly one
        // byte). Drop releases BEFORE closing, so no exit path can strand
        // a parked child, then joins and reaps the spawner and its child.
        struct ForkWindow {
            go_rd: i32,
            go_wr: i32,
            park_rd: i32,
            park_wr: i32,
            spawner: Option<std::thread::JoinHandle<std::process::Child>>,
            child: Option<std::process::Child>,
        }
        impl ForkWindow {
            fn release_child(&self) {
                unsafe {
                    let _ = libc::write(self.park_wr, b"x".as_ptr().cast(), 1);
                }
            }
        }
        impl Drop for ForkWindow {
            fn drop(&mut self) {
                self.release_child();
                if let Some(spawner) = self.spawner.take()
                    && let Ok(mut child) = spawner.join()
                {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                if let Some(mut child) = self.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                unsafe {
                    libc::close(self.go_rd);
                    libc::close(self.go_wr);
                    libc::close(self.park_rd);
                    libc::close(self.park_wr);
                }
            }
        }

        // Command::spawn (fork path) blocks its own thread until the child
        // execs, so the spawn runs on a helper thread; the parked child
        // keeps the forked description alive across that window. The child
        // closes its OWN copy of the park write end before parking, so if
        // this whole process dies the park read gets EOF (never an
        // immortal child) and the child exits through the pre_exec error
        // path.
        let spawner = std::thread::spawn(move || {
            let mut cmd = std::process::Command::new("/usr/bin/true");
            unsafe {
                cmd.pre_exec(move || {
                    // Async-signal-safe: write, close, read only.
                    if libc::write(go_wr, b"f".as_ptr().cast(), 1) != 1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::close(park_wr) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let mut byte = [0u8; 1];
                    if libc::read(park_rd, byte.as_mut_ptr().cast(), 1) != 1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            cmd.spawn().expect("spawn fork-parked child")
        });
        let mut fixture = ForkWindow {
            go_rd,
            go_wr,
            park_rd,
            park_wr,
            spawner: Some(spawner),
            child: None,
        };

        // Fork provably happened and the child is parked pre-exec. Bounded
        // wait (poll, not a bare read): a failed spawn cannot hang the
        // suite — EOF or timeout panics with the pipe state instead.
        let mut pfd = libc::pollfd {
            fd: go_rd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 30_000) };
        assert_eq!(ready, 1, "fork signal within 30s (poll)");
        let mut signal = [0u8; 1];
        unsafe {
            assert_eq!(
                libc::read(go_rd, signal.as_mut_ptr().cast(), 1),
                1,
                "go byte"
            );
        }
        drop(first);

        // Close-only pin: while the forked child holds the inherited
        // description, the immediate reacquire is refused. If this ever
        // succeeds, an explicit unlock crept into the data-dir lease drop
        // and the worker-descriptor guarantee regressed. (The refused
        // attempt's own descriptor closes again when the Err returns.)
        let immediate = try_acquire_exclusive(&dir, LeaseMode::AppOwner);
        assert!(
            matches!(immediate, Err(OwnershipError::AlreadyHeld)),
            "close-only drop must leave the flock held while a forked, \
             pre-exec child holds the description: {immediate:?}"
        );

        // Causal retry: the child is STILL parked — the only park byte is
        // the one this closure writes on its FIRST observed `AlreadyHeld`.
        // The first attempt therefore provably meets a held description;
        // the error returns to the helper, which retries while the child
        // execs and FD_CLOEXEC closes the inherited reference.
        let child_released = Cell::new(false);
        let attempts = Cell::new(0u32);
        let reacquired = reacquire_after_release(&dir, |d| {
            attempts.set(attempts.get() + 1);
            let attempt = try_acquire_exclusive(d, LeaseMode::AppOwner);
            if !child_released.get() && matches!(attempt, Err(OwnershipError::AlreadyHeld)) {
                // First acknowledged contention: release the child NOW.
                child_released.set(true);
                unsafe {
                    let _ = libc::write(park_wr, b"x".as_ptr().cast(), 1);
                }
            }
            attempt
        });
        assert!(
            child_released.get(),
            "the retry helper must observe a first AlreadyHeld inside the \
             fork window (attempts: {})",
            attempts.get()
        );
        assert!(
            attempts.get() >= 2,
            "the retry helper must retry after the acknowledged AlreadyHeld \
             (attempts: {})",
            attempts.get()
        );
        reacquired.expect("lease after release (bounded for the fork window)");

        // The window is closed: join the spawner, reap the child, and
        // assert it exec'd and exited cleanly. `fixture` then drops:
        // release (idempotent) and close every parent pipe endpoint.
        let mut child = fixture
            .spawner
            .take()
            .expect("spawner thread")
            .join()
            .expect("spawner must not panic");
        let status = child.wait().expect("fork-window child exit");
        assert!(
            status.success(),
            "the released child must exec and exit cleanly: {status:?}"
        );
    }

    /// review3502 finding 1 coverage: the tolerance is BOUNDED. A lease
    /// that never frees must fail at the helper deadline (not succeed,
    /// not hang), and the helper must have actually retried the
    /// contention before giving up.
    #[test]
    fn reacquire_helper_exhausts_its_deadline_on_persistent_contention() {
        let (_g, dir) = owned_dir();
        // A real in-process holder: every attempt maps WouldBlock →
        // AlreadyHeld, deterministically.
        let _stuck = try_acquire_exclusive(&dir, LeaseMode::AppOwner).expect("stuck holder");
        let attempts = std::cell::Cell::new(0u32);
        let deadline = Duration::from_millis(300);
        let start = Instant::now();
        let result = reacquire_until(
            &dir,
            |d| {
                attempts.set(attempts.get() + 1);
                try_acquire_exclusive(d, LeaseMode::AppOwner)
            },
            deadline,
        );
        assert!(
            matches!(result, Err(OwnershipError::AlreadyHeld)),
            "persistent contention must surface AlreadyHeld, not success: {result:?}"
        );
        assert!(
            attempts.get() >= 2,
            "the helper must retry contention before the deadline ({} attempts)",
            attempts.get()
        );
        assert!(
            start.elapsed() >= deadline,
            "the deadline must be honored (waited {:?})",
            start.elapsed()
        );
        assert!(
            start.elapsed() < deadline + Duration::from_secs(2),
            "deadline exhaustion must be bounded, not a hang (waited {:?})",
            start.elapsed()
        );
    }

    /// review3502 finding 1 coverage: only `AlreadyHeld` is retryable. A
    /// non-contention error must pass through on the FIRST attempt,
    /// unchanged — the helper must never mask or retry real failures.
    #[test]
    fn reacquire_helper_passes_non_contention_errors_through_without_retry() {
        let (_g, dir) = owned_dir();
        let attempts = std::cell::Cell::new(0u32);
        let result = reacquire_until(
            &dir,
            |_| {
                attempts.set(attempts.get() + 1);
                Err(OwnershipError::Canonicalize(
                    PathBuf::from("/synthetic-passthrough-probe"),
                    std::io::Error::from_raw_os_error(1),
                ))
            },
            Duration::from_secs(5),
        );
        assert_eq!(
            attempts.get(),
            1,
            "non-AlreadyHeld errors must not be retried"
        );
        assert!(
            matches!(result, Err(OwnershipError::Canonicalize(_, _))),
            "the original error must be returned unchanged: {result:?}"
        );
    }

    #[test]
    fn error_display_never_leaks_paths() {
        let sentinel = "/Users/jane_doe/PatientPhiSecretDir/clinic.db";
        let path = PathBuf::from(sentinel);
        let io_err = || std::io::Error::from_raw_os_error(libc::ENOENT);

        let ownership_errs = [
            OwnershipError::DataDirMissing(path.clone()),
            OwnershipError::Canonicalize(path.clone(), io_err()),
            OwnershipError::Io(path.clone(), io_err()),
        ];
        for err in &ownership_errs {
            let rendered = err.to_string();
            assert!(
                !rendered.contains("PatientPhiSecretDir") && !rendered.contains("jane_doe"),
                "OwnershipError Display must not leak paths: {rendered}"
            );
        }

        let guard_errs = [
            ArtifactGuardError::UnsupportedFilesystem(path.clone(), io_err()),
            ArtifactGuardError::Io(path, io_err()),
        ];
        for err in &guard_errs {
            let rendered = err.to_string();
            assert!(
                !rendered.contains("PatientPhiSecretDir") && !rendered.contains("jane_doe"),
                "ArtifactGuardError Display must not leak paths: {rendered}"
            );
        }
    }
}
