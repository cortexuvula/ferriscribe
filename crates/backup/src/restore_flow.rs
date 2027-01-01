//! CLI restore flow through the FamilyTransition coordinator (D1–D7).
//!
//! Extracted from the backup binary so the EXACT production restore flow
//! — lease, destination permission, staged verification BEFORE placement,
//! park-and-place, key commitment — is directly testable from the library
//! test harness with synthetic paths, injected resolvers and counting
//! keychain providers (Q6: "tests may call parsed cmd internals with mock
//! IO/synthetic paths"). The binary's `cmd_restore` delegates here; there
//! is exactly ONE coordinator flow for every restore path (snapshot dir
//! and folder store alike).

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use crate::snapshot;
use medical_db::family_transition::{
    FamilyTransition, KeyCommitPolicy, MemberRole, Stage, TransitionKind, TransitionSecretStore,
};
use medical_db::ownership::{LeaseMode, try_acquire_exclusive};

use crate::BackupResult;

/// Keychain-backed TransitionSecretStore for the FamilyTransition coordinator.
/// Routes through the existing medical_security::keychain module which
/// already supports test-provider injection (D6/D10).
pub struct KeychainTransitionStore;
impl TransitionSecretStore for KeychainTransitionStore {
    fn secret_get(&self, account: &str) -> Result<Option<[u8; 32]>, String> {
        medical_security::keychain::get_secret(account).map_err(|e| e.to_string())
    }
    fn secret_set(&self, account: &str, key: [u8; 32]) -> Result<(), String> {
        medical_security::keychain::set_secret(account, key).map_err(|e| e.to_string())
    }
    fn secret_delete(&self, account: &str) -> Result<(), String> {
        medical_security::keychain::delete_secret(account).map_err(|e| e.to_string())
    }
}

/// Canonicalize `path`, or — when `path` does not yet exist (e.g. a clean
/// machine before first app launch) — canonicalize its deepest existing
/// ancestor and append the remaining normal path components.
fn canonicalize_or_ancestor(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("cannot resolve current directory: {e}"))?
            .join(path)
    };
    let mut cur = abs;
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&cur) {
            Ok(mut canon) => {
                for comp in missing.into_iter().rev() {
                    canon.push(comp);
                }
                return Ok(canon);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match cur.components().next_back() {
                    Some(Component::Normal(name)) => {
                        missing.push(name.to_os_string());
                        cur.pop();
                    }
                    Some(Component::CurDir) => {
                        cur.pop();
                    }
                    _ => {
                        return Err(format!("cannot canonicalize {}: {e}", path.display()));
                    }
                }
            }
            Err(e) => {
                return Err(format!("cannot canonicalize {}: {e}", path.display()));
            }
        }
    }
}

fn live_dir_matches(dest: &Path, expected_live: &Path) -> Result<bool, String> {
    let expected_canon = canonicalize_or_ancestor(expected_live)
        .map_err(|e| format!("cannot canonicalize default data dir: {e}"))?;
    let dest_canon =
        canonicalize_or_ancestor(dest).map_err(|e| format!("cannot canonicalize dest: {e}"))?;
    Ok(dest_canon == expected_canon)
}

/// Check whether `dest` is the canonical live data directory.
/// Production: resolves the default data dir.
/// Tests: inject an alternative closure via the `resolver` parameter.
///
/// D5: live key installation is accepted ONLY when the canonical
/// destination is positively the actual live directory. Supports clean
/// machines where neither `default_data_dir()` nor `dest` exists yet by
/// canonicalizing the deepest existing ancestor.
pub fn default_live_dir_check(dest: &Path) -> Result<bool, String> {
    live_dir_matches(dest, &default_data_dir())
}

fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .map(|d| d.join("rust-medical-assistant"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Read-only classification of the live destination directory and keychain
/// state, used both for GUI preview and for lease-bound admission revalidation
/// inside [`restore_with_transition_with_admission`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveDestinationState {
    /// No user data in `dest` and no existing DB key in the keychain.
    Empty,
    /// No user data in `dest`, but an existing DB key already resides in the
    /// keychain (e.g. deleted data dir or prior install) — requires explicit
    /// confirmation before overwriting the residual key.
    EmptyWithResidualKey,
    /// `medical.db` exists and opens cleanly with the existing keychain key,
    /// containing zero recordings and zero audio files (fresh first-launch app).
    FreshZeroNotes,
    /// `dest` contains live recordings, audio files, or non-control user data.
    HasExistingData { recording_count: Option<u64> },
    /// `medical.db` exists but cannot be opened (missing/mismatched keychain
    /// key or corrupted database).
    LockedOrUnreadable,
}

/// Decision returned by a lease-bound admission callback after inspecting
/// `dest` and the live keychain under the held `ExclusiveMaintenance` lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreAdmissionDecision {
    pub replace_dest: bool,
    pub key_mode: snapshot::KeyInstall,
}

/// Whether an inspected local restore source is a multi-snapshot folder store
/// (USB / synced folder) or a single snapshot directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RestoreSourceKind {
    FolderStore,
    SnapshotDir,
}

/// PHI-free summary of a single snapshot decrypted in memory during preview.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreSnapshotSummary {
    pub snapshot_id: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub recording_count: u64,
    pub audio_file_count: u64,
    pub audio_free_count: u64,
    pub total_bytes: u64,
    pub qualification: String,
}

/// PHI-safe summary of an individual snapshot that could not be unlocked or
/// read during multi-snapshot inspection (so one bad backup never locks the
/// Restore Wizard out of all healthy backups).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnreadableSnapshotSummary {
    pub snapshot_id: String,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub reason: String,
}

/// Result of read-only [`inspect_restore_source`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreSourcePreview {
    pub source_kind: RestoreSourceKind,
    pub snapshots: Vec<RestoreSnapshotSummary>,
    #[serde(default)]
    pub skipped_snapshots: Vec<UnreadableSnapshotSummary>,
    /// True when one or more committed entries in a folder store lacked a
    /// trusted `receipt.json` (and therefore have `created_at: None`), so
    /// strict drills cannot prove that the newest committed backup is healthy.
    #[serde(default)]
    pub has_unorderable_skipped: bool,
}

/// Map a snapshot inspection error to a fixed, PHI-safe user-facing reason
/// string (never embedding raw OS paths, filenames, or crypto internals).
pub fn classify_unreadable_snapshot_reason(err: &crate::BackupError) -> &'static str {
    match err {
        crate::BackupError::Verification(msg) if msg.contains("snapshot_id") => {
            "Backup metadata does not match its receipt"
        }
        crate::BackupError::Verification(_) => {
            "Could not decrypt backup metadata with this recovery key"
        }
        crate::BackupError::Format(_) => "Backup metadata is corrupted or unreadable",
        crate::BackupError::Io(_) => "Backup metadata file is missing or unreadable",
        crate::BackupError::Transport(_) => "Could not download backup metadata from server",
        _ => "Backup metadata could not be verified",
    }
}

fn is_control_entry_name(name: &str) -> bool {
    name == ".ferriscribe.lock"
        || name == ".enter-restore-mode"
        || name.starts_with(".ferriscribe-transitions")
        || name.starts_with(".restore-staging-")
        || name.starts_with(".drill-")
}

/// Read-only inspection of a live destination directory + optional keychain key.
/// Never modifies the database, filesystem, or keychain.
pub fn inspect_live_destination(
    dest: &Path,
    existing_primary_key: Option<[u8; 32]>,
) -> LiveDestinationState {
    if !dest.exists() {
        return if existing_primary_key.is_some() {
            LiveDestinationState::EmptyWithResidualKey
        } else {
            LiveDestinationState::Empty
        };
    }

    let db_path = dest.join("medical.db");
    if db_path.exists() {
        let Some(key) = existing_primary_key else {
            return LiveDestinationState::LockedOrUnreadable;
        };
        let Ok(conn) = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            return LiveDestinationState::LockedOrUnreadable;
        };
        if medical_db::encryption::apply_pragma_key(&conn, &key).is_err() {
            return LiveDestinationState::LockedOrUnreadable;
        }
        let rec_count: Result<i64, _> =
            conn.query_row("SELECT COUNT(*) FROM recordings", [], |row| row.get(0));
        let Ok(count) = rec_count else {
            return LiveDestinationState::LockedOrUnreadable;
        };
        let audio_files = dest
            .join("recordings")
            .read_dir()
            .ok()
            .map(|iter| {
                iter.flatten()
                    .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                    .count()
            })
            .unwrap_or(0);
        if count == 0 && audio_files == 0 {
            return LiveDestinationState::FreshZeroNotes;
        }
        return LiveDestinationState::HasExistingData {
            recording_count: Some(count.max(0) as u64),
        };
    }

    let has_entries = std::fs::read_dir(dest)
        .ok()
        .map(|iter| {
            iter.flatten()
                .any(|entry| !is_control_entry_name(&entry.file_name().to_string_lossy()))
        })
        .unwrap_or(false);
    if has_entries {
        LiveDestinationState::HasExistingData {
            recording_count: None,
        }
    } else if existing_primary_key.is_some() {
        LiveDestinationState::EmptyWithResidualKey
    } else {
        LiveDestinationState::Empty
    }
}

/// Decrypt a snapshot's `manifest.json.enc` in memory with `wrapping_key`,
/// verify its `snapshot_id` matches `receipt`, and return a PHI-free summary.
pub fn summarize_snapshot_metadata(
    receipt: &snapshot::SnapshotReceipt,
    manifest_bytes: &[u8],
    wrapping_key: &[u8; 32],
) -> BackupResult<RestoreSnapshotSummary> {
    let manifest = crate::store::decrypt_manifest(manifest_bytes, wrapping_key)?;
    if manifest.snapshot_id != receipt.snapshot_id {
        return Err(crate::BackupError::Verification(
            "manifest snapshot_id does not match receipt snapshot_id".into(),
        ));
    }
    let audio_file_count = manifest
        .entries
        .iter()
        .filter(|e| e.relative_path.starts_with("recordings/"))
        .count() as u64;
    let (recording_count, audio_free_count, qualification) = match &receipt.coverage_summary {
        Some(cov) => {
            let qual = if cov.scope == crate::coverage::SCOPE_DB_ONLY {
                "DB_ONLY_LIMITED".to_string()
            } else if cov.qualifies() {
                cov.scope.clone()
            } else {
                format!("UNQUALIFIED({})", cov.scope)
            };
            (cov.recording_count, cov.audio_free, qual)
        }
        None => (receipt.recording_count, 0, "LEGACY".to_string()),
    };
    Ok(RestoreSnapshotSummary {
        snapshot_id: receipt.snapshot_id.clone(),
        created_at: receipt.created_at,
        recording_count,
        audio_file_count,
        audio_free_count,
        total_bytes: receipt.total_bytes,
        qualification,
    })
}

/// Read-only inspection of a local restore source (auto-detects a folder store
/// vs a single snapshot directory) by decrypting ONLY `manifest.json.enc` in
/// memory with `wrapping_key`. Never extracts payloads or writes files.
pub fn inspect_restore_source(
    source_path: &Path,
    wrapping_key: &[u8; 32],
) -> BackupResult<RestoreSourcePreview> {
    if !source_path.is_dir() {
        return Err(crate::BackupError::Setup(
            "selected backup source is not an accessible directory".into(),
        ));
    }
    let direct_receipt = source_path.join(snapshot::RECEIPT_FILE);
    let direct_manifest = source_path.join(snapshot::MANIFEST_FILE);
    if let (Ok(r_meta), Ok(m_meta)) = (
        std::fs::symlink_metadata(&direct_receipt),
        std::fs::symlink_metadata(&direct_manifest),
    ) {
        let is_regular_nofollow =
            |meta: &std::fs::Metadata| !meta.file_type().is_symlink() && meta.is_file();
        if !is_regular_nofollow(&r_meta) || !is_regular_nofollow(&m_meta) {
            return Err(crate::BackupError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing symlink or non-regular snapshot metadata file",
            )));
        }
        let receipt_bytes = medical_security::secure_fs::read_file_nofollow(&direct_receipt)?;
        let receipt: snapshot::SnapshotReceipt = serde_json::from_slice(&receipt_bytes)?;
        let manifest_bytes = medical_security::secure_fs::read_file_nofollow(&direct_manifest)?;
        let summary = summarize_snapshot_metadata(&receipt, &manifest_bytes, wrapping_key)?;
        return Ok(RestoreSourcePreview {
            source_kind: RestoreSourceKind::SnapshotDir,
            snapshots: vec![summary],
            skipped_snapshots: Vec::new(),
            has_unorderable_skipped: false,
        });
    }

    let scan = crate::store::scan_folder_snapshot_entries(source_path)?;
    if scan.valid.is_empty() && scan.damaged.is_empty() {
        return Err(crate::BackupError::Verification(
            "no completed FerriScribe backups were found in that folder".into(),
        ));
    }
    let has_unorderable_skipped = !scan.damaged.is_empty();
    let mut skipped_snapshots: Vec<UnreadableSnapshotSummary> = scan
        .damaged
        .into_iter()
        .map(|d| UnreadableSnapshotSummary {
            snapshot_id: d.snapshot_id,
            created_at: None,
            reason: d.reason.to_string(),
        })
        .collect();

    let mut snapshots = Vec::with_capacity(scan.valid.len());
    let mut representative_verification_err: Option<crate::BackupError> = None;
    let mut representative_other_err: Option<crate::BackupError> = None;
    for (dir, receipt) in scan.valid {
        let inspect_res =
            medical_security::secure_fs::read_file_nofollow(&dir.join(snapshot::MANIFEST_FILE))
                .map_err(crate::BackupError::from)
                .and_then(|manifest_bytes| {
                    summarize_snapshot_metadata(&receipt, &manifest_bytes, wrapping_key)
                });
        match inspect_res {
            Ok(summary) => snapshots.push(summary),
            Err(err) => {
                skipped_snapshots.push(UnreadableSnapshotSummary {
                    snapshot_id: receipt.snapshot_id,
                    created_at: Some(receipt.created_at),
                    reason: classify_unreadable_snapshot_reason(&err).to_string(),
                });
                if matches!(err, crate::BackupError::Verification(_)) {
                    if representative_verification_err.is_none() {
                        representative_verification_err = Some(err);
                    }
                } else if representative_other_err.is_none() {
                    representative_other_err = Some(err);
                }
            }
        }
    }
    if snapshots.is_empty() {
        return Err(representative_verification_err
            .or(representative_other_err)
            .unwrap_or_else(|| {
                crate::BackupError::Verification(
                    "no readable backups could be unlocked in that folder".into(),
                )
            }));
    }
    Ok(RestoreSourcePreview {
        source_kind: RestoreSourceKind::FolderStore,
        snapshots,
        skipped_snapshots,
        has_unorderable_skipped,
    })
}

