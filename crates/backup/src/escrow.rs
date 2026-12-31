//! Key-escrow artifacts: printable recovery sheet + offline USB file.
//!
//! Both artifacts carry the full wrapping key (each must be *independently
//! sufficient* for a clean-machine restore — the restore drill tests
//! recovery from EACH, not from both together) plus the escrow canary tag
//! so either can be verified with zero other secrets.

use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::BackupResult;
use crate::keys;

/// Suggested filename for the printed recovery sheet.
pub const SHEET_FILENAME: &str = "ferriscribe-backup-recovery-sheet.txt";
/// Suggested filename for the offline USB escrow file.
pub const USB_FILENAME: &str = "ferriscribe-backup-key.escrow";
/// Magic prefix of the binary USB artifact.
const USB_MAGIC: &[u8; 4] = b"FBK1";

const SHEET_BEGIN: &str = "-----BEGIN RECOVERY KEY-----";
const SHEET_END: &str = "-----END RECOVERY KEY-----";

/// Atomically write an escrow artifact restricted to the owning user (`0600`)
/// via an exclusively created unpredictable temporary file in the pinned parent
/// directory, `fchmod(0600)` on the descriptor, `sync_file`, `renameat`
/// (rejecting symlinks/non-regular targets), and parent directory sync.
fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    medical_security::secure_fs::atomic_write_private(path, bytes)
}

/// Render the printable recovery sheet text for `wrapping`.
///
/// Format: 8 lines of two 4-hex groups (64 hex chars total) between
/// marker lines, followed by a verification tag (canary prefix) and full
/// check code. The key never appears anywhere else in the sheet, so the
/// parser can unambiguously reconstruct it.
///
/// Leads with the GUI Restore Wizard (Option 1), followed by shell-correct
/// single-line CLI fallback examples for macOS, Windows (PowerShell), and
/// Linux (Option 2).
pub fn render_recovery_sheet(wrapping: &[u8; 32]) -> String {
    let hex_key = Zeroizing::new(hex::encode(wrapping));
    let canary = hex::encode(keys::escrow_canary_tag(wrapping));
    let mut body = Zeroizing::new(String::with_capacity(80));
    for chunk in hex_key.as_bytes().chunks(8) {
        let s = std::str::from_utf8(chunk).expect("hex is ASCII");
        body.push_str(&format!("{} {}\n", &s[..4], &s[4..]));
    }
    let canary_prefix = &canary[..16];
    let body_str = body.as_str();
    format!(
        "FerriScribe Backup Recovery Sheet\n\
         =================================\n\
         \n\
         Keep this sheet in a SAFE, off-machine, fire-protected place.\n\
         Together with your backup target it can restore ALL clinical data.\n\
         Anyone holding this sheet AND access to the backup target can read\n\
         your data — treat it like a master password.\n\
         \n\
         {SHEET_BEGIN}\n\
         {body_str}\
         {SHEET_END}\n\
         \n\
         Verification tag (first 16 hex of the check code):\n\
         {canary_prefix}\n\
         Full check code:\n\
         {canary}\n\
         \n\
         Option 1 (Recommended): Restore inside FerriScribe\n\
         --------------------------------------------------\n\
         1. Install and open FerriScribe.\n\
         2. On the Welcome screen, click \"Restore from a backup\"\n\
            (or open Settings -> Backup -> \"Restore from backup...\").\n\
         3. Choose your USB drive/backup folder OR Backup Server (HTTPS).\n\
         4. Select this sheet (or your .escrow file), or type the 64-character\n\
            key above with verification tag {canary_prefix}, then click Restore.\n\
         \n\
         Option 2 (Command-line fallback)\n\
         --------------------------------\n\
         Quit FerriScribe completely before running any CLI restore command.\n\
         If FerriScribe was already launched once on the target computer, add\n\
         --replace-destination and change --install-live-key to overwrite.\n\
         \n\
         To verify:  ferriscribe-backup escrow verify --file <this-file>\n\
         \n\
         macOS (USB or backup folder):\n\
           /Applications/FerriScribe.app/Contents/MacOS/ferriscribe-backup restore --store-dir \"/Volumes/MyBackupDrive\" --dest \"$HOME/Library/Application Support/rust-medical-assistant\" --escrow-file \"<this-file>\" --install-live-key if-absent-or-equal\n\
         macOS (typed key + verification tag):\n\
           /Applications/FerriScribe.app/Contents/MacOS/ferriscribe-backup restore --store-dir \"/Volumes/MyBackupDrive\" --dest \"$HOME/Library/Application Support/rust-medical-assistant\" --key-hex \"<64-hex-key>\" --check-code \"{canary_prefix}\" --install-live-key if-absent-or-equal\n\
         macOS (Backup Server — pull then restore):\n\
           /Applications/FerriScribe.app/Contents/MacOS/ferriscribe-backup pull --url \"https://backup.example.com\" --token \"<append-token>\" --out \"$HOME/restored\" --escrow-file \"<this-file>\"\n\
           /Applications/FerriScribe.app/Contents/MacOS/ferriscribe-backup restore --snapshot-dir \"$HOME/restored/<snapshot-id>\" --dest \"$HOME/Library/Application Support/rust-medical-assistant\" --escrow-file \"<this-file>\" --install-live-key if-absent-or-equal\n\
         \n\
         Windows (PowerShell — USB or backup folder):\n\
           & \"$env:LOCALAPPDATA\\FerriScribe\\ferriscribe-backup.exe\" restore --store-dir \"E:\\FerriScribeBackups\" --dest \"$env:APPDATA\\rust-medical-assistant\" --escrow-file \"<this-file>\" --install-live-key if-absent-or-equal\n\
         \n\
         Linux (USB or backup folder; adjust path if using AppImage):\n\
           ferriscribe-backup restore --store-dir \"/media/$USER/BackupDrive\" --dest \"$HOME/.local/share/rust-medical-assistant\" --escrow-file \"<this-file>\" --install-live-key if-absent-or-equal\n"
    )
}

