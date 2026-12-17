//! Stage19 sidecar admission and mock credentials. Absent from default builds.
//! The actual CLI/parser/restore coordinator remain the execution path.
use medical_security::keychain::{KeychainError, KeychainResult, SecretProvider};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

const STAGE: &str = "/Users/cortexuvula/.hermes/ops/ferriscribe-db-safety-20261105/stage19";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    path: PathBuf,
    sha256: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    schema_version: u32,
    kind: String,
    run_id: uuid::Uuid,
    identifier: String,
    owned_root: PathBuf,
    binary: Pin,
    config: Pin,
    policy: Pin,
    assets: Vec<Pin>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema_version: u32,
    run_id: uuid::Uuid,
    case_id: String,
    secret_mode: String,
    api_port: u16,
    socket: PathBuf,
    driver: PathBuf,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretState {
    values: BTreeMap<String, [u8; 32]>,
    fault_fired: bool,
}
pub struct Runtime {
    root: PathBuf,
    case_id: String,
    state: Mutex<SecretState>,
    gets: AtomicUsize,
    sets: AtomicUsize,
    deletes: AtomicUsize,
}
static RUNTIME: OnceLock<Arc<Runtime>> = OnceLock::new();
fn refuse() -> String {
    "STAGE19_SIDECAR_ADMISSION_REFUSED".into()
}
fn hash(body: &[u8]) -> String {
    hex::encode(Sha256::digest(body))
}
fn canonical(path: &Path) -> Result<(), String> {
    if !path.is_absolute()
        || !path.starts_with(STAGE)
        || !path.to_str().is_some_and(|p| {
            p.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/_-.".contains(&c))
        })
        || path.canonicalize().map_err(|_| refuse())? != path
    {
        return Err(refuse());
    }
    for p in path.ancestors() {
        if p.is_symlink() {
            return Err(refuse());
        }
    }
    Ok(())
}
fn bytes(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    canonical(path)?;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| refuse())?;
    let before = f.metadata().map_err(|_| refuse())?;
    if !before.is_file()
        || before.uid() != unsafe { libc::geteuid() }
        || before.nlink() != 1
        || before.mode() & 0o077 != 0
    {
        return Err(refuse());
    }
    let mut out = Vec::new();
    f.read_to_end(&mut out).map_err(|_| refuse())?;
    let after = f.metadata().map_err(|_| refuse())?;
    if (
        before.dev(),
        before.ino(),
        before.len(),
        before.mtime(),
        before.mtime_nsec(),
        before.ctime(),
        before.ctime_nsec(),
    ) != (
        after.dev(),
        after.ino(),
        after.len(),
        after.mtime(),
        after.mtime_nsec(),
        after.ctime(),
        after.ctime_nsec(),
    ) {
        return Err(refuse());
    }
    Ok(out)
}
fn validate(path: &Path, digest: &str, exe: &Path) -> Result<(Admission, Config), String> {
    use std::os::unix::fs::MetadataExt;
    let body = bytes(path)?;
    if hash(&body) != digest {
        return Err(refuse());
    }
    let a: Admission = serde_json::from_slice(&body).map_err(|_| refuse())?;
    canonical(&a.owned_root)?;
    let m = std::fs::metadata(&a.owned_root).map_err(|_| refuse())?;
    if !m.is_dir()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || path.parent() != Some(a.owned_root.as_path())
        || a.schema_version != 1
        || a.kind != "stage19-synthetic-native"
        || a.identifier != "com.ferriscribe.synthetic.db-safety.stage19"
        || a.run_id.is_nil()
        || a.assets.is_empty()
        || bytes(&a.owned_root.join(".stage19-run"))? != a.run_id.to_string().as_bytes()
        || exe != a.owned_root.join("sidecar")
    {
        return Err(refuse());
    }
    let mut pins = BTreeMap::new();
    for pin in [&a.binary, &a.config, &a.policy]
        .into_iter()
        .chain(a.assets.iter())
    {
        if !pin.path.starts_with(&a.owned_root)
            || pin.path == a.owned_root
            || pins.contains_key(&pin.path)
        {
            return Err(refuse());
        }
        let b = bytes(&pin.path)?;
        if hash(&b) != pin.sha256 {
            return Err(refuse());
        }
        pins.insert(pin.path.clone(), b);
    }
    if a.binary.path != a.owned_root.join("native")
        || !pins.contains_key(exe)
        || a.policy.path != a.owned_root.join("policy.sb")
        || a.config.path != a.owned_root.join("config.json")
        || !pins.contains_key(&a.owned_root.join("source.json"))
    {
        return Err(refuse());
    }
    let cfg: Config = serde_json::from_slice(pins.get(&a.config.path).ok_or_else(refuse)?)
        .map_err(|_| refuse())?;
    if cfg.schema_version != 1
        || cfg.run_id != a.run_id
        || cfg.secret_mode != "healthy"
        || cfg.api_port < 1024
        || cfg.socket != a.owned_root.join("s")
        || !pins.contains_key(&cfg.driver)
        || ![
            "ownership_primary",
            "ownership_alias",
            "restore_skip",
            "restore_forced_no_key_install",
            "restore_key_failure_resume",
            "backup_purge_restore",
        ]
        .contains(&cfg.case_id.as_str())
    {
        return Err(refuse());
    }
    let policy = include_str!("../../../src-tauri/src/synthetic_native.sb")
        .replace("@@ROOT@@", a.owned_root.to_str().ok_or_else(refuse)?)
        .replace("@@MACH@@", &format!("stage19.synthetic.{}", a.run_id))
        .replace("@@PORT@@", &cfg.api_port.to_string());
    if pins.get(&a.policy.path).ok_or_else(refuse)? != policy.as_bytes() {
        return Err(refuse());
    }
    Ok((a, cfg))
}
impl Runtime {
    fn persist(&self, s: &SecretState) -> KeychainResult<()> {
        persist_at(&self.root, s)
    }
}
fn persist_at(root: &Path, s: &SecretState) -> KeychainResult<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = root.join("mock-secret-state.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|_| KeychainError::Access("synthetic secret-state create".into()))?;
    let body = serde_json::to_vec(s)
        .map_err(|_| KeychainError::Access("synthetic secret-state encoding".into()))?;
    f.write_all(&body)
        .and_then(|_| f.sync_all())
        .map_err(|_| KeychainError::Access("synthetic secret-state sync".into()))?;
    std::fs::rename(tmp, root.join("mock-secret-state.json"))
        .and_then(|_| std::fs::File::open(root)?.sync_all())
        .map_err(|_| KeychainError::Access("synthetic secret-state placement".into()))
}
/// One protected synthetic secret store shared by the isolated app/sidecar.
/// Its file is created only under a reviewed owned fixture, never HOME/keyring.
pub fn load_mock_values(root: &Path) -> Result<Option<BTreeMap<String, [u8; 32]>>, String> {
    canonical(root)?;
    let path = root.join("mock-secret-state.json");
    if !path.try_exists().map_err(|_| refuse())? {
        return Ok(None);
    }
    let s: SecretState = serde_json::from_slice(&bytes(&path)?).map_err(|_| refuse())?;
    Ok(Some(s.values))
}
pub fn replace_mock_values(root: &Path, values: BTreeMap<String, [u8; 32]>) -> KeychainResult<()> {
    canonical(root).map_err(|_| KeychainError::Access("synthetic secret root refused".into()))?;
    let path = root.join("mock-secret-state.json");
    let mut state: SecretState = if path.exists() {
        let body = bytes(&path)
            .map_err(|_| KeychainError::Access("synthetic secret read refused".into()))?;
        serde_json::from_slice(&body)
            .map_err(|_| KeychainError::Access("synthetic secret shape refused".into()))?
    } else {
        SecretState::default()
    };
    state.values = values;
    persist_at(root, &state)
}
struct Mock(Arc<Runtime>);
impl SecretProvider for Mock {
    fn get_secret(&self, account: &str) -> KeychainResult<Option<[u8; 32]>> {
        self.0.gets.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .0
            .state
            .lock()
            .map_err(|_| KeychainError::Access("synthetic mock lock".into()))?
            .values
            .get(account)
            .copied())
    }
    fn set_secret(&self, account: &str, value: [u8; 32]) -> KeychainResult<()> {
        self.0.sets.fetch_add(1, Ordering::SeqCst);
        let mut s = self
            .0
            .state
            .lock()
            .map_err(|_| KeychainError::Access("synthetic mock lock".into()))?;
        if self.0.case_id == "restore_key_failure_resume"
            && account == medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT
            && !s.fault_fired
        {
            s.fault_fired = true;
            self.0.persist(&s)?;
            return Err(KeychainError::Access(
                "synthetic primary installation refusal".into(),
            ));
        }
        s.values.insert(account.to_owned(), value);
        self.0.persist(&s)
    }
    fn delete_secret(&self, account: &str) -> KeychainResult<()> {
        self.0.deletes.fetch_add(1, Ordering::SeqCst);
        let mut s = self
            .0
            .state
            .lock()
            .map_err(|_| KeychainError::Access("synthetic mock lock".into()))?;
        s.values.remove(account);
        self.0.persist(&s)
    }
}
/// Admits only a finite role/command. All paths derive from the reviewed root;
/// no arbitrary CLI tail, fallback HOME, live resolver or environment is used.
pub fn prepare(args: &[String]) -> Result<Vec<String>, String> {
    if args.len() != 4 || args[0] != "--stage19-sidecar" {
        return Err(refuse());
    }
    let exe = std::env::current_exe()
        .map_err(|_| refuse())?
        .canonicalize()
        .map_err(|_| refuse())?;
    let (a, cfg) = validate(Path::new(&args[1]), &args[2], &exe)?;
    let root = &a.owned_root;
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let expected=BTreeMap::from([
      ("PATH".into(),"/Users/cortexuvula/.local/bin:/opt/homebrew/bin:/Users/cortexuvula/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin".into()),
      ("HOME".into(),root.join("home").to_str().ok_or_else(refuse)?.into()),("TMPDIR".into(),format!("{}/tmp/",root.display())),
      ("LANG".into(),"en_US.UTF-8".into()),("PYTHONDONTWRITEBYTECODE".into(),"1".into()),("CARGO_INCREMENTAL".into(),"0".into()),
      ("CARGO_TARGET_DIR".into(),"/Users/cortexuvula/.hermes/ops/ferriscribe-db-safety-20261105/stage17/cargo-target".into()),
      ("CARGO_HOME".into(),"/Users/cortexuvula/.cargo".into()),("RUSTUP_HOME".into(),"/Users/cortexuvula/.rustup".into()),
      ("__CF_USER_TEXT_ENCODING".into(),"0x1F5:0x0:0x0".into()),("CI".into(),"1".into())]);
    if env != expected {
        return Err(refuse());
    }
    let mode = args[3].as_str();
    let allowed = match cfg.case_id.as_str() {
        "ownership_primary" | "ownership_alias" => ["reader"].as_slice(),
        "restore_skip" => ["restore", "restore-no-clobber"].as_slice(),
        "restore_forced_no_key_install" => ["restore-replace"].as_slice(),
        "restore_key_failure_resume" => ["restore-key", "resume-key"].as_slice(),
        "backup_purge_restore" => ["restore"].as_slice(),
        _ => return Err(refuse()),
    };
    if !allowed.contains(&mode) {
        return Err(refuse());
    }
    install_confinement(&a, &cfg)?;
    let seed = root.join("mock-secret-state.json");
    let state = if seed.exists() {
        serde_json::from_slice(&bytes(&seed)?).map_err(|_| refuse())?
    } else {
        SecretState {
            values: BTreeMap::from([(
                medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT.into(),
                [31; 32],
            )]),
            fault_fired: false,
        }
    };
    let runtime = Arc::new(Runtime {
        root: root.clone(),
        case_id: cfg.case_id,
        state: Mutex::new(state),
        gets: AtomicUsize::new(0),
        sets: AtomicUsize::new(0),
        deletes: AtomicUsize::new(0),
    });
    medical_security::keychain::set_test_provider(Mock(runtime.clone()));
    RUNTIME.set(runtime).map_err(|_| refuse())?;
    if mode == "resume-key" {
        return Ok(vec!["stage19-resume-key".into()]);
    }
    // Wrapping escrow is a pinned synthetic file, never a key in argv.
    let p = |name: &str| {
        root.join(name)
            .to_str()
            .ok_or_else(refuse)
            .map(str::to_owned)
    };
    let mut command = if mode == "reader" {
        vec![
            "backup".into(),
            "--data-dir".into(),
            p("data")?,
            "--recordings-dir".into(),
            p("data/recordings")?,
            "--out".into(),
            p("sidecar-snapshot")?,
            "--escrow-file".into(),
            p("escrow.txt")?,
        ]
    } else {
        vec![
            "restore".into(),
            "--snapshot-dir".into(),
            p("snapshot")?,
            "--dest".into(),
            p(if mode == "restore-key" || mode == "resume-key" {
                "data"
            } else {
                "alternate"
            })?,
            "--escrow-file".into(),
            p("escrow.txt")?,
        ]
    };
    if ["restore-replace", "restore-key", "resume-key"].contains(&mode) {
        command.push("--replace-destination".into());
    }
    if mode == "restore-key" || mode == "resume-key" {
        command.extend(["--install-live-key".into(), "overwrite".into()]);
    }
    Ok(command)
}
#[cfg(target_os = "macos")]
fn install_confinement(a: &Admission, cfg: &Config) -> Result<(), String> {
    unsafe extern "C" {
        fn sandbox_init(
            profile: *const std::ffi::c_char,
            flags: u64,
            error: *mut *mut std::ffi::c_char,
        ) -> i32;
        fn sandbox_free_error(error: *mut std::ffi::c_char);
    }
    let policy = include_str!("../../../src-tauri/src/synthetic_native.sb")
        .replace("@@ROOT@@", a.owned_root.to_str().ok_or_else(refuse)?)
        .replace("@@MACH@@", &format!("stage19.synthetic.{}", a.run_id))
        .replace("@@PORT@@", &cfg.api_port.to_string());
    let policy = std::ffi::CString::new(policy).map_err(|_| refuse())?;
    let mut error = std::ptr::null_mut();
    if unsafe { sandbox_init(policy.as_ptr(), 0, &mut error) } != 0 {
        if !error.is_null() {
            unsafe { sandbox_free_error(error) };
        }
        return Err(refuse());
    }
    Ok(())
}
#[cfg(not(target_os = "macos"))]
fn install_confinement(_: &Admission, _: &Config) -> Result<(), String> {
    Err(refuse())
}

