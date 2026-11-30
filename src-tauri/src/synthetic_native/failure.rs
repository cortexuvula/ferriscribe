//! Fixed named native assertion relay; never raw errors or a success receipt.
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
#[tauri::command]
pub(crate) fn stage19_native_failure(
    webview: tauri::Webview,
    marker: String,
) -> Result<(), String> {
    let r = super::launch::get();
    if webview.label() != "main"
        || !matches!(
            marker.as_str(),
            "STAGE19_READY_MISMATCH"
                | "STAGE19_BOOTSTRAP_POSTCONDITION_REFUSED"
                | "STAGE19_CLOSE_ONLY_DESCRIPTOR_TASK_LIFETIME_REQUIRED"
                | "STAGE19_NATIVE_OWNER_NOT_HELD"
        )
    {
        return Err("STAGE19_UNRELATED_NATIVE_MARKER_REFUSED".into());
    }
    let body = serde_json::json!({"schema_version":"stage19_native_assertion/v1","pid":std::process::id(),"run_id":r.admission.run_id,"case_id":r.config.case_id,"binary_sha256":r.admission.binary.sha256,"marker":marker,"status":"ASSERTION_FAILED","os_secret_attempts":medical_security::keychain::synthetic_os_attempts()});
    let mut f = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(
            r.admission
                .owned_root
                .join(format!("assertion-failure-{}.json", std::process::id())),
        )
        .map_err(|_| "STAGE19_NATIVE_FAILURE_CREATE")?;
    f.write_all(&serde_json::to_vec(&body).map_err(|_| "STAGE19_NATIVE_FAILURE_ENCODE")?)
        .and_then(|_| f.sync_all())
        .map_err(|_| "STAGE19_NATIVE_FAILURE_SYNC".into())
}