/// Render the printable recovery sheet and write it to `path`.
pub fn write_recovery_sheet(path: &Path, wrapping: &[u8; 32]) -> std::io::Result<()> {
    let text = Zeroizing::new(render_recovery_sheet(wrapping));
    write_private_atomic(path, text.as_bytes())
}

/// Render the binary USB escrow artifact bytes: `[FBK1][key 32][canary 32]`.
fn render_usb_bytes(wrapping: &[u8; 32]) -> Zeroizing<Vec<u8>> {
    let canary = keys::escrow_canary_tag(wrapping);
    let mut out = Zeroizing::new(Vec::with_capacity(USB_MAGIC.len() + 32 + 32));
    out.extend_from_slice(USB_MAGIC);
    out.extend_from_slice(wrapping);
    out.extend_from_slice(&canary);
    out
}

/// Write the binary USB escrow artifact: `[FBK1][key 32][canary 32]`.
pub fn write_usb_file(path: &Path, wrapping: &[u8; 32]) -> std::io::Result<()> {
    let out = render_usb_bytes(wrapping);
    write_private_atomic(path, &out)
}

enum ArtifactPreState {
    Absent,
    Existing(Zeroizing<Vec<u8>>),
}

struct ArtifactRollback {
    path: PathBuf,
    prev: ArtifactPreState,
    expected_written: Zeroizing<Vec<u8>>,
    touched: bool,
}

/// Captures the pre-write state of both escrow artifact paths so any write
/// failure (including post-rename `sync_dir_fd` errors in `atomic_write_private`)
/// or confirmed keychain rollback restores only touched paths to their exact
/// original state without clobbering untouched or raced files.
pub struct EscrowArtifactsRollback {
    sheet: ArtifactRollback,
    usb: ArtifactRollback,
}

impl EscrowArtifactsRollback {
    /// Restore any touched escrow artifact path to its pre-write state
    /// (securely shredding and unlinking newly created files whose bytes match
    /// our write, or restoring exact previous bytes when overwritten).
    pub fn rollback(self) {
        restore_artifact_state(self.sheet);
        restore_artifact_state(self.usb);
    }
}

fn file_matches_bytes_nofollow(path: &Path, expected: &[u8]) -> bool {
    let Ok(file) = medical_security::secure_fs::open_readonly_nofollow(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if meta.len() != expected.len() as u64 {
        return false;
    }
    let mut buf = Zeroizing::new(Vec::with_capacity(expected.len()));
    let mut limited = std::io::Read::take(file, expected.len() as u64 + 1);
    if std::io::Read::read_to_end(&mut limited, &mut buf).is_err() {
        return false;
    }
    buf.as_slice() == expected
}

fn restore_artifact_state(artifact: ArtifactRollback) {
    if !artifact.touched {
        return;
    }
    match artifact.prev {
        ArtifactPreState::Absent => {
            // Only shred & unlink if our write actually materialized our exact
            // key artifact at this path — never delete a symlink or foreign
            // file that raced in before a pre-rename refusal.
            if file_matches_bytes_nofollow(&artifact.path, &artifact.expected_written) {
                let _ = medical_security::secure_fs::secure_shred_and_unlink(&artifact.path);
            }
        }
        ArtifactPreState::Existing(bytes) => {
            // Only restore when our write actually replaced the target with
            // different bytes (avoiding clobbering untouched files on
            // pre-rename failure or unrelated concurrent replacements).
            if artifact.expected_written.as_slice() != bytes.as_slice()
                && file_matches_bytes_nofollow(&artifact.path, &artifact.expected_written)
            {
                let _ = write_private_atomic(&artifact.path, &bytes);
            }
        }
    }
}

fn artifact_path_identity(path: &Path) -> BackupResult<(PathBuf, std::ffi::OsString)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            crate::BackupError::Escrow(
                "recovery artifact path must include a parent directory".into(),
            )
        })?;
    let file_name = path.file_name().ok_or_else(|| {
        crate::BackupError::Escrow("recovery artifact path must include a file name".into())
    })?;
    let canonical_parent = std::fs::canonicalize(parent)?;
    Ok((canonical_parent, file_name.to_os_string()))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn artifact_identities_collide(
    (parent_a, name_a): &(PathBuf, std::ffi::OsString),
    (parent_b, name_b): &(PathBuf, std::ffi::OsString),
) -> bool {
    parent_a.to_string_lossy().to_lowercase() == parent_b.to_string_lossy().to_lowercase()
        && name_a.to_string_lossy().to_lowercase() == name_b.to_string_lossy().to_lowercase()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn artifact_identities_collide(
    (parent_a, name_a): &(PathBuf, std::ffi::OsString),
    (parent_b, name_b): &(PathBuf, std::ffi::OsString),
) -> bool {
    parent_a == parent_b && name_a == name_b
}

fn ensure_distinct_artifact_paths(sheet_path: &Path, usb_path: &Path) -> BackupResult<()> {
    if sheet_path == usb_path {
        return Err(crate::BackupError::Escrow(
            "recovery sheet path and USB escrow path must be distinct".into(),
        ));
    }
    let sheet_id = artifact_path_identity(sheet_path)?;
    let usb_id = artifact_path_identity(usb_path)?;
    if artifact_identities_collide(&sheet_id, &usb_id) {
        return Err(crate::BackupError::Escrow(
            "recovery sheet path and USB escrow path must not refer to the same file".into(),
        ));
    }
    Ok(())
}

fn snapshot_artifact_pre_state(
    path: &Path,
    refuse_existing: bool,
) -> BackupResult<ArtifactPreState> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ArtifactPreState::Absent),
        Err(e) => Err(crate::BackupError::Io(e)),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(crate::BackupError::Escrow(
                    "refusing to write recovery artifact over a symlink or non-regular path".into(),
                ));
            }
            if refuse_existing {
                return Err(crate::BackupError::Escrow(
                    "refusing to overwrite existing recovery artifacts while initializing a new \
                     backup key — move or archive the existing recovery files or choose a fresh \
                     folder first"
                        .into(),
                ));
            }
            let bytes = medical_security::secure_fs::read_file_nofollow(path)?;
            Ok(ArtifactPreState::Existing(Zeroizing::new(bytes)))
        }
    }
}

