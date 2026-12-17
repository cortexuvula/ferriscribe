//! Database encryption helpers for SQLCipher.
//!
//! The pool's `with_init` callback uses `apply_pragma_key` (when a key is
//! supplied) before any other PRAGMA, since SQLCipher requires the key to be
//! the very first statement on a fresh connection.

use rusqlite::Connection;
use zeroize::Zeroizing;

use crate::DbResult;

/// Apply `PRAGMA key="x'<hex>'"` so SQLCipher can decrypt the DB, zeroizing
/// temporary hex/SQL buffers immediately after application and enabling
/// SQLCipher memory security (`PRAGMA cipher_memory_security = ON`).
///
/// Must run before any other statement on the connection. The key is
/// encoded as a hex blob literal (`x'...'`) so SQLCipher interprets it
/// as 32 raw bytes.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if `PRAGMA key` fails.
pub fn apply_pragma_key(conn: &Connection, key: &[u8; 32]) -> rusqlite::Result<()> {
    let hex_key = Zeroizing::new(hex::encode(key));
    let pragma = Zeroizing::new(format!("PRAGMA key=\"x'{}'\";", *hex_key));
    // Use the x'...' blob literal form so the key is interpreted as 32 bytes
    // rather than as the ASCII string of hex digits.
    conn.execute_batch(&pragma)?;
    // Enable SQLCipher heap sanitization/locking before clinical reads; log
    // PHI-free debug diagnostic only if the build/config declines it.
    if let Err(e) = conn.execute_batch("PRAGMA cipher_memory_security = ON;") {
        tracing::debug!(
            code = ?e.sqlite_error_code(),
            "cipher_memory_security pragma unsupported on this connection"
        );
    }
    Ok(())
}

/// Verify the encryption key by running a trivial read.
///
/// Runs `SELECT count(*) FROM sqlite_master` which forces SQLCipher to
/// decrypt page 1.
///
/// # Errors
///
/// Returns `Err` if SQLCipher rejects the key (wrong key, file not
/// encrypted, or file corrupt).
pub fn verify_key(conn: &Connection) -> rusqlite::Result<()> {
    // SELECT count(*) FROM sqlite_master is the canonical key-verification
    // probe — it forces SQLCipher to decrypt page 1.
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
}

/// Detect whether the given DB file is plaintext (SQLite header) or
/// encrypted (SQLCipher header).
///
/// Plaintext returns `Ok(true)`; encrypted returns `Ok(false)`. A missing
/// file also returns `Ok(false)` (the caller decides what to do).
///
/// Detection works by checking for the 16-byte SQLite magic string
/// `"SQLite format 3\0"`.
pub fn is_plaintext_db(db_path: &std::path::Path) -> DbResult<bool> {
    use std::io::Read;
    if !db_path.exists() {
        return Ok(false); // treat missing as not-plaintext (caller decides what to do)
    }
    let mut f = std::fs::File::open(db_path)
        .map_err(|e| crate::DbError::Other(format!("open {db_path:?}: {e}")))?;
    let mut header = [0u8; 16];
    let n = f
        .read(&mut header)
        .map_err(|e| crate::DbError::Other(format!("read {db_path:?}: {e}")))?;
    if n < 16 {
        return Ok(false);
    }
    // SQLite plaintext files start with the magic string "SQLite format 3\0"
    // (16 bytes). SQLCipher files start with random ciphertext.
    Ok(&header == b"SQLite format 3\0")
}

use std::path::{Path, PathBuf};

use crate::family_transition::{
    self, FamilyTransition, KeyAccount, KeyCommitPolicy, MemberRole, Stage, TransitionSecretStore,
};
use crate::ownership::{DataDirLease, DataDirOwnershipToken};

/// Outcome of a successful [`migrate_plaintext_to_encrypted`] call.
pub struct MigrationOutcome {
    /// Final path of the encrypted database (same as the input path on success).
    pub encrypted_path: PathBuf,
    /// Always `false` now: a deliberate private plaintext recovery copy is
    /// RETAINED after success (D4) and fully-encrypted-at-rest must NOT be
    /// claimed while it remains. Its separately qualified retirement is
    /// documented in the runbook, not performed here.
    pub backup_deleted: bool,
    /// The retained private plaintext recovery copy (`None` only when there
    /// was no plaintext main to preserve).
    pub plaintext_recovery_copy: Option<PathBuf>,
    /// The candidate key that opens the encrypted database. It was
    /// committed through the caller-supplied protected secret store.
    pub db_key: [u8; 32],
    /// The coordinating operation id (journal + retained artifacts live
    /// under `.ferriscribe-transitions/<operation id>/`).
    pub operation_id: String,
}

impl std::fmt::Debug for MigrationOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MigrationOutcome")
            .field("encrypted_path", &self.encrypted_path)
            .field("backup_deleted", &self.backup_deleted)
            .field("plaintext_recovery_copy", &self.plaintext_recovery_copy)
            .field("db_key", &"[REDACTED]")
            .field("operation_id", &self.operation_id)
            .finish()
    }
}

/// Generate a fresh 32-byte candidate key from the OS RNG (two v4 UUIDs —
/// `uuid` v4 bytes come from the platform RNG; no new dependency).
fn generate_candidate_key() -> [u8; 32] {
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    let mut key = [0u8; 32];
    key[..16].copy_from_slice(a.as_bytes());
    key[16..].copy_from_slice(b.as_bytes());
    key
}

/// Migrate a plaintext SQLite DB to an encrypted SQLCipher DB through the
/// D2 family-transition coordinator (DB-05/DB-06).
///
/// The caller must ALREADY hold the exclusive data-directory proof
/// (startup: the AppOwner borrowed before the pool/tasks exist; external
/// recovery: ExclusiveMaintenance). This function BORROWS that proof — it
/// never acquires a lease, so it can never self-deadlock — and verifies the
/// proof's canonical directory actually covers `db_path`.
///
/// Ordered stages (T0–T7):
///
/// 1. admit + bind the DB family (main/WAL/SHM) under a private UUID
///    operation directory;
/// 2. preserve the COMPLETE old family byte-identically BEFORE any
///    destructive normalization (the preserved inputs are never opened by
///    SQLite);
/// 3. checkpoint the live WAL (D1: busy/incomplete checkpoints refuse and
///    never unlink committed frames);
/// 4. export into the operation's staging area and verify row counts;
/// 5. refuse placement if the live WAL gained frames (late writer);
/// 6. preserve the candidate key under the operation's PROTECTED account
///    (read back) BEFORE placement;
/// 7. park the original family and place the validated replacement
///    (identity-checked; old WAL/SHM never remain beside the new main);
/// 8. commit the primary key explicitly (absent-or-equal policy), reopen
///    the placed family with the candidate key, and retain the private
///    plaintext recovery point.
///
/// # Errors
///
/// Returns a `DbError` on any failure. Failures before placement leave the
/// original plaintext DB in place; failures during/after placement attempt
/// a conditional rollback that NEVER overwrites intervening work (both
/// candidates are retained for reconciliation when it cannot).
/// Authority under which the primary key commit happens (D6: explicit
/// replacement vs verified-absent first install).
///
/// The distinction is NOT cosmetic: a pre-existing primary key during a
/// from-path recovery belongs to the PARKED original family (the recovery
/// flow parks it before placement), so replacing it is sanctioned. The same
/// pre-existing key during a boot-time first install is unexplained and
/// must keep refusing.
#[derive(Debug, Clone, Copy)]
pub enum MigrationAuthority {
    /// Verified-absent first install: the caller proved the primary account
    /// was absent before starting (e.g. boot flow's `keychain_lookup` was
    /// `Ok(None)`). Commit stays `InstallIfAbsentOrEqual` with admission
    /// `None` — any key that appears in between refuses.
    FirstInstall,
    /// Explicit recovery authority: the caller read the primary account at
    /// ITS OWN admission (before parking the original family) and passes
    /// the value here. The admitted key is preserved under the operation's
    /// protected `old` account (read back) and the fresh candidate replaces
    /// the primary (`InstallOverwrite`) — the generation recheck inside
    /// `commit_keys` still refuses if the primary changed since admission.
    Recovery {
        /// Primary-account value observed at the recovery caller's
        /// admission (`None` when the account was absent).
        admitted_primary: Option<[u8; 32]>,
    },
}

/// First-install migration with verified-absent primary admission.
/// See [`migrate_plaintext_to_encrypted_with_authority`] for the full
/// contract.
pub fn migrate_plaintext_to_encrypted(
    db_path: &Path,
    proof: &DataDirLease,
    secrets: &dyn TransitionSecretStore,
    primary_account: &str,
) -> DbResult<MigrationOutcome> {
    migrate_plaintext_to_encrypted_with_authority(
        db_path,
        proof,
        secrets,
        primary_account,
        MigrationAuthority::FirstInstall,
    )
}

/// Full-authority migration entry: identical staged family transition, with
/// the caller's key-commit authority explicit (D6 replacement vs
/// first-install). Recovery callers admit the pre-existing primary here so
/// the parked family's key is preserved and replaced under sanction instead
/// of tripping the first-install generation check.
pub fn migrate_plaintext_to_encrypted_with_authority(
    db_path: &Path,
    proof: &DataDirLease,
    secrets: &dyn TransitionSecretStore,
    primary_account: &str,
    authority: MigrationAuthority,
) -> DbResult<MigrationOutcome> {
    let data_dir = db_path
        .parent()
        .ok_or_else(|| crate::DbError::Other("db path has no parent".into()))?;
    // Borrowed-proof scope check: the caller's lease must cover THIS db's
    // canonical directory. (No nested acquisition anywhere on this path.)
    let canonical_data = std::fs::canonicalize(data_dir)
        .map_err(|e| crate::DbError::Other(format!("canonicalize data dir: {e}")))?;
    if proof.canonical_dir() != canonical_data {
        return Err(crate::DbError::Other(format!(
            "ownership proof covers {} but the database lives in {} — refusing to \
             migrate under a mismatched proof",
            proof.canonical_dir().display(),
            canonical_data.display()
        )));
    }

    let mut op = FamilyTransition::begin(data_dir, family_transition::TransitionKind::Migration)
        .map_err(transition_err)?;
    op.bind_destination(&[
        ("medical.db", MemberRole::Main),
        ("medical.db-wal", MemberRole::Wal),
        ("medical.db-shm", MemberRole::Shm),
    ])
    .map_err(transition_err)?;

    let candidate = generate_candidate_key();
    // D6: derive the commit authority from the caller. FirstInstall keeps
    // the historical absent-admission contract; Recovery admits the
    // parked family's key so it is preserved and replaced under sanction.
    let (admitted_primary, policy) = match authority {
        MigrationAuthority::FirstInstall => (None, KeyCommitPolicy::InstallIfAbsentOrEqual),
        MigrationAuthority::Recovery { admitted_primary } => {
            (admitted_primary, KeyCommitPolicy::InstallOverwrite)
        }
    };
    let result = run_migration_stages(
        db_path,
        &mut op,
        &candidate,
        secrets,
        primary_account,
        admitted_primary,
        policy,
    );
    match result {
        Ok(()) => {
            let recovery = op
                .original_dir()
                .join("medical.db")
                .is_file()
                .then(|| op.original_dir().join("medical.db"));
            Ok(MigrationOutcome {
                encrypted_path: db_path.to_path_buf(),
                backup_deleted: false,
                plaintext_recovery_copy: recovery,
                db_key: candidate,
                operation_id: op.operation_id().to_string(),
            })
        }
        Err(e) => {
            // Failures after parking began: attempt a CONDITIONAL rollback
            // (never over new work); when rollback itself fails, both
            // candidates stay retained for explicit reconciliation.
            let msg = format!("{e}");
            if matches!(
                op.stage(),
                Stage::OriginalParked
                    | Stage::ReplacementPlaced
                    | Stage::KeyCommitted
                    | Stage::NeedsReconciliation
            ) && op.disposition() == "active"
            {
                return match op.rollback_with_secrets(Some(&msg), secrets, primary_account, None) {
                    Ok(_) => Err(crate::DbError::Other(format!(
                        "migration failed ({msg}); the original family was restored — \
                         retry once the fault is resolved"
                    ))),
                    Err(rb) => Err(crate::DbError::Other(format!(
                        "migration failed ({msg}) AND rollback refused ({rb}): both \
                         families and the protected key references are retained under \
                         operation {} for reconciliation",
                        op.operation_id()
                    ))),
                };
            }
            Err(e)
        }
    }
}

