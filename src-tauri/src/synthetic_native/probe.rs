//! Feature-only bootstrap observation; no replacement persistence implementation.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapObservation {
    pub ready: bool,
    pub db_exists: bool,
    pub plaintext_header: bool,
    pub sqlcipher_active: bool,
    pub primary_key_present: bool,
    pub os_secret_attempts: usize,
    pub mock_gets: usize,
    pub mock_sets: usize,
    pub rendered_expected_surface: bool,
    pub persistence_ipc_refused: bool,
}

pub fn check_bootstrap(case: &str, observation: &BootstrapObservation) -> Result<(), String> {
    if observation.os_secret_attempts != 0
        || observation.plaintext_header
        || observation.mock_gets == 0
        || !observation.rendered_expected_surface
    {
        return Err("STAGE19_BOOTSTRAP_BOUNDARY_REFUSED".into());
    }
    match case {
        "bootstrap_healthy"
            if observation.ready
                && observation.db_exists
                && observation.sqlcipher_active
                && observation.primary_key_present
                && !observation.persistence_ipc_refused =>
        {
            Ok(())
        }
        "bootstrap_lookup_failure" | "bootstrap_create_failure" | "causal_bootstrap"
            if !observation.ready
                && !observation.db_exists
                && !observation.primary_key_present
                && observation.persistence_ipc_refused =>
        {
            Ok(())
        }
        _ => Err("STAGE19_BOOTSTRAP_POSTCONDITION_REFUSED".into()),
    }
}

fn observe(
    runtime: &super::launch::Runtime,
    db: Option<&medical_db::Database>,
) -> Result<BootstrapObservation, String> {
    use std::io::Read;
    use std::sync::atomic::Ordering;
    let path = runtime.admission.owned_root.join("data/medical.db");
    let db_exists = path.try_exists().map_err(|_| "STAGE19_DB_STAT_FAILED")?;
    let plaintext_header = if db_exists {
        let mut header = [0_u8; 16];
        let mut file = std::fs::File::open(&path).map_err(|_| "STAGE19_DB_HEADER_FAILED")?;
        let n = file
            .read(&mut header)
            .map_err(|_| "STAGE19_DB_HEADER_FAILED")?;
        n == 16 && header == *b"SQLite format 3\0"
    } else {
        false
    };
    let sqlcipher_active = if let Some(db) = db {
        let conn = db.conn().map_err(|_| "STAGE19_DB_CONNECTION_FAILED")?;
        let cipher: String = conn
            .query_row("PRAGMA cipher_version", [], |r| r.get(0))
            .map_err(|_| "STAGE19_CIPHER_PROBE_FAILED")?;
        // Materialize an authoritative payload query, not an index count.
        let mut stmt = conn
            .prepare("SELECT transcript,soap_note,metadata FROM recordings")
            .map_err(|_| "STAGE19_PAYLOAD_PREPARE_FAILED")?;
        let mut rows = stmt.query([]).map_err(|_| "STAGE19_PAYLOAD_QUERY_FAILED")?;
        while let Some(row) = rows.next().map_err(|_| "STAGE19_PAYLOAD_READ_FAILED")? {
            for index in 0..3 {
                let _: Option<String> =
                    row.get(index).map_err(|_| "STAGE19_PAYLOAD_READ_FAILED")?;
            }
        }
        !cipher.is_empty()
    } else {
        false
    };
    Ok(BootstrapObservation {
        ready: db.is_some(),
        db_exists,
        plaintext_header,
        sqlcipher_active,
        primary_key_present: runtime
            .secrets
            .lock()
            .map_err(|_| "STAGE19_SECRET_LOCK_FAILED")?
            .contains_key(medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT),
        os_secret_attempts: medical_security::keychain::synthetic_os_attempts(),
        mock_gets: runtime.gets.load(Ordering::SeqCst),
        mock_sets: runtime.sets.load(Ordering::SeqCst),
        rendered_expected_surface: false,
        persistence_ipc_refused: false,
    })
}

