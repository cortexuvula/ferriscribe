//! Admission happens before logging, ownership, secrets, plugins or window creation.
use super::{
    Admission,
    runtime::{Config, SecretMode},
};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

pub struct Runtime {
    pub admission: Admission,
    pub config: Config,
    pub owner: AtomicBool,
    pub gets: AtomicUsize,
    pub sets: AtomicUsize,
    pub deletes: AtomicUsize,
    pub secrets: std::sync::Mutex<std::collections::HashMap<String, [u8; 32]>>,
    pub strings: std::sync::Mutex<std::collections::HashMap<String, String>>,
    pub delegations: super::ownership::Delegations,
}
static RUNTIME: OnceLock<Arc<Runtime>> = OnceLock::new();
pub fn get() -> &'static Arc<Runtime> {
    RUNTIME.get().expect("synthetic admission required")
}

fn protected_bytes(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| "admission file unavailable")?;
    let m = f.metadata().map_err(|_| "admission fstat failed")?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || m.nlink() != 1
        || m.len() > 4 * 1024 * 1024
    {
        return Err("admission file protection refused".into());
    }
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)
        .map_err(|_| "admission read failed")?;
    Ok(bytes)
}

pub fn load(path: &Path, digest: &str, exe: &Path) -> Result<(Admission, Config), String> {
    let allowed =
        Path::new("/Users/cortexuvula/.hermes/ops/ferriscribe-db-safety-20261105/stage19");
    if !path.is_absolute()
        || !path.starts_with(allowed)
        || path.canonicalize().map_err(|_| "manifest missing")? != path
    {
        return Err("manifest canonical scope refused".into());
    }
    let bytes = protected_bytes(path)?;
    if hex::encode(Sha256::digest(&bytes)) != digest {
        return Err("manifest binding refused".into());
    }
    let admission: Admission =
        serde_json::from_slice(&bytes).map_err(|_| "manifest shape refused")?;
    super::validate(&admission)?;
    if path.parent() != Some(admission.owned_root.as_path()) || exe != admission.binary.path {
        return Err("manifest root/executable mismatch".into());
    }
    let config_bytes = protected_bytes(&admission.config.path)?;
    if hex::encode(Sha256::digest(&config_bytes)) != admission.config.sha256 {
        return Err("config changed".into());
    }
    let config: Config =
        serde_json::from_slice(&config_bytes).map_err(|_| "config shape refused")?;
    super::runtime::validate_config(&admission, &config)?;
    let policy = protected_bytes(&admission.policy.path)?;
    if policy != super::runtime::policy(&admission, &config).as_bytes() {
        return Err("policy is not exact confined template".into());
    }
    Ok((admission, config))
}