/// Write and fsync both the recovery sheet and USB `.escrow` artifact
/// transactionally:
/// - Rejects colliding or aliased `sheet_path` and `usb_path` up front.
/// - When `is_new_key == true` (initializing from an empty keychain), refuses
///   up front if EITHER path already exists so older recovery artifacts are
///   never overwritten.
/// - Snapshots the pre-write state of BOTH paths before writing either file,
///   and rolls back only touched paths on any write failure (including
///   post-rename directory-sync errors, without removing raced files refused
///   before rename).
/// - On success, returns an [`EscrowArtifactsRollback`] handle that the caller
///   can invoke if keychain commitment fails and absence is confirmed.
pub fn write_escrow_artifacts_txn(
    sheet_path: &Path,
    usb_path: &Path,
    wrapping: &[u8; 32],
    is_new_key: bool,
) -> BackupResult<EscrowArtifactsRollback> {
    write_escrow_artifacts_txn_with(
        sheet_path,
        usb_path,
        wrapping,
        is_new_key,
        write_recovery_sheet,
        write_usb_file,
    )
}

pub(crate) fn write_escrow_artifacts_txn_with<FS, FU>(
    sheet_path: &Path,
    usb_path: &Path,
    wrapping: &[u8; 32],
    is_new_key: bool,
    write_sheet: FS,
    write_usb: FU,
) -> BackupResult<EscrowArtifactsRollback>
where
    FS: FnOnce(&Path, &[u8; 32]) -> std::io::Result<()>,
    FU: FnOnce(&Path, &[u8; 32]) -> std::io::Result<()>,
{
    ensure_distinct_artifact_paths(sheet_path, usb_path)?;
    let sheet_prev = snapshot_artifact_pre_state(sheet_path, is_new_key)?;
    let usb_prev = snapshot_artifact_pre_state(usb_path, is_new_key)?;
    let mut rollback = EscrowArtifactsRollback {
        sheet: ArtifactRollback {
            path: sheet_path.to_path_buf(),
            prev: sheet_prev,
            expected_written: Zeroizing::new(render_recovery_sheet(wrapping).into_bytes()),
            touched: false,
        },
        usb: ArtifactRollback {
            path: usb_path.to_path_buf(),
            prev: usb_prev,
            expected_written: render_usb_bytes(wrapping),
            touched: false,
        },
    };

    rollback.sheet.touched = true;
    if let Err(e) = write_sheet(sheet_path, wrapping) {
        rollback.rollback();
        return Err(crate::BackupError::Io(e));
    }
    rollback.usb.touched = true;
    if let Err(e) = write_usb(usb_path, wrapping) {
        rollback.rollback();
        return Err(crate::BackupError::Io(e));
    }
    Ok(rollback)
}

/// Parse a user-typed or pasted wrapping key hex string, tolerating ASCII
/// whitespace (spaces, tabs, newlines) and hyphens (e.g. `xxxx xxxx` groups
/// from the printed recovery sheet). When `expected_check_code` is provided
/// (non-blank), verifies either the 16-hex verification tag prefix or the
/// full 64-hex check code against `keys::escrow_canary_tag(&key)`.
///
/// Intermediate key buffers are wrapped in `Zeroizing` so every exit path
/// clears secret bytes.
pub fn parse_key_hex_flexible(
    input: &str,
    expected_check_code: Option<&str>,
) -> BackupResult<[u8; 32]> {
    let cleaned = Zeroizing::new(
        input
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && *c != '-')
            .collect::<String>(),
    );
    if cleaned.len() != 64 {
        return Err(bad(&format!(
            "recovery key must be 64 hex characters (found {} after removing spaces/hyphens)",
            cleaned.len()
        )));
    }
    let decoded = Zeroizing::new(
        hex::decode(cleaned.as_str())
            .map_err(|e| bad(&format!("invalid recovery key hex: {e}")))?,
    );
    if decoded.len() != 32 {
        return Err(bad("recovery key must decode to 32 bytes"));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&decoded);

    if let Some(raw_code) = expected_check_code {
        let code: String = raw_code
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && *c != '-')
            .collect();
        if !code.is_empty() {
            if code.len() != 16 && code.len() != 64 {
                return Err(bad(
                    "verification check code must be 16 hex characters (short tag) or 64 hex characters (full code)",
                ));
            }
            if !code.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(bad(
                    "verification check code must contain only hex characters",
                ));
            }
            let expected = hex::encode(keys::escrow_canary_tag(&key));
            let target = if code.len() == 16 {
                &expected[..16]
            } else {
                &expected[..]
            };
            let code_lower = code.to_ascii_lowercase();
            let mut diff = 0u8;
            for (a, b) in code_lower.bytes().zip(target.bytes()) {
                diff |= a ^ b;
            }
            if diff != 0 {
                return Err(bad(
                    "check code mismatch — double-check the typed recovery key for typos",
                ));
            }
        }
    }

    Ok(*key)
}

