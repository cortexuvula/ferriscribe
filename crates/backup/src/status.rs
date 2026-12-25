//! Machine-readable run status (`backup-status.json` in the app data
//! dir), written by every scheduled/manual backup job and read by the
//! app's Settings → Backup pane to surface last-run recency and drill
//! health. Counts, ids, timestamps only — never PHI.

use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::BackupResult;

/// Filename of the status file inside the app data dir.
pub const STATUS_FILE: &str = "backup-status.json";
/// A run older than this (or absent) shows as stale/red in the UI.
pub const STALE_AFTER: chrono::Duration = chrono::Duration::hours(48);

/// The LAST VERIFIED RECOVERY POINT — deliberately separate from the
/// per-run attempt facts above: a failed attempt RETAINS these facts
/// without falsely claiming the failed attempt passed (Stage04 B1b2).
/// Fields serialize snake_case on disk, consistent with the rest of the
/// status. Never contains PHI or key material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedRecoveryPoint {
    pub snapshot_id: String,
    pub verified_at: DateTime<Utc>,
    /// "DEVICE" | "LIBRARY" (qualified scopes only — DB_ONLY/legacy never
    /// anchor and can never appear here).
    pub scope: String,
    /// The exact public aggregate coverage verified for this point.
    pub coverage: crate::coverage::CoverageSummary,
    /// Envelope digest binding the anchor to the exact stored bytes.
    pub envelope_sha256: String,
    pub anchor_generation: u64,
    /// "local" | "folder".
    pub destination_kind: String,
    /// Opaque recovery-root identity the anchor lives under.
    pub root_id: String,
    /// True only when the anchor state authenticated AND the exact stored
    /// envelope matched at verification time.
    pub retention_qualified: bool,
    /// Stage07 B2b2: remote anchors carry the target's monotonic commit
    /// sequence and drill evidence digest; optional so existing
    /// local/folder points stay wire-compatible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_sha256: Option<String>,
}

/// Stage07 B2b2: durable PENDING remote candidate facts — recorded when
/// a qualified upload was ACCEPTED by the target
/// (`TRANSPORT_COMMITTED_UNQUALIFIED`) and independent verification has
/// not yet been observed. Backwards-readable: absent on every legacy
/// status (absent = unqualified, never synthesized healthy). Nonsecret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCandidateFacts {
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub verifier_epoch: u64,
    pub scope: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
}

/// Result of one backup job run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupRunStatus {
    pub last_run_at: DateTime<Utc>,
    /// Snapshot id when one was built (`None` on pre-build failure).
    pub snapshot_id: Option<String>,
    /// The restore drill verdict for this run.
    pub drill_passed: bool,
    /// Target URL the snapshot was pushed to (`None` = local-only).
    pub pushed_to: Option<String>,
    /// First failure line when anything failed (PHI-free).
    pub failure: Option<String>,
    /// True when the run failed specifically because the destination
    /// folder (USB/network drive) was not attached. `#[serde(default)]`
    /// keeps older status files (pre-folder era) readable.
    #[serde(default)]
    pub destination_missing: bool,
    /// v4 (Stage03 B1b1): the run's public aggregate coverage summary.
    /// `None` on legacy/absent status — a raw `drill_passed` boolean
    /// alone is NEVER sufficient for a protected badge (the frontend's
    /// protected predicate requires a qualifying coverage scope).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<crate::coverage::CoverageSummary>,
    /// v4: qualification label ("DEVICE"/"LIBRARY" qualified,
    /// "DB_ONLY_LIMITED", "LEGACY_UNQUALIFIED", "UNQUALIFIED(<scope>)").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_qualification: Option<String>,
    /// Stage04 B1b2: the LAST VERIFIED RECOVERY POINT (durable anchor
    /// facts). Absent (`None`) on legacy statuses and until the first
    /// qualified promotion — absence is UNQUALIFIED, never success.
    /// A failed attempt carries the PREVIOUS point forward untouched;
    /// a Busy/missing-drive run never refreshes `verified_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_recovery_point: Option<VerifiedRecoveryPoint>,
    /// Stage07 B2b2: the LAST ATTEMPT's structured outcome —
    /// "verified" | "awaitingVerification" | "failed" | "skipped".
    /// Distinct from the verified point: an `awaitingVerification`
    /// attempt is a QUEUED upload, never backup-verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_outcome: Option<String>,
    /// Stage07 B2b2: durable PENDING remote candidate facts (agent
    /// target). Carried forward untouched by later failed/awaiting
    /// runs until promotion or supersession is observed by an actual
    /// source job or a status readback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_candidate: Option<RemoteCandidateFacts>,
}