/// Resume the SAME placed operation. No fresh restore, placement, or journal
/// replacement is allowed in this qualification path.
pub fn resume_key() -> Result<(), String> {
    let r = RUNTIME.get().ok_or_else(refuse)?;
    if r.case_id != "restore_key_failure_resume" {
        return Err(refuse());
    }
    resume_key_at(&r.root)
}
fn resume_key_at(root: &Path) -> Result<(), String> {
    use medical_db::family_transition::{
        FamilyTransition, KeyCommitPolicy, Stage, TransitionSecretStore,
    };
    use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
    let dest = root.join("data");
    let _lease =
        try_acquire_exclusive(&dest, LeaseMode::ExclusiveMaintenance).map_err(|_| refuse())?;
    let operations = std::fs::read_dir(dest.join(".ferriscribe-transitions"))
        .map_err(|_| refuse())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| refuse())?;
    if operations.len() != 1 {
        return Err(refuse());
    }
    let id = operations[0]
        .file_name()
        .to_str()
        .ok_or_else(refuse)?
        .to_owned();
    if uuid::Uuid::parse_str(&id).is_err() {
        return Err(refuse());
    }
    let mut op = FamilyTransition::resume(&dest, &id).map_err(|_| refuse())?;
    if op.stage() != Stage::NeedsReconciliation {
        return Err(refuse());
    }
    let wrapping =
        crate::escrow::read_key_from_artifact(&root.join("escrow.txt")).map_err(|_| refuse())?;
    let extracted = crate::snapshot::extract_payloads(
        &root.join("snapshot"),
        &wrapping,
        &root.join("resume-payloads"),
    )
    .map_err(|_| refuse())?;
    let key = extracted.db_key.ok_or_else(refuse)?;
    // The real verifier checks the placed family BEFORE installing any key.
    let check = crate::snapshot::verify_restored_tree(
        &dest,
        &wrapping,
        *key,
        &extracted.manifest,
        &extracted.summary,
    );
    if !check.passed {
        return Err("STAGE19_RESUME_PLACED_VERIFICATION_REFUSED".into());
    }
    let store = crate::restore_flow::KeychainTransitionStore;
    let account = medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT;
    let before = store.secret_get(account).map_err(|_| refuse())?;
    op.commit_keys(
        &store,
        account,
        before,
        before,
        *key,
        KeyCommitPolicy::InstallOverwrite,
    )
    .map_err(|_| refuse())?;
    op.final_verify(&|path| {
        let check = crate::snapshot::verify_restored_tree(
            path,
            &wrapping,
            *key,
            &extracted.manifest,
            &extracted.summary,
        );
        if check.passed {
            Ok(())
        } else {
            Err("STAGE19_RESUME_FINAL_VERIFICATION_REFUSED".into())
        }
    })
    .map_err(|_| refuse())?;
    if op.operation_id() != id
        || op.stage() != Stage::FinalVerified
        || store.secret_get(account).map_err(|_| refuse())? != Some(key)
    {
        return Err("STAGE19_SAME_OPERATION_RESUME_REQUIRED".into());
    }
    Ok(())
}

