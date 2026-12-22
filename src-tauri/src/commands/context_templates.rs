use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;
use tracing::{info, instrument};

use medical_core::error::{AppError, AppResult};
use medical_core::types::settings::ContextTemplate;
use medical_db::settings::SettingsRepo;

use crate::state::{self, AppState};
use crate::templates_remote::TemplatesRemote;

/// Returns `Some((conn, bearer))` when this client is paired with an office
/// server that exposes the templates API. Context-templates commands route
/// through HTTP in that case; otherwise they operate on local SettingsRepo.
/// Reads pairing metadata and bearer through `pairing_cache` to avoid
/// redundant disk reads and keychain IPC on repeated calls.
async fn paired_templates_target(
    pairing_cache: &Arc<state::PairingCache>,
) -> Option<(crate::commands::sharing::PairedConnection, String)> {
    let conn = pairing_cache.load_paired_connection().await?;
    conn.ports.vocab?;
    let bearer = pairing_cache.load_sharing_bearer().await?;
    Some((conn, bearer))
}

/// Sort templates alphabetically by name (case-insensitive).
pub fn sort_templates(templates: &mut [ContextTemplate]) {
    templates.sort_by_key(|a| a.name.to_lowercase());
}

/// Insert or replace a template in-place.  Case-sensitive name match.
/// The vec is re-sorted afterwards.
pub fn upsert_into(
    templates: &mut Vec<ContextTemplate>,
    name: String,
    body: String,
) -> ContextTemplate {
    let entry = ContextTemplate {
        name: name.clone(),
        body: body.clone(),
    };
    if let Some(existing) = templates.iter_mut().find(|t| t.name == name) {
        existing.body = body;
    } else {
        templates.push(entry.clone());
    }
    sort_templates(templates);
    entry
}

/// Rename a template.  Errors if `old_name` does not exist, or if `new_name`
/// is different and already exists.
pub fn rename_in(
    templates: &mut [ContextTemplate],
    old_name: &str,
    new_name: String,
) -> AppResult<ContextTemplate> {
    if old_name == new_name {
        return templates
            .iter()
            .find(|t| t.name == old_name)
            .cloned()
            .ok_or_else(|| AppError::Config(format!("Template '{old_name}' not found")));
    }
    if templates.iter().any(|t| t.name == new_name) {
        return Err(AppError::Config(format!(
            "A template named '{new_name}' already exists"
        )));
    }
    let idx = templates
        .iter()
        .position(|t| t.name == old_name)
        .ok_or_else(|| AppError::Config(format!("Template '{old_name}' not found")))?;
    templates[idx].name = new_name;
    let renamed = templates[idx].clone();
    sort_templates(templates);
    Ok(renamed)
}

/// Remove a template by name.
pub fn delete_in(templates: &mut Vec<ContextTemplate>, name: &str) -> AppResult<()> {
    let idx = templates
        .iter()
        .position(|t| t.name == name)
        .ok_or_else(|| AppError::Config(format!("Template '{name}' not found")))?;
    templates.remove(idx);
    Ok(())
}

/// Accepted JSON shapes for import.  Tried in order; the first match wins.
#[derive(Deserialize)]
#[serde(untagged)]
enum ImportShape {
    /// { "custom_context_templates": { "Name": "body", ... } }
    Wrapped {
        custom_context_templates: BTreeMap<String, String>,
    },
    /// Bare array of objects
    BareArray(Vec<ContextTemplate>),
    /// Bare { "Name": "body", ... } dict
    BareDict(BTreeMap<String, String>),
}

/// Parse any accepted JSON shape into a list of templates.
pub fn parse_import_json(content: &str) -> AppResult<Vec<ContextTemplate>> {
    let shape: ImportShape = serde_json::from_str(content)?;
    Ok(match shape {
        ImportShape::Wrapped {
            custom_context_templates,
        } => custom_context_templates
            .into_iter()
            .map(|(name, body)| ContextTemplate { name, body })
            .collect(),
        ImportShape::BareArray(list) => list,
        ImportShape::BareDict(map) => map
            .into_iter()
            .map(|(name, body)| ContextTemplate { name, body })
            .collect(),
    })
}

