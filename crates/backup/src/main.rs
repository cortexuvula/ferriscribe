//! `ferriscribe-backup` — standalone CLI for FerriScribe's off-machine
//! backup (independent of the Tauri app so schedules survive the app
//! being closed; R2).
//!
//! Top-level flow docs live in the README section "Off-machine backup".

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use medical_backup::agent;
use medical_backup::client::BackupClient;
use medical_backup::escrow;
use medical_backup::keys;
use medical_backup::snapshot::{self, BuildOptions, StagingMode};
use medical_backup::{drill, schedule};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(all(unix, feature = "synthetic-native"))]
    {
        let command = match medical_backup::synthetic_native::prepare(&args) {
            Ok(command) => command,
            Err(_) => {
                eprintln!("STAGE19_SIDECAR_REFUSED_BEFORE_COMMAND");
                return ExitCode::from(4);
            }
        };
        let code = if command == ["stage19-resume-key"] {
            if medical_backup::synthetic_native::resume_key().is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        } else {
            run_cli(&command)
        };
        if medical_backup::synthetic_native::finish(code == ExitCode::SUCCESS).is_err() {
            return ExitCode::from(4);
        }
        code
    }
    #[cfg(not(all(unix, feature = "synthetic-native")))]
    run_cli(&args)
}

// t_ca16766e gate proof: a BIN-ONLY #[cfg(not(unix))] type error in the
// sidecar binary target. Left in place as a permanent canary — the lib
// test step compiles neither this file nor any bin target, so only the
// cargo-check --all-targets step (placed before the sidecar staging
// build) can see it. It caught this one on run 46470466973.
#[cfg(not(unix))]
#[allow(dead_code)]
fn t_ca16766e_bin_only_canary() {
    // Deliberately explicit: an inferred `&str` here is what slipped
    // through the test-only gate and broke the Windows sidecar build.
    let _refusal: String = String::from("deliberate &str into String");
}

fn run_cli(args: &[String]) -> ExitCode {
    let (cmd, rest) = match args.split_first() {
        Some((cmd, rest)) => (cmd.as_str(), rest),
        None => {
            print_usage();
            return ExitCode::from(2);
        }
    };
    if matches!(cmd, "--help" | "-h" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let flags = if cmd == "restore" {
        match parse_restore_flags(rest) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        }
    } else if allowed_flags_for(cmd).is_some() {
        match Flags::parse_for_command(cmd, rest) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        }
    } else {
        eprintln!("unknown subcommand: {cmd}");
        print_usage();
        return ExitCode::from(2);
    };

    let result = match cmd {
        "escrow" => cmd_escrow(&flags),
        "backup" => run_blocking(cmd_backup(&flags)),
        "backup-and-push" => run_blocking(cmd_backup_and_push(&flags)),
        "push" => run_blocking(cmd_push(&flags)),
        "pull" => run_blocking(cmd_pull(&flags)),
        "verify" => run_blocking(cmd_verify(&flags)),
        "restore" => run_blocking(cmd_restore(&flags)),
        "drill" => run_blocking(cmd_drill(&flags)),
        "serve" => run_blocking(cmd_serve(&flags)),
        "install-schedule" => cmd_install_schedule(&flags),
        "uninstall-schedule" => cmd_uninstall_schedule(),
        _ => unreachable!("subcommand validated above"),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!(
        "ferriscribe-backup — encrypted off-machine backup for FerriScribe

  escrow init [--out-dir DIR]              generate the wrapping key (keychain) + write
                                            the recovery sheet and USB escrow files
  escrow verify --file PATH                verify an escrow artifact (sheet or USB)
  backup [--data-dir DIR] [--recordings-dir DIR] [--out DIR] [--staging-dir DIR]
                                            build an encrypted v4 snapshot locally
                                            (private staged copies + source drill)
  backup-and-push ... (--url URL --token T | --dest DIR) [--staging-dir DIR]
                                            build + push (agent or folder) + drill;
                                            --token may instead come from the
                                            FERRISCRIBE_BACKUP_APPEND_TOKEN env
  push --url URL --token T --snapshot-dir DIR
  pull --url URL --token T [--id ID] --out DIR (--escrow-file F | --key-hex H [--check-code C])
  verify --snapshot-dir DIR (--escrow-file F | --key-hex H [--check-code C])
  restore (--snapshot-dir DIR | --store-dir DIR) --dest DIR
          (--escrow-file F | --key-hex H [--check-code C]) [--replace-destination]
          [--install-live-key if-absent-or-equal|overwrite]
                                            restore a snapshot (default: Skip — no
                                            keychain access; replacement and key
                                            install are independent choices)
  drill (--snapshot-dir DIR | --store-dir DIR | --url URL --token T) [--data-dir DIR] ...
                                            restore to a private scratch dir under data-dir
                                            and verify; exits 1 loudly on any failure
  serve --root DIR --bind IP:PORT           run the append-only target agent (tokens via
                                            FERRISCRIBE_BACKUP_APPEND_TOKEN /
                                            FERRISCRIBE_BACKUP_ADMIN_TOKEN)
  install-schedule --hour H --minute M [--url URL --token T | --dest DIR]
                                            install the launchd daily backup agent
  uninstall-schedule                       remove the launchd agent"
    );
}

// ── flag parsing (deliberately tiny; no clap dependency) ─────────────────

#[derive(Debug)]
struct Flags {
    values: std::collections::HashMap<String, String>,
    positional: Vec<String>,
}

fn allowed_flags_for(cmd: &str) -> Option<&'static [&'static str]> {
    match cmd {
        "escrow" => Some(&["out-dir", "file"]),
        "backup" => Some(&["data-dir", "recordings-dir", "out", "staging-dir"]),
        "backup-and-push" => Some(&[
            "data-dir",
            "recordings-dir",
            "out",
            "dest",
            "url",
            "token",
            "keep-local",
            "staging-dir",
        ]),
        "push" => Some(&[
            "url",
            "token",
            "snapshot-dir",
            "recordings-dir",
            "escrow-file",
            "key-hex",
        ]),
        "pull" => Some(&[
            "url",
            "token",
            "out",
            "id",
            "escrow-file",
            "key-hex",
            "check-code",
        ]),
        "verify" => Some(&["snapshot-dir", "escrow-file", "key-hex", "check-code"]),
        "drill" => Some(&[
            "data-dir",
            "snapshot-dir",
            "store-dir",
            "url",
            "token",
            "escrow-file",
            "key-hex",
            "check-code",
        ]),
        "serve" => Some(&["root", "bind"]),
        "install-schedule" => Some(&[
            "hour",
            "minute",
            "url",
            "token",
            "dest",
            "data-dir",
            "recordings-dir",
        ]),
        "uninstall-schedule" => Some(&[]),
        _ => None,
    }
}

impl Flags {
    /// Strict flag parser for non-restore subcommands: supports both
    /// `--flag VALUE` and `--flag=VALUE`, rejects unknown/duplicate flags,
    /// missing values, and unexpected positional arguments.
    fn parse_for_command(cmd: &str, args: &[String]) -> Result<Self, medical_backup::BackupError> {
        let allowed = allowed_flags_for(cmd).ok_or_else(|| {
            medical_backup::BackupError::Setup(format!("unknown subcommand '{cmd}'"))
        })?;
        let max_positional = usize::from(cmd == "escrow");

        let mut values = std::collections::HashMap::new();
        let mut positional = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if let Some(rest) = a.strip_prefix("--") {
                if rest.is_empty() {
                    return Err(medical_backup::BackupError::Setup(format!(
                        "unexpected '--' for {cmd} command"
                    )));
                }
                let (name, inline_val) = match rest.split_once('=') {
                    Some((k, v)) => (k, Some(v)),
                    None => (rest, None),
                };
                if name.is_empty() || !allowed.contains(&name) {
                    return Err(medical_backup::BackupError::Setup(format!(
                        "unknown flag '--{name}' for {cmd} command"
                    )));
                }
                if values.contains_key(name) {
                    return Err(medical_backup::BackupError::Setup(format!(
                        "duplicate flag '--{name}'"
                    )));
                }
                let val = if let Some(v) = inline_val {
                    if v.is_empty() {
                        return Err(medical_backup::BackupError::Setup(format!(
                            "'--{name}' requires a non-empty value"
                        )));
                    }
                    i += 1;
                    v.to_string()
                } else {
                    let Some(v) = args.get(i + 1).filter(|v| !v.starts_with("--")) else {
                        return Err(medical_backup::BackupError::Setup(format!(
                            "'--{name}' requires a value argument"
                        )));
                    };
                    if v.is_empty() {
                        return Err(medical_backup::BackupError::Setup(format!(
                            "'--{name}' requires a non-empty value"
                        )));
                    }
                    i += 2;
                    v.clone()
                };
                values.insert(name.to_string(), val);
            } else if a.starts_with('-') && a.len() > 1 {
                return Err(medical_backup::BackupError::Setup(format!(
                    "unknown flag '{a}' for {cmd} command"
                )));
            } else {
                if positional.len() >= max_positional {
                    return Err(medical_backup::BackupError::Setup(format!(
                        "unexpected positional argument '{a}' for {cmd} command"
                    )));
                }
                positional.push(a.clone());
                i += 1;
            }
        }
        Ok(Self { values, positional })
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.values
            .get(name)
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
    }

    /// True when a boolean flag was passed (`--force`).
    fn has(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }

    fn req(&self, name: &str) -> Result<String, medical_backup::BackupError> {
        self.get(name).map(|s| s.to_string()).ok_or_else(|| {
            medical_backup::BackupError::Setup(format!("missing required flag --{name}"))
        })
    }

    /// Resolve the target's append token: an explicit `--token` flag
    /// wins, otherwise fall back to the FERRISCRIBE_BACKUP_APPEND_TOKEN
    /// environment variable. The env path exists so the launchd-scheduled
    /// job can carry the credential in the plist's EnvironmentVariables
    /// (a 0600 file) instead of argv, where any local user could read it
    /// via `ps`.
    fn req_token(&self) -> Result<String, medical_backup::BackupError> {
        if let Some(t) = self.get("token") {
            return Ok(t.to_string());
        }
        std::env::var("FERRISCRIBE_BACKUP_APPEND_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| {
                medical_backup::BackupError::Setup(
                    "missing required flag --token (or FERRISCRIBE_BACKUP_APPEND_TOKEN env)".into(),
                )
            })
    }
}

type CmdResult = Result<(), medical_backup::BackupError>;

/// Best-effort temp-dir cleanup on scope exit — assembled snapshots can
/// be hundreds of MB and the --store-dir staging must not leak.
struct TempDirOnDrop(PathBuf);
impl Drop for TempDirOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_blocking<F: std::future::Future<Output = CmdResult>>(fut: F) -> CmdResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(fut)
}

// ── key resolution ───────────────────────────────────────────────────────

/// Resolve the wrapping key from --escrow-file / --key-hex (+ optional --check-code) / keychain.
fn resolve_wrapping_key(flags: &Flags) -> medical_backup::BackupResult<[u8; 32]> {
    if let Some(file) = flags.get("escrow-file") {
        return escrow::read_key_from_artifact(Path::new(file));
    }
    if let Some(hexkey) = flags.get("key-hex") {
        return escrow::parse_key_hex_flexible(hexkey, flags.get("check-code"));
    }
    keys::load_wrapping_key()
}

/// Load the EXISTING backup wrapping key for CLI backup/schedule commands.
/// Never silently mints an un-escrowed key in the OS keychain.
fn require_existing_wrapping_key_cli() -> medical_backup::BackupResult<[u8; 32]> {
    match keys::load_wrapping_key() {
        Ok(k) => Ok(k),
        Err(medical_backup::BackupError::MissingKey(_)) => Err(medical_backup::BackupError::MissingKey(
            "no backup recovery key is set up yet — run `ferriscribe-backup escrow init --out-dir <DIR>` \
             or generate and print your recovery key in Settings → Backup first"
                .into(),
        )),
        Err(e) => Err(e),
    }
}

