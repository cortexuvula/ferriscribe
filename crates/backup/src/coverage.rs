//! Snapshot v4 coverage contract (Stage03 B1b1, DB-safety plan 2026-11-05).
//!
//! The DTO names, wire strings, disposition set and accounting identities
//! here are FIXED by stage03-brief.md / selected-backup-contract.md — no
//! competing speculative signatures. The encrypted manifest v4 carries a
//! [`SnapshotCoverage`] (captured-DB identity, one entry per recording row,
//! enumerated pending reservations); the PUBLIC receipt carries ONLY the
//! aggregate [`CoverageSummary`] (scope + counts, no row ids, no paths, no
//! origin, no generation, no secrets).
//!
//! ## Dispositions (disjoint; `recording_count` equals their sum)
//!
//! | Disposition        | Meaning |
//! |--------------------|---------|
//! | `CAPTURED`         | private copy staged and fully AEAD-authenticated in THIS snapshot |
//! | `REMOTE_EXCLUDED`  | evidence-backed intentional remote-deferred placement |
//! | `PENDING_EXCLUDED` | required-here binding still pending finalization |
//! | `MISSING_REQUIRED` | required local audio whose file is absent |
//! | `UNKNOWN`          | legacy row without state evidence (absent legacy stays UNKNOWN, never NONE/remote) |
//! | `AUDIO_FREE`       | explicit-none obligation |
//!
//! Accounting identity (checked at construction and at verification):
//! `required = captured + excluded_remote + pending + missing_required`.
//!
//! ## Qualification
//!
//! - `DEVICE` qualifies only with `missing_required == 0 && unknown == 0`,
//!   all included bytes authenticated, remote/pending exclusions
//!   evidence-backed and explicitly counted.
//! - `LIBRARY` additionally requires `excluded_remote == pending ==
//!   pending_reservations == 0` for this DB boundary.
//! - `DB_ONLY` is LIMITED and never promotes protection/anchor.

use serde::{Deserialize, Serialize};

/// Wire string for the Device scope.
pub const SCOPE_DEVICE: &str = "DEVICE";
/// Wire string for the Library scope.
pub const SCOPE_LIBRARY: &str = "LIBRARY";
/// Wire string for the DB-only (limited) scope.
pub const SCOPE_DB_ONLY: &str = "DB_ONLY";

/// The qualified backup scope of a v4 snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupScope {
    /// This captured device database's finalized data and required local
    /// audio; positively remote-deferred audio and enumerated pending
    /// work excluded and counted. Never claims every peer's library.
    Device,
    /// Every required artifact referenced by this captured DB
    /// obtained/verified — no remote exclusions/unknown/pending for this
    /// boundary.
    Library,
    /// Database only — LIMITED, never anchor-promoting.
    DbOnly,
}

impl BackupScope {
    pub fn as_wire(self) -> &'static str {
        match self {
            BackupScope::Device => SCOPE_DEVICE,
            BackupScope::Library => SCOPE_LIBRARY,
            BackupScope::DbOnly => SCOPE_DB_ONLY,
        }
    }

    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            SCOPE_DEVICE => Some(BackupScope::Device),
            SCOPE_LIBRARY => Some(BackupScope::Library),
            SCOPE_DB_ONLY => Some(BackupScope::DbOnly),
            _ => None,
        }
    }
}

/// Per-row capture disposition (wire strings fixed by the brief).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDisposition {
    Captured,
    RemoteExcluded,
    PendingExcluded,
    MissingRequired,
    Unknown,
    AudioFree,
}

impl RowDisposition {
    pub fn as_wire(self) -> &'static str {
        match self {
            RowDisposition::Captured => "CAPTURED",
            RowDisposition::RemoteExcluded => "REMOTE_EXCLUDED",
            RowDisposition::PendingExcluded => "PENDING_EXCLUDED",
            RowDisposition::MissingRequired => "MISSING_REQUIRED",
            RowDisposition::Unknown => "UNKNOWN",
            RowDisposition::AudioFree => "AUDIO_FREE",
        }
    }

    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "CAPTURED" => Some(RowDisposition::Captured),
            "REMOTE_EXCLUDED" => Some(RowDisposition::RemoteExcluded),
            "PENDING_EXCLUDED" => Some(RowDisposition::PendingExcluded),
            "MISSING_REQUIRED" => Some(RowDisposition::MissingRequired),
            "UNKNOWN" => Some(RowDisposition::Unknown),
            "AUDIO_FREE" => Some(RowDisposition::AudioFree),
            _ => None,
        }
    }
}