struct MockSecrets(Arc<Runtime>);
impl medical_security::keychain::StringSecretProvider for MockSecrets {
    fn get_string(
        &self,
        account: &str,
    ) -> medical_security::keychain::KeychainResult<Option<String>> {
        self.0.gets.fetch_add(1, Ordering::SeqCst);
        if !self.0.owner.load(Ordering::SeqCst)
            || self.0.config.secret_mode == SecretMode::LookupFailure
        {
            return Err(medical_security::keychain::KeychainError::Access(
                "synthetic string lookup refusal".into(),
            ));
        }
        Ok(self
            .0
            .strings
            .lock()
            .expect("mock string lock")
            .get(account)
            .cloned())
    }
    fn set_string(
        &self,
        account: &str,
        secret: &str,
    ) -> medical_security::keychain::KeychainResult<()> {
        self.0.sets.fetch_add(1, Ordering::SeqCst);
        if !self.0.owner.load(Ordering::SeqCst) || self.0.config.secret_mode != SecretMode::Healthy
        {
            return Err(medical_security::keychain::KeychainError::Access(
                "synthetic string set refusal".into(),
            ));
        }
        self.0
            .strings
            .lock()
            .expect("mock string lock")
            .insert(account.to_owned(), secret.to_owned());
        Ok(())
    }
    fn delete_string(&self, account: &str) -> medical_security::keychain::KeychainResult<()> {
        self.0.deletes.fetch_add(1, Ordering::SeqCst);
        if !self.0.owner.load(Ordering::SeqCst) || self.0.config.secret_mode != SecretMode::Healthy
        {
            return Err(medical_security::keychain::KeychainError::Access(
                "synthetic string delete refusal".into(),
            ));
        }
        self.0
            .strings
            .lock()
            .expect("mock string lock")
            .remove(account);
        Ok(())
    }
}
impl medical_security::keychain::SecretProvider for MockSecrets {
    fn get_secret(
        &self,
        account: &str,
    ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
        self.0.gets.fetch_add(1, Ordering::SeqCst);
        if !self.0.owner.load(Ordering::SeqCst) {
            return Err(medical_security::keychain::KeychainError::Access(
                "synthetic ownership-before-secret violation".into(),
            ));
        }
        if self.0.config.secret_mode == SecretMode::LookupFailure {
            return Err(medical_security::keychain::KeychainError::Access(
                "synthetic lookup refusal".into(),
            ));
        }
        Ok(self
            .0
            .secrets
            .lock()
            .expect("mock secret lock")
            .get(account)
            .copied())
    }
    fn set_secret(
        &self,
        account: &str,
        key: [u8; 32],
    ) -> medical_security::keychain::KeychainResult<()> {
        self.0.sets.fetch_add(1, Ordering::SeqCst);
        if !self.0.owner.load(Ordering::SeqCst) || self.0.config.secret_mode != SecretMode::Healthy
        {
            return Err(medical_security::keychain::KeychainError::Access(
                "synthetic create refusal".into(),
            ));
        }
        let mut secrets = self.0.secrets.lock().expect("mock secret lock");
        let mut staged = secrets.clone();
        staged.insert(account.to_owned(), key);
        self.0.persist_secrets(&staged)?;
        *secrets = staged;
        Ok(())
    }
    fn delete_secret(&self, account: &str) -> medical_security::keychain::KeychainResult<()> {
        self.0.deletes.fetch_add(1, Ordering::SeqCst);
        if !self.0.owner.load(Ordering::SeqCst) || self.0.config.secret_mode != SecretMode::Healthy
        {
            return Err(medical_security::keychain::KeychainError::Access(
                "synthetic delete refusal".into(),
            ));
        }
        let mut secrets = self.0.secrets.lock().expect("mock secret lock");
        let mut staged = secrets.clone();
        staged.remove(account);
        self.0.persist_secrets(&staged)?;
        *secrets = staged;
        Ok(())
    }
}

impl Runtime {
    fn persist_secrets(
        &self,
        secrets: &std::collections::HashMap<String, [u8; 32]>,
    ) -> medical_security::keychain::KeychainResult<()> {
        medical_backup::synthetic_native::replace_mock_values(
            &self.admission.owned_root,
            secrets
                .iter()
                .map(|(account, key)| (account.clone(), *key))
                .collect(),
        )
    }
}

/// Admit only explicitly recognized synthetic extra CLI flags after
/// `--stage19-admission <manifest> <digest>`: `--capture-ocr`,
/// `--restore-mode`, and `--relaunch-after-pid <pid> [-- <forwarded...>]`.
pub(crate) fn validate_synthetic_extra_args(rest: &[&str]) -> bool {
    let mut i = 0;
    let mut seen_relaunch = false;
    while i < rest.len() {
        match rest[i] {
            "--capture-ocr" | "--restore-mode" => {
                i += 1;
            }
            "--relaunch-after-pid" => {
                if seen_relaunch {
                    return false;
                }
                let Some(pid_arg) = rest.get(i + 1) else {
                    return false;
                };
                if pid_arg.parse::<u32>().is_err() {
                    return false;
                }
                seen_relaunch = true;
                i += 2;
                if rest.get(i).copied() == Some("--") {
                    i += 1;
                }
            }
            "--stage19-admission" if seen_relaunch => {
                // Forwarded admission triplet after `--relaunch-after-pid <pid> --`.
                if rest.get(i + 1).is_none() || rest.get(i + 2).is_none() {
                    return false;
                }
                i += 3;
            }
            _ => return false,
        }
    }
    true
}