/// Apply imported entries into an existing template list.  Skips empty-name
/// or empty-body entries.  Existing names are overwritten (upsert).  Returns
/// the count actually applied.
pub fn apply_import(templates: &mut Vec<ContextTemplate>, imported: Vec<ContextTemplate>) -> u32 {
    let mut count = 0u32;
    for entry in imported {
        let name = entry.name.trim().to_string();
        let body = entry.body.trim().to_string();
        if name.is_empty() || body.is_empty() {
            continue;
        }
        upsert_into(templates, name, body);
        count += 1;
    }
    count
}

/// Serialise templates to the canonical wrapped JSON form used for export.
pub fn export_json(templates: &[ContextTemplate]) -> AppResult<String> {
    let map: BTreeMap<&str, &str> = templates
        .iter()
        .map(|t| (t.name.as_str(), t.body.as_str()))
        .collect();
    let json = serde_json::to_string_pretty(&serde_json::json!({
        "custom_context_templates": map,
    }))?;
    Ok(json)
}

/// Load `AppConfig` from the DB on a blocking worker (see
/// [`crate::commands::load_app_config`]).
async fn load_config(
    db: &Arc<medical_db::Database>,
) -> AppResult<medical_core::types::settings::AppConfig> {
    crate::commands::load_app_config(db, "context template").await
}

/// Hold the shared boundary from the fresh read through the synchronous write.
/// The blocking worker owns the guard, including if the IPC caller is cancelled.
pub(crate) async fn mutate_local_config<T, F>(
    db: &Arc<medical_db::Database>,
    edit: F,
) -> AppResult<T>
where
    T: Send + 'static,
    F: FnOnce(&mut medical_core::types::settings::AppConfig) -> AppResult<T> + Send + 'static,
{
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    let db = Arc::clone(db);
    tokio::task::spawn_blocking(move || {
        let _mutation = mutation;
        let conn = db.conn()?;
        let mut config = SettingsRepo::load_config(&conn)?;
        config.migrate();
        let result = edit(&mut config)?;
        SettingsRepo::save_config(&conn, &config)?;
        Ok(result)
    })
    .await
    .map_err(crate::commands::join_err)?
}

#[tauri::command]
pub async fn list_context_templates(
    state: tauri::State<'_, AppState>,
) -> AppResult<Vec<ContextTemplate>> {
    if let Some((conn, bearer)) = paired_templates_target(&state.pairing_cache).await {
        let remote = TemplatesRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired templates target unavailable".into()))?;
        return remote.list().await;
    }
    let config = load_config(&state.db).await?;
    let mut templates = config.custom_context_templates;
    sort_templates(&mut templates);
    Ok(templates)
}

#[tauri::command]
pub async fn upsert_context_template(
    state: tauri::State<'_, AppState>,
    name: String,
    body: String,
) -> AppResult<ContextTemplate> {
    let name = name.trim().to_string();
    let body = body.trim().to_string();
    if name.is_empty() {
        return Err(AppError::Config(
            "Template name cannot be empty".to_string(),
        ));
    }
    if body.is_empty() {
        return Err(AppError::Config(
            "Template body cannot be empty".to_string(),
        ));
    }
    if let Some((conn, bearer)) = paired_templates_target(&state.pairing_cache).await {
        let remote = TemplatesRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired templates target unavailable".into()))?;
        let entry = remote.upsert(&name, &body).await?;
        info!(
            name_len = entry.name.chars().count(),
            "Upserted context template (remote)"
        );
        return Ok(entry);
    }
    let result = mutate_local_config(&state.db, move |config| {
        Ok(upsert_into(
            &mut config.custom_context_templates,
            name,
            body,
        ))
    })
    .await?;
    info!(
        name_len = result.name.chars().count(),
        "Upserted context template"
    );
    Ok(result)
}