/// Recover the wrapping key from in-memory recovery sheet text, verifying its canary.
pub fn parse_key_from_sheet_str(text: &str) -> BackupResult<[u8; 32]> {
    let key_hex = Zeroizing::new(extract_between_markers(text, SHEET_BEGIN, SHEET_END)?);
    let key_bytes =
        Zeroizing::new(hex::decode(key_hex.as_str()).map_err(|e| bad(&format!("sheet key: {e}")))?);
    if key_bytes.len() != 32 {
        return Err(bad("sheet key must be 64 hex characters"));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&key_bytes);

    // Independently verifiable: the sheet's embedded check code must be
    // reproducible from the recovered key.
    let canary_line = extract_after_prefix(text, "Full check code:")
        .ok_or_else(|| bad("sheet is missing the check code"))?;
    let expected = hex::encode(keys::escrow_canary_tag(&key));
    if !canary_line.eq_ignore_ascii_case(&expected) {
        return Err(bad(
            "check code mismatch — transcription error or tampered sheet",
        ));
    }
    Ok(*key)
}

/// Recover the wrapping key from a recovery sheet, verifying its canary.
pub fn read_key_from_sheet(path: &Path) -> BackupResult<[u8; 32]> {
    let text = Zeroizing::new(std::fs::read_to_string(path)?);
    parse_key_from_sheet_str(&text)
}

/// Recover the wrapping key from in-memory USB escrow bytes, verifying its canary.
pub fn parse_key_from_usb_bytes(bytes: &[u8]) -> BackupResult<[u8; 32]> {
    if bytes.len() != USB_MAGIC.len() + 32 + 32 {
        return Err(bad("unexpected escrow file length"));
    }
    if &bytes[..USB_MAGIC.len()] != USB_MAGIC {
        return Err(bad("bad escrow file magic"));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&bytes[USB_MAGIC.len()..USB_MAGIC.len() + 32]);
    let mut canary = [0u8; 32];
    canary.copy_from_slice(&bytes[USB_MAGIC.len() + 32..]);
    if keys::escrow_canary_tag(&key) != canary {
        return Err(bad(
            "check code mismatch — corrupted or tampered escrow file",
        ));
    }
    Ok(*key)
}

/// Recover the wrapping key from a USB escrow file, verifying its canary.
pub fn read_key_from_usb(path: &Path) -> BackupResult<[u8; 32]> {
    let bytes = Zeroizing::new(std::fs::read(path)?);
    parse_key_from_usb_bytes(&bytes)
}

/// Recover the wrapping key from bounded in-memory artifact bytes, dispatching
/// on content (USB magic/length vs. sheet UTF-8 text).
pub fn parse_key_from_artifact_bytes(bytes: &[u8]) -> BackupResult<[u8; 32]> {
    if bytes.len() == USB_MAGIC.len() + 64 {
        parse_key_from_usb_bytes(bytes)
    } else {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| bad("recovery sheet is not valid UTF-8 text"))?;
        parse_key_from_sheet_str(text)
    }
}

/// Recover the wrapping key from either artifact form, dispatching on
/// content (USB magic vs. sheet text).
pub fn read_key_from_artifact(path: &Path) -> BackupResult<[u8; 32]> {
    let meta = std::fs::metadata(path)?;
    if meta.len() == (USB_MAGIC.len() + 64) as u64 {
        read_key_from_usb(path)
    } else {
        read_key_from_sheet(path)
    }
}

/// Verify bounded in-memory artifact bytes against the locally-stored wrapping
/// key (if any). Returns a human-facing status line; never includes key material.
pub fn verify_artifact_bytes(bytes: &[u8], expected: Option<&[u8; 32]>) -> BackupResult<String> {
    let recovered = Zeroizing::new(parse_key_from_artifact_bytes(bytes)?);
    match expected {
        Some(expected) if expected != &*recovered => Err(bad(
            "artifact is internally consistent but does NOT match this \
             machine's backup key — was it generated elsewhere?",
        )),
        _ => {
            let kind = if bytes.len() == USB_MAGIC.len() + 64 {
                "USB"
            } else {
                "sheet"
            };
            Ok(format!("escrow artifact verified ({kind} form)"))
        }
    }
}

