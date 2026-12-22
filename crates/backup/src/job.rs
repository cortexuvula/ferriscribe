//! The shared backup job: build a snapshot, push it (when configured),
//! drill the TARGET's re-pulled copy, apply local retention, and persist
//! a machine-readable status. Used by BOTH the CLI (`backup-and-push`,
//! what launchd invokes) and the app's "Back up now" button — one code
//! path, so the button exercises exactly what the schedule runs.

use std::path::{Path, PathBuf};

use crate::drill;
use crate::snapshot;
use crate::source_remote::{self, CheckedSourceTransport, CurrentRead};
use crate::status::{self, BackupRunStatus, RemoteCandidateFacts};

/// Where off-machine copies go. The HTTP agent is append-only (a
/// compromised source cannot erase history); a folder store is writable
/// by this machine — easiest to set up, weaker under ransomware.
#[derive(Debug, Clone)]
pub enum BackupTarget {
    Agent { url: String, token: String },
    Folder { path: PathBuf },
}

/// Where the job reads/writes everything. `data_dir` is the app data root
/// (status file + local `backups/` staging live there).
pub struct JobConfig {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub recordings_dir: PathBuf,
    pub keystore_path: Option<PathBuf>,
    /// Target agent; `None` = local-only snapshot.
    pub target: Option<BackupTarget>,
    /// Local eligible-snapshot retention after a durable verified
    /// promotion (default 14). Anchors are ALWAYS protected regardless
    /// of this value (Stage04 B1b2 qualified retention).
    pub keep_local: usize,
    /// Explicit private-staging volume (Stage03 B1b1). `None` selects
    /// the destination volume automatically: the folder target for
    /// folder jobs, `data_dir/backups` for local-only. Agent targets
    /// use the local backups volume until promotion is observed.
    pub staging_root: Option<PathBuf>,
    /// Stage07 B2b2: imported NONSECRET source expectations — REQUIRED
    /// for agent targets (the job refuses before any upload without
    /// them) and ignored by folder/local targets. Never carries a
    /// verifier/admin credential.
    pub source_expectation: Option<medical_core::types::settings::BackupSourceQualification>,
    /// EXPLICIT loopback fixture seam (tests only): builds the checked
    /// transport through `qualified_loopback_test` instead of the
    /// production HTTPS constructors. Production callers never set it.
    pub transport_loopback_test: bool,
}

// Stage04 B1b2: the Stage03 temporary blanket no-prune hold was REMOVED
// behind the real tested protocol — automatic retention now runs only
// through the durable verified-anchor path (private staging → commit →
// stored-point/re-assembled exhaustive drill → authenticated anchor
// promotion → anchor-aware prune/GC under the store-wide guard).

/// Coarse progress phase attached to every [`JobEvent`] so live UI steppers
/// stay accurately synced with the actual stage in progress (including checks
/// and errors inside that stage) instead of guessing from text substrings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobPhase {
    Preparing,
    Copying,
    Verifying,
    Skipped,
}

impl JobPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Copying => "copying",
            Self::Verifying => "verifying",
            Self::Skipped => "skipped",
        }
    }
}

/// Human-facing progress lines (also emitted as app events). PHI-free.
#[derive(Debug, Clone)]
pub struct JobEvent {
    pub line: String,
    pub kind: JobEventKind,
    pub phase: JobPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobEventKind {
    Step,
    Ok,
    Fail,
}

/// Structured last-attempt outcome (Stage07 B2b2) — the exact contract
/// `backup_run_now` returns to EVERY consumer (CLI, API, Backup pane,
/// Wizard). `success()` stays STRICTLY verified; an
/// [`JobAttemptOutcome::AwaitingVerification`] run is a QUEUED upload,
/// never backup-verified, and CLI exit 0 for it means "queued", not
/// "verified".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobAttemptOutcome {
    Verified,
    AwaitingVerification,
    Failed,
    Skipped,
}

impl JobAttemptOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::AwaitingVerification => "awaitingVerification",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

/// Outcome of a run — `status` is written to disk on every real run
/// (success or failure); a `skipped` run (another job held the lock)
/// deliberately leaves the previous status untouched. A status WRITE
/// failure is surfaced explicitly (`status_write_failed`) — the run is
/// never reported as an ordinary complete success merely because the
/// event was logged, while the durable anchor (if promoted) is still
/// retained and distinguished as such.
pub struct JobOutcome {
    pub status: BackupRunStatus,
    pub events: Vec<JobEvent>,
    pub skipped: bool,
    /// Set when persisting the status file itself failed (visible
    /// honesty: the pane cannot silently show stale facts as fresh).
    pub status_write_failed: Option<String>,
}

impl JobOutcome {
    /// STRICTLY verified (Stage07 B2b2): a run is successful only when
    /// it did not fail AND promoted/observed a retention-qualified
    /// verified recovery point. A queued-but-unverified upload
    /// (`awaitingVerification`) is deliberately NOT success — use
    /// [`Self::outcome`] for the four-valued consumer contract.
    pub fn success(&self) -> bool {
        !self.skipped
            && self.outcome() == JobAttemptOutcome::Verified
            && self.status.failure.is_none()
            && self.status.drill_passed
            && self
                .status
                .verified_recovery_point
                .as_ref()
                .is_some_and(|p| p.retention_qualified)
    }

    /// The structured outcome every consumer renders (Stage07 B2b2):
    /// strictly-verified vs queued-upload vs failed vs skipped.
    pub fn outcome(&self) -> JobAttemptOutcome {
        match self.status.last_attempt_outcome.as_deref() {
            Some("verified") => JobAttemptOutcome::Verified,
            Some("awaitingVerification") => JobAttemptOutcome::AwaitingVerification,
            Some("skipped") => JobAttemptOutcome::Skipped,
            _ => JobAttemptOutcome::Failed,
        }
    }
}

/// Failure with partial progress, so a run that failed AFTER building
/// (or pushing) still records WHICH snapshot exists and where it went.
struct JobFail {
    msg: String,
    snapshot_id: Option<String>,
    pushed_to: Option<String>,
    destination_missing: bool,
}

impl JobFail {
    fn early(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            snapshot_id: None,
            pushed_to: None,
            destination_missing: false,
        }
    }

    /// Pre-build failure: the destination folder is not attached.
    fn early_missing(msg: impl Into<String>) -> Self {
        Self {
            destination_missing: true,
            ..Self::early(msg)
        }
    }
}

/// OS-backed lock file serializing jobs across processes (launchd sidecar vs
/// the app's run-now). The lock file inode is NEVER unlinked — the kernel
/// releases the flock/LockFileEx automatically if a holder crashes, eliminating
/// crash lockouts and steal-race windows.
const LOCK_FILE: &str = "backup.lock";

struct JobLock(std::fs::File);
impl Drop for JobLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

enum JobLockOutcome {
    Acquired(JobLock),
    Contended,
}

fn acquire_job_lock(data_dir: &Path) -> std::io::Result<JobLockOutcome> {
    let path = data_dir.join(LOCK_FILE);
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?
    };
    #[cfg(not(unix))]
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;

    // Call fs2::FileExt explicitly so WouldBlock/contention error kinds are
    // preserved uniformly across Unix and Windows.
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(JobLockOutcome::Acquired(JobLock(file))),
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
        {
            Ok(JobLockOutcome::Contended)
        }
        Err(e) => Err(e),
    }
}

/// Collects `JobEvent`s while invoking a live progress callback as each event
/// is produced (for in-app streaming progress without buffering until exit).
struct EventSink<'a, F: FnMut(&JobEvent)> {
    events: Vec<JobEvent>,
    on_event: &'a mut F,
    current_phase: JobPhase,
}

impl<'a, F: FnMut(&JobEvent)> EventSink<'a, F> {
    fn new(on_event: &'a mut F) -> Self {
        Self {
            events: Vec::new(),
            on_event,
            current_phase: JobPhase::Preparing,
        }
    }

    fn set_phase(&mut self, phase: JobPhase) {
        self.current_phase = phase;
    }

    fn push(&mut self, mut event: JobEvent) {
        event.phase = self.current_phase;
        (self.on_event)(&event);
        self.events.push(event);
    }

    fn into_vec(self) -> Vec<JobEvent> {
        self.events
    }
}

/// Run the full backup job. Never panics; failures become the status's
/// `failure` line plus a `Fail` event. Serialized across processes by a
/// lock file — an overlapping run returns a `skipped` outcome WITHOUT
/// touching the status file (the running job owns it).
///
/// Synchronous BY DESIGN: the CLI calls it from a plain main, and the
/// app's command wraps it in `tokio::task::spawn_blocking` (calling it
/// directly from an async worker would panic on the nested `block_on`).
pub fn run_backup_job(
    cfg: &JobConfig,
    db_key: [u8; 32],
    wrapping_key: [u8; 32],
    source_proof: &medical_db::ownership::DataDirLease,
) -> JobOutcome {
    run_backup_job_with_progress(cfg, db_key, wrapping_key, source_proof, |_| {})
}

/// Recursively copy `src` into `dst` (regular files and directories only).
fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            std::fs::copy(&from, &to)?;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "staged snapshot contains a non-regular filesystem entry",
            ));
        }
    }
    Ok(())
}

/// Copy `local_dir` into a unique temp sibling under `out_dir` (guaranteed
/// same filesystem as `out_dir/<snapshot_id>`) and atomically rename into
/// `out_dir/<snapshot_id>`. Cleans up the temp dir on any error.
fn copy_dir_to_temp_and_rename(
    local_dir: &Path,
    out_dir: &Path,
    snapshot_id: &str,
) -> std::io::Result<PathBuf> {
    struct TempGuard(Option<PathBuf>);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }
    let committed = out_dir.join(snapshot_id);
    let tmp = out_dir.join(format!(
        ".tmp-commit-{snapshot_id}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let mut guard = TempGuard(Some(tmp.clone()));
    copy_dir_recursive(local_dir, &tmp)?;
    std::fs::rename(&tmp, &committed)?;
    guard.0 = None;
    let _ = std::fs::remove_dir_all(local_dir);
    Ok(committed)
}

/// Publish a privately staged snapshot directory into `out_dir/<snapshot_id>`.
/// Uses fast same-filesystem `rename`, falling back to same-volume copy-to-temp
/// + atomic rename when `--staging-dir` sits on a different filesystem (`EXDEV`).
fn commit_staged_snapshot_dir(
    local_dir: &Path,
    out_dir: &Path,
    snapshot_id: &str,
) -> std::io::Result<PathBuf> {
    let committed = out_dir.join(snapshot_id);
    match std::fs::rename(local_dir, &committed) {
        Ok(()) => Ok(committed),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_dir_to_temp_and_rename(local_dir, out_dir, snapshot_id)
        }
        Err(e) => Err(e),
    }
}

/// Identical to [`run_backup_job`], honoring an explicit local snapshots
/// output directory (`out_dir`) when supplied (e.g., CLI `--out` emitted by
/// `schedule::schedule_args`); defaults to `cfg.data_dir/backups` when `None`.
pub fn run_backup_job_with_out_dir(
    cfg: &JobConfig,
    out_dir: Option<&Path>,
    db_key: [u8; 32],
    wrapping_key: [u8; 32],
    source_proof: &medical_db::ownership::DataDirLease,
) -> JobOutcome {
    run_backup_job_impl(cfg, out_dir, db_key, wrapping_key, source_proof, |_| {})
}

/// Identical to [`run_backup_job`], invoking `on_event` live as each progress
/// event is recorded while preserving every `awaitingVerification`, `skipped`,
/// and `status_write_failed` invariant.
pub fn run_backup_job_with_progress<F: FnMut(&JobEvent)>(
    cfg: &JobConfig,
    db_key: [u8; 32],
    wrapping_key: [u8; 32],
    source_proof: &medical_db::ownership::DataDirLease,
    on_event: F,
) -> JobOutcome {
    run_backup_job_impl(cfg, None, db_key, wrapping_key, source_proof, on_event)
}