/// Summary of a completed coordinator restore (CLI prints this AFTER
/// final verification — never an ordinary-success line before the final
/// actual validation).
#[derive(Debug)]
pub struct RestoreSummary {
    pub snapshot_id: String,
    pub files_restored: u64,
    pub recording_files: u64,
    pub db_key_recovered: bool,
    pub remapped: u64,
    pub qualification: String,
    /// True when a legacy snapshot carried a machine-bound `config/keys.json`
    /// that could not be decrypted on this destination and was therefore
    /// omitted so `KeyStorage` boots cleanly without AES-GCM corruption.
    pub keystore_skipped: bool,
    /// True when the restored DB carried a custom `app_config.storage_path`
    /// that was reset to `None` so restored audio matches `<dest>/recordings`.
    pub storage_path_reset: bool,
}

/// Restore a snapshot through the FamilyTransition coordinator for safe,
/// journaled placement with late-writer detection, conditional rollback,
/// and protected key commitment (D1–D7).
///
/// Flow:
/// 1. D5 live-directory gate: live key installation requires the injected
///    resolver to positively confirm the canonical live directory.
/// 2. Acquire ExclusiveMaintenance lease.
/// 3. D5 destination permission: refuse a non-empty destination without
///    `replace_dest` BEFORE any bind/preserve/mutation.
/// 4. Create FamilyTransition::begin(SnapshotRestore).
/// 5. bind_destination + preserve_original.
/// 6. Extract payloads to staging (extract_payloads).
/// 7. Verify staged tree (key/schema/integrity BEFORE placement).
/// 8. record_replacement_member + mark_replacement_verified.
/// 9. park_and_place (identity-checked swap with late-writer guard).
/// 10. remap_audio_bindings (final dest).
/// 11. commit_keys (if live-key install requested; Skip NEVER touches any
///     secret-store account).
/// 12. final_verify.
pub async fn restore_with_transition(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    dest: &Path,
    key_mode: snapshot::KeyInstall,
    replace_dest: bool,
    resolver: &(dyn Fn(&Path) -> Result<bool, String> + Sync),
) -> BackupResult<RestoreSummary> {
    restore_with_transition_hooked(
        snapshot_dir,
        wrapping_key,
        dest,
        key_mode,
        replace_dest,
        resolver,
        &RestoreFaultHooks::none(),
    )
    .await
}

/// Deterministic fault hooks for acceptance tests (Q8/Q11): corrupt the
/// staged tree AFTER extraction and BEFORE staged verification so the
/// caller-level refusal-before-placement path is exercised with the
/// CORRECT key (Q4 covers wrong keys at the verifier; this covers the
/// caller's promotion gate). Production callers use
/// [`restore_with_transition`] above, which passes `RestoreFaultHooks::none()`.
/// Test-only seams stay demonstrably isolated: hooks only mutate files
/// inside the operation's own staging directory — never secret stores,
/// live directories, or paths outside the transition.
#[derive(Debug, Clone, Default)]
pub struct RestoreFaultHooks {
    /// Flip ciphertext in the middle of the staged `medical.db` after
    /// extraction so staged verification fails despite the correct key.
    pub corrupt_staged_db: bool,
}

impl RestoreFaultHooks {
    pub fn none() -> Self {
        Self::default()
    }
}

/// The production restore flow with explicit fault hooks (see
/// [`RestoreFaultHooks`]); identical to [`restore_with_transition`]
/// otherwise.
pub async fn restore_with_transition_hooked(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    dest: &Path,
    key_mode: snapshot::KeyInstall,
    replace_dest: bool,
    resolver: &(dyn Fn(&Path) -> Result<bool, String> + Sync),
    hooks: &RestoreFaultHooks,
) -> BackupResult<RestoreSummary> {
    restore_with_transition_inner(
        snapshot_dir,
        wrapping_key,
        dest,
        key_mode,
        replace_dest,
        resolver,
        hooks,
        false,
        |_d, _k, _s| {
            Ok(RestoreAdmissionDecision {
                replace_dest,
                key_mode,
            })
        },
    )
    .await
}

