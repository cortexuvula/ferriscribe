//! Hash-bound synthetic runtime configuration. No production configuration seam.
use super::{Admission, IDENTIFIER};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretMode {
    Healthy,
    LookupFailure,
    CreateFailure,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    pub run_id: uuid::Uuid,
    pub case_id: String,
    pub secret_mode: SecretMode,
    pub api_port: u16,
    pub socket: PathBuf,
    pub driver: PathBuf,
}

pub const CASE_IDS: &[&str] = &[
    "bootstrap_healthy",
    "bootstrap_lookup_failure",
    "bootstrap_create_failure",
    "ownership_primary",
    "ownership_after_death",
    "ownership_alias",
    "ocr_cold",
    "ocr_delegate",
    "close_success",
    "edit_wire",
    "close_refusal_retry",
    "close_timeout_retry",
    "close_cancel_retry",
    "menu_success",
    "menu_refusal_retry",
    "menu_timeout_retry",
    "menu_cancel_retry",
    "restart_success",
    "restart_refusal_retry",
    "restart_timeout_retry",
    "restart_cancel_retry",
    "migration_busy_retry",
    "migration_wrong_key",
    "migration_corrupt",
    "migration_future_history",
    "restore_skip",
    "restore_forced_no_key_install",
    "restore_key_failure_resume",
    "backup_purge_restore",
    "backup_failed_target_anchor",
    "backup_unknown_pending_remote",
    "mobile_put_frontier",
    "causal_bootstrap",
    "causal_ownership",
    "causal_edit_barrier",
];

pub fn validate_config(admission: &Admission, config: &Config) -> Result<(), String> {
    if config.schema_version != 1
        || config.run_id != admission.run_id
        || !CASE_IDS.contains(&config.case_id.as_str())
        || config.api_port < 1024
        || !admission.assets.iter().any(|p| p.path == config.driver)
    {
        return Err("runtime identity/case/port/driver refused".into());
    }
    let expected_mode = match config.case_id.as_str() {
        "bootstrap_lookup_failure" | "causal_bootstrap" => SecretMode::LookupFailure,
        "bootstrap_create_failure" => SecretMode::CreateFailure,
        _ => SecretMode::Healthy,
    };
    if config.secret_mode != expected_mode {
        return Err("case/secret mode mismatch refused".into());
    }
    let socket = stage19_single_instance::synthetic_locator::validate(
        &admission.owned_root,
        &admission.run_id.to_string(),
        IDENTIFIER,
    )
    .map_err(str::to_owned)?;
    if config.socket != socket {
        return Err("runtime socket mismatch refused".into());
    }
    Ok(())
}

