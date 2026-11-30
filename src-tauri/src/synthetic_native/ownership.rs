//! Stage19 synthetic native ownership observations, not a lease substitute.
use serde::Serialize;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
pub struct Delegations {
    ordinary: AtomicUsize,
    ocr: AtomicUsize,
}
impl Delegations {
    pub fn record(&self, ocr: bool) {
        if ocr {
            self.ocr.fetch_add(1, Ordering::SeqCst);
        } else {
            self.ordinary.fetch_add(1, Ordering::SeqCst);
        }
    }
    pub fn counts(&self) -> (usize, usize) {
        (
            self.ordinary.load(Ordering::SeqCst),
            self.ocr.load(Ordering::SeqCst),
        )
    }
}

pub fn lease_is_held(data: &std::path::Path) -> Result<bool, String> {
    match medical_db::ownership::try_acquire_shared(data) {
        Ok(reader) => {
            drop(reader);
            Ok(false)
        }
        Err(medical_db::ownership::OwnershipError::AlreadyHeld) => Ok(true),
        Err(_) => Err("STAGE19_OWNER_PROBE_FAILED".into()),
    }
}

#[derive(Serialize)]
pub(crate) struct OwnerObservation {
    pub app_owner_mode: bool,
    pub actual_lock_contended: bool,
    pub canonical_data_matches: bool,
    pub ordinary_delegations: usize,
    pub ocr_delegations: usize,
    pub os_secret_attempts: usize,
    pub database: super::readback::DatabaseObservation,
}

#[tauri::command]
pub(crate) fn stage19_owner_observe(
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
) -> Result<OwnerObservation, String> {
    if webview.label() != "main" {
        return Err("STAGE19_OWNER_WEBVIEW_REFUSED".into());
    }
    let observation = observe_state(&state)?;
    write_observation(&format!("owner-{}.json", std::process::id()), &observation)?;
    Ok(observation)
}

fn observe_state(state: &crate::state::AppState) -> Result<OwnerObservation, String> {
    let runtime = super::launch::get();
    let (ordinary, ocr) = runtime.delegations.counts();
    Ok(OwnerObservation {
        app_owner_mode: state._data_dir_ownership.mode()
            == medical_db::ownership::LeaseMode::AppOwner,
        actual_lock_contended: lease_is_held(&state.data_dir)?,
        canonical_data_matches: state._data_dir_ownership.canonical_dir()
            == runtime.admission.owned_root.join("data"),
        ordinary_delegations: ordinary,
        ocr_delegations: ocr,
        os_secret_attempts: medical_security::keychain::synthetic_os_attempts(),
        database: super::readback::observe(&state.db)?,
    })
}

fn write_observation(name: &str, observation: &OwnerObservation) -> Result<(), String> {
    use std::io::Write;
    let path = super::launch::get().admission.owned_root.join(name);
    let bytes = serde_json::to_vec(observation).map_err(|_| "STAGE19_OWNER_REPORT_ENCODING")?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| "STAGE19_OWNER_REPORT_CREATE")?;
    file.write_all(&bytes)
        .map_err(|_| "STAGE19_OWNER_REPORT_WRITE")?;
    file.sync_all().map_err(|_| "STAGE19_OWNER_REPORT_SYNC")?;
    Ok(())
}

pub fn record_delegation(app: &tauri::AppHandle, ocr: bool) -> Result<(), String> {
    use tauri::Manager;
    let runtime = super::launch::get();
    runtime.delegations.record(ocr);
    let state = app
        .try_state::<crate::state::AppState>()
        .ok_or("STAGE19_DELEGATION_WITHOUT_OWNER")?;
    let observation = observe_state(&state)?;
    if !observation.app_owner_mode
        || !observation.actual_lock_contended
        || !observation.canonical_data_matches
        || observation.os_secret_attempts != 0
    {
        return Err("STAGE19_DELEGATION_OWNER_LOST".into());
    }
    let (ordinary, ocr) = runtime.delegations.counts();
    write_observation(&format!("delegation-{ordinary}-{ocr}.json"), &observation)
}

pub fn record_startup(ready: bool, cold_delegate: bool) -> Result<(), String> {
    record_snapshot("startup", ready, cold_delegate)
}

pub fn record_ocr_entry() -> Result<(), String> {
    record_snapshot("ocr-entry", false, true)
}

fn record_snapshot(prefix: &str, ready: bool, cold_delegate: bool) -> Result<(), String> {
    use std::io::Write;
    let runtime = super::launch::get();
    let gets = runtime.gets.load(Ordering::SeqCst);
    let sets = runtime.sets.load(Ordering::SeqCst);
    let deletes = runtime.deletes.load(Ordering::SeqCst);
    let owner = runtime.owner.load(Ordering::SeqCst);
    if cold_delegate && (owner || gets != 0 || sets != 0 || deletes != 0) {
        return Err("STAGE19_COLD_DELEGATE_SIDE_EFFECT".into());
    }
    let body = serde_json::to_vec(&serde_json::json!({
        "schema_version":"stage19_native_startup/v1", "run_id":runtime.admission.run_id,
        "pid":std::process::id(),"case_id":runtime.config.case_id,"binary_sha256":runtime.admission.binary.sha256,
        "env_keynames":std::env::vars().map(|(k,_)|k).collect::<std::collections::BTreeSet<_>>(),
        "ready":ready, "owner_before_secret":owner, "cold_delegate":cold_delegate,
        "mock_gets":gets,"mock_sets":sets,"mock_deletes":deletes,
        "os_secret_attempts":medical_security::keychain::synthetic_os_attempts(),
    }))
    .map_err(|_| "STAGE19_STARTUP_REPORT_ENCODING")?;
    let path = runtime
        .admission
        .owned_root
        .join(format!("{prefix}-{}.json", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| "STAGE19_STARTUP_REPORT_CREATE")?;
    file.write_all(&body)
        .map_err(|_| "STAGE19_STARTUP_REPORT_WRITE")?;
    file.sync_all().map_err(|_| "STAGE19_STARTUP_REPORT_SYNC")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage19_owner_probe_requires_actual_lock_not_an_owner_boolean() {
        use medical_db::ownership::{LeaseMode, try_acquire_exclusive};
        let root = tempfile::tempdir().unwrap();
        assert!(!lease_is_held(root.path()).unwrap());
        let lease = try_acquire_exclusive(root.path(), LeaseMode::AppOwner).unwrap();
        assert!(
            lease_is_held(root.path()).unwrap(),
            "STAGE19_ACTUAL_OWNER_LOCK_REQUIRED"
        );
        drop(lease);
        assert!(
            !lease_is_held(root.path()).unwrap(),
            "STAGE19_PROCESS_DEATH_RELEASE_CONTROL"
        );
    }
    #[test]
    fn stage19_actual_callback_observer_keeps_ocr_distinct_from_ordinary() {
        let counter = Delegations::default();
        assert_eq!(counter.counts(), (0, 0));
        counter.record(false);
        counter.record(true);
        counter.record(true);
        assert_eq!(counter.counts(), (1, 2));
    }
}
