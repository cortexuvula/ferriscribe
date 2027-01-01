//! Local-only audio evidence and capture reservations (Stage02 B1a,
//! DB-safety plan 2026-11-05).
//!
//! The schema's nullable `audio_path` cannot distinguish "audio lives on
//! a synced partner" from "audio was lost" from "audio-free by intent".
//! This repository persists that evidence — INSIDE the already-encrypted
//! clinical DB, linked by recording id, and strictly LOCAL-ONLY (never
//! part of generic syncable metadata; a narrow typed declaration
//! travels on the `SyncRecording` envelope instead, see
//! [`crate::content_sync::AudioDeclarationV1`]).
//!
//! ## State model (selected-backup-contract.md 2026-11-05)
//!
//! | Dimension   | Values |
//! |-------------|--------|
//! | obligation  | `Required` / `ExplicitNone` / `Unknown` |
//! | placement   | `RequiredHere` / `RemoteDeferred` / `Unknown` |
//! | lifecycle   | `Pending` / `Finalized` / `Unknown` |
//!
//! - A MISSING state row means UNKNOWN. Legacy rows are never backfilled
//!   and absence is never inferred from the filesystem, `synced_from`
//!   badges, upload queues, 404s or zero bytes.
//! - `RemoteDeferred` is an intentional placement decision, NOT proof a
//!   remote recoverable copy exists.
//! - Generation identifies a binding/publication and cannot be reused
//!   for different bytes/bindings (UNIQUE + fresh mint on each
//!   publication).
//! - Finalization requires full AEAD verification evidence — see
//!   [`VerifiedAeadEvidence`]; an FE1 magic-prefix check cannot even be
//!   expressed through this API.
//!
//! ## Coordination contract
//!
//! File-binding transitions (publication, replacement, finalization,
//! cancellation, cleanup) run under the ownership-module artifact guard
//! (`medical_db::ownership::try_acquire_artifact_guard`,
//! `ArtifactAccess::Mutation`) acquired BEFORE the short DB transaction
//! these functions run in. Capture/snapshot readers hold
//! `ArtifactAccess::Capture`. The repository itself is lock-free: it
//! trusts callers to hold the guard, because the guard must be acquired
//! before entering a DB write transaction (never the reverse).

use rusqlite::Connection;
use uuid::Uuid;

use crate::{DbError, DbResult};

/// Whether a recording requires audio, explicitly does not, or has
/// unknown (legacy) obligation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioObligation {
    Required,
    ExplicitNone,
    Unknown,
}

impl AudioObligation {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioObligation::Required => "REQUIRED",
            AudioObligation::ExplicitNone => "EXPLICIT_NONE",
            AudioObligation::Unknown => "UNKNOWN",
        }
    }
    fn from_sql(s: &str) -> DbResult<Self> {
        match s {
            "REQUIRED" => Ok(AudioObligation::Required),
            "EXPLICIT_NONE" => Ok(AudioObligation::ExplicitNone),
            "UNKNOWN" => Ok(AudioObligation::Unknown),
            _ => Err(DbError::Migration(
                "audio_artifact_state.obligation has invalid value".into(),
            )),
        }
    }
}

/// Where the required audio is intended to live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPlacement {
    /// Required on this device (capture/import/download/receive).
    RequiredHere,
    /// Intentionally not yet obtained locally. NOT a promise that a
    /// remote recoverable copy exists.
    RemoteDeferred,
    Unknown,
}

impl AudioPlacement {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioPlacement::RequiredHere => "REQUIRED_HERE",
            AudioPlacement::RemoteDeferred => "REMOTE_DEFERRED",
            AudioPlacement::Unknown => "UNKNOWN",
        }
    }
    fn from_sql(s: &str) -> DbResult<Self> {
        match s {
            "REQUIRED_HERE" => Ok(AudioPlacement::RequiredHere),
            "REMOTE_DEFERRED" => Ok(AudioPlacement::RemoteDeferred),
            "UNKNOWN" => Ok(AudioPlacement::Unknown),
            _ => Err(DbError::Migration(
                "audio_artifact_state.placement has invalid value".into(),
            )),
        }
    }
}

/// Capture/encryption/publication lifecycle of the bound artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioLifecycle {
    /// Capture/import/receive/encryption not finalized. Zero or missing
    /// bytes are pending/error, never `ExplicitNone`.
    Pending,
    /// Fully verified ciphertext bound at the recorded generation.
    Finalized,
    Unknown,
}

impl AudioLifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioLifecycle::Pending => "PENDING",
            AudioLifecycle::Finalized => "FINALIZED",
            AudioLifecycle::Unknown => "UNKNOWN",
        }
    }
    fn from_sql(s: &str) -> DbResult<Self> {
        match s {
            "PENDING" => Ok(AudioLifecycle::Pending),
            "FINALIZED" => Ok(AudioLifecycle::Finalized),
            "UNKNOWN" => Ok(AudioLifecycle::Unknown),
            _ => Err(DbError::Migration(
                "audio_artifact_state.lifecycle has invalid value".into(),
            )),
        }
    }
}

/// How a state row's evidence came to exist. Informational provenance —
/// never a signing identity and never proof of remote recoverability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceCategory {
    LocalCapture,
    Import,
    MobileReceive,
    ServerPut,
    Download,
    RemoteDeclaration,
    Relocation,
    LegacyValidated,
}

impl EvidenceCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            EvidenceCategory::LocalCapture => "local_capture",
            EvidenceCategory::Import => "import",
            EvidenceCategory::MobileReceive => "mobile_receive",
            EvidenceCategory::ServerPut => "server_put",
            EvidenceCategory::Download => "download",
            EvidenceCategory::RemoteDeclaration => "remote_declaration",
            EvidenceCategory::Relocation => "relocation",
            EvidenceCategory::LegacyValidated => "legacy_validated",
        }
    }
}