// ── subcommands ──────────────────────────────────────────────────────────

fn cmd_escrow(flags: &Flags) -> CmdResult {
    match flags.positional.first().map(|s| s.as_str()) {
        Some("init") => {
            let out_dir = flags
                .get("out-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            let sheet = out_dir.join(escrow::SHEET_FILENAME);
            let usb = out_dir.join(escrow::USB_FILENAME);
            let _wrapping = keys::init_or_load_escrowed_wrapping_key(&sheet, &usb)?;
            println!("recovery sheet : {}", sheet.display());
            println!("  → PRINT it and store it in a safe, off-machine, fire-protected place.");
            println!("usb escrow file: {}", usb.display());
            println!("  → COPY it to an offline USB stick (not left plugged in).");
            println!("Both artifacts are independently sufficient and independently verifiable:");
            println!("  ferriscribe-backup escrow verify --file <path>");
            Ok(())
        }
        Some("verify") => {
            let file = flags.req("file")?;
            let expected = keys::load_wrapping_key().ok();
            let status = escrow::verify_artifact(Path::new(&file), expected.as_ref())?;
            println!("{status}");
            Ok(())
        }
        _ => Err(medical_backup::BackupError::Escrow(
            "escrow requires `init` or `verify --file PATH`".into(),
        )),
    }
}

fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .map(|d| d.join("rust-medical-assistant"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Typed outcome of truthful read-only source resolution (Stage02
/// B1a). Resolution either names a real configured source, names the
/// DOCUMENTED default (only when the config is valid, readable and has
/// no `storage_path` set), or fails with a typed cause. It never falls
/// back from a broken configured/custom source to an empty default
/// tree, and never creates anything.
#[derive(Debug, PartialEq, Eq)]
pub enum ResolvedSource {
    /// The app config was read successfully and names a custom
    /// `storage_path`. The directory is NOT created and its existence
    /// is checked by the caller at capture time.
    Configured(PathBuf),
    /// The app config was read successfully and has no `storage_path`:
    /// the documented default `<data-dir>/recordings` applies.
    Default(PathBuf),
}

/// Typed resolution failure. Every variant means "do not run a backup
/// against a default/empty tree" — the operator must fix the source.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// No `medical.db` in the data directory: there is no clinical
    /// store to resolve a configured source FROM. Backing up a
    /// defaulted empty tree would be a false success.
    #[error("no clinical database at {0}; nothing to resolve a configured source from")]
    DbMissing(PathBuf),
    /// The clinical DB exists but no keychain key is available
    /// (secondary machine, locked keychain, legacy plaintext install):
    /// its config cannot be read. Never mint a key to find out.
    #[error(
        "no database key available in the keychain; cannot read the configured source read-only"
    )]
    KeyUnavailable,
    /// The DB could not be opened read-only (permissions, I/O).
    #[error("cannot open {0} read-only: {1}")]
    DbUnreadable(PathBuf, #[source] rusqlite::Error),
    /// The key was rejected / the store is corrupt (PRAGMA key failed).
    #[error("cannot decrypt {0} with the available key (wrong key or corrupt store)")]
    KeyRejected(PathBuf),
    /// The app config row could not be read from the opened DB.
    #[error("cannot read app config from {0}")]
    ConfigUnreadable(PathBuf, #[source] medical_db::DbError),
}

/// Resolve the recordings source directory READ-ONLY with truthful
/// errors (Stage02 B1a replaces the Stage01 `Option` resolver, which
/// masked key/open/config failures and fell back to the default).
///
/// - No `storage_path` on a VALID readable config → documented default.
/// - Unavailable key / unreadable or corrupt DB / unreadable config →
///   typed [`SourceError`]; NO fallback to an empty/default tree.
/// - Never creates directories, never opens a migrating connection,
///   never mints a key (`get_db_key` only — the EXISTING key).
pub fn resolve_recordings_dir_truthful(
    db_path: &Path,
    data_dir: &Path,
) -> Result<ResolvedSource, SourceError> {
    if !db_path.is_file() {
        return Err(SourceError::DbMissing(db_path.to_path_buf()));
    }
    // Read-only key lookup: a sidecar resolving paths must never mint
    // keys. No key → typed refusal (this machine cannot read this DB's
    // config at all), NOT a default-tree fallback.
    let key = medical_security::keychain::get_db_key()
        .map_err(|e| {
            tracing::warn!(error = %e, "keychain read failed during source resolution");
            SourceError::KeyUnavailable
        })?
        .ok_or(SourceError::KeyUnavailable)?;
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| SourceError::DbUnreadable(db_path.to_path_buf(), e))?;
    medical_db::encryption::apply_pragma_key(&conn, &key)
        .map_err(|_| SourceError::KeyRejected(db_path.to_path_buf()))?;
    let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn).map_err(|e| {
        // SQLCipher applies the key lazily: a wrong key survives the
        // PRAGMA and only fails at the first actual read ("file is not
        // a database"). That is the wrong-key/corrupt-store signal, not
        // a config-schema problem.
        match &e {
            medical_db::DbError::Sqlite(rusqlite::Error::SqliteFailure(f, _))
                if f.code == rusqlite::ErrorCode::NotADatabase =>
            {
                SourceError::KeyRejected(db_path.to_path_buf())
            }
            _ => SourceError::ConfigUnreadable(db_path.to_path_buf(), e),
        }
    })?;
    // `c.migrate()` is the in-memory AppConfig migration, not a DB
    // schema change.
    cfg.migrate();
    match cfg.storage_path.filter(|s| !s.is_empty()) {
        Some(configured) => Ok(ResolvedSource::Configured(PathBuf::from(configured))),
        None => Ok(ResolvedSource::Default(data_dir.join("recordings"))),
    }
}

/// Stage07 B2b2: read the saved source qualification expectations from
/// AppConfig through the READ-ONLY resolver path — existing-only
/// keychain key, `SQLITE_OPEN_READ_ONLY` open, no migration beyond the
/// in-memory `migrate()`, no source creation. The CLI consumes the SAME
/// saved config the app persisted (Settings → Backup); the sidecar argv
/// never carries it.
fn load_saved_qualification(
    db_path: &Path,
    data_dir: &Path,
) -> medical_backup::BackupResult<Option<medical_core::types::settings::BackupSourceQualification>>
{
    let wrap_err = |e: SourceError| {
        medical_backup::BackupError::Setup(format!("saved source configuration unreadable: {e}"))
    };
    if !db_path.is_file() {
        return Err(medical_backup::BackupError::Setup(format!(
            "data directory {} has no database; no saved source configuration",
            data_dir.display()
        )));
    }
    let key = medical_security::keychain::get_db_key()
        .map_err(|e| medical_backup::BackupError::Setup(format!("keychain read failed: {e}")))?
        .ok_or_else(|| wrap_err(SourceError::KeyUnavailable))?;
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| wrap_err(SourceError::DbUnreadable(db_path.to_path_buf(), e)))?;
    medical_db::encryption::apply_pragma_key(&conn, &key)
        .map_err(|_| wrap_err(SourceError::KeyRejected(db_path.to_path_buf())))?;
    let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn)
        .map_err(|e| wrap_err(SourceError::ConfigUnreadable(db_path.to_path_buf(), e)))?;
    cfg.migrate();
    Ok(cfg.backup_source_qualification)
}

/// Acquire the sidecar's SOURCE ROLE (shared BackupReader lease on the
/// data directory) BEFORE any clinical key lookup or DB read (Stage02
/// B1a lock order: source role → job serialization → artifact guard →
/// DB transaction). A sidecar attaching while the app holds AppOwner
/// DEFERS explicitly (typed busy) rather than failing the running
/// owner's backup or reading the store beside it.
fn acquire_source_role(
    data_dir: &Path,
) -> medical_backup::BackupResult<medical_db::ownership::DataDirLease> {
    medical_db::ownership::try_acquire_shared(data_dir).map_err(|e| match e {
        medical_db::ownership::OwnershipError::AlreadyHeld => medical_backup::BackupError::Setup(
            "the FerriScribe app is running and owns the data directory; the backup sidecar defers (app-owned backups run in-app)".into(),
        ),
        medical_db::ownership::OwnershipError::DataDirMissing(p) => {
            medical_backup::BackupError::Setup(format!(
                "data directory {} does not exist; no clinical source to back up",
                p.display()
            ))
        }
        other => medical_backup::BackupError::Setup(format!(
            "cannot acquire backup-reader lease: {other}"
        )),
    })
}

/// Resolve the recordings dir through the truthful resolver, mapping
/// typed source errors to setup failures. Only called with the source
/// role already held.
fn resolve_recordings_dir_or_fail(
    db_path: &Path,
    data_dir: &Path,
) -> medical_backup::BackupResult<PathBuf> {
    match resolve_recordings_dir_truthful(db_path, data_dir) {
        Ok(ResolvedSource::Configured(p)) | Ok(ResolvedSource::Default(p)) => Ok(p),
        Err(e) => Err(medical_backup::BackupError::Setup(format!(
            "backup source unavailable: {e}"
        ))),
    }
}

fn build_options_from(flags: &Flags) -> medical_backup::BackupResult<BuildOptions> {
    // Stage03 B1b1: the default CLI build is the v4 qualified private-
    // copy capture (DB-derived coverage + FBTAG2), staged on the
    // destination volume or an explicit --staging-dir.

    let data_dir = flags
        .get("data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    let db_path = data_dir.join("medical.db");
    let recordings_dir = match flags.get("recordings-dir") {
        Some(explicit) => PathBuf::from(explicit),
        None => resolve_recordings_dir_or_fail(&db_path, &data_dir)?,
    };
    let out = flags
        .get("out")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("backups"));
    std::fs::create_dir_all(&out)?;
    // Existing-only clinical key (Stage02 B1a): a backup sidecar must
    // never MINT a keychain entry. No key → loud setup failure.
    let db_key = medical_security::keychain::get_db_key()
        .map_err(|e| medical_backup::BackupError::Setup(format!("keychain read failed: {e}")))?
        .ok_or_else(|| {
            medical_backup::BackupError::Setup(
                "no database key in the keychain; a backup requires the existing key (never mints one)".into(),
            )
        })?;
    let staging_root = match flags.get("staging-dir") {
        // Stage root must exist; never conjure a missing mounted root.
        Some(dir) => {
            let p = PathBuf::from(dir);
            if !p.is_dir() {
                return Err(medical_backup::BackupError::Setup(format!(
                    "staging directory {} is not available",
                    p.display()
                )));
            }
            Some(p)
        }
        None => None,
    };
    Ok(BuildOptions {
        db_path,
        recordings_dir,
        // Machine-bound config/keys.json is never copied into new production
        // snapshots; it is encrypted with destination-local salt.bin + keychain.
        keystore_path: None,
        dest_dir: out,
        db_key,
        wrapping_key: require_existing_wrapping_key_cli()?,
        // Stage03 B1b1: qualified private-copy staging by default; the
        // legacy Hardlink/Stream modes remain internal fixtures.
        staging: StagingMode::PrivateCopy,
        scope: medical_backup::coverage::BackupScope::Device,
        staging_root,
        capacity_probe: None,
        capture_observer: None,
    })
}