pub fn prepare() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut iter = args.iter();
    if iter.next().map(String::as_str) != Some("--stage19-admission") {
        return Err("synthetic admission argument required".into());
    }
    let path = PathBuf::from(iter.next().ok_or("manifest argument missing")?);
    let digest = iter.next().ok_or("manifest digest missing")?;
    let rest: Vec<&str> = iter.map(String::as_str).collect();
    if !validate_synthetic_extra_args(&rest) {
        return Err("unrecognized synthetic argument refused".into());
    }
    let exe = std::env::current_exe()
        .map_err(|_| "executable unavailable")?
        .canonicalize()
        .map_err(|_| "executable canonicalization failed")?;
    let (admission, config) = load(&path, digest, &exe)?;
    super::runtime::validate_env(&admission, &std::env::vars().collect())?;
    // Defense in depth: a reviewed external launcher must also install
    // this exact profile before exec; this in-process check is not its proof.
    unsafe extern "C" {
        fn sandbox_init(
            profile: *const std::ffi::c_char,
            flags: u64,
            error: *mut *mut std::ffi::c_char,
        ) -> i32;
        fn sandbox_free_error(error: *mut std::ffi::c_char);
    }
    let profile = std::ffi::CString::new(super::runtime::policy(&admission, &config))
        .map_err(|_| "policy NUL refused")?;
    let mut error = std::ptr::null_mut();
    if unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) } != 0 {
        if !error.is_null() {
            unsafe { sandbox_free_error(error) };
        }
        return Err("OS confinement installation refused".into());
    }
    stage19_single_instance::synthetic_locator::configure(
        &admission.owned_root,
        &admission.run_id.to_string(),
        super::IDENTIFIER,
    )
    .map_err(str::to_owned)?;
    let saved_keys = medical_backup::synthetic_native::load_mock_values(&admission.owned_root)?;
    let initial_secrets = if let Some(saved_keys) = saved_keys {
        saved_keys.into_iter().collect()
    } else if config.secret_mode == SecretMode::Healthy && config.case_id != "migration_busy_retry"
    {
        std::collections::HashMap::from([(
            medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT.to_owned(),
            [31_u8; 32],
        )])
    } else {
        std::collections::HashMap::new()
    };
    let runtime = Arc::new(Runtime {
        admission,
        config,
        owner: AtomicBool::new(false),
        gets: AtomicUsize::new(0),
        sets: AtomicUsize::new(0),
        deletes: AtomicUsize::new(0),
        secrets: std::sync::Mutex::new(initial_secrets),
        strings: std::sync::Mutex::new(std::collections::HashMap::new()),
        delegations: super::ownership::Delegations::default(),
    });
    medical_security::keychain::set_test_provider(MockSecrets(runtime.clone()));
    medical_security::keychain::set_test_string_provider(MockSecrets(runtime.clone()));
    RUNTIME
        .set(runtime)
        .map_err(|_| "duplicate synthetic initialization")?;
    unsafe { libc::umask(0o077) };
    super::recovery::prepare()?;
    Ok(())
}

pub fn acquired_owner() {
    get().owner.store(true, Ordering::SeqCst);
}
pub fn data_dir() -> PathBuf {
    get().admission.owned_root.join("data")
}

