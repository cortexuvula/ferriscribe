//! Key-escrow artifacts: printable recovery sheet + offline USB file.
//!
//! Both artifacts carry the full wrapping key (each must be *independently
//! sufficient* for a clean-machine restore — the restore drill tests
//! recovery from EACH, not from both together) plus the escrow canary tag
//! so either can be verified with zero other secrets.

use std::path::Path;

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

/// Write the binary USB escrow artifact: `[FBK1][key 32][canary 32]`.
pub fn write_usb_file(path: &Path, wrapping: &[u8; 32]) -> std::io::Result<()> {
    let canary = keys::escrow_canary_tag(wrapping);
    let mut out = Zeroizing::new(Vec::with_capacity(USB_MAGIC.len() + 32 + 32));
    out.extend_from_slice(USB_MAGIC);
    out.extend_from_slice(wrapping);
    out.extend_from_slice(&canary);
    write_private_atomic(path, &out)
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
}