async fn cmd_backup(flags: &Flags) -> CmdResult {
    let data_dir = flags
        .get("data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    // Source role BEFORE any key lookup or option build (Stage02 B1a).
    let _source_role = match acquire_source_role(&data_dir) {
        Ok(lease) => lease,
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("the backup sidecar defers") {
                // Deferral is not a failure: the running app owns this
                // data directory and its own in-app backups.
                println!("skipped: {msg}");
                return Ok(());
            }
            return Err(e);
        }
    };
    let opts = build_options_from(flags)?;
    let receipt = snapshot::build_snapshot(&opts, &_source_role)?;
    println!(
        "snapshot {} built at {}",
        receipt.snapshot_id,
        opts.dest_dir.join(&receipt.snapshot_id).display()
    );
    println!(
        "  files: {}, recordings rows: {}, bytes: {}",
        receipt.file_count, receipt.recording_count, receipt.total_bytes
    );
    if let Some(summary) = &receipt.coverage_summary {
        println!(
            "  coverage ({}): {} captured / {} remote-excluded / {} pending / {} missing / {} unknown / {} audio-free / {} pending reservation(s)",
            summary.scope,
            summary.captured,
            summary.excluded_remote,
            summary.pending,
            summary.missing_required,
            summary.unknown,
            summary.audio_free,
            summary.pending_reservations
        );
    }
    // Qualified capture is only real once a source drill passes on it.
    let drill_scratch = drill::DrillScratchRoot::prepare(&data_dir)?;
    let outcome = drill::run_drill_with_scratch_root(
        &opts.dest_dir.join(&receipt.snapshot_id),
        &opts.wrapping_key,
        drill_scratch.path(),
    );
    for check in &outcome.checks {
        println!("  ✓ {check}");
    }
    if outcome.passed {
        println!(
            "source drill passed (qualification: {})",
            outcome.qualification
        );
        Ok(())
    } else {
        for failure in &outcome.failures {
            eprintln!("  ✗ {failure}");
        }
        Err(medical_backup::BackupError::Verification(
            "source drill failed — this snapshot cannot be certified".into(),
        ))
    }
}

/// The scheduled unit, now delegating to `job::run_backup_job` — the SAME
/// code path the app's "Back up now" button runs. A failure is a loud
/// non-zero exit so launchd logs and the user notices (R4); the status
/// file the pane reads is written either way.
async fn cmd_backup_and_push(flags: &Flags) -> CmdResult {
    let data_dir = flags
        .get("data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    // Source role BEFORE any key lookup or job serialization (Stage02
    // B1a lock order). The lease MOVES into the blocking job closure —
    // production run_backup_job receives the held source proof and keeps
    // it alive through capture.
    let source_role = match acquire_source_role(&data_dir) {
        Ok(lease) => lease,
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("the backup sidecar defers") {
                println!("skipped: {msg}");
                return Ok(());
            }
            return Err(e);
        }
    };
    let db_path = data_dir.join("medical.db");
    let recordings_dir = match flags.get("recordings-dir") {
        Some(explicit) => PathBuf::from(explicit),
        None => resolve_recordings_dir_or_fail(&db_path, &data_dir)?,
    };
    // Stage07 B2b2: agent targets load the saved SAME-target source
    // expectations from AppConfig through the READ-ONLY resolver (no
    // migration, no source creation, no key mint — the existing-only
    // key + SQLITE_OPEN_READ_ONLY path the recordings resolver uses).
    let source_expectation: Option<medical_core::types::settings::BackupSourceQualification> =
        match flags.get("url") {
            Some(url) => {
                let expect = load_saved_qualification(&db_path, &data_dir)?;
                match expect {
                    None => Err(medical_backup::BackupError::Setup(format!(
                        "the saved configuration has no source qualification expectations \
                         for remote target {url} — import the admin trust export in \
                         Settings → Backup before a remote push"
                    ))),
                    Some(e) if !e.matches_target_url(url) => {
                        Err(medical_backup::BackupError::Setup(format!(
                            "the saved source qualification is for target {} but this run \
                             targets {url} — refusing to reuse mismatched expectations",
                            e.target_url
                        )))
                    }
                    Some(e) => Ok(Some(e)),
                }
            }
            None => Ok(None),
        }?;
    let cfg = medical_backup::job::JobConfig {
        recordings_dir,
        db_path,
        // Machine-bound config/keys.json is never copied into new production snapshots.
        keystore_path: None,
        data_dir,
        target: if let Some(dest) = flags.get("dest") {
            if flags.get("url").is_some() {
                return Err(medical_backup::BackupError::Setup(
                    "choose one destination: --url or --dest, not both".into(),
                ));
            }
            Some(medical_backup::job::BackupTarget::Folder {
                path: PathBuf::from(dest),
            })
        } else if let Some(url) = flags.get("url") {
            Some(medical_backup::job::BackupTarget::Agent {
                url: url.to_string(),
                token: flags.req_token()?,
            })
        } else {
            None
        },
        keep_local: flags
            .get("keep-local")
            .and_then(|v| v.parse().ok())
            .unwrap_or(14),
        staging_root: match flags.get("staging-dir") {
            Some(dir) => {
                let p = PathBuf::from(dir);
                if !p.is_dir() {
                    return Err(medical_backup::BackupError::Setup(format!(
                        "staging directory {} is not available",
                        p.display()
                    )));
                }
                Some(p)
            }
            None => None,
        },
        // Stage07 B2b2: an agent target loads the SAME saved expectations
        // the app persisted (Settings → Backup), read-only — the sidecar's
        // argv carries no new secrets or trust assumptions, and a URL
        // override that does not match the saved expectations is refused
        // by the job itself (never a silent reuse).
        source_expectation,
        transport_loopback_test: false,
    };
    // Existing-only clinical key (Stage02 B1a): never mint from a
    // backup entrypoint.
    let db_key = medical_security::keychain::get_db_key()
        .map_err(|e| medical_backup::BackupError::Setup(format!("keychain read failed: {e}")))?
        .ok_or_else(|| {
            medical_backup::BackupError::Setup(
                "no database key in the keychain; a backup requires the existing key (never mints one)".into(),
            )
        })?;
    let wrapping = require_existing_wrapping_key_cli()?;

    let out_dir = flags.get("out").map(PathBuf::from);
    // The job is sync, so it must run on a blocking thread, not this
    // async one. The source-role lease moves in with it.
    let outcome = tokio::task::spawn_blocking(move || {
        medical_backup::job::run_backup_job_with_out_dir(
            &cfg,
            out_dir.as_deref(),
            db_key,
            wrapping,
            &source_role,
        )
    })
    .await
    .map_err(|e| medical_backup::BackupError::Setup(format!("job task: {e}")))?;

    for event in &outcome.events {
        match event.kind {
            medical_backup::job::JobEventKind::Ok => println!("  ✓ {}", event.line),
            medical_backup::job::JobEventKind::Fail => eprintln!("  ✗ {}", event.line),
            medical_backup::job::JobEventKind::Step => println!("{}", event.line),
        }
    }
    finish_backup_and_push_outcome(&outcome)
}

fn finish_backup_and_push_outcome(outcome: &medical_backup::job::JobOutcome) -> CmdResult {
    if outcome.skipped {
        // Another job (e.g. the daily timer vs a StartOnMount catch-up)
        // is already running — not a failure. Exit 0 so launchd doesn't
        // log spurious nightly errors; the running job owns the status.
        println!("skipped: another backup job is already running");
        return Ok(());
    }
    // Stage07 B2b2: the CLI renders the structured outcome
    // explicitly — exit 0 for `awaitingVerification` means QUEUED
    // UPLOAD, never "backup verified" (JobOutcome::success stays
    // strictly verified).
    let base = match outcome.outcome() {
        medical_backup::job::JobAttemptOutcome::Verified => {
            println!("backup job passed (independently verified current)");
            Ok(())
        }
        medical_backup::job::JobAttemptOutcome::AwaitingVerification => {
            println!(
                "backup upload queued — awaiting independent verification (NOT \
                 backup-verified yet)"
            );
            Ok(())
        }
        medical_backup::job::JobAttemptOutcome::Skipped => {
            println!("skipped: another backup job is already running");
            Ok(())
        }
        medical_backup::job::JobAttemptOutcome::Failed => {
            Err(medical_backup::BackupError::Setup(format!(
                "backup job failed: {}",
                outcome
                    .status
                    .failure
                    .as_deref()
                    .unwrap_or("unknown failure")
            )))
        }
    };
    if let Some(status_err) = &outcome.status_write_failed {
        return match base {
            Ok(()) => Err(medical_backup::BackupError::Setup(format!(
                "backup status persistence failed: {status_err}"
            ))),
            Err(e) => Err(medical_backup::BackupError::Setup(format!(
                "{e} (and {status_err})"
            ))),
        };
    }
    base
}

async fn cmd_push(flags: &Flags) -> CmdResult {
    let url = flags.req("url")?;
    let token = flags.req_token()?;
    let dir = flags.req("snapshot-dir")?;
    let wrapping = resolve_wrapping_key(flags)?;
    let recordings = flags.get("recordings-dir").map(PathBuf::from);
    let (receipt, stats) = BackupClient::new(url, token)
        .push_snapshot(Path::new(&dir), recordings.as_deref(), &wrapping)
        .await?;
    println!(
        "pushed {} ({} new blob(s), {} already on target)",
        receipt.snapshot_id, stats.uploaded, stats.skipped
    );
    Ok(())
}

async fn cmd_pull(flags: &Flags) -> CmdResult {
    let url = flags.req("url")?;
    let token = flags.req_token()?;
    let out = flags.req("out")?;
    let wrapping = resolve_wrapping_key(flags)?;
    let id = flags.get("id");
    let local = BackupClient::new(url, token)
        .pull_snapshot(id, Path::new(&out), &wrapping)
        .await?;
    println!("pulled + verified: {}", local.display());
    Ok(())
}

async fn cmd_verify(flags: &Flags) -> CmdResult {
    let dir = flags.req("snapshot-dir")?;
    let wrapping = resolve_wrapping_key(flags)?;
    let summary = snapshot::verify_snapshot(Path::new(&dir), &wrapping)?;
    println!(
        "snapshot {} verified: {} files, {} bytes, {} recording rows",
        summary.receipt.snapshot_id,
        summary.files_checked,
        summary.total_bytes,
        summary.receipt.recording_count
    );
    Ok(())
}

/// D5/Q6: legacy `--force` was conflating destination replacement with
/// live-key overwrite. It is refused with this actionable explanation
/// BEFORE any key lookup, assembly, or destination write.
const LEGACY_FORCE_MESSAGE: &str = concat!(
    "--force has been replaced by two independent options:\n",
    "  --replace-destination     allow restoring into a non-empty directory\n",
    "  --install-live-key if-absent-or-equal|overwrite\n",
    "                            install the recovered DB key into the live\n",
    "                            keychain (default: Skip -- no keychain access)\n",
    "\n",
    "These are no longer conflated. Remove --force and choose the\n",
    "specific permission(s) you need."
);

