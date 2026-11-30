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
    #[error("data directory does not exist: {0}")]
    DataDirMissing(PathBuf),
    /// The data directory could not be canonicalized (it could not be
    /// created, or is not accessible).
    #[error("cannot canonicalize data directory {0}: {1}")]
    Canonicalize(PathBuf, #[source] std::io::Error),
    /// The lock file could not be opened or locked.
    #[error("cannot acquire lease on {0}: {1}")]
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

impl DataDirLease {
    /// The mode this lease was acquired under.
    pub fn mode(&self) -> LeaseMode {
        self.mode
    }

    /// The canonical data directory this lease covers.
    pub fn canonical_dir(&self) -> &Path {
        &self.canonical_dir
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
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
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
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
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
    #[error("cannot canonicalize data directory {0} for the artifact guard: {1}")]
    UnsupportedFilesystem(PathBuf, #[source] std::io::Error),
    /// The lock file could not be opened or locked.
    #[error("cannot acquire artifact guard on {0}: {1}")]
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
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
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
    use tempfile::TempDir;

    fn owned_dir() -> (TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        (dir, path)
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
        // Released on drop: the next acquisition succeeds.
        try_acquire_exclusive(&dir, LeaseMode::AppOwner).expect("lease after release");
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
        try_acquire_exclusive(&dir, LeaseMode::ExclusiveMaintenance)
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
        try_acquire_shared(&dir).expect("reader after app exit");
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
        try_acquire_exclusive(&dir, LeaseMode::AppOwner)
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
    /// mutation guard and parks; the parent must observe Busy, then
    /// succeed after the child actually EXITS — process death, not a
    /// dropped thread handle (the Stage01 erratum).
    #[test]
    fn artifact_guard_child_parks_on_mutation() {
        // Parent-process invocation (no marker): nothing to assert here;
        // `artifact_guard_process_death_releases_for_next_process` is the
        // real assertion and spawns this test as the child.
        let Ok(dir) = std::env::var("FERRISCRIBE_ARTIFACT_GUARD_TEST_DIR") else {
            return;
        };
        let _guard =
            try_acquire_artifact_guard(std::path::Path::new(&dir), ArtifactAccess::Mutation)
                .expect("child acquires mutation guard");
        // Park until the parent kills us.
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    #[test]
    fn artifact_guard_process_death_releases_for_next_process() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ownership::tests::artifact_guard_child_parks_on_mutation",
                "--nocapture",
            ])
            .env("FERRISCRIBE_ARTIFACT_GUARD_TEST_DIR", dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child");
        // Wait for the child to take the guard (poll with a deadline).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            match try_acquire_artifact_guard(dir.path(), ArtifactAccess::Capture) {
                Err(ArtifactGuardError::Busy) => break, // child holds it
                Ok(g) => {
                    // Not yet acquired — release our probe and retry.
                    drop(g);
                    assert!(
                        std::time::Instant::now() < deadline,
                        "child never acquired the artifact guard"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(other) => panic!("unexpected artifact guard error: {other:?}"),
            }
        }
        // Kill the child (simulated process death) and verify the OS
        // releases the guard for the next process.
        child.kill().expect("kill child");
        child.wait().ok();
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
}