fn run_migration_stages(
    db_path: &Path,
    op: &mut FamilyTransition,
    candidate: &[u8; 32],
    secrets: &dyn TransitionSecretStore,
    primary_account: &str,
    admitted_primary: Option<[u8; 32]>,
    commit_policy: KeyCommitPolicy,
) -> DbResult<()> {
    // T1: preserve the complete original family BEFORE destructive
    // normalization (byte copies; SQLite never opens these).
    op.preserve_original().map_err(transition_err)?;

    // T2: fold the WAL into the live main (D1 guards inside), then REBIND
    // the sanctioned-mutated main to the new owned generation (the
    // checkpoint legitimately changes the live main's bytes; a later writer
    // is still caught against the rebound identity).
    checkpoint_and_clear_wal(db_path)?;
    op.rebind_destination_member("medical.db")
        .map_err(transition_err)?;
    op.rebind_destination_member("medical.db-wal")
        .map_err(transition_err)?;
    op.rebind_destination_member("medical.db-shm")
        .map_err(transition_err)?;

    // T3: export into the operation's private staging area.
    let staged = op.replacement_dir().join("medical.db");
    std::fs::create_dir_all(op.replacement_dir()).map_err(crate::DbError::Io)?;
    {
        let enc = Connection::open(&staged)
            .map_err(|e| crate::DbError::Other(format!("open staged encrypted DB: {e}")))?;
        apply_pragma_key(&enc, candidate)
            .map_err(|e| crate::DbError::Other(format!("pragma key on staged DB: {e}")))?;
        let plaintext_str = db_path.to_string_lossy().replace('\'', "''");
        enc.execute_batch(&format!(
            "ATTACH DATABASE '{plaintext_str}' AS plaintext KEY '';\n\
             SELECT sqlcipher_export('main', 'plaintext');\n\
             DETACH DATABASE plaintext;"
        ))
        .map_err(|e| crate::DbError::Other(format!("sqlcipher_export: {e}")))?;
    }

    // T4: staged validation — table-by-table row counts against the live
    // plaintext source with the candidate key.
    verify_row_counts(db_path, &staged, candidate)?;

    // D1/DB-05 late-writer guard: frames that appeared after our
    // checkpoint must never be orphaned by a main-file swap.
    if wal_has_frames(db_path) {
        return Err(crate::DbError::Other(
            "the plaintext DB gained WAL frames after the pre-migration checkpoint; \
             a concurrent writer is active — refusing to swap the main file"
                .to_string(),
        ));
    }
    op.record_replacement_member("medical.db", MemberRole::Main)
        .map_err(transition_err)?;
    op.mark_replacement_verified().map_err(transition_err)?;

    // T6 precondition: the encrypted candidate key is preserved under the
    // operation's PROTECTED account (with readback) BEFORE placement, so a
    // crash between placement and primary commit is reconcilable.
    let new_account = family_transition::key_account_name(op.operation_id(), KeyAccount::New);
    secrets
        .secret_set(&new_account, *candidate)
        .map_err(|e| crate::DbError::Other(format!("protected candidate key store: {e}")))?;
    match secrets.secret_get(&new_account) {
        Ok(Some(k)) if k == *candidate => {}
        Ok(Some(_)) => {
            return Err(crate::DbError::Other(
                "protected candidate key readback mismatch: stored key differs from candidate"
                    .into(),
            ));
        }
        Ok(None) => {
            return Err(crate::DbError::Other(
                "protected candidate key readback mismatch: key absent after store".into(),
            ));
        }
        Err(e) => {
            return Err(crate::DbError::Other(format!(
                "protected candidate key readback failed: {e}"
            )));
        }
    }

    // T5: park the original family and place the validated replacement.
    op.park_and_place().map_err(transition_err)?;

    // T6: explicit primary-key commit. FirstInstall keeps the historical
    // absent-admission policy; Recovery admits the parked family's key —
    // it is preserved under the protected `old` account and the fresh
    // candidate replaces the primary under explicit recovery authority
    // (generation recheck + readback + lost-ACK handling live in
    // commit_keys and are NOT weakened for either arm).
    op.commit_keys(
        secrets,
        primary_account,
        admitted_primary,
        admitted_primary,
        *candidate,
        commit_policy,
    )
    .map_err(|e| {
        crate::DbError::Other(format!(
            "primary key commit failed; the encrypted family is placed and its key is \
         retained under the protected operation account for reconciliation: {e}"
        ))
    })?;

    // T7: reopen the ACTUALLY placed family with the intended key.
    op.final_verify(&|dir| {
        let placed = dir.join("medical.db");
        let conn = Connection::open(&placed).map_err(|e| format!("final open: {e}"))?;
        apply_pragma_key(&conn, candidate).map_err(|e| format!("final key: {e}"))?;
        verify_key(&conn).map_err(|e| format!("final verify read: {e}"))?;
        Ok(())
    })
    .map_err(transition_err)?;
    Ok(())
}

/// Recover from a staged plaintext SQLite backup into an encrypted SQLCipher
/// `medical.db` inside a SINGLE [`TransitionKind::NativeRecovery`]
/// [`FamilyTransition`].
///
/// Unlike raw file swap + second migration, this NEVER writes an unencrypted
/// database over `db_path`:
/// 1. binds & preserves the existing live destination family (`medical.db`,
///    `-wal`, `-shm`) under `original/`;
/// 2. exports `plaintext_source` directly into `op.replacement_dir()/medical.db`
///    under a fresh 32-byte key and verifies table-by-table row counts;
/// 3. stores + reads back the candidate key under the operation's protected
///    `:new` account BEFORE placement;
/// 4. atomically parks the original family (including stale `-wal`/`-shm`) and
///    places the encrypted replacement via `park_and_place()`;
/// 5. commits the primary key (`InstallOverwrite`, preserving `admitted_primary`
///    under `:old`) and runs `final_verify()`, marking the journal `committed`.
///
/// On pre-park failure, `db_path` is untouched and the journal is marked
/// `rolled-back` via `abort_unplaced` so no stale nonterminal journal leaks.
/// On post-park failure, conditional key-aware rollback runs automatically.
pub fn recover_plaintext_backup_with_authority(
    plaintext_source: &Path,
    db_path: &Path,
    proof: &DataDirLease,
    secrets: &dyn TransitionSecretStore,
    primary_account: &str,
    admitted_primary: Option<[u8; 32]>,
) -> DbResult<MigrationOutcome> {
    let data_dir = db_path
        .parent()
        .ok_or_else(|| crate::DbError::Other("db path has no parent".into()))?;
    let canonical_data = std::fs::canonicalize(data_dir)
        .map_err(|e| crate::DbError::Other(format!("canonicalize data dir: {e}")))?;
    if proof.canonical_dir() != canonical_data {
        return Err(crate::DbError::Other(format!(
            "ownership proof covers {} but the database lives in {} — refusing to \
             recover under a mismatched proof",
            proof.canonical_dir().display(),
            canonical_data.display()
        )));
    }

    let mut op =
        FamilyTransition::begin(data_dir, family_transition::TransitionKind::NativeRecovery)
            .map_err(transition_err)?;
    op.bind_destination(&[
        ("medical.db", MemberRole::Main),
        ("medical.db-wal", MemberRole::Wal),
        ("medical.db-shm", MemberRole::Shm),
    ])
    .map_err(transition_err)?;

    let candidate = generate_candidate_key();
    let result = run_native_recovery_stages(
        plaintext_source,
        &mut op,
        &candidate,
        secrets,
        primary_account,
        admitted_primary,
    );
    match result {
        Ok(()) => {
            let recovery = op
                .original_dir()
                .join("medical.db")
                .is_file()
                .then(|| op.original_dir().join("medical.db"));
            Ok(MigrationOutcome {
                encrypted_path: db_path.to_path_buf(),
                backup_deleted: false,
                plaintext_recovery_copy: recovery,
                db_key: candidate,
                operation_id: op.operation_id().to_string(),
            })
        }
        Err(e) => {
            let msg = format!("{e}");
            if matches!(
                op.stage(),
                Stage::OriginalParked
                    | Stage::ReplacementPlaced
                    | Stage::KeyCommitted
                    | Stage::NeedsReconciliation
            ) && op.disposition() == "active"
            {
                return match op.rollback_with_secrets(Some(&msg), secrets, primary_account, None) {
                    Ok(_) => Err(crate::DbError::Other(format!(
                        "recovery failed ({msg}); the original family was restored — \
                         retry once the fault is resolved"
                    ))),
                    Err(rb) => Err(crate::DbError::Other(format!(
                        "recovery failed ({msg}) AND rollback refused ({rb}): both \
                         families and the protected key references are retained under \
                         operation {} for reconciliation",
                        op.operation_id()
                    ))),
                };
            }
            if op.disposition() == "active" {
                let _ = op.abort_unplaced(&msg);
            }
            Err(e)
        }
    }
}

fn run_native_recovery_stages(
    plaintext_source: &Path,
    op: &mut FamilyTransition,
    candidate: &[u8; 32],
    secrets: &dyn TransitionSecretStore,
    primary_account: &str,
    admitted_primary: Option<[u8; 32]>,
) -> DbResult<()> {
    // T1: preserve the complete existing destination family BEFORE any mutation.
    op.preserve_original().map_err(transition_err)?;

    // T3: export the staged plaintext backup directly into the operation's
    // encrypted replacement directory (never touching live medical.db with plaintext).
    let staged = op.replacement_dir().join("medical.db");
    std::fs::create_dir_all(op.replacement_dir()).map_err(crate::DbError::Io)?;
    {
        let enc = Connection::open(&staged)
            .map_err(|e| crate::DbError::Other(format!("open staged encrypted DB: {e}")))?;
        apply_pragma_key(&enc, candidate)
            .map_err(|e| crate::DbError::Other(format!("pragma key on staged DB: {e}")))?;
        let plaintext_str = plaintext_source.to_string_lossy().replace('\'', "''");
        enc.execute_batch(&format!(
            "ATTACH DATABASE '{plaintext_str}' AS plaintext KEY '';\n\
             SELECT sqlcipher_export('main', 'plaintext');\n\
             DETACH DATABASE plaintext;"
        ))
        .map_err(|e| crate::DbError::Other(format!("sqlcipher_export: {e}")))?;
    }

    // T4: staged validation — table-by-table row counts against the plaintext source.
    verify_row_counts(plaintext_source, &staged, candidate)?;

    op.record_replacement_member("medical.db", MemberRole::Main)
        .map_err(transition_err)?;
    op.mark_replacement_verified().map_err(transition_err)?;

    // T6 precondition: preserve candidate key under protected :new account
    // with readback BEFORE placement.
    let new_account = family_transition::key_account_name(op.operation_id(), KeyAccount::New);
    secrets
        .secret_set(&new_account, *candidate)
        .map_err(|e| crate::DbError::Other(format!("protected candidate key store: {e}")))?;
    match secrets.secret_get(&new_account) {
        Ok(Some(k)) if k == *candidate => {}
        Ok(Some(_)) => {
            return Err(crate::DbError::Other(
                "protected candidate key readback mismatch: stored key differs from candidate"
                    .into(),
            ));
        }
        Ok(None) => {
            return Err(crate::DbError::Other(
                "protected candidate key readback mismatch: key absent after store".into(),
            ));
        }
        Err(e) => {
            return Err(crate::DbError::Other(format!(
                "protected candidate key readback failed: {e}"
            )));
        }
    }

    // T5: park the original family (including stale -wal/-shm) and place the
    // validated encrypted replacement.
    op.park_and_place().map_err(transition_err)?;

    // T6: explicit primary-key commit under recovery authority.
    op.commit_keys(
        secrets,
        primary_account,
        admitted_primary,
        admitted_primary,
        *candidate,
        KeyCommitPolicy::InstallOverwrite,
    )
    .map_err(|e| {
        crate::DbError::Other(format!(
            "primary key commit failed; the encrypted family is placed and its key is \
             retained under the protected operation account for reconciliation: {e}"
        ))
    })?;

    // T7: reopen the ACTUALLY placed family with the intended key and commit.
    op.final_verify(&|dir| {
        let placed = dir.join("medical.db");
        let conn = Connection::open(&placed).map_err(|e| format!("final open: {e}"))?;
        apply_pragma_key(&conn, candidate).map_err(|e| format!("final key: {e}"))?;
        verify_key(&conn).map_err(|e| format!("final verify read: {e}"))?;
        Ok(())
    })
    .map_err(transition_err)?;
    Ok(())
}