pub fn driver_script() -> Result<String, String> {
    let runtime = get();
    let pin = runtime
        .admission
        .assets
        .iter()
        .find(|p| p.path == runtime.config.driver)
        .ok_or("driver unbound")?;
    let bytes = protected_bytes(&pin.path)?;
    if hex::encode(Sha256::digest(&bytes)) != pin.sha256 {
        return Err("driver changed".into());
    }
    let script = String::from_utf8(bytes).map_err(|_| "driver UTF8 refused")?;
    let config = serde_json::to_string(
        &serde_json::json!({"caseId": runtime.config.case_id,"runId":runtime.admission.run_id}),
    )
    .map_err(|_| "driver case serialization refused")?;
    Ok(format!(
        "globalThis.__STAGE19_CONFIG__ = {config};\n{script}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    fn write(path: &Path, bytes: &[u8]) -> String {
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        hex::encode(Sha256::digest(bytes))
    }
    fn package() -> (tempfile::TempDir, Admission, Config, PathBuf, String) {
        let (root, mut adm) = super::super::tests::fixture();
        write(
            &root.path().join(".stage19-run"),
            adm.run_id.to_string().as_bytes(),
        );
        let cfg = Config {
            schema_version: 1,
            run_id: adm.run_id,
            case_id: "bootstrap_healthy".into(),
            secret_mode: SecretMode::Healthy,
            api_port: 19419,
            socket: root.path().join("s"),
            driver: adm.assets[0].path.clone(),
        };
        adm.config.sha256 = write(&adm.config.path, &serde_json::to_vec(&cfg).unwrap());
        adm.policy.sha256 = write(
            &adm.policy.path,
            super::super::runtime::policy(&adm, &cfg).as_bytes(),
        );
        let path = root.path().join("admission.json");
        let hash = write(&path, &serde_json::to_vec(&adm).unwrap());
        (root, adm, cfg, path, hash)
    }
    #[test]
    fn stage19_extra_args_admit_restore_mode_and_relaunch_trampoline_only() {
        assert!(validate_synthetic_extra_args(&[]));
        assert!(validate_synthetic_extra_args(&["--capture-ocr"]));
        assert!(validate_synthetic_extra_args(&["--restore-mode"]));
        assert!(validate_synthetic_extra_args(&[
            "--relaunch-after-pid",
            "12345",
            "--",
            "--stage19-admission",
            "/tmp/manifest.json",
            "deadbeef",
        ]));
        assert!(!validate_synthetic_extra_args(&["--relaunch-after-pid"]));
        assert!(!validate_synthetic_extra_args(&[
            "--relaunch-after-pid",
            "not-a-pid",
        ]));
        assert!(!validate_synthetic_extra_args(&["--unknown-flag"]));
    }

    #[test]
    fn stage19_mock_transition_accounts_preserve_distinct_keys_and_resume() {
        use medical_security::keychain::SecretProvider;
        let (_root, admission, config, _path, _hash) = package();
        let runtime = Arc::new(Runtime {
            admission,
            config,
            owner: AtomicBool::new(true),
            gets: AtomicUsize::new(0),
            sets: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
            secrets: std::sync::Mutex::new(std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT.to_owned(),
                [31; 32],
            )])),
            strings: std::sync::Mutex::new(std::collections::HashMap::new()),
            delegations: super::super::ownership::Delegations::default(),
        });
        let provider = MockSecrets(runtime.clone());
        let primary = medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT;
        provider
            .set_secret("stage19-transition-old", [41; 32])
            .unwrap();
        provider
            .set_secret("stage19-transition-new", [42; 32])
            .unwrap();
        assert_eq!(
            provider.get_secret("stage19-transition-old").unwrap(),
            Some([41; 32]),
            "STAGE19_OLD_TRANSITION_KEY_RETAINED"
        );
        assert_eq!(
            provider.get_secret("stage19-transition-new").unwrap(),
            Some([42; 32]),
            "STAGE19_NEW_TRANSITION_KEY_RETAINED"
        );
        assert_eq!(provider.get_secret(primary).unwrap(), Some([31; 32]));
        provider.delete_secret("stage19-transition-new").unwrap();
        assert_eq!(provider.get_secret("stage19-transition-new").unwrap(), None);
        assert_eq!(
            provider.get_secret("stage19-transition-old").unwrap(),
            Some([41; 32])
        );
        use medical_security::keychain::StringSecretProvider;
        provider
            .set_string("stage19-string", "SYNTHETIC_STAGE19")
            .unwrap();
        assert_eq!(
            provider.get_string("stage19-string").unwrap().as_deref(),
            Some("SYNTHETIC_STAGE19")
        );
        provider.delete_string("stage19-string").unwrap();
        assert_eq!(provider.get_string("stage19-string").unwrap(), None);
        runtime.owner.store(false, Ordering::SeqCst);
        assert!(provider.get_string("stage19-string").is_err());
        assert!(
            provider
                .set_string("stage19-string", "SYNTHETIC_STAGE19")
                .is_err()
        );
        assert!(provider.delete_string("stage19-string").is_err());
        assert!(provider.get_secret(primary).is_err());
        assert!(provider.set_secret(primary, [43; 32]).is_err());
        assert!(provider.delete_secret(primary).is_err());
        assert_eq!(medical_security::keychain::synthetic_os_attempts(), 0);
    }

    #[test]
    fn stage19_loader_refuses_wrong_hash_executable_manifest_alias_and_missing_artifact() {
        let (root, adm, _cfg, path, hash) = package();
        assert!(
            load(&path, &hash, &adm.binary.path).is_ok(),
            "matched non-native package loads"
        );
        assert!(
            load(&path, &"0".repeat(64), &adm.binary.path).is_err(),
            "wrong manifest digest"
        );
        assert!(
            load(&path, &hash, &root.path().join("other-executable")).is_err(),
            "actual executable must match"
        );
        let alias = root.path().join("alias.json");
        symlink(&path, &alias).unwrap();
        assert!(
            load(&alias, &hash, &adm.binary.path).is_err(),
            "manifest alias"
        );
        std::fs::remove_file(&adm.assets[0].path).unwrap();
        assert!(
            load(&path, &hash, &adm.binary.path).is_err(),
            "missing pinned driver"
        );
    }
    #[test]
    fn stage19_loader_rejects_rebound_broad_policy_and_bad_config_even_with_consistent_hashes() {
        let (_root, mut adm, mut cfg, path, _hash) = package();
        adm.policy.sha256 = write(&adm.policy.path, b"(version 1)\n(allow default)\n");
        let hash = write(&path, &serde_json::to_vec(&adm).unwrap());
        assert!(
            load(&path, &hash, &adm.binary.path).is_err(),
            "consistent pins cannot authorize a widened policy"
        );
        adm.policy.sha256 = write(
            &adm.policy.path,
            super::super::runtime::policy(&adm, &cfg).as_bytes(),
        );
        cfg.case_id = "fabricated_green".into();
        adm.config.sha256 = write(&adm.config.path, &serde_json::to_vec(&cfg).unwrap());
        let hash = write(&path, &serde_json::to_vec(&adm).unwrap());
        assert!(
            load(&path, &hash, &adm.binary.path).is_err(),
            "consistent pins cannot authorize a fake case"
        );
    }
    #[test]
    fn stage19_admission_refuses_policy_injection_root_spelling() {
        let parent = std::path::Path::new(
            "/Users/cortexuvula/.hermes/ops/ferriscribe-db-safety-20261105/stage19/author",
        );
        let root = tempfile::Builder::new()
            .prefix("unsafe-\"-")
            .tempdir_in(parent)
            .unwrap();
        let (_plain, mut adm, _cfg, _path, _hash) = package();
        let marker = root.path().join(".stage19-run");
        write(&marker, adm.run_id.to_string().as_bytes());
        for pin in [&mut adm.binary, &mut adm.config, &mut adm.policy]
            .into_iter()
            .chain(adm.assets.iter_mut())
        {
            let body = std::fs::read(&pin.path).unwrap();
            pin.path = root.path().join(pin.path.file_name().unwrap());
            pin.sha256 = write(&pin.path, &body);
        }
        adm.owned_root = root.path().to_path_buf();
        assert!(
            super::super::validate(&adm).is_err(),
            "policy template path injection refused"
        );
        assert!(
            stage19_single_instance::synthetic_locator::validate(
                root.path(),
                &adm.run_id.to_string(),
                super::super::IDENTIFIER
            )
            .is_err(),
            "transport root injection refused"
        );
    }

    #[test]
    fn stage19_extra_args_admits_restore_mode_and_relaunch_trampoline() {
        assert!(validate_synthetic_extra_args(&[]));
        assert!(validate_synthetic_extra_args(&["--capture-ocr"]));
        assert!(validate_synthetic_extra_args(&["--restore-mode"]));
        assert!(validate_synthetic_extra_args(&[
            "--relaunch-after-pid",
            "12345",
            "--",
            "--stage19-admission",
            "/tmp/m.json",
            "abcd",
        ]));
        assert!(!validate_synthetic_extra_args(&["--unknown-flag"]));
        assert!(!validate_synthetic_extra_args(&[
            "--relaunch-after-pid",
            "not-a-pid"
        ]));
        assert!(!validate_synthetic_extra_args(&[
            "--stage19-admission",
            "/tmp/m.json",
            "abcd",
        ]));

        // Verify the complete generated trampoline invocation from
        // `commands::recovery::build_relaunch_trampoline_args` passes
        // `launch::prepare()` admission ordering (`--stage19-admission` first).
        let raw = vec![
            std::ffi::OsString::from("--stage19-admission"),
            std::ffi::OsString::from("/tmp/m.json"),
            std::ffi::OsString::from("abcd"),
            std::ffi::OsString::from("--restore-mode"),
        ];
        let generated = crate::commands::recovery::build_relaunch_trampoline_args(&raw, 4242);
        assert_eq!(generated[0], "--stage19-admission");
        assert_eq!(generated[1], "/tmp/m.json");
        assert_eq!(generated[2], "abcd");
        let rest: Vec<String> = generated[3..]
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let rest_refs: Vec<&str> = rest.iter().map(String::as_str).collect();
        assert!(
            validate_synthetic_extra_args(&rest_refs),
            "generated synthetic trampoline invocation must pass launch::prepare(): {generated:?}"
        );
        let (pid, forwarded) =
            crate::commands::recovery::parse_relaunch_trampoline_args(&generated)
                .expect("trampoline parses generated synthetic invocation");
        assert_eq!(pid, 4242);
        assert_eq!(
            forwarded,
            vec![
                std::ffi::OsString::from("--stage19-admission"),
                std::ffi::OsString::from("/tmp/m.json"),
                std::ffi::OsString::from("abcd"),
            ]
        );
    }

    /// P2-26 regression: `MockSecrets::set_secret` and `delete_secret` must not
    /// leave uncommitted mutations in memory when `persist_secrets` fails.
    #[test]
    fn mock_secrets_does_not_mutate_memory_when_persist_fails() {
        use medical_security::keychain::SecretProvider;

        let tmp = tempfile::tempdir().unwrap();
        // Point `owned_root` at a regular file so `replace_mock_values` fails
        // to persist the mock secrets file inside it.
        let blocking_file = tmp.path().join("not-a-directory");
        std::fs::write(&blocking_file, b"x").unwrap();

        let pin = super::super::Pin {
            path: blocking_file.clone(),
            sha256: "0".repeat(64),
        };
        let initial_key = [0xAA; 32];
        let mut initial_map = std::collections::HashMap::new();
        initial_map.insert("existing".to_string(), initial_key);

        let runtime = Arc::new(Runtime {
            admission: Admission {
                schema_version: 1,
                kind: "stage19-synthetic-native".into(),
                run_id: uuid::Uuid::new_v4(),
                identifier: super::super::IDENTIFIER.into(),
                owned_root: blocking_file.clone(),
                binary: pin.clone(),
                config: pin.clone(),
                policy: pin.clone(),
                assets: vec![pin],
            },
            config: Config {
                schema_version: 1,
                run_id: uuid::Uuid::new_v4(),
                case_id: "bootstrap_healthy".into(),
                secret_mode: SecretMode::Healthy,
                api_port: 0,
                socket: tmp.path().join("sock"),
                driver: tmp.path().join("driver"),
            },
            owner: AtomicBool::new(true),
            gets: AtomicUsize::new(0),
            sets: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
            secrets: std::sync::Mutex::new(initial_map),
            strings: std::sync::Mutex::new(std::collections::HashMap::new()),
            delegations: super::super::ownership::Delegations::default(),
        });

        let mock = MockSecrets(Arc::clone(&runtime));
        assert!(
            mock.set_secret("new_account", [0xBB; 32]).is_err(),
            "persist_secrets must fail when owned_root is not a directory"
        );
        assert_eq!(
            mock.get_secret("new_account").unwrap(),
            None,
            "failed set_secret must not retain uncommitted key in memory"
        );

        assert!(
            mock.delete_secret("existing").is_err(),
            "persist_secrets must fail when owned_root is not a directory"
        );
        assert_eq!(
            mock.get_secret("existing").unwrap(),
            Some(initial_key),
            "failed delete_secret must not remove key from memory"
        );
    }
}