/// Strict parser for restore flags that rejects unknown/duplicate flags,
/// missing values, value-on-boolean, equals-form, and positional arguments
/// BEFORE any key lookup, assembly, or destination writes (D5/D6/Q6).
fn parse_restore_flags(args: &[String]) -> Result<Flags, medical_backup::BackupError> {
    let valid_flags: std::collections::HashSet<&str> = [
        "snapshot-dir",
        "store-dir",
        "dest",
        "escrow-file",
        "key-hex",
        "check-code",
        "replace-destination",
        "install-live-key",
    ]
    .into_iter()
    .collect();
    let boolean_flags: std::collections::HashSet<&str> =
        ["replace-destination"].into_iter().collect();

    let mut values = std::collections::HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            // Stop processing flags; everything after is positional.
            i += 1;
            break;
        }
        if let Some(name) = a.strip_prefix("--") {
            // D5/Q6: legacy --force is an actionable pre-mutation error —
            // refused HERE, before any key lookup/assembly/destination write.
            if name == "force" {
                return Err(medical_backup::BackupError::Setup(
                    LEGACY_FORCE_MESSAGE.to_string(),
                ));
            }
            // Handle --flag=value form (reject for restore)
            if name.contains('=') {
                return Err(medical_backup::BackupError::Setup(format!(
                    "invalid flag format '--{name}': use '--{flag} VALUE' (space-separated), not '--{flag}=value'",
                    flag = name.split('=').next().unwrap_or(name)
                )));
            }
            if !valid_flags.contains(name) {
                return Err(medical_backup::BackupError::Setup(format!(
                    "unknown flag '--{name}' for restore command"
                )));
            }
            if !seen.insert(name) {
                return Err(medical_backup::BackupError::Setup(format!(
                    "duplicate flag '--{name}'"
                )));
            }
            if boolean_flags.contains(name) {
                // Boolean flag: must NOT have a following value argument
                // (i.e. no next arg or next arg starts with --)
                let next_has_value = args
                    .get(i + 1)
                    .map(|v| !v.starts_with("--"))
                    .unwrap_or(false);
                if next_has_value {
                    return Err(medical_backup::BackupError::Setup(format!(
                        "'--{name}' does not take a value (got '{}')",
                        args[i + 1]
                    )));
                }
                values.insert(name.to_string(), String::new());
                i += 1;
            } else {
                // Value flag: require a following value argument
                let value = args
                    .get(i + 1)
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| {
                        medical_backup::BackupError::Setup(format!(
                            "'--{name}' requires a value argument"
                        ))
                    })?;
                values.insert(name.to_string(), value.clone());
                i += 2;
            }
        } else {
            // Positional argument — reject for restore
            return Err(medical_backup::BackupError::Setup(format!(
                "unexpected positional argument '{}': restore takes only --flags",
                a
            )));
        }
    }
    // Remaining positional args after -- are rejected too
    if i < args.len() {
        let rest: Vec<&str> = args[i..].iter().map(|s| s.as_str()).collect();
        return Err(medical_backup::BackupError::Setup(format!(
            "unexpected positional arguments after '--': {}",
            rest.join(" ")
        )));
    }
    Ok(Flags {
        values,
        positional: Vec::new(),
    })
}

// ── D2 FamilyTransition coordinator for safe restore ──────────────
// The coordinator flow lives in the library (`restore_flow`) so the
// EXACT production path is testable with synthetic paths and injected
// resolvers/providers. The binary delegates and prints the summary only
// AFTER final verification completes.