/// Verify an artifact against the locally-stored wrapping key (if any).
/// Returns a human-facing status line; never includes key material.
pub fn verify_artifact(path: &Path, expected: Option<&[u8; 32]>) -> BackupResult<String> {
    let recovered = Zeroizing::new(read_key_from_artifact(path)?);
    match expected {
        Some(expected) if expected != &*recovered => Err(bad(
            "artifact is internally consistent but does NOT match this \
             machine's backup key — was it generated elsewhere?",
        )),
        _ => Ok(format!(
            "escrow artifact verified ({} form)",
            artifact_kind(path)
        )),
    }
}

fn artifact_kind(path: &Path) -> &'static str {
    let is_usb = std::fs::metadata(path)
        .map(|m| m.len() == (USB_MAGIC.len() + 64) as u64)
        .unwrap_or(false);
    if is_usb { "USB" } else { "sheet" }
}

fn extract_between_markers(text: &str, begin: &str, end: &str) -> BackupResult<String> {
    let start = text
        .find(begin)
        .ok_or_else(|| bad("missing begin marker"))?;
    let after = start + begin.len();
    let stop = text[after..]
        .find(end)
        .ok_or_else(|| bad("missing end marker"))?;
    let body = &text[after..after + stop];
    let hex_only: String = body.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex_only.len() != 64 {
        return Err(bad(&format!(
            "expected 64 hex characters between markers, found {}",
            hex_only.len()
        )));
    }
    Ok(hex_only.to_lowercase())
}

fn extract_after_prefix(text: &str, prefix: &str) -> Option<String> {
    let idx = text.find(prefix)?;
    let mut lines = text[idx + prefix.len()..].lines();
    let rest_of_line = lines.next()?.trim();
    let candidate = if rest_of_line.is_empty() {
        lines.next()?.trim()
    } else {
        rest_of_line
    };
    // Ignore the short "first 16" preview line by requiring full length.
    if candidate.len() == 64 {
        Some(candidate.to_lowercase())
    } else {
        None
    }
}