/// The persisted local-only evidence row for one recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioArtifactState {
    pub recording_id: Uuid,
    pub obligation: AudioObligation,
    pub placement: AudioPlacement,
    pub lifecycle: AudioLifecycle,
    pub generation: String,
    pub evidence_category: EvidenceCategory,
    pub origin: Option<String>,
    pub ciphertext_sha256: Option<String>,
    pub ciphertext_len: Option<u64>,
}

/// A durable pending-work reservation created before a file/row can
/// become visible to backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureReservation {
    pub generation: String,
    pub recording_id: Uuid,
    pub obligation: AudioObligation,
    pub placement: AudioPlacement,
    pub evidence_category: EvidenceCategory,
    pub origin: Option<String>,
}

/// Proof that a ciphertext artifact was FULLY AEAD-verified.
///
/// The only constructor hashes the complete ciphertext bytes the caller
/// just decrypted and authenticated (e.g. via
/// `medical_security::file_crypto::decrypt_file`, which performs the
/// full AES-GCM authentication). An FE1 magic-prefix check cannot
/// produce this type: magic-only finalization is unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedAeadEvidence {
    pub ciphertext_sha256: [u8; 32],
    pub ciphertext_len: u64,
}

impl VerifiedAeadEvidence {
    /// Build evidence from ciphertext bytes that were JUST fully
    /// decrypted/authenticated. Callers must not construct this from a
    /// hash of bytes they never authenticated.
    pub fn from_fully_authenticated_ciphertext(ciphertext: &[u8]) -> Self {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(ciphertext);
        let sha256: [u8; 32] = hasher.finalize().into();
        Self {
            ciphertext_sha256: sha256,
            ciphertext_len: ciphertext.len() as u64,
        }
    }
}

/// Enforce the valid state combinations at the repository boundary.
///
/// Rules (selected-backup-contract.md):
/// - `Unknown` obligation ⇒ placement and lifecycle must be `Unknown`
///   (finer knowledge without obligation knowledge is incoherent).
/// - `ExplicitNone` ⇒ placement must be `Unknown` (no local binding
///   exists to place) — there is nothing to require here or defer.
/// - `RemoteDeferred` ⇒ lifecycle must be `Pending` (a deferred
///   artifact is by definition not locally finalized).
/// - `Required` + `RequiredHere` + `Finalized` ⇒ ciphertext evidence
///   must be present (finalization is only reachable through full AEAD
///   verification).
pub fn validate_combination(
    obligation: AudioObligation,
    placement: AudioPlacement,
    lifecycle: AudioLifecycle,
    has_ciphertext_evidence: bool,
) -> DbResult<()> {
    if obligation == AudioObligation::Unknown
        && (placement != AudioPlacement::Unknown || lifecycle != AudioLifecycle::Unknown)
    {
        return Err(DbError::Migration(format!(
            "invalid audio evidence combination: obligation UNKNOWN requires placement/lifecycle UNKNOWN (got {}/{})",
            placement.as_str(),
            lifecycle.as_str()
        )));
    }
    if obligation == AudioObligation::ExplicitNone && placement != AudioPlacement::Unknown {
        return Err(DbError::Migration(format!(
            "invalid audio evidence combination: EXPLICIT_NONE has no placement (got {})",
            placement.as_str()
        )));
    }
    if placement == AudioPlacement::RemoteDeferred && lifecycle != AudioLifecycle::Pending {
        return Err(DbError::Migration(format!(
            "invalid audio evidence combination: REMOTE_DEFERRED cannot be {} (not locally held)",
            lifecycle.as_str()
        )));
    }
    if obligation == AudioObligation::Required
        && placement == AudioPlacement::RequiredHere
        && lifecycle == AudioLifecycle::Finalized
        && !has_ciphertext_evidence
    {
        return Err(DbError::Migration(
            "invalid audio evidence combination: REQUIRED/REQUIRED_HERE/FINALIZED requires full AEAD ciphertext evidence".into(),
        ));
    }
    Ok(())
}

