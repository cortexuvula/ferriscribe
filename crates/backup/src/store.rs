//! Filesystem backup destination: a plain folder (USB drive, network
//! share, or a cloud-synced directory) holding the SAME store layout the
//! HTTP agent serves (`serve --root DIR`) — shared content-addressed
//! blobs under `blobs/<xx>/<hash>` plus committed `<snap-id>/` dirs with
//! `receipt.json`, `manifest.json.enc`, `blobs.idx`, and `.committed`.
//! Layout parity means assemble/verify/restore work against either kind
//! of store unchanged, and no PHI ever appears in a filename (hashes,
//! sizes, and opaque ids only).
//!
//! Unlike the append-only agent, the source machine OWNS this folder and
//! can rewrite it — retention pruning is the writer's job here.

use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::BackupResult;
use crate::agent::{self, BLOBS_DIR, BLOBS_IDX_FILE, COMMITTED_MARKER};
use crate::client::PushStats;
use crate::snapshot::{
    self, MANIFEST_FILE, PAYLOAD_DIR, RECEIPT_FILE, SnapshotManifest, SnapshotReceipt,
};

/// Default snapshot retention on a folder destination.
pub const DEFAULT_FOLDER_KEEP: usize = 30;

/// Strict snapshot-ID validator shared by folder store & folder/local
/// retention: `[A-Za-z0-9_-]`, length `1..=64`, and never `blobs` (in any
/// ASCII case, protecting case-insensitive filesystems like APFS/NTFS).
pub(crate) fn is_valid_snapshot_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.eq_ignore_ascii_case(BLOBS_DIR)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate_snapshot_id_local(id: &str) -> BackupResult<()> {
    if is_valid_snapshot_id(id) {
        Ok(())
    } else {
        Err(crate::BackupError::Format("invalid snapshot id".into()))
    }
}

/// RAII cleanup guard for temporary staging/assembly directories.
struct TempDirGuard(Option<PathBuf>);

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = agent::unfreeze_and_remove(&p);
        }
    }
}

/// Push a built v3 snapshot into the folder store at `store_root`,
/// mirroring the agent's CAS commit: every unique blob is copied at most
/// once and hash-checked while copying (a corrupt source can never poison
/// the store), then the snapshot dir is committed with receipt, encrypted
/// manifest, and blob index. Stream-staged recordings (no local payload
/// file) are copied from `recordings_dir`, exactly like the HTTP client's
/// CAS push. Returns the receipt and transfer stats.
pub fn push_to_folder(
    snapshot_dir: &Path,
    store_root: &Path,
    recordings_dir: Option<&Path>,
    wrapping_key: &[u8; 32],
) -> BackupResult<(SnapshotReceipt, PushStats)> {
    let receipt: SnapshotReceipt =
        serde_json::from_slice(&std::fs::read(snapshot_dir.join(RECEIPT_FILE))?)?;
    validate_snapshot_id_local(&receipt.snapshot_id)?;
    let dir_name = snapshot_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| crate::BackupError::Format("snapshot directory has invalid name".into()))?;
    if dir_name != receipt.snapshot_id {
        return Err(crate::BackupError::Format(
            "snapshot directory name does not match receipt snapshot_id".into(),
        ));
    }
    if receipt.version < 3 {
        return Err(crate::BackupError::Format(
            "folder destinations support v3 (CAS) snapshots only".into(),
        ));
    }
    let manifest_bytes = std::fs::read(snapshot_dir.join(MANIFEST_FILE))?;
    let manifest = decrypt_manifest(&manifest_bytes, wrapping_key)?;
    if manifest.snapshot_id != receipt.snapshot_id {
        return Err(crate::BackupError::Verification(
            "manifest snapshot_id does not match receipt snapshot_id".into(),
        ));
    }

    // The store root must already exist: never CREATE the destination
    // itself. If the drive was unplugged between the job's pre-flight
    // check and here, a blind create_dir_all would silently re-create
    // the (now empty) mount point on the PARENT volume and write backups
    // to the wrong disk.
    if !store_root.is_dir() {
        return Err(crate::BackupError::Setup(format!(
            "backup destination not available: {}",
            store_root.display()
        )));
    }
    std::fs::create_dir_all(store_root.join(BLOBS_DIR))?;
    let payload_dir = snapshot_dir.join(PAYLOAD_DIR);
    let mut stats = PushStats::default();
    let mut seen = std::collections::HashSet::new();
    for entry in &manifest.entries {
        if !seen.insert(entry.sha256.clone()) {
            continue; // two manifest entries may share one blob
        }
        validate_blob_hash(&entry.sha256)?;
        let dest = agent::blob_path(store_root, &entry.sha256);
        if dest.is_file() {
            stats.skipped += 1;
            continue;
        }
        // Staged locally, or stream from the recordings source? (Same
        // resolution as the HTTP client's CAS push.)
        let staged = payload_dir.join(&entry.sha256);
        let source: PathBuf = if staged.is_file() {
            staged
        } else if let Some(dir) = recordings_dir
            && let Some(name) = entry.relative_path.strip_prefix("recordings/")
        {
            let p = dir.join(name);
            if !p.is_file() {
                // PHI rule: the recording filename may embed a patient
                // name — errors carry the blob hash prefix, never the name.
                return Err(crate::BackupError::Verification(format!(
                    "stream-staged blob source missing for blob {}",
                    &entry.sha256[..8.min(entry.sha256.len())]
                )));
            }
            p
        } else {
            return Err(crate::BackupError::Verification(format!(
                "no local payload for blob {} and no recordings_dir to stream it from",
                &entry.sha256[..8.min(entry.sha256.len())]
            )));
        };
        copy_blob_hashchecked(&source, &dest)?;
        stats.uploaded += 1;
    }

    // Commit: receipt + manifest + blob index + marker, laid down in a
    // temp dir and renamed into place so a crash mid-push can never look
    // committed (mirrors the agent's freeze semantics).
    let id = receipt.snapshot_id.clone();
    let snap_dir = store_root.join(&id);
    let tmp = store_root.join(format!(".tmp-{id}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp)?;
    let mut tmp_guard = TempDirGuard::new(tmp.clone());
    write_synced_file(
        &tmp.join(RECEIPT_FILE),
        &serde_json::to_vec_pretty(&receipt)?,
    )?;
    write_synced_file(&tmp.join(MANIFEST_FILE), &manifest_bytes)?;
    let mut hashes: Vec<&String> = seen.iter().collect();
    hashes.sort();
    write_synced_file(
        &tmp.join(BLOBS_IDX_FILE),
        &serde_json::to_vec_pretty(&hashes)?,
    )?;
    write_synced_file(&tmp.join(COMMITTED_MARKER), b"1")?;
    crate::retention::sync_dir(&tmp)?;
    set_readonly_tree_files(&tmp);
    std::fs::rename(&tmp, &snap_dir)?;
    tmp_guard.disarm();
    crate::retention::sync_dir(store_root)?;
    Ok((receipt, stats))
}

/// A committed directory inside a folder store whose `receipt.json` was
/// missing, unreadable, malformed, or mismatched against its directory name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DamagedCommittedEntry {
    pub snapshot_id: String,
    pub reason: &'static str,
}