impl BackupRunStatus {
    /// True when this run is older than [`STALE_AFTER`] — the pane's red
    /// condition (drill_passed == false is the other one).
    pub fn is_stale(&self) -> bool {
        Utc::now() - self.last_run_at > STALE_AFTER
    }
}

/// Write the status file into `data_dir` atomically and durably (`0600` temp
/// file + `sync_file` + `renameat` + parent dir sync + RAII error unlink via
/// `medical_security::secure_fs::atomic_write_private`) so a crash mid-write
/// never truncates or corrupts the previous status and errors never leak `.tmp`
/// files.
pub fn write_status(data_dir: &Path, status: &BackupRunStatus) -> BackupResult<()> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(STATUS_FILE);
    let bytes = serde_json::to_vec_pretty(status)?;
    medical_security::secure_fs::atomic_write_private(&path, &bytes)?;
    Ok(())
}

/// Read the status file; `None` when absent or unreadable (treated as
/// "never ran" by callers).
pub fn read_status(data_dir: &Path) -> Option<BackupRunStatus> {
    std::fs::read(data_dir.join(STATUS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_roundtrip_and_staleness() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_status(dir.path()).is_none(), "absent → None");

        let fresh = BackupRunStatus {
            last_run_at: Utc::now(),
            snapshot_id: Some("snap-x".into()),
            drill_passed: true,
            pushed_to: Some("http://t".into()),
            failure: None,
            destination_missing: false,
            coverage: None,
            coverage_qualification: None,
            verified_recovery_point: None,
            last_attempt_outcome: None,
            remote_candidate: None,
        };
        write_status(dir.path(), &fresh).unwrap();
        let back = read_status(dir.path()).unwrap();
        assert_eq!(back.snapshot_id.as_deref(), Some("snap-x"));
        assert!(back.drill_passed);
        assert!(!back.is_stale(), "just ran — not stale");

        let old = BackupRunStatus {
            last_run_at: Utc::now() - chrono::Duration::hours(49),
            snapshot_id: None,
            drill_passed: false,
            pushed_to: None,
            failure: Some("verification failed: HMAC mismatch".into()),
            destination_missing: true,
            coverage: None,
            coverage_qualification: None,
            verified_recovery_point: None,
            last_attempt_outcome: Some("failed".into()),
            remote_candidate: None,
        };
        write_status(dir.path(), &old).unwrap();
        let back = read_status(dir.path()).unwrap();
        assert!(back.is_stale(), "49h old → stale");
        assert!(!back.drill_passed);
        assert!(back.destination_missing, "roundtrips the flag");
    }

    #[test]
    fn old_status_file_without_destination_missing_still_parses() {
        let dir = tempfile::tempdir().unwrap();
        let json = format!(
            "{{\"last_run_at\":\"{}\",\"snapshot_id\":null,\"drill_passed\":false,\
             \"pushed_to\":null,\"failure\":\"boom\"}}",
            Utc::now().to_rfc3339()
        );
        std::fs::write(dir.path().join(STATUS_FILE), json).unwrap();
        let back = read_status(dir.path()).expect("old format parses");
        assert!(!back.destination_missing, "missing field defaults false");
    }

    #[test]
    fn write_status_cleans_up_temp_on_rename_error_and_sets_private_mode() {
        let dir = tempfile::tempdir().unwrap();
        let status = BackupRunStatus {
            last_run_at: Utc::now(),
            snapshot_id: Some("snap-y".into()),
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
        write_status(dir.path(), &status).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(STATUS_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "backup-status.json must be private (0600)");
        }

        // Obstruct target with a directory so replacement fails; no .tmp-* may leak.
        let blocked = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(blocked.path().join(STATUS_FILE)).unwrap();
        assert!(write_status(blocked.path(), &status).is_err());
        let temps: Vec<_> = std::fs::read_dir(blocked.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(
            temps.is_empty(),
            "failed write_status must not leak temp files: {temps:?}"
        );
    }
}