fn run_backup_job_impl<F: FnMut(&JobEvent)>(
    cfg: &JobConfig,
    explicit_out_dir: Option<&Path>,
    db_key: [u8; 32],
    wrapping_key: [u8; 32],
    source_proof: &medical_db::ownership::DataDirLease,
    mut on_event: F,
) -> JobOutcome {
    let mut events = EventSink::new(&mut on_event);

    let _lock = match acquire_job_lock(&cfg.data_dir) {
        Ok(JobLockOutcome::Acquired(lock)) => lock,
        Ok(JobLockOutcome::Contended) => {
            events.set_phase(JobPhase::Skipped);
            events.push(step("skipped: another backup job is already running"));
            return JobOutcome {
                status: BackupRunStatus {
                    last_run_at: chrono::Utc::now(),
                    snapshot_id: None,
                    drill_passed: false,
                    pushed_to: None,
                    failure: Some("skipped: concurrent run".into()),
                    destination_missing: false,
                    coverage: None,
                    coverage_qualification: None,
                    verified_recovery_point: None,
                    last_attempt_outcome: Some("skipped".into()),
                    remote_candidate: None,
                },
                events: events.into_vec(),
                skipped: true,
                status_write_failed: None,
            };
        }
        Err(e) => {
            let msg = format!("job lock failed: {e}");
            events.push(fail(&msg));
            let prior = status::read_status(&cfg.data_dir);
            let status = BackupRunStatus {
                last_run_at: chrono::Utc::now(),
                snapshot_id: None,
                drill_passed: false,
                pushed_to: None,
                failure: Some(msg),
                destination_missing: false,
                coverage: None,
                coverage_qualification: None,
                verified_recovery_point: prior
                    .as_ref()
                    .and_then(|p| p.verified_recovery_point.clone()),
                last_attempt_outcome: Some("failed".into()),
                remote_candidate: prior.as_ref().and_then(|p| p.remote_candidate.clone()),
            };
            let status_write_failed = match status::write_status(&cfg.data_dir, &status) {
                Err(we) => {
                    let wmsg = format!("status persistence failed: {we}");
                    events.push(fail(&wmsg));
                    tracing::warn!(error = %we, "backup status write failed");
                    Some(wmsg)
                }
                Ok(()) => None,
            };
            return JobOutcome {
                status,
                events: events.into_vec(),
                skipped: false,
                status_write_failed,
            };
        }
    };

    // Durable pending-candidate facts from THIS run, hoisted out of the
    // run closure so a post-upload failure still records the accepted
    // upload honestly (Stage07 B2b2).
    let mut uploaded_candidate: Option<RemoteCandidateFacts> = None;
    // Attempt-level awaiting flag: the ATTEMPT queued an unverified
    // upload even when an older CURRENT anchor keeps protecting the
    // data (two distinct facts, never one green label).
    let mut attempt_awaiting = false;

    let mut run = |events: &mut EventSink<'_, F>| -> Result<BackupRunStatus, JobFail> {
        let out_dir = explicit_out_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cfg.data_dir.join("backups"));
        std::fs::create_dir_all(&out_dir)
            .map_err(|e| JobFail::early(format!("staging dir: {e}")))?;

        // Private 0700 drill/re-pull scratch root under data_dir (never
        // shared /tmp / %TEMP%). Holds a shared `.staging.lock` and sweeps
        // crash-abandoned leftovers inside `.drill-scratch`.
        let drill_scratch = drill::DrillScratchRoot::prepare(&cfg.data_dir)
            .map_err(|e| JobFail::early(format!("drill scratch dir: {e}")))?;
        let staging = drill_scratch.path().join(format!(
            "ferriscribe-job-staging-{}",
            uuid::Uuid::new_v4().simple()
        ));
        #[cfg(all(unix, feature = "synthetic-native"))]
        let staging = crate::synthetic_native::target_drill_staging(staging);
        struct StagingCleanup(PathBuf);
        impl Drop for StagingCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        // Declared after `drill_scratch` so `staging` is removed before the
        // shared `.staging.lock` is released on exit (pass or fail).
        let _staging_cleanup = StagingCleanup(staging.clone());

        // 0a. Stage07 B2b2: the TEMPORARY Agent BEFORE-upload hold is
        // REPLACED by the real source contract. An agent target is only
        // ever uploaded under imported NONSECRET expectations that (i)
        // name exactly this target URL, (ii) bind this machine's
        // wrapping-key recovery domain, and (iii) match the live
        // target's authenticated capabilities (protocol v1,
        // QUALIFIED_V1, identity, EXPECTED verifier epoch, allowed
        // scope) — all BEFORE any build, remote blob, commit or prune.
        // No verifier/admin credential exists on this side, ever.
        let agent_ctx: Option<(
            &medical_core::types::settings::BackupSourceQualification,
            String,
            String,
        )> = match &cfg.target {
            Some(BackupTarget::Agent { url, token }) => {
                let expect = cfg.source_expectation.as_ref().ok_or_else(|| {
                    JobFail::early(format!(
                        "remote target {} requires imported source qualification \
                         expectations — import the admin trust export in Settings → \
                         Backup (or the CLI config path) before any upload; no \
                         pretend attestation, no upload",
                        url
                    ))
                })?;
                source_remote::validate_against_local(expect, url, &wrapping_key)
                    .map_err(|e| JobFail::early(format!("source qualification: {e}")))?;
                Some((expect, url.clone(), token.clone()))
            }
            _ => None,
        };
        if let Some((expect, url, token)) = &agent_ctx {
            // Live capability preflight over the checked transport —
            // never under any store/DB/artifact lock, and before the
            // build so a legacy/future/conservative/mismatched target
            // costs no snapshot work.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| JobFail::early(format!("preflight runtime: {e}")))?;
            let preflight = rt.block_on(async {
                let transport = CheckedSourceTransport::build(
                    url,
                    token,
                    expect,
                    cfg.transport_loopback_test,
                    &out_dir,
                )
                .map_err(|e| JobFail::early(format!("checked transport: {e}")))?;
                let caps =
                    transport.retention.capabilities().await.map_err(|e| {
                        JobFail::early(format!("target capability probe failed: {e}"))
                    })?;
                source_remote::preflight_capabilities(&caps, expect)
                    .map_err(|e| JobFail::early(format!("target qualification preflight: {e}")))?;
                Ok::<(), JobFail>(())
            });
            preflight?;
            drop(rt);
            events.push(ok(&format!(
                "target preflight passed (protocol v1, QUALIFIED_V1, identity bound, scope {})",
                expect.scope
            )));
        }

        // 0b. Fail fast on a missing folder destination — BEFORE building.
        if let Some(BackupTarget::Folder { path }) = &cfg.target
            && !path.is_dir()
        {
            return Err(JobFail::early_missing(format!(
                "backup destination not available: {}",
                path.display()
            )));
        }

        // 0c. Stage04 B1b2: the canonical recovery root this run commits
        // into, and a PRIVATE hidden per-run staging area on the selected
        // destination volume (unique run dir with a flock liveness lock —
        // never the old shared `.ferriscribe-job-build` another source
        // could wipe). A local pre-anchor candidate never enters the
        // eligible snapshot namespace until it is renamed in under the
        // store guard below.
        let (store_root, layout) = match &cfg.target {
            Some(BackupTarget::Folder { path }) => {
                (path.clone(), crate::retention::StoreLayout::Folder)
            }
            _ => (out_dir.clone(), crate::retention::StoreLayout::Local),
        };
        let staging_volume: std::path::PathBuf = match &cfg.staging_root {
            Some(explicit) => {
                if !explicit.is_dir() {
                    return Err(JobFail::early(format!(
                        "staging directory {} is not available",
                        explicit.display()
                    )));
                }
                explicit.clone()
            }
            None => store_root.clone(),
        };
        let staging_area = crate::retention::create_staging_area(&staging_volume)
            .map_err(|e| JobFail::early(format!("private staging: {e}")))?;
        let build_dest = staging_area.path().to_path_buf();

        let build_scope = match &agent_ctx {
            Some((expect, _, _)) => crate::coverage::BackupScope::from_wire(&expect.scope)
                .ok_or_else(|| {
                    JobFail::early(format!(
                        "source qualification specifies unsupported scope '{}'",
                        expect.scope
                    ))
                })?,
            None => crate::coverage::BackupScope::Device,
        };

        events.push(step(
            "building v4 snapshot (private staged copies, DB-derived coverage)…",
        ));
        let build_result = snapshot::build_snapshot(
            &snapshot::BuildOptions {
                db_path: cfg.db_path.clone(),
                recordings_dir: cfg.recordings_dir.clone(),
                keystore_path: cfg.keystore_path.clone(),
                dest_dir: build_dest.clone(),
                db_key,
                wrapping_key,
                staging: snapshot::StagingMode::PrivateCopy,
                scope: build_scope,
                staging_root: Some(build_dest.clone()),
                capacity_probe: None,
                capture_observer: None,
            },
            source_proof,
        );
        let receipt = match build_result {
            Ok(r) => r,
            Err(e) => {
                staging_area.cleanup();
                return Err(JobFail::early(format!("snapshot build failed: {e}")));
            }
        };
        let summary = receipt
            .coverage_summary
            .clone()
            .expect("v4 receipts carry a coverage summary");
        events.push(ok(&format!(
            "snapshot {} built ({} bytes; scope {}: {} captured / {} remote-excluded / {} pending / {} missing / {} unknown / {} audio-free / {} pending reservation(s))",
            receipt.snapshot_id,
            receipt.total_bytes,
            summary.scope,
            summary.captured,
            summary.excluded_remote,
            summary.pending,
            summary.missing_required,
            summary.unknown,
            summary.audio_free,
            summary.pending_reservations
        )));
        let local_dir = build_dest.join(&receipt.snapshot_id);
        let built = receipt.snapshot_id.clone();

        // 2. SOURCE drill on the private staged snapshot, BEFORE any
        // transfer/commit: a source that cannot be restored must not
        // produce a normal commit anywhere.
        events.push(step(
            "drilling the source's private staged copy (exhaustive v4)",
        ));
        let source_drill =
            drill::run_drill_with_scratch_root(&local_dir, &wrapping_key, drill_scratch.path());
        for check in &source_drill.checks {
            events.push(ok(check));
        }
        if !source_drill.passed {
            for failure in &source_drill.failures {
                events.push(fail(failure));
            }
            staging_area.cleanup();
            return Err(JobFail {
                msg: format!(
                    "source drill failed (no commit): {}",
                    source_drill
                        .failures
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "drill failed".into())
                ),
                snapshot_id: Some(receipt.snapshot_id),
                pushed_to: None,
                destination_missing: false,
            });
        }
        // Coverage qualification gate before commit.
        if !summary.qualifies() {
            staging_area.cleanup();
            return Err(JobFail {
                msg: format!(
                    "coverage not qualified for commit: missing_required={}, unknown={}, \
                     excluded_remote={}, pending={}, pending_reservations={} — \
                     capture refused to certify an incomplete {} snapshot",
                    summary.missing_required,
                    summary.unknown,
                    summary.excluded_remote,
                    summary.pending,
                    summary.pending_reservations,
                    summary.scope
                ),
                snapshot_id: Some(receipt.snapshot_id),
                pushed_to: None,
                destination_missing: false,
            });
        }

        // 3. Commit → stored-point drill → durable promotion → qualified
        // retention, ALL under the store-wide retention guard (Stage04
        // B1b2). The Capture artifact guard was released when
        // build_snapshot returned; no DB transaction and no network run
        // under the store guard.
        let busy_fail = |e: crate::retention::RetentionError| JobFail {
            msg: format!("retention store: {e}"),
            snapshot_id: Some(built.clone()),
            pushed_to: None,
            destination_missing: false,
        };
        let mut pushed_to: Option<String> = None;
        let mut verified_point: Option<status::VerifiedRecoveryPoint> = None;
        let commit: Result<(), JobFail> = match &cfg.target {
            Some(BackupTarget::Agent { url, token }) => {
                let expect = agent_ctx
                    .as_ref()
                    .map(|(e, _, _)| *e)
                    .expect("validated in step 0a");
                // (a) LOCAL durable commit of the private staged candidate
                // under the store guard — the recoverable local copy that
                // must survive target-copy failure, supersession and
                // KEEP_N=1. No network under the guard.
                let guard = crate::retention::acquire_store_guard(&out_dir).map_err(busy_fail)?;
                let local_commit: Result<(), JobFail> = (|| {
                    guard.revalidate().map_err(|e| JobFail {
                        msg: format!("retention store: {e}"),
                        snapshot_id: Some(built.clone()),
                        pushed_to: None,
                        destination_missing: false,
                    })?;
                    crate::retention::precheck_domain(&guard, &wrapping_key).map_err(|e| {
                        JobFail {
                            msg: format!("retention precheck refused: {e}"),
                            snapshot_id: Some(built.clone()),
                            pushed_to: None,
                            destination_missing: false,
                        }
                    })?;
                    commit_staged_snapshot_dir(&local_dir, &out_dir, &built).map_err(|e| {
                        JobFail {
                            msg: format!("local commit failed: {e}"),
                            snapshot_id: Some(built.clone()),
                            pushed_to: None,
                            destination_missing: false,
                        }
                    })?;
                    Ok(())
                })();
                guard.unlock();
                local_commit?;
                pushed_to = Some(url.clone());

                // (b) Qualified upload + bounded CURRENT readback over the
                // checked transport — no store/DB/artifact locks held
                // across the network (Stage07 B2b2 §3–4).
                events.set_phase(JobPhase::Copying);
                events.push(step("uploading encrypted snapshot to backup server…"));
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| JobFail {
                        msg: format!("upload runtime: {e}"),
                        snapshot_id: Some(built.clone()),
                        pushed_to: pushed_to.clone(),
                        destination_missing: false,
                    })?;
                let built_for_closure = built.clone();
                let upload: Result<Option<(RemoteCandidateFacts, CurrentRead)>, JobFail> = rt
                    .block_on(async {
                        let transport = CheckedSourceTransport::build(
                            url,
                            token,
                            expect,
                            cfg.transport_loopback_test,
                            &out_dir,
                        )
                        .map_err(|e| JobFail {
                            msg: format!("checked transport: {e}"),
                            snapshot_id: Some(built_for_closure.clone()),
                            pushed_to: pushed_to.clone(),
                            destination_missing: false,
                        })?;
                        let (_receipt, stats, commit_ack) = transport
                            .push
                            .push_snapshot_qualified(
                                &out_dir.join(&built_for_closure),
                                // None: v4 payloads are private staged copies —
                                // never a live audio fallback.
                                None,
                                &wrapping_key,
                                &source_remote::qualification_context(expect),
                            )
                            .await
                            .map_err(|e| JobFail {
                                msg: format!("qualified upload failed: {e}"),
                                snapshot_id: Some(built_for_closure.clone()),
                                pushed_to: pushed_to.clone(),
                                destination_missing: false,
                            })?;
                        events.push(ok(&format!(
                            "upload accepted by target ({} new blob(s), {} already present) — \
                         transport-committed, NOT yet verified",
                            stats.uploaded, stats.skipped
                        )));
                        // The ACK is upload acceptance ONLY. Validate the
                        // returned identity and durably retain the pending
                        // candidate facts.
                        if commit_ack.status
                            != crate::remote_retention::STATUS_TRANSPORT_COMMITTED_UNQUALIFIED
                        {
                            return Err(JobFail {
                                msg: format!(
                                    "unexpected commit ack status {:?}",
                                    commit_ack.status
                                ),
                                snapshot_id: Some(built_for_closure.clone()),
                                pushed_to: pushed_to.clone(),
                                destination_missing: false,
                            });
                        }
                        if commit_ack.snapshot_id != built_for_closure
                            || commit_ack.commit_sequence == 0
                            || commit_ack.envelope_sha256.len() != 64
                        {
                            return Err(JobFail {
                                msg: "commit ack identity does not match the uploaded \
                                  snapshot — refusing to record it as a candidate"
                                    .into(),
                                snapshot_id: Some(built_for_closure.clone()),
                                pushed_to: pushed_to.clone(),
                                destination_missing: false,
                            });
                        }
                        let pending = RemoteCandidateFacts {
                            target_id: expect.target_id.clone(),
                            recovery_domain: expect.recovery_domain.clone(),
                            key_epoch: expect.key_epoch,
                            verifier_epoch: expect.verifier_epoch,
                            scope: expect.scope.clone(),
                            snapshot_id: commit_ack.snapshot_id.clone(),
                            envelope_sha256: commit_ack.envelope_sha256.clone(),
                            commit_sequence: commit_ack.commit_sequence,
                        };
                        // (c) Bounded CURRENT readback — an observation of the
                        // INDEPENDENT verifier's promotion, never a wait, never
                        // a spawn, never a challenge.
                        events.set_phase(JobPhase::Verifying);
                        events.push(step("checking remote verification status…"));
                        let current =
                            source_remote::read_current(&transport.retention, expect).await;
                        Ok(Some((pending, current)))
                    });
                let (pending, current) = upload?.expect("pending facts recorded");
                uploaded_candidate = Some(pending.clone());

                match current {
                    CurrentRead::Current(f) if f.matches_candidate(&pending) => {
                        // Independent promotion observed for THIS candidate:
                        // record the verified remote point and restore
                        // normal anchor-aware local retention under the
                        // store guard.
                        verified_point = Some(status::VerifiedRecoveryPoint {
                            snapshot_id: f.snapshot_id.clone(),
                            verified_at: f.verified_at,
                            scope: f.scope.clone(),
                            coverage: f.coverage.clone(),
                            envelope_sha256: f.envelope_sha256.clone(),
                            anchor_generation: f.generation,
                            destination_kind: "agent".into(),
                            root_id: f.target_id.clone(),
                            retention_qualified: true,
                            commit_sequence: Some(f.commit_sequence),
                            evidence_sha256: Some(f.evidence_sha256.clone()),
                        });
                        events.push(ok(&format!(
                            "independent verifier promotion observed: CURRENT remote \
                             anchor (commit #{}, generation {})",
                            f.commit_sequence, f.generation
                        )));
                        let guard =
                            crate::retention::acquire_store_guard(&out_dir).map_err(busy_fail)?;
                        let pruned: Result<(), JobFail> = (|| {
                            let pruned = prune_agent_local_under_guard(
                                &guard,
                                &wrapping_key,
                                cfg.keep_local.max(1),
                                &f.snapshot_id,
                                &built,
                            )
                            .map_err(|e| JobFail {
                                msg: format!("qualified local retention refused: {e}"),
                                snapshot_id: Some(built.clone()),
                                pushed_to: pushed_to.clone(),
                                destination_missing: false,
                            })?;
                            if !pruned.is_empty() {
                                events.push(step(&format!(
                                    "local retention: removed {} old snapshot(s) \
                                     (current remote anchor's copy protected)",
                                    pruned.len()
                                )));
                            }
                            Ok(())
                        })();
                        guard.unlock();
                        pruned?;
                        Ok(())
                    }
                    CurrentRead::Current(older) => {
                        // An OLDER point is still the verified current
                        // anchor while the new upload awaits verification.
                        // Preserve its exact verified facts (including its
                        // own verified coverage, never the unverified new
                        // snapshot's summary) and prune excess local
                        // snapshots past `keep_local` while protecting both
                        // the confirmed remote anchor's local copy (if
                        // present) and the newest pending candidate.
                        verified_point = Some(status::VerifiedRecoveryPoint {
                            snapshot_id: older.snapshot_id.clone(),
                            verified_at: older.verified_at,
                            scope: older.scope.clone(),
                            coverage: older.coverage.clone(),
                            envelope_sha256: older.envelope_sha256.clone(),
                            anchor_generation: older.generation,
                            destination_kind: "agent".into(),
                            root_id: older.target_id.clone(),
                            retention_qualified: true,
                            commit_sequence: Some(older.commit_sequence),
                            evidence_sha256: Some(older.evidence_sha256.clone()),
                        });
                        events.push(step(&format!(
                            "upload queued (commit #{}); awaiting independent verification \
                             — current anchor retained (commit #{})",
                            pending.commit_sequence, older.commit_sequence
                        )));
                        attempt_awaiting = true;
                        let guard =
                            crate::retention::acquire_store_guard(&out_dir).map_err(busy_fail)?;
                        let pruned: Result<(), JobFail> = (|| {
                            let pruned = prune_agent_local_under_guard(
                                &guard,
                                &wrapping_key,
                                cfg.keep_local.max(1),
                                &older.snapshot_id,
                                &built,
                            )
                            .map_err(|e| JobFail {
                                msg: format!("qualified local retention refused: {e}"),
                                snapshot_id: Some(built.clone()),
                                pushed_to: pushed_to.clone(),
                                destination_missing: false,
                            })?;
                            if !pruned.is_empty() {
                                events.push(step(&format!(
                                    "local retention: removed {} old snapshot(s) \
                                     (confirmed remote anchor and newest pending candidate protected)",
                                    pruned.len()
                                )));
                            }
                            Ok(())
                        })();
                        guard.unlock();
                        pruned?;
                        Ok(())
                    }
                    CurrentRead::NoAnchor => {
                        events.push(step(&format!(
                            "upload queued (commit #{}) — awaiting independent \
                             verification; not protected yet",
                            pending.commit_sequence
                        )));
                        attempt_awaiting = true;
                        Ok(())
                    }
                    CurrentRead::Unavailable(m) => {
                        // The upload IS durably accepted; the readback is a
                        // separate, honestly-reported availability fact —
                        // never a re-labelled success or a deleted
                        // recovery state.
                        events.push(step(&format!(
                            "upload queued (commit #{}); current-read unavailable: {}",
                            pending.commit_sequence,
                            m.chars().take(160).collect::<String>()
                        )));
                        attempt_awaiting = true;
                        Ok(())
                    }
                    CurrentRead::Unqualified(m) => {
                        events.push(step(&format!(
                            "upload queued (commit #{}); current-read refused: {}",
                            pending.commit_sequence,
                            m.chars().take(160).collect::<String>()
                        )));
                        attempt_awaiting = true;
                        Ok(())
                    }
                }
            }
            Some(BackupTarget::Folder { path }) => {
                let guard = crate::retention::acquire_store_guard(path).map_err(busy_fail)?;
                let outcome = (|| -> Result<(), JobFail> {
                    guard.revalidate().map_err(|e| JobFail {
                        msg: format!("retention store: {e}"),
                        snapshot_id: Some(built.clone()),
                        pushed_to: None,
                        destination_missing: false,
                    })?;
                    // Foreign-domain / corrupt-state precheck BEFORE any
                    // publication into this store.
                    crate::retention::precheck_domain(&guard, &wrapping_key).map_err(|e| {
                        JobFail {
                            msg: format!("retention precheck refused: {e}"),
                            snapshot_id: Some(built.clone()),
                            pushed_to: None,
                            destination_missing: false,
                        }
                    })?;
                    // CAS publication from the PRIVATE payloads only (no
                    // later reads from live audio).
                    events.set_phase(JobPhase::Copying);
                    events.push(step("copying encrypted snapshot to backup folder…"));
                    let (_pushed, push_stats) = crate::store::push_to_folder(
                        &local_dir,
                        path,
                        // None: v4 payloads are private staged copies — never
                        // stream from the live recordings source.
                        None,
                        &wrapping_key,
                    )
                    .map_err(|e| JobFail {
                        msg: format!("push failed: {e}"),
                        snapshot_id: Some(built.clone()),
                        pushed_to: None,
                        destination_missing: false,
                    })?;
                    events.push(ok(&format!(
                        "pushed to {} ({} new blob(s), {} already present) — private payloads only",
                        path.display(),
                        push_stats.uploaded,
                        push_stats.skipped
                    )));
                    pushed_to = Some(path.display().to_string());

                    // Exact re-assembled TARGET copy + exhaustive drill.
                    events.set_phase(JobPhase::Verifying);
                    events.push(step(
                        "drilling the target copy (re-assembled + exhaustive v4)",
                    ));
                    medical_security::secure_fs::ensure_private_dir(&staging).map_err(|e| {
                        JobFail {
                            msg: format!("drill staging: {e}"),
                            snapshot_id: Some(built.clone()),
                            pushed_to: pushed_to.clone(),
                            destination_missing: false,
                        }
                    })?;
                    let assembled = crate::store::assemble_from_folder(
                        path,
                        Some(&built),
                        &staging,
                        &wrapping_key,
                    )
                    .map_err(|e| JobFail {
                        msg: format!("re-assemble failed: {e}"),
                        snapshot_id: Some(built.clone()),
                        pushed_to: pushed_to.clone(),
                        destination_missing: false,
                    })?;
                    #[cfg(all(unix, feature = "synthetic-native"))]
                    crate::synthetic_native::before_target_drill(&assembled).map_err(|_| {
                        JobFail {
                            msg: "synthetic target drill fault could not be armed safely".into(),
                            snapshot_id: Some(built.clone()),
                            pushed_to: pushed_to.clone(),
                            destination_missing: false,
                        }
                    })?;
                    let target_drill = drill::run_drill_with_scratch_root(
                        &assembled,
                        &wrapping_key,
                        drill_scratch.path(),
                    );
                    for check in &target_drill.checks {
                        events.push(ok(check));
                    }
                    if !target_drill.passed {
                        for failure in &target_drill.failures {
                            events.push(fail(failure));
                        }
                        return Err(JobFail {
                            msg: format!(
                                "target drill failed (prior recovery points retained): {}",
                                target_drill
                                    .failures
                                    .first()
                                    .cloned()
                                    .unwrap_or_else(|| "drill failed".into())
                            ),
                            snapshot_id: Some(built.clone()),
                            pushed_to: pushed_to.clone(),
                            destination_missing: false,
                        });
                    }

                    // Durable verified-anchor promotion (binds the exact
                    // stored envelope; root assigns the commit sequence).
                    let promotion = crate::retention::promote_anchor(
                        &guard,
                        &crate::retention::PromoteArgs {
                            layout,
                            snapshot_id: &built,
                            scope: crate::coverage::BackupScope::Device,
                            coverage: summary.clone(),
                            wrapping_key: &wrapping_key,
                        },
                    )
                    .map_err(|e| JobFail {
                        msg: format!("anchor promotion refused: {e}"),
                        snapshot_id: Some(built.clone()),
                        pushed_to: pushed_to.clone(),
                        destination_missing: false,
                    })?;
                    verified_point = Some(point_from_facts(promotion.facts(), layout));
                    events.push(ok(&format!(
                        "durable recovery anchor verified ({} scope, generation {}, commit #{})",
                        promotion.facts().scope,
                        promotion.facts().generation,
                        promotion.facts().commit_sequence
                    )));

                    // Qualified retention AFTER durable promotion — never
                    // upon upload/commit or just a source drill.
                    let pruned = crate::retention::prune_folder_under_guard(
                        &guard,
                        &wrapping_key,
                        crate::store::DEFAULT_FOLDER_KEEP,
                    )
                    .map_err(|e| JobFail {
                        msg: format!("qualified folder retention refused: {e}"),
                        snapshot_id: Some(built.clone()),
                        pushed_to: pushed_to.clone(),
                        destination_missing: false,
                    })?;
                    if !pruned.is_empty() {
                        events.push(step(&format!(
                            "folder retention: removed {} old snapshot(s) (anchors protected)",
                            pruned.len()
                        )));
                    }
                    Ok(())
                })();
                guard.unlock();
                outcome
            }
            None => {
                let guard = crate::retention::acquire_store_guard(&out_dir).map_err(busy_fail)?;
                let outcome = (|| -> Result<(), JobFail> {
                    guard.revalidate().map_err(|e| JobFail {
                        msg: format!("retention store: {e}"),
                        snapshot_id: Some(built.clone()),
                        pushed_to: None,
                        destination_missing: false,
                    })?;
                    // Foreign-domain / corrupt-state precheck BEFORE the
                    // local commit.
                    crate::retention::precheck_domain(&guard, &wrapping_key).map_err(|e| {
                        JobFail {
                            msg: format!("retention precheck refused: {e}"),
                            snapshot_id: Some(built.clone()),
                            pushed_to: None,
                            destination_missing: false,
                        }
                    })?;
                    // Commit: same-volume rename of the private staged
                    // candidate into the eligible local namespace — the
                    // store guard is held across the rename.
                    events.set_phase(JobPhase::Copying);
                    events.push(step("committing encrypted snapshot to local backup store…"));
                    let committed = commit_staged_snapshot_dir(&local_dir, &out_dir, &built)
                        .map_err(|e| JobFail {
                            msg: format!("local commit failed: {e}"),
                            snapshot_id: Some(built.clone()),
                            pushed_to: None,
                            destination_missing: false,
                        })?;
                    // Exhaustive drill on the STORED local point (not the
                    // staged copy) immediately before promotion.
                    events.set_phase(JobPhase::Verifying);
                    events.push(step("drilling the stored local point (exhaustive v4)"));
                    let stored_drill = drill::run_drill_with_scratch_root(
                        &committed,
                        &wrapping_key,
                        drill_scratch.path(),
                    );
                    for check in &stored_drill.checks {
                        events.push(ok(check));
                    }
                    if !stored_drill.passed {
                        for failure in &stored_drill.failures {
                            events.push(fail(failure));
                        }
                        return Err(JobFail {
                            msg: format!(
                                "stored local point drill failed (prior recovery points \
                                 retained): {}",
                                stored_drill
                                    .failures
                                    .first()
                                    .cloned()
                                    .unwrap_or_else(|| "drill failed".into())
                            ),
                            snapshot_id: Some(built.clone()),
                            pushed_to: None,
                            destination_missing: false,
                        });
                    }

                    let promotion = crate::retention::promote_anchor(
                        &guard,
                        &crate::retention::PromoteArgs {
                            layout,
                            snapshot_id: &built,
                            scope: crate::coverage::BackupScope::Device,
                            coverage: summary.clone(),
                            wrapping_key: &wrapping_key,
                        },
                    )
                    .map_err(|e| JobFail {
                        msg: format!("anchor promotion refused: {e}"),
                        snapshot_id: Some(built.clone()),
                        pushed_to: None,
                        destination_missing: false,
                    })?;
                    verified_point = Some(point_from_facts(promotion.facts(), layout));
                    events.push(ok(&format!(
                        "durable recovery anchor verified ({} scope, generation {}, commit #{})",
                        promotion.facts().scope,
                        promotion.facts().generation,
                        promotion.facts().commit_sequence
                    )));

                    // Qualified local retention (keep_local, anchors
                    // protected) after durable promotion.
                    let keep = cfg.keep_local.max(1);
                    let pruned =
                        crate::retention::prune_local_under_guard(&guard, &wrapping_key, keep)
                            .map_err(|e| JobFail {
                                msg: format!("qualified local retention refused: {e}"),
                                snapshot_id: Some(built.clone()),
                                pushed_to: None,
                                destination_missing: false,
                            })?;
                    if !pruned.is_empty() {
                        events.push(step(&format!(
                            "local retention: removed {} old snapshot(s) (anchors protected)",
                            pruned.len()
                        )));
                    }
                    Ok(())
                })();
                guard.unlock();
                outcome
            }
        };
        staging_area.cleanup();
        commit?;

        let qualification = if summary.qualifies() {
            summary.scope.clone()
        } else {
            format!("UNQUALIFIED({})", summary.scope)
        };
        Ok(BackupRunStatus {
            last_run_at: chrono::Utc::now(),
            snapshot_id: Some(receipt.snapshot_id),
            drill_passed: true,
            pushed_to,
            failure: None,
            destination_missing: false,
            coverage: Some(summary),
            coverage_qualification: Some(qualification),
            verified_recovery_point: verified_point,
            last_attempt_outcome: None,
            remote_candidate: uploaded_candidate.clone(),
        })
    };

    let mut status = match run(&mut events) {
        Ok(s) => s,
        Err(f) => {
            events.push(fail(&f.msg));
            // Stage04 B1b2: a failed attempt RETAINS the previous
            // verified-recovery-point facts — the failed attempt can never
            // masquerade as a new verification, and prior verified facts
            // are never erased. Missing-drive runs already follow the
            // same carry-forward rule below.
            let prior = status::read_status(&cfg.data_dir);
            if f.destination_missing {
                // A missing destination (USB drive unplugged) is a WAITING
                // state, not a protection failure: the last successful
                // snapshot is still on the drive and restorable. Preserve
                // its facts instead of clobbering them with a red
                // "drill failed" — the pane shows "waiting for drive".
                BackupRunStatus {
                    last_run_at: chrono::Utc::now(),
                    snapshot_id: f
                        .snapshot_id
                        .or(prior.as_ref().and_then(|p| p.snapshot_id.clone())),
                    drill_passed: prior.as_ref().is_some_and(|p| p.drill_passed),
                    pushed_to: prior.as_ref().and_then(|p| p.pushed_to.clone()),
                    failure: Some(f.msg),
                    destination_missing: true,
                    coverage: prior.as_ref().and_then(|p| p.coverage.clone()),
                    coverage_qualification: prior
                        .as_ref()
                        .and_then(|p| p.coverage_qualification.clone()),
                    verified_recovery_point: prior
                        .as_ref()
                        .and_then(|p| p.verified_recovery_point.clone()),
                    last_attempt_outcome: None,
                    remote_candidate: uploaded_candidate
                        .clone()
                        .or_else(|| prior.as_ref().and_then(|p| p.remote_candidate.clone())),
                }
            } else {
                BackupRunStatus {
                    last_run_at: chrono::Utc::now(),
                    snapshot_id: f.snapshot_id,
                    drill_passed: false,
                    pushed_to: f.pushed_to,
                    failure: Some(f.msg),
                    destination_missing: f.destination_missing,
                    coverage: None,
                    coverage_qualification: None,
                    verified_recovery_point: prior
                        .as_ref()
                        .and_then(|p| p.verified_recovery_point.clone()),
                    last_attempt_outcome: None,
                    remote_candidate: uploaded_candidate
                        .clone()
                        .or_else(|| prior.as_ref().and_then(|p| p.remote_candidate.clone())),
                }
            }
        }
    };
    // Stage07 B2b2: classify the structured ATTEMPT outcome before the
    // status write so the persisted file and every consumer DTO agree.
    // `verified` requires this attempt's promotion observation (or a
    // local/folder durable promotion); a queued upload is
    // `awaitingVerification` even while an older CURRENT anchor still
    // protects the data.
    status.last_attempt_outcome = Some(
        if status.failure.is_none()
            && status.drill_passed
            && !attempt_awaiting
            && status
                .verified_recovery_point
                .as_ref()
                .is_some_and(|p| p.retention_qualified)
        {
            "verified"
        } else if status.failure.is_none()
            && status.drill_passed
            && (attempt_awaiting || status.remote_candidate.is_some())
        {
            "awaitingVerification"
        } else if status.failure.is_none() && status.drill_passed {
            "verified"
        } else {
            "failed"
        }
        .to_string(),
    );

    // Status is written even on failure — a red pane beats a stale pane.
    // If the write itself fails, say so loudly instead of vanishing: the
    // outcome carries `status_write_failed` so the caller cannot report
    // an ordinary complete success over an unpersisted status.
    let status_write_failed = match status::write_status(&cfg.data_dir, &status) {
        Err(e) => {
            let msg = format!("status persistence failed: {e}");
            events.push(fail(&msg));
            tracing::warn!(error = %e, "backup status write failed");
            Some(msg)
        }
        Ok(()) => None,
    };
    JobOutcome {
        status,
        events: events.into_vec(),
        skipped: false,
        status_write_failed,
    }
}