/// Complete scan of committed directories in a folder store: both valid
/// `(dir, receipt)` pairs (newest-first) and damaged committed directories
/// whose receipts could not be trusted.
#[derive(Debug)]
pub(crate) struct FolderStoreScan {
    pub valid: Vec<(PathBuf, SnapshotReceipt)>,
    pub damaged: Vec<DamagedCommittedEntry>,
}

/// Scan every committed snapshot directory (carrying `.committed`) in a folder
/// store. Non-committed entries (e.g., `.tmp-*`, `blobs/`) are ignored.
/// Committed entries with missing, malformed, or mismatched receipts are
/// surfaced in `damaged` with PHI-safe fixed reasons rather than silently
/// dropped.
pub(crate) fn scan_folder_snapshot_entries(store_root: &Path) -> BackupResult<FolderStoreScan> {
    let mut valid: Vec<(PathBuf, SnapshotReceipt)> = Vec::new();
    let mut damaged: Vec<DamagedCommittedEntry> = Vec::new();
    for entry in std::fs::read_dir(store_root)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let file_name = entry.file_name();
        if file_name.as_encoded_bytes().starts_with(b".")
            || file_name
                .to_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(BLOBS_DIR))
        {
            continue;
        }
        let dir = entry.path();
        let is_committed = std::fs::symlink_metadata(dir.join(COMMITTED_MARKER))
            .map(|meta| !meta.file_type().is_symlink() && meta.is_file())
            .unwrap_or(false);
        if !is_committed {
            continue;
        }
        let Some(dir_name) = file_name.to_str() else {
            damaged.push(DamagedCommittedEntry {
                snapshot_id: "unknown".into(),
                reason: "Committed backup entry has an invalid identifier",
            });
            continue;
        };
        if !is_valid_snapshot_id(dir_name) {
            damaged.push(DamagedCommittedEntry {
                snapshot_id: "unknown".into(),
                reason: "Committed backup entry has an invalid identifier",
            });
            continue;
        }
        let Ok(bytes) = medical_security::secure_fs::read_file_nofollow(&dir.join(RECEIPT_FILE))
        else {
            damaged.push(DamagedCommittedEntry {
                snapshot_id: dir_name.to_string(),
                reason: "Backup receipt is missing or unreadable",
            });
            continue;
        };
        match serde_json::from_slice::<SnapshotReceipt>(&bytes) {
            Ok(receipt)
                if is_valid_snapshot_id(&receipt.snapshot_id)
                    && receipt.snapshot_id == dir_name =>
            {
                valid.push((dir, receipt));
            }
            _ => {
                damaged.push(DamagedCommittedEntry {
                    snapshot_id: dir_name.to_string(),
                    reason: "Backup receipt is malformed or tampered",
                });
            }
        }
    }
    valid.sort_by(|(_, a), (_, b)| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.snapshot_id.cmp(&a.snapshot_id))
    });
    damaged.sort_by(|a, b| a.snapshot_id.cmp(&b.snapshot_id));
    Ok(FolderStoreScan { valid, damaged })
}

/// Enumerate committed snapshots in a folder store with their actual on-disk
/// directory `PathBuf`, newest first. Enforces strict snapshot-ID validation
/// and `dir_name == receipt.snapshot_id` so crafted receipts can never pivot
/// callers onto arbitrary paths.
pub(crate) fn list_folder_snapshot_entries(
    store_root: &Path,
) -> BackupResult<Vec<(PathBuf, SnapshotReceipt)>> {
    Ok(scan_folder_snapshot_entries(store_root)?.valid)
}

/// List committed snapshots in a folder store, newest first (by receipt
/// `created_at`). Skips incomplete dirs, mismatched/invalid snapshot ids,
/// and stray `.tmp-` push leftovers.
pub fn list_folder_snapshots(store_root: &Path) -> BackupResult<Vec<SnapshotReceipt>> {
    Ok(list_folder_snapshot_entries(store_root)?
        .into_iter()
        .map(|(_, receipt)| receipt)
        .collect())
}