/// Reconcile an interrupted migration at startup: an encrypted DB with NO
/// primary key, but a pending D2 operation whose protected `:new` account
/// still holds the placed family's candidate key. Verifies the candidate
/// actually opens the DB before installing it (absent-or-equal); never
/// fabricates a key. Returns `None` when no owned operation reconciles.
pub fn reconcile_pending_migration(
    db_path: &Path,
    secrets: &dyn TransitionSecretStore,
    primary_account: &str,
) -> Option<[u8; 32]> {
    let data_dir = db_path.parent()?;
    let root = data_dir.join(family_transition::TRANSITIONS_DIR_NAME);
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let op_id = entry.file_name().to_string_lossy().to_string();
        let Ok(op) = FamilyTransition::resume(data_dir, &op_id) else {
            continue;
        };
        if op.disposition() != "active" && op.disposition() != "committed" {
            continue;
        }
        if !matches!(
            op.stage(),
            Stage::ReplacementPlaced | Stage::KeyCommitted | Stage::FinalVerified
        ) {
            continue;
        }
        let account = family_transition::key_account_name(&op_id, KeyAccount::New);
        let Ok(Some(candidate)) = secrets.secret_get(&account) else {
            continue;
        };
        // The candidate must open the ACTUAL placed database.
        let conn = match Connection::open(db_path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        if apply_pragma_key(&conn, &candidate).is_err() || verify_key(&conn).is_err() {
            continue;
        }
        // Install absent-or-equal and read back. NEVER collapse a read error
        // into `None` (refuse reconciliation without mutation on Err).
        match secrets.secret_get(primary_account) {
            Ok(Some(k)) if k == candidate => return Some(candidate),
            Ok(Some(_)) => continue, // never overwrite differing primary in reconciliation
            Err(_) => {
                tracing::warn!(
                    operation = %op_id,
                    "refusing migration reconciliation: primary key lookup failed"
                );
                continue;
            }
            Ok(None) => {
                if secrets.secret_set(primary_account, candidate).is_ok()
                    && secrets.secret_get(primary_account).ok() == Some(Some(candidate))
                {
                    tracing::info!(
                        operation = %op_id,
                        "reconciled an interrupted migration from its protected key reference"
                    );
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Scan `.ferriscribe-transitions/*/{original,parked}/medical.db` for retained
/// plaintext SQLite recovery copies left after a legacy migration or plaintext
/// recovery. Rejects symlinks so external files are never misreported.
/// Check whether `path` begins with a plaintext SQLite WAL magic header
/// (`0x377f0682` little-endian or `0x377f0683` big-endian) without following
/// symlinks.
fn is_plaintext_wal(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() < 4 {
        return false;
    }
    let file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path)
        }
        #[cfg(not(unix))]
        {
            std::fs::File::open(path)
        }
    };
    let Ok(mut f) = file else {
        return false;
    };
    use std::io::Read;
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    magic == [0x37, 0x7f, 0x06, 0x82] || magic == [0x37, 0x7f, 0x06, 0x83]
}

/// Inspect `op_dir/journal.json` (without following symlinks) to see whether
/// this transition operation is a plaintext-to-encrypted `migration` (whose
/// preserved originals are guaranteed plaintext provenance).
///
/// NOTE (#R4-2): `native-recovery` is deliberately NOT inferred as plaintext
/// from journal kind alone because recovering a plaintext backup over an
/// existing encrypted database preserves an *encrypted* original under
/// `original/`. `native-recovery` families are classified per-family from
/// verified plaintext headers or an explicit durable `retirement-pending.json`
/// subdir list.
fn is_plaintext_migration_op(op_dir: &Path) -> bool {
    let journal_path = op_dir.join("journal.json");
    let Ok(meta) = std::fs::symlink_metadata(&journal_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok(bytes) = std::fs::read(&journal_path) else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    matches!(val.get("kind").and_then(|v| v.as_str()), Some("migration"))
}

/// Ordered plaintext DB family members: sidecars FIRST, main DB LAST so any
/// interrupted retirement retains the `medical.db` marker until all sidecars
/// are gone, AND discovery also recognizes orphaned/partially-zeroed members (#R2-9, #R3-2).
const PLAINTEXT_RETIRE_ORDER: &[&str] = &["medical.db-shm", "medical.db-wal", "medical.db"];

/// Durable marker file written inside a transition op directory BEFORE any
/// destructive overwrite begins and removed ONLY after every eligible member
/// in that op directory has been durably shredded and unlinked (#R3-2, #R4-1, #R4-2).
const RETIREMENT_PENDING_MARKER: &str = "retirement-pending.json";

/// Durable per-op retirement intent identifying the EXACT preserved family
/// subdirectories (`"original"` and/or `"parked"`) admitted as plaintext before
/// any overwrite starts so retries never broaden deletion to encrypted copies (#R4-2).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct RetirementPendingMarker {
    version: u32,
    subdirs: Vec<String>,
}

/// Read and parse `op_dir/retirement-pending.json` without following symlinks.
fn read_pending_retirement_marker(op_dir: &Path) -> Option<RetirementPendingMarker> {
    let marker = op_dir.join(RETIREMENT_PENDING_MARKER);
    let meta = std::fs::symlink_metadata(&marker).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let bytes = {
        #[cfg(unix)]
        {
            use std::io::Read;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&marker)
                .ok()?;
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).ok()?;
            buf
        }
        #[cfg(not(unix))]
        {
            std::fs::read(&marker).ok()?
        }
    };
    let parsed: RetirementPendingMarker = serde_json::from_slice(&bytes).ok()?;
    if parsed.version != 1 {
        return None;
    }
    let valid_subdirs: Vec<String> = parsed
        .subdirs
        .into_iter()
        .filter(|s| s == "original" || s == "parked")
        .collect();
    if valid_subdirs.is_empty() {
        return None;
    }
    Some(RetirementPendingMarker {
        version: 1,
        subdirs: valid_subdirs,
    })
}