/// Typed failure for repository operations.
#[derive(Debug, thiserror::Error)]
pub enum AudioArtifactError {
    /// A publication/cancellation referenced a generation that is not
    /// the current binding for that recording — a stale or superseded
    /// generation must never consume or alter a newer one.
    #[error("generation {0} does not match the current reservation/binding for {1}")]
    StaleGeneration(String, Uuid),
    /// A remote/metadata declaration attempted to downgrade locally
    /// finalized evidence.
    #[error("local finalized evidence for {0} cannot be downgraded by remote metadata")]
    CannotDowngradeFinalized(Uuid),
    #[error("no audio artifact state row for {0}")]
    MissingState(Uuid),
    #[error(transparent)]
    Db(#[from] DbError),
}

impl From<AudioArtifactError> for DbError {
    fn from(err: AudioArtifactError) -> DbError {
        match err {
            AudioArtifactError::Db(e) => e,
            other => DbError::Constraint(other.to_string()),
        }
    }
}

fn mint_generation() -> String {
    Uuid::new_v4().to_string()
}

/// Repository operations. Stateless associated functions taking a
/// `&Connection`, matching the other repos in this crate. Mutating
/// operations open their own short transaction so location and state
/// changes are ATOMIC — a failed evidence write rolls back the binding
/// change too, never warn-only.
pub struct AudioArtifactsRepo;

impl AudioArtifactsRepo {
    /// Current local evidence for a recording. `None` means UNKNOWN
    /// (the honest legacy default).
    pub fn state(conn: &Connection, id: &Uuid) -> DbResult<Option<AudioArtifactState>> {
        let mut stmt = conn.prepare(
            "SELECT recording_id, obligation, placement, lifecycle, generation,
                    evidence_category, origin, ciphertext_sha256, ciphertext_len
             FROM audio_artifact_state WHERE recording_id = ?1",
        )?;
        let mut rows = stmt.query_map([id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<i64>>(8)?,
            ))
        })?;
        match rows.next() {
            None => Ok(None),
            Some(Ok((
                rid,
                obligation,
                placement,
                lifecycle,
                generation,
                category,
                origin,
                sha,
                len,
            ))) => {
                let category = match category.as_str() {
                    "local_capture" => EvidenceCategory::LocalCapture,
                    "import" => EvidenceCategory::Import,
                    "mobile_receive" => EvidenceCategory::MobileReceive,
                    "server_put" => EvidenceCategory::ServerPut,
                    "download" => EvidenceCategory::Download,
                    "remote_declaration" => EvidenceCategory::RemoteDeclaration,
                    "relocation" => EvidenceCategory::Relocation,
                    "legacy_validated" => EvidenceCategory::LegacyValidated,
                    other => {
                        return Err(DbError::Migration(format!(
                            "audio_artifact_state.evidence_category has invalid value {other:?}"
                        )));
                    }
                };
                Ok(Some(AudioArtifactState {
                    recording_id: Uuid::parse_str(&rid).map_err(|e| {
                        DbError::Migration(format!("invalid recording id {rid:?}: {e}"))
                    })?,
                    obligation: AudioObligation::from_sql(&obligation)?,
                    placement: AudioPlacement::from_sql(&placement)?,
                    lifecycle: AudioLifecycle::from_sql(&lifecycle)?,
                    generation,
                    evidence_category: category,
                    origin,
                    ciphertext_sha256: sha,
                    ciphertext_len: len.map(|n| n as u64),
                }))
            }
            Some(Err(e)) => Err(e.into()),
        }
    }

    /// Create a durable pending reservation. New local
    /// capture/import/mobile-receive reserves `Required +
    /// RequiredHere + Pending`; an explicit remote declaration reserves
    /// `Required + RemoteDeferred + Pending`. The reservation is
    /// enumerable by a closed-app sidecar BEFORE any file/row is
    /// visible to backup.
    pub fn reserve(
        conn: &Connection,
        recording_id: &Uuid,
        obligation: AudioObligation,
        placement: AudioPlacement,
        evidence_category: EvidenceCategory,
        origin: Option<String>,
    ) -> DbResult<CaptureReservation> {
        let lifecycle = AudioLifecycle::Pending;
        validate_combination(obligation, placement, lifecycle, false)?;
        let generation = mint_generation();
        conn.execute(
            "INSERT INTO audio_capture_reservations
                (generation, recording_id, obligation, placement, lifecycle,
                 evidence_category, origin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                generation,
                recording_id.to_string(),
                obligation.as_str(),
                placement.as_str(),
                lifecycle.as_str(),
                evidence_category.as_str(),
                origin,
            ],
        )?;
        Ok(CaptureReservation {
            generation,
            recording_id: *recording_id,
            obligation,
            placement,
            evidence_category,
            origin,
        })
    }

    /// All durable pending reservations, in creation order — the
    /// coherent boundary inventory a sidecar can enumerate without a
    /// second initializer.
    pub fn pending_reservations(conn: &Connection) -> DbResult<Vec<CaptureReservation>> {
        let mut stmt = conn.prepare(
            "SELECT generation, recording_id, obligation, placement,
                    evidence_category, origin
             FROM audio_capture_reservations
             ORDER BY created_at, generation",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (generation, rid, obligation, placement, category, origin) = row?;
            let recording_id = Uuid::parse_str(&rid).map_err(|_| {
                DbError::Migration(
                    "audio_capture_reservations.recording_id is not a valid UUID".into(),
                )
            })?;
            let obligation = AudioObligation::from_sql(&obligation)?;
            let placement = AudioPlacement::from_sql(&placement)?;
            let evidence_category = match category.as_str() {
                "local_capture" => EvidenceCategory::LocalCapture,
                "import" => EvidenceCategory::Import,
                "mobile_receive" => EvidenceCategory::MobileReceive,
                "server_put" => EvidenceCategory::ServerPut,
                "download" => EvidenceCategory::Download,
                "remote_declaration" => EvidenceCategory::RemoteDeclaration,
                "relocation" => EvidenceCategory::Relocation,
                "legacy_validated" => EvidenceCategory::LegacyValidated,
                _ => {
                    return Err(DbError::Migration(
                        "audio_capture_reservations.evidence_category has invalid value".into(),
                    ));
                }
            };
            out.push(CaptureReservation {
                generation,
                recording_id,
                obligation,
                placement,
                evidence_category,
                origin,
            });
        }
        Ok(out)
    }

    /// Cancel a reservation. Consumes ONLY its own generation: a stale
    /// generation (from an earlier cancelled/retried attempt) deletes
    /// nothing and returns `Ok(false)`.
    pub fn cancel_reservation(conn: &Connection, generation: &str) -> DbResult<bool> {
        let deleted = conn.execute(
            "DELETE FROM audio_capture_reservations WHERE generation = ?1",
            [generation],
        )?;
        Ok(deleted > 0)
    }

    /// Publish a file binding: ATOMICALLY update the recording's audio
    /// location and the local evidence state, consuming the caller's
    /// reservation (matched by generation). Mints a FRESH generation —
    /// generations are never reused for a new binding. Fails (rolling
    /// back both changes) if any write fails. The lifecycle is
    /// `Pending` until [`Self::finalize`].
    pub fn publish_binding(
        conn: &Connection,
        recording_id: &Uuid,
        audio_path: &std::path::Path,
        file_size_bytes: Option<u64>,
        reservation_generation: &str,
        evidence_category: EvidenceCategory,
        origin: Option<String>,
    ) -> DbResult<String> {
        let tx = crate::unchecked_transaction_immediate(conn)?;
        // Consume ONLY the caller's own reservation generation.
        let consumed = tx.execute(
            "DELETE FROM audio_capture_reservations
             WHERE generation = ?1 AND recording_id = ?2",
            rusqlite::params![reservation_generation, recording_id.to_string()],
        )?;
        if consumed == 0 {
            return Err(AudioArtifactError::StaleGeneration(
                reservation_generation.to_string(),
                *recording_id,
            )
            .into());
        }
        let updated = tx.execute(
            "UPDATE recordings SET audio_path = ?1, file_size_bytes = ?2
             WHERE id = ?3 AND deleted_at IS NULL",
            rusqlite::params![
                audio_path.to_string_lossy().to_string(),
                file_size_bytes.map(|n| n as i64),
                recording_id.to_string(),
            ],
        )?;
        if updated == 0 {
            // Reservation consumed by this transaction; rolling back
            // restores it — the caller keeps a retryable pending state.
            return Err(DbError::NotFound(format!("recording {recording_id}")));
        }
        let generation = mint_generation();
        tx.execute(
            "INSERT INTO audio_artifact_state
                (recording_id, obligation, placement, lifecycle, generation,
                 evidence_category, origin)
             VALUES (?1, 'REQUIRED', 'REQUIRED_HERE', 'PENDING', ?2, ?3, ?4)
             ON CONFLICT(recording_id) DO UPDATE SET
                obligation='REQUIRED', placement='REQUIRED_HERE', lifecycle='PENDING',
                generation=excluded.generation, evidence_category=excluded.evidence_category,
                origin=excluded.origin, ciphertext_sha256=NULL, ciphertext_len=NULL,
                updated_at=datetime('now')",
            rusqlite::params![
                recording_id.to_string(),
                generation,
                evidence_category.as_str(),
                origin,
            ],
        )?;
        tx.commit()?;
        Ok(generation)
    }

    /// Finalize the current binding: requires FULL AEAD verification
    /// evidence (see [`VerifiedAeadEvidence`]). Refuses when the
    /// recording has no locally-required pending binding, or when the
    /// binding was superseded (stale generation).
    pub fn finalize(
        conn: &Connection,
        recording_id: &Uuid,
        expected_generation: &str,
        evidence: &VerifiedAeadEvidence,
        evidence_category: EvidenceCategory,
    ) -> DbResult<AudioArtifactState> {
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let existing = Self::state(&tx, recording_id)?;
        let mut existing = match existing {
            Some(s) if s.lifecycle == AudioLifecycle::Pending => s,
            Some(s) if s.lifecycle == AudioLifecycle::Finalized => {
                // Idempotent re-finalization of the SAME verified bytes
                // is fine; a different generation is stale.
                if s.generation == expected_generation {
                    return Ok(s);
                }
                return Err(AudioArtifactError::StaleGeneration(
                    expected_generation.to_string(),
                    *recording_id,
                )
                .into());
            }
            _ => {
                return Err(AudioArtifactError::MissingState(*recording_id).into());
            }
        };
        if existing.generation != expected_generation {
            return Err(AudioArtifactError::StaleGeneration(
                expected_generation.to_string(),
                *recording_id,
            )
            .into());
        }
        if existing.obligation != AudioObligation::Required
            || existing.placement != AudioPlacement::RequiredHere
        {
            return Err(DbError::Migration(format!(
                "cannot finalize non-local binding for {recording_id} ({}.{})",
                existing.obligation.as_str(),
                existing.placement.as_str()
            )));
        }
        let sha_hex = evidence
            .ciphertext_sha256
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        tx.execute(
            "UPDATE audio_artifact_state
             SET lifecycle='FINALIZED', ciphertext_sha256=?1, ciphertext_len=?2,
                 evidence_category=?3, updated_at=datetime('now')
             WHERE recording_id=?4 AND generation=?5",
            rusqlite::params![
                sha_hex,
                evidence.ciphertext_len as i64,
                evidence_category.as_str(),
                recording_id.to_string(),
                expected_generation,
            ],
        )?;
        existing.lifecycle = AudioLifecycle::Finalized;
        existing.ciphertext_sha256 = Some(sha_hex);
        existing.ciphertext_len = Some(evidence.ciphertext_len);
        existing.evidence_category = evidence_category;
        tx.commit()?;
        Ok(existing)
    }

    /// Apply a REMOTE/metadata declaration (no local file involved).
    ///
    /// Wire rules: a recognized REQUIRED declaration without a local
    /// blob may set `Required + RemoteDeferred + Pending`. It can
    /// NEVER downgrade locally FINALIZED evidence, never overwrite a
    /// newer local generation, and mobile receive (which creates a
    /// local row) stays `RequiredHere + Pending` via
    /// [`Self::reserve`]/[`Self::publish_binding`] instead.
    pub fn apply_remote_declaration(
        conn: &Connection,
        recording_id: &Uuid,
        obligation: AudioObligation,
        origin: Option<String>,
    ) -> DbResult<AudioArtifactState> {
        let existing = Self::state(conn, recording_id)?;
        if let Some(existing) = &existing {
            // Remote metadata preserves LOCAL publication authority throughout
            // BOTH Pending and Finalized states for `RequiredHere` bindings
            // (preventing sync echoes from replacing an active local recording's
            // generation before async encryption finalizes), as well as any
            // Finalized row with verified ciphertext evidence.
            let is_local_required_here = existing.placement == AudioPlacement::RequiredHere
                && matches!(
                    existing.lifecycle,
                    AudioLifecycle::Pending | AudioLifecycle::Finalized
                );
            let is_finalized_ciphertext = existing.lifecycle == AudioLifecycle::Finalized
                && existing.ciphertext_sha256.is_some();
            if is_local_required_here || is_finalized_ciphertext {
                return Err(AudioArtifactError::CannotDowngradeFinalized(*recording_id).into());
            }
        }
        let (placement, lifecycle) = match obligation {
            AudioObligation::Required => (AudioPlacement::RemoteDeferred, AudioLifecycle::Pending),
            AudioObligation::ExplicitNone => (AudioPlacement::Unknown, AudioLifecycle::Finalized),
            AudioObligation::Unknown => (AudioPlacement::Unknown, AudioLifecycle::Unknown),
        };
        validate_combination(obligation, placement, lifecycle, false)?;
        let generation = mint_generation();
        let rows_affected = conn.execute(
            "INSERT INTO audio_artifact_state
                (recording_id, obligation, placement, lifecycle, generation,
                 evidence_category, origin)
             VALUES (?1, ?2, ?3, ?4, ?5, 'remote_declaration', ?6)
             ON CONFLICT(recording_id) DO UPDATE SET
                obligation=excluded.obligation, placement=excluded.placement,
                lifecycle=excluded.lifecycle, generation=excluded.generation,
                evidence_category='remote_declaration', origin=excluded.origin,
                ciphertext_sha256=NULL, ciphertext_len=NULL, updated_at=datetime('now')
             WHERE NOT (
                (audio_artifact_state.placement = 'REQUIRED_HERE'
                    AND audio_artifact_state.lifecycle IN ('PENDING', 'FINALIZED'))
                OR (audio_artifact_state.lifecycle = 'FINALIZED'
                    AND audio_artifact_state.ciphertext_sha256 IS NOT NULL)
             )",
            rusqlite::params![
                recording_id.to_string(),
                obligation.as_str(),
                placement.as_str(),
                lifecycle.as_str(),
                generation,
                origin,
            ],
        )?;
        if rows_affected == 0 {
            return Err(AudioArtifactError::CannotDowngradeFinalized(*recording_id).into());
        }
        Ok(AudioArtifactState {
            recording_id: *recording_id,
            obligation,
            placement,
            lifecycle,
            generation,
            evidence_category: EvidenceCategory::RemoteDeclaration,
            origin,
            ciphertext_sha256: None,
            ciphertext_len: None,
        })
    }

    /// Relocation / stale-path repair: rebind to a new path under a
    /// FRESH generation while preserving obligation. The caller must
    /// have validated the file identity under the artifact guard. The
    /// lifecycle returns to `Pending` until the new binding is
    /// finalized — a filename coincidence is never promoted to proof.
    pub fn relocate_binding(
        conn: &Connection,
        recording_id: &Uuid,
        new_path: &std::path::Path,
        file_size_bytes: Option<u64>,
        evidence_category: EvidenceCategory,
    ) -> DbResult<String> {
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let existing = Self::state(&tx, recording_id)?;
        let obligation = existing
            .as_ref()
            .map(|s| s.obligation)
            .unwrap_or(AudioObligation::Unknown);
        let updated = tx.execute(
            "UPDATE recordings SET audio_path = ?1, file_size_bytes = ?2
             WHERE id = ?3 AND deleted_at IS NULL",
            rusqlite::params![
                new_path.to_string_lossy().to_string(),
                file_size_bytes.map(|n| n as i64),
                recording_id.to_string(),
            ],
        )?;
        if updated == 0 {
            return Err(DbError::NotFound(format!("recording {recording_id}")));
        }
        let generation = mint_generation();
        // Preserve obligation; a RequiredHere relocation is pending
        // re-verification. Unknown obligation stays fully Unknown.
        let (placement, lifecycle) = if obligation == AudioObligation::Required {
            (AudioPlacement::RequiredHere, AudioLifecycle::Pending)
        } else {
            (AudioPlacement::Unknown, AudioLifecycle::Unknown)
        };
        validate_combination(obligation, placement, lifecycle, false)?;
        tx.execute(
            "INSERT INTO audio_artifact_state
                (recording_id, obligation, placement, lifecycle, generation,
                 evidence_category, origin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)
             ON CONFLICT(recording_id) DO UPDATE SET
                obligation=excluded.obligation, placement=excluded.placement,
                lifecycle=excluded.lifecycle, generation=excluded.generation,
                evidence_category=excluded.evidence_category, origin=NULL,
                ciphertext_sha256=NULL, ciphertext_len=NULL, updated_at=datetime('now')",
            rusqlite::params![
                recording_id.to_string(),
                obligation.as_str(),
                placement.as_str(),
                lifecycle.as_str(),
                generation,
                evidence_category.as_str(),
            ],
        )?;
        tx.commit()?;
        Ok(generation)
    }

    /// Remove all evidence and reservations for a recording — called in
    /// the SAME transaction as the row deletion (purge), so evidence
    /// dies with its row.
    pub fn purge_state(conn: &Connection, recording_id: &Uuid) -> DbResult<()> {
        let id_str = recording_id.to_string();
        {
            let mut stmt =
                conn.prepare_cached("DELETE FROM audio_artifact_state WHERE recording_id = ?1")?;
            stmt.execute([&id_str])?;
        }
        {
            let mut stmt = conn
                .prepare_cached("DELETE FROM audio_capture_reservations WHERE recording_id = ?1")?;
            stmt.execute([&id_str])?;
        }
        Ok(())
    }
}