/// The pull side for folder stores: assemble a verified local snapshot
/// directory (`out_dir/<snap-id>/`) from the store's receipt, encrypted
/// manifest, and CAS blobs. The assembled tree must pass full HMAC
/// verification (`snapshot::verify_snapshot`) before it is renamed into
/// place — the same fail-closed contract as the HTTP client's `pull_snapshot`.
pub fn assemble_from_folder(
    store_root: &Path,
    id: Option<&str>,
    out_dir: &Path,
    wrapping_key: &[u8; 32],
) -> BackupResult<PathBuf> {
    if let Some(wanted) = id {
        validate_snapshot_id_local(wanted)?;
    }
    let entries = list_folder_snapshot_entries(store_root)?;
    let (store_snap_dir, receipt) = match id {
        Some(wanted) => entries
            .iter()
            .find(|(_, r)| r.snapshot_id == wanted)
            .ok_or_else(|| {
                crate::BackupError::Verification(format!("snapshot {wanted} not found in store"))
            })?,
        None => entries.first().ok_or_else(|| {
            crate::BackupError::Verification("folder store has no snapshots".into())
        })?,
    };
    validate_snapshot_id_local(&receipt.snapshot_id)?;
    if store_snap_dir.file_name().and_then(|n| n.to_str()) != Some(receipt.snapshot_id.as_str()) {
        return Err(crate::BackupError::Format(
            "snapshot directory name does not match receipt snapshot_id".into(),
        ));
    }

    std::fs::create_dir_all(out_dir)?;
    let tmp_dir = out_dir.join(format!(
        ".tmp-assemble-{}-{}",
        receipt.snapshot_id,
        uuid::Uuid::new_v4().simple()
    ));
    let tmp_payload_dir = tmp_dir.join(PAYLOAD_DIR);
    std::fs::create_dir_all(&tmp_payload_dir)?;
    let mut tmp_guard = TempDirGuard::new(tmp_dir.clone());

    std::fs::write(
        tmp_dir.join(RECEIPT_FILE),
        medical_security::secure_fs::read_file_nofollow(&store_snap_dir.join(RECEIPT_FILE))?,
    )?;
    let manifest_bytes =
        medical_security::secure_fs::read_file_nofollow(&store_snap_dir.join(MANIFEST_FILE))?;
    std::fs::write(tmp_dir.join(MANIFEST_FILE), &manifest_bytes)?;
    let manifest = decrypt_manifest(&manifest_bytes, wrapping_key)?;

    let mut fetched = std::collections::HashSet::new();
    for entry in &manifest.entries {
        validate_blob_hash(&entry.sha256)?;
        let dest = snapshot::safe_join(&tmp_payload_dir, &entry.opaque_name)?;
        if std::path::Path::new(&entry.opaque_name)
            .components()
            .count()
            != 1
        {
            return Err(crate::BackupError::Format(
                "manifest payload opaque_name must be a single filename".into(),
            ));
        }
        // CAS: one shared blob serves every entry referencing it
        // (opaque_name == hash in v3).
        if !fetched.insert((entry.sha256.clone(), entry.opaque_name.clone())) {
            continue;
        }
        let src = agent::blob_path(store_root, &entry.sha256);
        if !src.is_file() {
            return Err(crate::BackupError::Verification(format!(
                "store is missing blob {}",
                &entry.sha256[..8.min(entry.sha256.len())]
            )));
        }
        std::fs::copy(&src, &dest)?;
        // Store blobs are 0444 (tamper-evidence) and fs::copy propagates
        // the mode — but assembled copies are disposable working material,
        // and the restored DB must be writable for SQLite to open it.
        agent::make_writable_file(&dest);
    }
    // Fail closed: the assembled snapshot must verify BEFORE rename into out_dir.
    snapshot::verify_snapshot(&tmp_dir, wrapping_key)?;

    let local_dir = out_dir.join(&receipt.snapshot_id);
    std::fs::rename(&tmp_dir, &local_dir)?;
    tmp_guard.disarm();
    crate::retention::sync_dir(out_dir)?;
    Ok(local_dir)
}

/// Retention on a folder destination (Stage04 B1b2: participates in the
/// store-wide retention protocol). Takes the exclusive store guard;
/// on a MANAGED root this is anchor-aware qualified retention; a REFUSED
/// root (corrupt/future/inauthentic state, missing managed state) prunes
/// NOTHING and reports the refusal; an unmanaged legacy root keeps the
/// historical keep-N semantics under the same guard. Returns pruned ids.
pub fn prune_folder_store(store_root: &Path, keep: usize) -> BackupResult<Vec<String>> {
    // The legacy Vec-only signature swallowed failures; the wrapping-key
    // parameter is supplied by the job/retention callers. This public
    // low-level API cannot authenticate state without a key, so it
    // enforces the DESTRUCTIVE refusal conservatively: managed-marker
    // present ⇒ refuse (a managed store may only be pruned through the
    // qualified retention path with valid authenticated anchor state).
    let canonical = store_root
        .canonicalize()
        .map_err(|e| crate::BackupError::Setup(format!("prune: destination not available: {e}")))?;
    let marker = canonical.join(crate::retention::MANAGED_MARKER);
    let state = canonical.join(crate::retention::STATE_FILE);
    // Stage05 B2a: a REMOTE-managed root (agent qualification protocol)
    // is likewise refused here — local folder tools cannot cooperate
    // safely with managed remote roots, and must detect the marker and
    // refuse rather than try wrong-state fallbacks.
    let remote_marker = canonical.join(crate::remote_retention::REMOTE_MANAGED_MARKER);
    if marker.exists() || state.exists() || remote_marker.exists() {
        return Err(crate::BackupError::Setup(
            "prune refused: this folder store is managed by the v1 retention \
             protocol — use the qualified retention path (the backup job) so \
             verified recovery anchors are protected"
                .into(),
        ));
    }
    let guard = crate::retention::acquire_store_guard(store_root)?;
    // No wrapping key available on this legacy path: unmanaged root only.
    crate::retention::prune_folder_under_guard(
        &guard, &[0u8; 32], // UNMANAGED roots never read state; refused roots errored above.
        keep,
    )
    .map_err(Into::into)
}

/// Mark-and-sweep the shared CAS blob store (folder layout). A blob
/// survives iff some committed snapshot's `blobs.idx` references it OR it
/// is younger than the GC grace window. Shared with the retention
/// module's qualified prune path.
pub(crate) fn gc_folder_blobs(store_root: &Path) -> std::io::Result<usize> {
    gc_blobs(store_root)
}

/// Remove root-level `.tmp-<id>-*` dirs from crashed snapshot commits,
/// aged past the GC grace window (a live commit's temp is fresh).
/// Stage04 B1b2: the retention module owns the sweep used by the
/// qualified prune path; this copy is retained for the legacy store path.
#[allow(dead_code)]
fn sweep_commit_temps(store_root: &Path) {
    let grace_cutoff = std::time::SystemTime::now()
        .checked_sub(crate::agent::BLOB_GC_GRACE)
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let Ok(rd) = std::fs::read_dir(store_root) else {
        return;
    };
    for entry in rd.flatten() {
        let dir = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(".tmp-") || !dir.is_dir() {
            continue;
        }
        let aged = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .is_some_and(|t| t < grace_cutoff);
        if aged {
            let _ = agent::unfreeze_and_remove(&dir);
        }
    }
}

// ── helpers ─────────────────────────────────────────────────────────────

fn write_synced_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    f.write_all(bytes)?;
    crate::retention::sync_file(&f)
}