/// PUBLIC aggregate coverage summary — the only coverage data allowed in
/// the plaintext receipt. Scope + counts, nothing else (no row IDs, no
/// paths, no origin, no generation, no secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageSummary {
    /// BackupScope wire string ("DEVICE" | "LIBRARY" | "DB_ONLY").
    pub scope: String,
    /// Rows requiring local audio: captured + excluded_remote + pending
    /// + missing_required (identity enforced by [`Self::validate`]).
    pub required: u64,
    pub captured: u64,
    pub excluded_remote: u64,
    pub pending: u64,
    pub missing_required: u64,
    /// Legacy rows without state evidence. Distinct from absent-audio
    /// knowledge; never folded into audio-free.
    pub unknown: u64,
    /// Explicit-none rows (no audio required by intent).
    pub audio_free: u64,
    /// Pending reservations WITHOUT a visible recording row — counted
    /// separately, never hidden as audio-free.
    pub pending_reservations: u64,
    /// Total recording rows covered (sum of all six dispositions).
    pub recording_count: u64,
}

impl CoverageSummary {
    /// Enforce the accounting identities. Returns a human-readable
    /// violation for the error path.
    pub fn validate(&self) -> Result<(), String> {
        let sum = self
            .captured
            .checked_add(self.excluded_remote)
            .and_then(|v| v.checked_add(self.pending))
            .and_then(|v| v.checked_add(self.missing_required))
            .and_then(|v| v.checked_add(self.unknown))
            .and_then(|v| v.checked_add(self.audio_free))
            .ok_or_else(|| "coverage counts overflow".to_string())?;
        if self.recording_count != sum {
            return Err(format!(
                "recording_count {} != sum of dispositions {}",
                self.recording_count, sum
            ));
        }
        if self.required
            != self
                .captured
                .checked_add(self.excluded_remote)
                .and_then(|v| v.checked_add(self.pending))
                .and_then(|v| v.checked_add(self.missing_required))
                .unwrap_or(u64::MAX)
        {
            return Err(format!(
                "required {} != captured + excluded_remote + pending + missing_required ({})",
                self.required,
                self.captured + self.excluded_remote + self.pending + self.missing_required
            ));
        }
        if BackupScope::from_wire(&self.scope).is_none() {
            return Err(format!("unknown scope wire value {:?}", self.scope));
        }
        Ok(())
    }

    /// DEVICE qualification: no missing required audio and no unknown
    /// legacy rows. Remote/pending exclusions stay explicitly counted.
    pub fn device_qualifies(&self) -> bool {
        self.scope == SCOPE_DEVICE && self.diagnostic().is_none()
    }

    /// LIBRARY qualification: DEVICE-class hygiene plus no remote
    /// exclusions, no pending work and no rowless reservations for this
    /// DB boundary (not knowledge of every global peer).
    pub fn library_qualifies(&self) -> bool {
        self.scope == SCOPE_LIBRARY && self.diagnostic().is_none()
    }

    /// True when this summary may promote protection at all (DEVICE or
    /// LIBRARY qualified). DB_ONLY is LIMITED and never promotes.
    pub fn qualifies(&self) -> bool {
        self.device_qualifies() || self.library_qualifies()
    }

    /// Missing obligations for the declared scope, not legacy raw status data.
    /// DB_ONLY is honestly limited rather than a failed DEVICE capture.
    pub fn diagnostic(&self) -> Option<medical_db::diagnostics::DiagnosticRecord> {
        let mut count = self.missing_required.saturating_add(self.unknown);
        match self.scope.as_str() {
            SCOPE_DB_ONLY => return None,
            SCOPE_DEVICE => {}
            SCOPE_LIBRARY => {
                count = count
                    .saturating_add(self.excluded_remote)
                    .saturating_add(self.pending)
                    .saturating_add(self.pending_reservations);
            }
            _ => count = count.max(1),
        }
        (count > 0).then(|| {
            medical_db::diagnostics::DiagnosticRecord::new(
                medical_db::diagnostics::DiagnosticCategory::IncompleteBackup,
                count,
            )
        })
    }
}