async fn cmd_restore(flags: &Flags) -> CmdResult {
    // D5/D6: strict restore-arg grammar — validate BEFORE any secret access,
    // assembly or destination writes (per the brief's Q6 requirement).

    // Legacy --force is now a pre-mutation error explaining the two
    // independent options that replaced it.
    if flags.has("force") {
        // Defense in depth: the parser already refuses --force with the
        // same actionable message (LEGACY_FORCE_MESSAGE).
        return Err(medical_backup::BackupError::Setup(
            LEGACY_FORCE_MESSAGE.to_string(),
        ));
    }

    // --install-live-key: independent of --replace-destination.
    let key_mode = match flags.get("install-live-key") {
        None => snapshot::KeyInstall::Skip,
        Some(v) => match v {
            "if-absent-or-equal" => snapshot::KeyInstall::IfAbsentOrEqual,
            "overwrite" => snapshot::KeyInstall::Overwrite,
            other => {
                return Err(medical_backup::BackupError::Setup(format!(
                    "invalid --install-live-key value {other:?}; \
                     expected 'if-absent-or-equal' or 'overwrite'"
                )));
            }
        },
    };

    // --replace-destination: independent boolean; separates non-empty
    // destination permission from key installation authority.
    let replace_dest = flags.has("replace-destination");

    if replace_dest && key_mode != snapshot::KeyInstall::Skip {
        // Both replacement and live-key install requested — the destination
        // must be verified as a canonical live directory before any
        // destructive work. This check happens at restore_snapshot time;
        // do the assembly first.
        if !flags.has("dest") {
            return Err(medical_backup::BackupError::Setup(
                "--dest is required even with --replace-destination".into(),
            ));
        }
    }

    // Strict pre-side-effect grammar: refuse conflicting sources BEFORE
    // any key lookup, assembly or destination writes (Q6 / D5).
    let has_store = flags.has("store-dir");
    let has_snapshot = flags.has("snapshot-dir");
    if has_store && has_snapshot {
        return Err(medical_backup::BackupError::Setup(
            "conflicting sources: use --snapshot-dir or --store-dir, not both".into(),
        ));
    }
    if !has_store && !has_snapshot {
        return Err(medical_backup::BackupError::Setup(
            "required: --snapshot-dir or --store-dir".into(),
        ));
    }
    let has_escrow = flags.has("escrow-file");
    let has_keyhex = flags.has("key-hex");
    if has_escrow && has_keyhex {
        return Err(medical_backup::BackupError::Setup(
            "conflicting wrapping key sources: use --escrow-file or --key-hex, not both".into(),
        ));
    }

    let wrapping = resolve_wrapping_key(flags)?;
    let mut _staging_guard: Option<TempDirOnDrop> = None;
    let dir = if let Some(store) = flags.get("store-dir") {
        // Assemble (with verification) from a folder store instead of a
        // plain snapshot dir.
        let staging = std::env::temp_dir().join(format!(
            "ferriscribe-restore-{}",
            uuid::Uuid::new_v4().simple()
        ));
        _staging_guard = Some(TempDirOnDrop(staging.clone()));
        std::fs::create_dir_all(&staging)?;
        medical_backup::store::assemble_from_folder(Path::new(store), None, &staging, &wrapping)?
    } else {
        PathBuf::from(flags.req("snapshot-dir")?)
    };
    let dest = flags.req("dest")?;
    // D1/D5/D6: ALL restore paths use the FamilyTransition coordinator
    // (library `restore_flow`) for safe, journaled placement, late-writer
    // detection, conditional rollback, and key commitment (D1–D7). Even
    // Skip+no-replace benefits from staged verification (before
    // placement), parking, and rollback. The coordinator's key step
    // (commit_keys) is skipped when Skip.
    #[cfg(all(unix, feature = "synthetic-native"))]
    let resolver = medical_backup::synthetic_native::live_dir;
    #[cfg(not(all(unix, feature = "synthetic-native")))]
    let resolver = medical_backup::restore_flow::default_live_dir_check;
    let summary = medical_backup::restore_flow::restore_with_transition(
        &dir,
        &wrapping,
        Path::new(&dest),
        key_mode,
        replace_dest,
        &resolver,
    )
    .await?;
    // Success output only AFTER final verification passed.
    println!(
        "restored {} → {} ({} files, db key recovered: {}, remapped {} bindings)",
        summary.snapshot_id,
        dest,
        summary.files_restored,
        summary.db_key_recovered,
        summary.remapped,
    );
    println!(
        "restored tree verified (qualification: {})",
        summary.qualification
    );
    if summary.keystore_skipped {
        println!(
            "notice: machine-bound API keystore (config/keys.json) from this legacy backup was \
             not copied onto this computer; re-enter any provider API keys in Settings if needed."
        );
    }
    if summary.storage_path_reset {
        println!(
            "notice: custom Recording Storage path was reset to FerriScribe's default folder; \
             update Recording Storage in Settings if you want a custom folder again."
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum DrillSource {
    SnapshotDir(PathBuf),
    StoreDir(PathBuf),
    RemoteUrl { url: String, token: String },
}

/// Validate `drill` CLI flags before touching the filesystem (`DrillScratchRoot::prepare`).
/// Rejects empty `--data-dir ""` (which would otherwise resolve to `./.drill-scratch`)
/// and missing/empty source flags up front.
fn parse_drill_args(flags: &Flags) -> Result<(PathBuf, DrillSource), medical_backup::BackupError> {
    let data_dir = match flags.values.get("data-dir") {
        Some(raw) if raw.trim().is_empty() => {
            return Err(medical_backup::BackupError::Escrow(
                "--data-dir must not be empty".into(),
            ));
        }
        Some(raw) => PathBuf::from(raw),
        None => default_data_dir(),
    };

    let source = if let Some(dir) = flags.values.get("snapshot-dir") {
        if dir.trim().is_empty() {
            return Err(medical_backup::BackupError::Escrow(
                "--snapshot-dir must not be empty".into(),
            ));
        }
        DrillSource::SnapshotDir(PathBuf::from(dir))
    } else if let Some(store) = flags.values.get("store-dir") {
        if store.trim().is_empty() {
            return Err(medical_backup::BackupError::Escrow(
                "--store-dir must not be empty".into(),
            ));
        }
        DrillSource::StoreDir(PathBuf::from(store))
    } else if let Some(url) = flags.values.get("url") {
        if url.trim().is_empty() {
            return Err(medical_backup::BackupError::Escrow(
                "--url must not be empty".into(),
            ));
        }
        let token = flags.req_token()?;
        DrillSource::RemoteUrl {
            url: url.to_string(),
            token,
        }
    } else {
        return Err(medical_backup::BackupError::Escrow(
            "drill needs --snapshot-dir, --store-dir, or --url/--token".into(),
        ));
    };

    Ok((data_dir, source))
}

async fn cmd_drill(flags: &Flags) -> CmdResult {
    let (data_dir, source) = parse_drill_args(flags)?;
    let wrapping = resolve_wrapping_key(flags)?;
    let drill_scratch = drill::DrillScratchRoot::prepare(&data_dir)?;

    let mut _staging_guard: Option<TempDirOnDrop> = None;
    let snapshot_dir = match source {
        DrillSource::SnapshotDir(dir) => dir,
        DrillSource::StoreDir(store) => {
            // A damaged committed receipt has no trustworthy ordering, and an
            // unreadable snapshot whose timestamp is >= the newest readable
            // snapshot must fail closed rather than silently certifying an
            // older (or timestamp-tied) recovery point. Pin the exact newest
            // snapshot ID when assembling to avoid any TOCTOU re-scan.
            let preview = medical_backup::restore_flow::inspect_restore_source(&store, &wrapping)?;
            if preview.has_unorderable_skipped {
                return Err(medical_backup::BackupError::Verification(
                    "committed snapshot receipts are damaged; cannot determine the newest backup for drilling"
                        .into(),
                ));
            }
            let newest = preview.snapshots.first().ok_or_else(|| {
                medical_backup::BackupError::Verification(
                    "no completed backups found in store for drilling".into(),
                )
            })?;
            if preview
                .skipped_snapshots
                .iter()
                .any(|s| s.created_at.is_some_and(|t| t >= newest.created_at))
            {
                return Err(medical_backup::BackupError::Verification(
                    "the newest backup snapshot in the store could not be read or decrypted — \
                     restore drill failed"
                        .into(),
                ));
            }
            let staging = drill_scratch.path().join(format!(
                "ferriscribe-drill-store-{}",
                uuid::Uuid::new_v4().simple()
            ));
            _staging_guard = Some(TempDirOnDrop(staging.clone()));
            medical_security::secure_fs::ensure_private_dir(&staging)?;
            medical_backup::store::assemble_from_folder(
                &store,
                Some(&newest.snapshot_id),
                &staging,
                &wrapping,
            )?
        }
        DrillSource::RemoteUrl { url, token } => {
            // Drill the FULL path: pull the latest from the target, then drill.
            let staging = drill_scratch.path().join(format!(
                "ferriscribe-drill-pull-{}",
                uuid::Uuid::new_v4().simple()
            ));
            _staging_guard = Some(TempDirOnDrop(staging.clone()));
            medical_security::secure_fs::ensure_private_dir(&staging)?;
            let local = BackupClient::new(&url, token)
                .pull_snapshot(None, &staging, &wrapping)
                .await?;
            println!(
                "pulled latest from target for drilling: {}",
                local.display()
            );
            local
        }
    };

    let outcome =
        drill::run_drill_with_scratch_root(&snapshot_dir, &wrapping, drill_scratch.path());
    for check in &outcome.checks {
        println!("  ✓ {check}");
    }
    if outcome.passed {
        println!("DRILL PASSED for {}", outcome.snapshot_id);
        Ok(())
    } else {
        for failure in &outcome.failures {
            eprintln!("  ✗ {failure}");
        }
        Err(medical_backup::BackupError::Verification(
            "DRILL FAILED — this backup cannot be restored".into(),
        ))
    }
}

async fn cmd_serve(flags: &Flags) -> CmdResult {
    let root = flags.req("root")?;
    // Fail closed: never default-bind to the world (finding 8).
    let bind = flags
        .get("bind")
        .ok_or_else(|| {
            medical_backup::BackupError::Escrow(
                "--bind is required (use your Tailscale IP, or 127.0.0.1:8741 for local testing)"
                    .into(),
            )
        })?
        .parse::<std::net::SocketAddr>()
        .map_err(|e| medical_backup::BackupError::Escrow(format!("--bind: {e}")))?;
    let cfg = agent::AgentConfig::from_env(PathBuf::from(&root))
        .map_err(medical_backup::BackupError::Escrow)?;
    println!(
        "serving append-only backup agent on {bind} (root: {root}); caps: {} bytes, {} snapshots",
        cfg.max_bytes, cfg.max_snapshots
    );
    agent::serve(cfg, bind).await?;
    Ok(())
}

/// Resolve a directory path passed to `install-schedule` so the launchd plist
/// always carries an absolute path (`launchd` executes jobs with cwd `/`).
/// Existing relative directories are canonicalized; non-existent relative paths
/// and non-directory targets are rejected with an actionable error.
fn resolve_schedule_path(flag: &str, raw: &Path) -> medical_backup::BackupResult<PathBuf> {
    if raw.as_os_str().is_empty() {
        return Err(medical_backup::BackupError::Setup(format!(
            "{flag} must not be empty"
        )));
    }
    if raw.is_absolute() {
        if raw.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        }) {
            let canon = std::fs::canonicalize(raw).map_err(|e| {
                medical_backup::BackupError::Setup(format!(
                    "{flag} '{}' contains '.' or '..' components and could not be canonicalized \
                     (launchd runs with working directory '/'): {e}",
                    raw.display()
                ))
            })?;
            if !canon.is_dir() {
                return Err(medical_backup::BackupError::Setup(format!(
                    "{flag} '{}' is not a directory",
                    raw.display()
                )));
            }
            return Ok(canon);
        }
        return Ok(raw.to_path_buf());
    }
    let canon = std::fs::canonicalize(raw).map_err(|_| {
        medical_backup::BackupError::Setup(format!(
            "{flag} '{}' is a relative path that does not exist (launchd runs scheduled backups \
             with working directory '/'); pass an absolute path",
            raw.display()
        ))
    })?;
    if !canon.is_dir() {
        return Err(medical_backup::BackupError::Setup(format!(
            "{flag} '{}' is not a directory",
            raw.display()
        )));
    }
    Ok(canon)
}

fn build_schedule_config_from_flags(
    flags: &Flags,
) -> medical_backup::BackupResult<schedule::ScheduleConfig> {
    let hour: u32 = flags
        .req("hour")?
        .parse()
        .map_err(|_| medical_backup::BackupError::Escrow("--hour must be 0-23".into()))?;
    if hour > 23 {
        return Err(medical_backup::BackupError::Escrow(
            "--hour must be 0-23".into(),
        ));
    }
    let minute: u32 = flags
        .req("minute")?
        .parse()
        .map_err(|_| medical_backup::BackupError::Escrow("--minute must be 0-59".into()))?;
    if minute > 59 {
        return Err(medical_backup::BackupError::Escrow(
            "--minute must be 0-59".into(),
        ));
    }
    if flags.get("dest").is_some() && flags.get("url").is_some() {
        return Err(medical_backup::BackupError::Setup(
            "choose one destination: --url or --dest, not both".into(),
        ));
    }
    let raw_data_dir = flags
        .get("data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    let data_dir = resolve_schedule_path("--data-dir", &raw_data_dir)?;
    let dest_dir = match flags.get("dest") {
        Some(raw) => Some(resolve_schedule_path("--dest", Path::new(raw))?),
        None => None,
    };
    let explicit_recordings_dir = match flags.get("recordings-dir") {
        Some(raw) => Some(resolve_schedule_path("--recordings-dir", Path::new(raw))?),
        None => None,
    };
    // Require an already-escrowed wrapping key BEFORE installing any schedule
    // so unattended nightly backups can never fail or silently mint an
    // un-escrowed key.
    let _wrapping = require_existing_wrapping_key_cli()?;
    if explicit_recordings_dir.is_none() {
        // Validate at install time that the live source resolves cleanly so a
        // broken install fails loudly, WITHOUT baking the resolved path into
        // the launchd plist (backup-and-push resolves storage_path dynamically
        // from medical.db on each scheduled run).
        resolve_recordings_dir_truthful(&data_dir.join("medical.db"), &data_dir).map_err(|e| {
            medical_backup::BackupError::Setup(format!(
                "cannot resolve the recordings source for the schedule: {e}; \
                 pass --recordings-dir explicitly or install on the machine holding the source"
            ))
        })?;
    }
    Ok(schedule::ScheduleConfig {
        binary_path: std::env::current_exe()?,
        hour,
        minute,
        url: flags.get("url").unwrap_or("").to_string(),
        token: flags
            .get("token")
            .map(|t| t.to_string())
            .or_else(|| std::env::var("FERRISCRIBE_BACKUP_APPEND_TOKEN").ok())
            .unwrap_or_default(),
        dest_dir,
        data_dir: data_dir.clone(),
        snapshots_dir: data_dir.join("backups"),
        recordings_dir: explicit_recordings_dir,
        log_dir: data_dir.join("logs"),
    })
}

fn cmd_install_schedule(flags: &Flags) -> CmdResult {
    let cfg = build_schedule_config_from_flags(flags)?;
    let path = schedule::install(&cfg)?;
    println!(
        "installed launchd agent ({}) → {}",
        schedule::LAUNCHD_LABEL,
        path.display()
    );
    println!(
        "fires daily at {:02}:{:02}; logs in {}",
        cfg.hour,
        cfg.minute,
        cfg.log_dir.display()
    );
    Ok(())
}

fn cmd_uninstall_schedule() -> CmdResult {
    schedule::uninstall()?;
    println!("removed launchd agent ({})", schedule::LAUNCHD_LABEL);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_security::keychain::{
        TestProvider, get_db_key, serial_test_lock, with_test_provider,
    };

    // ── Stage02 B1a: truthful read-only source resolution. All keychain
    // access goes through the synthetic provider under medical-security's
    // cross-crate serialization lock.

    #[test]
    fn resolver_missing_db_is_typed_error_and_creates_nothing() {
        let _guard = serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let db_path = data.join("medical.db");

        let result = with_test_provider(TestProvider::empty(), || {
            let r = resolve_recordings_dir_truthful(&db_path, &data);
            // No key was minted by resolution.
            assert_eq!(
                get_db_key().expect("keychain read"),
                None,
                "the resolver must never mint a keychain entry"
            );
            r
        });

        assert!(
            matches!(result, Err(SourceError::DbMissing(_))),
            "a missing clinical DB must be a typed error, not a default-tree fallback: {result:?}"
        );
        assert!(!data.exists(), "not even the data dir may be created");
    }

    #[test]
    fn resolver_encrypted_db_without_key_never_falls_back_or_mints() {
        let _guard = serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let db_path = data.join("medical.db");
        let key = [0x5Eu8; 32];
        std::fs::create_dir(&data).unwrap();
        drop(medical_db::Database::open(&db_path, Some(key)).expect("encrypted fixture db"));

        // Keychain WITHOUT the key: typed refusal — no fallback to the
        // default tree, no minting, no DB modification.
        let before = std::fs::read(&db_path).unwrap();
        let result = with_test_provider(TestProvider::empty(), || {
            let r = resolve_recordings_dir_truthful(&db_path, &data);
            assert_eq!(
                get_db_key().expect("keychain read"),
                None,
                "the resolver must never mint a keychain entry for an encrypted DB"
            );
            r
        });
        assert!(
            matches!(result, Err(SourceError::KeyUnavailable)),
            "an encrypted DB with no available key must be a typed refusal: {result:?}"
        );
        let after = std::fs::read(&db_path).unwrap();
        assert_eq!(before, after, "the resolver must not modify the DB file");
        assert!(
            !data.join("recordings").exists(),
            "no default source directory may be conjured"
        );
    }

    #[test]
    fn resolver_wrong_key_is_typed_rejection_not_fallback() {
        let _guard = serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let db_path = data.join("medical.db");
        std::fs::create_dir(&data).unwrap();
        drop(
            medical_db::Database::open(&db_path, Some([0x5Eu8; 32])).expect("encrypted fixture db"),
        );
        let result = with_test_provider(TestProvider::fixed_db_key([0x99u8; 32]), || {
            resolve_recordings_dir_truthful(&db_path, &data)
        });
        assert!(
            matches!(result, Err(SourceError::KeyRejected(_))),
            "a wrong key must be a typed rejection, never a default fallback: {result:?}"
        );
    }

    #[test]
    fn resolver_reads_configured_source_readonly() {
        let _guard = serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let db_path = data.join("medical.db");
        let custom = dir.path().join("custom-recordings");
        let key = [0x5Fu8; 32];
        std::fs::create_dir(&data).unwrap();
        {
            let db = medical_db::Database::open(&db_path, Some(key)).expect("fixture db");
            let conn = db.conn().expect("fixture conn");
            let mut cfg =
                medical_db::settings::SettingsRepo::load_config(&conn).expect("load config");
            cfg.storage_path = Some(custom.to_string_lossy().to_string());
            medical_db::settings::SettingsRepo::save_config(&conn, &cfg).expect("save config");
        }

        let before = std::fs::read(&db_path).unwrap();
        let resolved = with_test_provider(TestProvider::fixed_db_key([0x5Fu8; 32]), || {
            resolve_recordings_dir_truthful(&db_path, &data)
        });
        assert_eq!(
            resolved.expect("valid configured source resolves"),
            ResolvedSource::Configured(custom.clone()),
            "configured storage_path must win"
        );
        assert!(
            !custom.exists(),
            "the configured dir must not be created either"
        );
        let after = std::fs::read(&db_path).unwrap();
        assert_eq!(before, after, "read-only resolution must not modify the DB");
    }

    #[test]
    fn resolver_valid_config_without_storage_path_selects_documented_default() {
        let _guard = serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let db_path = data.join("medical.db");
        std::fs::create_dir(&data).unwrap();
        drop(medical_db::Database::open(&db_path, Some([0x61u8; 32])).expect("fixture db"));
        let resolved = with_test_provider(TestProvider::fixed_db_key([0x61u8; 32]), || {
            resolve_recordings_dir_truthful(&db_path, &data)
        });
        // "No configured path on a valid readable config can select
        // documented default" — and DOES here.
        assert_eq!(
            resolved.expect("valid default resolves"),
            ResolvedSource::Default(data.join("recordings"))
        );
    }

    /// Active app owner: the sidecar DEFERS before any key lookup —
    /// zero keychain reads or writes happen on the refusal path.
    #[test]
    fn active_owner_defers_sidecar_with_zero_key_access_then_closed_app_retry_works() {
        let _guard = serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let _app = medical_db::ownership::try_acquire_exclusive(
            &data,
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("app owner lease");

        let outcome = with_test_provider(TestProvider::empty(), || {
            let r = acquire_source_role(&data);
            // Zero key reads/writes: the provider still holds nothing.
            assert_eq!(
                get_db_key().expect("keychain read"),
                None,
                "an active-owner refusal must perform zero keychain access"
            );
            r
        });
        let err = outcome.expect_err("sidecar must defer under an active app owner");
        assert!(
            err.to_string().contains("the backup sidecar defers"),
            "the refusal must be the typed deferral: {err}"
        );

        // The app closes: the next attempt acquires the reader role.
        drop(_app);
        let _reader = acquire_source_role(&data).expect("closed-app retry acquires source role");
    }

    /// G1 evidence standard (Stage03 brief / R1 CR-1): zero secret
    /// accesses on the deferral path must be proven with a COUNTING
    /// SENTINEL — a `None` key value from an EMPTY provider is not
    /// evidence (any number of reads against an empty keychain still
    /// yields `None`). This wrapper delegates to a NON-empty provider
    /// (a real key IS available, so a read would observably return it)
    /// and counts every provider read/write/delete.
    struct CountingSentinelProvider {
        inner: TestProvider,
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        deletes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl medical_security::keychain::SecretProvider for CountingSentinelProvider {
        fn get_secret(
            &self,
            account: &str,
        ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get_secret(account)
        }

        fn set_secret(
            &self,
            account: &str,
            key: [u8; 32],
        ) -> medical_security::keychain::KeychainResult<()> {
            self.writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.set_secret(account, key)
        }

        fn delete_secret(&self, account: &str) -> medical_security::keychain::KeychainResult<()> {
            self.deletes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.delete_secret(account)
        }
    }

    // G1 (R1 CR-1): the active-owner deferral path performs ZERO
    // provider reads, writes and deletes — proven by counters around a
    // non-empty provider, with a wiring control showing a genuine read
    // IS counted.
    #[test]
    fn active_owner_deferral_makes_zero_provider_accesses_proven_by_counting_sentinel() {
        let _guard = serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let _app = medical_db::ownership::try_acquire_exclusive(
            &data,
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("app owner lease");

        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let deletes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = CountingSentinelProvider {
            // NON-empty: the DB key exists, so any access on the
            // deferral path would be counted AND would return a value.
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: reads.clone(),
            writes: writes.clone(),
            deletes: deletes.clone(),
        };

        let err = with_test_provider(provider, || acquire_source_role(&data))
            .expect_err("sidecar must defer under an active app owner");
        assert!(
            err.to_string().contains("the backup sidecar defers"),
            "the refusal must be the typed deferral: {err}"
        );
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "deferral path performed ZERO provider reads"
        );
        assert_eq!(
            writes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "deferral path performed ZERO provider writes"
        );
        assert_eq!(
            deletes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "deferral path performed ZERO provider deletes"
        );

        // Wiring control: the sentinel counts a GENUINE read — a real
        // key lookup increments the counter and returns the key, so the
        // zeros above mean "no access", not "counter not wired".
        let ctl_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ctl = CountingSentinelProvider {
            inner: TestProvider::fixed_db_key([0x77u8; 32]),
            reads: ctl_reads.clone(),
            writes: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            deletes: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let got = with_test_provider(ctl, || get_db_key().expect("keychain read"));
        assert_eq!(got, Some([0x77u8; 32]));
        assert_eq!(
            ctl_reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "control: a genuine read is counted by the sentinel"
        );
    }

    // ── D5/D6 strict restore grammar tests ──────────────────────────

    #[test]
    fn strict_grammar_unknown_flag_is_rejected() {
        let err =
            parse_restore_flags(&["--snapshot-dir".into(), "/tmp/x".into(), "--unknown".into()])
                .expect_err("unknown flag must be rejected");
        assert!(err.to_string().contains("unknown flag '--unknown'"));
    }

    #[test]
    fn strict_grammar_duplicate_flag_is_rejected() {
        let err = parse_restore_flags(&[
            "--snapshot-dir".into(),
            "/tmp/x".into(),
            "--snapshot-dir".into(),
            "/tmp/y".into(),
        ])
        .expect_err("duplicate flag must be rejected");
        assert!(err.to_string().contains("duplicate flag '--snapshot-dir'"));
    }

    #[test]
    fn strict_grammar_missing_value_is_rejected() {
        let err = parse_restore_flags(&["--snapshot-dir".into()])
            .expect_err("missing value must be rejected");
        assert!(err.to_string().contains("requires a value argument"));
    }

    #[test]
    fn strict_grammar_value_on_boolean_flag_is_rejected() {
        let err = parse_restore_flags(&["--replace-destination".into(), "yes".into()])
            .expect_err("value on boolean flag must be rejected");
        assert!(err.to_string().contains("does not take a value"));
    }

    #[test]
    fn strict_grammar_equals_form_is_rejected() {
        let err = parse_restore_flags(&["--dest=/tmp/out".into()])
            .expect_err("equals form must be rejected");
        assert!(err.to_string().contains("invalid flag format"));
    }

    #[test]
    fn strict_grammar_positional_arg_is_rejected() {
        let err = parse_restore_flags(&["--snapshot-dir".into(), "/tmp/x".into(), "extra".into()])
            .expect_err("positional arg must be rejected");
        assert!(err.to_string().contains("unexpected positional argument"));
    }

    #[test]
    fn strict_grammar_valid_flags_parse_ok() {
        let flags = parse_restore_flags(&[
            "--snapshot-dir".into(),
            "/tmp/x".into(),
            "--dest".into(),
            "/tmp/y".into(),
            "--replace-destination".into(),
            "--install-live-key".into(),
            "if-absent-or-equal".into(),
        ])
        .expect("valid flags must parse");
        assert_eq!(flags.get("snapshot-dir"), Some("/tmp/x"));
        assert_eq!(flags.get("dest"), Some("/tmp/y"));
        assert!(flags.has("replace-destination"));
        assert_eq!(flags.get("install-live-key"), Some("if-absent-or-equal"));
    }

    #[test]
    fn strict_grammar_minimal_valid_restore() {
        let flags = parse_restore_flags(&[
            "--snapshot-dir".into(),
            "/tmp/x".into(),
            "--dest".into(),
            "/tmp/y".into(),
        ])
        .expect("minimal valid flags must parse");
        assert_eq!(flags.get("snapshot-dir"), Some("/tmp/x"));
        assert_eq!(flags.get("dest"), Some("/tmp/y"));
    }

    /// Q6/D5: legacy `--force` is refused with the ACTIONABLE pre-mutation
    /// error naming BOTH independent replacements, before any key lookup,
    /// assembly, or destination write. Corrected forms parse (see
    /// strict_grammar_valid_flags_parse_ok) and restore end-to-end (q5/q7/q10).
    #[test]
    fn q6_legacy_force_is_actionable_pre_mutation_error() {
        let err = parse_restore_flags(&[
            "--snapshot-dir".into(),
            "/tmp/x".into(),
            "--dest".into(),
            "/tmp/y".into(),
            "--force".into(),
        ])
        .expect_err("legacy --force must be refused before any lookup/assembly/write");
        let msg = err.to_string();
        assert!(
            msg.contains("--force has been replaced"),
            "actionable replacement message: {msg}"
        );
        assert!(
            msg.contains("--replace-destination"),
            "names the destination option: {msg}"
        );
        assert!(
            msg.contains("--install-live-key"),
            "names the live-key option: {msg}"
        );
    }

    // ── P2 CLI hardening tests ─────────────────────────────────────────

    #[test]
    fn flags_parse_for_command_supports_equals_form_and_rejects_unknown_flags() {
        let f = Flags::parse_for_command(
            "backup-and-push",
            &[
                "--data-dir=/tmp/data".into(),
                "--dest".into(),
                "/tmp/backup".into(),
                "--keep-local=7".into(),
            ],
        )
        .expect("--flag=value and --flag value must both parse");
        assert_eq!(f.get("data-dir"), Some("/tmp/data"));
        assert_eq!(f.get("dest"), Some("/tmp/backup"));
        assert_eq!(f.get("keep-local"), Some("7"));

        // Escrow allows one positional subcommand plus --file=VALUE.
        let esc =
            Flags::parse_for_command("escrow", &["verify".into(), "--file=/tmp/s.txt".into()])
                .expect("escrow verify --file=... parses");
        assert_eq!(esc.positional, vec!["verify"]);
        assert_eq!(esc.get("file"), Some("/tmp/s.txt"));

        // Unknown flags are rejected cleanly.
        let err = Flags::parse_for_command(
            "backup-and-push",
            &[
                "--dest".into(),
                "/tmp/b".into(),
                "--typo".into(),
                "x".into(),
            ],
        )
        .expect_err("unknown flag must be rejected");
        assert!(err.to_string().contains("unknown flag '--typo'"), "{err}");

        // Unknown equals-form flag is rejected cleanly.
        let err = Flags::parse_for_command("drill", &["--bogus=1".into()])
            .expect_err("unknown --flag=value must be rejected");
        assert!(err.to_string().contains("unknown flag '--bogus'"), "{err}");

        // Empty value in --flag= is rejected.
        let err = Flags::parse_for_command("backup", &["--out=".into()])
            .expect_err("empty --flag= must be rejected");
        assert!(err.to_string().contains("non-empty value"), "{err}");

        // Unexpected positional on non-escrow command is rejected.
        let err = Flags::parse_for_command("verify", &["extra".into()])
            .expect_err("unexpected positional must be rejected");
        assert!(err.to_string().contains("unexpected positional"), "{err}");
    }

    #[test]
    fn backup_and_push_outcome_fails_when_status_write_failed() {
        let verified_with_status_err = medical_backup::job::JobOutcome {
            status: medical_backup::status::BackupRunStatus {
                last_run_at: chrono::Utc::now(),
                snapshot_id: Some("snap-20260909T123456Z-a1b2c3".into()),
                drill_passed: true,
                pushed_to: None,
                failure: None,
                destination_missing: false,
                coverage: None,
                coverage_qualification: None,
                verified_recovery_point: None,
                last_attempt_outcome: Some("verified".into()),
                remote_candidate: None,
            },
            events: Vec::new(),
            skipped: false,
            status_write_failed: Some("disk full".into()),
        };
        let err = finish_backup_and_push_outcome(&verified_with_status_err)
            .expect_err("status_write_failed must produce non-zero CLI failure");
        assert!(
            err.to_string().contains("status persistence failed")
                && err.to_string().contains("disk full"),
            "unexpected error: {err}"
        );

        let clean_verified = medical_backup::job::JobOutcome {
            status_write_failed: None,
            ..verified_with_status_err
        };
        finish_backup_and_push_outcome(&clean_verified).expect("clean verified exits 0");
    }

    #[test]
    fn temp_dir_on_drop_removes_staging_dir_on_scope_exit() {
        let base = tempfile::tempdir().unwrap();
        let staging = base.path().join("drill-pull-staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("dummy"), b"data").unwrap();
        {
            let _guard = TempDirOnDrop(staging.clone());
            assert!(staging.exists());
        }
        assert!(
            !staging.exists(),
            "TempDirOnDrop must remove the drill staging directory on exit"
        );
    }

    fn split_shell_tokens(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_quotes = false;
        for ch in line.chars() {
            match ch {
                '"' => in_quotes = !in_quotes,
                c if c.is_ascii_whitespace() && !in_quotes => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                c => cur.push(c),
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    #[test]
    fn recovery_sheet_cli_examples_parse_under_strict_cli_parsers() {
        let key = [0x5Au8; 32];
        let sheet = escrow::render_recovery_sheet(&key);
        let mut checked = 0usize;
        for raw_line in sheet.lines() {
            let trimmed = raw_line.trim();
            let cmd_line = if let Some(rest) = trimmed.strip_prefix("To verify:") {
                rest.trim()
            } else if trimmed.contains("ferriscribe-backup")
                && (trimmed.starts_with('/')
                    || trimmed.starts_with('&')
                    || trimmed.starts_with("ferriscribe-backup "))
            {
                trimmed
            } else {
                continue;
            };

            let mut tokens = split_shell_tokens(cmd_line);
            if tokens.first().map(String::as_str) == Some("&") {
                tokens.remove(0);
            }
            assert!(
                tokens.len() >= 2 && tokens[0].contains("ferriscribe-backup"),
                "unexpected CLI example line: {cmd_line}"
            );
            let subcmd = tokens[1].as_str();
            let rest = &tokens[2..];
            if subcmd == "restore" {
                parse_restore_flags(rest).unwrap_or_else(|e| {
                    panic!("restore example failed strict parser: {cmd_line} -> {e}")
                });
            } else {
                Flags::parse_for_command(subcmd, rest).unwrap_or_else(|e| {
                    panic!("{subcmd} example failed strict parser: {cmd_line} -> {e}")
                });
            }
            checked += 1;
        }
        assert!(
            checked >= 6,
            "expected at least 6 CLI commands in recovery sheet (verify + macOS/Windows/Linux examples), checked {checked}"
        );
    }

    #[test]
    fn resolve_wrapping_key_supports_spaced_key_hex_and_check_code() {
        let key = [0x42u8; 32];
        let hex_full = hex::encode(key);
        let canary = hex::encode(keys::escrow_canary_tag(&key));
        let spaced = format!("{} {}", &hex_full[..32], &hex_full[32..]);

        let flags = parse_restore_flags(&[
            "--store-dir".into(),
            "/tmp/store".into(),
            "--dest".into(),
            "/tmp/dest".into(),
            "--key-hex".into(),
            spaced.clone(),
            "--check-code".into(),
            canary[..16].to_string(),
        ])
        .expect("restore flags with --check-code parse");
        assert_eq!(resolve_wrapping_key(&flags).unwrap(), key);

        let bad_flags = parse_restore_flags(&[
            "--store-dir".into(),
            "/tmp/store".into(),
            "--dest".into(),
            "/tmp/dest".into(),
            "--key-hex".into(),
            spaced,
            "--check-code".into(),
            "0000000000000000".into(),
        ])
        .expect("flags parse");
        assert!(resolve_wrapping_key(&bad_flags).is_err());
    }

    #[test]
    fn drill_subcommand_accepts_data_dir_flag() {
        let flags = Flags::parse_for_command(
            "drill",
            &[
                "--snapshot-dir".into(),
                "/tmp/snap".into(),
                "--data-dir".into(),
                "/tmp/private-data".into(),
                "--key-hex".into(),
                "aa".repeat(32),
            ],
        )
        .expect("drill command must accept --data-dir");
        assert_eq!(flags.get("data-dir"), Some("/tmp/private-data"));
        let (data_dir, source) = parse_drill_args(&flags).expect("valid drill args");
        assert_eq!(data_dir, PathBuf::from("/tmp/private-data"));
        assert_eq!(source, DrillSource::SnapshotDir(PathBuf::from("/tmp/snap")));
    }

    #[tokio::test]
    async fn cmd_drill_validates_flags_and_rejects_empty_data_dir_before_preparing_scratch() {
        // 1a. Empty `--data-dir ""` is rejected at CLI flag-parse time.
        let empty_parse = Flags::parse_for_command(
            "drill",
            &[
                "--snapshot-dir".into(),
                "/tmp/snap".into(),
                "--data-dir".into(),
                "".into(),
                "--key-hex".into(),
                "aa".repeat(32),
            ],
        );
        assert!(
            empty_parse.is_err(),
            "empty --data-dir must be rejected by CLI parser"
        );

        // 1b. Whitespace-only `--data-dir "   "` is rejected by `cmd_drill`
        //     before touching the filesystem.
        let ws_flags = Flags::parse_for_command(
            "drill",
            &[
                "--snapshot-dir".into(),
                "/tmp/snap".into(),
                "--data-dir".into(),
                "   ".into(),
                "--key-hex".into(),
                "aa".repeat(32),
            ],
        )
        .expect("whitespace flags parse");
        let err = cmd_drill(&ws_flags)
            .await
            .expect_err("whitespace --data-dir must be rejected");
        assert!(
            err.to_string().contains("--data-dir"),
            "expected --data-dir error, got: {err}"
        );

        // 1c. Direct empty `--data-dir ""` in `Flags` is also rejected by `parse_drill_args`.
        let mut raw_empty = Flags {
            values: std::collections::HashMap::new(),
            positional: Vec::new(),
        };
        raw_empty.values.insert("data-dir".into(), String::new());
        raw_empty
            .values
            .insert("snapshot-dir".into(), "/tmp/snap".into());
        let err = parse_drill_args(&raw_empty)
            .expect_err("empty --data-dir must be rejected by parse_drill_args");
        assert!(
            err.to_string().contains("--data-dir"),
            "expected --data-dir error, got: {err}"
        );

        // 2. Missing source flag must fail BEFORE creating <data-dir>/.drill-scratch.
        let data = tempfile::tempdir().unwrap();
        let missing_src = Flags::parse_for_command(
            "drill",
            &[
                "--data-dir".into(),
                data.path().display().to_string(),
                "--key-hex".into(),
                "aa".repeat(32),
            ],
        )
        .expect("flags parse");
        assert!(cmd_drill(&missing_src).await.is_err());
        assert!(
            !data.path().join(drill::DRILL_SCRATCH_DIR_NAME).exists(),
            "invalid drill flags must not create .drill-scratch"
        );

        // 3. --url without --token must fail BEFORE creating <data-dir>/.drill-scratch.
        let missing_token = Flags::parse_for_command(
            "drill",
            &[
                "--url".into(),
                "http://127.0.0.1:8741".into(),
                "--data-dir".into(),
                data.path().display().to_string(),
                "--key-hex".into(),
                "aa".repeat(32),
            ],
        )
        .expect("flags parse");
        assert!(cmd_drill(&missing_token).await.is_err());
        assert!(
            !data.path().join(drill::DRILL_SCRATCH_DIR_NAME).exists(),
            "--url without --token must not create .drill-scratch"
        );
    }

    #[test]
    fn cli_drill_refuses_damaged_committed_receipt_instead_of_passing_an_older_backup() {
        let _guard = serial_test_lock();
        let src = tempfile::tempdir().unwrap();
        let snapshots = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let db_key = [0x91; 32];
        let wrapping = [0x92; 32];
        let db_path = src.path().join("medical.db");
        let recordings_dir = src.path().join("recordings");
        std::fs::create_dir(&recordings_dir).unwrap();
        drop(medical_db::Database::open(&db_path, Some(db_key)).unwrap());
        let lease = medical_db::ownership::try_acquire_exclusive(
            src.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .unwrap();
        let opts = BuildOptions {
            db_path,
            recordings_dir,
            keystore_path: None,
            dest_dir: snapshots.path().to_path_buf(),
            db_key,
            wrapping_key: wrapping,
            staging: StagingMode::PrivateCopy,
            scope: medical_backup::coverage::BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        };
        let mut newest = String::new();
        for _ in 0..2 {
            let receipt = snapshot::build_snapshot(&opts, &lease).unwrap();
            medical_backup::store::push_to_folder(
                &snapshots.path().join(&receipt.snapshot_id),
                store.path(),
                None,
                &wrapping,
            )
            .unwrap();
            newest = receipt.snapshot_id;
        }
        let args = vec![
            "drill".into(),
            "--store-dir".into(),
            store.path().display().to_string(),
            "--data-dir".into(),
            scratch.path().display().to_string(),
            "--key-hex".into(),
            hex::encode(wrapping),
        ];
        assert_eq!(run_cli(&args), ExitCode::SUCCESS);
        std::fs::remove_file(store.path().join(newest).join(snapshot::RECEIPT_FILE)).unwrap();
        assert_eq!(
            run_cli(&args),
            ExitCode::FAILURE,
            "a damaged committed receipt must not produce DRILL PASSED for an older backup"
        );
    }

    #[test]
    fn scheduled_backup_uses_selected_data_dir_and_updated_storage_path() {
        let _guard = serial_test_lock();
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        let storage_a = base.path().join("storage-a");
        let storage_b = base.path().join("storage-b");
        let dest_dir = base.path().join("dest");
        let out_dir = base.path().join("out");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&storage_a).unwrap();
        std::fs::create_dir_all(&storage_b).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();

        let db_key = [0xE1u8; 32];
        let wrapping = [0xE2u8; 32];
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        let db_path = data_dir.join("medical.db");

        // Initially point storage_path to storage_a, then move to storage_b with a recording.
        let rec_audio_b = storage_b.join("visit-b.enc");
        let audio_bytes =
            medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF moved audio")
                .unwrap();
        std::fs::write(&rec_audio_b, &audio_bytes).unwrap();
        {
            let db = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = db.conn().unwrap();
            let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn).unwrap();
            cfg.storage_path = Some(storage_a.to_string_lossy().into_owned());
            medical_db::settings::SettingsRepo::save_config(&conn, &cfg).unwrap();

            // Simulate user changing storage_path to storage_b later.
            cfg.storage_path = Some(storage_b.to_string_lossy().into_owned());
            medical_db::settings::SettingsRepo::save_config(&conn, &cfg).unwrap();

            let rec =
                medical_core::types::recording::Recording::new("visit-b.enc", rec_audio_b.clone());
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
            let res = medical_db::audio_artifacts::AudioArtifactsRepo::reserve(
                &conn,
                &rec.id,
                medical_db::audio_artifacts::AudioObligation::Required,
                medical_db::audio_artifacts::AudioPlacement::RequiredHere,
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            let binding_gen = medical_db::audio_artifacts::AudioArtifactsRepo::publish_binding(
                &conn,
                &rec.id,
                &rec_audio_b,
                Some(audio_bytes.len() as u64),
                &res.generation,
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            medical_db::audio_artifacts::AudioArtifactsRepo::finalize(
                &conn,
                &rec.id,
                &binding_gen,
                &medical_db::audio_artifacts::VerifiedAeadEvidence::from_fully_authenticated_ciphertext(
                    &audio_bytes,
                ),
                medical_db::audio_artifacts::EvidenceCategory::LocalCapture,
            )
            .unwrap();
        }

        let provider = TestProvider::with_secrets(std::collections::HashMap::from([
            (
                medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT.to_string(),
                db_key,
            ),
            (
                medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT.to_string(),
                wrapping,
            ),
        ]));
        let scheduled_args = schedule::schedule_args(&schedule::ScheduleConfig {
            binary_path: base.path().join("ferriscribe-backup"),
            snapshots_dir: out_dir,
            dest_dir: Some(dest_dir.clone()),
            data_dir,
            url: String::new(),
            token: String::new(),
            recordings_dir: None,
            hour: 2,
            minute: 30,
            log_dir: base.path().join("logs"),
        });
        let flags = Flags::parse_for_command("backup-and-push", &scheduled_args[2..])
            .expect("generated schedule flags parse");

        // No --recordings-dir flag: cmd_backup_and_push must dynamically resolve storage_b.
        with_test_provider(provider, || rt.block_on(cmd_backup_and_push(&flags)))
            .expect("backup-and-push dynamically captures updated storage_path");

        let preview =
            medical_backup::restore_flow::inspect_restore_source(&dest_dir, &wrapping).unwrap();
        assert_eq!(preview.snapshots.len(), 1);
        assert_eq!(preview.snapshots[0].recording_count, 1);
        assert_eq!(preview.snapshots[0].audio_file_count, 1);
    }

    #[test]
    fn cli_backup_and_schedule_refuse_without_existing_wrapping_key_and_mint_zero_entries() {
        let _guard = serial_test_lock();
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        let rec_dir = data_dir.join("recordings");
        let out_dir = base.path().join("out");
        let dest_dir = base.path().join("dest");
        for d in [&data_dir, &rec_dir, &out_dir, &dest_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let db_key = [0xF1u8; 32];
        drop(medical_db::Database::open(&data_dir.join("medical.db"), Some(db_key)).unwrap());

        with_test_provider(TestProvider::fixed_db_key(db_key), || {
            // 1. cmd_backup refuses without wrapping key.
            let backup_flags = Flags::parse_for_command(
                "backup",
                &[
                    "--data-dir".into(),
                    data_dir.display().to_string(),
                    "--out".into(),
                    out_dir.display().to_string(),
                ],
            )
            .unwrap();
            let err_backup = rt
                .block_on(cmd_backup(&backup_flags))
                .expect_err("cmd_backup must refuse when no wrapping key exists");
            assert!(
                err_backup.to_string().contains("escrow init"),
                "{err_backup}"
            );

            // 2. cmd_backup_and_push refuses without wrapping key.
            let push_flags = Flags::parse_for_command(
                "backup-and-push",
                &[
                    "--data-dir".into(),
                    data_dir.display().to_string(),
                    "--out".into(),
                    out_dir.display().to_string(),
                    "--dest".into(),
                    dest_dir.display().to_string(),
                ],
            )
            .unwrap();
            let err_push = rt
                .block_on(cmd_backup_and_push(&push_flags))
                .expect_err("cmd_backup_and_push must refuse when no wrapping key exists");
            assert!(err_push.to_string().contains("escrow init"), "{err_push}");

            // 3. cmd_install_schedule refuses without wrapping key.
            let sched_flags = Flags::parse_for_command(
                "install-schedule",
                &[
                    "--hour".into(),
                    "3".into(),
                    "--minute".into(),
                    "0".into(),
                    "--data-dir".into(),
                    data_dir.display().to_string(),
                    "--dest".into(),
                    dest_dir.display().to_string(),
                ],
            )
            .unwrap();
            let err_sched = cmd_install_schedule(&sched_flags)
                .expect_err("cmd_install_schedule must refuse when no wrapping key exists");
            assert!(err_sched.to_string().contains("escrow init"), "{err_sched}");

            // Keychain MUST still have ZERO backup wrapping key.
            assert_eq!(
                medical_security::keychain::get_secret(
                    medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT
                )
                .unwrap(),
                None,
                "refused CLI backup/schedule commands must mint zero wrapping keys"
            );

            // 4. cmd_escrow init into a non-existent dir fails and leaves keychain empty.
            let missing_escrow_dir = base.path().join("no-such-dir");
            let bad_escrow_flags = Flags::parse_for_command(
                "escrow",
                &[
                    "init".into(),
                    "--out-dir".into(),
                    missing_escrow_dir.display().to_string(),
                ],
            )
            .unwrap();
            assert!(cmd_escrow(&bad_escrow_flags).is_err());
            assert_eq!(
                medical_security::keychain::get_secret(
                    medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT
                )
                .unwrap(),
                None,
                "failed cmd_escrow init must leave keychain empty"
            );

            // 5. cmd_escrow init into a valid dir writes both artifacts AND commits key.
            let escrow_dir = base.path().join("escrow-ok");
            std::fs::create_dir_all(&escrow_dir).unwrap();
            let ok_escrow_flags = Flags::parse_for_command(
                "escrow",
                &[
                    "init".into(),
                    "--out-dir".into(),
                    escrow_dir.display().to_string(),
                ],
            )
            .unwrap();
            cmd_escrow(&ok_escrow_flags).expect("cmd_escrow init succeeds");
            let committed = medical_security::keychain::get_secret(
                medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT,
            )
            .unwrap()
            .expect("key committed after artifacts written");
            assert_eq!(
                escrow::read_key_from_sheet(&escrow_dir.join(escrow::SHEET_FILENAME)).unwrap(),
                committed
            );
            assert_eq!(
                escrow::read_key_from_usb(&escrow_dir.join(escrow::USB_FILENAME)).unwrap(),
                committed
            );
        });
    }

    #[test]
    fn cli_drill_store_dir_fails_closed_on_timestamp_tie_and_corrupt_newest_manifest() {
        let _guard = serial_test_lock();
        let src = tempfile::tempdir().unwrap();
        let snapshots = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let db_key = [0x93; 32];
        let wrapping = [0x94; 32];
        let db_path = src.path().join("medical.db");
        let recordings_dir = src.path().join("recordings");
        std::fs::create_dir(&recordings_dir).unwrap();
        drop(medical_db::Database::open(&db_path, Some(db_key)).unwrap());
        let lease = medical_db::ownership::try_acquire_exclusive(
            src.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .unwrap();
        let opts = BuildOptions {
            db_path,
            recordings_dir,
            keystore_path: None,
            dest_dir: snapshots.path().to_path_buf(),
            db_key,
            wrapping_key: wrapping,
            staging: StagingMode::PrivateCopy,
            scope: medical_backup::coverage::BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        };

        let make_writable = |p: &Path| {
            let mut perms = std::fs::metadata(p).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(p, perms).unwrap();
        };

        let older_receipt = snapshot::build_snapshot(&opts, &lease).unwrap();
        medical_backup::store::push_to_folder(
            &snapshots.path().join(&older_receipt.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let newer_receipt = snapshot::build_snapshot(&opts, &lease).unwrap();
        medical_backup::store::push_to_folder(
            &snapshots.path().join(&newer_receipt.snapshot_id),
            store.path(),
            None,
            &wrapping,
        )
        .unwrap();

        let args = vec![
            "drill".into(),
            "--store-dir".into(),
            store.path().display().to_string(),
            "--data-dir".into(),
            scratch.path().display().to_string(),
            "--key-hex".into(),
            hex::encode(wrapping),
        ];
        assert_eq!(run_cli(&args), ExitCode::SUCCESS);

        let older_manifest = store
            .path()
            .join(&older_receipt.snapshot_id)
            .join(snapshot::MANIFEST_FILE);
        let newer_manifest = store
            .path()
            .join(&newer_receipt.snapshot_id)
            .join(snapshot::MANIFEST_FILE);
        let saved_older_manifest = std::fs::read(&older_manifest).unwrap();
        let saved_newer_manifest = std::fs::read(&newer_manifest).unwrap();

        // 1. Corrupt strictly newer manifest -> MUST fail closed (never drill older).
        make_writable(&newer_manifest);
        std::fs::write(&newer_manifest, b"corrupt-newer-manifest").unwrap();
        assert_eq!(
            run_cli(&args),
            ExitCode::FAILURE,
            "corrupt newest manifest must fail closed instead of drilling older snapshot"
        );
        std::fs::write(&newer_manifest, &saved_newer_manifest).unwrap();

        // 2. Corrupt strictly older manifest -> MUST pass on healthy newest snapshot.
        make_writable(&older_manifest);
        std::fs::write(&older_manifest, b"corrupt-older-manifest").unwrap();
        assert_eq!(
            run_cli(&args),
            ExitCode::SUCCESS,
            "corrupt older manifest must not block drilling healthy newest snapshot"
        );
        std::fs::write(&older_manifest, &saved_older_manifest).unwrap();

        // 3. Equal created_at timestamps: corrupting EITHER snapshot's manifest
        //    must fail closed regardless of read_dir order.
        let older_receipt_path = store
            .path()
            .join(&older_receipt.snapshot_id)
            .join(snapshot::RECEIPT_FILE);
        let mut tied_older = older_receipt.clone();
        tied_older.created_at = newer_receipt.created_at;
        make_writable(&older_receipt_path);
        std::fs::write(
            &older_receipt_path,
            serde_json::to_vec_pretty(&tied_older).unwrap(),
        )
        .unwrap();

        std::fs::write(&older_manifest, b"corrupt-tied-a").unwrap();
        assert_eq!(
            run_cli(&args),
            ExitCode::FAILURE,
            "timestamp-tied corrupt snapshot A must fail closed"
        );
        std::fs::write(&older_manifest, &saved_older_manifest).unwrap();

        std::fs::write(&newer_manifest, b"corrupt-tied-b").unwrap();
        assert_eq!(
            run_cli(&args),
            ExitCode::FAILURE,
            "timestamp-tied corrupt snapshot B must fail closed"
        );
    }

    #[test]
    fn cli_install_schedule_resolves_existing_relative_dirs_and_rejects_missing_relative_paths() {
        let _guard = serial_test_lock();
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_key = [0xA1u8; 32];
        let wrapping = [0xA2u8; 32];
        drop(medical_db::Database::open(&data_dir.join("medical.db"), Some(db_key)).unwrap());

        let provider = TestProvider::with_secrets(std::collections::HashMap::from([
            (
                medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT.to_string(),
                db_key,
            ),
            (
                medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT.to_string(),
                wrapping,
            ),
        ]));

        with_test_provider(provider, || {
            // 1. Non-existent relative paths for --dest, --data-dir, and --recordings-dir
            //    are all rejected with an actionable error.
            for (flag, val) in [
                ("--dest", "relative-missing-dest-dir"),
                ("--data-dir", "relative-missing-data-dir"),
                ("--recordings-dir", "relative-missing-rec-dir"),
            ] {
                let mut cli_args =
                    vec!["--hour".into(), "2".into(), "--minute".into(), "30".into()];
                if flag != "--data-dir" {
                    cli_args.push("--data-dir".into());
                    cli_args.push(data_dir.display().to_string());
                }
                cli_args.push(flag.into());
                cli_args.push(val.into());
                let flags = Flags::parse_for_command("install-schedule", &cli_args).unwrap();
                let err = build_schedule_config_from_flags(&flags)
                    .err()
                    .expect("non-existent relative path must be rejected");
                assert!(
                    err.to_string().contains("absolute path"),
                    "expected absolute-path guidance for {flag}, got: {err}"
                );
            }

            // 2. Relative path that resolves to a non-directory file is rejected.
            let cargo_toml = Path::new("Cargo.toml");
            if cargo_toml.is_file() {
                let err = resolve_schedule_path("--dest", cargo_toml)
                    .expect_err("regular file must be rejected");
                assert!(err.to_string().contains("not a directory"), "{err}");
            }

            // 3. Existing relative directory (".") canonicalizes to an absolute path.
            let rel_flags = Flags::parse_for_command(
                "install-schedule",
                &[
                    "--hour".into(),
                    "2".into(),
                    "--minute".into(),
                    "15".into(),
                    "--data-dir".into(),
                    data_dir.display().to_string(),
                    "--dest".into(),
                    ".".into(),
                ],
            )
            .unwrap();
            let cfg = build_schedule_config_from_flags(&rel_flags)
                .expect("existing relative --dest canonicalizes cleanly");
            let dest = cfg.dest_dir.as_ref().expect("dest_dir populated");
            assert!(dest.is_absolute(), "dest_dir must be absolute: {dest:?}");
            assert_eq!(dest, &std::fs::canonicalize(".").unwrap());
            assert!(cfg.data_dir.is_absolute());

            // 4. Clean absolute path for an unmounted /Volumes target is preserved
            //    verbatim and renders StartOnMount cleanly.
            let vol_flags = Flags::parse_for_command(
                "install-schedule",
                &[
                    "--hour".into(),
                    "3".into(),
                    "--minute".into(),
                    "45".into(),
                    "--data-dir".into(),
                    data_dir.display().to_string(),
                    "--dest".into(),
                    "/Volumes/UnmountedClinicUSB".into(),
                ],
            )
            .unwrap();
            let vol_cfg = build_schedule_config_from_flags(&vol_flags)
                .expect("absolute /Volumes path accepted even when unmounted");
            assert_eq!(
                vol_cfg.dest_dir.as_deref(),
                Some(Path::new("/Volumes/UnmountedClinicUSB"))
            );
            let plist = schedule::render_plist(&vol_cfg);
            assert!(plist.contains("<key>StartOnMount</key>"));
            assert!(plist.contains("/Volumes/UnmountedClinicUSB"));
        });
    }
}