pub fn validate_env(
    admission: &Admission,
    env: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    let expected=std::collections::BTreeMap::from([
        ("PATH".to_owned(),"/Users/cortexuvula/.local/bin:/opt/homebrew/bin:/Users/cortexuvula/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_owned()),
        ("HOME".to_owned(),admission.owned_root.join("home").to_str().ok_or("HOME encoding")?.to_owned()),
        ("TMPDIR".to_owned(),format!("{}/tmp/",admission.owned_root.display())),
        ("LANG".to_owned(),"en_US.UTF-8".to_owned()),("PYTHONDONTWRITEBYTECODE".to_owned(),"1".to_owned()),
        ("CARGO_INCREMENTAL".to_owned(),"0".to_owned()),
        ("CARGO_TARGET_DIR".to_owned(),"/Users/cortexuvula/.hermes/ops/ferriscribe-db-safety-20261105/stage17/cargo-target".to_owned()),
        ("CARGO_HOME".to_owned(),"/Users/cortexuvula/.cargo".to_owned()),("RUSTUP_HOME".to_owned(),"/Users/cortexuvula/.rustup".to_owned()),
        ("__CF_USER_TEXT_ENCODING".to_owned(),"0x1F5:0x0:0x0".to_owned()),("CI".to_owned(),"1".to_owned()),
    ]);
    if env != &expected {
        return Err("finite native environment/owned roots refused".into());
    }
    Ok(())
}

pub fn policy(admission: &Admission, config: &Config) -> String {
    include_str!("../synthetic_native.sb")
        .replace(
            "@@ROOT@@",
            admission.owned_root.to_str().expect("validated UTF8 root"),
        )
        .replace("@@PORT@@", &config.api_port.to_string())
        .replace(
            "@@MACH@@",
            &format!("stage19.synthetic.{}", admission.run_id),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage19_native_environment_rejects_ambient_and_wrong_fixture_roots() {
        let (_root, adm) = super::super::tests::fixture();
        let mut env=std::collections::BTreeMap::from([
            ("PATH".into(),"/Users/cortexuvula/.local/bin:/opt/homebrew/bin:/Users/cortexuvula/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin".into()),
            ("HOME".into(),adm.owned_root.join("home").to_str().unwrap().into()),
            ("TMPDIR".into(),format!("{}/tmp/",adm.owned_root.display())),
            ("LANG".into(),"en_US.UTF-8".into()),("PYTHONDONTWRITEBYTECODE".into(),"1".into()),
            ("CARGO_INCREMENTAL".into(),"0".into()),
            ("CARGO_TARGET_DIR".into(),"/Users/cortexuvula/.hermes/ops/ferriscribe-db-safety-20261105/stage17/cargo-target".into()),
            ("CARGO_HOME".into(),"/Users/cortexuvula/.cargo".into()),("RUSTUP_HOME".into(),"/Users/cortexuvula/.rustup".into()),
            ("__CF_USER_TEXT_ENCODING".into(),"0x1F5:0x0:0x0".into()),("CI".into(),"1".into()),
        ]);
        assert!(validate_env(&adm, &env).is_ok());
        env.insert(
            "DYLD_INSERT_LIBRARIES".into(),
            "SYNTHETIC_UNAUTHORIZED".into(),
        );
        assert!(
            validate_env(&adm, &env).is_err(),
            "ambient injection must refuse"
        );
        env.remove("DYLD_INSERT_LIBRARIES");
        env.insert("HOME".into(), "/synthetic-sibling/home".into());
        assert!(validate_env(&adm, &env).is_err(), "wrong HOME must refuse");
        env.insert(
            "HOME".into(),
            adm.owned_root.join("home").to_str().unwrap().into(),
        );
        env.remove("TMPDIR");
        assert!(
            validate_env(&adm, &env).is_err(),
            "missing TMPDIR must refuse"
        );
    }
    #[test]
    fn stage19_runtime_config_rejects_identity_driver_case_port_socket_and_secret_mismatch() {
        let (root, adm) = super::super::tests::fixture();
        let mut good = Config {
            schema_version: 1,
            run_id: adm.run_id,
            case_id: "bootstrap_healthy".into(),
            secret_mode: SecretMode::Healthy,
            api_port: 19419,
            socket: root.path().join("s"),
            driver: adm.assets[0].path.clone(),
        };
        // Locator marker is required even for a non-native configuration check.
        std::fs::write(root.path().join(".stage19-run"), adm.run_id.to_string()).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            root.path().join(".stage19-run"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(validate_config(&adm, &good).is_ok());
        good.case_id = "invented_pass".into();
        assert!(
            validate_config(&adm, &good).is_err(),
            "unknown native case must refuse"
        );
        good.case_id = "bootstrap_healthy".into();
        good.run_id = uuid::Uuid::new_v4();
        assert!(
            validate_config(&adm, &good).is_err(),
            "wrong namespace must refuse"
        );
        good.run_id = adm.run_id;
        good.socket = std::path::Path::new("/synthetic-outside/s").into();
        assert!(
            validate_config(&adm, &good).is_err(),
            "outside socket must refuse"
        );
        good.socket = root.path().join("s");
        good.api_port = 0;
        assert!(
            validate_config(&adm, &good).is_err(),
            "wildcard listen must refuse"
        );
        good.api_port = 19419;
        good.driver = root.path().join("unbound-driver");
        assert!(
            validate_config(&adm, &good).is_err(),
            "unpinned driver must refuse"
        );
        good.driver = adm.assets[0].path.clone();
        good.secret_mode = SecretMode::LookupFailure;
        assert!(
            validate_config(&adm, &good).is_err(),
            "mismatched case/key mode must refuse"
        );
    }
}