/// Canonical CoverageSummary byte encoding for FBTAG2, in the FIXED
/// declared struct field order:
///
/// ```text
/// put(scope)                                  — u64-LE length + bytes
/// u64-LE required, captured, excluded_remote, pending,
///        missing_required, unknown, audio_free,
///        pending_reservations, recording_count
/// ```
///
/// Length-prefixed text + fixed-width integers: unambiguous, no
/// delimiter forgery. Any field-order or content change to the summary
/// changes these bytes and therefore fails the v4 tag.
pub fn canonical_summary_bytes(summary: &CoverageSummary) -> Vec<u8> {
    fn put(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    fn put_u64(buf: &mut Vec<u8>, v: u64) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    let mut buf = Vec::new();
    put(&mut buf, summary.scope.as_bytes());
    put_u64(&mut buf, summary.required);
    put_u64(&mut buf, summary.captured);
    put_u64(&mut buf, summary.excluded_remote);
    put_u64(&mut buf, summary.pending);
    put_u64(&mut buf, summary.missing_required);
    put_u64(&mut buf, summary.unknown);
    put_u64(&mut buf, summary.audio_free);
    put_u64(&mut buf, summary.pending_reservations);
    put_u64(&mut buf, summary.recording_count);
    buf
}

/// One recording row's audio coverage entry. Lives ONLY inside the
/// encrypted manifest (PHI-sensitive: source paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioCoverageEntry {
    /// Recording UUID.
    pub recording_uuid: String,
    /// Binding generation when state evidence exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// Evidence category wire string when state evidence exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_category: Option<String>,
    /// RowDisposition wire string.
    pub disposition: String,
    /// Opaque restored payload path inside the snapshot tree, e.g.
    /// `recordings/<recording-uuid>.enc` (present iff captured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_path: Option<String>,
    /// Original binding path relative to the canonical recordings root
    /// (present iff captured; PHI, never in the public receipt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_rel_path: Option<String>,
    /// Ciphertext SHA-256 (present iff captured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_sha256: Option<String>,
    /// Ciphertext length in bytes (present iff captured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_len: Option<u64>,
}

/// A pending reservation without a visible recording row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReservationEntry {
    pub generation: String,
    pub recording_uuid: String,
}

/// Captured-DB identity plus the full per-row coverage map. v4 encrypted
/// manifest MUST carry one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotCoverage {
    /// SHA-256 of the exact captured DB copy payload (identity between
    /// coverage and the `medical.db` manifest entry).
    pub db_sha256: String,
    /// Length of the captured DB copy in bytes.
    pub db_len: u64,
    /// BackupScope wire string.
    pub scope: String,
    pub entries: Vec<AudioCoverageEntry>,
    #[serde(default)]
    pub pending_reservations: Vec<PendingReservationEntry>,
    pub summary: CoverageSummary,
}

impl SnapshotCoverage {
    /// Recompute the summary aggregates from the entries and compare
    /// with the stored summary — verification refuses to trust a
    /// self-reported summary alone.
    pub fn recomputed_summary(&self) -> Result<CoverageSummary, String> {
        let mut s = CoverageSummary {
            scope: self.scope.clone(),
            required: 0,
            captured: 0,
            excluded_remote: 0,
            pending: 0,
            missing_required: 0,
            unknown: 0,
            audio_free: 0,
            pending_reservations: self.pending_reservations.len() as u64,
            recording_count: 0,
        };
        for entry in &self.entries {
            let d = RowDisposition::from_wire(&entry.disposition)
                .ok_or_else(|| format!("unknown disposition {:?}", entry.disposition))?;
            match d {
                RowDisposition::Captured => s.captured += 1,
                RowDisposition::RemoteExcluded => s.excluded_remote += 1,
                RowDisposition::PendingExcluded => s.pending += 1,
                RowDisposition::MissingRequired => s.missing_required += 1,
                RowDisposition::Unknown => s.unknown += 1,
                RowDisposition::AudioFree => s.audio_free += 1,
            }
            s.recording_count += 1;
        }
        s.required = s
            .captured
            .checked_add(s.excluded_remote)
            .and_then(|v| v.checked_add(s.pending))
            .and_then(|v| v.checked_add(s.missing_required))
            .ok_or_else(|| "coverage counts overflow".to_string())?;
        Ok(s)
    }
}