#[tauri::command]
pub fn stage19_observe(
    app: tauri::AppHandle,
    webview: tauri::Webview,
) -> Result<BootstrapObservation, String> {
    use tauri::Manager;
    if webview.label() != "main" {
        return Err("STAGE19_TRUSTED_WEBVIEW_REQUIRED".into());
    }
    let state = app.try_state::<crate::state::AppState>();
    observe(super::launch::get(), state.as_ref().map(|s| s.db.as_ref()))
}

#[tauri::command]
pub fn stage19_finish_bootstrap(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    rendered: bool,
    ipc_refused: bool,
) -> Result<(), String> {
    use std::io::Write;
    let runtime = super::launch::get();
    let mut observation = stage19_observe(app, webview)?;
    observation.rendered_expected_surface = rendered;
    observation.persistence_ipc_refused = ipc_refused;
    check_bootstrap(&runtime.config.case_id, &observation)?;
    // This record certifies ONLY this bootstrap postcondition. It does not
    // stand in for the other native cases, cold admission or stage approval.
    let body = serde_json::to_vec(&serde_json::json!({
        "schema_version": "stage19_bootstrap_native/v1",
        "case_id": runtime.config.case_id,
        "run_id": runtime.admission.run_id,
        "layer": "fullApp-wry-ipc-and-bootstrap-core",
        "observation": observation,
    }))
    .map_err(|_| "STAGE19_REPORT_SERIALIZATION_FAILED")?;
    let path = runtime
        .admission
        .owned_root
        .join(format!("bootstrap-{}.json", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| "STAGE19_REPORT_CREATE_FAILED")?;
    file.write_all(&body)
        .map_err(|_| "STAGE19_REPORT_WRITE_FAILED")?;
    file.sync_all().map_err(|_| "STAGE19_REPORT_SYNC_FAILED")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage19_compiled_context_uses_only_synthetic_identity_and_nonpersistent_windows() {
        // Construct the actual generated Context, without starting WRY or the app.
        let context = crate::app_context();
        let config = context.config();
        assert_eq!(
            config.identifier, "com.ferriscribe.synthetic.db-safety.stage19",
            "STAGE19_COMPILED_SYNTHETIC_IDENTITY_REQUIRED"
        );
        assert_eq!(
            config.product_name.as_deref(),
            Some("FerriScribe Stage19 Synthetic")
        );
        assert!(!config.app.windows.is_empty());
        assert!(
            config.app.windows.iter().all(|window| window.incognito),
            "STAGE19_COMPILED_NONPERSISTENT_WINDOWS_REQUIRED"
        );
        assert_eq!(
            config.app.windows[0].title,
            "FerriScribe · Synthetic Stage19"
        );
        assert!(
            config.app.security.csp.is_some(),
            "STAGE19_COMPILED_CSP_REQUIRED"
        );
        assert!(
            config.build.dev_url.is_none(),
            "STAGE19_COMPILED_DEV_URL_FORBIDDEN"
        );
        let config_json = serde_json::to_value(config).unwrap();
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../../synthetic/tauri.conf.json")).unwrap();
        assert_eq!(
            config_json["app"]["security"]["csp"], expected["app"]["security"]["csp"],
            "STAGE19_COMPILED_EXACT_CSP_REQUIRED"
        );
        assert_eq!(config.app.windows.len(), 1);
        assert_eq!(config.app.windows[0].label, "main");
        let plugins = config_json["plugins"].as_object().unwrap();
        assert!(
            !plugins.contains_key("updater") && !plugins.contains_key("deep-link"),
            "STAGE19_COMPILED_PRODUCTION_PLUGINS_FORBIDDEN"
        );
    }

    #[test]
    fn stage19_compiled_context_is_not_dev_mode() {
        assert!(
            !tauri::is_dev(),
            "STAGE19_COMPILED_CUSTOM_PROTOCOL_REQUIRED"
        );
    }

    #[test]
    fn stage19_compiled_context_embeds_frozen_frontend_assets() {
        use sha2::{Digest, Sha256};
        let context = crate::app_context();
        let assets = context.assets();
        let index = assets
            .get(&"index.html".into())
            .expect("STAGE19_COMPILED_INDEX_ASSET_REQUIRED");
        let html = std::str::from_utf8(&index).unwrap();
        assert!(
            html.contains("id=\"app\""),
            "STAGE19_COMPILED_REAL_APP_REQUIRED"
        );
        let dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../dist");
        let mut compared = 0;
        // Tauri injects CSP/IPC initialization into HTML; the JS/CSS bodies must
        // remain byte-exact. Check the generated asset provider, not config text.
        for (key, _) in assets.iter() {
            let relative = key.as_ref().trim_start_matches('/');
            if relative.ends_with(".js") || relative.ends_with(".css") {
                // iter() exposes compressed storage; get() is the served body.
                let bytes = assets
                    .get(&key.as_ref().into())
                    .expect("STAGE19_COMPILED_SERVED_ASSET_REQUIRED");
                let frozen = std::fs::read(dist.join(relative)).unwrap();
                assert_eq!(
                    Sha256::digest(bytes.as_ref()),
                    Sha256::digest(&frozen),
                    "STAGE19_COMPILED_ASSET_BYTES_MISMATCH: {relative}"
                );
                if relative.starts_with("assets/index-") {
                    assert!(
                        html.contains(relative),
                        "STAGE19_COMPILED_ENTRY_ASSET_REQUIRED"
                    );
                }
                compared += 1;
            }
        }
        assert!(compared >= 2, "STAGE19_COMPILED_JS_AND_CSS_REQUIRED");
    }
    type AssetBodies = std::collections::BTreeMap<String, Vec<u8>>;

    fn stage19_asset_bodies() -> (AssetBodies, AssetBodies) {
        fn collect(root: &std::path::Path, dir: &std::path::Path, out: &mut AssetBodies) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(root, &path, out);
                } else {
                    out.insert(
                        path.strip_prefix(root)
                            .unwrap()
                            .to_str()
                            .unwrap()
                            .replace('\\', "/"),
                        std::fs::read(path).unwrap(),
                    );
                }
            }
        }
        let dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../dist");
        let mut expected = AssetBodies::new();
        collect(&dist, &dist, &mut expected);
        let context = crate::app_context();
        let assets = context.assets();
        let observed = assets
            .iter()
            .map(|(key, _)| {
                let body = assets
                    .get(&key.as_ref().into())
                    .expect("STAGE19_SERVED_BODY_REQUIRED");
                (
                    key.as_ref().trim_start_matches('/').to_owned(),
                    body.into_owned(),
                )
            })
            .collect();
        (expected, observed)
    }

    fn stage19_validate_served_assets(
        expected: &AssetBodies,
        observed: &AssetBodies,
    ) -> Result<(), &'static str> {
        if !expected.keys().eq(observed.keys()) {
            return Err("asset membership differs");
        }
        let html = std::str::from_utf8(observed.get("index.html").ok_or("missing index")?)
            .map_err(|_| "invalid html")?;
        if !html.contains("id=\"app\"") {
            return Err("missing app");
        }
        let mut compared = 0;
        for (key, body) in observed {
            if !key.ends_with(".html") {
                if expected.get(key) != Some(body) {
                    return Err("served bytes differ");
                }
                if key.starts_with("assets/index-")
                    && (key.ends_with(".js") || key.ends_with(".css"))
                    && !html.contains(key)
                {
                    return Err("entry asset differs");
                }
                compared += 1;
            }
        }
        if compared < 2 {
            return Err("missing js/css");
        }
        Ok(())
    }

    #[test]
    fn stage19_compiled_context_asset_membership_and_all_served_bodies_match() {
        let (expected, observed) = stage19_asset_bodies();
        assert_eq!(stage19_validate_served_assets(&expected, &observed), Ok(()));
    }

    #[test]
    fn stage19_compiled_context_asset_missing_member_is_rejected() {
        let (expected, mut observed) = stage19_asset_bodies();
        let key = observed
            .keys()
            .find(|key| key.ends_with(".dic"))
            .unwrap()
            .clone();
        observed.remove(&key);
        assert!(
            stage19_validate_served_assets(&expected, &observed).is_err(),
            "STAGE19_MISSING_ASSET_MUST_REFUSE"
        );
    }

    #[test]
    fn stage19_compiled_context_asset_extra_member_is_rejected() {
        let (expected, mut observed) = stage19_asset_bodies();
        observed.insert("unbound-synthetic.txt".to_owned(), b"synthetic".to_vec());
        assert!(
            stage19_validate_served_assets(&expected, &observed).is_err(),
            "STAGE19_EXTRA_ASSET_MUST_REFUSE"
        );
    }

    #[test]
    fn stage19_compiled_context_asset_non_js_tamper_is_rejected() {
        let (expected, mut observed) = stage19_asset_bodies();
        let key = observed
            .keys()
            .find(|key| key.ends_with(".dic"))
            .unwrap()
            .clone();
        observed.get_mut(&key).unwrap().push(0);
        assert!(
            stage19_validate_served_assets(&expected, &observed).is_err(),
            "STAGE19_NON_JS_TAMPER_MUST_REFUSE"
        );
    }

    #[test]
    fn stage19_compiled_context_asset_js_tamper_is_rejected() {
        let (expected, mut observed) = stage19_asset_bodies();
        let key = observed
            .keys()
            .find(|key| key.ends_with(".js"))
            .unwrap()
            .clone();
        observed.get_mut(&key).unwrap().push(0);
        assert!(
            stage19_validate_served_assets(&expected, &observed).is_err(),
            "STAGE19_JS_TAMPER_MUST_REFUSE"
        );
    }

    #[test]
    fn stage19_native_webview_requires_nonpersistent_data_store() {
        let config = serde_json::to_value(crate::app_context().config()).unwrap();
        let windows = config["app"]["windows"].as_array().unwrap();
        assert!(!windows.is_empty());
        assert!(
            windows.iter().all(|w| w["incognito"] == true),
            "STAGE19_NONPERSISTENT_WEBVIEW_REQUIRED"
        );
    }

    #[test]
    fn stage19_bootstrap_observer_rejects_plaintext_minted_key_missing_ui_and_false_healthy() {
        let failure = BootstrapObservation {
            ready: false,
            db_exists: false,
            plaintext_header: false,
            sqlcipher_active: false,
            primary_key_present: false,
            os_secret_attempts: 0,
            mock_gets: 1,
            mock_sets: 0,
            rendered_expected_surface: true,
            persistence_ipc_refused: true,
        };
        assert!(check_bootstrap("bootstrap_lookup_failure", &failure).is_ok());
        let mut bad = failure.clone();
        bad.plaintext_header = true;
        assert!(
            check_bootstrap("bootstrap_lookup_failure", &bad).is_err(),
            "STAGE19_NO_PLAINTEXT_FALLBACK"
        );
        let mut bad = failure.clone();
        bad.primary_key_present = true;
        assert!(check_bootstrap("bootstrap_lookup_failure", &bad).is_err());
        let mut bad = failure.clone();
        bad.rendered_expected_surface = false;
        assert!(check_bootstrap("bootstrap_lookup_failure", &bad).is_err());
        let mut bad = failure.clone();
        bad.persistence_ipc_refused = false;
        assert!(check_bootstrap("bootstrap_lookup_failure", &bad).is_err());
        let mut bad = failure.clone();
        bad.os_secret_attempts = 1;
        assert!(check_bootstrap("bootstrap_lookup_failure", &bad).is_err());
        assert!(check_bootstrap("bootstrap_healthy", &failure).is_err());
        assert!(check_bootstrap("invented_case", &failure).is_err());
        let healthy = BootstrapObservation {
            ready: true,
            db_exists: true,
            plaintext_header: false,
            sqlcipher_active: true,
            primary_key_present: true,
            os_secret_attempts: 0,
            mock_gets: 1,
            mock_sets: 0,
            rendered_expected_surface: true,
            persistence_ipc_refused: false,
        };
        assert!(check_bootstrap("bootstrap_healthy", &healthy).is_ok());
        let mut bad = healthy;
        bad.sqlcipher_active = false;
        assert!(check_bootstrap("bootstrap_healthy", &bad).is_err());
    }
}
