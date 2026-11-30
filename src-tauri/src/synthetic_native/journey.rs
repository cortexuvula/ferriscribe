//! Finite native journey checkpoints. Expected intent and observed encrypted
//! state are separate; a pre-exit intent is never itself a success verdict.
use serde::{Deserialize, Serialize};
use tauri::Manager;
use uuid::Uuid;
#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Step {
    WireComplete,
    MobileComplete,
    DirtyPrepared,
    RefusalRetained,
    CancelRetained,
    RetryReady,
    ReplacementVerified,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Expected {
    recording_id: Uuid,
    field: String,
    generation: String,
    value_digest: String,
}
#[tauri::command]
pub(crate) fn stage19_driver_checkpoint(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    step: Step,
    expected: Vec<Expected>,
    rendered: bool,
) -> Result<(), String> {
    use std::io::Write;
    if webview.label() != "main" || !rendered || expected.is_empty() || expected.len() > 14 {
        return Err("STAGE19_CHECKPOINT_SCOPE_REFUSED".into());
    }
    let runtime = super::launch::get();
    let state = app.state::<crate::state::AppState>();
    if medical_security::keychain::synthetic_os_attempts() != 0
        || !super::ownership::lease_is_held(&state.data_dir)?
    {
        return Err("STAGE19_CHECKPOINT_ISOLATION_OWNER_REFUSED".into());
    }
    let rows = super::fixtures::RECORDINGS
        .into_iter()
        .map(|id| super::fixtures::read(&state.db, id))
        .collect::<Result<Vec<_>, _>>()?;
    let mut unique = std::collections::HashSet::new();
    for intent in &expected {
        if !unique.insert((intent.recording_id, intent.field.clone()))
            || intent.value_digest.len() != 64
            || !intent
                .value_digest
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err("STAGE19_CHECKPOINT_EXPECTATION_REFUSED".into());
        }
        let generation = intent
            .generation
            .parse::<i64>()
            .map_err(|_| "STAGE19_CHECKPOINT_GENERATION_REFUSED")?;
        if generation < 0 || generation.to_string() != intent.generation {
            return Err("STAGE19_CHECKPOINT_GENERATION_REFUSED".into());
        }
        let row = rows
            .iter()
            .find(|r| r.id == intent.recording_id)
            .ok_or("STAGE19_CHECKPOINT_RECORDING_REFUSED")?;
        let field = row
            .fields
            .iter()
            .find(|f| f.field == intent.field)
            .ok_or("STAGE19_CHECKPOINT_FIELD_REFUSED")?;
        // DirtyPrepared describes future intended text, not a claim it is saved.
        if step != Step::DirtyPrepared
            && (field.generation != intent.generation || field.value_digest != intent.value_digest)
        {
            return Err("STAGE19_NATIVE_ENCRYPTED_DURABLE_VALUE_AND_GENERATION_REQUIRED".into());
        }
    }
    let body=serde_json::to_vec(&serde_json::json!({"schema_version":"stage19_native_checkpoint/v1","step":step,"case_id":runtime.config.case_id,"run_id":runtime.admission.run_id,"layer":"fullApp-wry-ipc-real-sqlcipher","expected":expected,"observed":rows,"database":super::readback::observe(&state.db)?,"rendered":rendered,"os_secret_attempts":medical_security::keychain::synthetic_os_attempts(),"native_binary_sha256":runtime.admission.binary.sha256})).map_err(|_|"STAGE19_CHECKPOINT_SERIALIZE")?;
    let step = serde_json::to_value(step).map_err(|_| "STAGE19_CHECKPOINT_STEP")?;
    let name = step.as_str().ok_or("STAGE19_CHECKPOINT_STEP")?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(
            runtime
                .admission
                .owned_root
                .join(format!("checkpoint-{name}-{}.json", std::process::id())),
        )
        .map_err(|_| "STAGE19_CHECKPOINT_CREATE")?;
    file.write_all(&body)
        .map_err(|_| "STAGE19_CHECKPOINT_WRITE")?;
    file.sync_all().map_err(|_| "STAGE19_CHECKPOINT_SYNC")?;
    Ok(())
}
#[tauri::command]
pub(crate) fn stage19_set_edit_failure(
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
    enabled: bool,
) -> Result<(), String> {
    if webview.label() != "main" || state.data_dir != super::launch::data_dir() {
        return Err("STAGE19_EDIT_FAULT_SCOPE_REFUSED".into());
    }
    let conn = state
        .db
        .conn()
        .map_err(|_| "STAGE19_EDIT_FAULT_CONNECTION")?;
    // A connection-local TEMP trigger would miss pooled workers. Use only
    // the owned encrypted schema; the real writer/rollback path is unchanged.
    let sql = if enabled {
        "CREATE TRIGGER stage19_abort_edit BEFORE UPDATE OF transcript ON recordings BEGIN SELECT RAISE(ABORT,'STAGE19_SYNTHETIC_EDIT_ABORT'); END;"
    } else {
        "DROP TRIGGER IF EXISTS stage19_abort_edit;"
    };
    conn.execute_batch(sql)
        .map_err(|_| "STAGE19_EDIT_FAULT_SCHEMA")?;
    Ok(())
}