/// Bytes available to the caller on the filesystem containing `path`.
/// On macOS, statvfs truncates free block counts to 32 bits on large
/// volumes (notably SMB shares); statfs exposes the full 64-bit count.
pub fn available_space(path: &std::path::Path) -> std::io::Result<u64> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: Darwin's statfs consists only of integers and arrays of
        // integers (including the filesystem ID), all valid when zeroed.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: the NUL-terminated path and exclusive output buffer both
        // live through the call. Only use the returned fields on success.
        if unsafe { libc::statfs(path.as_ptr(), &mut stat) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        available_bytes_from_statfs_fields(stat.f_bavail, u64::from(stat.f_bsize))
    }
    #[cfg(not(target_os = "macos"))]
    fs2::available_space(path)
}

#[cfg(any(target_os = "macos", test))]
fn available_bytes_from_statfs_fields(bavail: u64, bsize: u64) -> std::io::Result<u64> {
    bavail
        .checked_mul(bsize)
        .ok_or_else(|| std::io::Error::other("statfs available space overflow"))
}

/// Injectable capacity observation for deterministic synthetic tests.
/// Production uses the real filesystem. A probe failure is a
/// typed refusal, never a silent "assume infinite space".
pub trait CapacityProbe: Send + Sync {
    fn available_space(&self, root: &std::path::Path) -> std::io::Result<u64>;
}

/// Production probe backed by [`available_space`].
#[derive(Debug, Clone, Copy, Default)]
pub struct FsCapacityProbe;

impl CapacityProbe for FsCapacityProbe {
    fn available_space(&self, root: &std::path::Path) -> std::io::Result<u64> {
        available_space(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statfs_preserves_large_block_counts_and_rejects_overflow() {
        assert_eq!(
            available_bytes_from_statfs_fields(12_974_737_792, 1024).unwrap(),
            13_286_131_499_008
        );
        let err = available_bytes_from_statfs_fields(u64::MAX, 4096).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert!(err.to_string().contains("overflow"));
    }

    #[test]
    fn available_space_reports_free_bytes_and_path_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(available_space(dir.path()).unwrap() > 0);
        assert!(available_space(&dir.path().join("missing")).is_err());
        #[cfg(target_os = "macos")]
        assert_eq!(
            available_space(&dir.path().join("bad\0path"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    fn summary(scope: &str) -> CoverageSummary {
        CoverageSummary {
            scope: scope.into(),
            required: 2,
            captured: 2,
            excluded_remote: 0,
            pending: 0,
            missing_required: 0,
            unknown: 0,
            audio_free: 1,
            pending_reservations: 0,
            recording_count: 3,
        }
    }

    #[test]
    fn identities_hold_and_reject_violations() {
        assert!(summary(SCOPE_DEVICE).validate().is_ok());
        let mut bad = summary(SCOPE_DEVICE);
        bad.recording_count += 1;
        assert!(bad.validate().is_err(), "count != sum must fail");
        let mut bad2 = summary(SCOPE_DEVICE);
        bad2.required = 99;
        assert!(bad2.validate().is_err(), "required identity must fail");
        let bad3 = summary("device");
        assert!(bad3.validate().is_err(), "unknown scope wire must fail");
    }

    #[test]
    fn qualification_rules() {
        assert!(summary(SCOPE_DEVICE).device_qualifies());
        assert!(
            !summary(SCOPE_DB_ONLY).qualifies(),
            "DB_ONLY never promotes"
        );
        let mut miss = summary(SCOPE_DEVICE);
        miss.captured -= 1;
        miss.missing_required = 1;
        assert!(!miss.device_qualifies());
        let mut lib = summary(SCOPE_LIBRARY);
        assert!(lib.library_qualifies());
        lib.excluded_remote = 1;
        lib.captured -= 1;
        lib.required -= 1;
        assert!(!lib.library_qualifies());
    }

    #[test]
    fn canonical_bytes_are_stable_and_field_sensitive() {
        let s = summary(SCOPE_DEVICE);
        let a = canonical_summary_bytes(&s);
        let b = canonical_summary_bytes(&s);
        assert_eq!(a, b, "deterministic");
        let mut other = s.clone();
        other.captured += 1;
        assert_ne!(a, canonical_summary_bytes(&other));
        let mut other_scope = s.clone();
        other_scope.scope = SCOPE_LIBRARY.into();
        assert_ne!(a, canonical_summary_bytes(&other_scope));
    }
}