fn bad(msg: &str) -> crate::BackupError {
    crate::BackupError::Escrow(msg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn sheet_roundtrip_and_verification() {
        let dir = tmp();
        let path = dir.path().join(SHEET_FILENAME);
        let key = [0x11u8; 32];
        write_recovery_sheet(&path, &key).expect("write sheet");
        let recovered = read_key_from_sheet(&path).expect("parse sheet");
        assert_eq!(recovered, key);
    }

    #[test]
    #[cfg(unix)]
    fn escrow_artifacts_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp();
        let sheet = dir.path().join(SHEET_FILENAME);
        write_recovery_sheet(&sheet, &[0x11u8; 32]).expect("write sheet");
        let usb = dir.path().join(USB_FILENAME);
        write_usb_file(&usb, &[0x22u8; 32]).expect("write usb");
        for p in [&sheet, &usb] {
            let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode,
                0o600,
                "{} must not be group/other readable",
                p.display()
            );
        }
    }

    /// A pre-planted symlink at the artifact path must FAIL the write —
    /// never silently redirect the wrapping key (and the chmod) to an
    /// attacker-chosen file.
    #[test]
    #[cfg(unix)]
    fn escrow_artifacts_refuse_symlink_targets() {
        let dir = tmp();
        let decoy = dir.path().join("decoy.txt");
        let link = dir.path().join(USB_FILENAME);
        std::os::unix::fs::symlink(&decoy, &link).expect("plant symlink");

        let result = write_usb_file(&link, &[0x33u8; 32]);
        assert!(result.is_err(), "writing through a symlink must fail");
        assert!(
            !decoy.exists(),
            "no key material may reach the symlink target"
        );
    }

    #[test]
    fn usb_roundtrip_and_verification() {
        let dir = tmp();
        let path = dir.path().join(USB_FILENAME);
        let key = [0x22u8; 32];
        write_usb_file(&path, &key).expect("write usb");
        assert_eq!(read_key_from_usb(&path).expect("parse usb"), key);
        // Artifact dispatch picks the USB form.
        assert_eq!(read_key_from_artifact(&path).expect("dispatch"), key);
    }

    #[test]
    fn sheet_with_flipped_hex_char_is_rejected() {
        let dir = tmp();
        let path = dir.path().join(SHEET_FILENAME);
        let key = [0x33u8; 32];
        write_recovery_sheet(&path, &key).expect("write");
        let mut text = std::fs::read_to_string(&path).unwrap();
        // Flip one hex character inside the key block.
        let pos = text.find(SHEET_BEGIN).unwrap() + SHEET_BEGIN.len() + 1;
        let orig = text.as_bytes()[pos];
        let flipped = if orig == b'0' { b'1' } else { b'0' };
        unsafe {
            text.as_bytes_mut()[pos] = flipped;
        }
        std::fs::write(&path, text).unwrap();
        let result = read_key_from_sheet(&path);
        assert!(
            result.is_err(),
            "a single transposed character must fail canary verification"
        );
    }

    #[test]
    fn usb_with_tampered_key_is_rejected() {
        let dir = tmp();
        let path = dir.path().join(USB_FILENAME);
        let key = [0x44u8; 32];
        write_usb_file(&path, &key).expect("write");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[5] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(read_key_from_usb(&path).is_err());
    }

    #[test]
    fn verify_artifact_detects_foreign_key() {
        let dir = tmp();
        let path = dir.path().join(USB_FILENAME);
        write_usb_file(&path, &[0x55u8; 32]).expect("write");
        // Internally consistent, but generated from a different key than
        // this machine's.
        let result = verify_artifact(&path, Some(&[0x66u8; 32]));
        assert!(result.is_err());
        // And passes when it matches.
        assert!(verify_artifact(&path, Some(&[0x55u8; 32])).is_ok());
    }

    #[test]
    fn recovery_sheet_cli_hints_match_real_flags() {
        let dir = tmp();
        let path = dir.path().join(SHEET_FILENAME);
        write_recovery_sheet(&path, &[0x77u8; 32]).expect("write sheet");
        let text = std::fs::read_to_string(&path).expect("read sheet");
        assert!(
            text.contains("escrow verify --file"),
            "sheet must advertise --file, not --sheet"
        );
        assert!(
            !text.contains("--sheet"),
            "stale --sheet flag must be removed"
        );
        assert!(
            text.contains("--install-live-key if-absent-or-equal"),
            "sheet must include --install-live-key if-absent-or-equal"
        );
        assert!(
            text.contains("Option 1 (Recommended): Restore inside FerriScribe"),
            "sheet must lead with GUI restore"
        );
        assert!(text.contains("macOS (USB or backup folder):"));
        assert!(text.contains("Windows (PowerShell"));
        assert!(text.contains("Linux (USB or backup folder"));
        assert!(!text.contains("--force"), "stale --force must never appear");
    }

    #[test]
    fn parse_key_hex_flexible_accepts_spaced_multiline_hyphenated_and_check_codes() {
        let key = [0xABu8; 32];
        let hex_full = hex::encode(key);
        let canary = hex::encode(keys::escrow_canary_tag(&key));
        let spaced = format!(
            "{} {}\n{}-{}\n{} {}",
            &hex_full[0..4],
            &hex_full[4..16],
            &hex_full[16..32],
            &hex_full[32..48],
            &hex_full[48..56],
            &hex_full[56..64],
        );
        assert_eq!(parse_key_hex_flexible(&spaced, None).unwrap(), key);
        assert_eq!(
            parse_key_hex_flexible(&spaced, Some(&canary[..16])).unwrap(),
            key
        );
        assert_eq!(
            parse_key_hex_flexible(&spaced, Some(&canary.to_ascii_uppercase())).unwrap(),
            key
        );
        // Blank check code is ignored cleanly.
        assert_eq!(parse_key_hex_flexible(&spaced, Some("   ")).unwrap(), key);
        // Wrong check code fails loudly.
        assert!(parse_key_hex_flexible(&spaced, Some("0000000000000000")).is_err());
        // Bad length check code fails loudly.
        assert!(parse_key_hex_flexible(&spaced, Some("1234")).is_err());
        // Bad key length / non-hex fails loudly.
        assert!(parse_key_hex_flexible("abcd", None).is_err());
        assert!(parse_key_hex_flexible(&"z".repeat(64), None).is_err());
    }

    #[test]
    fn write_escrow_artifacts_txn_protects_existing_files_and_rolls_back_post_rename_failures() {
        let old_key = [0x11u8; 32];
        let new_key = [0x22u8; 32];

        // 1. Fresh key (`is_new_key == true`) refuses if either sheet OR usb already exists,
        //    leaving original bytes completely untouched.
        {
            let dir = tmp();
            let sheet = dir.path().join(SHEET_FILENAME);
            let usb = dir.path().join(USB_FILENAME);
            write_recovery_sheet(&sheet, &old_key).unwrap();
            let orig_sheet = std::fs::read(&sheet).unwrap();

            let err = write_escrow_artifacts_txn(&sheet, &usb, &new_key, true)
                .err()
                .expect("must refuse overwriting existing sheet for fresh key");
            assert!(err.to_string().contains("existing recovery artifacts"));
            assert_eq!(std::fs::read(&sheet).unwrap(), orig_sheet);
            assert!(!usb.exists());

            // Also refuse if only usb exists.
            std::fs::remove_file(&sheet).unwrap();
            write_usb_file(&usb, &old_key).unwrap();
            let orig_usb = std::fs::read(&usb).unwrap();
            assert!(write_escrow_artifacts_txn(&sheet, &usb, &new_key, true).is_err());
            assert_eq!(std::fs::read(&usb).unwrap(), orig_usb);
            assert!(!sheet.exists());
        }

        // 2. Post-rename sync_dir_fd failure on FIRST write (`is_new_key == true`):
        //    sheet was created on disk before returning Err -> rollback MUST remove it!
        {
            let dir = tmp();
            let sheet = dir.path().join(SHEET_FILENAME);
            let usb = dir.path().join(USB_FILENAME);
            let err = write_escrow_artifacts_txn_with(
                &sheet,
                &usb,
                &new_key,
                true,
                |p, k| {
                    write_recovery_sheet(p, k)?;
                    Err(std::io::Error::other(
                        "simulated post-rename sync_dir_fd error",
                    ))
                },
                write_usb_file,
            )
            .err()
            .expect("first-write post-rename failure must error");
            assert!(err.to_string().contains("sync_dir_fd"));
            assert!(
                !sheet.exists(),
                "post-rename failed first write must clean up newly created sheet"
            );
            assert!(!usb.exists());
        }

        // 3. Post-rename sync_dir_fd failure on SECOND write (`is_new_key == true`):
        //    BOTH sheet and usb were written on disk before Err -> rollback MUST remove BOTH!
        {
            let dir = tmp();
            let sheet = dir.path().join(SHEET_FILENAME);
            let usb = dir.path().join(USB_FILENAME);
            let err = write_escrow_artifacts_txn_with(
                &sheet,
                &usb,
                &new_key,
                true,
                write_recovery_sheet,
                |p, k| {
                    write_usb_file(p, k)?;
                    Err(std::io::Error::other(
                        "simulated post-rename usb sync error",
                    ))
                },
            )
            .err()
            .expect("second-write post-rename failure must error");
            assert!(err.to_string().contains("usb sync"));
            assert!(
                !sheet.exists(),
                "sheet must be removed on second-write failure"
            );
            assert!(
                !usb.exists(),
                "usb created before post-rename sync error must also be removed"
            );
        }

        // 4. Existing-key re-emit (`is_new_key == false`) where second write replaces usb
        //    and then fails post-rename sync: BOTH sheet and usb restore exact prior bytes!
        {
            let dir = tmp();
            let sheet = dir.path().join(SHEET_FILENAME);
            let usb = dir.path().join(USB_FILENAME);
            write_recovery_sheet(&sheet, &old_key).unwrap();
            write_usb_file(&usb, &old_key).unwrap();
            let orig_sheet = std::fs::read(&sheet).unwrap();
            let orig_usb = std::fs::read(&usb).unwrap();

            assert!(
                write_escrow_artifacts_txn_with(
                    &sheet,
                    &usb,
                    &new_key,
                    false,
                    write_recovery_sheet,
                    |p, k| {
                        write_usb_file(p, k)?;
                        Err(std::io::Error::other(
                            "simulated post-rename usb sync error",
                        ))
                    },
                )
                .is_err()
            );
            assert_eq!(
                std::fs::read(&sheet).unwrap(),
                orig_sheet,
                "existing sheet must be restored byte-for-byte"
            );
            assert_eq!(
                std::fs::read(&usb).unwrap(),
                orig_usb,
                "existing usb overwritten before post-rename sync error must be restored byte-for-byte"
            );
        }
    }

    /// Regression for P1 bug #8:
    /// - Failed `write_sheet` must never touch `usb_path`.
    /// - Pre-rename refusal on a raced symlink or foreign regular file must NEVER
    ///   unlink the raced entry.
    /// - Newly written `Absent` key material cleanup uses `secure_shred_and_unlink`.
    #[test]
    fn write_escrow_artifacts_txn_tracks_touched_paths_and_protects_raced_entries() {
        let old_key = [0x11u8; 32];
        let new_key = [0x22u8; 32];

        // 8a. Existing-key re-emit where `write_sheet` fails: `usb_path` is untouched
        //     (same inode on Unix, same bytes everywhere).
        {
            let dir = tmp();
            let sheet = dir.path().join(SHEET_FILENAME);
            let usb = dir.path().join(USB_FILENAME);
            write_recovery_sheet(&sheet, &old_key).unwrap();
            write_usb_file(&usb, &old_key).unwrap();
            let orig_usb = std::fs::read(&usb).unwrap();
            #[cfg(unix)]
            let usb_id_before = {
                use std::os::unix::fs::MetadataExt;
                let m = std::fs::symlink_metadata(&usb).unwrap();
                (m.dev(), m.ino())
            };

            let err = write_escrow_artifacts_txn_with(
                &sheet,
                &usb,
                &new_key,
                false,
                |_p, _k| Err(std::io::Error::other("simulated pre-rename sheet failure")),
                write_usb_file,
            )
            .err()
            .expect("sheet failure must error");
            assert!(err.to_string().contains("sheet failure"));
            assert_eq!(std::fs::read(&usb).unwrap(), orig_usb);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let m = std::fs::symlink_metadata(&usb).unwrap();
                assert_eq!(
                    (m.dev(), m.ino()),
                    usb_id_before,
                    "failed write_sheet must not rewrite or replace untouched usb_path"
                );
            }
        }

        // 8b. Fresh-key init where a file races in at `usb_path` while `write_sheet`
        //     fails: `usb_path` was never touched by us and must NOT be unlinked.
        {
            let dir = tmp();
            let sheet = dir.path().join(SHEET_FILENAME);
            let usb = dir.path().join(USB_FILENAME);
            let usb_clone = usb.clone();
            let err = write_escrow_artifacts_txn_with(
                &sheet,
                &usb,
                &new_key,
                true,
                move |_p, _k| {
                    std::fs::write(&usb_clone, b"raced-unrelated-usb")?;
                    Err(std::io::Error::other("sheet write failed"))
                },
                write_usb_file,
            )
            .err()
            .expect("sheet failure must error");
            assert!(err.to_string().contains("sheet write failed"));
            assert_eq!(
                std::fs::read(&usb).unwrap(),
                b"raced-unrelated-usb",
                "untouched usb_path must never be unlinked when write_sheet fails"
            );
        }

        // 8c. Fresh-key init where a foreign regular file races in at `sheet_path`
        //     before `write_sheet` fails pre-rename: raced file must NOT be unlinked.
        {
            let dir = tmp();
            let sheet = dir.path().join(SHEET_FILENAME);
            let usb = dir.path().join(USB_FILENAME);
            let err = write_escrow_artifacts_txn_with(
                &sheet,
                &usb,
                &new_key,
                true,
                |p, _k| {
                    std::fs::write(p, b"raced-user-file")?;
                    Err(std::io::Error::other("pre-rename refusal"))
                },
                write_usb_file,
            )
            .err()
            .expect("pre-rename failure must error");
            assert!(err.to_string().contains("pre-rename refusal"));
            assert_eq!(
                std::fs::read(&sheet).unwrap(),
                b"raced-user-file",
                "pre-rename failure must never unlink a raced regular file"
            );
        }

        // 8d (Unix). Fresh-key init where a symlink races in at `sheet_path` (or `usb_path`)
        //    and `atomic_write_private` refuses it: the raced symlink and its target must
        //    remain intact, while an already-written `sheet_path` IS cleaned up on `usb_path` refusal.
        #[cfg(unix)]
        {
            let dir = tmp();
            let decoy = dir.path().join("decoy.txt");
            std::fs::write(&decoy, b"precious").unwrap();
            let sheet = dir.path().join(SHEET_FILENAME);
            let usb = dir.path().join(USB_FILENAME);
            let decoy_for_sheet = decoy.clone();

            // Raced symlink at sheet_path refused by write_recovery_sheet.
            assert!(
                write_escrow_artifacts_txn_with(
                    &sheet,
                    &usb,
                    &new_key,
                    true,
                    move |p, k| {
                        std::os::unix::fs::symlink(&decoy_for_sheet, p)?;
                        write_recovery_sheet(p, k)
                    },
                    write_usb_file,
                )
                .is_err()
            );
            assert!(
                std::fs::symlink_metadata(&sheet)
                    .expect("raced symlink at sheet_path must not be unlinked")
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(&decoy).unwrap(), b"precious");

            // Clean up symlink, then test raced symlink at usb_path after sheet succeeded.
            std::fs::remove_file(&sheet).unwrap();
            let decoy_for_usb = decoy.clone();
            assert!(
                write_escrow_artifacts_txn_with(
                    &sheet,
                    &usb,
                    &new_key,
                    true,
                    write_recovery_sheet,
                    move |p, k| {
                        std::os::unix::fs::symlink(&decoy_for_usb, p)?;
                        write_usb_file(p, k)
                    },
                )
                .is_err()
            );
            assert!(
                !sheet.exists(),
                "our newly written sheet must be rolled back when usb write fails"
            );
            assert!(
                std::fs::symlink_metadata(&usb)
                    .expect("raced symlink at usb_path must not be unlinked")
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(&decoy).unwrap(), b"precious");
        }

        // 8e (Unix). Verify Absent cleanup routes through `secure_shred_and_unlink`
        //    (which refuses multi-hardlink aliases, unlike `std::fs::remove_file`).
        #[cfg(unix)]
        {
            let dir = tmp();
            let sheet = dir.path().join(SHEET_FILENAME);
            let usb = dir.path().join(USB_FILENAME);
            let rb = write_escrow_artifacts_txn(&sheet, &usb, &new_key, true).unwrap();
            let hard_alias = dir.path().join("alias.txt");
            std::fs::hard_link(&sheet, &hard_alias).unwrap();

            rb.rollback();
            assert!(
                sheet.exists() && hard_alias.exists(),
                "secure_shred_and_unlink must refuse to shred/unlink a hard-linked alias"
            );
            assert!(
                !usb.exists(),
                "normal newly created usb artifact must be shredded and unlinked"
            );
        }
    }

    /// Regression for P2 bug #14: colliding or aliased `sheet_path` and `usb_path`
    /// must be rejected up front before touching either file.
    #[test]
    fn write_escrow_artifacts_txn_rejects_colliding_and_aliased_paths() {
        let key = [0x33u8; 32];
        let dir = tmp();

        // 1. Exact same path.
        let same = dir.path().join("escrow.txt");
        let err = write_escrow_artifacts_txn(&same, &same, &key, true)
            .err()
            .expect("identical paths must be rejected");
        assert!(err.to_string().contains("distinct"));
        assert!(!same.exists());

        // 2. Dot / parent-traversal alias resolving to the same canonical parent + file name.
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let alias_a = dir.path().join(".").join("same-name.escrow");
        let alias_b = sub.join("..").join("same-name.escrow");
        let err = write_escrow_artifacts_txn(&alias_a, &alias_b, &key, true)
            .err()
            .expect("parent-traversal aliased paths must be rejected");
        assert!(err.to_string().contains("same file"));
        assert!(!dir.path().join("same-name.escrow").exists());

        // 3. Symlinked parent directory alias (Unix).
        #[cfg(unix)]
        {
            let link_sub = dir.path().join("sub-link");
            std::os::unix::fs::symlink(&sub, &link_sub).unwrap();
            let real_file = sub.join("key.dat");
            let linked_file = link_sub.join("key.dat");
            let err = write_escrow_artifacts_txn(&real_file, &linked_file, &key, true)
                .err()
                .expect("symlinked parent alias must be rejected");
            assert!(err.to_string().contains("same file"));
            assert!(!real_file.exists());
        }

        // 4. Case-variant alias on case-insensitive macOS/Windows filesystems.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            let upper = dir.path().join("Recovery-Key.TXT");
            let lower = dir.path().join("recovery-key.txt");
            let err = write_escrow_artifacts_txn(&upper, &lower, &key, true)
                .err()
                .expect("case-variant colliding paths must be rejected on macOS/Windows");
            assert!(err.to_string().contains("same file"));
            assert!(!upper.exists() && !lower.exists());
        }
    }
}