pub fn live_dir(path: &Path) -> Result<bool, String> {
    let runtime = RUNTIME.get().ok_or_else(refuse)?;
    Ok(path.canonicalize().map_err(|_| refuse())? == runtime.root.join("data"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
    use medical_security::keychain::{serial_test_lock, with_test_provider};

    #[test]
    fn stage19_sidecar_primary_failure_keeps_old_key_and_resumes_same_placed_operation() {
        let _serial = serial_test_lock();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(source.join("recordings")).unwrap();
        let key = [42; 32];
        let wrapping = [43; 32];
        let db = medical_db::Database::open(&source.join("medical.db"), Some(key)).unwrap();
        drop(db);
        let proof = try_acquire_exclusive(&source, LeaseMode::AppOwner).unwrap();
        let receipt = crate::snapshot::build_snapshot(
            &crate::snapshot::BuildOptions {
                db_path: source.join("medical.db"),
                recordings_dir: source.join("recordings"),
                keystore_path: None,
                dest_dir: root.path().to_path_buf(),
                db_key: key,
                wrapping_key: wrapping,
                staging: crate::snapshot::StagingMode::PrivateCopy,
                scope: crate::coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &proof,
        )
        .unwrap();
        std::fs::rename(
            root.path().join(receipt.snapshot_id),
            root.path().join("snapshot"),
        )
        .unwrap();
        crate::escrow::write_usb_file(&root.path().join("escrow.txt"), &wrapping).unwrap();
        let dest = root.path().join("data");
        std::fs::create_dir(&dest).unwrap();
        drop(medical_db::Database::open(&dest.join("medical.db"), Some([31; 32])).unwrap());
        let old = std::fs::read(dest.join("medical.db")).unwrap();
        let runtime = Arc::new(Runtime {
            root: root.path().to_path_buf(),
            case_id: "restore_key_failure_resume".into(),
            state: Mutex::new(SecretState {
                values: BTreeMap::from([(
                    medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT.into(),
                    [31; 32],
                )]),
                fault_fired: false,
            }),
            gets: AtomicUsize::new(0),
            sets: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
        });
        with_test_provider(Mock(runtime.clone()), || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            assert!(
                rt.block_on(crate::restore_flow::restore_with_transition(
                    &root.path().join("snapshot"),
                    &wrapping,
                    &dest,
                    crate::snapshot::KeyInstall::Overwrite,
                    true,
                    &|_| Ok(true)
                ))
                .is_err(),
                "STAGE19_PRIMARY_FAILURE_MUST_NOT_CLAIM_RESTORE_SUCCESS"
            );
            let operations = std::fs::read_dir(dest.join(".ferriscribe-transitions"))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(operations.len(), 1);
            let op = operations[0].path();
            assert_eq!(
                std::fs::read(op.join("original/medical.db")).unwrap(),
                old,
                "STAGE19_PRESERVED_ORIGINAL_FAMILY_REQUIRED"
            );
            let id = operations[0].file_name();
            assert_eq!(
                runtime.state.lock().unwrap().values
                    [medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT],
                [31; 32]
            );
            resume_key_at(root.path()).unwrap();
            let after = std::fs::read_dir(dest.join(".ferriscribe-transitions"))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(after.len(), 1);
            assert_eq!(
                after[0].file_name(),
                id,
                "STAGE19_SAME_OPERATION_RESUME_REQUIRED"
            );
            assert_eq!(std::fs::read(op.join("original/medical.db")).unwrap(), old);
            assert_eq!(
                runtime.state.lock().unwrap().values
                    [medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT],
                key
            );
            let conn = rusqlite::Connection::open(dest.join("medical.db")).unwrap();
            medical_db::encryption::apply_pragma_key(&conn, &key).unwrap();
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM recordings", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        });
    }
}

static TARGET_DRILL_FAULT: Mutex<Option<PathBuf>> = Mutex::new(None);
static TARGET_DRILL_HITS: AtomicUsize = AtomicUsize::new(0);
/// A one-shot fault on an already reassembled PRIVATE snapshot, never its
/// folder-store blobs or prior anchor. Native caller pins the synthetic root.
pub fn arm_target_drill_fault(root: &Path) -> Result<(), String> {
    canonical(root)?;
    let mut armed = TARGET_DRILL_FAULT.lock().map_err(|_| refuse())?;
    if armed.is_some() {
        return Err(refuse());
    }
    *armed = Some(root.to_path_buf());
    Ok(())
}
pub fn target_drill_hits() -> usize {
    TARGET_DRILL_HITS.load(Ordering::SeqCst)
}
/// Route only an armed synthetic fault's ordinary reassembly scratch into
/// its already canonical private root; the unarmed production path is exact.
pub(crate) fn target_drill_staging(default: PathBuf) -> PathBuf {
    match TARGET_DRILL_FAULT.lock() {
        Ok(armed) => match armed.as_ref() {
            Some(root) => root.join(default.file_name().expect("fixed job staging basename")),
            None => default,
        },
        Err(_) => default,
    }
}
pub(crate) fn before_target_drill(assembled: &Path) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut armed = TARGET_DRILL_FAULT.lock().map_err(|_| refuse())?;
    let Some(root) = armed.as_ref() else {
        return Ok(());
    };
    if !assembled.starts_with(root) {
        return Ok(());
    }
    canonical(assembled)?;
    let mut files = std::fs::read_dir(assembled.join("payload"))
        .map_err(|_| refuse())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| refuse())?;
    files.sort_by_key(|entry| entry.file_name());
    let path = files.first().ok_or_else(refuse)?.path();
    canonical(&path)?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|_| refuse())?;
    let meta = file.metadata().map_err(|_| refuse())?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() == 0 {
        return Err(refuse());
    }
    let mut byte = [0_u8];
    file.read_exact(&mut byte).map_err(|_| refuse())?;
    byte[0] ^= 0x40;
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.write_all(&byte))
        .and_then(|_| file.sync_all())
        .map_err(|_| refuse())?;
    *armed = None;
    TARGET_DRILL_HITS.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

pub fn finish(success: bool) -> Result<(), String> {
    use std::io::Write;
    let r = RUNTIME.get().ok_or_else(refuse)?;
    let row = serde_json::json!({"schema_version":"stage19_sidecar/v1","case_id":r.case_id,"success":success,
        "mock_gets":r.gets.load(Ordering::SeqCst),"mock_sets":r.sets.load(Ordering::SeqCst),"mock_deletes":r.deletes.load(Ordering::SeqCst),
        "os_secret_attempts":medical_security::keychain::synthetic_os_attempts()});
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(r.root.join(format!("sidecar-{}.json", std::process::id())))
        .map_err(|_| refuse())?;
    f.write_all(&serde_json::to_vec(&row).map_err(|_| refuse())?)
        .and_then(|_| f.sync_all())
        .map_err(|_| refuse())
}