/// Lease-bound restore entry point: acquires `ExclusiveMaintenance` on `dest`,
/// inspects the live destination and keychain `PRIMARY_ACCOUNT` under the held
/// lease, and invokes `admission` BEFORE any bind/preserve/mutation. Used by
/// the GUI restore flow so destination/keychain changes between preview and
/// execute can never bypass replacement consent.
#[allow(clippy::too_many_arguments)]
pub async fn restore_with_transition_with_admission<F>(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    dest: &Path,
    default_key_mode: snapshot::KeyInstall,
    default_replace_dest: bool,
    resolver: &(dyn Fn(&Path) -> Result<bool, String> + Sync),
    hooks: &RestoreFaultHooks,
    admission: F,
) -> BackupResult<RestoreSummary>
where
    F: FnOnce(
        &Path,
        Option<[u8; 32]>,
        LiveDestinationState,
    ) -> BackupResult<RestoreAdmissionDecision>,
{
    restore_with_transition_inner(
        snapshot_dir,
        wrapping_key,
        dest,
        default_key_mode,
        default_replace_dest,
        resolver,
        hooks,
        true,
        admission,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn restore_with_transition_inner<F>(
    snapshot_dir: &Path,
    wrapping_key: &[u8; 32],
    dest: &Path,
    initial_key_mode: snapshot::KeyInstall,
    _initial_replace_dest: bool,
    resolver: &(dyn Fn(&Path) -> Result<bool, String> + Sync),
    hooks: &RestoreFaultHooks,
    run_admission: bool,
    admission: F,
) -> BackupResult<RestoreSummary>
where
    F: FnOnce(
        &Path,
        Option<[u8; 32]>,
        LiveDestinationState,
    ) -> BackupResult<RestoreAdmissionDecision>,
{
    // D5: live key installation requires explicit canonical-live
    // directory confirmation.
    if initial_key_mode != snapshot::KeyInstall::Skip {
        let is_live = resolver(dest)
            .map_err(|e| crate::BackupError::Setup(format!("live directory check failed: {e}")))?;
        if !is_live {
            return Err(crate::BackupError::Setup(format!(
                "--install-live-key requires a canonical live data directory dest;\n\
                 the dest {dest:?} is not the live directory.\n\
                 Use a backup-key escrow for a non-live destination."
            )));
        }
    }

    // 2. ExclusiveMaintenance lease — the app sidecar holds this for
    // the duration of the restore. Prevents concurrent app access.
    let _lease = try_acquire_exclusive(dest, LeaseMode::ExclusiveMaintenance).map_err(|e| {
        let path = dest.display();
        crate::BackupError::Setup(format!(
            "FerriScribe is currently running or another maintenance operation is active — \
             quit FerriScribe first and try again (cannot acquire maintenance lease on {path}: {e})"
        ))
    })?;
    let canonical_dest = std::fs::canonicalize(dest).map_err(|e| {
        crate::BackupError::Setup(format!(
            "cannot canonicalize destination {}: {e}",
            dest.display()
        ))
    })?;

    // 3a. Capture `primary_at_admission` BEFORE any extraction/placement so
    //     `commit_keys` verifies admission-to-commit generation integrity.
    //     KeyInstall::Skip without lease-bound admission performs ZERO
    //     secret-store accesses (D5/D6 counting-keychain contract).
    let primary_account = medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT;
    let mut primary_at_admission =
        if run_admission || initial_key_mode != snapshot::KeyInstall::Skip {
            let store = KeychainTransitionStore;
            Some(
                store
                    .secret_get(primary_account)
                    .map_err(|e| crate::BackupError::Setup(format!("keychain read: {e}")))?,
            )
        } else {
            None
        };

    // 3b. Lease-bound admission hook (when requested): revalidates live
    //     destination contents AND residual keychain key under the held lease
    //     before any bind/preserve/mutation.
    let decision = if run_admission {
        let live_state = inspect_live_destination(dest, primary_at_admission.flatten());
        admission(dest, primary_at_admission.flatten(), live_state)?
    } else {
        admission(dest, None, LiveDestinationState::Empty)?
    };
    let replace_dest = decision.replace_dest;
    let key_mode = decision.key_mode;

    if key_mode != snapshot::KeyInstall::Skip && initial_key_mode == snapshot::KeyInstall::Skip {
        let is_live = resolver(dest)
            .map_err(|e| crate::BackupError::Setup(format!("live directory check failed: {e}")))?;
        if !is_live {
            return Err(crate::BackupError::Setup(format!(
                "--install-live-key requires a canonical live data directory dest;\n\
                 the dest {dest:?} is not the live directory.\n\
                 Use a backup-key escrow for a non-live destination."
            )));
        }
        if primary_at_admission.is_none() {
            let store = KeychainTransitionStore;
            primary_at_admission = Some(
                store
                    .secret_get(primary_account)
                    .map_err(|e| crate::BackupError::Setup(format!("keychain read: {e}")))?,
            );
        }
    }

    // D5: --replace-destination is the ONLY permission to restore into a
    // non-empty/closed destination. Without it, refuse BEFORE any
    // bind/preserve/mutation (the flag is independent of key intent).
    if !replace_dest {
        let has_db = dest.join("medical.db").exists();
        let has_entries = std::fs::read_dir(dest)
            .map_err(|e| crate::BackupError::Setup(format!("check dest entries: {e}")))?
            .flatten()
            .any(|entry| {
                let name = entry.file_name();
                // The coordinator's own control paths + lock file do not
                // count as destination contents.
                !is_control_entry_name(&name.to_string_lossy())
            });
        if has_db || has_entries {
            return Err(crate::BackupError::Setup(
                "destination is not empty; use --replace-destination to allow restoring into \
                 a non-empty directory (this permission is independent of --install-live-key)"
                    .into(),
            ));
        }
    }

    // 4. Create the FamilyTransition operation.
    let mut transition =
        FamilyTransition::begin(dest, TransitionKind::SnapshotRestore).map_err(|e| {
            crate::BackupError::Setup(format!("cannot begin snapshot restore transition: {e}"))
        })?;

    // 5. Extract payloads into the operation's staging area BEFORE binding
    //    destination members so we know every manifest target path too.
    let staging = transition.replacement_dir();
    let extraction =
        snapshot::extract_payloads(snapshot_dir, wrapping_key, &staging).map_err(|e| {
            let msg = format!("extraction failed: {e}");
            transition.mark_needs_reconciliation(&msg);
            e
        })?;

    // 5b. Pre-check key install requirements & KeyCommitPolicy BEFORE any
    //     destructive parking/placement so a differing live key under
    //     `if-absent-or-equal` refuses without touching `dest`.
    let db_key = extraction.db_key;
    if key_mode != snapshot::KeyInstall::Skip {
        let Some(ref recovered_key) = db_key else {
            let msg = "key install requested but no DB key recovered from snapshot";
            transition.mark_needs_reconciliation(msg);
            return Err(crate::BackupError::Verification(msg.into()));
        };
        if key_mode == snapshot::KeyInstall::IfAbsentOrEqual
            && let Some(Some(existing_key)) = primary_at_admission
            && existing_key != **recovered_key
        {
            let msg = "primary account holds a differing key; explicit overwrite not granted";
            transition.mark_needs_reconciliation(msg);
            return Err(crate::BackupError::Setup(msg.into()));
        }
    }

    // 5c. Guard against placing a legacy machine-bound `config/keys.json` onto
    //     a destination whose `(config/salt.bin, credential-store-key)` cannot
    //     decrypt it (clean machine or different computer). For `KeyInstall::Skip`
    //     (scratch/inspection restores), never touch the OS keychain (D5/D6).
    const KEYSTORE_REL_PATH: &str = "config/keys.json";
    let has_extracted_keystore = extraction
        .manifest
        .entries
        .iter()
        .any(|e| e.relative_path == KEYSTORE_REL_PATH);
    let keystore_skipped = if key_mode != snapshot::KeyInstall::Skip && has_extracted_keystore {
        verify_no_symlink_ancestors(dest, KEYSTORE_REL_PATH)?;
        let staged_keystore = staging.join(KEYSTORE_REL_PATH);
        let dest_config_dir = dest.join("config");
        if !medical_security::key_storage::can_decrypt_keystore_readonly(
            &dest_config_dir,
            &staged_keystore,
        ) {
            let _ = std::fs::remove_file(&staged_keystore);
            true
        } else {
            false
        }
    } else {
        false
    };

    // 6. Bind destination members (record what exists) and preserve originals.
    //    First verify that no existing intermediate parent directory component
    //    under `dest` for any manifest member being placed is a symlink (e.g.
    //    `dest/config` for `config/keys.json` or `dest/recordings` for
    //    `recordings/...`) so `park_and_place` can never traverse outside `dest`.
    //    Under `--replace-destination`, bind every existing file under
    //    `recordings/` plus any colliding manifest target actually being placed
    //    so `park_and_place` parks them cleanly before placing replacements.
    //    Never blanket-walk `config/` — that would park `config/salt.bin` and
    //    break same-machine `KeyStorage` decryption.
    {
        for entry in &extraction.manifest.entries {
            if entry.relative_path == snapshot::DB_KEY_ENTRY_PATH
                || (keystore_skipped && entry.relative_path == KEYSTORE_REL_PATH)
            {
                continue;
            }
            verify_no_symlink_ancestors(dest, &entry.relative_path)?;
        }
        let mut to_bind: Vec<(String, MemberRole)> = vec![
            ("medical.db".into(), MemberRole::Main),
            ("medical.db-wal".into(), MemberRole::Wal),
            ("medical.db-shm".into(), MemberRole::Shm),
        ];
        let mut seen: HashSet<String> = to_bind.iter().map(|(p, _)| p.clone()).collect();
        if replace_dest {
            collect_existing_subdir_members(
                dest,
                "recordings",
                MemberRole::Audio,
                &mut seen,
                &mut to_bind,
            )?;
            for entry in &extraction.manifest.entries {
                if entry.relative_path == snapshot::DB_KEY_ENTRY_PATH
                    || (keystore_skipped && entry.relative_path == KEYSTORE_REL_PATH)
                    || seen.contains(&entry.relative_path)
                {
                    continue;
                }
                let candidate = snapshot::safe_join(dest, &entry.relative_path)?;
                if std::fs::symlink_metadata(&candidate).is_ok() {
                    let role = if entry.relative_path == "medical.db" {
                        MemberRole::Main
                    } else if entry.relative_path.starts_with("recordings/") {
                        MemberRole::Audio
                    } else {
                        MemberRole::Other
                    };
                    seen.insert(entry.relative_path.clone());
                    to_bind.push((entry.relative_path.clone(), role));
                }
            }
        }
        let member_refs: Vec<(&str, MemberRole)> =
            to_bind.iter().map(|(p, r)| (p.as_str(), *r)).collect();
        transition
            .bind_destination(&member_refs)
            .map_err(|e| crate::BackupError::Setup(format!("bind destination: {e}")))?;
        transition
            .preserve_original()
            .map_err(|e| crate::BackupError::Setup(format!("preserve originals: {e}")))?;
    }

    // 6b. Q8/Q11 deterministic fault point: corrupt the staged DB after
    //     extraction, before remap and staged verification. No-op in production.
    if hooks.corrupt_staged_db {
        let staged_db = staging.join("medical.db");
        let mut bytes = std::fs::read(&staged_db)
            .map_err(|e| crate::BackupError::Setup(format!("fault hook read staged db: {e}")))?;
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x5A;
        std::fs::write(&staged_db, bytes)
            .map_err(|e| crate::BackupError::Setup(format!("fault hook write staged db: {e}")))?;
    }

    // 7. Remap audio bindings on the STAGED DB against canonical `dest`
    //    BEFORE staged verification, `record_replacement_member`, and
    //    `park_and_place`. That way the placed DB is never mutated in place
    //    and `rollback()` digest checks stay valid.
    let remap_outcome = if let Some(ref key) = db_key {
        snapshot::remap_audio_bindings_in_db(&staging, &canonical_dest, key, &extraction.manifest)
            .map_err(|e| {
            let msg = format!("staged audio remap failed: {e}");
            transition.mark_needs_reconciliation(&msg);
            crate::BackupError::Verification(msg)
        })?
    } else {
        snapshot::RemapOutcome::default()
    };
    let remapped = remap_outcome.remapped;
    let storage_path_reset = remap_outcome.storage_path_reset;

    // 7b. Verify the staged tree BEFORE marking verified (D3/D6/Q4):
    //     validate DB key, schema, integrity, FKs, payloads, audio on the
    //     exact remapped DB that will be placed.
    let restored_key = db_key
        .as_ref()
        .map(|k| zeroize::Zeroizing::new(**k))
        .unwrap_or_else(|| zeroize::Zeroizing::new([0u8; 32]));
    let staged_verification = snapshot::verify_restored_tree(
        &staging,
        wrapping_key,
        *restored_key,
        &extraction.manifest,
        &extraction.summary,
    );
    if !staged_verification.passed {
        transition.mark_needs_reconciliation(
            "staged verification failed before placement — data corruption or wrong key",
        );
        return Err(crate::BackupError::Verification(
            staged_verification.failures.join("; "),
        ));
    }

    // 8. Record replacement members from the staged data (after remap so
    //    `medical.db`'s recorded digest matches the exact placed bytes).
    for entry in &extraction.manifest.entries {
        if entry.relative_path == snapshot::DB_KEY_ENTRY_PATH
            || (keystore_skipped && entry.relative_path == KEYSTORE_REL_PATH)
        {
            continue; // extracted inline or skipped as undecryptable legacy keystore
        }
        let role = if entry.relative_path == "medical.db" {
            MemberRole::Main
        } else if entry.relative_path.starts_with("recordings/") {
            MemberRole::Audio
        } else {
            MemberRole::Other
        };
        transition
            .record_replacement_member(&entry.relative_path, role)
            .map_err(|e| crate::BackupError::Setup(format!("record replacement: {e}")))?;
    }
    transition
        .mark_replacement_verified()
        .map_err(|e| crate::BackupError::Setup(format!("mark verified: {e}")))?;

    // 9. Park originals, place replacements (late-writer check,
    //    unknown-member check inside). If placement fails after parking
    //    began, roll back so the original destination is restored.
    if let Err(e) = transition.park_and_place() {
        let msg = format!("park and place failed: {e}");
        if matches!(
            transition.stage(),
            Stage::OriginalParked
                | Stage::ReplacementPlaced
                | Stage::KeyCommitted
                | Stage::NeedsReconciliation
        ) {
            return match transition.rollback(Some(&msg)) {
                Ok(_) => Err(crate::BackupError::Setup(format!(
                    "{e}; original destination restored via rollback"
                ))),
                Err(rb) => Err(crate::BackupError::Setup(format!(
                    "{e}; rollback failed ({rb}) — retained for reconciliation"
                ))),
            };
        }
        transition.mark_needs_reconciliation(&msg);
        return Err(crate::BackupError::Setup(format!("{e}")));
    }

    // 10. Commit the recovered key into the OS keychain through the
    //     coordinator (D6 protected account lifecycle). `primary_at_admission`
    //     was captured in step 3b so any concurrent keychain mutation between
    //     admission and commit is rejected and triggers rollback. Skip NEVER
    //     touches any account.
    let store = KeychainTransitionStore;
    if key_mode != snapshot::KeyInstall::Skip {
        let key = db_key.as_ref().expect("checked before placement");
        let admitted = primary_at_admission.expect("captured at admission");
        let policy = match key_mode {
            snapshot::KeyInstall::Skip => KeyCommitPolicy::InstallIfAbsentOrEqual,
            snapshot::KeyInstall::IfAbsentOrEqual => KeyCommitPolicy::InstallIfAbsentOrEqual,
            snapshot::KeyInstall::Overwrite => KeyCommitPolicy::InstallOverwrite,
        };
        if let Err(e) =
            transition.commit_keys(&store, primary_account, admitted, admitted, **key, policy)
        {
            let msg = format!("key commit failed: {e}");
            return match transition.rollback_with_secrets(Some(&msg), &store, primary_account, None)
            {
                Ok(_) => Err(crate::BackupError::Setup(format!(
                    "{e}; original destination restored via rollback"
                ))),
                Err(rb) => Err(crate::BackupError::Setup(format!(
                    "{e}; rollback failed ({rb}) — retained for reconciliation"
                ))),
            };
        }
    }

    // 11. Final verify on the placed family. Roll back BOTH files and primary
    //     key state (with readback verification) on post-placement failure (#15).
    let final_verification = snapshot::verify_restored_tree(
        dest,
        wrapping_key,
        *restored_key,
        &extraction.manifest,
        &extraction.summary,
    );
    if !final_verification.passed {
        let failure_msg = final_verification.failures.join("; ");
        let _ = transition.final_verify(&|_| Err(failure_msg.clone()));
        let rb_res = if key_mode != snapshot::KeyInstall::Skip {
            transition.rollback_with_secrets(Some(&failure_msg), &store, primary_account, None)
        } else {
            transition.rollback(Some(&failure_msg))
        };
        if let Err(rb) = rb_res {
            return Err(crate::BackupError::Verification(format!(
                "{failure_msg}; rollback failed ({rb}) — retained for reconciliation"
            )));
        }
        return Err(crate::BackupError::Verification(failure_msg));
    }
    if let Err(e) = transition.final_verify(&|_| Ok(())) {
        let msg = format!("final verify journal: {e}");
        let _ = if key_mode != snapshot::KeyInstall::Skip {
            transition.rollback_with_secrets(Some(&msg), &store, primary_account, None)
        } else {
            transition.rollback(Some(&msg))
        };
        return Err(crate::BackupError::Setup(msg));
    }

    let files_restored = if keystore_skipped {
        extraction.files_restored.saturating_sub(1)
    } else {
        extraction.files_restored
    };
    tracing::info!(
        snapshot_id = %extraction.manifest.snapshot_id,
        files_restored = files_restored,
        recording_files = extraction.recording_files,
        db_key_recovered = db_key.is_some(),
        remapped = remapped,
        keystore_skipped = keystore_skipped,
        storage_path_reset = storage_path_reset,
        "coordinator restore complete"
    );
    Ok(RestoreSummary {
        snapshot_id: extraction.manifest.snapshot_id.clone(),
        files_restored,
        recording_files: extraction.recording_files,
        db_key_recovered: db_key.is_some(),
        remapped,
        qualification: staged_verification.qualification.clone(),
        keystore_skipped,
        storage_path_reset,
    })
}

/// Verify via `symlink_metadata` that no existing intermediate parent
/// directory component of `relative_path` under `dest` is a symlink (and
/// that every existing intermediate component is a real directory). Called
/// before binding/placing manifest members so `park_and_place` can never
/// follow a symlinked subdirectory (such as `dest/config` or
/// `dest/recordings`) and write outside `dest`.
fn verify_no_symlink_ancestors(dest: &Path, relative_path: &str) -> BackupResult<()> {
    let full = snapshot::safe_join(dest, relative_path)?;
    let rel = full.strip_prefix(dest).map_err(|_| {
        crate::BackupError::Setup("manifest target path escapes destination".into())
    })?;
    let mut cur = dest.to_path_buf();
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            match comp {
                Component::Normal(name) => {
                    cur.push(name);
                    match std::fs::symlink_metadata(&cur) {
                        Ok(meta) => {
                            if meta.file_type().is_symlink() {
                                return Err(crate::BackupError::Setup(
                                    "refusing symlink destination parent directory".into(),
                                ));
                            }
                            if !meta.is_dir() {
                                return Err(crate::BackupError::Setup(
                                    "destination parent path is not a directory".into(),
                                ));
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            break;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                Component::CurDir => {}
                _ => {
                    return Err(crate::BackupError::Setup(
                        "manifest target contains disallowed path component".into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Recursively collect existing non-directory members under `dest/<subdir>`
/// as forward-slash relative paths so `FamilyTransition::bind_destination`
/// preserves and parks them cleanly under `--replace-destination`.
fn collect_existing_subdir_members(
    dest: &Path,
    subdir: &str,
    role: MemberRole,
    seen: &mut HashSet<String>,
    out: &mut Vec<(String, MemberRole)>,
) -> BackupResult<()> {
    let root = dest.join(subdir);
    let meta = match std::fs::symlink_metadata(&root) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() {
        return Err(crate::BackupError::Setup(format!(
            "refusing symlink destination subdirectory {subdir}"
        )));
    }
    if !meta.is_dir() {
        if seen.insert(subdir.to_string()) {
            out.push((subdir.to_string(), role));
        }
        return Ok(());
    }
    let mut stack: Vec<(PathBuf, String)> = vec![(root, subdir.to_string())];
    while let Some((dir, rel_prefix)) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("{rel_prefix}/{name}");
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push((path, rel));
            } else if seen.insert(rel.clone()) {
                out.push((rel, role));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coverage::BackupScope;
    use crate::snapshot::{BuildOptions, StagingMode};
    use medical_db::ownership::LeaseMode;
    use medical_security::keychain::{
        SecretProvider, TestProvider, get_db_key, serial_test_lock, with_test_provider,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// G1 evidence standard: zero secret accesses are proven with a
    /// COUNTING SENTINEL delegating to a NON-empty provider (a real key
    /// IS available, so any access would observably return it) — never
    /// with a `None` from an empty provider.
    struct CountingProvider {
        inner: TestProvider,
        reads: Arc<AtomicUsize>,
        writes: Arc<AtomicUsize>,
        deletes: Arc<AtomicUsize>,
    }

    impl SecretProvider for CountingProvider {
        fn get_secret(
            &self,
            account: &str,
        ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.get_secret(account)
        }
        fn set_secret(
            &self,
            account: &str,
            key: [u8; 32],
        ) -> medical_security::keychain::KeychainResult<()> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.inner.set_secret(account, key)
        }
        fn delete_secret(&self, account: &str) -> medical_security::keychain::KeychainResult<()> {
            self.deletes.fetch_add(1, Ordering::SeqCst);
            self.inner.delete_secret(account)
        }
    }

    fn counters() -> (Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        )
    }

    /// A minimal authentic v4 snapshot (migrated encrypted DB, no
    /// recordings → empty coverage) built through the PUBLIC build API
    /// with a synthetic source. Returns (keep-alive tempdirs, snapshot
    /// dir, wrapping key, db key).
    fn empty_v4_snapshot() -> (
        (tempfile::TempDir, tempfile::TempDir),
        std::path::PathBuf,
        [u8; 32],
        [u8; 32],
    ) {
        v4_snapshot_from_source(|_| {})
    }

    /// `empty_v4_snapshot` with a hook that mutates the SOURCE tree after
    /// the fixture DB is created but BEFORE the snapshot is built. Used by
    /// the Q4 caller-level corruption test: `build_snapshot_v4` copies and
    /// snapshot-encrypts the DB bytes without opening them, so a
    /// SQLCipher-unopenable source still builds — and must then be refused
    /// by STAGED VERIFICATION at restore time, before any placement.
    fn v4_snapshot_from_source(
        mutate_source: impl FnOnce(&Path),
    ) -> (
        (tempfile::TempDir, tempfile::TempDir),
        std::path::PathBuf,
        [u8; 32],
        [u8; 32],
    ) {
        let src = tempfile::tempdir().expect("src tempdir");
        let db_key = [0xA5u8; 32];
        let wrapping = [0xB6u8; 32];
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        std::fs::create_dir_all(&recordings).expect("recordings dir");
        drop(
            medical_db::Database::open(&db_path, Some(db_key))
                .expect("create migrated encrypted fixture DB"),
        );
        mutate_source(src.path());
        let dest = tempfile::tempdir().expect("snapshot dest tempdir");
        let lease = medical_db::ownership::try_acquire_exclusive(src.path(), LeaseMode::AppOwner)
            .expect("source AppOwner lease");
        let receipt = crate::snapshot::build_snapshot(
            &BuildOptions {
                db_path,
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: dest.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: StagingMode::PrivateCopy,
                scope: BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("build v4 snapshot");
        let snap_dir = dest.path().join(&receipt.snapshot_id);
        ((src, dest), snap_dir, wrapping, db_key)
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime")
            .block_on(fut)
    }

    fn open_with_key(db: &Path, key: [u8; 32]) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(db).expect("open restored DB");
        medical_db::encryption::apply_pragma_key(&conn, &key).expect("apply recovered key");
        conn
    }

    /// Q1(a)/Q5/Q6: alternate-destination restore with default Skip key
    /// mode performs ZERO DB-key provider reads/writes/deletes — proven
    /// by a counting sentinel around a NON-empty provider. On the sealed
    /// 40aa baseline this test REDs (the pre-D5 CLI implicitly consulted
    /// the live DB key for alternate destinations; the sentinel counts
    /// the access). The resolver is never consulted for Skip.
    #[test]
    fn q1a_alternate_dest_skip_restore_zero_provider_accesses() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                // Skip must never consult the live-directory resolver.
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("Skip restore into a fresh alternate dest succeeds");

        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "Q1(a)/Q5: alternate-dest Skip restore performed ZERO provider reads"
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "Q5: ZERO provider writes (incl. protected accounts)"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "Q5: ZERO provider deletes"
        );

        // The restored DB opens with the recovered key.
        let conn = open_with_key(&dest.path().join("medical.db"), db_key);
        let _: i64 = conn
            .query_row("SELECT 1", [], |r| r.get(0))
            .expect("recovered key opens the restored DB");
    }

    /// Q5/Q7/Q1(b): Skip + --replace-destination into a NON-empty
    /// destination with stale sidecars parks the old family coherently
    /// (no mixed family), preserves the original bytes under the
    /// operation directory, still performs ZERO provider accesses, and
    /// the placed DB opens with the recovered key.
    #[test]
    fn q5_skip_replace_into_non_empty_dest_zero_accesses_and_coherent_parking() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");
        let old_db = b"previous family medical.db bytes".to_vec();
        std::fs::write(dest.path().join("medical.db"), &old_db).expect("old db");
        std::fs::write(dest.path().join("medical.db-wal"), b"stale wal").expect("stale wal");
        std::fs::write(dest.path().join("medical.db-shm"), b"stale shm").expect("stale shm");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                true,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("Skip+replace restore into a non-empty dest succeeds");

        assert_eq!(reads.load(Ordering::SeqCst), 0, "ZERO reads (Skip+replace)");
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "ZERO writes (Skip+replace)"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "ZERO deletes (Skip+replace)"
        );

        // No stale sidecars remain beside the placed family (never a
        // mixed old-WAL/new-main family), and the placed DB opens.
        assert!(
            !dest.path().join("medical.db-wal").exists(),
            "Q1(b)/D4: stale WAL must not survive beside the placed family"
        );
        assert!(
            !dest.path().join("medical.db-shm").exists(),
            "Q1(b)/D4: stale SHM must not survive beside the placed family"
        );
        let conn = open_with_key(&dest.path().join("medical.db"), db_key);
        let _: i64 = conn
            .query_row("SELECT 1", [], |r| r.get(0))
            .expect("recovered key opens the placed DB");

        // The replaced original family is preserved byte-identically
        // under the operation's original/ directory (D7).
        let transitions = dest
            .path()
            .join(medical_db::family_transition::TRANSITIONS_DIR_NAME);
        let mut preserved: Option<Vec<u8>> = None;
        for entry in std::fs::read_dir(&transitions)
            .expect("transitions dir")
            .flatten()
        {
            let orig = entry.path().join("original").join("medical.db");
            if orig.is_file() {
                preserved = Some(std::fs::read(&orig).expect("preserved original"));
            }
        }
        assert_eq!(
            preserved,
            Some(old_db),
            "the replaced family's original bytes must be retained under the operation dir"
        );
    }

    /// Q7/D5: a non-empty destination WITHOUT --replace-destination is
    /// refused BEFORE any coordinator work — original untouched, stale
    /// sidecars untouched, zero provider accesses, no transition
    /// directory created.
    #[test]
    fn q7_non_empty_dest_refused_without_replace_before_any_effect() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, _db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");
        let old_db = b"must remain untouched".to_vec();
        std::fs::write(dest.path().join("medical.db"), &old_db).expect("old db");
        std::fs::write(dest.path().join("medical.db-wal"), b"stale wal").expect("stale wal");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted".into()),
            ))
        })
        .expect_err("non-empty dest without permission must refuse");
        assert!(
            err.to_string().contains("destination is not empty"),
            "refusal must name the permission: {err}"
        );

        assert_eq!(reads.load(Ordering::SeqCst), 0, "ZERO reads on refusal");
        assert_eq!(writes.load(Ordering::SeqCst), 0, "ZERO writes on refusal");
        assert_eq!(deletes.load(Ordering::SeqCst), 0, "ZERO deletes on refusal");
        assert_eq!(
            std::fs::read(dest.path().join("medical.db")).unwrap(),
            old_db,
            "original DB untouched"
        );
        assert!(
            dest.path().join("medical.db-wal").exists(),
            "stale sidecar untouched on refusal"
        );
        assert!(
            !dest
                .path()
                .join(medical_db::family_transition::TRANSITIONS_DIR_NAME)
                .exists(),
            "no transition directory may be created by a refused restore"
        );
    }

    /// Full logical dump of an encrypted DB: schema + every table's
    /// complete rows (including FTS shadow tables), as canonical text.
    /// Used by the Q4 corruption-site regressions to prove content
    /// equivalence between restored and reference databases.
    fn logical_dump(db: &Path, key: [u8; 32]) -> String {
        let conn = rusqlite::Connection::open(db).expect("open");
        medical_db::encryption::apply_pragma_key(&conn, &key).expect("key");
        let mut dump = String::new();
        let mut stmt = conn
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY name")
            .expect("master");
        let mut rows = stmt.query([]).expect("qm");
        while let Some(row) = rows.next().expect("rm") {
            for c in 0..4 {
                dump.push_str(&format!(
                    "{:?}\u{1}",
                    row.get::<_, rusqlite::types::Value>(c).expect("c")
                ));
            }
            dump.push('\n');
        }
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .expect("tables");
        let mut rows = stmt.query([]).expect("qt");
        let mut tables: Vec<String> = Vec::new();
        while let Some(row) = rows.next().expect("rt") {
            tables.push(row.get::<_, String>(0).expect("n"));
        }
        for t in &tables {
            let mut stmt = conn
                .prepare(&format!("SELECT * FROM \"{t}\" ORDER BY 1"))
                .expect("tab");
            let ncols = stmt.column_count();
            let mut rows = stmt.query([]).expect("qt2");
            while let Some(row) = rows.next().expect("rt2") {
                for c in 0..ncols {
                    dump.push_str(&format!(
                        "{:?}\u{1}",
                        row.get::<_, rusqlite::types::Value>(c).expect("v")
                    ));
                }
                dump.push('\n');
            }
        }
        dump
    }

    /// Fallible variant of [`v4_snapshot_from_source`]: returns
    /// `Err(build error)` instead of panicking when `build_snapshot`
    /// refuses the (corrupted) source, so tests can assert the refusal.
    type BuildOutcome = (
        tempfile::TempDir,
        Result<(std::path::PathBuf, [u8; 32], [u8; 32]), String>,
    );

    fn try_v4_snapshot_from_source(
        seed_bytes: &[u8],
        mutate_source: impl FnOnce(&Path),
    ) -> BuildOutcome {
        let src = tempfile::tempdir().expect("src tempdir");
        let db_key = [0xA5u8; 32];
        let wrapping = [0xB6u8; 32];
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        std::fs::create_dir_all(&recordings).expect("recordings dir");
        // Seed from EXACT bytes so reference and mutated builds share
        // one fixture (schema_version.applied_at wall-clock rows must
        // not make logical dumps incomparable between the two).
        std::fs::write(&db_path, seed_bytes).expect("seed fixture bytes");
        mutate_source(src.path());
        let dest = tempfile::tempdir().expect("snapshot dest tempdir");
        let lease = medical_db::ownership::try_acquire_exclusive(src.path(), LeaseMode::AppOwner)
            .expect("source AppOwner lease");
        match crate::snapshot::build_snapshot(
            &BuildOptions {
                db_path: db_path.clone(),
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: dest.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: StagingMode::PrivateCopy,
                scope: BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        ) {
            Ok(receipt) => {
                let snap_dir = dest.path().join(&receipt.snapshot_id);
                (dest, Ok((snap_dir, wrapping, db_key)))
            }
            Err(e) => (dest, Err(e.to_string())),
        }
    }

    /// Q4 corruption-site disposition (run1847 lead, RESOLVED):
    ///
    /// `build_snapshot_v4` does NOT copy the source DB bytes — it opens
    /// the source with the key, pre-flights `sqlite_master`, and captures
    /// via `VACUUM INTO` (medical_db::snapshot_db_to). A per-page scan of
    /// the encrypted fixture (69 pages, /tmp/q4-probe3 + OPS raw) proved:
    ///
    /// - Corrupting ~half of all pages (content-bearing structures) makes
    ///   `VACUUM INTO` FAIL — the corrupted source is REFUSED AT BUILD
    ///   ("database disk image is malformed"); no snapshot is produced.
    /// - Corrupting the remaining pages (rebuildable structures) yields a
    ///   snapshot whose DB's full logical dump (schema + every table,
    ///   incl. FTS shadows) is EXACTLY EQUAL to the uncorrupted
    ///   reference — VACUUM repairs by rebuild with zero divergence.
    /// - Direct-open `PRAGMA integrity_check` fails for EVERY mutated
    ///   page, so `verify_restored_tree`'s integrity gate catches any
    ///   corruption that could exist in an extracted staging DB.
    ///
    /// Therefore the run1847 observation ("restore_with_transition
    /// ACCEPTED a mid-file-corrupted source DB") was CORRECT behavior,
    /// not a staged-verification gap: the corrupted bytes never entered
    /// the snapshot artifact. The acceptance property this test pins is
    /// the invariant that holds for EVERY site: a corrupted source
    /// either refuses at build, or restores to content identical to the
    /// pristine reference — it can NEVER restore divergent content.
    #[test]
    fn q4_corrupt_source_either_refused_at_build_or_restores_pristine_content() {
        let _guard = serial_test_lock();
        let db_key = [0xA5u8; 32];
        // ONE pristine fixture: the reference build and every corrupted
        // site build derive from these EXACT bytes, so wall-clock
        // schema_version.applied_at rows cannot make dumps diverge.
        let pristine_bytes = {
            let t = tempfile::tempdir().expect("fixture tmp");
            let db = t.path().join("medical.db");
            drop(medical_db::Database::open(&db, Some(db_key)).expect("fixture"));
            std::fs::read(&db).expect("fixture bytes")
        };
        let file_len = pristine_bytes.len();
        assert!(file_len >= 8192, "fixture must have multiple pages");

        // Reference: snapshot of the UNmutated bytes, restored, dumped.
        let (_keep_ref, ref_outcome) = try_v4_snapshot_from_source(&pristine_bytes, |_| {});
        let (snap, wrapping) = match ref_outcome {
            Ok((s, w, _)) => (s, w),
            Err(e) => panic!("pristine source must build: {e}"),
        };
        let ref_dest = tempfile::tempdir().expect("ref dest");
        let summary = with_test_provider(TestProvider::empty(), || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                ref_dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("pristine reference restore");
        assert_eq!(summary.qualification, "DEVICE");
        let reference_dump = logical_dump(&ref_dest.path().join("medical.db"), db_key);

        // Probe a representative site set: header page content area,
        // first data page, exact run1847 mid-file site, 3/4 point, and
        // the last page. For each: build must refuse, or the restored
        // content must equal the pristine reference exactly.
        let sites: Vec<(usize, &str)> = vec![
            (100, "header-page content area"),
            (4096, "page 2 start"),
            (file_len / 2, "exact run1847 mid-file site"),
            (file_len * 3 / 4, "three-quarter site"),
            (file_len - 4096, "last page start"),
        ];

        let mut refused_at_build = 0usize;
        let mut restored_equal = 0usize;
        for &(off, label) in &sites {
            let (_keep, outcome) = try_v4_snapshot_from_source(&pristine_bytes, |src| {
                let db = src.join("medical.db");
                let mut bytes = std::fs::read(&db).expect("read fixture db");
                assert!(off + 64 <= bytes.len(), "site within file");
                for b in &mut bytes[off..off + 64] {
                    *b ^= 0x5A;
                }
                std::fs::write(&db, bytes).expect("write mutated db");
            });
            match outcome {
                Err(build_err) => {
                    refused_at_build += 1;
                    // The refusal must be a real capture failure, not a
                    // spurious setup error (lease/IO).
                    assert!(
                        build_err.to_lowercase().contains("malformed")
                            || build_err.to_lowercase().contains("not a database")
                            || build_err.to_lowercase().contains("vacuum")
                            || build_err.to_lowercase().contains("sqlite"),
                        "build refusal for {label} must name the DB capture failure: {build_err}"
                    );
                }
                Ok((snap_dir, wrapping, db_key)) => {
                    // Rebuildable site: restore MUST succeed and the
                    // restored content MUST equal the pristine reference.
                    let dest = tempfile::tempdir().expect("dest");
                    let summary = with_test_provider(TestProvider::empty(), || {
                        block_on(restore_with_transition(
                            &snap_dir,
                            &wrapping,
                            dest.path(),
                            snapshot::KeyInstall::Skip,
                            false,
                            &|_d| Err("resolver must not be consulted for Skip".into()),
                        ))
                    })
                    .expect("rebuildable corruption site must restore cleanly");
                    assert_eq!(
                        summary.qualification, "DEVICE",
                        "rebuildable site {label} must verify DEVICE, not degraded"
                    );
                    let restored = logical_dump(&dest.path().join("medical.db"), db_key);
                    assert_eq!(
                        restored, reference_dump,
                        "Q4: corruption site {label} (off {off}) restored DIVERGENT content — \
                         a corrupted source must never restore data different from pristine"
                    );
                    restored_equal += 1;
                }
            }
        }
        // Both classes were exercised: at least one site refused at
        // build (live-content corruption caught at capture) and at least
        // one rebuilt content-identically (the run1847 mid-file class).
        assert!(
            refused_at_build >= 1,
            "expected at least one build-refused corruption site among {sites:?}"
        );
        assert!(
            restored_equal >= 1,
            "expected at least one rebuildable corruption site among {sites:?}"
        );
    }

    /// Q4 post-build tamper: corrupting the SNAPSHOT's stored DB payload
    /// (AEAD ciphertext) must be refused BEFORE any placement or key
    /// write — the extraction AEAD fails, the coordinator marks
    /// needs-reconciliation, and the destination keeps no medical.db.
    #[test]
    fn q4_snapshot_payload_tamper_refused_before_placement_and_key_write() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, _db_key) = empty_v4_snapshot();

        // Corrupt the largest payload blob — the encrypted medical.db
        // (the fixture has no recordings, so the DB dominates).
        let payload_dir = snap.join("payload");
        assert!(payload_dir.is_dir(), "snapshot payload dir");
        let mut blobs: Vec<_> = std::fs::read_dir(&payload_dir)
            .expect("readdir payload")
            .flatten()
            .map(|e| (e.metadata().map(|m| m.len()).unwrap_or(0), e.path()))
            .collect();
        blobs.sort_by_key(|(len, _)| std::cmp::Reverse(*len));
        let (len, target) = blobs[0].clone();
        assert!(len > 8192, "largest blob is the DB ciphertext");
        let mut bytes = std::fs::read(&target).expect("read blob");
        let mid = bytes.len() / 2;
        for b in &mut bytes[mid..mid + 64] {
            *b ^= 0x5A;
        }
        std::fs::write(&target, bytes).expect("write tampered blob");

        let dest = tempfile::tempdir().expect("dest");
        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect_err("tampered snapshot payload must be refused");
        assert!(
            err.to_string().to_lowercase().contains("extract")
                || err.to_string().to_lowercase().contains("decrypt")
                || err.to_string().to_lowercase().contains("verif"),
            "refusal must name the payload failure: {err}"
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "ZERO key writes on refusal"
        );
        assert_eq!(deletes.load(Ordering::SeqCst), 0, "ZERO deletes on refusal");
        assert!(
            !dest.path().join("medical.db").exists(),
            "no placement — destination must NOT receive a DB from a tampered snapshot"
        );
    }

    /// Q6/D5 sentinel: --install-live-key on a NON-live destination is
    /// refused BEFORE the lease, any coordinator work, or ANY secret
    /// access (counting sentinel zero), destination untouched.
    #[test]
    fn q6_live_key_install_refused_for_non_live_dest_before_sideeffects() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, _db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|_d| Ok(false), // resolver: NOT the live directory
            ))
        })
        .expect_err("live-key install into a non-live dest must refuse");
        assert!(
            err.to_string().contains("not the live directory"),
            "refusal must name the live-directory requirement: {err}"
        );

        assert_eq!(reads.load(Ordering::SeqCst), 0, "ZERO reads before refusal");
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "ZERO writes before refusal"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "ZERO deletes before refusal"
        );
        assert!(
            dest.path().read_dir().expect("dest readable").count() == 0,
            "destination untouched"
        );
    }

    /// Q10 at the CLI coordinator flow: live install with an ABSENT
    /// primary installs the recovered key (IfAbsentOrEqual) and reads it
    /// back; a second restore with Overwrite replaces a DIFFERENT
    /// existing primary. Both legs run against a live-confirmed
    /// synthetic destination with a counting provider.
    #[test]
    fn q10_live_install_if_absent_then_overwrite_at_coordinator_flow() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest1 = tempfile::tempdir().expect("live dest 1");
        let dest2 = tempfile::tempdir().expect("live dest 2");

        // Leg 1: absent primary + IfAbsentOrEqual → installed + read back.
        {
            let (reads, _w, _d) = counters();
            let provider = CountingProvider {
                inner: TestProvider::empty(),
                reads: reads.clone(),
                writes: Arc::new(AtomicUsize::new(0)),
                deletes: Arc::new(AtomicUsize::new(0)),
            };
            let installed = with_test_provider(provider, || {
                let out = block_on(restore_with_transition(
                    &snap,
                    &wrapping,
                    dest1.path(),
                    snapshot::KeyInstall::IfAbsentOrEqual,
                    false,
                    &|_d| Ok(true),
                ))
                .expect("live install (absent) succeeds");
                // Inside the provider scope: the primary now holds the
                // recovered key (installed AND read back by commit_keys).
                assert_eq!(
                    get_db_key().expect("primary after install"),
                    Some(db_key),
                    "recovered key installed as the live primary and read back"
                );
                out
            });
            let _ = installed;
            assert!(
                reads.load(Ordering::SeqCst) > 0,
                "the install path reads the primary (admission + generation recheck + readback)"
            );
        }

        // Leg 2: DIFFERENT existing primary + Overwrite → replaced by the
        // recovered key under explicit authority.
        {
            let provider = CountingProvider {
                inner: TestProvider::fixed_db_key([0x99u8; 32]),
                reads: Arc::new(AtomicUsize::new(0)),
                writes: Arc::new(AtomicUsize::new(0)),
                deletes: Arc::new(AtomicUsize::new(0)),
            };
            with_test_provider(provider, || {
                block_on(restore_with_transition(
                    &snap,
                    &wrapping,
                    dest2.path(),
                    snapshot::KeyInstall::Overwrite,
                    false,
                    &|_d| Ok(true),
                ))
                .expect("live install (overwrite) succeeds");
                assert_eq!(
                    get_db_key().expect("primary after overwrite"),
                    Some(db_key),
                    "explicit Overwrite replaces a differing primary with the recovered key"
                );
            });
        }

        // Control: a differing existing primary + IfAbsentOrEqual REFUSES
        // (never silently clobbers) — before or after placement the
        // commit policy holds; the placed family is retained for
        // reconciliation.
        let dest3 = tempfile::tempdir().expect("live dest 3");
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x99u8; 32]),
            reads: Arc::new(AtomicUsize::new(0)),
            writes: Arc::new(AtomicUsize::new(0)),
            deletes: Arc::new(AtomicUsize::new(0)),
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest3.path(),
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|_d| Ok(true),
            ))
        })
        .expect_err("differing primary + absent-or-equal must refuse");
        assert!(
            err.to_string().contains("differing key")
                || err.to_string().contains("explicit overwrite not granted"),
            "refusal must name the differing-primary policy: {err}"
        );
        assert_eq!(
            with_test_provider(TestProvider::fixed_db_key([0x99u8; 32]), || {
                get_db_key().expect("primary unchanged")
            }),
            Some([0x99u8; 32]),
            "the refused commit must not mutate the existing primary"
        );
    }

    /// Q11(c)/Q4/D3: an INVALID staged family (mid-file corrupted staged
    /// DB with the CORRECT key) is refused by the ACTUAL caller BEFORE
    /// placement: no medical.db lands in the destination and ZERO
    /// secret-store accesses occur (Skip).
    #[test]
    fn q11c_invalid_staged_family_refused_before_placement_and_dest_effect() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, _db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let hooks = RestoreFaultHooks {
            corrupt_staged_db: true,
        };
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition_hooked(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
                &hooks,
            ))
        })
        .expect_err("invalid staged family must be refused before placement");
        assert!(
            matches!(err, crate::BackupError::Verification(_)),
            "refusal must be a staged-verification failure: {err}"
        );
        assert!(
            !dest.path().join("medical.db").exists(),
            "destination must NOT receive the invalid family (no placement / no promote-before-validation)"
        );
        assert_eq!(reads.load(Ordering::SeqCst), 0, "Q5: zero provider reads");
        assert_eq!(writes.load(Ordering::SeqCst), 0, "Q5: zero provider writes");
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "Q5: zero provider deletes"
        );
    }

    /// Q11(a)/Q5: the ACTUAL caller under KeyInstall::Skip performs ZERO
    /// secret-store accesses REGARDLESS of restore outcome — asserted
    /// BEFORE the success expectation so a Skip→IfAbsentOrEqual
    /// regression (any store get/set/delete) REDs on the zero-access
    /// assert itself, not merely on a downstream failure.
    #[test]
    fn q11a_skip_restore_zero_store_effect_independent_of_outcome() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("dest tempdir");

        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        let result = with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        });
        // Zero-access FIRST, outcome-asserted SECOND (see doc comment).
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "Q11(a): Skip restore performed ZERO provider reads (forbidden store effect)"
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "Q11(a): ZERO provider writes under Skip (forbidden store effect)"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "Q11(a): ZERO provider deletes under Skip (forbidden store effect)"
        );
        result.expect("Skip restore into a fresh alternate dest succeeds");
        let conn = open_with_key(&dest.path().join("medical.db"), db_key);
        let _: i64 = conn
            .query_row("SELECT 1", [], |r| r.get(0))
            .expect("recovered key opens the restored DB");
    }

    /// Q5: FOLDER-store restore path (the CLI `--store-dir` flow):
    /// push the v4 snapshot into a folder store (v3+ CAS layout),
    /// assemble from the folder, then restore through the coordinator
    /// under Skip — ZERO provider accesses and the recovered key opens
    /// the restored DB. The folder path is the SAME coordinator flow as
    /// --snapshot-dir (D1: one path for every restore).
    #[test]
    fn q5_folder_store_restore_zero_provider_accesses() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();

        let store_root = tempfile::tempdir().expect("folder store root");
        crate::store::push_to_folder(&snap, store_root.path(), None, &wrapping)
            .expect("push snapshot into folder store");
        let assembly = tempfile::tempdir().expect("assembly staging");
        let assembled =
            crate::store::assemble_from_folder(store_root.path(), None, assembly.path(), &wrapping)
                .expect("assemble the latest snapshot from the folder store");

        let dest = tempfile::tempdir().expect("dest tempdir");
        let (reads, writes, deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };
        with_test_provider(provider, || {
            block_on(restore_with_transition(
                &assembled,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("folder-store Skip restore succeeds");

        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "Q5: folder-store Skip restore performed ZERO provider reads"
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "Q5: ZERO provider writes (incl. protected accounts)"
        );
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "Q5: ZERO provider deletes"
        );
        let conn = open_with_key(&dest.path().join("medical.db"), db_key);
        let _: i64 = conn
            .query_row("SELECT 1", [], |r| r.get(0))
            .expect("recovered key opens the folder-restored DB");
    }

    /// Q5 residual: an UNRELATED synthetic live store keeps working across
    /// a coordinator restore into a different directory — its key remains
    /// retrievable from the same provider and its DB still opens — proving
    /// the restore never touches foreign accounts/stores.
    #[test]
    fn q5_unrelated_live_store_remains_readable_across_restore() {
        let _guard = serial_test_lock();
        // An unrelated encrypted "live" DB with its own key in the store.
        let live = tempfile::tempdir().expect("unrelated live dir");
        let live_key = [0x51u8; 32];
        {
            use rusqlite::Connection;
            let db_path = live.path().join("medical.db");
            let conn = Connection::open(&db_path).unwrap();
            medical_db::encryption::apply_pragma_key(&conn, &live_key).unwrap();
            conn.execute_batch("CREATE TABLE unrelated(x); INSERT INTO unrelated VALUES (7);")
                .unwrap();
            drop(conn);
        }
        let (reads, _writes, _deletes) = counters();
        let provider = CountingProvider {
            inner: TestProvider::empty(),
            reads: reads.clone(),
            writes: Arc::new(AtomicUsize::new(0)),
            deletes: Arc::new(AtomicUsize::new(0)),
        };
        let _ = live_key; // held for the post-restore open below

        // Restore an unrelated snapshot into a DIFFERENT dir under Skip.
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        let dest = tempfile::tempdir().expect("restore dest");
        with_test_provider(provider, || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                false,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("restore succeeds");

        // The unrelated live store is untouched and still readable: its
        // DB still opens with its own key and answers queries (the restore
        // performed zero provider accesses, so nothing foreign moved).
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "restore stayed zero-access"
        );
        let conn = open_with_key(&live.path().join("medical.db"), live_key);
        let n: i64 = conn
            .query_row("SELECT x FROM unrelated", [], |r| r.get(0))
            .expect("unrelated live DB still opens with its key");
        assert_eq!(n, 7);
        let _ = db_key;
    }

    /// Build a realistic v4 snapshot containing a captured encrypted recording
    /// AND a `config/keys.json` keystore member. Returns `(keep_alive, snap_dir,
    /// wrapping_key, db_key, recording_id, new_audio_bytes, new_keys_bytes)`.
    #[allow(clippy::type_complexity)]
    fn v4_snapshot_with_recording_and_keystore() -> (
        (tempfile::TempDir, tempfile::TempDir),
        PathBuf,
        [u8; 32],
        [u8; 32],
        String,
        Vec<u8>,
        Vec<u8>,
    ) {
        let src = tempfile::tempdir().expect("src tempdir");
        let db_key = [0xA5u8; 32];
        let wrapping = [0xB6u8; 32];
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        let config_dir = src.path().join("config");
        std::fs::create_dir_all(&recordings).expect("recordings dir");
        std::fs::create_dir_all(&config_dir).expect("config dir");

        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        let audio_bytes =
            medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF restored audio")
                .expect("encrypt audio");
        let audio_file = recordings.join("visit-1.enc");
        std::fs::write(&audio_file, &audio_bytes).expect("write audio");

        let keys_bytes = br#"{"keystore":"restored-v1"}"#.to_vec();
        let keystore_path = config_dir.join("keys.json");
        std::fs::write(&keystore_path, &keys_bytes).expect("write keystore");

        let rec_id = {
            let db = medical_db::Database::open(&db_path, Some(db_key)).expect("open db");
            let conn = db.conn().expect("conn");
            let rec = medical_core::types::recording::Recording::new(
                "visit-1.enc".to_string(),
                audio_file.clone(),
            );
            let id = rec.id.to_string();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("insert rec");
            let res = medical_db::audio_artifacts::AudioArtifactsRepo::reserve(
                &conn,
                &rec.id,
                medical_db::audio_artifacts::AudioObligation::Required,
                medical_db::audio_artifacts::AudioPlacement::RequiredHere,
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
                None,
            )
            .expect("reserve audio");
            let binding_gen = medical_db::audio_artifacts::AudioArtifactsRepo::publish_binding(
                &conn,
                &rec.id,
                &audio_file,
                Some(audio_bytes.len() as u64),
                &res.generation,
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
                None,
            )
            .expect("publish audio");
            medical_db::audio_artifacts::AudioArtifactsRepo::finalize(
                &conn,
                &rec.id,
                &binding_gen,
                &medical_db::audio_artifacts::VerifiedAeadEvidence::from_fully_authenticated_ciphertext(
                    &audio_bytes,
                ),
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
            )
            .expect("finalize audio");
            id
        };

        let dest = tempfile::tempdir().expect("snap dest");
        let lease = medical_db::ownership::try_acquire_exclusive(src.path(), LeaseMode::AppOwner)
            .expect("source lease");
        let receipt = crate::snapshot::build_snapshot(
            &BuildOptions {
                db_path,
                recordings_dir: recordings,
                keystore_path: Some(keystore_path),
                dest_dir: dest.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: StagingMode::PrivateCopy,
                scope: BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("build v4 snapshot");
        let snap_dir = dest.path().join(&receipt.snapshot_id);
        (
            (src, dest),
            snap_dir,
            wrapping,
            db_key,
            rec_id,
            audio_bytes,
            keys_bytes,
        )
    }

    /// P1 #10: `restore_with_transition --replace-destination` succeeds when
    /// `dest` already holds colliding `recordings/<uuid>.enc`, extra old
    /// recordings, and `config/keys.json` — parking and preserving all of them
    /// coherently and placing the new family with canonical remapped paths.
    #[test]
    fn p1_10_replace_destination_parks_existing_recordings_and_config_keys() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, db_key, rec_id, new_audio, new_keys) =
            v4_snapshot_with_recording_and_keystore();

        let dest = tempfile::tempdir().expect("dest");
        let old_db = b"previous-live-db-bytes".to_vec();
        let old_colliding_audio = b"previous-colliding-audio-bytes".to_vec();
        let old_stale_audio = b"previous-stale-audio-bytes".to_vec();
        let old_keys = br#"{"keystore":"previous-keys"}"#.to_vec();
        std::fs::create_dir_all(dest.path().join("recordings")).unwrap();
        std::fs::create_dir_all(dest.path().join("config")).unwrap();
        std::fs::write(dest.path().join("medical.db"), &old_db).unwrap();
        let colliding_rel = format!("recordings/{rec_id}.enc");
        std::fs::write(dest.path().join(&colliding_rel), &old_colliding_audio).unwrap();
        std::fs::write(
            dest.path().join("recordings/stale-old.enc"),
            &old_stale_audio,
        )
        .unwrap();
        std::fs::write(dest.path().join("config/keys.json"), &old_keys).unwrap();

        let summary = with_test_provider(TestProvider::empty(), || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Skip,
                true,
                &|_d| Err("resolver must not be consulted for Skip".into()),
            ))
        })
        .expect("--replace-destination with existing recordings/ + config/keys.json must succeed");

        assert_eq!(summary.remapped, 1);
        assert_eq!(
            std::fs::read(dest.path().join(&colliding_rel)).unwrap(),
            new_audio,
            "colliding recording replaced with restored audio"
        );
        assert!(
            !dest.path().join("recordings/stale-old.enc").exists(),
            "stale old recording must be parked away from live recordings/"
        );
        assert_eq!(
            std::fs::read(dest.path().join("config/keys.json")).unwrap(),
            new_keys,
            "colliding config/keys.json replaced with restored keystore"
        );

        // Verify the restored DB's audio_path was remapped to canonical dest.
        let conn = open_with_key(&dest.path().join("medical.db"), db_key);
        let stored_path: String = conn
            .query_row(
                "SELECT audio_path FROM recordings WHERE id = ?1",
                rusqlite::params![&rec_id],
                |r| r.get(0),
            )
            .expect("read remapped audio_path");
        let canonical_dest = std::fs::canonicalize(dest.path()).unwrap();
        assert_eq!(
            PathBuf::from(&stored_path),
            canonical_dest.join(&colliding_rel),
            "audio_path must point to canonical destination"
        );

        // Verify originals were preserved byte-identically under the transition op dir.
        let transitions = dest
            .path()
            .join(medical_db::family_transition::TRANSITIONS_DIR_NAME);
        let op_dir = std::fs::read_dir(&transitions)
            .unwrap()
            .flatten()
            .find(|e| e.path().is_dir())
            .expect("transition op dir")
            .path();
        assert_eq!(
            std::fs::read(op_dir.join("original").join(&colliding_rel)).unwrap(),
            old_colliding_audio
        );
        assert_eq!(
            std::fs::read(op_dir.join("original").join("recordings/stale-old.enc")).unwrap(),
            old_stale_audio
        );
        assert_eq!(
            std::fs::read(op_dir.join("original").join("config/keys.json")).unwrap(),
            old_keys
        );
    }

    /// P1 #11: clean-machine live-directory check succeeds even when neither
    /// `default_data_dir()` nor `dest` exists yet (canonicalizes deepest
    /// existing ancestor + appends remaining normal components), and non-live
    /// error messages format `{dest:?}` properly.
    #[test]
    fn p1_11_live_dir_check_handles_nonexistent_clean_machine_paths() {
        let _guard = serial_test_lock();
        let root = tempfile::tempdir().expect("temp root");
        let nonexistent_live = root
            .path()
            .join("Application Support")
            .join("rust-medical-assistant");
        assert!(!nonexistent_live.exists());
        assert!(
            live_dir_matches(&nonexistent_live, &nonexistent_live).unwrap(),
            "identical non-existent live paths must match"
        );
        let other = root.path().join("Application Support").join("other-dir");
        assert!(
            !live_dir_matches(&other, &nonexistent_live).unwrap(),
            "different non-existent paths must not match"
        );

        // End-to-end clean-machine restore into a NOT-YET-EXISTENT live dir.
        let ((_src, _snap_root), snap, wrapping, db_key) = empty_v4_snapshot();
        with_test_provider(TestProvider::empty(), || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                &nonexistent_live,
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|d| live_dir_matches(d, &nonexistent_live),
            ))
            .expect("clean-machine live restore into non-existent dest succeeds");
            assert_eq!(get_db_key().unwrap(), Some(db_key));
        });

        // Non-live refusal must format the actual dest path (no literal `{dest:?}`).
        let err = with_test_provider(TestProvider::empty(), || {
            block_on(restore_with_transition(
                &snap,
                &wrapping,
                &other,
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|d| live_dir_matches(d, &nonexistent_live),
            ))
        })
        .expect_err("non-live dest must refuse");
        let msg = err.to_string();
        assert!(
            !msg.contains("{dest:?}"),
            "error message must format dest path, not print literal {{dest:?}}: {msg}"
        );
        assert!(
            msg.contains("other-dir"),
            "error message must include actual dest path: {msg}"
        );
    }

    /// P1 #12:
    /// (a) differing primary + IfAbsentOrEqual refuses BEFORE parking/placement
    ///     leaving existing dest files completely untouched;
    /// (b) concurrent primary mutation between admission and commit_keys is
    ///     caught (not neutralized by re-reading at step 11) AND triggers
    ///     `transition.rollback()` cleanly even for snapshots WITH recordings
    ///     (because audio remapping ran on the staged DB before placement).
    #[test]
    fn p1_12_precheck_key_policy_and_rollback_on_concurrent_primary_change() {
        let _guard = serial_test_lock();
        let ((_src, _snap_root), snap, wrapping, _db_key, rec_id, _new_audio, _new_keys) =
            v4_snapshot_with_recording_and_keystore();

        // (a) Differing primary at admission under IfAbsentOrEqual refuses BEFORE placement.
        {
            let dest = tempfile::tempdir().expect("dest a");
            let old_db = b"untouched-original-db".to_vec();
            std::fs::write(dest.path().join("medical.db"), &old_db).unwrap();
            let err = with_test_provider(TestProvider::fixed_db_key([0x99u8; 32]), || {
                block_on(restore_with_transition(
                    &snap,
                    &wrapping,
                    dest.path(),
                    snapshot::KeyInstall::IfAbsentOrEqual,
                    true,
                    &|_d| Ok(true),
                ))
            })
            .expect_err("differing primary must refuse before placement");
            assert!(
                err.to_string().contains("differing key"),
                "expected differing-key refusal: {err}"
            );
            assert_eq!(
                std::fs::read(dest.path().join("medical.db")).unwrap(),
                old_db,
                "original DB must remain untouched when key policy refuses before placement"
            );
        }

        // (b) Concurrent primary change AFTER admission: primary was absent at
        //     admission, then a concurrent actor wrote [0x42; 32] before
        //     commit_keys. Must fail with PrimaryGenerationChanged AND roll
        //     back the placed family (including remapped medical.db + recordings + config).
        {
            struct MutatingPrimaryProvider {
                inner: TestProvider,
                primary_reads: AtomicUsize,
            }
            impl SecretProvider for MutatingPrimaryProvider {
                fn get_secret(
                    &self,
                    account: &str,
                ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
                    if account == medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT {
                        let n = self.primary_reads.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            // Absent at admission.
                            return Ok(None);
                        }
                        // Concurrent writer appeared before commit_keys.
                        return Ok(Some([0x42u8; 32]));
                    }
                    self.inner.get_secret(account)
                }
                fn set_secret(
                    &self,
                    account: &str,
                    key: [u8; 32],
                ) -> medical_security::keychain::KeychainResult<()> {
                    self.inner.set_secret(account, key)
                }
                fn delete_secret(
                    &self,
                    account: &str,
                ) -> medical_security::keychain::KeychainResult<()> {
                    self.inner.delete_secret(account)
                }
            }

            let dest = tempfile::tempdir().expect("dest b");
            let old_db = b"original-live-db-before-rollback".to_vec();
            let old_audio = b"original-live-audio-before-rollback".to_vec();
            let old_keys = br#"{"keystore":"original-before-rollback"}"#.to_vec();
            std::fs::create_dir_all(dest.path().join("recordings")).unwrap();
            std::fs::create_dir_all(dest.path().join("config")).unwrap();
            std::fs::write(dest.path().join("medical.db"), &old_db).unwrap();
            let colliding_rel = format!("recordings/{rec_id}.enc");
            std::fs::write(dest.path().join(&colliding_rel), &old_audio).unwrap();
            std::fs::write(dest.path().join("config/keys.json"), &old_keys).unwrap();

            let provider = MutatingPrimaryProvider {
                inner: TestProvider::empty(),
                primary_reads: AtomicUsize::new(0),
            };
            let err = with_test_provider(provider, || {
                block_on(restore_with_transition(
                    &snap,
                    &wrapping,
                    dest.path(),
                    snapshot::KeyInstall::IfAbsentOrEqual,
                    true,
                    &|_d| Ok(true),
                ))
            })
            .expect_err("concurrent primary change must fail and roll back");
            let msg = err.to_string();
            assert!(
                msg.contains("restored via rollback"),
                "post-placement commit failure must roll back cleanly: {msg}"
            );
            assert_eq!(
                std::fs::read(dest.path().join("medical.db")).unwrap(),
                old_db,
                "rollback must restore original medical.db byte-for-byte"
            );
            assert_eq!(
                std::fs::read(dest.path().join(&colliding_rel)).unwrap(),
                old_audio,
                "rollback must restore original recording byte-for-byte"
            );
            assert_eq!(
                std::fs::read(dest.path().join("config/keys.json")).unwrap(),
                old_keys,
                "rollback must restore original config/keys.json byte-for-byte"
            );
        }
    }

    #[test]
    fn inspect_restore_source_and_lease_bound_admission_revalidate_dest_and_residual_key() {
        let _guard = serial_test_lock();
        let src = tempfile::tempdir().expect("src");
        let out = tempfile::tempdir().expect("out");
        let store = tempfile::tempdir().expect("store");
        let wrapping = [0x91u8; 32];
        let db_key = [0x92u8; 32];

        // Build a valid v4 snapshot and push it to a folder store.
        let db_path = src.path().join("medical.db");
        let rec_dir = src.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let db = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
        let conn = db.conn().unwrap();
        let rec_id = uuid::Uuid::new_v4();
        let audio_path = rec_dir.join(format!("{rec_id}.wav.enc"));
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        std::fs::write(
            &audio_path,
            medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF-test-audio")
                .unwrap(),
        )
        .unwrap();
        let mut rec =
            medical_core::types::recording::Recording::new(format!("{rec_id}.wav.enc"), audio_path);
        rec.id = rec_id;
        medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
        drop(conn);
        drop(db);

        let lease = medical_db::ownership::try_acquire_exclusive(
            src.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("app lease");
        let receipt = snapshot::build_snapshot(
            &snapshot::BuildOptions {
                db_path,
                recordings_dir: rec_dir,
                keystore_path: None,
                dest_dir: out.path().to_path_buf(),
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
        .expect("build snapshot");
        drop(lease);
        let snap_dir = out.path().join(&receipt.snapshot_id);
        crate::store::push_to_folder(&snap_dir, store.path(), None, &wrapping)
            .expect("push to folder");

        // 1. Read-only inspect on single snapshot dir + folder store.
        let single = inspect_restore_source(&snap_dir, &wrapping).expect("inspect single");
        assert_eq!(single.source_kind, RestoreSourceKind::SnapshotDir);
        assert_eq!(single.snapshots.len(), 1);
        assert_eq!(single.snapshots[0].recording_count, 1);
        assert_eq!(single.snapshots[0].audio_file_count, 1);

        let folder = inspect_restore_source(store.path(), &wrapping).expect("inspect folder");
        assert_eq!(folder.source_kind, RestoreSourceKind::FolderStore);
        assert_eq!(folder.snapshots.len(), 1);
        assert_eq!(folder.snapshots[0].snapshot_id, receipt.snapshot_id);

        // Wrong key fails closed on inspect.
        assert!(inspect_restore_source(store.path(), &[0xFFu8; 32]).is_err());

        // 2. Lease error mentions quitting FerriScribe first.
        let busy_dir = tempfile::tempdir().expect("busy");
        let _held = medical_db::ownership::try_acquire_exclusive(
            busy_dir.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("hold app owner");
        let busy_err = block_on(restore_with_transition(
            &snap_dir,
            &wrapping,
            busy_dir.path(),
            snapshot::KeyInstall::Skip,
            false,
            &|_| Ok(false),
        ))
        .expect_err("held lease must fail");
        assert!(
            busy_err.to_string().contains("quit FerriScribe first"),
            "lease error must guide user: {busy_err}"
        );

        // 3. Lease-bound admission detects absent DB + differing residual keychain key.
        let residual_dest = tempfile::tempdir().expect("residual");
        let provider = TestProvider::fixed_db_key([0xAAu8; 32]);
        let err = with_test_provider(provider, || {
            block_on(restore_with_transition_with_admission(
                &snap_dir,
                &wrapping,
                residual_dest.path(),
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|_| Ok(true),
                &RestoreFaultHooks::none(),
                |_d, _k, state| {
                    assert_eq!(state, LiveDestinationState::EmptyWithResidualKey);
                    Err(crate::BackupError::Setup("CONFIRMATION_REQUIRED".into()))
                },
            ))
        })
        .expect_err("residual keychain key without consent must fail");
        assert!(err.to_string().contains("CONFIRMATION_REQUIRED"));

        // 4. Post-preview DB creation is caught under the held lease.
        let mutated_dest = tempfile::tempdir().expect("mutated");
        let live_db =
            medical_db::Database::open(&mutated_dest.path().join("medical.db"), Some([0xBBu8; 32]))
                .unwrap();
        let live_conn = live_db.conn().unwrap();
        let rec = medical_core::types::recording::Recording::new(
            "new-note.wav".to_string(),
            mutated_dest.path().join("recordings/new-note.wav"),
        );
        medical_db::recordings::RecordingsRepo::insert(&live_conn, &rec).unwrap();
        drop(live_conn);
        drop(live_db);

        let provider2 = TestProvider::fixed_db_key([0xBBu8; 32]);
        let err2 = with_test_provider(provider2, || {
            block_on(restore_with_transition_with_admission(
                &snap_dir,
                &wrapping,
                mutated_dest.path(),
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|_| Ok(true),
                &RestoreFaultHooks::none(),
                |_d, _k, state| {
                    assert_eq!(
                        state,
                        LiveDestinationState::HasExistingData {
                            recording_count: Some(1)
                        }
                    );
                    Err(crate::BackupError::Setup("CONFIRMATION_REQUIRED".into()))
                },
            ))
        })
        .expect_err("post-preview data without consent must fail");
        assert!(err2.to_string().contains("CONFIRMATION_REQUIRED"));
    }

    #[test]
    fn p1_6_summarize_snapshot_metadata_labels_library_and_db_only_accurately() {
        let wrapping = [0x61u8; 32];
        let aes_key = crate::keys::snapshot_aes_key(&wrapping);
        let make_inputs = |scope: &str, excluded_remote: u64| {
            let snap_id = "snap-20260909T120000Z-lib001".to_string();
            let manifest = snapshot::SnapshotManifest {
                snapshot_id: snap_id.clone(),
                created_at: chrono::Utc::now(),
                entries: Vec::new(),
                coverage: None,
            };
            let manifest_plain = serde_json::to_vec(&manifest).unwrap();
            let manifest_enc =
                medical_security::file_crypto::encrypt_bytes_with_key(&aes_key, &manifest_plain)
                    .unwrap();
            let receipt = snapshot::SnapshotReceipt {
                version: snapshot::SNAPSHOT_VERSION,
                snapshot_id: snap_id,
                created_at: chrono::Utc::now(),
                file_count: 1,
                total_bytes: 100,
                recording_count: 2,
                hmac_tag: "11".repeat(32),
                coverage_summary: Some(crate::coverage::CoverageSummary {
                    scope: scope.to_string(),
                    recording_count: 2,
                    required: 2,
                    captured: 2,
                    excluded_remote,
                    pending: 0,
                    missing_required: 0,
                    unknown: 0,
                    audio_free: 0,
                    pending_reservations: 0,
                }),
            };
            (receipt, manifest_enc)
        };

        let (lib_r, lib_m) = make_inputs(crate::coverage::SCOPE_LIBRARY, 0);
        let lib_sum = summarize_snapshot_metadata(&lib_r, &lib_m, &wrapping).unwrap();
        assert_eq!(lib_sum.qualification, "LIBRARY");

        let (unqual_lib_r, unqual_lib_m) = make_inputs(crate::coverage::SCOPE_LIBRARY, 1);
        let unqual_lib_sum =
            summarize_snapshot_metadata(&unqual_lib_r, &unqual_lib_m, &wrapping).unwrap();
        assert_eq!(unqual_lib_sum.qualification, "UNQUALIFIED(LIBRARY)");

        let (db_r, db_m) = make_inputs(crate::coverage::SCOPE_DB_ONLY, 0);
        let db_sum = summarize_snapshot_metadata(&db_r, &db_m, &wrapping).unwrap();
        assert_eq!(db_sum.qualification, "DB_ONLY_LIMITED");
    }

    struct LegacyKeystoreFixture {
        _keep_alive: (tempfile::TempDir, tempfile::TempDir),
        snap_dir: PathBuf,
        wrapping: [u8; 32],
        salt_bytes: Vec<u8>,
    }

    /// Build a real v4 snapshot whose `config/keys.json` was encrypted with
    /// `KeyStorage` under `cred_root_key` + `src_config_dir/salt.bin`.
    fn legacy_snapshot_with_real_keystore(cred_root_key: [u8; 32]) -> LegacyKeystoreFixture {
        let src = tempfile::tempdir().expect("src");
        let snap_root = tempfile::tempdir().expect("snap root");
        let db_key = [0x44u8; 32];
        let wrapping = [0x55u8; 32];

        let db_path = src.path().join("medical.db");
        let rec_dir = src.path().join("recordings");
        let config_dir = src.path().join("config");
        std::fs::create_dir_all(&rec_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();

        let db = medical_db::Database::open(&db_path, Some(db_key)).expect("open src db");
        drop(db);

        let src_provider = TestProvider::with_secrets(std::collections::HashMap::from([(
            medical_security::keychain::KEYCHAIN_CREDENTIAL_KEY_ACCOUNT.to_string(),
            cred_root_key,
        )]));
        with_test_provider(src_provider, || {
            let ks = medical_security::key_storage::KeyStorage::open(&config_dir)
                .expect("open source keystore");
            ks.store_key("ollama", "legacy-secret-key")
                .expect("store legacy key");
        });
        let salt_bytes = std::fs::read(config_dir.join("salt.bin")).expect("read salt.bin");
        let keystore_path = config_dir.join("keys.json");

        let lease = medical_db::ownership::try_acquire_exclusive(
            src.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("source lease");
        let receipt = snapshot::build_snapshot(
            &snapshot::BuildOptions {
                db_path,
                recordings_dir: rec_dir,
                keystore_path: Some(keystore_path),
                dest_dir: snap_root.path().to_path_buf(),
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
        .expect("build legacy snapshot with real keystore");
        let snap_dir = snap_root.path().join(&receipt.snapshot_id);
        LegacyKeystoreFixture {
            _keep_alive: (src, snap_root),
            snap_dir,
            wrapping,
            salt_bytes,
        }
    }

    #[test]
    fn clean_machine_live_restore_skips_undecryptable_legacy_keystore_and_boots_cleanly() {
        let _guard = serial_test_lock();
        let src_cred_key = [0xAAu8; 32];
        let fixture = legacy_snapshot_with_real_keystore(src_cred_key);
        let snap = &fixture.snap_dir;
        let wrapping = fixture.wrapping;

        let dest = tempfile::tempdir().expect("clean dest");
        let summary = with_test_provider(TestProvider::empty(), || {
            let summary = block_on(restore_with_transition(
                snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|_d| Ok(true),
            ))
            .expect("clean-machine restore succeeds");
            assert!(
                summary.keystore_skipped,
                "foreign legacy config/keys.json must be skipped on clean machine"
            );
            assert!(
                !dest.path().join("config/keys.json").exists(),
                "undecryptable keys.json must not be placed on clean machine"
            );
            assert!(
                !dest.path().join("config/salt.bin").exists(),
                "restore must not mint salt.bin during readonly check"
            );

            // KeyStorage on the restored clean machine must open and store/read keys cleanly.
            let ks = medical_security::key_storage::KeyStorage::open(&dest.path().join("config"))
                .expect("KeyStorage::open on clean restored machine");
            assert_eq!(ks.get_key("ollama").expect("get_key empty"), None);
            ks.store_key("ollama", "fresh-machine-key")
                .expect("store fresh key");
            assert_eq!(
                ks.get_key("ollama").expect("get_key fresh").as_deref(),
                Some("fresh-machine-key")
            );
            summary
        });
        assert!(summary.db_key_recovered);
    }

    #[test]
    fn same_machine_replace_restore_preserves_salt_bin_and_decryptable_keystore() {
        let _guard = serial_test_lock();
        let cred_key = [0xBBu8; 32];
        let fixture = legacy_snapshot_with_real_keystore(cred_key);
        let snap = &fixture.snap_dir;
        let wrapping = fixture.wrapping;
        let salt_bytes = &fixture.salt_bytes;

        let dest = tempfile::tempdir().expect("same-machine dest");
        std::fs::create_dir_all(dest.path().join("config")).unwrap();
        std::fs::write(dest.path().join("medical.db"), b"old-db-bytes").unwrap();
        std::fs::write(dest.path().join("config/salt.bin"), salt_bytes).unwrap();

        let provider = TestProvider::with_secrets(std::collections::HashMap::from([(
            medical_security::keychain::KEYCHAIN_CREDENTIAL_KEY_ACCOUNT.to_string(),
            cred_key,
        )]));
        with_test_provider(provider, || {
            let summary = block_on(restore_with_transition(
                snap,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::Overwrite,
                true,
                &|_d| Ok(true),
            ))
            .expect("same-machine replace restore succeeds");
            assert!(
                !summary.keystore_skipped,
                "decryptable same-machine config/keys.json must be restored"
            );
            assert_eq!(
                std::fs::read(dest.path().join("config/salt.bin")).unwrap(),
                *salt_bytes,
                "replace_dest must preserve existing config/salt.bin"
            );
            let ks = medical_security::key_storage::KeyStorage::open(&dest.path().join("config"))
                .expect("KeyStorage::open after same-machine restore");
            assert_eq!(
                ks.get_key("ollama")
                    .expect("decrypt restored key")
                    .as_deref(),
                Some("legacy-secret-key")
            );
        });
    }

    #[test]
    fn restore_with_transition_resets_custom_storage_path_and_remaps_audio() {
        let _guard = serial_test_lock();
        let src = tempfile::tempdir().expect("src");
        let custom_storage = tempfile::tempdir().expect("custom storage");
        let snap_root = tempfile::tempdir().expect("snap root");
        let db_key = [0xD1u8; 32];
        let wrapping = [0xD2u8; 32];
        let db_path = src.path().join("medical.db");

        {
            let db = medical_db::Database::open(&db_path, Some(db_key)).expect("open src db");
            let conn = db.conn().expect("conn");
            let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn).unwrap();
            cfg.storage_path = Some(custom_storage.path().to_string_lossy().into_owned());
            medical_db::settings::SettingsRepo::save_config(&conn, &cfg).unwrap();
        }

        let lease = medical_db::ownership::try_acquire_exclusive(
            src.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("source lease");
        let receipt = snapshot::build_snapshot(
            &snapshot::BuildOptions {
                db_path,
                recordings_dir: custom_storage.path().to_path_buf(),
                keystore_path: None,
                dest_dir: snap_root.path().to_path_buf(),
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
        .expect("build custom storage_path snapshot");
        let snap_dir = snap_root.path().join(&receipt.snapshot_id);

        let dest = tempfile::tempdir().expect("dest");
        let summary = with_test_provider(TestProvider::empty(), || {
            block_on(restore_with_transition(
                &snap_dir,
                &wrapping,
                dest.path(),
                snapshot::KeyInstall::IfAbsentOrEqual,
                false,
                &|_d| Ok(true),
            ))
            .expect("restore succeeds")
        });
        assert!(
            summary.storage_path_reset,
            "RestoreSummary must report storage_path_reset=true for zero-audio custom storage_path snapshot"
        );
        let restored_db =
            medical_db::Database::open(&dest.path().join("medical.db"), Some(db_key)).unwrap();
        let cfg =
            medical_db::settings::SettingsRepo::load_config(&restored_db.conn().unwrap()).unwrap();
        assert_eq!(cfg.storage_path, None);
    }

    #[test]
    fn inspect_restore_source_skips_bad_snapshots_and_damaged_receipts_but_fails_when_zero_unlock()
    {
        let _guard = serial_test_lock();
        let store = tempfile::tempdir().expect("store");
        let good_key = [0x31u8; 32];
        let other_key = [0x32u8; 32];
        let db_key = [0x33u8; 32];

        let build_and_push = |wrap: [u8; 32]| {
            let src = tempfile::tempdir().unwrap();
            let snap_root = tempfile::tempdir().unwrap();
            let db_path = src.path().join("medical.db");
            let rec_dir = src.path().join("recordings");
            std::fs::create_dir_all(&rec_dir).unwrap();
            drop(medical_db::Database::open(&db_path, Some(db_key)).unwrap());
            let lease = medical_db::ownership::try_acquire_exclusive(
                src.path(),
                medical_db::ownership::LeaseMode::AppOwner,
            )
            .unwrap();
            let receipt = snapshot::build_snapshot(
                &snapshot::BuildOptions {
                    db_path,
                    recordings_dir: rec_dir,
                    keystore_path: None,
                    dest_dir: snap_root.path().to_path_buf(),
                    db_key,
                    wrapping_key: wrap,
                    staging: snapshot::StagingMode::PrivateCopy,
                    scope: crate::coverage::BackupScope::Device,
                    staging_root: None,
                    capacity_probe: None,
                    capture_observer: None,
                },
                &lease,
            )
            .unwrap();
            let snap_dir = snap_root.path().join(&receipt.snapshot_id);
            crate::store::push_to_folder(&snap_dir, store.path(), None, &wrap).unwrap();
            receipt.snapshot_id
        };

        let healthy_id = build_and_push(good_key);
        let wrong_key_id = build_and_push(other_key);
        let corrupt_manifest_id = build_and_push(good_key);
        let damaged_receipt_id = build_and_push(good_key);

        // Corrupt one manifest (make writable first since store files are 0444).
        let corrupt_manifest_path = store
            .path()
            .join(&corrupt_manifest_id)
            .join(snapshot::MANIFEST_FILE);
        crate::agent::make_writable_file(&corrupt_manifest_path);
        std::fs::write(&corrupt_manifest_path, b"corrupted-manifest-bytes").unwrap();

        // Damage one committed receipt.
        let damaged_receipt_path = store
            .path()
            .join(&damaged_receipt_id)
            .join(snapshot::RECEIPT_FILE);
        crate::agent::make_writable_file(&damaged_receipt_path);
        std::fs::write(&damaged_receipt_path, b"{truncated-receipt").unwrap();

        // 1. Mixed store with good_key: unlocks healthy_id and reports 3 skipped entries.
        let preview = inspect_restore_source(store.path(), &good_key)
            .expect("healthy snapshot must still unlock when sibling snapshots are damaged");
        assert_eq!(preview.snapshots.len(), 1);
        assert_eq!(preview.snapshots[0].snapshot_id, healthy_id);
        assert_eq!(preview.skipped_snapshots.len(), 3);
        assert!(preview.has_unorderable_skipped);
        assert!(
            preview
                .skipped_snapshots
                .iter()
                .any(|s| s.snapshot_id == wrong_key_id && s.created_at.is_some())
        );
        assert!(
            preview
                .skipped_snapshots
                .iter()
                .any(|s| s.snapshot_id == corrupt_manifest_id && s.created_at.is_some())
        );
        assert!(
            preview
                .skipped_snapshots
                .iter()
                .any(|s| s.snapshot_id == damaged_receipt_id && s.created_at.is_none())
        );
        // No raw filesystem paths leak into PHI-safe reasons.
        let store_path_str = store.path().to_string_lossy();
        for skipped in &preview.skipped_snapshots {
            assert!(!skipped.reason.contains(store_path_str.as_ref()));
        }

        // 2. Wrong key for every snapshot fails closed with Verification error.
        let err = inspect_restore_source(store.path(), &[0xFFu8; 32])
            .expect_err("zero readable snapshots must fail closed");
        assert!(
            matches!(err, crate::BackupError::Verification(_)),
            "expected Verification error when wrong key fails all snapshots, got: {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn inspect_restore_source_refuses_symlinked_metadata_in_snapshot_dir_and_folder_store() {
        use std::os::unix::fs::symlink;

        let ((_src, _snap_root), real_snap, wrapping, _db_key) = empty_v4_snapshot();
        let real_receipt = real_snap.join(snapshot::RECEIPT_FILE);
        let real_manifest = real_snap.join(snapshot::MANIFEST_FILE);
        let real_id = real_snap
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap()
            .to_string();

        // 1. SnapshotDir with symlinked manifest.json.enc must fail closed.
        let sym_manifest_snap = tempfile::tempdir().unwrap();
        std::fs::copy(
            &real_receipt,
            sym_manifest_snap.path().join(snapshot::RECEIPT_FILE),
        )
        .unwrap();
        symlink(
            &real_manifest,
            sym_manifest_snap.path().join(snapshot::MANIFEST_FILE),
        )
        .unwrap();
        assert!(
            inspect_restore_source(sym_manifest_snap.path(), &wrapping).is_err(),
            "SnapshotDir with symlinked manifest.json.enc must be refused"
        );

        // 2. SnapshotDir with symlinked receipt.json must fail closed.
        let sym_receipt_snap = tempfile::tempdir().unwrap();
        symlink(
            &real_receipt,
            sym_receipt_snap.path().join(snapshot::RECEIPT_FILE),
        )
        .unwrap();
        std::fs::copy(
            &real_manifest,
            sym_receipt_snap.path().join(snapshot::MANIFEST_FILE),
        )
        .unwrap();
        assert!(
            inspect_restore_source(sym_receipt_snap.path(), &wrapping).is_err(),
            "SnapshotDir with symlinked receipt.json must be refused"
        );

        // 3. FolderStore: symlinked snapshot dir is ignored; committed snapshot with
        //    symlinked manifest.json.enc is skipped as unreadable (never followed).
        let store = tempfile::tempdir().unwrap();
        crate::store::push_to_folder(&real_snap, store.path(), None, &wrapping).unwrap();

        // Add a second committed entry whose manifest.json.enc is a symlink.
        let sym_entry_id = "snap-20260909T120500Z-symm01";
        let sym_entry_dir = store.path().join(sym_entry_id);
        std::fs::create_dir_all(&sym_entry_dir).unwrap();
        let mut fake_receipt: snapshot::SnapshotReceipt =
            serde_json::from_slice(&std::fs::read(&real_receipt).unwrap()).unwrap();
        fake_receipt.snapshot_id = sym_entry_id.into();
        std::fs::write(
            sym_entry_dir.join(snapshot::RECEIPT_FILE),
            serde_json::to_vec(&fake_receipt).unwrap(),
        )
        .unwrap();
        std::fs::write(sym_entry_dir.join(crate::agent::COMMITTED_MARKER), b"1").unwrap();
        symlink(&real_manifest, sym_entry_dir.join(snapshot::MANIFEST_FILE)).unwrap();

        let preview = inspect_restore_source(store.path(), &wrapping)
            .expect("healthy sibling snapshot must still unlock");
        assert_eq!(preview.source_kind, RestoreSourceKind::FolderStore);
        assert_eq!(preview.snapshots.len(), 1);
        assert_eq!(preview.snapshots[0].snapshot_id, real_id);
        assert_eq!(preview.skipped_snapshots.len(), 1);
        assert_eq!(preview.skipped_snapshots[0].snapshot_id, sym_entry_id);
        assert_eq!(
            preview.skipped_snapshots[0].reason,
            "Backup metadata file is missing or unreadable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn replace_dest_refuses_symlinked_intermediate_parent_directories() {
        use std::os::unix::fs::symlink;

        let _guard = serial_test_lock();
        let cred_key = [0xCCu8; 32];
        let fixture = legacy_snapshot_with_real_keystore(cred_key);
        let snap = &fixture.snap_dir;
        let wrapping = fixture.wrapping;

        // External target directory containing a matching salt.bin (so readonly
        // decrypt check would otherwise report decryptable if it followed dest/config).
        let outside = tempfile::tempdir().expect("outside dir");
        std::fs::write(outside.path().join("salt.bin"), &fixture.salt_bytes).unwrap();

        // 1. Live replace_dest with symlinked `dest/config` must fail closed before placing keys.json.
        {
            let dest = tempfile::tempdir().expect("dest");
            std::fs::write(dest.path().join("medical.db"), b"old-db").unwrap();
            symlink(outside.path(), dest.path().join("config")).unwrap();

            let provider = TestProvider::with_secrets(std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_CREDENTIAL_KEY_ACCOUNT.to_string(),
                cred_key,
            )]));
            let err = with_test_provider(provider, || {
                block_on(restore_with_transition(
                    snap,
                    &wrapping,
                    dest.path(),
                    snapshot::KeyInstall::Overwrite,
                    true,
                    &|_d| Ok(true),
                ))
            })
            .expect_err("symlinked dest/config must be refused under live replace_dest");
            assert!(
                err.to_string().contains("symlink"),
                "expected symlink refusal error, got: {err}"
            );
            assert!(
                !outside.path().join("keys.json").exists(),
                "keys.json must never be placed outside dest through symlinked dest/config"
            );
        }

        // 2. Skip + replace_dest with symlinked `dest/config` must ALSO fail closed.
        {
            let dest = tempfile::tempdir().expect("dest skip");
            std::fs::write(dest.path().join("medical.db"), b"old-db").unwrap();
            symlink(outside.path(), dest.path().join("config")).unwrap();

            let err = with_test_provider(TestProvider::empty(), || {
                block_on(restore_with_transition(
                    snap,
                    &wrapping,
                    dest.path(),
                    snapshot::KeyInstall::Skip,
                    true,
                    &|_d| Err("resolver must not be consulted for Skip".into()),
                ))
            })
            .expect_err("symlinked dest/config must be refused under Skip + replace_dest");
            assert!(
                err.to_string().contains("symlink"),
                "expected symlink refusal error, got: {err}"
            );
            assert!(
                !outside.path().join("keys.json").exists(),
                "keys.json must never escape dest through symlinked dest/config"
            );
        }

        // 3. Nested intermediate symlink component (e.g. `dest/recordings` or `dest/a/b`)
        //    is caught directly by `verify_no_symlink_ancestors`.
        {
            let dest = tempfile::tempdir().expect("dest nested");
            std::fs::create_dir_all(dest.path().join("a")).unwrap();
            symlink(outside.path(), dest.path().join("a").join("b")).unwrap();
            symlink(outside.path(), dest.path().join("recordings")).unwrap();

            assert!(
                verify_no_symlink_ancestors(dest.path(), "a/b/c.bin").is_err(),
                "nested symlink ancestor a/b must be refused"
            );
            assert!(
                verify_no_symlink_ancestors(dest.path(), "recordings/rec-1.enc").is_err(),
                "symlinked recordings ancestor must be refused"
            );
            assert!(
                verify_no_symlink_ancestors(dest.path(), "nonexistent/sub/file.bin").is_ok(),
                "non-existent intermediate dirs are valid"
            );
        }
    }
}