/// Sync an already-pinned Unix directory descriptor and propagate any failure (#R4-3).
#[cfg(unix)]
fn sync_dir_fd_unix(dir_fd: std::os::unix::io::RawFd) -> DbResult<()> {
    // SAFETY: `dir_fd` is a verified open directory descriptor owned by the caller.
    if unsafe { libc::fsync(dir_fd) } != 0 {
        return Err(crate::DbError::Io(std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Durably record pending plaintext retirement intent for the exact eligible
/// `subdirs` inside the pinned `op_fd` BEFORE overwriting any member file.
///
/// Hardening (#R4-1, #R4-2, #R4-3):
/// - Creates new markers exclusively (`O_CREAT | O_EXCL | O_NOFOLLOW`, `0600`).
/// - If a marker already exists, opens WITHOUT `O_TRUNC`, validates regular
///   file, exact `(st_dev, st_ino)` identity, and `st_nlink == 1` BEFORE any
///   truncation or write (refusing symlinks and hard links).
/// - Merges any existing valid `subdirs` with the newly eligible `subdirs`.
/// - Calls `sync_all()` on the marker AND `fsync(op_fd)` on the pinned
///   operation directory, propagating any failure before destructive work.
#[cfg(unix)]
fn persist_retirement_marker_unix(
    op_fd: std::os::unix::io::RawFd,
    subdirs: &[&str],
) -> DbResult<()> {
    use std::ffi::CString;
    use std::io::{Read, Seek, Write};
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let c_name = CString::new(RETIREMENT_PENDING_MARKER).expect("static marker name");

    // 1. Try exclusive creation first so an existing file is NEVER truncated
    //    before file-type and link-count validation.
    let excl_fd = unsafe {
        libc::openat(
            op_fd,
            c_name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };

    let (mut file, mut merged_subdirs): (std::fs::File, Vec<String>) = if excl_fd >= 0 {
        // SAFETY: `excl_fd` is a newly created descriptor owned by `f`.
        let f = unsafe { std::fs::File::from_raw_fd(excl_fd) };
        let mut open_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(f.as_raw_fd(), &mut open_st) } != 0 {
            return Err(crate::DbError::Io(std::io::Error::last_os_error()));
        }
        if (open_st.st_mode & libc::S_IFMT) != libc::S_IFREG || open_st.st_nlink != 1 {
            return Err(crate::DbError::Other(
                "refusing unsafe newly created retirement marker".into(),
            ));
        }
        let _ = unsafe { libc::fchmod(f.as_raw_fd(), 0o600) };
        (f, Vec::new())
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(crate::DbError::Io(err));
        }
        // Marker already exists: validate type, identity, and nlink == 1 BEFORE
        // opening/modifying so a hard-linked marker can never truncate a victim inode.
        let mut pre_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                op_fd,
                c_name.as_ptr(),
                &mut pre_st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(crate::DbError::Io(std::io::Error::last_os_error()));
        }
        if (pre_st.st_mode & libc::S_IFMT) != libc::S_IFREG || pre_st.st_nlink != 1 {
            return Err(crate::DbError::Other(
                "refusing symlinked, non-regular, or hard-linked retirement marker".into(),
            ));
        }
        let open_fd = unsafe {
            libc::openat(
                op_fd,
                c_name.as_ptr(),
                libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if open_fd < 0 {
            return Err(crate::DbError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `open_fd` is a valid opened descriptor owned by `f`.
        let mut f = unsafe { std::fs::File::from_raw_fd(open_fd) };
        let mut open_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(f.as_raw_fd(), &mut open_st) } != 0 {
            return Err(crate::DbError::Io(std::io::Error::last_os_error()));
        }
        if (open_st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || open_st.st_dev != pre_st.st_dev
            || open_st.st_ino != pre_st.st_ino
            || open_st.st_nlink != 1
        {
            return Err(crate::DbError::Other(
                "refusing retirement marker whose identity or link count failed validation".into(),
            ));
        }
        let mut existing_bytes = Vec::new();
        f.read_to_end(&mut existing_bytes)
            .map_err(crate::DbError::Io)?;
        let existing_subs = serde_json::from_slice::<RetirementPendingMarker>(&existing_bytes)
            .ok()
            .filter(|m| m.version == 1)
            .map(|m| {
                m.subdirs
                    .into_iter()
                    .filter(|s| s == "original" || s == "parked")
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // Only now (after validating regular + single-link + identity) truncate and rewrite.
        f.set_len(0).map_err(crate::DbError::Io)?;
        f.seek(std::io::SeekFrom::Start(0))
            .map_err(crate::DbError::Io)?;
        let _ = unsafe { libc::fchmod(f.as_raw_fd(), 0o600) };
        (f, existing_subs)
    };

    for &sub in subdirs {
        if (sub == "original" || sub == "parked") && !merged_subdirs.iter().any(|s| s == sub) {
            merged_subdirs.push(sub.to_string());
        }
    }
    let marker = RetirementPendingMarker {
        version: 1,
        subdirs: merged_subdirs,
    };
    let payload = serde_json::to_string(&marker)
        .map_err(|e| crate::DbError::Other(format!("serialize retirement marker: {e}")))?;
    file.write_all(payload.as_bytes())
        .map_err(crate::DbError::Io)?;
    file.sync_all().map_err(crate::DbError::Io)?;
    drop(file);

    // Sync the already-pinned operation directory and propagate failures (#R4-3).
    sync_dir_fd_unix(op_fd)
}

#[cfg(unix)]
fn remove_retirement_marker_unix(op_fd: std::os::unix::io::RawFd) -> DbResult<()> {
    use std::ffi::CString;
    let c_name = CString::new(RETIREMENT_PENDING_MARKER).expect("static marker name");
    // SAFETY: `op_fd` is a verified open directory fd and `c_name` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(op_fd, c_name.as_ptr(), 0) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(crate::DbError::Io(err));
    }
    sync_dir_fd_unix(op_fd)
}

/// Shared classification rule for whether `sub_dir` (`original` or `parked`)
/// inside `op_dir` holds retained plaintext or interrupted-retirement files.
///
/// Eligibility rules (#R3-2, #R4-2):
/// 1. At least one regular non-symlink member in `PLAINTEXT_RETIRE_ORDER` exists.
/// 2. Durable `pending_marker` explicitly lists `sub_name` (resumes partially
///    zeroed files whose SQLite header was destroyed mid-shred WITHOUT broadening
///    to any other subdirectory).
/// 3. OR `is_migration_op` (`kind == "migration"`, guaranteed plaintext provenance).
/// 4. OR verified plaintext evidence on THIS exact `sub_dir` (`is_plaintext_db`
///    on existing `medical.db`, or `is_plaintext_wal` when `medical.db` is absent).
///    An encrypted `medical.db` preserved by `native-recovery` returns `false`.
fn sub_dir_has_retained_plaintext(
    sub_name: &str,
    sub_dir: &Path,
    is_migration_op: bool,
    pending_marker: Option<&RetirementPendingMarker>,
) -> bool {
    let any_member_exists = PLAINTEXT_RETIRE_ORDER.iter().any(|member| {
        std::fs::symlink_metadata(sub_dir.join(member))
            .map(|m| !m.file_type().is_symlink() && m.is_file())
            .unwrap_or(false)
    });
    if !any_member_exists {
        return false;
    }
    if pending_marker.is_some_and(|m| m.subdirs.iter().any(|s| s == sub_name)) {
        return true;
    }
    if is_migration_op {
        return true;
    }
    let main_path = sub_dir.join("medical.db");
    let main_exists = std::fs::symlink_metadata(&main_path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false);
    if main_exists {
        is_plaintext_db(&main_path).unwrap_or(false)
    } else {
        is_plaintext_wal(&sub_dir.join("medical.db-wal"))
    }
}

/// Scan `.ferriscribe-transitions/` under `data_dir` for retained plaintext
/// recovery members (`original/` and `parked/`).
///
/// Rejects symlinks at every directory level (`root`, `<op_id>`, `original`/`parked`)
/// and on each member file. Discovers intact plaintext families, orphaned
/// plaintext sidecars, AND partially overwritten files from an interrupted
/// retirement via the exact-subdir `retirement-pending.json` marker and
/// migration provenance — while never misclassifying encrypted originals
/// preserved by `native-recovery` (#R2-9, #R3-2, #R4-2).
pub fn find_retained_plaintext_recovery_copies(data_dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let root = data_dir.join(family_transition::TRANSITIONS_DIR_NAME);
    if std::fs::symlink_metadata(&root)
        .map(|m| m.file_type().is_symlink() || !m.is_dir())
        .unwrap_or(true)
    {
        return found;
    }
    let Ok(entries) = std::fs::read_dir(&root) else {
        return found;
    };
    for entry in entries.flatten() {
        let op_dir = entry.path();
        if std::fs::symlink_metadata(&op_dir)
            .map(|m| m.file_type().is_symlink() || !m.is_dir())
            .unwrap_or(true)
        {
            continue;
        }
        let is_migration_op = is_plaintext_migration_op(&op_dir);
        let pending_marker = read_pending_retirement_marker(&op_dir);
        for sub in ["original", "parked"] {
            let sub_dir = op_dir.join(sub);
            if std::fs::symlink_metadata(&sub_dir)
                .map(|m| m.file_type().is_symlink() || !m.is_dir())
                .unwrap_or(true)
            {
                continue;
            }
            if !sub_dir_has_retained_plaintext(
                sub,
                &sub_dir,
                is_migration_op,
                pending_marker.as_ref(),
            ) {
                continue;
            }
            for member in PLAINTEXT_RETIRE_ORDER {
                let candidate = sub_dir.join(member);
                let is_regular = std::fs::symlink_metadata(&candidate)
                    .map(|m| !m.file_type().is_symlink() && m.is_file())
                    .unwrap_or(false);
                if is_regular {
                    found.push(candidate);
                }
            }
        }
    }
    found
}

/// Retire one member inside a pinned non-symlink transition subdirectory using
/// handle-verified no-follow opening, hard-link rejection (`nlink > 1`),
/// error-propagating zero-overwrite + fsync, and identity-checked unlink
/// (#R2-1, #R3-3).
#[cfg(unix)]
fn retire_pinned_member_unix(sub_fd: std::os::unix::io::RawFd, name: &str) -> DbResult<bool> {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let c_name =
        CString::new(name).map_err(|_| crate::DbError::Other("invalid member filename".into()))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `sub_fd` is a verified open directory fd and `c_name` is NUL-terminated.
    let rc = unsafe { libc::fstatat(sub_fd, c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(crate::DbError::Io(err));
    }
    if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
        return Err(crate::DbError::Other(
            "refusing to retire symlinked plaintext recovery member".into(),
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(crate::DbError::Other(
            "refusing to retire non-regular plaintext recovery member".into(),
        ));
    }
    if st.st_nlink > 1 {
        return Err(crate::DbError::Other(
            "refusing to shred hard-linked plaintext recovery copy (nlink > 1)".into(),
        ));
    }

    // Open through the pinned directory fd without following symlinks.
    // SAFETY: `sub_fd` is a valid directory descriptor; returned fd is wrapped immediately.
    let fd = unsafe {
        libc::openat(
            sub_fd,
            c_name.as_ptr(),
            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(crate::DbError::Io(err));
    }
    // SAFETY: `fd` is a newly opened descriptor owned by `file`.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };

    let mut open_st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `file` owns a live fd.
    if unsafe { libc::fstat(file.as_raw_fd(), &mut open_st) } != 0 {
        return Err(crate::DbError::Io(std::io::Error::last_os_error()));
    }
    if (open_st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || open_st.st_dev != st.st_dev
        || open_st.st_ino != st.st_ino
    {
        return Err(crate::DbError::Other(
            "plaintext recovery member changed identity during open".into(),
        ));
    }
    if open_st.st_nlink > 1 {
        return Err(crate::DbError::Other(
            "refusing to shred hard-linked plaintext recovery copy (nlink > 1)".into(),
        ));
    }

    // Propagate overwrite AND flush failures BEFORE unlinking so partially
    // overwritten plaintext remains visible and retryable under the durable
    // pending-retirement marker (#R3-3).
    let len = open_st.st_size.max(0) as usize;
    if len > 0 {
        let zeros = vec![0u8; len.min(4 * 1024 * 1024)];
        let mut written = 0usize;
        while written < len {
            let n = (len - written).min(zeros.len());
            file.write_all(&zeros[..n]).map_err(crate::DbError::Io)?;
            written += n;
        }
        file.sync_all().map_err(crate::DbError::Io)?;
    }
    drop(file);

    // Re-verify the directory entry still points to the exact shredded inode.
    let mut post_st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `sub_fd` and `c_name` are valid.
    if unsafe {
        libc::fstatat(
            sub_fd,
            c_name.as_ptr(),
            &mut post_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(crate::DbError::Io(std::io::Error::last_os_error()));
    }
    if post_st.st_dev != open_st.st_dev || post_st.st_ino != open_st.st_ino {
        return Err(crate::DbError::Other(
            "plaintext recovery member changed identity before unlink".into(),
        ));
    }
    // SAFETY: `sub_fd` and `c_name` are valid.
    if unsafe { libc::unlinkat(sub_fd, c_name.as_ptr(), 0) } != 0 {
        return Err(crate::DbError::Io(std::io::Error::last_os_error()));
    }
    Ok(true)
}

#[cfg(unix)]
fn open_dir_child_nofollow(
    parent_fd: std::os::unix::io::RawFd,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid directory name")
    })?;
    // SAFETY: `parent_fd` is a live directory fd and `c_name` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            parent_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened directory descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// Windows pinned-directory retirement helpers (#R3-1 & #R3-3):
///
/// Opens every intermediate directory (`canonical` -> `.ferriscribe-transitions`
/// -> `<op_id>` -> `original`/`parked`) with `FILE_FLAG_BACKUP_SEMANTICS |
/// FILE_FLAG_OPEN_REPARSE_POINT` and WITHOUT `FILE_SHARE_DELETE`. On Windows,
/// omitting `FILE_SHARE_DELETE` on an open directory handle prevents any other
/// process from renaming, deleting, or replacing that directory with a junction
/// for the entire lifetime of the handle.
#[cfg(windows)]
mod win_retire {
    use std::io::{self, Seek, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA, FileDispositionInfo,
        GetFileInformationByHandle, SetFileInformationByHandle,
    };

    use super::{PLAINTEXT_RETIRE_ORDER, RETIREMENT_PENDING_MARKER};
    use crate::{DbError, DbResult};

    const DIR_LOCK_SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE; // no FILE_SHARE_DELETE
    const FILE_SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    fn get_info(f: &std::fs::File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `f` owns a valid Windows handle and `info` is valid for writes.
        let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as HANDLE, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    fn same_object(a: &BY_HANDLE_FILE_INFORMATION, b: &BY_HANDLE_FILE_INFORMATION) -> bool {
        a.dwVolumeSerialNumber == b.dwVolumeSerialNumber
            && a.nFileIndexHigh == b.nFileIndexHigh
            && a.nFileIndexLow == b.nFileIndexLow
    }

    /// Open a directory without following reparse points and lock it against
    /// rename/delete/junction-swap by omitting `FILE_SHARE_DELETE`.
    pub(super) fn pin_dir_locked(path: &Path) -> io::Result<std::fs::File> {
        let f = std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(DIR_LOCK_SHARE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let info = get_info(&f)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing reparse-point transition directory",
            ));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected directory, found non-directory",
            ));
        }
        Ok(f)
    }

    /// Persist `retirement-pending.json` inside a locked, verified `op_dir`
    /// without ever truncating a pre-existing file prior to regular-file +
    /// single-link (`nNumberOfLinks == 1`) validation (#R4-1, #R4-2).
    pub(super) fn persist_marker(op_dir: &Path, subdirs: &[&str]) -> DbResult<()> {
        use std::io::Read;
        let marker = op_dir.join(RETIREMENT_PENDING_MARKER);
        let excl = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&marker);

        let (mut f, mut merged_subdirs) = match excl {
            Ok(f) => {
                let info = get_info(&f).map_err(DbError::Io)?;
                if (info.dwFileAttributes
                    & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
                    != 0
                    || info.nNumberOfLinks != 1
                {
                    return Err(DbError::Other(
                        "refusing unsafe newly created retirement marker".into(),
                    ));
                }
                (f, Vec::new())
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // Existing marker: open WITHOUT truncation, validate regular
                // non-reparse file + nNumberOfLinks == 1 before modifying.
                let mut f = std::fs::OpenOptions::new()
                    .access_mode(FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES)
                    .share_mode(FILE_SHARE_READ)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(&marker)
                    .map_err(DbError::Io)?;
                let info = get_info(&f).map_err(DbError::Io)?;
                if (info.dwFileAttributes
                    & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
                    != 0
                    || info.nNumberOfLinks != 1
                {
                    return Err(DbError::Other(
                        "refusing reparse-point, directory, or hard-linked retirement marker"
                            .into(),
                    ));
                }
                let mut existing_bytes = Vec::new();
                f.read_to_end(&mut existing_bytes).map_err(DbError::Io)?;
                let existing_subs =
                    serde_json::from_slice::<super::RetirementPendingMarker>(&existing_bytes)
                        .ok()
                        .filter(|m| m.version == 1)
                        .map(|m| {
                            m.subdirs
                                .into_iter()
                                .filter(|s| s == "original" || s == "parked")
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                f.set_len(0).map_err(DbError::Io)?;
                f.seek(io::SeekFrom::Start(0)).map_err(DbError::Io)?;
                (f, existing_subs)
            }
            Err(e) => return Err(DbError::Io(e)),
        };

        for &sub in subdirs {
            if (sub == "original" || sub == "parked") && !merged_subdirs.iter().any(|s| s == sub) {
                merged_subdirs.push(sub.to_string());
            }
        }
        let payload = serde_json::to_string(&super::RetirementPendingMarker {
            version: 1,
            subdirs: merged_subdirs,
        })
        .map_err(|e| DbError::Other(format!("serialize retirement marker: {e}")))?;
        f.write_all(payload.as_bytes()).map_err(DbError::Io)?;
        f.sync_all().map_err(DbError::Io)?;
        Ok(())
    }

    pub(super) fn remove_marker(op_dir: &Path) -> DbResult<()> {
        let marker = op_dir.join(RETIREMENT_PENDING_MARKER);
        match std::fs::remove_file(&marker) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(DbError::Io(e)),
        }
    }

    /// Retire one member inside a locked, non-reparse `sub_dir` (whose
    /// ancestor chain is held open without `FILE_SHARE_DELETE` by the caller).
    /// Rejects reparse points, directories, and hard links (`nlink > 1`),
    /// propagates all overwrite/sync errors before unlinking, and deletes
    /// through a handle-verified `FileDispositionInfo` call.
    pub(super) fn retire_member_in_locked_dir(sub_dir: &Path, name: &str) -> DbResult<bool> {
        let target = sub_dir.join(name);
        let pin = match std::fs::OpenOptions::new()
            .access_mode(FILE_READ_DATA | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_ALL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&target)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(DbError::Io(e)),
        };
        let pin_info = get_info(&pin).map_err(DbError::Io)?;
        if (pin_info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
            != 0
        {
            return Err(DbError::Other(
                "refusing to retire reparse point or non-regular plaintext recovery member".into(),
            ));
        }
        if pin_info.nNumberOfLinks > 1 {
            return Err(DbError::Other(
                "refusing to shred hard-linked plaintext recovery copy (nlink > 1)".into(),
            ));
        }

        let len = ((pin_info.nFileSizeHigh as u64) << 32) | (pin_info.nFileSizeLow as u64);
        if len > 0 {
            let mut w = std::fs::OpenOptions::new()
                .access_mode(FILE_WRITE_DATA | FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_ALL)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&target)
                .map_err(DbError::Io)?;
            let w_info = get_info(&w).map_err(DbError::Io)?;
            if (w_info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
                != 0
                || !same_object(&pin_info, &w_info)
            {
                return Err(DbError::Other(
                    "plaintext recovery member changed identity during writable reopen".into(),
                ));
            }
            if w_info.nNumberOfLinks > 1 {
                return Err(DbError::Other(
                    "refusing to shred hard-linked plaintext recovery copy (nlink > 1)".into(),
                ));
            }
            w.seek(io::SeekFrom::Start(0)).map_err(DbError::Io)?;
            let zeros = vec![0u8; (len as usize).min(4 * 1024 * 1024)];
            let mut written = 0u64;
            while written < len {
                let n = ((len - written) as usize).min(zeros.len());
                w.write_all(&zeros[..n]).map_err(DbError::Io)?;
                written += n as u64;
            }
            w.sync_all().map_err(DbError::Io)?;
            drop(w);
        }

        let del = std::fs::OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_ALL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&target)
            .map_err(DbError::Io)?;
        let del_info = get_info(&del).map_err(DbError::Io)?;
        if (del_info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
            != 0
            || !same_object(&pin_info, &del_info)
        {
            return Err(DbError::Other(
                "plaintext recovery member changed identity before delete".into(),
            ));
        }
        let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: `del` is a valid handle opened with DELETE access and `disp` is live.
        let ok = unsafe {
            SetFileInformationByHandle(
                del.as_raw_handle() as HANDLE,
                FileDispositionInfo,
                (&disp as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(DbError::Io(io::Error::last_os_error()));
        }
        drop(del);
        drop(pin);
        Ok(true)
    }
}

/// Explicitly retire retained plaintext recovery copies under
/// `.ferriscribe-transitions/` after verifying the live `medical.db` is
/// encrypted (non-plaintext) and the caller holds an exclusive lease covering
/// `data_dir`.
///
/// Hardening (#R2-1, #R2-9, #R3-1, #R3-2, #R3-3):
/// - Pins every intermediate directory (`canonical` -> `.ferriscribe-transitions`
///   -> `<op_id>` -> `original`/`parked`) without following symlinks/junctions
///   (on Windows, holds directory handles without `FILE_SHARE_DELETE` so the
///   kernel prevents directory replacement throughout classification & delete).
/// - Persists a durable `retirement-pending.json` marker BEFORE any destructive
///   write and removes it ONLY after every member is durably shredded and
///   unlinked — interrupted overwrites remain discoverable even if the SQLite
///   header was already zeroed.
/// - Refuses symlinks, non-regular files, and hard links (`nlink > 1`) before
///   any destructive write.
/// - Propagates overwrite and `sync_all` errors before unlinking or incrementing
///   the retired count.
/// - Retires sidecars (`medical.db-shm`, `medical.db-wal`) BEFORE `medical.db`.
pub fn retire_plaintext_recovery_copies(data_dir: &Path, proof: &DataDirLease) -> DbResult<usize> {
    retire_plaintext_recovery_copies_with_token(data_dir, &proof.ownership_token())
}

/// Same as [`retire_plaintext_recovery_copies`], accepting an owned
/// [`DataDirOwnershipToken`] minted from a held [`DataDirLease`] so async
/// commands can offload multi-pass shredding to a blocking thread pool while
/// the caller retains the lease.
pub fn retire_plaintext_recovery_copies_with_token(
    data_dir: &Path,
    proof: &DataDirOwnershipToken,
) -> DbResult<usize> {
    let canonical = std::fs::canonicalize(data_dir)
        .map_err(|e| crate::DbError::Other(format!("canonicalize data dir: {e}")))?;
    if proof.canonical_dir() != canonical {
        return Err(crate::DbError::Other(
            "ownership proof does not cover this data directory".into(),
        ));
    }
    let live_db = canonical.join("medical.db");
    if !live_db.is_file() || is_plaintext_db(&live_db)? {
        return Err(crate::DbError::Other(
            "refusing to retire plaintext recovery copies while live medical.db is absent or unencrypted".into(),
        ));
    }

    let root = canonical.join(family_transition::TRANSITIONS_DIR_NAME);
    match std::fs::symlink_metadata(&root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(crate::DbError::Io(e)),
        Ok(m) if m.file_type().is_symlink() => {
            return Err(crate::DbError::Other(
                "refusing symlinked transitions directory".into(),
            ));
        }
        Ok(m) if !m.is_dir() => return Ok(0),
        Ok(_) => {}
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;

        let base_fd = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&canonical)
            .map_err(crate::DbError::Io)?;
        let root_fd = open_dir_child_nofollow(
            base_fd.as_raw_fd(),
            std::ffi::OsStr::new(family_transition::TRANSITIONS_DIR_NAME),
        )
        .map_err(crate::DbError::Io)?;

        let mut retired = 0usize;
        let entries = std::fs::read_dir(&root).map_err(crate::DbError::Io)?;
        for entry in entries {
            let entry = entry.map_err(crate::DbError::Io)?;
            let op_name = entry.file_name();
            let op_dir = entry.path();
            let op_meta = match std::fs::symlink_metadata(&op_dir) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if op_meta.file_type().is_symlink() || !op_meta.is_dir() {
                continue;
            }
            let op_fd = match open_dir_child_nofollow(root_fd.as_raw_fd(), &op_name) {
                Ok(f) => f,
                Err(_) => continue,
            };
            let is_migration_op = is_plaintext_migration_op(&op_dir);
            let pending_marker = read_pending_retirement_marker(&op_dir);

            let mut subs_to_retire = Vec::new();
            for sub in ["original", "parked"] {
                let sub_dir = op_dir.join(sub);
                let sub_meta = match std::fs::symlink_metadata(&sub_dir) {
                    Ok(m) => m,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(crate::DbError::Io(e)),
                };
                if sub_meta.file_type().is_symlink() {
                    return Err(crate::DbError::Other(
                        "refusing symlinked transition family directory".into(),
                    ));
                }
                if !sub_meta.is_dir() {
                    continue;
                }
                if sub_dir_has_retained_plaintext(
                    sub,
                    &sub_dir,
                    is_migration_op,
                    pending_marker.as_ref(),
                ) {
                    subs_to_retire.push(sub);
                }
            }
            if subs_to_retire.is_empty() {
                if pending_marker.is_some() {
                    remove_retirement_marker_unix(op_fd.as_raw_fd())?;
                }
                continue;
            }

            // Persist durable retirement intent for the exact eligible subdirs
            // BEFORE any destructive overwrite (#R3-2, #R4-1, #R4-2, #R4-3).
            persist_retirement_marker_unix(op_fd.as_raw_fd(), &subs_to_retire)?;

            for sub in subs_to_retire {
                let sub_fd = open_dir_child_nofollow(op_fd.as_raw_fd(), std::ffi::OsStr::new(sub))
                    .map_err(crate::DbError::Io)?;
                for member in PLAINTEXT_RETIRE_ORDER {
                    if retire_pinned_member_unix(sub_fd.as_raw_fd(), member)? {
                        retired += 1;
                    }
                }
                // Durably commit member unlinks inside `sub_fd` before clearing
                // the op-level pending marker (#R4-3).
                sync_dir_fd_unix(sub_fd.as_raw_fd())?;
            }

            // Only clear the durable marker once every member has been durably
            // overwritten, synced, and unlinked.
            remove_retirement_marker_unix(op_fd.as_raw_fd())?;
        }
        drop(root_fd);
        drop(base_fd);
        Ok(retired)
    }

    #[cfg(windows)]
    {
        // Pin canonical -> .ferriscribe-transitions without FILE_SHARE_DELETE
        // so neither can be replaced by a junction while retirement runs (#R3-1).
        let _base_lock = win_retire::pin_dir_locked(&canonical).map_err(crate::DbError::Io)?;
        let _root_lock = win_retire::pin_dir_locked(&root).map_err(crate::DbError::Io)?;

        let mut retired = 0usize;
        let entries = std::fs::read_dir(&root).map_err(crate::DbError::Io)?;
        for entry in entries {
            let entry = entry.map_err(crate::DbError::Io)?;
            let op_dir = entry.path();
            let _op_lock = match win_retire::pin_dir_locked(&op_dir) {
                Ok(h) => h,
                Err(_) => continue,
            };
            let is_migration_op = is_plaintext_migration_op(&op_dir);
            let pending_marker = read_pending_retirement_marker(&op_dir);

            let mut pinned_subs = Vec::new();
            let mut sub_names = Vec::new();
            for sub in ["original", "parked"] {
                let sub_dir = op_dir.join(sub);
                let sub_lock = match win_retire::pin_dir_locked(&sub_dir) {
                    Ok(h) => h,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(crate::DbError::Io(e)),
                };
                if sub_dir_has_retained_plaintext(
                    sub,
                    &sub_dir,
                    is_migration_op,
                    pending_marker.as_ref(),
                ) {
                    pinned_subs.push((sub_dir, sub_lock));
                    sub_names.push(sub);
                }
            }
            if pinned_subs.is_empty() {
                if pending_marker.is_some() {
                    win_retire::remove_marker(&op_dir)?;
                }
                continue;
            }

            win_retire::persist_marker(&op_dir, &sub_names)?;
            for (sub_dir, _sub_lock) in pinned_subs {
                for member in PLAINTEXT_RETIRE_ORDER {
                    if win_retire::retire_member_in_locked_dir(&sub_dir, member)? {
                        retired += 1;
                    }
                }
            }
            win_retire::remove_marker(&op_dir)?;
        }
        Ok(retired)
    }

    #[cfg(not(any(unix, windows)))]
    {
        Err(crate::DbError::Other(
            "plaintext retirement requires Unix or Windows pinned directory handle verification"
                .into(),
        ))
    }
}

fn transition_err(e: family_transition::TransitionError) -> crate::DbError {
    crate::DbError::Other(format!("{e}"))
}

/// Checkpoint the DB's WAL into the main file, then remove `-wal`/`-shm`.
///
/// Harmless on non-WAL databases (`PRAGMA wal_checkpoint` no-ops, the
/// sidecars don't exist).
///
/// D1/DB-05 (DB-safety plan 2026-11-05): the checkpoint's result row
/// `(busy, log, checkpointed)` is READ, not discarded by `execute_batch`.
/// An incomplete or blocked checkpoint (busy != 0, or fewer frames
/// checkpointed than the log holds) is an ERROR — the caller must not
/// proceed to sidecar removal, because a non-empty WAL may hold the only
/// copy of committed transactions.
/// Actual checkpoint row, not a presumed success or a frame-count error payload.
struct CheckpointStatus {
    busy: i64,
    log: i64,
    checkpointed: i64,
}
impl CheckpointStatus {
    fn diagnostic(&self) -> Option<crate::diagnostics::DiagnosticRecord> {
        (self.busy != 0 || self.checkpointed < self.log).then(|| {
            crate::diagnostics::DiagnosticRecord::new(
                crate::diagnostics::DiagnosticCategory::CheckpointRefused,
                1,
            )
        })
    }
}

fn checkpoint_status(conn: &Connection) -> DbResult<CheckpointStatus> {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        Ok(CheckpointStatus {
            busy: row.get(0)?,
            log: row.get(1)?,
            checkpointed: row.get(2)?,
        })
    })
    .map_err(|e| crate::DbError::Other(format!("wal checkpoint: {e}")))
}

fn checkpoint_and_clear_wal(db_path: &Path) -> DbResult<()> {
    let conn = Connection::open(db_path)
        .map_err(|e| crate::DbError::Other(format!("wal checkpoint open: {e}")))?;
    // Establish SQLite-level writer exclusion BEFORE checkpointing so a
    // foreign writer cannot commit new frames between checkpoint and
    // normalization. Never drop the connection and unlink sidecars unlocked.
    conn.execute_batch("PRAGMA busy_timeout = 0; PRAGMA locking_mode = EXCLUSIVE;")
        .map_err(|e| crate::DbError::Other(format!("wal exclusive lock setup: {e}")))?;
    conn.execute_batch("BEGIN EXCLUSIVE; COMMIT;")
        .map_err(|e| {
            crate::DbError::Other(format!(
                "cannot establish exclusive SQLite writer lock before checkpoint: {e}"
            ))
        })?;
    let status = checkpoint_status(&conn)?;
    let CheckpointStatus {
        busy,
        log,
        checkpointed,
    } = status;
    if status.diagnostic().is_some() && busy != 0 {
        return Err(crate::DbError::Other(format!(
            "wal checkpoint did not complete (busy={busy}): another connection still holds \
             the WAL; refusing to drop sidecar files that may contain committed transactions"
        )));
    }
    if checkpointed < log {
        return Err(crate::DbError::Other(format!(
            "wal checkpoint incomplete: {checkpointed} of {log} frames checkpointed; \
             refusing to drop sidecar files that may contain committed transactions"
        )));
    }
    // Transition out of WAL mode while holding SQLite's exclusive lock so
    // SQLite itself removes -wal and -shm atomically under writer exclusion.
    let mode: String = conn
        .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
        .map_err(|e| crate::DbError::Other(format!("leave WAL mode under exclusive lock: {e}")))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(crate::DbError::Other(format!(
            "could not leave WAL mode under exclusive lock (journal_mode={mode}); \
             refusing to continue"
        )));
    }
    let _ = conn.execute_batch("PRAGMA locking_mode = NORMAL; SELECT count(*) FROM sqlite_master;");
    drop(conn);
    if wal_has_frames(db_path) {
        return Err(crate::DbError::Other(
            "WAL sidecar still contains frames after exclusive checkpoint — refusing migration"
                .into(),
        ));
    }
    Ok(())
}

/// Guarded sidecar cleanup — used by tests to assert a non-empty WAL is
/// never silently deleted.
#[cfg(test)]
fn remove_wal_sidecars_guarded(db_path: &Path) -> bool {
    let wal = db_path.with_extension("db-wal");
    let shm = db_path.with_extension("db-shm");
    if let Ok(md) = std::fs::metadata(&wal)
        && md.len() > 0
    {
        return false;
    }
    let _ = std::fs::remove_file(&wal);
    let _ = std::fs::remove_file(&shm);
    true
}

/// True if the `-wal` sidecar exists and contains any bytes (i.e. frames
/// that may not be in the main file yet).
fn wal_has_frames(db_path: &Path) -> bool {
    wal_sidecar_paths(db_path)
        .first()
        .is_some_and(|wal| std::fs::metadata(wal).is_ok_and(|m| m.len() > 0))
}

fn wal_sidecar_paths(db_path: &Path) -> [std::path::PathBuf; 2] {
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    let mut shm = db_path.as_os_str().to_os_string();
    shm.push("-shm");
    [std::path::PathBuf::from(wal), std::path::PathBuf::from(shm)]
}

/// Compare row counts table-by-table between the plaintext and encrypted DBs.
/// Returns Err on any mismatch. Used internally by `migrate_plaintext_to_encrypted`
/// but exposed for diagnostic use too.
fn verify_row_counts(
    plaintext_path: &Path,
    encrypted_path: &Path,
    db_key: &[u8; 32],
) -> DbResult<()> {
    let plaintext = Connection::open(plaintext_path)
        .map_err(|e| crate::DbError::Other(format!("verify open plaintext: {e}")))?;
    let encrypted = Connection::open(encrypted_path)
        .map_err(|e| crate::DbError::Other(format!("verify open encrypted: {e}")))?;
    apply_pragma_key(&encrypted, db_key)
        .map_err(|e| crate::DbError::Other(format!("verify pragma key: {e}")))?;

    let tables = list_user_tables(&plaintext)?;
    for table in tables {
        let plaintext_count: i64 = plaintext
            .query_row(&format!("SELECT count(*) FROM \"{table}\""), [], |row| {
                row.get(0)
            })
            .map_err(|e| crate::DbError::Other(format!("count plaintext.{table}: {e}")))?;
        let encrypted_count: i64 = encrypted
            .query_row(&format!("SELECT count(*) FROM \"{table}\""), [], |row| {
                row.get(0)
            })
            .map_err(|e| crate::DbError::Other(format!("count encrypted.{table}: {e}")))?;
        if plaintext_count != encrypted_count {
            return Err(crate::DbError::Other(format!(
                "row count mismatch in table {table}: plaintext={plaintext_count}, encrypted={encrypted_count}"
            )));
        }
    }
    Ok(())
}

fn list_user_tables(conn: &Connection) -> DbResult<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")
        .map_err(|e| crate::DbError::Other(format!("list tables: {e}")))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| crate::DbError::Other(format!("list tables iter: {e}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| crate::DbError::Other(format!("list tables collect: {e}")))?;
    // Defensive: table names are interpolated into a double-quoted identifier
    // in verify_row_counts. Reject any name that isn't a plain SQL identifier
    // (starts with letter/underscore, alphanumeric+underscore only) so a
    // hostile name containing a double-quote or backtick can't break out of
    // the quoting. Real tables created by this app always match this pattern.
    let valid = names
        .into_iter()
        .filter(|n| is_safe_identifier(n))
        .collect();
    Ok(valid)
}

/// True iff `name` is a plain SQL identifier: starts with ASCII letter or
/// underscore, followed by ASCII letters/digits/underscores. Used to guard
/// identifier interpolation against injection.
fn is_safe_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// ─────────────────────────────────────────────────────────────────────
// Tests (Stage12 D2: the migration runs through the family-transition
// coordinator under a BORROWED exclusive proof; a synthetic in-memory
// secret store replaces the OS keychain).
// ─────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;
    use crate::family_transition::{
        FaultAction, FaultPoint, KEY_ACCOUNT_PREFIX, TransitionKind, TransitionSecretStore,
    };
    use crate::ownership::{DataDirLease, LeaseMode};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// In-memory secret store (the test double for the caller-supplied
    /// protected store; production callers wrap the OS keychain).
    #[derive(Default)]
    struct MemStore {
        secrets: Mutex<HashMap<String, [u8; 32]>>,
    }

    impl MemStore {
        fn get_raw(&self, account: &str) -> Option<[u8; 32]> {
            self.secrets.lock().unwrap().get(account).copied()
        }
    }

    impl TransitionSecretStore for MemStore {
        fn secret_get(&self, account: &str) -> Result<Option<[u8; 32]>, String> {
            Ok(self.secrets.lock().unwrap().get(account).copied())
        }
        fn secret_set(&self, account: &str, key: [u8; 32]) -> Result<(), String> {
            self.secrets
                .lock()
                .unwrap()
                .insert(account.to_string(), key);
            Ok(())
        }
        fn secret_delete(&self, account: &str) -> Result<(), String> {
            self.secrets.lock().unwrap().remove(account);
            Ok(())
        }
    }

    const PRIMARY: &str = "db-key";

    /// Serialize migration tests: the fault seam is global, so arming in
    /// one test must not fire inside another. Acquires the ONE crate-wide
    /// fault lock (`family_transition::fault_test_lock`, shared with the
    /// family_transition `FaultGuard`) — a private second mutex here raced
    /// the same registry (observed as a leaked `Fault("after-park")` in
    /// the q9 compound test and an unexpected `Ok` in this module's
    /// injected-failure tests).
    struct MigGuard {
        _guard: std::sync::MutexGuard<'static, ()>,
    }
    impl MigGuard {
        fn acquire() -> Self {
            let g = crate::family_transition::fault_test_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::family_transition::reset_faults();
            MigGuard { _guard: g }
        }
    }
    impl Drop for MigGuard {
        fn drop(&mut self) {
            crate::family_transition::reset_faults();
        }
    }

    /// A fixture data dir + plaintext DB + borrowed AppOwner proof on it.
    struct Fixture {
        _dir: tempfile::TempDir,
        data: PathBuf,
        db: PathBuf,
        _lease: DataDirLease,
        store: MemStore,
    }

    fn fixture(seed: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db = data.join("medical.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE recordings (id TEXT, transcript TEXT); \
             INSERT INTO recordings VALUES ('r1', '{seed}');"
        ))
        .unwrap();
        drop(conn);
        let lease = crate::ownership::try_acquire_exclusive(&data, LeaseMode::AppOwner).unwrap();
        Fixture {
            _dir: dir,
            data,
            db,
            _lease: lease,
            store: MemStore::default(),
        }
    }

    #[test]
    fn apply_pragma_key_does_not_error_on_in_memory_db() {
        let conn = Connection::open_in_memory().unwrap();
        let key = [0xABu8; 32];
        apply_pragma_key(&conn, &key).expect("pragma key");
    }

    /// D6 recovery authority: a from-path recovery admits the PARKED
    /// original family's pre-existing primary key. The migration must
    /// (1) replace the live primary with the fresh candidate,
    /// (2) preserve the admitted key under the operation's PROTECTED old
    ///     account, and
    /// (3) still carry the data through to an encrypted DB that opens with
    ///     the candidate.
    #[test]
    fn recovery_authority_replaces_admitted_primary_and_preserves_old() {
        let _g = MigGuard::acquire();
        let fx = fixture("recovery-arm");
        let old_key = [0x77u8; 32];
        fx.store.secret_set(PRIMARY, old_key).unwrap();

        let outcome = migrate_plaintext_to_encrypted_with_authority(
            &fx.db,
            &fx._lease,
            &fx.store,
            PRIMARY,
            MigrationAuthority::Recovery {
                admitted_primary: Some(old_key),
            },
        )
        .expect("recovery-authority migration");

        // (1) The live primary is the FRESH candidate, not the parked key.
        assert_ne!(outcome.db_key, old_key);
        assert_eq!(fx.store.get_raw(PRIMARY), Some(outcome.db_key));

        // (2) The admitted key survives under the protected old account
        // (reference recorded in the journal — no key bytes on disk).
        let old_account = crate::family_transition::key_account_name(
            &outcome.operation_id,
            crate::family_transition::KeyAccount::Old,
        );
        assert_eq!(
            fx.store.get_raw(&old_account),
            Some(old_key),
            "admitted parked-family key must be preserved under the protected old account"
        );

        // (3) The placed DB is encrypted and opens with the candidate.
        assert!(!is_plaintext_db(&fx.db).unwrap());
        let conn = Connection::open(&fx.db).unwrap();
        apply_pragma_key(&conn, &outcome.db_key).unwrap();
        let t: String = conn
            .query_row("SELECT transcript FROM recordings WHERE id='r1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(t, "recovery-arm");
    }

    /// D6 generation discipline is NOT weakened by recovery authority: if
    /// the primary changed between the caller's admission and the commit,
    /// the migration refuses (needs-reconciliation), rolls the original
    /// family back, and the plaintext DB stays in place.
    #[test]
    fn recovery_authority_refuses_when_primary_changed_since_admission() {
        let _g = MigGuard::acquire();
        let fx = fixture("late-writer-key");
        // The store's actual primary differs from what the recovery caller
        // admitted — an intervening keychain write.
        let actual = [0x02u8; 32];
        fx.store.secret_set(PRIMARY, actual).unwrap();
        let admitted = [0x01u8; 32];

        let err = migrate_plaintext_to_encrypted_with_authority(
            &fx.db,
            &fx._lease,
            &fx.store,
            PRIMARY,
            MigrationAuthority::Recovery {
                admitted_primary: Some(admitted),
            },
        )
        .expect_err("changed primary must refuse");

        let msg = format!("{err}");
        assert!(
            msg.contains("primary key changed between admission and commit"),
            "error must name the generation refusal, got: {msg}"
        );
        // commit_keys marks the operation needs-reconciliation BEFORE the
        // error escapes, so the conditional rollback is intentionally
        // skipped: the placed encrypted family stays, the original stays
        // parked, and BOTH protected key references are retained for
        // explicit reconciliation. Assert exactly that:
        // (1) the live primary was NOT mutated by the refused commit;
        assert_eq!(
            fx.store.get_raw(PRIMARY),
            Some(actual),
            "a refused commit must never mutate the live primary"
        );
        // (2) the placed family is encrypted and opens with the candidate
        // retained under the operation's PROTECTED new account —
        // recoverable, not lost.
        assert!(
            !is_plaintext_db(&fx.db).unwrap(),
            "the placed (encrypted) family must remain for reconciliation"
        );
        let transitions = fx.data.join(crate::family_transition::TRANSITIONS_DIR_NAME);
        let op_id = std::fs::read_dir(&transitions)
            .expect("transitions dir")
            .flatten()
            .find(|e| e.path().is_dir())
            .expect("one operation directory")
            .file_name()
            .to_string_lossy()
            .to_string();
        let new_account = crate::family_transition::key_account_name(
            &op_id,
            crate::family_transition::KeyAccount::New,
        );
        let candidate = fx
            .store
            .get_raw(&new_account)
            .expect("protected candidate key retained");
        let conn = Connection::open(&fx.db).unwrap();
        apply_pragma_key(&conn, &candidate).unwrap();
        let t: String = conn
            .query_row("SELECT transcript FROM recordings WHERE id='r1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(t, "late-writer-key");
    }

    #[test]
    fn is_plaintext_db_returns_false_for_missing_file() {
        let path = std::path::PathBuf::from("/nonexistent/path.db");
        let result = is_plaintext_db(&path).unwrap();
        assert!(!result);
    }

    #[test]
    fn is_plaintext_db_recognizes_sqlite_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE t(x);").unwrap();
        drop(conn);
        assert!(is_plaintext_db(&path).unwrap());
    }

    #[test]
    fn migration_through_coordinator_carries_rows_and_retains_recovery_copy() {
        let _g = MigGuard::acquire();
        let fx = fixture("hello");
        let outcome = migrate_plaintext_to_encrypted(&fx.db, &fx._lease, &fx.store, PRIMARY)
            .expect("migration");
        // DB is encrypted at the original path and opens with the returned
        // candidate key.
        assert!(!is_plaintext_db(&fx.db).unwrap());
        let conn = Connection::open(&fx.db).unwrap();
        apply_pragma_key(&conn, &outcome.db_key).unwrap();
        let t: String = conn
            .query_row("SELECT transcript FROM recordings WHERE id='r1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(t, "hello");
        // D4: the plaintext recovery copy is RETAINED privately, disclosed,
        // never silently deleted at success.
        assert!(!outcome.backup_deleted);
        let recovery = outcome
            .plaintext_recovery_copy
            .expect("recovery copy retained");
        let canonical_data = std::fs::canonicalize(&fx.data).unwrap();
        assert!(
            recovery.starts_with(&canonical_data),
            "recovery copy is private to the op dir: {}",
            recovery.display()
        );
        assert!(
            is_plaintext_db(&recovery).unwrap(),
            "recovery copy is the original plaintext"
        );
        // The candidate key was committed: primary installed + protected
        // operation account holds the same key.
        assert_eq!(fx.store.get_raw(PRIMARY), Some(outcome.db_key));
        assert_eq!(
            fx.store
                .get_raw(&format!("{KEY_ACCOUNT_PREFIX}{}:new", outcome.operation_id)),
            Some(outcome.db_key)
        );
        // No plaintext sidecars beside the new encrypted main.
        assert!(!fx.data.join("medical.db-wal").exists());
        assert!(!fx.data.join("medical.db-shm").exists());
    }

    #[test]
    fn migration_folds_wal_frames_and_clears_sidecars() {
        let _g = MigGuard::acquire();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let data = dir.path().join("data");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let src_path = src.join("medical.db");
        let path = data.join("medical.db");
        // Simulate a crashed plaintext session: committed frames live only in
        // -wal, and no live foreign writer holds SQLite locks anymore.
        {
            let writer = Connection::open(&src_path).unwrap();
            writer
                .execute_batch(
                    "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; \
                     CREATE TABLE t(x); INSERT INTO t VALUES (42);",
                )
                .unwrap();
            std::fs::copy(&src_path, &path).unwrap();
            std::fs::copy(
                src_path.with_file_name("medical.db-wal"),
                path.with_file_name("medical.db-wal"),
            )
            .unwrap();
        }
        assert!(path.with_file_name("medical.db-wal").exists());
        let lease = crate::ownership::try_acquire_exclusive(&data, LeaseMode::AppOwner).unwrap();
        let store = MemStore::default();
        let outcome =
            migrate_plaintext_to_encrypted(&path, &lease, &store, PRIMARY).expect("migrate");
        for sidecar in wal_sidecar_paths(&path) {
            assert!(!sidecar.exists(), "{} must not survive", sidecar.display());
        }
        let reader = Connection::open(&path).unwrap();
        apply_pragma_key(&reader, &outcome.db_key).unwrap();
        let x: i64 = reader
            .query_row("SELECT x FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(x, 42, "the WAL-committed row made it into the encrypted DB");
        // Finding #10: retained plaintext recovery copy is detectable and explicitly retirable.
        assert!(
            !find_retained_plaintext_recovery_copies(&data).is_empty(),
            "retained plaintext recovery copy must be reported"
        );
        let retired = retire_plaintext_recovery_copies(&data, &lease).expect("retire plaintext");
        assert!(retired >= 1);
        assert!(find_retained_plaintext_recovery_copies(&data).is_empty());
    }

    #[test]
    fn open_foreign_writer_blocks_wal_checkpoint_and_preserves_wal() {
        let _g = MigGuard::acquire();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let path = data.join("medical.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x); INSERT INTO t VALUES (42);")
            .unwrap();
        let lease = crate::ownership::try_acquire_exclusive(&data, LeaseMode::AppOwner).unwrap();
        let store = MemStore::default();
        let err = migrate_plaintext_to_encrypted(&path, &lease, &store, PRIMARY).unwrap_err();
        assert!(
            err.to_string().contains("exclusive SQLite writer lock")
                || err.to_string().contains("checkpoint"),
            "unexpected error: {err}"
        );
        assert!(path.with_file_name("medical.db-wal").exists());
    }

    // ── D1 (DB-05) guards, retained under the coordinator path ─────────

    #[test]
    fn busy_checkpoint_refuses_and_preserves_committed_frames() {
        let _g = MigGuard::acquire();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let path = data.join("medical.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x); INSERT INTO t VALUES (1); INSERT INTO t VALUES (2); CREATE TABLE synthetic_private(value); INSERT INTO synthetic_private VALUES ('SYNTHETIC_E18_NOTE_ID_PATH_SQL_KEY_ERROR');")
            .unwrap();
        let wal = path.with_file_name("medical.db-wal");
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM t;")
            .unwrap();

        let lease = crate::ownership::try_acquire_exclusive(&data, LeaseMode::AppOwner).unwrap();
        let store = MemStore::default();
        let probe = Connection::open(&path).unwrap();
        let safe = checkpoint_status(&probe).unwrap().diagnostic().unwrap();
        assert_eq!(
            serde_json::to_value(safe).unwrap(),
            serde_json::json!({"category":"checkpoint_refused","count":1}),
            "E18_CHECKPOINT_NO_RAW_FIELDS"
        );
        drop(probe);
        let result = migrate_plaintext_to_encrypted(&path, &lease, &store, PRIMARY);
        assert!(
            result.is_err(),
            "an incomplete (busy) checkpoint must abort"
        );
        assert!(
            wal.exists(),
            "the WAL holding committed frames must survive"
        );
        assert!(
            is_plaintext_db(&path).unwrap(),
            "the original stays plaintext on refusal"
        );
        assert_eq!(
            store.get_raw(PRIMARY),
            None,
            "no key was committed on refusal"
        );

        drop(reader);
        let check = Connection::open(&path).unwrap();
        let n: i64 = check
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "both committed rows survive the refusal");
        drop(check);
        drop(writer);
        drop(lease);
        let lease2 = crate::ownership::try_acquire_exclusive(&data, LeaseMode::AppOwner).unwrap();
        let store2 = MemStore::default();
        let outcome =
            migrate_plaintext_to_encrypted(&path, &lease2, &store2, PRIMARY).expect("retry");
        let enc = Connection::open(&path).unwrap();
        apply_pragma_key(&enc, &outcome.db_key).unwrap();
        let n: i64 = enc
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "the retry carries every committed row");
    }

    #[test]
    fn post_park_failure_conditional_rollback_preserves_the_original() {
        let _g = MigGuard::acquire();
        let fx = fixture("rollback-me");
        // Deterministic failure AFTER the original was parked (between park
        // and place): the coordinator's conditional rollback must restore
        // the original family byte-verified.
        let probe = FamilyTransition::begin(&fx.data, TransitionKind::Migration).unwrap();
        probe
            .arm_fault(FaultPoint::AfterPark, FaultAction::ReturnError)
            .unwrap();
        drop(probe);

        let result = migrate_plaintext_to_encrypted(&fx.db, &fx._lease, &fx.store, PRIMARY);
        let err = result.expect_err("injected post-park failure must surface");
        let msg = format!("{err}");
        assert!(
            msg.contains("restored") || msg.contains("reconciliation"),
            "the error must state the recovery outcome: {msg}"
        );
        // The original plaintext DB is back in place, readable, unencrypted.
        assert!(
            is_plaintext_db(&fx.db).unwrap(),
            "rollback restored the plaintext family"
        );
        let check = Connection::open(&fx.db).unwrap();
        let n: i64 = check
            .query_row("SELECT count(*) FROM recordings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "rollback preserved the data");
        // No key committed on the failed leg.
        assert_eq!(fx.store.get_raw(PRIMARY), None);
    }

    #[test]
    fn guarded_cleanup_refuses_nonempty_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain.db");
        let [wal, shm] = wal_sidecar_paths(&path);
        std::fs::write(&path, b"SQLite format 3\0...").unwrap();
        std::fs::write(&wal, [0u8; 1024]).unwrap();
        std::fs::write(&shm, [0u8; 64]).unwrap();

        assert!(
            !remove_wal_sidecars_guarded(&path),
            "a non-empty WAL must not be deleted"
        );
        assert!(wal.exists() && shm.exists());
        std::fs::write(&wal, []).unwrap();
        assert!(remove_wal_sidecars_guarded(&path));
        assert!(!wal.exists() && !shm.exists());
    }

    // ── D2 proof-scope and reconciliation ──────────────────────────────

    #[test]
    fn mismatched_proof_refuses_before_any_mutation() {
        let _g = MigGuard::acquire();
        let fx = fixture("scoped");
        // A proof over a DIFFERENT data directory.
        let other_dir = tempfile::tempdir().unwrap();
        let other_lease =
            crate::ownership::try_acquire_exclusive(other_dir.path(), LeaseMode::AppOwner).unwrap();
        let result = migrate_plaintext_to_encrypted(&fx.db, &other_lease, &fx.store, PRIMARY);
        assert!(
            result.is_err(),
            "a proof from another data dir must not authorize"
        );
        assert!(is_plaintext_db(&fx.db).unwrap(), "nothing was mutated");
        assert_eq!(fx.store.get_raw(PRIMARY), None);
    }

    #[test]
    fn interrupted_migration_reconciles_from_the_protected_key_reference() {
        let _g = MigGuard::acquire();
        let fx = fixture("reconcile");
        let outcome = migrate_plaintext_to_encrypted(&fx.db, &fx._lease, &fx.store, PRIMARY)
            .expect("migration");
        // Simulate the crash window: the encrypted family is placed and the
        // protected reference exists, but the PRIMARY was never installed
        // (or was lost).
        let wiped = MemStore::default();
        let protected = format!("{KEY_ACCOUNT_PREFIX}{}:new", outcome.operation_id);
        wiped
            .secrets
            .lock()
            .unwrap()
            .insert(protected.clone(), outcome.db_key);
        let key = reconcile_pending_migration(&fx.db, &wiped, PRIMARY)
            .expect("reconciliation installs the protected candidate");
        assert_eq!(key, outcome.db_key);
        assert_eq!(wiped.get_raw(PRIMARY), Some(outcome.db_key));
        // The reconciled key opens the actual placed family.
        let conn = Connection::open(&fx.db).unwrap();
        apply_pragma_key(&conn, &key).unwrap();
        verify_key(&conn).expect("opens");
    }

    #[test]
    fn reconciliation_never_installs_a_key_that_does_not_open_the_db() {
        let _g = MigGuard::acquire();
        let fx = fixture("no-reconcile");
        let outcome = migrate_plaintext_to_encrypted(&fx.db, &fx._lease, &fx.store, PRIMARY)
            .expect("migration");
        // A protected reference holding a WRONG key must not be installed.
        let wrong = MemStore::default();
        let protected = format!("{KEY_ACCOUNT_PREFIX}{}:new", outcome.operation_id);
        wrong
            .secrets
            .lock()
            .unwrap()
            .insert(protected, [0x99u8; 32]);
        assert_eq!(
            reconcile_pending_migration(&fx.db, &wrong, PRIMARY),
            None,
            "a candidate that fails to open the DB is never installed"
        );
        assert_eq!(wrong.get_raw(PRIMARY), None);
    }

    #[test]
    fn late_writer_after_checkpoint_before_placement_refuses_deterministically() {
        let _g = MigGuard::acquire();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let path = data.join("medical.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
                .unwrap();
        }
        let lease = crate::ownership::try_acquire_exclusive(&data, LeaseMode::AppOwner).unwrap();
        let store = MemStore::default();
        // A REAL foreign writer commits in the window between our
        // checkpoint and placement (deterministic interleaving via the
        // test-gated Run fault at the pre-park boundary).
        let late_path = path.clone();
        let probe = FamilyTransition::begin(&data, TransitionKind::Migration).unwrap();
        probe
            .arm_fault(
                FaultPoint::BeforePark,
                FaultAction::Run(Box::new(move || {
                    let writer = Connection::open(&late_path).unwrap();
                    writer
                        .execute_batch("PRAGMA journal_mode=WAL; INSERT INTO t VALUES (999);")
                        .unwrap();
                })),
            )
            .unwrap();
        drop(probe);
        let result = migrate_plaintext_to_encrypted(&path, &lease, &store, PRIMARY);
        let err = result.expect_err("a late writer must refuse the migration");
        let msg = format!("{err}");
        assert!(
            msg.contains("intervening writer")
                || msg.contains("MemberChanged")
                || msg.contains("concurrent writer"),
            "the refusal must name the late-writer cause: {msg}"
        );
        // The late commit is NOT lost: the plaintext DB still opens and
        // holds it (or its WAL is preserved).
        let check = Connection::open(&path).unwrap();
        let n: i64 = check
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "the foreign commit survives the refusal");
    }

    #[test]
    fn migration_outcome_debug_redacts_db_key() {
        let outcome = MigrationOutcome {
            encrypted_path: PathBuf::from("/tmp/medical.db"),
            backup_deleted: false,
            plaintext_recovery_copy: None,
            db_key: [0xDEu8; 32],
            operation_id: "op-123".into(),
        };
        let rendered = format!("{outcome:?}");
        assert!(
            rendered.contains("[REDACTED]"),
            "Debug must redact db_key: {rendered}"
        );
        assert!(
            !rendered.contains("222, 222"),
            "Debug must never format raw key bytes: {rendered}"
        );
    }

    #[test]
    fn protected_candidate_key_readback_mismatch_never_leaks_key_bytes() {
        struct BadReadbackStore {
            inner: MemStore,
            wrong_key: [u8; 32],
        }
        impl TransitionSecretStore for BadReadbackStore {
            fn secret_get(&self, account: &str) -> Result<Option<[u8; 32]>, String> {
                if account.contains(KEY_ACCOUNT_PREFIX) {
                    Ok(Some(self.wrong_key))
                } else {
                    self.inner.secret_get(account)
                }
            }
            fn secret_set(&self, account: &str, key: [u8; 32]) -> Result<(), String> {
                self.inner.secret_set(account, key)
            }
            fn secret_delete(&self, account: &str) -> Result<(), String> {
                self.inner.secret_delete(account)
            }
        }

        let _g = MigGuard::acquire();
        let fx = fixture("readback-redaction");
        let store = BadReadbackStore {
            inner: MemStore::default(),
            wrong_key: [0xABu8; 32],
        };
        let err = migrate_plaintext_to_encrypted(&fx.db, &fx._lease, &store, PRIMARY)
            .expect_err("readback mismatch must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("readback mismatch"),
            "error must report readback mismatch: {msg}"
        );
        assert!(
            !msg.contains("171, 171"),
            "error must never format raw key bytes: {msg}"
        );
    }

    #[test]
    fn retire_plaintext_rejects_hardlinks_and_resumes_orphan_wal_sidecars() {
        let _g = MigGuard::acquire();
        let fx = fixture("retire-hardening");
        let store = MemStore::default();
        let _outcome =
            migrate_plaintext_to_encrypted(&fx.db, &fx._lease, &store, PRIMARY).expect("migrate");

        // Discover retained plaintext copies immediately after migration.
        let before = find_retained_plaintext_recovery_copies(&fx.data);
        assert!(
            !before.is_empty(),
            "post-migration plaintext recovery copies must be discovered"
        );

        // Hard-link probe (R2-1): replacing an original/medical.db with a hard
        // link to an unrelated victim file must refuse retirement WITHOUT
        // zeroing the victim inode.
        let victim = fx.data.join("unrelated-victim.dat");
        std::fs::write(&victim, b"SQLite format 3\0victim-must-survive").unwrap();
        let first_main = before
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("medical.db"))
            .expect("retained medical.db")
            .clone();
        std::fs::remove_file(&first_main).unwrap();
        std::fs::hard_link(&victim, &first_main).unwrap();

        let err = retire_plaintext_recovery_copies(&fx.data, &fx._lease)
            .expect_err("hard-linked retained copy must be refused");
        assert!(
            err.to_string().contains("hard-linked"),
            "unexpected error: {err}"
        );
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"SQLite format 3\0victim-must-survive",
            "victim inode must remain completely untouched"
        );

        // Simulate an interrupted overwrite where the first 4 KiB of medical.db
        // were already zeroed (destroying its SQLite header) while plaintext tail
        // bytes remain (#R3-2). Both discovery and retirement MUST still find
        // and finish retiring it via the migration journal / durable marker.
        std::fs::remove_file(&first_main).unwrap();
        let mut partial_zero = vec![0u8; 4096];
        partial_zero.extend_from_slice(b"PLAINTEXT_TAIL_MUST_BE_DISCOVERED_AND_RETIRED");
        std::fs::write(&first_main, &partial_zero).unwrap();

        let orphan_wal = first_main.parent().unwrap().join("medical.db-wal");
        let mut wal_bytes = vec![0x37, 0x7f, 0x06, 0x82];
        wal_bytes.extend_from_slice(&[0x42u8; 64]);
        std::fs::write(&orphan_wal, &wal_bytes).unwrap();

        let with_partial = find_retained_plaintext_recovery_copies(&fx.data);
        assert!(
            with_partial.iter().any(|p| p == &first_main),
            "partially zeroed medical.db (header destroyed) must remain discoverable"
        );
        assert!(
            with_partial.iter().any(|p| p == &orphan_wal),
            "orphan plaintext WAL must remain discoverable"
        );

        let retired = retire_plaintext_recovery_copies(&fx.data, &fx._lease)
            .expect("clean retirement must succeed");
        assert!(retired >= 2);
        assert!(
            !first_main.exists(),
            "partially zeroed main must be retired"
        );
        assert!(!orphan_wal.exists(), "orphan WAL must be retired");
        assert!(
            find_retained_plaintext_recovery_copies(&fx.data).is_empty(),
            "zero retained plaintext copies should remain after retirement"
        );
    }

    #[test]
    fn retire_plaintext_refuses_hardlinked_marker_without_truncating_victim() {
        let _g = MigGuard::acquire();
        let fx = fixture("marker-hardlink");
        let store = MemStore::default();
        let outcome =
            migrate_plaintext_to_encrypted(&fx.db, &fx._lease, &store, PRIMARY).expect("migrate");

        let op_dir = fx
            .data
            .join(family_transition::TRANSITIONS_DIR_NAME)
            .join(&outcome.operation_id);
        let victim = fx.data.join("marker-victim.bin");
        let victim_bytes = b"CRITICAL_LIVE_DATA_MUST_NOT_BE_TRUNCATED";
        std::fs::write(&victim, victim_bytes).unwrap();
        std::fs::hard_link(&victim, op_dir.join(RETIREMENT_PENDING_MARKER)).unwrap();

        let err = retire_plaintext_recovery_copies(&fx.data, &fx._lease)
            .expect_err("hard-linked retirement marker must be refused");
        assert!(
            err.to_string().contains("hard-linked")
                || err.to_string().contains("retirement marker"),
            "unexpected error: {err}"
        );
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            victim_bytes,
            "hard-linked marker victim must never be truncated or overwritten"
        );
    }

    #[test]
    fn native_recovery_encrypted_original_is_never_classified_or_deleted_as_plaintext() {
        let _g = MigGuard::acquire();
        let fx = fixture("native-recovery-enc-orig");
        let store = MemStore::default();
        let outcome =
            migrate_plaintext_to_encrypted(&fx.db, &fx._lease, &store, PRIMARY).expect("migrate");

        // Retire the migration's plaintext copies first so data_dir starts clean.
        let _ = retire_plaintext_recovery_copies(&fx.data, &fx._lease).unwrap();
        assert!(find_retained_plaintext_recovery_copies(&fx.data).is_empty());

        // Simulate a `native-recovery` transition that preserved an ENCRYPTED
        // original medical.db under `original/` (non-SQLite-plaintext header),
        // alongside a separate `parked/` plaintext recovery copy.
        let op_dir = fx
            .data
            .join(family_transition::TRANSITIONS_DIR_NAME)
            .join("native-rec-op-1");
        let orig_dir = op_dir.join("original");
        let parked_dir = op_dir.join("parked");
        std::fs::create_dir_all(&orig_dir).unwrap();
        std::fs::create_dir_all(&parked_dir).unwrap();
        std::fs::write(
            op_dir.join("journal.json"),
            r#"{"kind":"native-recovery","stage":"committed"}"#,
        )
        .unwrap();

        // Copy the real encrypted live medical.db into `original/medical.db`.
        let enc_bytes = std::fs::read(&fx.db).unwrap();
        assert!(!is_plaintext_db(&fx.db).unwrap());
        let orig_enc = orig_dir.join("medical.db");
        std::fs::write(&orig_enc, &enc_bytes).unwrap();

        // Case A: ONLY encrypted original exists → discovery returns 0, retirement deletes 0.
        assert!(
            find_retained_plaintext_recovery_copies(&fx.data).is_empty(),
            "encrypted original in native-recovery must not be classified as plaintext"
        );
        assert_eq!(
            retire_plaintext_recovery_copies(&fx.data, &fx._lease).unwrap(),
            0
        );
        assert_eq!(
            std::fs::read(&orig_enc).unwrap(),
            enc_bytes,
            "encrypted original must survive untouched"
        );

        // Case B: Add a partially-zeroed file in `parked/` with an explicit
        // durable marker listing ONLY `["parked"]` → retirement must retire
        // `parked/` and STILL preserve encrypted `original/medical.db`!
        let parked_main = parked_dir.join("medical.db");
        std::fs::write(&parked_main, vec![0u8; 4096]).unwrap();
        std::fs::write(
            op_dir.join(RETIREMENT_PENDING_MARKER),
            r#"{"version":1,"subdirs":["parked"]}"#,
        )
        .unwrap();

        let found = find_retained_plaintext_recovery_copies(&fx.data);
        assert_eq!(found, vec![parked_main.clone()]);

        let retired = retire_plaintext_recovery_copies(&fx.data, &fx._lease).unwrap();
        assert_eq!(retired, 1);
        assert!(!parked_main.exists(), "marked parked copy must be retired");
        assert!(
            !op_dir.join(RETIREMENT_PENDING_MARKER).exists(),
            "marker must be cleaned up after completion"
        );
        assert_eq!(
            std::fs::read(&orig_enc).unwrap(),
            enc_bytes,
            "encrypted original must NEVER be deleted by exact-subdir retry"
        );
        let _ = outcome;
    }
}