#[tauri::command]
pub async fn rename_context_template(
    state: tauri::State<'_, AppState>,
    old_name: String,
    new_name: String,
) -> AppResult<ContextTemplate> {
    let new_name = new_name.trim().to_string();
    if new_name.is_empty() {
        return Err(AppError::Config(
            "Template name cannot be empty".to_string(),
        ));
    }
    if let Some((conn, bearer)) = paired_templates_target(&state.pairing_cache).await {
        let remote = TemplatesRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired templates target unavailable".into()))?;
        let entry = remote.rename(&old_name, &new_name).await?;
        info!(
            name_len = entry.name.chars().count(),
            "Renamed context template (remote)"
        );
        return Ok(entry);
    }
    let result = mutate_local_config(&state.db, move |config| {
        rename_in(&mut config.custom_context_templates, &old_name, new_name)
    })
    .await?;
    info!(
        name_len = result.name.chars().count(),
        "Renamed context template"
    );
    Ok(result)
}

#[tauri::command]
pub async fn delete_context_template(
    state: tauri::State<'_, AppState>,
    name: String,
) -> AppResult<()> {
    if let Some((conn, bearer)) = paired_templates_target(&state.pairing_cache).await {
        let remote = TemplatesRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired templates target unavailable".into()))?;
        remote.delete(&name).await?;
        info!("Deleted context template (remote)");
        return Ok(());
    }
    mutate_local_config(&state.db, move |config| {
        delete_in(&mut config.custom_context_templates, &name)
    })
    .await?;
    info!("Deleted context template");
    Ok(())
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn import_context_templates_json(
    state: tauri::State<'_, AppState>,
    file_path: String,
) -> AppResult<u32> {
    let file_path = crate::commands::validate_user_path(&file_path)?;
    let content = tokio::fs::read_to_string(&file_path).await?;
    let imported = parse_import_json(&content)?;
    if let Some((conn, bearer)) = paired_templates_target(&state.pairing_cache).await {
        let remote = TemplatesRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired templates target unavailable".into()))?;
        let mut count = 0u32;
        for entry in imported {
            let name = entry.name.trim();
            let body = entry.body.trim();
            if name.is_empty() || body.is_empty() {
                continue;
            }
            remote.upsert(name, body).await?;
            count += 1;
        }
        info!(count, path = %file_path.display(), "Imported context templates (remote)");
        return Ok(count);
    }
    let count = mutate_local_config(&state.db, move |config| {
        Ok(apply_import(&mut config.custom_context_templates, imported))
    })
    .await?;
    info!(count, path = %file_path.display(), "Imported context templates");
    Ok(count)
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn export_context_templates_json(
    state: tauri::State<'_, AppState>,
    file_path: String,
) -> AppResult<u32> {
    let file_path = crate::commands::validate_user_path(&file_path)?;
    let templates: Vec<ContextTemplate> =
        if let Some((conn, bearer)) = paired_templates_target(&state.pairing_cache).await {
            let remote = TemplatesRemote::from(&conn, Some(bearer), state.http_client.clone())
                .ok_or_else(|| AppError::Other("paired templates target unavailable".into()))?;
            remote.list().await?
        } else {
            let config = load_config(&state.db).await?;
            config.custom_context_templates
        };
    let count = templates.len() as u32;
    let json = export_json(&templates)?;
    tokio::fs::write(&file_path, json).await?;
    info!(count, path = %file_path.display(), "Exported context templates");
    Ok(count)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn local_upsert_and_switch_delete_preserve_both_changes() {
        use crate::commands::{
            generation::test_helpers::build_test_state_with_recording, models::delete_cohere_model,
            settings::save_settings_config,
        };
        use medical_core::types::settings::{AppConfig, LocalSttEngine};
        let data = tempfile::tempdir().unwrap();
        let config = AppConfig {
            local_stt_engine: LocalSttEngine::Cohere,
            ..AppConfig::default()
        };
        let (mut state, _) = build_test_state_with_recording(config.clone(), "synthetic").await;
        state.data_dir = data.path().to_owned();
        let state = std::sync::Arc::new(state);
        let a = medical_stt_providers::models::cohere_model_path(data.path(), &config.cohere_model)
            .unwrap();
        std::fs::create_dir_all(&a).unwrap();
        assert!(
            delete_cohere_model(&state, &config.cohere_model)
                .await
                .is_err()
        );
        assert!(a.exists(), "selected A must not be deleted");
        let (captured, ready) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let db = state.db.clone();
        let upsert = tokio::spawn(async move {
            super::mutate_local_config(&db, move |config| {
                assert_eq!(config.cohere_model, "cohere-transcribe-2.0");
                let entry = super::upsert_into(
                    &mut config.custom_context_templates,
                    "Synthetic".into(),
                    "Synthetic body".into(),
                );
                captured.send(()).unwrap();
                paused
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                Ok(entry)
            })
            .await
        });
        ready.await.unwrap(); // template writer has loaded A and holds the boundary
        let mut b = config.clone();
        b.cohere_model = "cohere-transcribe-2.0-nano".into();
        let writer_state = state.clone();
        let (attempt, attempted) = tokio::sync::oneshot::channel();
        let switch = tokio::spawn(async move {
            attempt.send(()).unwrap();
            save_settings_config(&writer_state, &b, None).await.unwrap();
            delete_cohere_model(&writer_state, "cohere-transcribe-2.0")
                .await
                .unwrap();
        });
        attempted.await.unwrap();
        assert!(a.exists());
        assert!(
            !switch.is_finished(),
            "model switch must wait for the template writer"
        );
        resume.send(()).unwrap();
        upsert.await.unwrap().unwrap();
        switch.await.unwrap();
        let saved = super::load_config(&state.db).await.unwrap();
        assert_eq!(saved.cohere_model, "cohere-transcribe-2.0-nano");
        assert!(
            saved
                .custom_context_templates
                .iter()
                .any(|entry| entry.name == "Synthetic")
        );
        assert!(!a.exists());
    }

    use super::*;

    fn sample() -> Vec<ContextTemplate> {
        vec![
            ContextTemplate {
                name: "Follow-up".into(),
                body: "Follow-up visit.".into(),
            },
            ContextTemplate {
                name: "Telehealth".into(),
                body: "Video consult.".into(),
            },
        ]
    }

    #[test]
    fn sort_is_case_insensitive_alphabetical() {
        let mut v = vec![
            ContextTemplate {
                name: "zebra".into(),
                body: "z".into(),
            },
            ContextTemplate {
                name: "Apple".into(),
                body: "a".into(),
            },
            ContextTemplate {
                name: "banana".into(),
                body: "b".into(),
            },
        ];
        sort_templates(&mut v);
        assert_eq!(v[0].name, "Apple");
        assert_eq!(v[1].name, "banana");
        assert_eq!(v[2].name, "zebra");
    }

    #[test]
    fn upsert_inserts_new() {
        let mut v = Vec::new();
        let result = upsert_into(&mut v, "New".into(), "body".into());
        assert_eq!(result.name, "New");
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn upsert_replaces_existing_body() {
        let mut v = sample();
        upsert_into(&mut v, "Follow-up".into(), "updated body".into());
        assert_eq!(v.len(), 2);
        let fu = v.iter().find(|t| t.name == "Follow-up").unwrap();
        assert_eq!(fu.body, "updated body");
    }

    #[test]
    fn rename_changes_name_and_re_sorts() {
        let mut v = sample();
        let renamed = rename_in(&mut v, "Follow-up", "Zebra-visit".into()).unwrap();
        assert_eq!(renamed.name, "Zebra-visit");
        assert_eq!(v.last().unwrap().name, "Zebra-visit");
    }

    #[test]
    fn rename_to_existing_name_errors() {
        let mut v = sample();
        let err = rename_in(&mut v, "Follow-up", "Telehealth".into()).unwrap_err();
        assert!(err.to_string().contains("already exists"));
    }

    #[test]
    fn rename_identity_returns_template() {
        let mut v = sample();
        let r = rename_in(&mut v, "Follow-up", "Follow-up".into()).unwrap();
        assert_eq!(r.name, "Follow-up");
    }

    #[test]
    fn rename_missing_errors() {
        let mut v = sample();
        let err = rename_in(&mut v, "Missing", "Other".into()).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn delete_removes_entry() {
        let mut v = sample();
        delete_in(&mut v, "Follow-up").unwrap();
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn delete_missing_errors() {
        let mut v = Vec::new();
        assert!(delete_in(&mut v, "Missing").is_err());
    }

    #[test]
    fn parse_wrapped_json() {
        let json = r#"{"custom_context_templates": {"A": "body A", "B": "body B"}}"#;
        let parsed = parse_import_json(json).unwrap();
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn parse_bare_dict() {
        let json = r#"{"A": "body A", "B": "body B"}"#;
        let parsed = parse_import_json(json).unwrap();
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn parse_bare_array() {
        let json = r#"[{"name": "A", "body": "body A"}, {"name": "B", "body": "body B"}]"#;
        let parsed = parse_import_json(json).unwrap();
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn parse_invalid_errors() {
        assert!(parse_import_json("not json").is_err());
    }

    #[test]
    fn apply_import_skips_empty_and_trims() {
        let mut v: Vec<ContextTemplate> = Vec::new();
        let imported = vec![
            ContextTemplate {
                name: "  Keep  ".into(),
                body: "  yes  ".into(),
            },
            ContextTemplate {
                name: "".into(),
                body: "skip".into(),
            },
            ContextTemplate {
                name: "skip".into(),
                body: "".into(),
            },
        ];
        let count = apply_import(&mut v, imported);
        assert_eq!(count, 1);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].name, "Keep");
        assert_eq!(v[0].body, "yes");
    }

    #[test]
    fn apply_import_upserts_existing() {
        let mut v = sample();
        let imported = vec![ContextTemplate {
            name: "Follow-up".into(),
            body: "new body".into(),
        }];
        let count = apply_import(&mut v, imported);
        assert_eq!(count, 1);
        assert_eq!(v.len(), 2);
        let fu = v.iter().find(|t| t.name == "Follow-up").unwrap();
        assert_eq!(fu.body, "new body");
    }

    #[test]
    fn export_produces_wrapped_form_and_round_trips() {
        let v = sample();
        let json = export_json(&v).expect("serialize");
        assert!(json.contains("custom_context_templates"));
        let reparsed = parse_import_json(&json).unwrap();
        assert_eq!(reparsed.len(), 2);
    }

    #[tokio::test]
    async fn paired_templates_target_short_circuits_unpaired_without_keychain_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingStringProvider {
            reads: Arc<AtomicUsize>,
        }
        impl medical_security::keychain::StringSecretProvider for CountingStringProvider {
            fn get_string(
                &self,
                _account: &str,
            ) -> medical_security::keychain::KeychainResult<Option<String>> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some("tok".into()))
            }
            fn set_string(
                &self,
                _account: &str,
                _secret: &str,
            ) -> medical_security::keychain::KeychainResult<()> {
                Ok(())
            }
            fn delete_string(
                &self,
                _account: &str,
            ) -> medical_security::keychain::KeychainResult<()> {
                Ok(())
            }
        }

        struct ClearOnDrop;
        impl Drop for ClearOnDrop {
            fn drop(&mut self) {
                medical_security::keychain::clear_test_string_provider();
            }
        }

        let _app_data_guard = crate::commands::sharing::test_app_data_guard().await;
        let reads = Arc::new(AtomicUsize::new(0));
        medical_security::keychain::set_test_string_provider(CountingStringProvider {
            reads: Arc::clone(&reads),
        });
        let _clear = ClearOnDrop;

        let cache = Arc::new(state::PairingCache::new());
        // No pairing file in isolated test app-data dir -> returns None without keychain read.
        assert!(paired_templates_target(&cache).await.is_none());
        assert_eq!(reads.load(Ordering::SeqCst), 0);
    }
}