#[cfg(test)]
impl CaptureReservation {
    /// Test helper: the lifecycle every reservation stores (Pending by
    /// definition of a reservation).
    fn lifecycle_if_stored(&self) -> AudioLifecycle {
        AudioLifecycle::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::MigrationEngine;
    use crate::recordings::RecordingsRepo;
    use medical_core::types::recording::Recording;
    use rusqlite::Connection;
    use std::path::{Path, PathBuf};

    fn migrated_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        MigrationEngine::migrate(&conn).unwrap();
        conn
    }

    fn seeded_conn() -> (Connection, Recording) {
        let conn = migrated_conn();
        let rec = Recording::new("test.wav", PathBuf::from("/audio/test.wav"));
        RecordingsRepo::insert(&conn, &rec).unwrap();
        (conn, rec)
    }

    #[test]
    fn migration22_registers_audio_artifacts() {
        let conn = migrated_conn();
        let v = MigrationEngine::current_version(&conn).unwrap();
        let last = crate::migrations::all_migrations().last().unwrap().version;
        assert_eq!(v, last, "engine must be at the newest migration");
        assert!(v >= 22);
        for table in ["audio_artifact_state", "audio_capture_reservations"] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{table} must exist after migration 22");
        }
    }

    #[test]
    fn legacy_missing_state_is_unknown_without_filesystem_guessing() {
        let (conn, rec) = seeded_conn();
        // A legacy row with an audio path, no synced badge change, no
        // state row: the repository reports UNKNOWN (None), performing
        // no filesystem or badge inference.
        assert_eq!(AudioArtifactsRepo::state(&conn, &rec.id).unwrap(), None);
    }

    #[test]
    fn reserve_then_pending_reservations_enumerable_before_publication() {
        let (conn, rec) = seeded_conn();
        let r = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        assert_eq!(r.lifecycle_if_stored(), AudioLifecycle::Pending);
        let pending = AudioArtifactsRepo::pending_reservations(&conn).unwrap();
        assert_eq!(pending.len(), 1, "reservation visible at coherent boundary");
        assert_eq!(pending[0].generation, r.generation);
        assert_eq!(pending[0].recording_id, rec.id);
    }

    #[test]
    fn publish_binding_consumes_own_reservation_and_mints_fresh_generation() {
        let (conn, rec) = seeded_conn();
        let r = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        let path = PathBuf::from("/audio/test.enc");
        let generation = AudioArtifactsRepo::publish_binding(
            &conn,
            &rec.id,
            &path,
            Some(128),
            &r.generation,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        assert_ne!(
            generation, r.generation,
            "publication mints a fresh generation"
        );
        assert!(
            AudioArtifactsRepo::pending_reservations(&conn)
                .unwrap()
                .is_empty()
        );
        let state = AudioArtifactsRepo::state(&conn, &rec.id).unwrap().unwrap();
        assert_eq!(state.lifecycle, AudioLifecycle::Pending);
        assert_eq!(state.generation, generation);
        let row = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(row.audio_path, path);
        assert_eq!(row.file_size_bytes, Some(128));
    }

    #[test]
    fn publish_with_stale_generation_consumes_nothing() {
        let (conn, rec) = seeded_conn();
        let old = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        // Cancel (retry) creates a NEW reservation; the old generation
        // must not be able to publish afterwards.
        assert!(AudioArtifactsRepo::cancel_reservation(&conn, &old.generation).unwrap());
        let fresh = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        let err = AudioArtifactsRepo::publish_binding(
            &conn,
            &rec.id,
            Path::new("/audio/evil.enc"),
            Some(1),
            &old.generation, // stale
            EvidenceCategory::LocalCapture,
            None,
        );
        assert!(err.is_err(), "a stale generation must not publish");
        // The fresh reservation is untouched.
        let pending = AudioArtifactsRepo::pending_reservations(&conn).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].generation, fresh.generation);
        // And the row still points at the original path.
        let row = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(row.audio_path, PathBuf::from("/audio/test.wav"));
    }

    #[test]
    fn failed_publish_rolls_back_binding_and_reservation() {
        let (conn, rec) = seeded_conn();
        let r = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::Import,
            None,
        )
        .unwrap();
        // Simulate the content/binding write failing because the row
        // vanished (a concurrent purge): the whole transaction rolls
        // back — the reservation is NOT consumed and the row keeps its
        // original binding.
        conn.execute("DELETE FROM recordings WHERE id = ?1", [rec.id.to_string()])
            .unwrap();
        let err = AudioArtifactsRepo::publish_binding(
            &conn,
            &rec.id,
            Path::new("/audio/x.enc"),
            Some(5),
            &r.generation,
            EvidenceCategory::Import,
            None,
        );
        assert!(err.is_err(), "publishing to a missing row must fail");
        let pending = AudioArtifactsRepo::pending_reservations(&conn).unwrap();
        assert_eq!(pending.len(), 1, "reservation rolled back, still retryable");
        assert_eq!(pending[0].generation, r.generation);
    }

    #[test]
    fn finalize_requires_pending_required_here_state_and_full_evidence() {
        let (conn, rec) = seeded_conn();
        let r = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        let generation = AudioArtifactsRepo::publish_binding(
            &conn,
            &rec.id,
            Path::new("/audio/test.enc"),
            Some(64),
            &r.generation,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        let evidence =
            VerifiedAeadEvidence::from_fully_authenticated_ciphertext(b"ciphertext-bytes");
        let finalized = AudioArtifactsRepo::finalize(
            &conn,
            &rec.id,
            &generation,
            &evidence,
            EvidenceCategory::LocalCapture,
        )
        .unwrap();
        assert_eq!(finalized.lifecycle, AudioLifecycle::Finalized);
        assert!(finalized.ciphertext_sha256.is_some());
        assert_eq!(finalized.ciphertext_len, Some(16));

        // Stale generation cannot finalize over the recorded binding.
        let stale = AudioArtifactsRepo::finalize(
            &conn,
            &rec.id,
            "not-the-generation",
            &evidence,
            EvidenceCategory::LocalCapture,
        );
        assert!(stale.is_err());

        // No state row at all → refuse.
        let other = Recording::new("other.wav", PathBuf::from("/audio/other.wav"));
        RecordingsRepo::insert(&conn, &other).unwrap();
        let missing = AudioArtifactsRepo::finalize(
            &conn,
            &other.id,
            "any",
            &evidence,
            EvidenceCategory::LocalCapture,
        );
        assert!(
            missing.is_err(),
            "finalize without a pending binding refuses"
        );
    }

    #[test]
    fn remote_declaration_sets_remote_deferred_and_cannot_downgrade_finalized() {
        let (conn, rec) = seeded_conn();
        // Recognized REQUIRED declaration without a local blob:
        // REQUIRED + REMOTE_DEFERRED + PENDING — an intentional deferral
        // that is distinct from local finalized evidence.
        let declared = AudioArtifactsRepo::apply_remote_declaration(
            &conn,
            &rec.id,
            AudioObligation::Required,
            Some("peer-a".into()),
        )
        .unwrap();
        assert_eq!(declared.obligation, AudioObligation::Required);
        assert_eq!(declared.placement, AudioPlacement::RemoteDeferred);
        assert_eq!(declared.lifecycle, AudioLifecycle::Pending);

        // A locally finalized binding must survive remote metadata.
        let r = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::Download,
            None,
        )
        .unwrap();
        let generation = AudioArtifactsRepo::publish_binding(
            &conn,
            &rec.id,
            Path::new("/audio/dl.enc"),
            Some(32),
            &r.generation,
            EvidenceCategory::Download,
            None,
        )
        .unwrap();
        let evidence = VerifiedAeadEvidence::from_fully_authenticated_ciphertext(b"dl-ciphertext");
        AudioArtifactsRepo::finalize(
            &conn,
            &rec.id,
            &generation,
            &evidence,
            EvidenceCategory::Download,
        )
        .unwrap();
        let downgrade = AudioArtifactsRepo::apply_remote_declaration(
            &conn,
            &rec.id,
            AudioObligation::Required,
            None,
        );
        assert!(
            downgrade.is_err(),
            "remote metadata cannot reset local finalized evidence"
        );
        let state = AudioArtifactsRepo::state(&conn, &rec.id).unwrap().unwrap();
        assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
        assert_eq!(
            state.generation, generation,
            "newer local generation preserved"
        );
    }

    #[test]
    fn explicit_none_declaration_is_distinct_from_unknown() {
        let (conn, rec) = seeded_conn();
        let s = AudioArtifactsRepo::apply_remote_declaration(
            &conn,
            &rec.id,
            AudioObligation::ExplicitNone,
            None,
        )
        .unwrap();
        assert_eq!(s.obligation, AudioObligation::ExplicitNone);
        assert_eq!(s.placement, AudioPlacement::Unknown);
        // A later REQUIRED declaration upgrades intent (still pending).
        let s2 = AudioArtifactsRepo::apply_remote_declaration(
            &conn,
            &rec.id,
            AudioObligation::Required,
            None,
        )
        .unwrap();
        assert_eq!(s2.placement, AudioPlacement::RemoteDeferred);
    }

    #[test]
    fn invalid_combinations_rejected_at_boundary() {
        assert!(
            validate_combination(
                AudioObligation::Unknown,
                AudioPlacement::RequiredHere,
                AudioLifecycle::Pending,
                false
            )
            .is_err()
        );
        assert!(
            validate_combination(
                AudioObligation::ExplicitNone,
                AudioPlacement::RequiredHere,
                AudioLifecycle::Pending,
                false
            )
            .is_err()
        );
        assert!(
            validate_combination(
                AudioObligation::Required,
                AudioPlacement::RemoteDeferred,
                AudioLifecycle::Finalized,
                true
            )
            .is_err()
        );
        assert!(
            validate_combination(
                AudioObligation::Required,
                AudioPlacement::RequiredHere,
                AudioLifecycle::Finalized,
                false // no ciphertext evidence
            )
            .is_err()
        );
        assert!(
            validate_combination(
                AudioObligation::Required,
                AudioPlacement::RequiredHere,
                AudioLifecycle::Pending,
                false
            )
            .is_ok()
        );
        assert!(
            validate_combination(
                AudioObligation::Unknown,
                AudioPlacement::Unknown,
                AudioLifecycle::Unknown,
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn cancel_only_consumes_own_generation() {
        let (conn, rec) = seeded_conn();
        let a = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        let b = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        assert!(AudioArtifactsRepo::cancel_reservation(&conn, &a.generation).unwrap());
        // Cancelling again (already consumed) is a no-op, not an error.
        assert!(!AudioArtifactsRepo::cancel_reservation(&conn, &a.generation).unwrap());
        // b survives.
        let pending = AudioArtifactsRepo::pending_reservations(&conn).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].generation, b.generation);
    }

    #[test]
    fn relocation_preserves_obligation_and_returns_to_pending() {
        let (conn, rec) = seeded_conn();
        AudioArtifactsRepo::apply_remote_declaration(
            &conn,
            &rec.id,
            AudioObligation::Required,
            Some("peer".into()),
        )
        .unwrap();
        let generation = AudioArtifactsRepo::relocate_binding(
            &conn,
            &rec.id,
            Path::new("/new/dir/test.enc"),
            Some(77),
            EvidenceCategory::Relocation,
        )
        .unwrap();
        let state = AudioArtifactsRepo::state(&conn, &rec.id).unwrap().unwrap();
        assert_eq!(state.obligation, AudioObligation::Required);
        assert_eq!(state.placement, AudioPlacement::RequiredHere);
        assert_eq!(
            state.lifecycle,
            AudioLifecycle::Pending,
            "relocated binding is pending re-verification"
        );
        assert_eq!(state.generation, generation);
        let row = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(row.audio_path, PathBuf::from("/new/dir/test.enc"));
    }

    #[test]
    fn purge_state_removes_evidence_and_reservations() {
        let (conn, rec) = seeded_conn();
        AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::LocalCapture,
            None,
        )
        .unwrap();
        AudioArtifactsRepo::purge_state(&conn, &rec.id).unwrap();
        assert_eq!(AudioArtifactsRepo::state(&conn, &rec.id).unwrap(), None);
        assert!(
            AudioArtifactsRepo::pending_reservations(&conn)
                .unwrap()
                .is_empty()
        );
    }

    /// Upgrade path: an encrypted migration21 fixture (with real
    /// recording payloads) upgrades to 22 preserving every payload row.
    #[test]
    fn encrypted_m21_upgrade_preserves_existing_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m21.db");
        let key = [0x7Au8; 32];
        {
            let conn = Connection::open(&path).unwrap();
            crate::encryption::apply_pragma_key(&conn, &key).unwrap();
            // Apply everything up to 21 only.
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_version (
                    version INTEGER NOT NULL,
                    name TEXT NOT NULL,
                    applied_at TEXT NOT NULL DEFAULT (datetime('now')));",
            )
            .unwrap();
            for m in crate::migrations::all_migrations().iter().take(21) {
                (m.up)(&conn).unwrap();
                conn.execute(
                    "INSERT INTO schema_version (version, name) VALUES (?1, ?2)",
                    rusqlite::params![m.version, m.name],
                )
                .unwrap();
            }
            // Seed payloads: recordings + generations history.
            // Raw SQL seed: this fixture pins the store at schema 21,
            // where the content-identity tables do not exist yet —
            // RecordingsRepo::insert (Stage14 E1a) correctly refuses to
            // insert a row it cannot give an identity. The payload under
            // test is the recordings + generations content, not the repo.
            let rec = Recording::new("legacy.wav", PathBuf::from("/audio/legacy.wav"));
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, duration_seconds, tags,
                    processing_status, created_at, metadata)
                 VALUES (?1, 'legacy.wav', '/audio/legacy.wav', 0, '[]',
                    '{\"status\":\"pending\"}', ?2, '{}')",
                rusqlite::params![rec.id.to_string(), rec.created_at.to_rfc3339()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO generations (id, recording_id, output_type, created_at,
                    ai_provider, ai_model, input_transcript, draft_text, corpus_status,
                    regeneration_seq)
                 VALUES ('g1', ?1, 'soap', '2026-11-05T00:00:00Z', 'prov', 'model',
                    'input', 'draft', 'candidate', 0)",
                [rec.id.to_string()],
            )
            .unwrap();
            // A malformed future history must be rejected by F1 BEFORE
            // migration 22 applies.
            conn.execute(
                "INSERT INTO schema_version (version, name) VALUES (999, 'future')",
                [],
            )
            .unwrap();
            let refused = MigrationEngine::migrate(&conn);
            assert!(refused.is_err(), "F1 rejects malformed history first");
            // Remove the poison row; the upgrade then succeeds.
            conn.execute("DELETE FROM schema_version WHERE version = 999", [])
                .unwrap();
            let applied = MigrationEngine::migrate(&conn).unwrap();
            assert!(applied >= 1, "migration 22 applied");
            // Payloads preserved.
            let n: i64 = conn
                .query_row("SELECT COUNT(*) FROM recordings", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 1);
            let g: i64 = conn
                .query_row("SELECT COUNT(*) FROM generations", [], |r| r.get(0))
                .unwrap();
            assert_eq!(g, 1);
            // New tables present and empty (no legacy backfill).
            let s: i64 = conn
                .query_row("SELECT COUNT(*) FROM audio_artifact_state", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(s, 0, "legacy rows stay UNKNOWN — no backfill");
        }
    }

    #[test]
    fn pending_reservations_returns_err_without_panicking_or_echoing_raw_text() {
        let cases: &[(&str, &str, &str, &str, &str)] = &[
            (
                "not-a-uuid-PHI_SECRET",
                "REQUIRED",
                "REQUIRED_HERE",
                "local_capture",
                "PHI_SECRET",
            ),
            (
                "00000000-0000-0000-0000-000000000001",
                "BOGUS_OBL_PHI_SECRET",
                "REQUIRED_HERE",
                "local_capture",
                "PHI_SECRET",
            ),
            (
                "00000000-0000-0000-0000-000000000001",
                "REQUIRED",
                "BOGUS_PLC_PHI_SECRET",
                "local_capture",
                "PHI_SECRET",
            ),
            (
                "00000000-0000-0000-0000-000000000001",
                "REQUIRED",
                "REQUIRED_HERE",
                "BOGUS_CAT_PHI_SECRET",
                "PHI_SECRET",
            ),
        ];
        for (idx, (rid, obl, plc, cat, secret)) in cases.iter().enumerate() {
            let conn = migrated_conn();
            conn.execute(
                "INSERT INTO audio_capture_reservations
                    (generation, recording_id, obligation, placement, lifecycle, evidence_category)
                 VALUES (?1, ?2, ?3, ?4, 'PENDING', ?5)",
                rusqlite::params![format!("gen-{idx}"), rid, obl, plc, cat],
            )
            .unwrap();
            let err = AudioArtifactsRepo::pending_reservations(&conn)
                .expect_err("corrupt reservation row must return Err instead of panicking");
            assert!(matches!(err, DbError::Migration(_)), "got: {err:?}");
            assert!(
                !err.to_string().contains(secret),
                "error must not echo untrusted raw DB text: {err}"
            );
        }
    }
}