pub(crate) fn decrypt_manifest(
    bytes: &[u8],
    wrapping_key: &[u8; 32],
) -> BackupResult<SnapshotManifest> {
    let aes_key = crate::keys::snapshot_aes_key(wrapping_key);
    let plain = medical_security::file_crypto::decrypt_bytes_with_key(&aes_key, bytes)
        .map_err(|e| crate::BackupError::Verification(format!("manifest decrypt failed: {e}")))?;
    serde_json::from_slice(&plain)
        .map_err(|e| crate::BackupError::Format(format!("manifest parse: {e}")))
}

fn validate_blob_hash(hash: &str) -> BackupResult<()> {
    let ok = hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit());
    if ok {
        Ok(())
    } else {
        Err(crate::BackupError::Format(
            "manifest references a malformed blob hash".into(),
        ))
    }
}

/// Copy `source` to `dest` while hashing: the destination filename IS the
/// claimed content hash, so bytes that don't hash to it are rejected
/// before anything lands — the same anti-poisoning guarantee the agent
/// enforces at upload time. Atomic: temp + fsync + rename. Streams in
/// 256 KiB chunks (blobs can be ~1 GB).
fn copy_blob_hashchecked(source: &Path, dest: &Path) -> BackupResult<()> {
    use sha2::{Digest, Sha256};
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_file_name(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
    let mut tmp_guard = agent::TempFileGuard::new(tmp.clone());
    let hash = {
        let mut reader = BufReader::with_capacity(256 * 1024, std::fs::File::open(source)?);
        let mut writer = BufWriter::with_capacity(256 * 1024, std::fs::File::create(&tmp)?);
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            writer.write_all(&buf[..n])?;
        }
        writer.flush()?;
        crate::retention::sync_file(writer.get_ref())?;
        hex::encode(hasher.finalize())
    };
    let claimed = dest.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !hash.eq_ignore_ascii_case(claimed) {
        return Err(crate::BackupError::Verification(format!(
            "blob {} failed its content hash while copying",
            &claimed[..8.min(claimed.len())]
        )));
    }
    std::fs::rename(&tmp, dest)?;
    tmp_guard.disarm();
    agent::set_readonly_file(dest);
    if let Some(parent) = dest.parent() {
        crate::retention::sync_dir(parent)?;
    }
    Ok(())
}