/// Prune older local private-copy snapshots on Agent runs once a confirmed
/// remote anchor exists. Always protects:
/// - `protected_anchor` (the confirmed remote anchor's local copy, if present),
/// - `newest_pending` (the newly built candidate `snap_id`), and
/// - any locally-managed anchor IDs when `out_dir` also carries a managed
///   local anchor state (refusing on corrupt/foreign local anchor state).
fn prune_agent_local_under_guard(
    guard: &crate::retention::StoreGuard,
    wrapping_key: &[u8; 32],
    keep: usize,
    protected_anchor: &str,
    newest_pending: &str,
) -> Result<Vec<String>, crate::retention::RetentionError> {
    guard.revalidate()?;
    let root = guard.canonical_root();

    let mut protected: std::collections::HashSet<String> = std::collections::HashSet::new();
    protected.insert(protected_anchor.to_string());
    protected.insert(newest_pending.to_string());

    let managed_anchors: Vec<String> = match crate::retention::read_anchor_state(root, wrapping_key)
    {
        crate::retention::AnchorState::Refused(reason) => {
            return Err(crate::retention::RetentionError::Refused(reason));
        }
        crate::retention::AnchorState::UnmanagedRoot => Vec::new(),
        crate::retention::AnchorState::Managed(state) => {
            state.anchors.into_iter().map(|a| a.snapshot_id).collect()
        }
    };
    for id in &managed_anchors {
        protected.insert(id.clone());
    }

    let mut dated: Vec<(chrono::DateTime<chrono::Utc>, PathBuf, String)> = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let dir = entry?.path();
        if !dir.is_dir() {
            continue;
        }
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with('.') {
            continue; // hidden: lock/state/staging — never eligible
        }
        let Ok(bytes) = std::fs::read(dir.join(snapshot::RECEIPT_FILE)) else {
            continue; // never delete what can't be dated/validated
        };
        let Ok(receipt) = serde_json::from_slice::<snapshot::SnapshotReceipt>(&bytes) else {
            continue;
        };
        if receipt.snapshot_id != name {
            continue;
        }
        dated.push((receipt.created_at, dir, receipt.snapshot_id));
    }

    for id in &managed_anchors {
        if !dated.iter().any(|(_, _, d)| d == id) {
            return Err(crate::retention::RetentionError::Refused(format!(
                "anchored local snapshot {id} missing — refusing to prune"
            )));
        }
    }

    dated.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.2.cmp(&a.2)));
    let keep = keep.max(1);
    let mut budget_used = 0usize;
    let mut pruned = Vec::new();
    for (_, dir, id) in dated {
        if protected.contains(&id) {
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
    Ok(pruned)
}

/// Map durable promotion facts into the persisted verified-point object
/// (`retention_qualified` — the anchor state authenticated AND bound the
/// exact stored envelope at promotion time).
fn point_from_facts(
    facts: &crate::retention::PromotionFacts,
    layout: crate::retention::StoreLayout,
) -> status::VerifiedRecoveryPoint {
    status::VerifiedRecoveryPoint {
        snapshot_id: facts.snapshot_id.clone(),
        verified_at: facts.verified_at,
        scope: facts.scope.clone(),
        coverage: facts.coverage.clone(),
        envelope_sha256: facts.envelope_sha256.clone(),
        anchor_generation: facts.generation,
        destination_kind: layout.destination_kind().to_string(),
        root_id: facts.root_id.clone(),
        retention_qualified: true,
        commit_sequence: Some(facts.commit_sequence),
        evidence_sha256: None,
    }
}

fn step(line: &str) -> JobEvent {
    JobEvent {
        line: line.into(),
        kind: JobEventKind::Step,
        phase: JobPhase::Preparing,
    }
}
fn ok(line: &str) -> JobEvent {
    JobEvent {
        line: line.into(),
        kind: JobEventKind::Ok,
        phase: JobPhase::Preparing,
    }
}
fn fail(line: &str) -> JobEvent {
    JobEvent {
        line: line.into(),
        kind: JobEventKind::Fail,
        phase: JobPhase::Preparing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::recordings::RecordingsRepo;
    use medical_security::file_crypto;

    fn fixture_db(data: &Path, db_key: [u8; 32]) -> (PathBuf, PathBuf) {
        let db_path = data.join("medical.db");
        let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
        {
            let conn = database.conn().unwrap();
            RecordingsRepo::insert(
                &conn,
                &Recording::new("a.enc".to_string(), data.join("recordings").join("a.enc")),
            )
            .unwrap();
        }
        drop(database);
        let recordings = data.join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = file_crypto::derive_file_key(&db_key);
        std::fs::write(
            recordings.join("a.enc"),
            file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF audio").unwrap(),
        )
        .unwrap();
        (db_path, recordings)
    }

    #[test]
    fn job_runs_local_backup_and_writes_passing_status() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0x31u8; 32];
        let wrapping = [0x42u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(outcome.success(), "events: {:?}", outcome.events);
        assert!(!outcome.skipped);
        assert!(outcome.status.snapshot_id.is_some());
        let persisted = status::read_status(data.path()).unwrap();
        assert!(persisted.drill_passed);
        assert!(persisted.snapshot_id.is_some());

        // The OS lock is released when the job finishes (the lockfile inode
        // is intentionally not unlinked, so a fresh acquisition succeeds immediately).
        assert!(
            matches!(
                acquire_job_lock(data.path()).expect("re-acquire job lock"),
                JobLockOutcome::Acquired(_)
            ),
            "OS lock must be released when the job finishes"
        );
    }

    // G1 (R1 CR-1): the real app-owned-helper POSITIVE — the app itself
    // runs the backup job in-process while holding its AppOwner
    // (exclusive) data-dir lease, because the artifact Capture guard is
    // independent of data-dir lease exclusivity (ownership.rs
    // `artifact_guard_is_independent_of_the_data_dir_lease`). The run
    // must be a QUALIFIED success, not merely non-failing.
    #[test]
    fn g1_app_owned_helper_runs_job_under_app_owner_lease_with_qualified_success() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0x71u8; 32];
        let wrapping = [0x72u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease = medical_db::ownership::try_acquire_exclusive(
            data.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("AppOwner-mode source-proof lease");
        let outcome = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(
            outcome.success(),
            "app-owned helper run must succeed: {:?}",
            outcome.events
        );
        assert!(!outcome.skipped);
        assert!(outcome.status.drill_passed);
        assert!(outcome.status.snapshot_id.is_some());
        assert_eq!(
            outcome.status.coverage_qualification.as_deref(),
            Some(crate::coverage::SCOPE_DEVICE),
            "the app-owned helper run must be a QUALIFIED (DEVICE) success"
        );
        drop(lease);
    }

    // Stage04 B1b2: the Stage03 hold test is superseded — automatic
    // retention now runs through the qualified anchor path. KEEP_N=1 with
    // consecutive runs: the FIRST run's point is superseded only after
    // the second run's durable promotion; the anchored point always
    // survives; a later job in the SAME process succeeds (H1).
    #[test]
    fn local_keep1_retention_runs_only_through_durable_anchors() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0x91u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");

        let mut ids = Vec::new();
        for _ in 0..2 {
            let cfg = JobConfig {
                data_dir: data.path().to_path_buf(),
                db_path: db_path.clone(),
                recordings_dir: recordings.clone(),
                keystore_path: None,
                target: None,
                keep_local: 1,
                staging_root: None,
                source_expectation: None,
                transport_loopback_test: false,
            };
            let outcome = run_backup_job(&cfg, db_key, [0xA2u8; 32], &lease);
            assert!(outcome.success(), "events: {:?}", outcome.events);
            ids.push(outcome.status.snapshot_id.clone().unwrap());
        }

        // Finite retention actually pruned the superseded point…
        let backups = data.path().join("backups");
        let dirs: Vec<String> = std::fs::read_dir(&backups)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.'))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            dirs.len(),
            1,
            "KEEP_N=1 keeps exactly one snapshot: {dirs:?}"
        );
        assert_eq!(dirs[0], ids[1], "the NEWEST (anchored) point survives");

        // …the durable anchor state exists and names the surviving point…
        let state = crate::retention::read_anchor_state(&backups, &[0xA2u8; 32]);
        match state {
            crate::retention::AnchorState::Managed(st) => {
                assert_eq!(st.anchors.len(), 1);
                assert_eq!(st.anchors[0].snapshot_id, ids[1]);
                assert_eq!(
                    st.anchors[0].generation, 2,
                    "generation advanced per promotion"
                );
                assert_eq!(st.next_commit_sequence, 3);
            }
            other => panic!("expected managed anchor state, got {other:?}"),
        }

        // …and the persisted status separates attempt from the verified
        // recovery point.
        let persisted = status::read_status(data.path()).unwrap();
        let point = persisted.verified_recovery_point.expect("verified point");
        assert_eq!(point.snapshot_id, ids[1]);
        assert!(point.retention_qualified);
        assert_eq!(point.destination_kind, "local");
    }

    // H1: the real local flow ends in a durable verified anchor, and the
    // anchored point restores the DB + audio to KNOWN plaintext after the
    // live synthetic source is removed. Reopen state; a later job in the
    // SAME process succeeds.
    #[test]
    fn h1_local_anchor_restores_known_plaintext_after_source_removed() {
        use medical_core::types::recording::Recording;
        use medical_db::recordings::RecordingsRepo;

        let data = tempfile::tempdir().unwrap();
        let db_key = [0xC1u8; 32];
        let wrapping = [0xC2u8; 32];
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
        {
            let conn = database.conn().unwrap();
            for name in ["one.enc", "two.enc"] {
                let rec = Recording::new("{}".to_string(), recordings.join(name));
                RecordingsRepo::insert(&conn, &rec).unwrap();
                std::fs::write(
                    recordings.join(name),
                    medical_security::file_crypto::encrypt_bytes_with_key(
                        &wav_key,
                        format!("RIFF h1 audio {name}").as_bytes(),
                    )
                    .unwrap(),
                )
                .unwrap();
            }
        }
        drop(database);

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(outcome.success(), "events: {:?}", outcome.events);
        let snap_id = outcome.status.snapshot_id.clone().unwrap();
        assert!(
            outcome
                .events
                .iter()
                .any(|e| e.line.contains("durable recovery anchor verified"))
        );

        // Remove the LIVE synthetic source entirely.
        std::fs::remove_dir_all(&recordings).unwrap();
        std::fs::remove_file(data.path().join("medical.db")).unwrap();

        // Fresh restore from the ANCHORED stored point into a new tree.
        let backups = data.path().join("backups");
        let restore_root = tempfile::tempdir().unwrap();
        let _restore_lease = medical_db::ownership::try_acquire_exclusive(
            restore_root.path(),
            medical_db::ownership::LeaseMode::ExclusiveMaintenance,
        )
        .expect("restore dest lease");
        let report = snapshot::restore_snapshot(
            &backups.join(&snap_id),
            &wrapping,
            restore_root.path(),
            snapshot::KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .unwrap_or_else(|e| panic!("restore: {e}"));
        assert!(report.files_restored >= 3, "db + wrapped key + audio");
        // The recovered DB key opens the restored DB…
        let recovered = snapshot::recover_db_key(&backups.join(&snap_id), &wrapping).unwrap();
        assert_eq!(*recovered, db_key);
        let restored_db = restore_root.path().join("medical.db");
        let database = medical_db::Database::open(&restored_db, Some(*recovered)).unwrap();
        // …every row's REMAPPED restored audio decrypts to the KNOWN
        // plaintext (captured bytes, fresh-tree paths).
        let mut expected: Vec<String> = ["one.enc", "two.enc"]
            .iter()
            .map(|n| format!("RIFF h1 audio {n}"))
            .collect();
        {
            let conn = database.conn().unwrap();
            let mut stmt = conn.prepare("SELECT audio_path FROM recordings").unwrap();
            let paths: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(paths.len(), 2, "complete DB restored");
            for p in &paths {
                let bytes = std::fs::read(restore_root.path().join(p))
                    .unwrap_or_else(|e| panic!("restored audio {p}: {e}"));
                let plain = medical_security::file_crypto::decrypt_bytes_with_key(&wav_key, &bytes)
                    .unwrap_or_else(|e| panic!("decrypt {p}: {e}"));
                let text = String::from_utf8(plain).unwrap();
                let before = expected.len();
                expected.retain(|e| e != &text);
                assert_eq!(expected.len(), before - 1, "plaintext matched: {text}");
            }
        }
        drop(database);
        assert!(expected.is_empty(), "both audio payloads verified");

        // Reopen state via the actual reader; then a later job in the
        // SAME process succeeds against a rebuilt live source.
        match crate::retention::read_anchor_state(&backups, &wrapping) {
            crate::retention::AnchorState::Managed(st) => {
                assert_eq!(st.anchors[0].snapshot_id, snap_id);
            }
            other => panic!("expected managed state on reopen, got {other:?}"),
        }
        std::fs::create_dir_all(&recordings).unwrap();
        for name in ["one.enc", "two.enc"] {
            std::fs::write(
                recordings.join(name),
                medical_security::file_crypto::encrypt_bytes_with_key(
                    &wav_key,
                    format!("RIFF h1 audio {name}").as_bytes(),
                )
                .unwrap(),
            )
            .unwrap();
        }
        {
            let database =
                medical_db::Database::open(&data.path().join("medical.db"), Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            for name in ["one.enc", "two.enc"] {
                RecordingsRepo::insert(
                    &conn,
                    &Recording::new("{}".to_string(), recordings.join(name)),
                )
                .unwrap();
            }
        }
        let retry = run_backup_job(
            &JobConfig {
                data_dir: data.path().to_path_buf(),
                db_path: data.path().join("medical.db"),
                recordings_dir: recordings.clone(),
                keystore_path: None,
                target: None,
                keep_local: 14,
                staging_root: None,
                source_expectation: None,
                transport_loopback_test: false,
            },
            db_key,
            wrapping,
            &lease,
        );
        assert!(
            retry.success(),
            "later SAME-process job succeeds, events: {:?}",
            retry.events
        );
    }

    // H2: after a good anchored point, a run with the WRONG recovery key
    // (different wrapping-key domain) refuses — it can never adopt or
    // erase the old domain — and the prior point remains fresh-restorable
    // with the ORIGINAL key.
    #[test]
    fn h2_wrong_recovery_key_refuses_and_preserves_prior_point() {
        let data = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let db_key = [0xD1u8; 32];
        let wrapping = [0xD2u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");

        let cfg = |_w: [u8; 32]| JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Folder {
                path: store.path().to_path_buf(),
            }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let good = run_backup_job(&cfg(wrapping), db_key, wrapping, &lease);
        assert!(good.success(), "events: {:?}", good.events);
        let prior_id = good.status.snapshot_id.clone().unwrap();

        // Wrong-domain run: the foreign key cannot AUTHENTICATE the
        // root's managed state, so the run is refused BEFORE any commit —
        // the other domain can never publish into, adopt or erase this
        // root — and prior points are retained.
        let wrong = run_backup_job(&cfg([0xEEu8; 32]), db_key, [0xEEu8; 32], &lease);
        assert!(!wrong.success());
        let failure = wrong.status.failure.as_deref().unwrap();
        assert!(
            failure.contains("retention precheck refused"),
            "named foreign-key refusal before commit: {failure}"
        );
        let listed = crate::store::list_folder_snapshots(store.path()).unwrap();
        assert_eq!(
            listed.len(),
            1,
            "no foreign point committed: {:?}",
            listed.iter().map(|r| &r.snapshot_id).collect::<Vec<_>>()
        );
        assert!(
            listed.iter().any(|r| r.snapshot_id == prior_id),
            "prior anchored point retained"
        );

        // The prior point stays USABLE: the exact re-assembled copy
        // yields the original DB key through the real recovery path
        // (not just folder existence).
        let out = tempfile::tempdir().unwrap();
        let assembled =
            crate::store::assemble_from_folder(store.path(), None, out.path(), &wrapping)
                .expect("prior point assembles + verifies");
        let recovered = snapshot::recover_db_key(&assembled, &wrapping)
            .expect("prior point recovers the DB key");
        assert_eq!(*recovered, db_key);

        // Retry with the right key succeeds (same process).
        let retry = run_backup_job(&cfg(wrapping), db_key, wrapping, &lease);
        assert!(retry.success(), "events: {:?}", retry.events);
    }

    // H3: the store-wide lock is deterministic Busy — while another
    // holder owns the store guard the job refuses with the bounded Busy
    // category, and a valid retry succeeds after release.
    #[test]
    fn h3_store_busy_is_deterministic_then_retry_succeeds() {
        let data = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let db_key = [0xE1u8; 32];
        let wrapping = [0xE2u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Folder {
                path: store.path().to_path_buf(),
            }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };

        // Another holder (a second source using another data_dir, or any
        // cooperating process) owns the store guard.
        let holder = crate::retention::acquire_store_guard(store.path()).unwrap();
        let busy = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(!busy.success());
        let failure = busy.status.failure.as_deref().unwrap();
        assert!(
            failure.contains("retention store busy"),
            "deterministic Busy category: {failure}"
        );
        // Busy leaves the prior verified status untouched (no prior here
        // — but the status must not claim protection).
        assert!(busy.status.verified_recovery_point.is_none());

        holder.unlock();
        let retry = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(retry.success(), "events: {:?}", retry.events);
    }

    // H3 (operator-bound scope): TWO independent synthetic sources —
    // separate data_dirs, separate DB keys, separate source leases —
    // share ONE folder root. The commit→drill and promote→prune
    // interleavings are driven through the REAL production callers
    // (private staging, source drill, store guard, domain precheck,
    // push_to_folder, assemble_from_folder, held-guard prune,
    // promote_anchor), not lock helpers alone. While source B holds the
    // store-wide guard across its guarded window, source A's real job
    // gets a deterministic Busy; after release a valid retry succeeds.
    #[test]
    fn h3_two_sources_same_folder_root_interleavings_use_real_callers() {
        let data_a = tempfile::tempdir().unwrap();
        let data_b = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let db_key_a = [0xB1u8; 32];
        let db_key_b = [0xB3u8; 32];
        // ONE wrapping key ⇒ one recovery domain owning the root.
        let wrapping = [0xB2u8; 32];
        let (db_a, rec_a) = fixture_db(data_a.path(), db_key_a);
        let (db_b, rec_b) = fixture_db(data_b.path(), db_key_b);
        let lease_a =
            medical_db::ownership::try_acquire_shared(data_a.path()).expect("source lease A");
        let lease_b =
            medical_db::ownership::try_acquire_shared(data_b.path()).expect("source lease B");
        let cfg_a = JobConfig {
            data_dir: data_a.path().to_path_buf(),
            db_path: db_a.clone(),
            recordings_dir: rec_a.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Folder {
                path: store.path().to_path_buf(),
            }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };

        // Source A: full real job → anchored point in the shared root.
        let a1 = run_backup_job(&cfg_a, db_key_a, wrapping, &lease_a);
        assert!(a1.success(), "events: {:?}", a1.events);
        let snap_a = a1.status.snapshot_id.clone().unwrap();

        // Source B: replay the job's guarded window with the REAL
        // callers, in the same order the job itself uses, so the
        // interleaving is deterministic.
        let staging_area = crate::retention::create_staging_area(store.path()).unwrap();
        let build_dest = staging_area.path().to_path_buf();
        let receipt_b = snapshot::build_snapshot(
            &snapshot::BuildOptions {
                db_path: db_b.clone(),
                recordings_dir: rec_b.clone(),
                keystore_path: None,
                dest_dir: build_dest.clone(),
                db_key: db_key_b,
                wrapping_key: wrapping,
                staging: snapshot::StagingMode::PrivateCopy,
                scope: crate::coverage::BackupScope::Device,
                staging_root: Some(build_dest.clone()),
                capacity_probe: None,
                capture_observer: None,
            },
            &lease_b,
        )
        .unwrap_or_else(|e| panic!("source B build: {e}"));
        let snap_b = receipt_b.snapshot_id.clone();
        let staged_b = build_dest.join(&snap_b);
        let summary_b = receipt_b.coverage_summary.clone().unwrap();
        let source_drill = drill::run_drill(&staged_b, &wrapping);
        assert!(
            source_drill.passed,
            "source B private drill: {:?}",
            source_drill.failures
        );

        let guard = crate::retention::acquire_store_guard(store.path()).unwrap();
        guard.revalidate().unwrap();
        crate::retention::precheck_domain(&guard, &wrapping).unwrap();

        // INTERLEAVE (store-wide concurrency): while source B holds the
        // store guard across its commit→drill window, source A's REAL
        // job from its own data_dir is a deterministic Busy.
        let busy = run_backup_job(&cfg_a, db_key_a, wrapping, &lease_a);
        assert!(!busy.success());
        assert!(
            busy.status
                .failure
                .as_deref()
                .unwrap()
                .contains("retention store busy"),
            "deterministic Busy across data_dirs: {:?}",
            busy.status.failure
        );

        // B commits through the real CAS push, and the exact re-assembled
        // target copy passes the exhaustive drill.
        crate::store::push_to_folder(&staged_b, store.path(), None, &wrapping).unwrap();
        let pull = tempfile::tempdir().unwrap();
        let assembled_b =
            crate::store::assemble_from_folder(store.path(), Some(&snap_b), pull.path(), &wrapping)
                .unwrap();
        let target_drill = drill::run_drill(&assembled_b, &wrapping);
        assert!(
            target_drill.passed,
            "target drill on B: {:?}",
            target_drill.failures
        );

        // INTERLEAVE (commit→drill vs prune): a keep=1 prune inside B's
        // PRE-promotion window keeps BOTH points — A's anchored point is
        // anchor-protected and B's committed candidate is inside the
        // keep budget; nothing is pruned.
        let pruned = crate::retention::prune_folder_under_guard(&guard, &wrapping, 1).unwrap();
        assert!(pruned.is_empty(), "pre-promotion prune removed: {pruned:?}");
        let listed: Vec<String> = crate::store::list_folder_snapshots(store.path())
            .unwrap()
            .into_iter()
            .map(|r| r.snapshot_id)
            .collect();
        assert!(
            listed.contains(&snap_a) && listed.contains(&snap_b),
            "both the previous anchor and B's candidate survive: {listed:?}"
        );

        // INTERLEAVE (promote→prune): only AFTER B's durable promotion
        // does keep=1 retention reclaim the superseded point A.
        let promotion = crate::retention::promote_anchor(
            &guard,
            &crate::retention::PromoteArgs {
                layout: crate::retention::StoreLayout::Folder,
                snapshot_id: &snap_b,
                scope: crate::coverage::BackupScope::Device,
                coverage: summary_b.clone(),
                wrapping_key: &wrapping,
            },
        )
        .unwrap();
        assert!(matches!(
            promotion,
            crate::retention::PromoteOutcome::Promoted(_)
        ));
        let pruned_after =
            crate::retention::prune_folder_under_guard(&guard, &wrapping, 1).unwrap();
        assert_eq!(
            pruned_after,
            vec![snap_a.clone()],
            "superseded point reclaimed only after durable promotion"
        );
        let listed_after: Vec<String> = crate::store::list_folder_snapshots(store.path())
            .unwrap()
            .into_iter()
            .map(|r| r.snapshot_id)
            .collect();
        assert_eq!(listed_after, vec![snap_b.clone()]);
        guard.unlock();
        staging_area.cleanup();

        // The shared root's anchor now names B (generation 2).
        match crate::retention::read_anchor_state(store.path(), &wrapping) {
            crate::retention::AnchorState::Managed(st) => {
                assert_eq!(st.anchors[0].snapshot_id, snap_b);
                assert_eq!(st.anchors[0].generation, 2);
            }
            other => panic!("managed state expected, got {other:?}"),
        }

        // Valid retry after release: source A's real job succeeds again
        // against the same shared root.
        let a2 = run_backup_job(&cfg_a, db_key_a, wrapping, &lease_a);
        assert!(a2.success(), "events: {:?}", a2.events);
    }

    // H4/H7 boundary: a status-file persistence failure is VISIBLE — the
    // outcome carries `status_write_failed` plus an explicit Fail event,
    // never an ordinary silent success — while the durable anchor
    // promoted by the same run is retained and readable via the actual
    // reader; the two facts are distinguished explicitly.
    #[test]
    fn h4_status_persistence_failure_is_visible_and_anchor_retained() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xD5u8; 32];
        let wrapping = [0xD6u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        // Deterministic IO fault: the status path is a DIRECTORY, so the
        // durable status write fails while every other path is healthy.
        std::fs::create_dir_all(data.path().join(status::STATUS_FILE)).unwrap();
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(
            outcome.status_write_failed.is_some(),
            "persistence failure must be visible"
        );
        assert!(
            outcome
                .events
                .iter()
                .any(|e| e.kind == JobEventKind::Fail
                    && e.line.contains("status persistence failed"))
        );
        // The run itself genuinely succeeded and the anchor is retained.
        let snap = outcome.status.snapshot_id.clone().unwrap();
        match crate::retention::read_anchor_state(&data.path().join("backups"), &wrapping) {
            crate::retention::AnchorState::Managed(st) => {
                assert_eq!(st.anchors[0].snapshot_id, snap);
            }
            other => panic!("anchor must be retained despite status failure, got {other:?}"),
        }
    }

    #[test]
    fn job_failure_writes_failing_status() {
        let data = tempfile::tempdir().unwrap();
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: data.path().join("does-not-exist.db"),
            recordings_dir: data.path().join("recordings"),
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, [1u8; 32], [2u8; 32], &lease);
        assert!(!outcome.success());
        assert!(outcome.status.failure.is_some());
        let persisted = status::read_status(data.path()).unwrap();
        assert!(!persisted.drill_passed);
        assert!(persisted.failure.is_some());
    }

    #[test]
    fn overlapping_job_is_skipped_and_leaves_status_untouched() {
        let data = tempfile::tempdir().unwrap();
        // Pre-existing status representing the RUNNING job's last result.
        let prior = BackupRunStatus {
            last_run_at: chrono::Utc::now(),
            snapshot_id: Some("snap-prior".into()),
            drill_passed: true,
            pushed_to: None,
            failure: None,
            destination_missing: false,
            coverage: None,
            coverage_qualification: None,
            verified_recovery_point: None,
            last_attempt_outcome: None,
            remote_candidate: None,
        };
        status::write_status(data.path(), &prior).unwrap();
        // Simulate a live holder: hold the OS-backed exclusive job lock.
        let _live_lock = match acquire_job_lock(data.path()).expect("acquire live lock") {
            JobLockOutcome::Acquired(l) => l,
            JobLockOutcome::Contended => panic!("lock should be free before test"),
        };

        let (db_path, recordings) = fixture_db(data.path(), [0x51u8; 32]);
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, [0x51u8; 32], [0x62u8; 32], &lease);
        assert!(outcome.skipped);
        assert!(!outcome.success());
        // The prior status is untouched — a skipped run must not clobber
        // the running job's record with a red "concurrent run" entry.
        let persisted = status::read_status(data.path()).unwrap();
        assert_eq!(persisted.snapshot_id.as_deref(), Some("snap-prior"));
        assert!(persisted.drill_passed);
    }

    #[test]
    fn job_with_folder_target_pushes_and_drills_end_to_end() {
        let data = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let db_key = [0x31u8; 32];
        let wrapping = [0x42u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Folder {
                path: store.path().to_path_buf(),
            }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(outcome.success(), "events: {:?}", outcome.events);
        assert_eq!(
            outcome.status.pushed_to.as_deref(),
            Some(store.path().to_string_lossy().as_ref())
        );
        assert!(!outcome.status.destination_missing);
        // The store holds exactly one committed snapshot.
        assert_eq!(
            crate::store::list_folder_snapshots(store.path())
                .unwrap()
                .len(),
            1
        );
    }

    // G8: a source the drill cannot certify (legacy row with missing
    // audio → UNKNOWN) must NOT commit anywhere — no folder commit, no
    // leftover build staging — and the SAME process must run a valid
    // job once the fault clears.
    #[test]
    fn g8_source_drill_fault_blocks_commit_then_same_process_retry() {
        let data = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let db_key = [0x71u8; 32];
        let wrapping = [0x72u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        // FAULT: the only row's audio file is absent → legacy UNKNOWN →
        // the exhaustive source drill refuses to certify the snapshot.
        std::fs::remove_file(recordings.join("a.enc")).unwrap();

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Folder {
                path: store.path().to_path_buf(),
            }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(!outcome.success());
        let failure = outcome.status.failure.as_deref().unwrap();
        assert!(
            failure.contains("source drill failed") && failure.contains("no commit"),
            "explicit failure: {failure}"
        );
        // Nothing committed anywhere: the store has no snapshot, the
        // private build staging dir is cleaned up, and no red status
        // can be mistaken for a recovery point.
        assert!(
            crate::store::list_folder_snapshots(store.path())
                .unwrap()
                .is_empty(),
            "unqualified source must not commit to the target"
        );
        assert!(
            !store.path().join(".ferriscribe-job-build").exists(),
            "build staging must be cleaned on drill failure"
        );
        // Stage04 B1b2: no private per-run staging areas remain either.
        let leftovers: Vec<_> = std::fs::read_dir(store.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".ferriscribe-job-")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "no private staging residue: {:?}",
            leftovers.iter().map(|e| e.file_name()).collect::<Vec<_>>()
        );
        let persisted = status::read_status(data.path()).unwrap();
        assert!(!persisted.drill_passed);

        // Same-process retry once the fault clears: valid next action.
        let wav_key = file_crypto::derive_file_key(&db_key);
        std::fs::write(
            recordings.join("a.enc"),
            file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF audio").unwrap(),
        )
        .unwrap();
        let outcome = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(outcome.success(), "events: {:?}", outcome.events);
        assert_eq!(
            crate::store::list_folder_snapshots(store.path())
                .unwrap()
                .len(),
            1
        );
    }

    // G8: a corrupt TARGET store (corrupted CAS blob) makes the
    // re-assembled copy fail the exhaustive target drill — an explicit
    // failure, prior recovery points retained — and repairing the blob
    // lets the SAME process run a valid job again.
    #[test]
    fn g8_target_corrupt_repull_failure_retains_prior_points_then_retry() {
        let data = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let db_key = [0x81u8; 32];
        let wrapping = [0x82u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Folder {
                path: store.path().to_path_buf(),
            }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        // Prior good recovery point on the target.
        let first = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(first.success(), "events: {:?}", first.events);
        let prior_id = first.status.snapshot_id.clone().unwrap();

        // FAULT: corrupt every CAS blob in the store (0444 → rewrite).
        // Blobs live at blobs/<xx>/<hash> — two flat levels.
        let mut blobs: Vec<std::path::PathBuf> = Vec::new();
        for xx in std::fs::read_dir(store.path().join(crate::agent::BLOBS_DIR))
            .unwrap()
            .flatten()
        {
            if !xx.path().is_dir() {
                continue;
            }
            for b in std::fs::read_dir(xx.path()).unwrap().flatten() {
                if b.path().is_file() {
                    blobs.push(b.path());
                }
            }
        }
        assert!(!blobs.is_empty(), "store must hold CAS blobs to corrupt");
        let originals: Vec<(std::path::PathBuf, Vec<u8>)> = blobs
            .iter()
            .map(|p| (p.clone(), std::fs::read(p).unwrap()))
            .collect();
        for (p, bytes) in &originals {
            let mut corrupt = bytes.clone();
            corrupt[0] ^= 0xFF;
            let _ = std::fs::remove_file(p);
            std::fs::write(p, &corrupt).unwrap();
        }

        // Run 2: push skips the (present) blobs; the RE-PULL itself
        // fails — assemble_from_folder hash-verifies the re-assembled
        // copy (the drill is the next line of defense) → explicit
        // failure, prior points retained.
        let failed = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(!failed.success());
        let failure = failed.status.failure.as_deref().unwrap();
        assert!(
            failure.contains("re-assemble failed") || failure.contains("target drill failed"),
            "explicit re-pull/target failure: {failure}"
        );
        assert!(
            failure.contains("payload hash mismatch")
                || failure.contains("prior recovery points retained"),
            "the corruption is named, not swallowed: {failure}"
        );
        let listed = crate::store::list_folder_snapshots(store.path()).unwrap();
        assert!(
            listed.iter().any(|r| r.snapshot_id == prior_id),
            "prior recovery point retained on the target: {:?}",
            listed.iter().map(|r| &r.snapshot_id).collect::<Vec<_>>()
        );
        let persisted = status::read_status(data.path()).unwrap();
        assert!(!persisted.drill_passed);
        assert!(persisted.failure.is_some());

        // Same-process retry after repair: valid next action succeeds.
        for (p, bytes) in &originals {
            let _ = std::fs::remove_file(p);
            std::fs::write(p, bytes).unwrap();
        }
        let retried = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(retried.success(), "events: {:?}", retried.events);
        assert!(retried.status.drill_passed);
    }

    // G9 (Stage07 B2b2): a v4 job with an Agent target and NO imported
    // expectations is refused BEFORE any upload, commit or build — an
    // actionable setup refusal (never a permanent supported-target
    // refusal). The URL is a never-contacted loopback discard address;
    // the refusal happens before any network activity by construction.
    #[test]
    fn g9_agent_target_without_expectations_refuses_before_any_upload_or_commit() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0x93u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: "http://127.0.0.1:9".to_string(),
                token: "synthetic-not-a-credential".to_string(), // foreman:allow — fixture literal, not a real credential
            }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, db_key, [0x94u8; 32], &lease);
        assert!(!outcome.success());
        let failure = outcome.status.failure.as_deref().unwrap();
        assert!(
            failure.contains("requires imported source qualification expectations")
                && failure.contains("no upload"),
            "explicit actionable setup refusal: {failure}"
        );
        // Refused before building: no snapshot was staged or committed.
        let leftovers: Vec<_> = std::fs::read_dir(data.path().join("backups"))
            .map(|rd| rd.flatten().collect())
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "refusal must not stage or commit anything: {leftovers:?}"
        );
        let persisted = status::read_status(data.path()).unwrap();
        assert!(
            !persisted.drill_passed,
            "refusal is not a protection signal"
        );
        // The structured outcome is a FAILURE, never a queued upload.
        assert_eq!(outcome.outcome(), JobAttemptOutcome::Failed);
        assert_eq!(persisted.last_attempt_outcome.as_deref(), Some("failed"));
    }

    #[test]
    fn job_with_missing_folder_destination_reports_destination_missing() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0x51u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let missing = data.path().join("no-such-drive");

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Folder { path: missing }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, db_key, [0x62u8; 32], &lease);
        assert!(!outcome.success());
        assert!(outcome.status.destination_missing);
        assert!(
            outcome
                .status
                .failure
                .as_deref()
                .is_some_and(|f| f.contains("not available"))
        );
        // The status file records it for the pane.
        let persisted = status::read_status(data.path()).unwrap();
        assert!(persisted.destination_missing);
        // Fail-fast happens BEFORE building: no partial Stream-staged
        // snapshot is left in backups/ (retention only runs on success,
        // so those would otherwise accumulate every night the drive is
        // unplugged).
        let leftovers: Vec<_> = std::fs::read_dir(data.path().join("backups"))
            .map(|rd| rd.flatten().collect())
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "no partial snapshots: {leftovers:?}");
    }

    #[test]
    fn missing_destination_preserves_last_good_status() {
        // The wizard tells USB users to unplug the drive between backups —
        // so nightly runs WILL fire with the drive absent. Those runs must
        // not clobber the last good snapshot facts with a fake
        // "drill failed": the pane shows "waiting for drive", protection
        // status stays truthful.
        let data = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let db_key = [0x41u8; 32];
        let wrapping = [0x42u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);

        // 1. A healthy run with the drive connected.
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Folder {
                path: store.path().to_path_buf(),
            }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let good = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(good.success(), "events: {:?}", good.events);
        let good_snapshot = good.status.snapshot_id.clone().unwrap();

        // 2. Same config, drive "unplugged" (path gone).
        let unplugged = data.path().join("unplugged-store");
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Folder { path: unplugged }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let miss = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(!miss.success());
        let persisted = status::read_status(data.path()).unwrap();
        assert!(persisted.destination_missing);
        // The last good facts survive for the pane.
        assert_eq!(
            persisted.snapshot_id.as_deref(),
            Some(good_snapshot.as_str())
        );
        assert!(
            persisted.drill_passed,
            "a waiting run is not a drill failure"
        );
        assert_eq!(
            persisted.pushed_to.as_deref(),
            Some(store.path().to_string_lossy().as_ref())
        );
    }

    #[test]
    fn stale_lock_is_stolen() {
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join(LOCK_FILE);
        // Simulate a crashed holder: lockfile remains on disk (even 0s old!)
        // with no OS lock held. Recovery must be immediate — no 6h lockout.
        std::fs::write(&lock, "crashed holder").unwrap();

        let (db_path, recordings) = fixture_db(data.path(), [0x71u8; 32]);
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, [0x71u8; 32], [0x82u8; 32], &lease);
        assert!(
            !outcome.skipped,
            "unlocked leftover lockfile must never block or cause a 6h lockout"
        );
        assert!(outcome.success(), "events: {:?}", outcome.events);
    }

    // ── Stage07 B2b2 K1: REAL source-job remote positive ──────────────

    /// A qualified target agent served over REAL TLS: an rcgen fixture
    /// CA and hostname "localhost", with a tokio-rustls terminator
    /// proxying the plain agent. It runs on a DEDICATED runtime thread so
    /// the synchronous production job can talk to it from outside any
    /// reactor. The independently operated verifier is invoked SEPARATELY
    /// by the harness (its own protected config plus its own runtime
    /// thread); the source job NEVER launches, schedules or holds
    /// credentials for it.
    struct K1TlsAgent {
        https_url: String,
        append: String,
        verifier_token: String,
        cfg: crate::remote_retention::AgentQualificationConfig,
        ca_pem: String,
        ca_pem_path: std::path::PathBuf,
        _root_keep: tempfile::TempDir,
        _scratch_keep: tempfile::TempDir,
        shutdown_tx: std::sync::mpsc::Sender<()>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for K1TlsAgent {
        fn drop(&mut self) {
            // Deterministic teardown: signal the parked fixture loop, then
            // JOIN the runtime thread — the server's lifetime ends with the
            // handle, not by process-exit detach.
            let _ = self.shutdown_tx.send(());
            // join() takes the handle by value: take() it out of the
            // dropping struct, then join — deterministic runtime teardown.
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn spawn_k1_tls_agent(wrapping: &[u8; 32]) -> K1TlsAgent {
        spawn_k1_tls_agent_with_sans(
            wrapping,
            vec!["localhost".to_string(), "127.0.0.1".to_string()],
        )
    }

    /// One-shot transport faults the proxy can inject (K2/K3 source
    /// fault legs). Each fires AT MOST ONCE per fixture (shared armed
    /// flag across connections), then the proxy behaves normally.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum K1Fault {
        /// Forward the POST /commit request, then swallow the target's
        /// response and kill the connection: the target HAS committed
        /// durably, but the source never receives the ACK.
        DropCommitAck,
        /// Truncate the FIRST /file upload body 64 bytes past its header
        /// block, then kill the connection: the target never receives a
        /// complete request, so nothing is committed.
        DropUploadBody,
    }

    fn spawn_k1_tls_agent_with_fault(wrapping: &[u8; 32], fault: K1Fault) -> K1TlsAgent {
        spawn_k1_tls_agent_inner(
            wrapping,
            vec!["localhost".to_string(), "127.0.0.1".to_string()],
            Some(fault),
        )
    }

    /// Variant with explicit server-cert SANs so a wrong-HOSTNAME refusal
    /// (K7) can be proven against a real listener whose certificate does
    /// not cover the dialed name.
    fn spawn_k1_tls_agent_with_sans(wrapping: &[u8; 32], sans: Vec<String>) -> K1TlsAgent {
        spawn_k1_tls_agent_inner(wrapping, sans, None)
    }

    fn spawn_k1_tls_agent_inner(
        wrapping: &[u8; 32],
        sans: Vec<String>,
        fault: Option<K1Fault>,
    ) -> K1TlsAgent {
        use crate::remote_retention::AgentQualificationConfig;
        let (tx, rx) = std::sync::mpsc::channel::<(
            String,
            String,
            String,
            AgentQualificationConfig,
            tempfile::TempDir,
            tempfile::TempDir,
            String,
            std::path::PathBuf,
            std::net::SocketAddr,
        )>();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let wrapping = *wrapping;
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("fixture runtime");
            rt.block_on(async move {
                use tokio_rustls::TlsAcceptor;
                use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

                let root = tempfile::tempdir().unwrap();
                let cfg = AgentQualificationConfig {
                    version: 1,
                    target_id: "0f0e0d0c-0b0a-4901-8201-030405060708".to_string(),
                    recovery_domain: crate::retention::recovery_domain(&wrapping),
                    key_epoch: 1,
                    state_key: [0x33; 32],
                    verifier_id: "1f0e0d0c-0b0a-4901-8201-030405060709".to_string(),
                    verifier_epoch: 1,
                    verifier_token: format!("verifier-{}", uuid::Uuid::new_v4()),
                    allowed_scopes: vec!["DEVICE".to_string(), "LIBRARY".to_string()],
                };
                std::fs::create_dir_all(root.path()).unwrap();
                let append = format!("append-{}", uuid::Uuid::new_v4());
                let admin = format!("admin-{}", uuid::Uuid::new_v4());
                let verifier = cfg.verifier_token.clone();
                let app = crate::agent::router(crate::agent::AgentConfig {
                    root: root.path().to_path_buf(),
                    append_token: append.clone(),
                    admin_token: admin,
                    max_bytes: crate::agent::DEFAULT_MAX_BYTES,
                    max_snapshots: crate::agent::DEFAULT_MAX_SNAPSHOTS,
                    keep_n: None,
                    qualification: Some(cfg.clone()),
                })
                .expect("qualified router builds");
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let agent_addr = listener.local_addr().unwrap();
                tokio::spawn(async move { axum::serve(listener, app).await });

                // Real fixture CA + server cert (same shape as the
                // Stage06 j6 harness: CA constraints + serverAuth EKU).
                let ca_key = rcgen::KeyPair::generate().expect("ca key");
                let mut ca_params = rcgen::CertificateParams::new(Vec::new()).unwrap();
                {
                    let mut dn = rcgen::DistinguishedName::new();
                    dn.push(rcgen::DnType::CommonName, "FerriScribe K1 Fixture CA");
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
                let mut server_params =
                    rcgen::CertificateParams::new(sans.clone()).unwrap();
                {
                    let mut dn = rcgen::DistinguishedName::new();
                    dn.push(rcgen::DnType::CommonName, "localhost");
                    server_params.distinguished_name = dn;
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

                let scratch = tempfile::tempdir().unwrap();
                let ca_pem_path = scratch.path().join("k1-fixture-ca.pem");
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
                let acceptor = TlsAcceptor::from(std::sync::Arc::new(config));
                let tls_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let tls_addr = tls_listener.local_addr().unwrap();
                // Shared one-shot fault arming across ALL proxied
                // connections (K2/K3): each fault fires once per fixture.
                let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                    fault.is_some(),
                ));
                tokio::spawn(async move {
                    loop {
                        let Ok((sock, _)) = tls_listener.accept().await else {
                            break;
                        };
                        let acceptor = acceptor.clone();
                        let armed = armed.clone();
                        tokio::spawn(async move {
                            use tokio::io::{AsyncReadExt, AsyncWriteExt};
                            let mut tls = match acceptor.accept(sock).await {
                                Ok(t) => t,
                                Err(_) => return,
                            };
                            let Ok(mut backend) =
                                tokio::net::TcpStream::connect(agent_addr).await
                            else {
                                return;
                            };
                            if fault.is_none() {
                                let _ =
                                    tokio::io::copy_bidirectional(&mut tls, &mut backend).await;
                                let _ = tls.shutdown().await;
                                return;
                            }
                            // Fault-aware split proxy: sniff the client→
                            // backend request stream for the fault marker,
                            // fire the one-shot fault, otherwise relay
                            // both directions unchanged.
                            let (mut tr, mut tw) = tokio::io::split(tls);
                            let (mut br, mut bw) = backend.into_split();
                            let mut commit_seen = false;
                            let mut b1 = [0u8; 16384];
                            let mut b2 = [0u8; 16384];
                            loop {
                                tokio::select! {
                                    r = tr.read(&mut b1) => {
                                        let n = match r {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => n,
                                        };
                                        match fault {
                                            Some(K1Fault::DropCommitAck) => {
                                                if !commit_seen
                                                    && find_sub(&b1[..n], b"/commit").is_some()
                                                    && armed.swap(false, std::sync::atomic::Ordering::SeqCst)
                                                {
                                                    commit_seen = true;
                                                }
                                                if bw.write_all(&b1[..n]).await.is_err() {
                                                    break;
                                                }
                                            }
                                            Some(K1Fault::DropUploadBody) => {
                                                if let Some(pos) =
                                                    find_sub(&b1[..n], b"/file?")
                                                    && armed.swap(false, std::sync::atomic::Ordering::SeqCst)
                                                {
                                                    // Truncate THIS request 64 bytes
                                                    // past its header block, then kill
                                                    // both directions.
                                                    if let Some(hdr_end) =
                                                        find_sub(&b1[pos..n], b"\r\n\r\n")
                                                    {
                                                        let cut = pos + hdr_end + 4 + 64;
                                                        let cut = cut.min(n);
                                                        let _ = bw.write_all(&b1[..cut]).await;
                            let _ = tw.shutdown().await;
                            let _ = bw.shutdown().await;
                            break;
                                                    }
                                                }
                                                if bw.write_all(&b1[..n]).await.is_err() {
                                                    break;
                                                }
                                            }
                                            None => {
                                                if bw.write_all(&b1[..n]).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    r = br.read(&mut b2) => {
                                        let n = match r {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => n,
                                        };
                                        if commit_seen {
                                            // The commit response arrived —
                                            // swallow it and kill: the source
                                            // sees a connection error although
                                            // the target durably committed.
                                            let _ = tw.shutdown().await;
                                            let _ = bw.shutdown().await;
                                            break;
                                        }
                                        if tw.write_all(&b2[..n]).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        });
                    }
                });

                let https_url = format!("https://localhost:{}/", tls_addr.port());
                let _ = tx.send((
                    https_url,
                    append,
                    verifier,
                    cfg,
                    root,
                    scratch,
                    ca.pem(),
                    ca_pem_path,
                    tls_addr,
                ));
                // Park until deterministic teardown: Drop sends on the
                // shutdown channel, this recv returns, the runtime drops,
                // and the JoinHandle completes.
                let _ = stop_rx.recv();
            });
        });
        let (
            https_url,
            append,
            verifier_token,
            cfg,
            root_keep,
            scratch_keep,
            ca_pem,
            ca_pem_path,
            _tls_addr,
        ) = rx.recv().expect("fixture agent started");
        K1TlsAgent {
            https_url,
            append,
            verifier_token,
            cfg,
            ca_pem,
            ca_pem_path,
            _root_keep: root_keep,
            _scratch_keep: scratch_keep,
            shutdown_tx: stop_tx,
            thread: Some(thread),
        }
    }

    /// Naive substring search over raw bytes (fixture proxy sniffing).
    fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() || haystack.len() < needle.len() {
            return None;
        }
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    /// Source expectations bound to the fixture target + this wrapping
    /// key, pinning the fixture CA (production constructor path).
    fn k1_expectation(
        env: &K1TlsAgent,
        wrapping: &[u8; 32],
    ) -> medical_core::types::settings::BackupSourceQualification {
        medical_core::types::settings::BackupSourceQualification {
            version: 1,
            target_url: env.https_url.clone(),
            target_id: env.cfg.target_id.clone(),
            recovery_domain: crate::retention::recovery_domain(wrapping),
            key_epoch: env.cfg.key_epoch,
            verifier_epoch: env.cfg.verifier_epoch,
            scope: "DEVICE".to_string(),
            trust_root_pem: Some(env.ca_pem.clone()),
        }
    }

    /// Independently operate the verifier: write its PROTECTED config
    /// (0600 key file + 0700 state dir), load it through the real
    /// `load_checked`, and run ONE one-shot pass over real TLS. Runs on
    /// its own thread/runtime — the source process holds none of this.
    fn k1_run_independent_verifier(
        env: &K1TlsAgent,
        wrapping: &[u8; 32],
    ) -> crate::verifier::RunSummary {
        use crate::verifier::{LoadedVerifier, VerifierTransport};
        let state_dir = {
            let d = std::fs::canonicalize(
                std::env::temp_dir().join(format!("k1-verifier-{}", uuid::Uuid::new_v4().simple())),
            )
            .unwrap_or_else(|_| std::env::temp_dir().clone());
            let d = d.join(format!("vstate-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&d).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            d
        };
        let key_file = state_dir.join("wrapping-key.hex");
        {
            use std::io::Write;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut f = options.open(&key_file).unwrap();
            f.write_all(format!("{}\n", hex::encode(wrapping)).as_bytes())
                .unwrap();
        }
        let config_path = state_dir.join("verifier-config.json");
        let json = format!(
            "{{\"version\":1,\"target_url\":\"{}\",\"target_id\":\"{}\",\
             \"recovery_domain\":\"{}\",\"key_epoch\":{},\"verifier_id\":\"{}\",\
             \"verifier_epoch\":{},\"allowed_scopes\":[\"DEVICE\",\"LIBRARY\"],\
             \"verifier_token\":\"{}\",\"wrapping_key_file\":\"{}\",\"state_dir\":\"{}\"}}",
            env.https_url,
            env.cfg.target_id,
            env.cfg.recovery_domain,
            env.cfg.key_epoch,
            env.cfg.verifier_id,
            env.cfg.verifier_epoch,
            env.verifier_token,
            key_file.display(),
            state_dir.display(),
        );
        {
            use std::io::Write;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut f = options.open(&config_path).unwrap();
            f.write_all(json.as_bytes()).unwrap();
        }
        let ca_pem_path = env.ca_pem_path.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let loaded = LoadedVerifier::load_checked(&config_path).expect("protected config");
                let transport =
                    VerifierTransport::from_config_with_trust_root(&loaded.cfg, &ca_pem_path)
                        .expect("tls transport");
                crate::verifier::run_verifier_once(&loaded, &transport, None).await
            })
        })
        .join()
        .expect("verifier thread")
    }

    /// K1: the FULL real remote positive. Real TLS agent, real source
    /// job (AppOwner lease leg), qualified upload, PENDING false-green
    /// refusal, INDEPENDENT verifier promotion (separately invoked),
    /// bounded readback → CURRENT, KEEP_N=1 successor retention, and a
    /// real restore of the known DB + BOTH plaintext audios from the
    /// TARGET with the live source removed. Plus the source-role
    /// zero-privilege evidence (append credential refused on the
    /// verifier-only route).
    #[test]
    fn k1_source_job_remote_positive_tls_independent_verifier_keep1_restore() {
        use medical_core::types::recording::Recording;
        use medical_db::recordings::RecordingsRepo;

        let data = tempfile::tempdir().unwrap();
        let db_key = [0xA1u8; 32];
        let wrapping = [0xB1u8; 32];
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        let plaintexts = ["RIFF k1 alpha payload", "RIFF k1 beta payload"];
        {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            for (i, plain) in plaintexts.iter().enumerate() {
                let name = format!("k1-{}.enc", i);
                let rec = Recording::new("{}".to_string(), recordings.join(&name));
                RecordingsRepo::insert(&conn, &rec).unwrap();
                std::fs::write(
                    recordings.join(&name),
                    medical_security::file_crypto::encrypt_bytes_with_key(
                        &wav_key,
                        plain.as_bytes(),
                    )
                    .unwrap(),
                )
                .unwrap();
            }
        }
        let env = spawn_k1_tls_agent(&wrapping);
        let expect = k1_expectation(&env, &wrapping);

        let mk_cfg = |keep: usize| JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: keep,
            staging_root: None,
            source_expectation: Some(expect.clone()),
            transport_loopback_test: false,
        };

        // AppOwner lease leg (the app-owned helper runs the job under
        // its exclusive lease — Stage01 G1 contract).
        let lease = medical_db::ownership::try_acquire_exclusive(
            data.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("AppOwner lease");

        // ── Run 1: real source drill → qualified upload → PENDING ──
        let out1 = run_backup_job(&mk_cfg(1), db_key, wrapping, &lease);
        assert!(
            !out1.success(),
            "a pending (unverified) upload is never `success()` — events: {:?}",
            out1.events
        );
        assert_eq!(out1.outcome(), JobAttemptOutcome::AwaitingVerification);
        let pending1 = out1.status.remote_candidate.clone().expect("pending facts");
        assert_eq!(pending1.commit_sequence, 1);
        assert!(out1.status.verified_recovery_point.is_none());
        let persisted1 = status::read_status(data.path()).unwrap();
        assert_eq!(
            persisted1.last_attempt_outcome.as_deref(),
            Some("awaitingVerification")
        );
        assert!(persisted1.verified_recovery_point.is_none());
        // The recoverable LOCAL copy of the pending candidate exists.
        assert!(
            data.path()
                .join("backups")
                .join(&pending1.snapshot_id)
                .is_dir()
        );
        let snap1 = pending1.snapshot_id.clone();

        // Source-role zero-privilege evidence: the APPEND credential
        // cannot use the verifier-only route (real 403 from the target).
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let append = env.append.clone();
            let url = env.https_url.clone();
            let ca = env.ca_pem_path.clone();
            let target_id = env.cfg.target_id.clone();
            let domain = env.cfg.recovery_domain.clone();
            let refused = rt.block_on(async move {
                let client = crate::client::RemoteRetentionClient::production_with_trust_root(
                    &url,
                    &append,
                    crate::client::ClientRole::Append,
                    &ca,
                )
                .unwrap();
                client
                    .create_challenge(&crate::remote_retention::ChallengeRequest {
                        protocol_version: crate::remote_retention::PROTOCOL_VERSION,
                        target_id,
                        recovery_domain: domain,
                        key_epoch: 1,
                        snapshot_id: "k1-probe".into(),
                        envelope_sha256: crate::remote_retention::HexDigest64("ab".repeat(32)),
                        scope: "DEVICE".into(),
                        expected_anchor_generation: 0,
                    })
                    .await
                    .is_err()
            });
            assert!(refused, "append credential must be refused on /challenges");
        }

        // ── Independent verifier (separately invoked by the harness) ──
        let summary = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(summary.status, crate::verifier::RunStatus::Completed);
        assert_eq!(
            summary.results[0].status,
            crate::verifier::CandidateStatus::Current
        );

        // ── Run 2 (KEEP_N=1 successor): readback sees the PROMOTED
        // older anchor; the new candidate is pending; local lastgood is
        // NOT evicted at keep=1; the OLDER verified point stays current.
        let out2 = run_backup_job(&mk_cfg(1), db_key, wrapping, &lease);
        assert_eq!(out2.outcome(), JobAttemptOutcome::AwaitingVerification);
        let pending2 = out2.status.remote_candidate.clone().expect("pending 2");
        assert_eq!(pending2.commit_sequence, 2);
        let vp2 = out2
            .status
            .verified_recovery_point
            .as_ref()
            .expect("older current");
        assert_eq!(vp2.snapshot_id, snap1, "older promoted point stays current");
        assert_eq!(vp2.destination_kind, "agent");
        assert!(vp2.retention_qualified);
        assert_eq!(vp2.commit_sequence, Some(1));
        // Local retention deferred: BOTH local copies survive at keep=1.
        assert!(
            data.path().join("backups").join(&snap1).is_dir(),
            "KEEP_N=1 pending successor cannot evict the lastgood local copy"
        );
        assert!(
            data.path()
                .join("backups")
                .join(&pending2.snapshot_id)
                .is_dir()
        );

        // ── Remove the LIVE source entirely; restore from the TARGET ──
        std::fs::remove_dir_all(&recordings).unwrap();
        std::fs::remove_file(&db_path).unwrap();
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            // Bind the restore to the AUTHENTICATED current anchor
            // (append-role readback), never blindly the newest snapshot:
            // the newest remote copy here is the pending, unqualified
            // candidate 2 — it is NOT current and must not be restored.
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let expect_read = expect.clone();
            let current_id = rt
                .block_on(async move {
                    let client = crate::client::RemoteRetentionClient::production_with_trust_root(
                        &url,
                        &append,
                        crate::client::ClientRole::Append,
                        &ca,
                    )
                    .unwrap();
                    match crate::source_remote::read_current(&client, &expect_read).await {
                        crate::source_remote::CurrentRead::Current(f) => Ok(f.snapshot_id),
                        other => Err(format!("{other:?}")),
                    }
                })
                .expect("authenticated current readback before restore");
            assert_eq!(
                current_id, snap1,
                "promoted older point is the authenticated current anchor"
            );
            // Destination guard stays owned HERE for the whole restore
            // block; only a &Path borrow moves into the async block, so
            // the pulled snapshot tree survives the future returning
            // (run-1766 NotFound root cause: the moved-in TempDir was
            // dropped at future completion, deleting the pull target).
            let dest = tempfile::tempdir().unwrap();
            let dest_path = dest.path();
            let url2 = env.https_url.clone();
            let append2 = env.append.clone();
            let ca2 = env.ca_pem_path.clone();
            let id2 = current_id.clone();
            let pulled = rt
                .block_on(async move {
                    let client = crate::client::BackupClient::qualified_production_with_trust_root(
                        &url2, &append2, &ca2,
                    )
                    .unwrap();
                    client.pull_snapshot(Some(&id2), dest_path, &wrapping).await
                })
                .expect("pull the authenticated current copy");
            let recovered = snapshot::recover_db_key(&pulled, &wrapping).unwrap();
            assert_eq!(*recovered, db_key, "known DB restored from the target");
            let restore_root = tempfile::tempdir().unwrap();
            let _restore_lease = medical_db::ownership::try_acquire_exclusive(
                restore_root.path(),
                medical_db::ownership::LeaseMode::ExclusiveMaintenance,
            )
            .expect("restore dest lease");
            let report = snapshot::restore_snapshot(
                &pulled,
                &wrapping,
                restore_root.path(),
                snapshot::KeyInstall::Skip,
                false,
                &_restore_lease,
            )
            .unwrap();
            assert!(report.files_restored >= 3, "db + wrapped key + audio");
            // BOTH known plaintexts decrypt from the restored tree.
            let database = medical_db::Database::open(
                &restore_root.path().join("medical.db"),
                Some(*recovered),
            )
            .unwrap();
            let conn = database.conn().unwrap();
            let mut stmt = conn.prepare("SELECT audio_path FROM recordings").unwrap();
            let paths: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(paths.len(), 2, "complete DB restored");
            let mut expected: Vec<&str> = plaintexts.to_vec();
            for p in &paths {
                let bytes = std::fs::read(restore_root.path().join(p)).unwrap();
                let plain = medical_security::file_crypto::decrypt_bytes_with_key(&wav_key, &bytes)
                    .unwrap();
                let text = String::from_utf8(plain).unwrap();
                let before = expected.len();
                expected.retain(|e| e != &text.as_str());
                assert_eq!(expected.len(), before - 1, "known plaintext: {text}");
            }
            assert!(expected.is_empty(), "both audios restored from target");
            // Revive the LIVE source IN PLACE from the same verified
            // target copy: restore remaps the captured rows' audio
            // bindings to absolute paths under the destination, so the
            // live tree must BE the restore destination — copying files
            // alone would leave the DB pointing into this dropped
            // scratch dir (run-3 coverage UNKNOWN root cause).
            snapshot::restore_snapshot(
                &pulled,
                &wrapping,
                data.path(),
                snapshot::KeyInstall::Skip,
                true,
                &lease,
            )
            .expect("in-place recovery into the live data tree");
            assert!(
                db_path.exists(),
                "live source DB restored from the target before run 3"
            );
        }

        // ── Current status with NO attempt file: the live readback (not
        // the status copy) still reports the promoted current anchor.
        std::fs::remove_file(data.path().join(status::STATUS_FILE)).unwrap();
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let expect_clone = expect.clone();
            let read = rt.block_on(async move {
                let client = crate::client::RemoteRetentionClient::production_with_trust_root(
                    &url,
                    &append,
                    crate::client::ClientRole::Append,
                    &ca,
                )
                .unwrap();
                crate::source_remote::read_current(&client, &expect_clone).await
            });
            match read {
                crate::source_remote::CurrentRead::Current(f) => {
                    assert_eq!(f.snapshot_id, snap1);
                }
                other => panic!("live current read after promotion: {other:?}"),
            }
        }

        // A later valid action in the SAME process succeeds (verifier
        // promotes pending2, then run 3 reconciles and reports the
        // current anchor while its own new candidate awaits).
        let s2 = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(s2.status, crate::verifier::RunStatus::Completed);
        let out3 = run_backup_job(&mk_cfg(1), db_key, wrapping, &lease);
        assert_eq!(
            out3.outcome(),
            JobAttemptOutcome::AwaitingVerification,
            "run 3 reconciles promoted pending2 and queues its own candidate — events: {:?} / failure: {:?} / statusWriteFailed: {:?}",
            out3.events,
            out3.status.failure,
            out3.status_write_failed
        );
        let vp3 = out3
            .status
            .verified_recovery_point
            .as_ref()
            .expect("current");
        assert_eq!(vp3.snapshot_id, pending2.snapshot_id);
        drop(lease);
        drop(env);
    }

    // ── K2: preflight identity/refusal matrix against the REAL qualified
    // TLS target. Every mismatched dimension refuses BEFORE any upload
    // (zero remote snapshots, zero staged output) with a dimension-
    // specific actionable failure; the SAME process then succeeds with
    // the correct expectations (corrected-next-job), and a restarted
    // (status-file-removed) run reconciles from live target truth. ──
    #[test]
    fn k2_preflight_identity_mismatches_refuse_zero_upload_then_recover() {
        use medical_core::types::settings::BackupSourceQualification;
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xA2u8; 32];
        let wrapping = [0xB2u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let env = spawn_k1_tls_agent(&wrapping);
        let good = k1_expectation(&env, &wrapping);

        type K2Dimension<'a> = (
            &'a str,
            Box<dyn Fn(&mut BackupSourceQualification)>,
            &'a str,
        );
        let cases: Vec<K2Dimension> = vec![
            (
                "wrong target_id",
                Box::new(|e: &mut BackupSourceQualification| {
                    e.target_id = "00000000-0000-4901-8201-030405060708".to_string();
                }),
                "identity does not match",
            ),
            // Wrong recovery domain is caught by the LOCAL wrapping-key
            // binding (validate_against_local) BEFORE any network traffic
            // — a distinct earlier refusal than the target-identity tuple.
            (
                "wrong recovery_domain",
                Box::new(|e: &mut BackupSourceQualification| {
                    e.recovery_domain = "11".repeat(32);
                }),
                "recovery domain does not match this machine's wrapping key",
            ),
            (
                "wrong key_epoch",
                Box::new(|e: &mut BackupSourceQualification| e.key_epoch = 2),
                "identity does not match",
            ),
            (
                "wrong verifier_epoch",
                Box::new(|e: &mut BackupSourceQualification| e.verifier_epoch = 2),
                "verifier epoch",
            ),
            (
                "unallowed scope",
                Box::new(|e: &mut BackupSourceQualification| {
                    e.scope = "KERNEL".to_string();
                }),
                "does not allow scope",
            ),
            (
                "pinned trust root removed (system roots vs fixture CA)",
                Box::new(|e: &mut BackupSourceQualification| e.trust_root_pem = None),
                "",
            ),
        ];

        let mk_cfg = |expect: BackupSourceQualification| JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 1,
            staging_root: None,
            source_expectation: Some(expect),
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");

        for (name, mutate, needle) in &cases {
            let mut broken = good.clone();
            mutate(&mut broken);
            let out = run_backup_job(&mk_cfg(broken), db_key, wrapping, &lease);
            assert_eq!(
                out.outcome(),
                JobAttemptOutcome::Failed,
                "{name}: mismatched expectations must FAIL the run — events: {:?}",
                out.events
            );
            let failure = out.status.failure.as_deref().unwrap_or("");
            if !needle.is_empty() {
                assert!(
                    failure.contains(needle),
                    "{name}: dimension-specific refusal, got: {failure}"
                );
            } else {
                assert!(!failure.is_empty(), "{name}: refusal must state its reason");
            }
            // ZERO upload/commit: nothing staged locally either.
            let leftovers: Vec<_> = std::fs::read_dir(data.path().join("backups"))
                .map(|rd| rd.flatten().collect())
                .unwrap_or_default();
            assert!(
                leftovers.is_empty(),
                "{name}: nothing staged: {leftovers:?}"
            );
        }

        // Zero REMOTE blobs across every refusal — checked with the real
        // append credential over the same TLS target.
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let listed = rt
                .block_on(async move {
                    let client = crate::client::BackupClient::qualified_production_with_trust_root(
                        &url, &append, &ca,
                    )
                    .unwrap();
                    client.list_snapshots().await
                })
                .expect("live target reachable");
            assert!(
                listed.is_empty(),
                "every refused preflight must leave the target empty: {listed:?}"
            );
        }

        // Corrected next job in the SAME process succeeds (queued upload).
        let out_ok = run_backup_job(&mk_cfg(good.clone()), db_key, wrapping, &lease);
        assert_eq!(
            out_ok.outcome(),
            JobAttemptOutcome::AwaitingVerification,
            "events: {:?}",
            out_ok.events
        );
        let pending = out_ok
            .status
            .remote_candidate
            .clone()
            .expect("pending facts");

        // Independent promotion, then a RESTARTED (no status file) source
        // run reconciles purely from live target truth.
        let s = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(s.status, crate::verifier::RunStatus::Completed);
        std::fs::remove_file(data.path().join(status::STATUS_FILE)).unwrap();
        let out_restart = run_backup_job(&mk_cfg(good.clone()), db_key, wrapping, &lease);
        assert_eq!(
            out_restart.outcome(),
            JobAttemptOutcome::AwaitingVerification,
            "restarted reconciliation must succeed — events: {:?}",
            out_restart.events
        );
        let vp = out_restart
            .status
            .verified_recovery_point
            .as_ref()
            .expect("reconciled current from live target");
        assert_eq!(vp.snapshot_id, pending.snapshot_id);
        drop(lease);
        drop(env);
    }

    // ── K3: asynchronous remote truth — superseded successor, restart
    // reconciliation, and honest UNAVAILABLE when the target goes away
    // (never a cached green). ──
    #[test]
    fn k3_superseded_restart_reconciliation_and_unavailable() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xA3u8; 32];
        let wrapping = [0xB3u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let env = spawn_k1_tls_agent(&wrapping);
        let expect = k1_expectation(&env, &wrapping);
        let mk_cfg = || JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 1,
            staging_root: None,
            source_expectation: Some(expect.clone()),
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");

        let out1 = run_backup_job(&mk_cfg(), db_key, wrapping, &lease);
        assert_eq!(out1.outcome(), JobAttemptOutcome::AwaitingVerification);
        let snap1 = out1.status.remote_candidate.clone().unwrap().snapshot_id;

        // Independent promotion of the FIRST candidate; second upload
        // becomes pending while snap1 stays current.
        assert_eq!(
            k1_run_independent_verifier(&env, &wrapping).status,
            crate::verifier::RunStatus::Completed
        );
        let out2 = run_backup_job(&mk_cfg(), db_key, wrapping, &lease);
        assert_eq!(out2.outcome(), JobAttemptOutcome::AwaitingVerification);
        let snap2 = out2.status.remote_candidate.clone().unwrap().snapshot_id;
        assert_eq!(
            out2.status
                .verified_recovery_point
                .as_ref()
                .unwrap()
                .snapshot_id,
            snap1,
            "older promoted point stays current while snap2 awaits"
        );

        // Promote snap2: the readback now reports snap2 CURRENT and snap1
        // superseded-historical — never BOTH current, never snap1 again.
        assert_eq!(
            k1_run_independent_verifier(&env, &wrapping).status,
            crate::verifier::RunStatus::Completed
        );
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let e2 = expect.clone();
            let read = rt.block_on(async move {
                let client = crate::client::RemoteRetentionClient::production_with_trust_root(
                    &url,
                    &append,
                    crate::client::ClientRole::Append,
                    &ca,
                )
                .unwrap();
                crate::source_remote::read_current(&client, &e2).await
            });
            match read {
                crate::source_remote::CurrentRead::Current(f) => {
                    assert_eq!(f.snapshot_id, snap2, "newest promoted point is current");
                }
                other => panic!("expected Current after second promotion: {other:?}"),
            }
        }

        // Target goes away entirely: the readback is UNAVAILABLE — an
        // availability problem, never a cached green. (The pinned CA is
        // re-written to a fresh managed-scratch pin so the checked client
        // can still be constructed after the fixture's own scratch dir is
        // gone; the connection then genuinely fails.)
        let ca_pem = env.ca_pem.clone();
        let dead_url = env.https_url.clone();
        drop(env);
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let pin = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(pin.path(), &ca_pem).unwrap();
            let e2 = expect.clone();
            let read = rt.block_on(async move {
                let client = crate::client::RemoteRetentionClient::production_with_trust_root(
                    &dead_url,
                    "append-credential-of-record",
                    crate::client::ClientRole::Append,
                    pin.path(),
                )
                .unwrap();
                crate::source_remote::read_current(&client, &e2).await
            });
            match read {
                crate::source_remote::CurrentRead::Unavailable(_) => {}
                other => panic!("dead target must read UNAVAILABLE, never green: {other:?}"),
            }
        }
        drop(lease);
    }

    // ── K2 (RUN-KEY MISMATCH, class-isolated): the imported
    // expectations MATCH the live target's authenticated capabilities
    // exactly (URL, domain, epochs, scope — `k1_expectation` of the
    // TRUE key), but the wrapping key actually in hand on THIS machine
    // differs. The LOCAL binding (`validate_against_local`) must refuse
    // BEFORE any build, blob or commit: the target could never verify
    // this source's snapshots, so an upload here would strand an
    // unrecoverable point. This is exactly the class the K9(a)
    // mutation control breaks — with the local binding removed, this
    // bad point UPLOADS (Codie R1 F1 isolating probe, lifted into the
    // product suite). ──
    #[test]
    fn k2_run_key_mismatch_caps_matching_refuses_zero_upload() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xA6u8; 32];
        let true_wrapping = [0xB7u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        // Target qualified for the TRUE wrapping key's recovery domain;
        // expectations match its caps exactly.
        let env = spawn_k1_tls_agent(&true_wrapping);
        let good = k1_expectation(&env, &true_wrapping);
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 1,
            staging_root: None,
            source_expectation: Some(good),
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        // THIS machine holds a DIFFERENT wrapping key.
        let wrong_wrapping = [0xC7u8; 32];
        let out = run_backup_job(&cfg, db_key, wrong_wrapping, &lease);
        assert_eq!(
            out.outcome(),
            JobAttemptOutcome::Failed,
            "a run-key mismatch must FAIL the run — events: {:?}",
            out.events
        );
        let failure = out.status.failure.as_deref().unwrap_or("");
        assert!(
            failure.contains("does not match this machine's wrapping key"),
            "run-key refusal must state the LOCAL binding reason, got: {failure}"
        );
        assert!(
            out.status.remote_candidate.is_none(),
            "no pending facts may exist for a refused point"
        );
        assert!(
            out.status.verified_recovery_point.is_none(),
            "a refused point can never verify"
        );
        // ZERO upload — nothing staged locally...
        let leftovers: Vec<_> = std::fs::read_dir(data.path().join("backups"))
            .map(|rd| rd.flatten().collect())
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "nothing staged: {leftovers:?}");
        // ...and the live target (checked with the real append
        // credential over the same TLS agent) is EMPTY.
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let listed = rt
                .block_on(async move {
                    let client = crate::client::BackupClient::qualified_production_with_trust_root(
                        &url, &append, &ca,
                    )
                    .unwrap();
                    client.list_snapshots().await
                })
                .expect("live target reachable");
            assert!(
                listed.is_empty(),
                "the bad point must never upload: {listed:?}"
            );
        }
        drop(lease);
        drop(env);
    }

    // ── K3 (AGENT-PATH TARGET-COPY FAILURE AFTER AN ACCEPTED UPLOAD):
    // the upload is accepted and the source is honestly PENDING; an
    // independently operated verifier then REFUSES the candidate
    // because a TARGET-side blob is corrupt (the target's own
    // stored-envelope revalidation catches it at the CHALLENGE stage —
    // the actual stage, no check disabled/bypassed to force one). The source keeps its pending facts AND the prior
    // independently verified CURRENT anchor (asserted SEPARATELY),
    // nothing is falsely promoted, pruned or evicted at KEEP_N=1, and
    // after the target copy is repaired the next independent verifier
    // pass promotes the SAME candidate, after which the next valid
    // source action reconciles against it. ──
    // This corruption/repair fixture requires Unix at-rest mode bits.
    #[cfg(unix)]
    #[test]
    fn k3_target_corrupt_verifier_failure_pending_and_prior_current_kept_then_recovery() {
        use medical_core::types::recording::Recording;
        use medical_db::recordings::RecordingsRepo;

        let data = tempfile::tempdir().unwrap();
        let db_key = [0xA7u8; 32];
        let wrapping = [0xB8u8; 32];
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        let insert_recording = |name: &str, plain: &str| {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            let rec = Recording::new("{}".to_string(), recordings.join(name));
            RecordingsRepo::insert(&conn, &rec).unwrap();
            drop(database);
            std::fs::write(
                recordings.join(name),
                medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, plain.as_bytes())
                    .unwrap(),
            )
            .unwrap();
        };
        insert_recording("k3d-alpha.enc", "RIFF k3d alpha payload");
        insert_recording("k3d-beta.enc", "RIFF k3d beta payload");

        let env = spawn_k1_tls_agent(&wrapping);
        let expect = k1_expectation(&env, &wrapping);
        let mk_cfg = || JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 1,
            staging_root: None,
            source_expectation: Some(expect.clone()),
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");

        // Authenticated append-role CURRENT readback (the source's own
        // bounded read path) — None unless a CURRENT anchor exists.
        let read_current_id = |env: &K1TlsAgent,
                               e: &medical_core::types::settings::BackupSourceQualification|
         -> Option<String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let e = e.clone();
            rt.block_on(async move {
                let client = crate::client::RemoteRetentionClient::production_with_trust_root(
                    &url,
                    &append,
                    crate::client::ClientRole::Append,
                    &ca,
                )
                .unwrap();
                match crate::source_remote::read_current(&client, &e).await {
                    crate::source_remote::CurrentRead::Current(f) => Some(f.snapshot_id),
                    _ => None,
                }
            })
        };
        // Live qualified snapshot listing with the real append credential.
        let live_listing = |env: &K1TlsAgent| -> Vec<String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            rt.block_on(async move {
                let client = crate::client::BackupClient::qualified_production_with_trust_root(
                    &url, &append, &ca,
                )
                .unwrap();
                client
                    .list_snapshots()
                    .await
                    .expect("live target reachable")
                    .into_iter()
                    .map(|s| s.snapshot_id)
                    .collect()
            })
        };
        // Every CAS blob name currently on the target fixture.
        let blob_names = || -> std::collections::BTreeSet<String> {
            fn walk(dir: &std::path::Path, out: &mut std::collections::BTreeSet<String>) {
                if let Ok(rd) = std::fs::read_dir(dir) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            walk(&p, out);
                        } else {
                            out.insert(p.file_name().unwrap().to_string_lossy().into_owned());
                        }
                    }
                }
            }
            let mut out = std::collections::BTreeSet::new();
            walk(
                &env._root_keep.path().join(crate::agent::BLOBS_DIR),
                &mut out,
            );
            out
        };

        // ── Run 1: qualified upload → PENDING → independent promotion ──
        let out1 = run_backup_job(&mk_cfg(), db_key, wrapping, &lease);
        assert_eq!(
            out1.outcome(),
            JobAttemptOutcome::AwaitingVerification,
            "events: {:?}",
            out1.events
        );
        let snap1 = out1
            .status
            .remote_candidate
            .as_ref()
            .expect("pending facts")
            .snapshot_id
            .clone();
        let s1 = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(s1.status, crate::verifier::RunStatus::Completed);
        assert_eq!(
            s1.results[0].status,
            crate::verifier::CandidateStatus::Current
        );
        assert_eq!(
            read_current_id(&env, &expect),
            Some(snap1.clone()),
            "promoted run-1 point is the authenticated CURRENT anchor"
        );

        // ── Run 2 (KEEP_N=1 successor with NEW content) → PENDING with
        // the prior current retained (asserted separately below) ──
        insert_recording("k3d-gamma.enc", "RIFF k3d gamma payload");
        let blobs_before = blob_names();
        let out2 = run_backup_job(&mk_cfg(), db_key, wrapping, &lease);
        assert_eq!(
            out2.outcome(),
            JobAttemptOutcome::AwaitingVerification,
            "events: {:?}",
            out2.events
        );
        let pending2 = out2.status.remote_candidate.clone().expect("pending 2");
        let snap2 = pending2.snapshot_id.clone();
        assert_eq!(pending2.commit_sequence, 2);
        let vp2 = out2
            .status
            .verified_recovery_point
            .as_ref()
            .expect("prior current retained through the pending run");
        assert_eq!(vp2.snapshot_id, snap1);
        // Candidate 2 owns at least one NEW CAS blob (the new recording
        // changed the DB and audio payloads).
        let new_blobs: Vec<String> = blob_names().difference(&blobs_before).cloned().collect();
        assert!(
            !new_blobs.is_empty(),
            "candidate 2 must own new CAS blobs to corrupt"
        );

        // ── Corrupt ONE target-side blob of candidate 2 in place ──
        // Harness fault injection on the TARGET FIXTURE: the store's
        // at-rest immutability (0o444 blobs) is relaxed only for this
        // one file to simulate target-side bit rot, then restored —
        // no product check is touched.
        let victim = crate::agent::blob_path(env._root_keep.path(), &new_blobs[0]);
        let original = std::fs::read(&victim).expect("victim blob exists");
        assert!(original.len() > 16, "blob has ciphertext to corrupt");
        let mut corrupted = original.clone();
        for b in corrupted.iter_mut().take(16) {
            *b ^= 0xFF;
        }
        assert_ne!(corrupted, original, "corruption must change bytes");
        use std::os::unix::fs::PermissionsExt;
        let original_perms = std::fs::metadata(&victim).unwrap().permissions();
        let set_mode = |mode: u32| {
            std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o644);
        std::fs::write(&victim, &corrupted).unwrap();
        set_mode(0o444);
        // Repair later restores the original bytes AND at-rest mode.
        let repair_victim = |original: &Vec<u8>, original_perms: &std::fs::Permissions| {
            set_mode(0o644);
            std::fs::write(&victim, original).unwrap();
            std::fs::set_permissions(&victim, original_perms.clone()).unwrap();
        };
        // ── Independent verifier FAILS the corrupt candidate. With a
        // corrupt target blob the REAL pipeline refuses at the CHALLENGE
        // stage: the target's own stored-envelope revalidation detects
        // that a committed blob no longer hashes to its CAS key (HTTP
        // 409) before any transfer or drill — the actual stage is
        // asserted, nothing is bypassed or relabelled. ──
        let s2 = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(
            s2.status,
            crate::verifier::RunStatus::CompletedWithFailures,
            "a refused candidate is an honest completed-with-failures run: {s2:?}"
        );
        assert_eq!(
            s2.candidates_discovered, 1,
            "only the unanchored candidate: {s2:?}"
        );
        let r2 = &s2.results[0];
        assert_eq!(r2.snapshot_id, snap2);
        assert_eq!(
            r2.status,
            crate::verifier::CandidateStatus::Refused,
            "the corrupt target copy must be REFUSED verification: {r2:?}"
        );
        assert_eq!(
            r2.stage,
            Some(crate::verifier::Stage::Challenge),
            "the refusal names the stage the real pipeline reached: {r2:?}"
        );
        assert!(
            r2.detail.contains("content does not hash to its key"),
            "the refusal states the target-side corruption: {r2:?}"
        );

        // ── Source honesty through the target-side refusal, asserted
        // SEPARATELY: pending facts intact, prior CURRENT anchor intact,
        // no false promotion, no eviction at KEEP_N=1, no remote prune. ──
        assert_eq!(
            read_current_id(&env, &expect),
            Some(snap1.clone()),
            "the PRIOR verified anchor stays the authenticated CURRENT — never the refused candidate"
        );
        let persisted = status::read_status(data.path()).expect("status persisted");
        assert_eq!(
            persisted.last_attempt_outcome.as_deref(),
            Some("awaitingVerification"),
            "the source never re-labels a refused candidate"
        );
        let persisted_pending = persisted
            .remote_candidate
            .as_ref()
            .expect("pending facts kept");
        assert_eq!(persisted_pending.snapshot_id, snap2);
        assert_eq!(persisted_pending.commit_sequence, 2);
        let persisted_vp = persisted
            .verified_recovery_point
            .as_ref()
            .expect("prior verified facts kept");
        assert_eq!(persisted_vp.snapshot_id, snap1);
        assert!(
            data.path().join("backups").join(&snap1).is_dir(),
            "KEEP_N=1: the prior verified local lastgood is NOT evicted while candidate 2 awaits"
        );
        assert!(
            data.path().join("backups").join(&snap2).is_dir(),
            "the pending candidate's recoverable local copy is retained"
        );
        let mut listed = live_listing(&env);
        listed.sort();
        let mut expected_listing = vec![snap1.clone(), snap2.clone()];
        expected_listing.sort();
        assert_eq!(
            listed, expected_listing,
            "no remote prune from a refused verification"
        );

        // ── Repair the target copy; the NEXT independent pass promotes
        // the SAME candidate; the next valid source action reconciles. ──
        repair_victim(&original, &original_perms);
        let s3 = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(s3.status, crate::verifier::RunStatus::Completed, "{s3:?}");
        assert_eq!(s3.results[0].snapshot_id, snap2);
        assert_eq!(
            s3.results[0].status,
            crate::verifier::CandidateStatus::Current
        );
        assert_eq!(
            read_current_id(&env, &expect),
            Some(snap2.clone()),
            "the repaired candidate is promoted and current"
        );
        let out3 = run_backup_job(&mk_cfg(), db_key, wrapping, &lease);
        assert_eq!(
            out3.outcome(),
            JobAttemptOutcome::AwaitingVerification,
            "next valid action queues a NEW candidate — events: {:?}",
            out3.events
        );
        let pending3 = out3.status.remote_candidate.as_ref().expect("pending 3");
        assert_eq!(pending3.commit_sequence, 3);
        assert_eq!(
            out3.status
                .verified_recovery_point
                .as_ref()
                .expect("reconciled current")
                .snapshot_id,
            snap2
        );
        drop(lease);
        drop(env);
    }

    // ── K3 (source `/commit` LOST ACK): the target commits durably but
    // the ACK is swallowed in transit. The source run FAILS honestly
    // (never pending-false-green, never verified), the local lastgood
    // survives at KEEP_N=1, an exact same-state replay of the SAME
    // candidate returns the EXISTING durable commit (no second bump),
    // and a subsequent valid action recovers under the SAME non-reset
    // state. This is the SOURCE-side commit ambiguity — distinct from
    // the Stage06 verifier `/qualify` lost ACK (J8 v3). ──
    #[test]
    fn k3_source_commit_lost_ack_honest_failure_exact_replay_no_second_bump() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xA4u8; 32];
        let wrapping = [0xB5u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let env = spawn_k1_tls_agent_with_fault(&wrapping, K1Fault::DropCommitAck);
        let expect = k1_expectation(&env, &wrapping);
        let mk_cfg = || JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 1,
            staging_root: None,
            source_expectation: Some(expect.clone()),
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");

        // Run 1: the target commits, the proxy swallows the response.
        let out1 = run_backup_job(&mk_cfg(), db_key, wrapping, &lease);
        assert_eq!(
            out1.outcome(),
            JobAttemptOutcome::Failed,
            "a lost commit ACK is an honest transport failure — events: {:?}",
            out1.events
        );
        assert!(!out1.success());
        assert!(
            out1.status.verified_recovery_point.is_none(),
            "no ACK can never certify verification"
        );
        assert!(
            out1.status.remote_candidate.is_none(),
            "without the ACK there are no durable pending facts to record"
        );
        let persisted1 = status::read_status(data.path()).expect("failed attempt persisted");
        assert_eq!(persisted1.last_attempt_outcome.as_deref(), Some("failed"));
        assert!(persisted1.verified_recovery_point.is_none());
        // KEEP_N=1: the failed upload must NOT evict the local lastgood.
        let backups_dir = data.path().join("backups");
        let mut local_snaps: Vec<String> = std::fs::read_dir(&backups_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|n| !n.starts_with('.'))
            .collect();
        local_snaps.sort();
        assert_eq!(local_snaps.len(), 1, "local recoverable copy retained");
        let snap1 = local_snaps[0].clone();

        // The target durably committed DESPITE the lost ACK — a live
        // qualified listing shows exactly ONE committed snapshot and NO
        // partial residue.
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let listed = rt
                .block_on(async move {
                    let client = crate::client::BackupClient::qualified_production_with_trust_root(
                        &url, &append, &ca,
                    )
                    .unwrap();
                    client.list_snapshots().await
                })
                .expect("live target reachable");
            assert_eq!(listed.len(), 1, "committed once, exactly: {listed:?}");
            assert_eq!(listed[0].snapshot_id, snap1);
        }

        // Exact same-state REPLAY of the SAME candidate through the
        // production push path: the target's idempotent exact-commit
        // retry returns the EXISTING durable result — same identity,
        // commit #1, NO second bump, blobs already present.
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let ctx = crate::source_remote::qualification_context(&expect);
            let dir = backups_dir.join(&snap1);
            let (_receipt, stats, ack) = rt
                .block_on(async move {
                    let client = crate::client::BackupClient::qualified_production_with_trust_root(
                        &url, &append, &ca,
                    )
                    .unwrap();
                    client
                        .push_snapshot_qualified(&dir, None, &wrapping, &ctx)
                        .await
                })
                .expect("exact replay succeeds");
            assert_eq!(
                ack.status,
                crate::remote_retention::STATUS_TRANSPORT_COMMITTED_UNQUALIFIED
            );
            assert_eq!(ack.snapshot_id, snap1);
            assert_eq!(
                ack.commit_sequence, 1,
                "exact replay must NOT bump the commit sequence"
            );
            assert!(
                stats.skipped >= 1,
                "replayed blobs are already present (CAS dedupe): {stats:?}"
            );
        }

        // The separately-operated verifier discovers EXACTLY ONE
        // candidate (the lost-ACK commit; the replay created none) and
        // promotes it.
        let summary = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(summary.status, crate::verifier::RunStatus::Completed);
        assert_eq!(
            summary.candidates_discovered, 1,
            "no second candidate exists"
        );
        assert_eq!(
            summary.results[0].status,
            crate::verifier::CandidateStatus::Current
        );

        // Restart reconciliation with the attempt file REMOVED: the
        // next valid action under the SAME non-reset state builds a NEW
        // candidate (commit #2 — the replay above created no candidate)
        // while the promoted point stays the durable CURRENT anchor
        // (commit #1) and the local lastgood survives at keep=1.
        std::fs::remove_file(data.path().join(status::STATUS_FILE)).unwrap();
        let out2 = run_backup_job(&mk_cfg(), db_key, wrapping, &lease);
        assert_eq!(
            out2.outcome(),
            JobAttemptOutcome::AwaitingVerification,
            "next valid action queues a NEW candidate — events: {:?}",
            out2.events
        );
        let pending2 = out2.status.remote_candidate.clone().expect("pending 2");
        assert_ne!(
            pending2.snapshot_id, snap1,
            "a fresh build is a NEW candidate, not a re-commit of the replayed one"
        );
        assert_eq!(
            pending2.commit_sequence, 2,
            "the exact replay left the sequence at 1, so the next NEW commit is #2"
        );
        let vp = out2
            .status
            .verified_recovery_point
            .as_ref()
            .expect("reconciled current from live target");
        assert_eq!(vp.snapshot_id, snap1);
        assert_eq!(vp.commit_sequence, Some(1));
        drop(lease);
        drop(env);
    }

    // ── K2 (PARTIAL UPLOAD): the first `/file` body is truncated
    // mid-request, so the target never receives a complete upload and
    // NOTHING is committed. The run fails honestly with the local
    // lastgood retained, and a clean same-state retry commits for the
    // first time as commit #1 with every blob uploaded NEW (zero
    // residue from the partial attempt). ──
    #[test]
    fn k2_partial_upload_zero_commit_then_clean_retry_recovery() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xA5u8; 32];
        let wrapping = [0xB6u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let env = spawn_k1_tls_agent_with_fault(&wrapping, K1Fault::DropUploadBody);
        let expect = k1_expectation(&env, &wrapping);
        let mk_cfg = || JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 1,
            staging_root: None,
            source_expectation: Some(expect.clone()),
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");

        // Run 1: truncated upload body — honest failure, nothing staged
        // as pending or verified.
        let out1 = run_backup_job(&mk_cfg(), db_key, wrapping, &lease);
        assert_eq!(
            out1.outcome(),
            JobAttemptOutcome::Failed,
            "partial upload is an honest failure — events: {:?}",
            out1.events
        );
        assert!(!out1.success());
        assert!(out1.status.verified_recovery_point.is_none());
        assert!(out1.status.remote_candidate.is_none());
        let persisted1 = status::read_status(data.path()).expect("failed attempt persisted");
        assert_eq!(persisted1.last_attempt_outcome.as_deref(), Some("failed"));
        let backups_dir = data.path().join("backups");
        let local_count = std::fs::read_dir(&backups_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .count();
        assert_eq!(local_count, 1, "local recoverable copy retained");

        // ZERO remote commit: the verifier (separately operated) finds
        // NO candidate at all, and the live listing is empty.
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let listed = rt
                .block_on(async move {
                    let client = crate::client::BackupClient::qualified_production_with_trust_root(
                        &url, &append, &ca,
                    )
                    .unwrap();
                    client.list_snapshots().await
                })
                .expect("live target reachable");
            assert!(
                listed.is_empty(),
                "partial upload committed nothing: {listed:?}"
            );
        }
        let summary = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(
            summary.status,
            crate::verifier::RunStatus::CompletedNoWork,
            "no-work completion IS the zero-candidate proof"
        );
        assert_eq!(
            summary.candidates_discovered, 0,
            "nothing for the verifier to discover"
        );

        // Clean retry (the one-shot fault is consumed): the FIRST
        // complete commit ever lands as commit #1 with every blob NEW.
        let out2 = run_backup_job(&mk_cfg(), db_key, wrapping, &lease);
        assert_eq!(
            out2.outcome(),
            JobAttemptOutcome::AwaitingVerification,
            "events: {:?}",
            out2.events
        );
        let pending2 = out2.status.remote_candidate.clone().expect("pending facts");
        assert_eq!(
            pending2.commit_sequence, 1,
            "the partial attempt left no commit behind"
        );
        assert!(
            out2.events
                .iter()
                .any(|e| e.line.contains("0 already present")),
            "every blob uploaded NEW (no residue from the truncated attempt): {:?}",
            out2.events
        );

        // Promotion, then the readback is CURRENT for the retried
        // candidate — full recovery without any fixture reset.
        let s = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(s.status, crate::verifier::RunStatus::Completed);
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let url = env.https_url.clone();
            let append = env.append.clone();
            let ca = env.ca_pem_path.clone();
            let e2 = expect.clone();
            let read = rt.block_on(async move {
                let client = crate::client::RemoteRetentionClient::production_with_trust_root(
                    &url,
                    &append,
                    crate::client::ClientRole::Append,
                    &ca,
                )
                .unwrap();
                crate::source_remote::read_current(&client, &e2).await
            });
            match read {
                crate::source_remote::CurrentRead::Current(f) => {
                    assert_eq!(f.snapshot_id, pending2.snapshot_id);
                    assert_eq!(f.commit_sequence, 1);
                }
                other => panic!("expected Current after promotion: {other:?}"),
            }
        }
        drop(lease);
        drop(env);
    }

    // ── K7: REAL TLS/auth/separation — wrong pinned CA, wrong hostname,
    // insecure endpoint, and the append credential refused on every
    // verifier-only route (nothing enrolled, zero target state change). ──
    #[test]
    fn k7_wrong_ca_wrong_host_insecure_and_zero_privileged_routes() {
        let env = spawn_k1_tls_agent(&[0xC1u8; 32]);
        // A SECOND fixture with its own CA: pinning env2's CA while
        // dialing env's listener is the wrong-CA case.
        let env2 = spawn_k1_tls_agent(&[0xC2u8; 32]);
        // A fixture whose cert does NOT cover 127.0.0.1: dialing the IP
        // is the wrong-hostname case.
        let env3 = spawn_k1_tls_agent_with_sans(&[0xC3u8; 32], vec!["localhost".to_string()]);
        // Rewrite env3's URL host to 127.0.0.1 (same port, unmatched name).
        let ip_url = env3.https_url.replacen("localhost", "127.0.0.1", 1);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let url = env.https_url.clone();
        let append = env.append.clone();
        let wrong_ca = env2.ca_pem_path.clone();
        let ip_url2 = ip_url.clone();
        let append3 = env3.append.clone();
        let e3ca = env3.ca_pem_path.clone();
        let insecure_url = ip_url.clone().replacen("https", "http", 1);
        rt.block_on(async move {
            // (a) wrong pinned CA → real TLS refusal.
            let wrong = crate::client::RemoteRetentionClient::production_with_trust_root(
                &url,
                &append,
                crate::client::ClientRole::Append,
                &wrong_ca,
            )
            .unwrap();
            assert!(
                wrong.capabilities().await.is_err(),
                "a differently-pinned CA must fail the TLS handshake"
            );

            // (b) wrong hostname → real TLS refusal (cert lacks the SAN).
            let mismatched = crate::client::RemoteRetentionClient::production_with_trust_root(
                &ip_url2,
                &append3,
                crate::client::ClientRole::Append,
                &e3ca,
            )
            .unwrap();
            assert!(
                mismatched.capabilities().await.is_err(),
                "a hostname not on the certificate must fail verification"
            );

            // (c) insecure endpoint refused at construction — checked
            // transport never dials plaintext.
            assert!(
                crate::client::RemoteRetentionClient::production(
                    &insecure_url,
                    &append3,
                    crate::client::ClientRole::Append
                )
                .is_err(),
                "an http:// target URL must be refused before any connection"
            );

            // (d) the append credential is refused on EVERY verifier-only
            // route against the live target (challenges / qualify / cancel)
            // and nothing is enrolled afterwards. (Continued below with
            // the properly-pinned client for env3.)
        });

        // (d) continued with the properly-pinned client for env3.
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let append3 = env3.append.clone();
            let ca3 = env3.ca_pem_path.clone();
            let localhost_url = env3.https_url.clone();
            rt.block_on(async move {
                let client = crate::client::RemoteRetentionClient::production_with_trust_root(
                    &localhost_url,
                    &append3,
                    crate::client::ClientRole::Append,
                    &ca3,
                )
                .unwrap();
                use crate::coverage::CoverageSummary;
                use crate::remote_retention::{ChallengeRequest, HexDigest64, QualifyRequest};
                let challenge = ChallengeRequest {
                    protocol_version: crate::remote_retention::PROTOCOL_VERSION,
                    target_id: "0f0e0d0c-0b0a-4901-8201-030405060708".to_string(),
                    recovery_domain: "22".repeat(32),
                    key_epoch: 1,
                    snapshot_id: "k7-probe".into(),
                    envelope_sha256: HexDigest64("ab".repeat(32)),
                    scope: "DEVICE".into(),
                    expected_anchor_generation: 0,
                };
                assert!(
                    client.create_challenge(&challenge).await.is_err(),
                    "append credential refused on /challenges"
                );
                let coverage = CoverageSummary {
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
                };
                let qualify = QualifyRequest {
                    challenge_id: "k7-none".into(),
                    protocol_version: crate::remote_retention::PROTOCOL_VERSION,
                    target_id: challenge.target_id.clone(),
                    recovery_domain: challenge.recovery_domain.clone(),
                    key_epoch: 1,
                    verifier_epoch: 1,
                    snapshot_id: "k7-probe".into(),
                    envelope_sha256: HexDigest64("ab".repeat(32)),
                    scope: "DEVICE".into(),
                    expected_anchor_generation: 0,
                    commit_sequence: 1,
                    check_policy_version: 1,
                    evidence_sha256: HexDigest64("cd".repeat(32)),
                    coverage,
                };
                assert!(
                    client.qualify(&qualify).await.is_err(),
                    "append credential refused on /qualify"
                );
                assert!(
                    client.cancel_challenge("k7-none").await.is_err(),
                    "append credential refused on challenge cancel"
                );
                // Zero enrollment: candidate discovery itself is
                // verifier-only — the append role cannot even READ
                // verifier state (real 403), let alone create any.
                let refused = client
                    .candidates()
                    .await
                    .expect_err("candidate discovery is verifier-only");
                assert!(
                    refused.to_string().contains("verifier-only"),
                    "explicit verifier-only refusal: {refused}"
                );
            });
        }
        drop(env);
        drop(env2);
        drop(env3);
    }

    // ── K8: two real source jobs committing CONCURRENTLY against one
    // qualified target serialize honestly (no lost/duplicated commits),
    // and the shared current readback stays coherent afterwards. ──
    #[test]
    fn k8_two_concurrent_source_commits_serialize_and_stay_coherent() {
        let data_a = tempfile::tempdir().unwrap();
        let data_b = tempfile::tempdir().unwrap();
        let db_key = [0xA4u8; 32];
        let wrapping = [0xB4u8; 32];
        let (db_a, rec_a) = fixture_db(data_a.path(), db_key);
        let (db_b, rec_b) = fixture_db(data_b.path(), db_key);
        let env = spawn_k1_tls_agent(&wrapping);
        let expect = k1_expectation(&env, &wrapping);

        let mk_cfg = |data: &tempfile::TempDir, db: PathBuf, rec: PathBuf| JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db,
            recordings_dir: rec,
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 1,
            staging_root: None,
            source_expectation: Some(expect.clone()),
            transport_loopback_test: false,
        };
        let lease_a = medical_db::ownership::try_acquire_shared(data_a.path()).expect("lease A");
        let lease_b = medical_db::ownership::try_acquire_shared(data_b.path()).expect("lease B");

        let url = env.https_url.clone();
        let append = env.append.clone();
        let ca = env.ca_pem_path.clone();
        let cfg_a = mk_cfg(&data_a, db_a, rec_a);
        let cfg_b = mk_cfg(&data_b, db_b, rec_b);
        let (tx, rx) = std::sync::mpsc::channel::<(usize, JobAttemptOutcome)>();
        let mut handles = Vec::new();
        for (i, (cfg, lease)) in [(cfg_a, lease_a), (cfg_b, lease_b)].into_iter().enumerate() {
            let tx = tx.clone();
            handles.push(std::thread::spawn(move || {
                let out = run_backup_job(&cfg, db_key, wrapping, &lease);
                let _ = tx.send((i, out.outcome()));
            }));
        }
        drop(tx);
        let mut results = Vec::new();
        for _ in 0..2 {
            results.push(rx.recv().expect("both jobs report"));
        }
        for h in handles {
            h.join().expect("job thread");
        }
        for (i, outcome) in &results {
            assert!(
                *outcome == JobAttemptOutcome::AwaitingVerification
                    || *outcome == JobAttemptOutcome::Failed,
                "source {i}: concurrency must be honest (queued or failed), got {outcome:?}"
            );
        }

        // Unverified concurrent uploads must never read back as a
        // green CURRENT — the anchor chain only advances through the
        // INDEPENDENT verifier, so the honest outcomes asserted above
        // (queued or failed) leave the current readback non-Current
        // here.
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let e2 = expect.clone();
            let read = rt.block_on(async move {
                let client = crate::client::RemoteRetentionClient::production_with_trust_root(
                    &url,
                    &append,
                    crate::client::ClientRole::Append,
                    &ca,
                )
                .unwrap();
                crate::source_remote::read_current(&client, &e2).await
            });
            // Nothing is verified yet: honest NoAnchor (or Unavailable on
            // transport fault) — never a green current.
            assert!(
                !matches!(read, crate::source_remote::CurrentRead::Current(_)),
                "unverified concurrent uploads never read back as current: {read:?}"
            );
        }
        drop(env);
    }

    // ── P1 #7, P1 #8, P1 #9 regression tests ──────────────────────────

    #[test]
    fn p1_7_os_job_lock_surfaces_io_errors_and_only_skips_on_contention() {
        let data = tempfile::tempdir().unwrap();
        let (db_path, recordings) = fixture_db(data.path(), [0x55u8; 32]);
        // Make `backup.lock` a directory so opening it for write fails with
        // an I/O error (EISDIR / PermissionDenied) — NOT lock contention.
        std::fs::create_dir(data.path().join(LOCK_FILE)).unwrap();

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, [0x55u8; 32], [0x66u8; 32], &lease);
        assert!(
            !outcome.skipped,
            "lock I/O error must NOT be misclassified as skipped"
        );
        assert_eq!(outcome.outcome(), JobAttemptOutcome::Failed);
        assert!(
            outcome
                .status
                .failure
                .as_deref()
                .is_some_and(|m| m.contains("job lock failed")),
            "expected explicit job lock error, got: {:?}",
            outcome.status.failure
        );
    }

    #[test]
    fn p1_8_agent_current_older_prunes_excess_local_copies_while_protecting_anchor_and_newest_pending()
     {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xC1u8; 32];
        let wrapping = [0xC2u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let env = spawn_k1_tls_agent(&wrapping);
        let expect = k1_expectation(&env, &wrapping);
        let mk_cfg = |keep: usize| JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: keep,
            staging_root: None,
            source_expectation: Some(expect.clone()),
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let backups_dir = data.path().join("backups");

        // Run 1 → promoted as confirmed remote anchor (snap1).
        let out1 = run_backup_job(&mk_cfg(1), db_key, wrapping, &lease);
        assert_eq!(out1.outcome(), JobAttemptOutcome::AwaitingVerification);
        let snap1 = out1.status.snapshot_id.clone().unwrap();
        let v1 = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(v1.status, crate::verifier::RunStatus::Completed);

        // Run 2 (keep_local=1) → snap2 pending while snap1 is anchor.
        // Both snap1 (anchor) and snap2 (newest pending) must survive.
        let out2 = run_backup_job(&mk_cfg(1), db_key, wrapping, &lease);
        assert_eq!(out2.outcome(), JobAttemptOutcome::AwaitingVerification);
        let snap2 = out2.status.snapshot_id.clone().unwrap();
        assert!(backups_dir.join(&snap1).is_dir(), "anchor survives");
        assert!(backups_dir.join(&snap2).is_dir(), "newest pending survives");

        // Run 3 (keep_local=1) → snap3 pending while snap1 is STILL anchor.
        // Old unverified snap2 MUST be pruned; snap1 (confirmed anchor) and
        // snap3 (newest pending) MUST both survive.
        let out3 = run_backup_job(&mk_cfg(1), db_key, wrapping, &lease);
        assert_eq!(out3.outcome(), JobAttemptOutcome::AwaitingVerification);
        let snap3 = out3.status.snapshot_id.clone().unwrap();
        assert!(
            backups_dir.join(&snap1).is_dir(),
            "confirmed remote anchor local copy must remain protected"
        );
        assert!(
            backups_dir.join(&snap3).is_dir(),
            "newest pending candidate must remain protected"
        );
        assert!(
            !backups_dir.join(&snap2).exists(),
            "stale intermediate pending local snapshot must be pruned past keep_local"
        );

        // Promote newest candidate, then Run 4 (keep_local=1):
        // snap3 becomes the confirmed anchor, snap4 is newest pending, and
        // superseded snap1 is now pruned locally.
        let v2 = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(v2.status, crate::verifier::RunStatus::Completed);
        let out4 = run_backup_job(&mk_cfg(1), db_key, wrapping, &lease);
        assert_eq!(out4.outcome(), JobAttemptOutcome::AwaitingVerification);
        let snap4 = out4.status.snapshot_id.clone().unwrap();
        assert!(
            backups_dir.join(&snap3).is_dir(),
            "newly confirmed remote anchor survives"
        );
        assert!(backups_dir.join(&snap4).is_dir(), "newest pending survives");
        assert!(
            !backups_dir.join(&snap1).exists(),
            "superseded older anchor is pruned locally once a newer anchor is confirmed"
        );

        drop(lease);
        drop(env);
    }

    #[test]
    fn p1_9_agent_verified_anchor_preserves_anchor_coverage_not_new_unverified_coverage() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xD1u8; 32];
        let wrapping = [0xD2u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let env = spawn_k1_tls_agent(&wrapping);
        let expect = k1_expectation(&env, &wrapping);
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 2,
            staging_root: None,
            source_expectation: Some(expect),
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");

        // Run 1 with 1 recording → promoted as verified anchor (captured = 1).
        let out1 = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert_eq!(out1.outcome(), JobAttemptOutcome::AwaitingVerification);
        let snap1 = out1.status.snapshot_id.clone().unwrap();
        assert_eq!(out1.status.coverage.as_ref().unwrap().captured, 1);
        let v1 = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(v1.status, crate::verifier::RunStatus::Completed);

        // Add a second recording BEFORE Run 2.
        {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            RecordingsRepo::insert(
                &conn,
                &Recording::new("b.enc".to_string(), recordings.join("b.enc")),
            )
            .unwrap();
        }
        let wav_key = file_crypto::derive_file_key(&db_key);
        std::fs::write(
            recordings.join("b.enc"),
            file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF audio 2").unwrap(),
        )
        .unwrap();

        // Run 2: newly built unverified snapshot has captured == 2, while
        // the confirmed remote anchor (snap1) was verified for captured == 1.
        let out2 = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert_eq!(out2.outcome(), JobAttemptOutcome::AwaitingVerification);
        assert_eq!(
            out2.status.coverage.as_ref().unwrap().captured,
            2,
            "new unverified snapshot's own coverage has 2 captured recordings"
        );
        let vp = out2
            .status
            .verified_recovery_point
            .as_ref()
            .expect("confirmed older anchor reported");
        assert_eq!(vp.snapshot_id, snap1);
        assert_eq!(
            vp.coverage.captured, 1,
            "verified anchor must preserve its own verified coverage (1), NOT the new unverified snapshot's coverage (2)"
        );
        assert_eq!(vp.coverage.required, 1);

        drop(lease);
        drop(env);
    }

    #[test]
    fn run_backup_job_with_progress_streams_ordered_events_matching_outcome() {
        let data = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let db_key = [0x61u8; 32];
        let wrapping = [0x62u8; 32];
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        drop(medical_db::Database::open(&db_path, Some(db_key)).unwrap());
        let lease = medical_db::ownership::try_acquire_exclusive(
            data.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .unwrap();

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Folder {
                path: dest.path().to_path_buf(),
            }),
            keep_local: 5,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let mut streamed: Vec<(JobPhase, JobEventKind, String)> = Vec::new();
        let outcome = run_backup_job_with_progress(&cfg, db_key, wrapping, &lease, |ev| {
            streamed.push((ev.phase, ev.kind, ev.line.clone()));
        });
        assert_eq!(outcome.outcome(), JobAttemptOutcome::Verified);
        assert!(!streamed.is_empty());
        let collected: Vec<(JobPhase, JobEventKind, String)> = outcome
            .events
            .iter()
            .map(|e| (e.phase, e.kind, e.line.clone()))
            .collect();
        assert_eq!(streamed, collected);

        // Phases must progress monotonically Preparing -> Copying -> Verifying,
        // with an explicit Copying start event BEFORE transfer completion and
        // every subsequent target-drill check staying in Verifying (never
        // reverting to Preparing).
        let copy_start_idx = streamed
            .iter()
            .position(|(p, k, l)| {
                *p == JobPhase::Copying && *k == JobEventKind::Step && l.contains("copying")
            })
            .expect("explicit copying phase-start event before transfer");
        let copy_ok_idx = streamed
            .iter()
            .position(|(p, k, l)| {
                *p == JobPhase::Copying && *k == JobEventKind::Ok && l.contains("pushed to")
            })
            .expect("copying completion event");
        assert!(copy_start_idx < copy_ok_idx);

        let verify_start_idx = streamed
            .iter()
            .position(|(p, k, _)| *p == JobPhase::Verifying && *k == JobEventKind::Step)
            .expect("explicit verifying phase-start event");
        assert!(copy_ok_idx < verify_start_idx);
        assert!(
            streamed[verify_start_idx..]
                .iter()
                .all(|(p, _, _)| *p == JobPhase::Verifying),
            "all post-transfer drill checks and anchor events must stay in Verifying: {streamed:?}"
        );
    }

    #[test]
    fn p1_4_library_scoped_remote_backup_builds_commits_and_promotes_library_anchor() {
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xE1u8; 32];
        let wrapping = [0xE2u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let env = spawn_k1_tls_agent(&wrapping);
        let mut expect = k1_expectation(&env, &wrapping);
        expect.scope = crate::coverage::SCOPE_LIBRARY.to_string();

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.https_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 2,
            staging_root: None,
            source_expectation: Some(expect),
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");

        let out1 = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert_eq!(
            out1.outcome(),
            JobAttemptOutcome::AwaitingVerification,
            "events: {:?}",
            out1.events
        );
        assert_eq!(
            out1.status.coverage.as_ref().map(|c| c.scope.as_str()),
            Some(crate::coverage::SCOPE_LIBRARY)
        );
        assert_eq!(
            out1.status.coverage_qualification.as_deref(),
            Some(crate::coverage::SCOPE_LIBRARY)
        );
        let snap1 = out1.status.snapshot_id.clone().unwrap();

        // Independent verifier promotes the LIBRARY anchor.
        let v1 = k1_run_independent_verifier(&env, &wrapping);
        assert_eq!(v1.status, crate::verifier::RunStatus::Completed, "{v1:?}");
        assert_eq!(v1.results[0].scope, crate::coverage::SCOPE_LIBRARY);
        assert_eq!(v1.results[0].snapshot_id, snap1);

        // Run 2 (with older LIBRARY anchor already promoted) must observe the
        // older LIBRARY anchor AND return success() == false (P1-5) while
        // awaitingVerification!
        let out2 = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert_eq!(out2.outcome(), JobAttemptOutcome::AwaitingVerification);
        assert!(
            out2.status
                .verified_recovery_point
                .as_ref()
                .is_some_and(|vp| vp.snapshot_id == snap1
                    && vp.scope == crate::coverage::SCOPE_LIBRARY
                    && vp.retention_qualified),
            "older verified LIBRARY anchor must be reported: {:?}",
            out2.status.verified_recovery_point
        );
        assert!(
            !out2.success(),
            "P1-5: JobOutcome::success() must be false for AwaitingVerification even with an older anchor"
        );

        drop(lease);
        drop(env);
    }

    #[test]
    fn p2_9_explicit_out_dir_and_cross_volume_copy_fallback_work() {
        let data = tempfile::tempdir().unwrap();
        let custom_out = tempfile::tempdir().unwrap();
        let db_key = [0xE3u8; 32];
        let wrapping = [0xE4u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);
        let lease = medical_db::ownership::try_acquire_exclusive(
            data.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .unwrap();

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: None,
            keep_local: 2,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let out =
            run_backup_job_with_out_dir(&cfg, Some(custom_out.path()), db_key, wrapping, &lease);
        assert!(out.success(), "events: {:?}", out.events);
        let snap_id = out.status.snapshot_id.clone().unwrap();
        assert!(
            custom_out.path().join(&snap_id).is_dir(),
            "snapshot must be committed to explicit --out dir"
        );
        assert!(
            !data.path().join("backups").join(&snap_id).exists(),
            "default data_dir/backups must not receive snapshot when explicit --out is passed"
        );

        // Exercise the cross-volume copy-to-temp + atomic rename fallback directly.
        let src_stage = tempfile::tempdir().unwrap();
        let staged_snap = src_stage.path().join("snap-20260909T120000Z-xdev");
        std::fs::create_dir_all(staged_snap.join("payload")).unwrap();
        std::fs::write(staged_snap.join("receipt.json"), b"{\"ok\":true}").unwrap();
        std::fs::write(staged_snap.join("payload/blob1"), b"encrypted-bytes").unwrap();

        let dest_root = tempfile::tempdir().unwrap();
        let committed = copy_dir_to_temp_and_rename(
            &staged_snap,
            dest_root.path(),
            "snap-20260909T120000Z-xdev",
        )
        .expect("cross-volume fallback must copy and atomically publish");
        assert_eq!(
            committed,
            dest_root.path().join("snap-20260909T120000Z-xdev")
        );
        assert_eq!(
            std::fs::read(committed.join("payload/blob1")).unwrap(),
            b"encrypted-bytes"
        );
        assert!(
            !staged_snap.exists(),
            "source staged dir cleaned up after copy"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dest_root.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-commit-"))
            .collect();
        assert!(leftovers.is_empty(), "no .tmp-commit-* leftovers");
    }

    #[test]
    fn backup_job_uses_private_drill_scratch_under_data_dir_and_sweeps_stale_leftovers() {
        let data = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let db_key = [0x81u8; 32];
        let wrapping = [0x82u8; 32];
        let (db_path, recordings) = fixture_db(data.path(), db_key);

        // Pre-seed a crash-abandoned drill scratch dir inside data_dir/.drill-scratch.
        let scratch_root = data.path().join(drill::DRILL_SCRATCH_DIR_NAME);
        medical_security::secure_fs::ensure_private_dir(&scratch_root).unwrap();
        let stale_leftover = scratch_root.join("ferriscribe-drill-crashed-prior-run");
        std::fs::create_dir_all(&stale_leftover).unwrap();
        let stale_db = stale_leftover.join("medical.db");
        std::fs::write(&stale_db, b"stale-phi-placeholder").unwrap();
        let old_times = std::fs::FileTimes::new()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600));
        std::fs::set_times(&stale_db, old_times).unwrap();
        std::fs::set_times(&stale_leftover, old_times).unwrap();

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: Some(BackupTarget::Folder {
                path: store.path().to_path_buf(),
            }),
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(outcome.success(), "events: {:?}", outcome.events);

        // `.drill-scratch` exists under data_dir with 0700 perms, stale leftover
        // was swept, and no per-run drill/staging dirs remain.
        assert!(
            scratch_root.is_dir(),
            ".drill-scratch must exist under data_dir"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&scratch_root)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, ".drill-scratch must be owner-only 0700");
        }
        assert!(
            !stale_leftover.exists(),
            "stale drill scratch leftover inside data_dir/.drill-scratch must be swept"
        );
        let leftover_subdirs: Vec<_> = std::fs::read_dir(&scratch_root)
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with("ferriscribe-drill-") || n.starts_with("ferriscribe-job-staging-")
            })
            .collect();
        assert!(
            leftover_subdirs.is_empty(),
            "completed job must leave no drill/staging subdirs in .drill-scratch: {leftover_subdirs:?}"
        );

        let snap_id = outcome.status.snapshot_id.as_deref().unwrap();
        let temp_prefix = format!("ferriscribe-drill-{snap_id}-");
        let temp_leaks: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&temp_prefix))
            .collect();
        assert!(
            temp_leaks.is_empty(),
            "backup job must never stage restore drills in std::env::temp_dir(): {temp_leaks:?}"
        );
    }
}