/// Mark-and-sweep the blob store: a blob survives iff some committed
/// snapshot's `blobs.idx` references it OR it is younger than the GC
/// grace window. Same rules as the agent's `gc_blobs`.
fn gc_blobs(store_root: &Path) -> std::io::Result<usize> {
    let blobs_root = store_root.join(BLOBS_DIR);
    if !blobs_root.is_dir() {
        return Ok(0);
    }
    let mut referenced = std::collections::HashSet::new();
    for entry in std::fs::read_dir(store_root)?.flatten() {
        let dir = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.eq_ignore_ascii_case(BLOBS_DIR)
            || !dir.is_dir()
            || !dir.join(COMMITTED_MARKER).exists()
        {
            continue;
        }
        let receipt_path = dir.join(RECEIPT_FILE);
        if receipt_path.exists() {
            let receipt_bytes = std::fs::read(&receipt_path)?;
            let receipt: SnapshotReceipt =
                serde_json::from_slice(&receipt_bytes).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "committed snapshot has a corrupt receipt — aborting blob GC",
                    )
                })?;
            if receipt.version < 3 {
                continue;
            }
        }
        let idx_bytes = std::fs::read(dir.join(BLOBS_IDX_FILE)).map_err(|e| {
            std::io::Error::new(
                e.kind(),
                "committed snapshot lacks a readable blobs.idx — aborting blob GC",
            )
        })?;
        let hashes: Vec<String> = serde_json::from_slice(&idx_bytes).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "committed snapshot has a malformed blobs.idx — aborting blob GC",
            )
        })?;
        for h in &hashes {
            if h.len() != 64
                || !h
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "committed snapshot blobs.idx carries a malformed hash — aborting blob GC",
                ));
            }
        }
        referenced.extend(hashes);
    }
    let grace_cutoff = std::time::SystemTime::now()
        .checked_sub(crate::agent::BLOB_GC_GRACE)
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let mut removed = 0usize;
    for shard in std::fs::read_dir(&blobs_root)?.flatten() {
        let shard_dir = shard.path();
        if !shard_dir.is_dir() {
            continue;
        }
        for blob in std::fs::read_dir(&shard_dir)?.flatten() {
            let path = blob.path();
            let name = blob.file_name().to_string_lossy().into_owned();
            if referenced.contains(&name) {
                continue;
            }
            // Includes .tmp-* copy residue: a LIVE push's temp is minutes
            // old and survives the grace window; a crashed one is swept.
            let aged = blob
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .is_some_and(|t| t < grace_cutoff);
            if !aged {
                continue;
            }
            agent::make_writable_file(&path);
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// chmod 0444 every FILE directly under `dir` (best-effort, unix only) —
/// tamper-evidence for committed snapshots. Dirs stay writable: pruning
/// must be able to remove them, and the agent's `unfreeze_and_remove`
/// handles the read-only files.
fn set_readonly_tree_files(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(rd) = std::fs::read_dir(dir) {
            for entry in rd.flatten() {
                if let Ok(meta) = entry.metadata()
                    && meta.is_file()
                {
                    let _ = std::fs::set_permissions(
                        entry.path(),
                        std::fs::Permissions::from_mode(0o444),
                    );
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::recordings::RecordingsRepo;

    /// Real SQLCipher fixture: DB + one encrypted recording, built with
    /// `build_snapshot`. `existing_recordings` keeps the recordings dir
    /// STABLE across builds — real incremental semantics need immutable
    /// ciphertext, and a fresh GCM nonce per call would make every build
    /// look like a new recording (same trick as the transport tests).
    fn fixture_snapshot(
        dest: &Path,
        salt: u8,
        existing_recordings: Option<&Path>,
    ) -> (SnapshotReceipt, [u8; 32], PathBuf) {
        let db_key = [salt; 32];
        let wrapping = [salt ^ 0xFF; 32];
        let db_path = dest.join("medical.db");
        {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            RecordingsRepo::insert(
                &conn,
                &Recording::new(format!("r{salt}.enc"), dest.join(format!("r{salt}.enc"))),
            )
            .unwrap();
        }
        let recordings: PathBuf = match existing_recordings {
            Some(dir) => dir.to_path_buf(),
            None => {
                let recordings = dest.join("recordings");
                std::fs::create_dir_all(&recordings).unwrap();
                let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
                std::fs::write(
                    recordings.join("r0.enc"),
                    medical_security::file_crypto::encrypt_bytes_with_key(
                        &wav_key,
                        format!("RIFF patient audio {salt}").as_bytes(),
                    )
                    .unwrap(),
                )
                .unwrap();
                recordings
            }
        };
        let lease = medical_db::ownership::try_acquire_shared(dest).expect("fixture lease");
        let receipt = snapshot::build_snapshot(
            &snapshot::BuildOptions {
                db_path,
                recordings_dir: recordings.clone(),
                keystore_path: None,
                dest_dir: dest.to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: snapshot::StagingMode::Hardlink,
                scope: crate::coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .unwrap();
        (receipt, wrapping, recordings)
    }

    #[test]
    fn push_creates_agent_layout_and_second_push_skips_blobs() {
        let built = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let (r1, wrapping, recordings) = fixture_snapshot(built.path(), 0x11, None);

        let (pushed, stats1) = push_to_folder(
            &built.path().join(&r1.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();
        assert_eq!(pushed.snapshot_id, r1.snapshot_id);
        assert_eq!(stats1.uploaded, 3, "db + wrapped key + recording");
        assert_eq!(stats1.skipped, 0);
        // Agent-store layout parity: committed dir + blob store.
        let snap = store.path().join(&r1.snapshot_id);
        assert!(snap.join(COMMITTED_MARKER).exists());
        assert!(snap.join(RECEIPT_FILE).is_file());
        assert!(snap.join(MANIFEST_FILE).is_file());
        assert!(snap.join(BLOBS_IDX_FILE).is_file());
        let idx: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(snap.join(BLOBS_IDX_FILE)).unwrap())
                .unwrap();
        for hash in &idx {
            assert!(
                agent::blob_path(store.path(), hash).is_file(),
                "blob {hash}"
            );
        }

        // Second build over the SAME recordings dir → the recording blob
        // is byte-identical (immutable ciphertext) so it is skipped; only
        // the always-fresh DB + wrapped-key blobs transfer.
        let (r2, _, _) = fixture_snapshot(built.path(), 0x11, Some(&recordings));
        let (_, stats2) = push_to_folder(
            &built.path().join(&r2.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();
        assert_eq!(stats2.skipped, 1, "the recording blob is already stored");
        assert_eq!(
            stats2.uploaded, 2,
            "only the fresh DB + wrapped-key blobs transfer"
        );
    }

    #[test]
    fn assemble_verifies_and_fails_closed_on_tampered_blob() {
        let built = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let (r1, wrapping, _) = fixture_snapshot(built.path(), 0x22, None);
        push_to_folder(
            &built.path().join(&r1.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();

        // Clean assemble verifies end-to-end.
        let out = tempfile::tempdir().unwrap();
        let local = assemble_from_folder(store.path(), None, out.path(), &wrapping).unwrap();
        assert!(local.ends_with(&r1.snapshot_id));
        assert!(snapshot::verify_snapshot(&local, &wrapping).is_ok());

        // Flip one byte in a stored blob → assemble must fail closed.
        let idx: Vec<String> = serde_json::from_str(
            &std::fs::read_to_string(store.path().join(&r1.snapshot_id).join(BLOBS_IDX_FILE))
                .unwrap(),
        )
        .unwrap();
        let victim = agent::blob_path(store.path(), &idx[0]);
        agent::make_writable_file(&victim);
        let mut bytes = std::fs::read(&victim).unwrap();
        bytes[0] ^= 0xFF;
        std::fs::write(&victim, bytes).unwrap();
        let out2 = tempfile::tempdir().unwrap();
        assert!(
            assemble_from_folder(store.path(), None, out2.path(), &wrapping).is_err(),
            "tampered blob must fail closed"
        );
    }

    #[test]
    fn push_rejects_source_that_does_not_hash_to_claimed_key() {
        // Anti-poisoning: a staged payload file whose bytes don't match
        // its hash-named filename is rejected, nothing lands. Corrupt
        // EVERY payload file so blob-processing order can't mask it.
        let built = tempfile::tempdir().unwrap();
        let (r1, wrapping, _) = fixture_snapshot(built.path(), 0x33, None);
        let snap = built.path().join(&r1.snapshot_id);
        for name in std::fs::read_dir(snap.join(PAYLOAD_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        {
            std::fs::write(snap.join(PAYLOAD_DIR).join(&name), b"corrupted-bytes").unwrap();
        }
        let store = tempfile::tempdir().unwrap();
        let err = push_to_folder(&snap, store.path(), None, &wrapping);
        assert!(err.is_err(), "hash mismatch must be rejected");
        // No blob FILE and no committed snapshot landed. (An empty shard
        // dir may remain — harmless residue, swept like the agent's.)
        for shard in std::fs::read_dir(store.path().join(BLOBS_DIR)).unwrap() {
            let shard = shard.unwrap().path();
            assert!(
                shard.is_dir() && shard.read_dir().unwrap().next().is_none(),
                "no blob bytes may land: {}",
                shard.display()
            );
        }
        assert!(list_folder_snapshots(store.path()).unwrap().is_empty());
    }

    #[test]
    fn prune_keeps_newest_and_gcs_orphans_aged_past_grace() {
        let built = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let (r1, wrapping, recordings) = fixture_snapshot(built.path(), 0x44, None);
        push_to_folder(
            &built.path().join(&r1.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let (r2, _, _) = fixture_snapshot(built.path(), 0x44, Some(&recordings));
        push_to_folder(
            &built.path().join(&r2.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();

        // Age every blob past the GC grace window so the orphan sweep can
        // actually collect (fresh orphans are in-flight-push protection).
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            let old = std::time::SystemTime::now()
                - crate::agent::BLOB_GC_GRACE
                - std::time::Duration::from_secs(60);
            for shard in std::fs::read_dir(store.path().join(BLOBS_DIR)).unwrap() {
                let shard = shard.unwrap().path();
                for blob in std::fs::read_dir(&shard).unwrap() {
                    let p = blob.unwrap().path();
                    #[cfg(unix)]
                    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
                    std::fs::File::open(&p).unwrap().set_modified(old).unwrap();
                }
            }
        }

        let pruned = prune_folder_store(store.path(), 1).unwrap();
        assert_eq!(pruned, vec![r1.snapshot_id.clone()]);
        assert!(
            !store.path().join(&r1.snapshot_id).exists(),
            "oldest pruned"
        );
        assert!(
            store.path().join(&r2.snapshot_id).exists(),
            "newest survives"
        );
        // The surviving snapshot still assembles (its blobs were kept).
        let out = tempfile::tempdir().unwrap();
        assert!(assemble_from_folder(store.path(), None, out.path(), &wrapping).is_ok());
    }

    #[test]
    fn list_and_push_reject_invalid_or_mismatched_snapshot_ids() {
        let store = tempfile::tempdir().unwrap();
        let make_fake = |dir_name: &str, receipt_id: &str| {
            let d = store.path().join(dir_name);
            std::fs::create_dir_all(&d).unwrap();
            let receipt = SnapshotReceipt {
                version: 3,
                snapshot_id: receipt_id.to_string(),
                created_at: chrono::Utc::now(),
                file_count: 1,
                total_bytes: 10,
                recording_count: 0,
                hmac_tag: "00".repeat(32),
                coverage_summary: None,
            };
            std::fs::write(d.join(RECEIPT_FILE), serde_json::to_vec(&receipt).unwrap()).unwrap();
            std::fs::write(d.join(COMMITTED_MARKER), b"1").unwrap();
        };

        make_fake("evil-rel", "../victim");
        make_fake("evil-abs", "/tmp/victim");
        make_fake("BLOBS", "BLOBS");
        make_fake("dir-mismatch", "snap-other-valid");

        assert!(
            list_folder_snapshots(store.path()).unwrap().is_empty(),
            "crafted, mismatched, and BLOBS-aliased snapshots must be excluded"
        );

        // push_to_folder rejects mismatched directory name vs receipt.snapshot_id.
        let built = tempfile::tempdir().unwrap();
        let (r1, wrapping, _) = fixture_snapshot(built.path(), 0x51, None);
        let renamed = built.path().join("different-dir-name");
        std::fs::rename(built.path().join(&r1.snapshot_id), &renamed).unwrap();
        let dest_store = tempfile::tempdir().unwrap();
        assert!(
            push_to_folder(&renamed, dest_store.path(), None, &wrapping).is_err(),
            "push_to_folder must reject dir_name != receipt.snapshot_id"
        );
    }

    #[test]
    fn assemble_cleans_temp_dir_on_failure_and_rejects_bad_manifest_entries() {
        let built = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let (r1, wrapping, _) = fixture_snapshot(built.path(), 0x62, None);
        push_to_folder(
            &built.path().join(&r1.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();

        // Corrupt a blob so verify_snapshot fails inside assemble_from_folder.
        let idx: Vec<String> = serde_json::from_str(
            &std::fs::read_to_string(store.path().join(&r1.snapshot_id).join(BLOBS_IDX_FILE))
                .unwrap(),
        )
        .unwrap();
        let victim = agent::blob_path(store.path(), &idx[0]);
        agent::make_writable_file(&victim);
        let mut bytes = std::fs::read(&victim).unwrap();
        bytes[0] ^= 0xFF;
        std::fs::write(&victim, &bytes).unwrap();

        let out = tempfile::tempdir().unwrap();
        assert!(assemble_from_folder(store.path(), None, out.path(), &wrapping).is_err());
        assert!(
            std::fs::read_dir(out.path()).unwrap().next().is_none(),
            "failed assemble must not leave snapshot dir or temp dir behind in out_dir"
        );

        // Crafted encrypted manifest with traversal opaque_name must be rejected
        // and write nothing outside out_dir.
        let bad_manifest = SnapshotManifest {
            snapshot_id: r1.snapshot_id.clone(),
            created_at: r1.created_at,
            entries: vec![snapshot::ManifestEntry {
                opaque_name: "../../escaped.bin".into(),
                relative_path: "medical.db".into(),
                sha256: idx[0].clone(),
                encrypted: false,
            }],
            coverage: None,
        };
        let aes_key = crate::keys::snapshot_aes_key(&wrapping);
        let enc = medical_security::file_crypto::encrypt_bytes_with_key(
            &aes_key,
            &serde_json::to_vec(&bad_manifest).unwrap(),
        )
        .unwrap();
        let manifest_path = store.path().join(&r1.snapshot_id).join(MANIFEST_FILE);
        agent::make_writable_file(&manifest_path);
        std::fs::write(&manifest_path, enc).unwrap();

        let parent = tempfile::tempdir().unwrap();
        let out_sub = parent.path().join("out");
        std::fs::create_dir_all(&out_sub).unwrap();
        assert!(
            assemble_from_folder(store.path(), None, &out_sub, &wrapping).is_err(),
            "traversal opaque_name must be rejected"
        );
        assert!(
            !parent.path().join("escaped.bin").exists(),
            "no file may be written outside out_dir"
        );
        assert!(
            std::fs::read_dir(&out_sub).unwrap().next().is_none(),
            "failed assemble leaves out_dir completely clean"
        );
    }

    #[test]
    fn p2_7_gc_blobs_aborts_on_corrupt_or_missing_blobs_idx_preserving_aged_blobs() {
        let store = tempfile::tempdir().unwrap();
        let hash = "a".repeat(64);
        let blob = agent::blob_path(store.path(), &hash);
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, b"precious-aged-blob").unwrap();
        // Age the blob past the 24h grace window.
        {
            let f = std::fs::File::open(&blob).unwrap();
            f.set_modified(
                std::time::SystemTime::now()
                    - crate::agent::BLOB_GC_GRACE
                    - std::time::Duration::from_secs(60),
            )
            .unwrap();
        }

        // Committed v4 snapshot with corrupt blobs.idx.
        let snap = store.path().join("snap-20260909T120000Z-corrupt");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join(COMMITTED_MARKER), b"1").unwrap();
        let receipt = SnapshotReceipt {
            version: snapshot::SNAPSHOT_VERSION,
            snapshot_id: "snap-20260909T120000Z-corrupt".into(),
            created_at: chrono::Utc::now(),
            file_count: 1,
            total_bytes: 18,
            recording_count: 0,
            hmac_tag: "0".repeat(64),
            coverage_summary: None,
        };
        std::fs::write(
            snap.join(RECEIPT_FILE),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        std::fs::write(snap.join(BLOBS_IDX_FILE), b"not-valid-json").unwrap();

        let err = gc_blobs(store.path()).expect_err("corrupt blobs.idx must abort GC");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(blob.is_file(), "aged blob must survive aborted GC");

        // Missing blobs.idx must also abort GC.
        std::fs::remove_file(snap.join(BLOBS_IDX_FILE)).unwrap();
        assert!(
            gc_blobs(store.path()).is_err(),
            "missing blobs.idx on v4 snapshot must abort GC"
        );
        assert!(blob.is_file(), "aged blob must still survive");
    }

    #[test]
    fn copy_blob_hashchecked_cleans_up_temp_file_on_error() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let data = b"hello-blob-payload";
        std::fs::write(&src, data).unwrap();
        let real_hash = hex::encode(Sha256::digest(data));

        // 1. Hash mismatch unlinks temp file.
        let shard = dir.path().join("shard");
        let wrong_dest = shard.join("0".repeat(64));
        assert!(copy_blob_hashchecked(&src, &wrong_dest).is_err());
        let temps: Vec<_> = std::fs::read_dir(&shard)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .collect();
        assert!(
            temps.is_empty(),
            "hash mismatch must unlink temp: {temps:?}"
        );

        // 2. Rename error (dest obstructed by a directory) also unlinks temp file.
        let blocked_dest = shard.join(&real_hash);
        std::fs::create_dir_all(&blocked_dest).unwrap();
        assert!(copy_blob_hashchecked(&src, &blocked_dest).is_err());
        let temps_after: Vec<_> = std::fs::read_dir(&shard)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .collect();
        assert!(
            temps_after.is_empty(),
            "rename error must unlink temp: {temps_after:?}"
        );
    }

    #[test]
    fn scan_folder_snapshot_entries_surfaces_damaged_committed_receipts_and_ignores_temp_dirs() {
        let store = tempfile::tempdir().unwrap();

        // Non-committed temp dir & blobs dir must be ignored.
        std::fs::create_dir_all(store.path().join(".tmp-inprogress")).unwrap();
        std::fs::create_dir_all(store.path().join("blobs")).unwrap();

        // Valid committed snapshot.
        let ok_id = "snap-20260909T120000Z-ok0001";
        let ok_dir = store.path().join(ok_id);
        std::fs::create_dir_all(&ok_dir).unwrap();
        std::fs::write(ok_dir.join(COMMITTED_MARKER), b"1").unwrap();
        let receipt = SnapshotReceipt {
            version: snapshot::SNAPSHOT_VERSION,
            snapshot_id: ok_id.into(),
            created_at: chrono::Utc::now(),
            file_count: 1,
            total_bytes: 10,
            recording_count: 0,
            hmac_tag: "0".repeat(64),
            coverage_summary: None,
        };
        std::fs::write(
            ok_dir.join(RECEIPT_FILE),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();

        // Committed dir with missing receipt.
        let missing_id = "snap-20260909T120100Z-miss01";
        let missing_dir = store.path().join(missing_id);
        std::fs::create_dir_all(&missing_dir).unwrap();
        std::fs::write(missing_dir.join(COMMITTED_MARKER), b"1").unwrap();

        // Committed dir with corrupt JSON receipt.
        let bad_json_id = "snap-20260909T120200Z-badj01";
        let bad_json_dir = store.path().join(bad_json_id);
        std::fs::create_dir_all(&bad_json_dir).unwrap();
        std::fs::write(bad_json_dir.join(COMMITTED_MARKER), b"1").unwrap();
        std::fs::write(bad_json_dir.join(RECEIPT_FILE), b"{not-json").unwrap();

        // Committed dir with mismatched snapshot_id in receipt.
        let mismatch_id = "snap-20260909T120300Z-mism01";
        let mismatch_dir = store.path().join(mismatch_id);
        std::fs::create_dir_all(&mismatch_dir).unwrap();
        std::fs::write(mismatch_dir.join(COMMITTED_MARKER), b"1").unwrap();
        let mut wrong_receipt = receipt.clone();
        wrong_receipt.snapshot_id = ok_id.into();
        std::fs::write(
            mismatch_dir.join(RECEIPT_FILE),
            serde_json::to_vec(&wrong_receipt).unwrap(),
        )
        .unwrap();

        // Committed dir with invalid identifier (spaces/punctuation must be redacted to "unknown").
        let invalid_dir = store.path().join("patient secret name!");
        std::fs::create_dir_all(&invalid_dir).unwrap();
        std::fs::write(invalid_dir.join(COMMITTED_MARKER), b"1").unwrap();

        let scan = scan_folder_snapshot_entries(store.path()).unwrap();
        assert_eq!(scan.valid.len(), 1);
        assert_eq!(scan.valid[0].1.snapshot_id, ok_id);
        assert_eq!(scan.damaged.len(), 4);
        assert!(scan.damaged.iter().any(|d| d.snapshot_id == missing_id));
        assert!(scan.damaged.iter().any(|d| d.snapshot_id == bad_json_id));
        assert!(scan.damaged.iter().any(|d| d.snapshot_id == mismatch_id));
        assert!(scan.damaged.iter().any(|d| d.snapshot_id == "unknown"));
        assert!(
            !scan
                .damaged
                .iter()
                .any(|d| d.snapshot_id.contains("patient-secret")),
            "invalid dir names must never leak into damaged summaries"
        );
    }

    #[test]
    fn scan_ignores_committed_markers_in_dot_prefixed_tmp_and_blobs_dirs() {
        let store = tempfile::tempdir().unwrap();
        let ok_id = "snap-20260909T120000Z-ok0001";
        let ok_dir = store.path().join(ok_id);
        std::fs::create_dir_all(&ok_dir).unwrap();
        std::fs::write(ok_dir.join(COMMITTED_MARKER), b"1").unwrap();
        let receipt = SnapshotReceipt {
            version: snapshot::SNAPSHOT_VERSION,
            snapshot_id: ok_id.into(),
            created_at: chrono::Utc::now(),
            file_count: 1,
            total_bytes: 10,
            recording_count: 0,
            hmac_tag: "0".repeat(64),
            coverage_summary: None,
        };
        std::fs::write(
            ok_dir.join(RECEIPT_FILE),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();

        // Crashed push temp dir that already wrote `.committed` before rename.
        let crashed_tmp = store
            .path()
            .join(".tmp-snap-20260909T120100Z-crash1-deadbeef");
        std::fs::create_dir_all(&crashed_tmp).unwrap();
        std::fs::write(crashed_tmp.join(COMMITTED_MARKER), b"1").unwrap();
        std::fs::write(
            crashed_tmp.join(RECEIPT_FILE),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();

        // Stray `.committed` inside `blobs/`.
        let blobs_dir = store.path().join(BLOBS_DIR);
        std::fs::create_dir_all(&blobs_dir).unwrap();
        std::fs::write(blobs_dir.join(COMMITTED_MARKER), b"1").unwrap();

        let scan = scan_folder_snapshot_entries(store.path()).unwrap();
        assert_eq!(scan.valid.len(), 1);
        assert_eq!(scan.valid[0].1.snapshot_id, ok_id);
        assert!(
            scan.damaged.is_empty(),
            "dot-prefixed temp dirs and blobs/ with .committed must not be flagged damaged: {:?}",
            scan.damaged
        );

        // Also check uppercase `BLOBS/` in an isolated store (portable across case-insensitive FS).
        let upper_store = tempfile::tempdir().unwrap();
        let upper_blobs = upper_store.path().join("BLOBS");
        std::fs::create_dir_all(&upper_blobs).unwrap();
        std::fs::write(upper_blobs.join(COMMITTED_MARKER), b"1").unwrap();
        let upper_scan = scan_folder_snapshot_entries(upper_store.path()).unwrap();
        assert!(upper_scan.valid.is_empty());
        assert!(upper_scan.damaged.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn scan_refuses_symlinked_snapshot_dirs_markers_and_receipts() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();

        let make_receipt = |id: &str| SnapshotReceipt {
            version: snapshot::SNAPSHOT_VERSION,
            snapshot_id: id.into(),
            created_at: chrono::Utc::now(),
            file_count: 1,
            total_bytes: 10,
            recording_count: 0,
            hmac_tag: "0".repeat(64),
            coverage_summary: None,
        };

        // 1. Symlinked snapshot directory pointing outside store_root -> ignored completely.
        let ext_snap_id = "snap-20260909T120000Z-ext001";
        let ext_snap = outside.path().join(ext_snap_id);
        std::fs::create_dir_all(&ext_snap).unwrap();
        std::fs::write(ext_snap.join(COMMITTED_MARKER), b"1").unwrap();
        std::fs::write(
            ext_snap.join(RECEIPT_FILE),
            serde_json::to_vec(&make_receipt(ext_snap_id)).unwrap(),
        )
        .unwrap();
        symlink(&ext_snap, store.path().join(ext_snap_id)).unwrap();

        // 2. Directory `.committed` marker -> ignored (cannot spoof committed).
        let dir_marker = store.path().join("snap-20260909T120000Z-dirmk1");
        std::fs::create_dir_all(dir_marker.join(COMMITTED_MARKER)).unwrap();

        // 3. Symlinked `.committed` marker -> ignored (cannot spoof committed).
        let ext_marker = outside.path().join("external-committed");
        std::fs::write(&ext_marker, b"1").unwrap();
        let sym_marker = store.path().join("snap-20260909T120000Z-symmk1");
        std::fs::create_dir_all(&sym_marker).unwrap();
        symlink(&ext_marker, sym_marker.join(COMMITTED_MARKER)).unwrap();

        // 4. Regular `.committed`, but symlinked `receipt.json` -> NOT valid, flagged damaged.
        let sym_rcpt_id = "snap-20260909T120000Z-symrc1";
        let ext_receipt = outside.path().join("external-receipt.json");
        std::fs::write(
            &ext_receipt,
            serde_json::to_vec(&make_receipt(sym_rcpt_id)).unwrap(),
        )
        .unwrap();
        let sym_rcpt_dir = store.path().join(sym_rcpt_id);
        std::fs::create_dir_all(&sym_rcpt_dir).unwrap();
        std::fs::write(sym_rcpt_dir.join(COMMITTED_MARKER), b"1").unwrap();
        symlink(&ext_receipt, sym_rcpt_dir.join(RECEIPT_FILE)).unwrap();

        let scan = scan_folder_snapshot_entries(store.path()).unwrap();
        assert!(
            scan.valid.is_empty(),
            "no symlinked dir/marker/receipt may be accepted as valid: {:?}",
            scan.valid
        );
        assert_eq!(
            scan.damaged,
            vec![DamagedCommittedEntry {
                snapshot_id: sym_rcpt_id.into(),
                reason: "Backup receipt is missing or unreadable",
            }]
        );
    }

    #[test]
    fn scan_folder_snapshot_entries_breaks_created_at_ties_deterministically_by_snapshot_id() {
        let store = tempfile::tempdir().unwrap();
        let t_old = chrono::DateTime::parse_from_rfc3339("2026-09-09T11:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let t_tie = chrono::DateTime::parse_from_rfc3339("2026-09-09T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let t_new = chrono::DateTime::parse_from_rfc3339("2026-09-09T13:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        let entries = [
            ("snap-20260909T120000Z-bbbbbb", t_tie),
            ("snap-20260909T110000Z-oldest", t_old),
            ("snap-20260909T120000Z-dddddd", t_tie),
            ("snap-20260909T120000Z-aaaaaa", t_tie),
            ("snap-20260909T130000Z-newest", t_new),
            ("snap-20260909T120000Z-cccccc", t_tie),
        ];
        for (id, created_at) in entries {
            let dir = store.path().join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(COMMITTED_MARKER), b"1").unwrap();
            let receipt = SnapshotReceipt {
                version: snapshot::SNAPSHOT_VERSION,
                snapshot_id: id.into(),
                created_at,
                file_count: 1,
                total_bytes: 10,
                recording_count: 0,
                hmac_tag: "0".repeat(64),
                coverage_summary: None,
            };
            std::fs::write(
                dir.join(RECEIPT_FILE),
                serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
        }

        let scan = scan_folder_snapshot_entries(store.path()).unwrap();
        let ids: Vec<&str> = scan
            .valid
            .iter()
            .map(|(_, r)| r.snapshot_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "snap-20260909T130000Z-newest",
                "snap-20260909T120000Z-dddddd",
                "snap-20260909T120000Z-cccccc",
                "snap-20260909T120000Z-bbbbbb",
                "snap-20260909T120000Z-aaaaaa",
                "snap-20260909T110000Z-oldest",
            ]
        );
    }
}
