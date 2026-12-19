use std::sync::Arc;

use chrono::Utc;
use serde::Deserialize;
use tracing::{info, instrument};
use uuid::Uuid;

use medical_core::error::{AppError, AppResult};
use medical_core::types::vocabulary::{CorrectionResult, VocabularyCategory, VocabularyEntry};
use medical_db::vocabulary::VocabularyRepo;
use medical_processing::vocabulary_corrector;

use crate::state::{self, AppState};
use crate::vocab_remote::{UpsertBody as RemoteUpsert, VocabRemote};

/// Returns `Some((conn, bearer))` when this client is paired with an office
/// server that advertised a vocab CRUD API. Vocabulary commands route
/// through HTTP in that case; otherwise they operate on the local SQLite
/// repo. Reads pairing metadata and bearer through `pairing_cache` to avoid
/// redundant disk reads and keychain IPC on repeated calls.
async fn paired_vocab_target(
    pairing_cache: &Arc<state::PairingCache>,
) -> Option<(crate::commands::sharing::PairedConnection, String)> {
    let conn = pairing_cache.load_paired_connection().await?;
    conn.ports.vocab?;
    let bearer = pairing_cache.load_sharing_bearer().await?;
    Some((conn, bearer))
}

/// List vocabulary entries, optionally filtered by category.
///
/// When this machine is paired with an office server, routes through the
/// server's HTTP API instead of the local SQLite repo.
#[tauri::command]
pub async fn list_vocabulary_entries(
    state: tauri::State<'_, AppState>,
    category: Option<String>,
) -> AppResult<Vec<VocabularyEntry>> {
    if let Some((conn, bearer)) = paired_vocab_target(&state.pairing_cache).await {
        let remote = VocabRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired vocab target unavailable".into()))?;
        return remote.list(category.as_deref()).await;
    }
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        match category {
            Some(cat) => {
                let cat = VocabularyCategory::from_str(&cat);
                VocabularyRepo::list_by_category(&conn, &cat).map_err(AppError::from)
            }
            None => VocabularyRepo::list_all(&conn).map_err(AppError::from),
        }
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Add a new vocabulary correction entry.
///
/// When paired with an office server, the entry is created on the server
/// (which becomes the canonical source of truth). Otherwise it's inserted
/// into the local SQLite database.
#[tauri::command]
pub async fn add_vocabulary_entry(
    state: tauri::State<'_, AppState>,
    find_text: String,
    replacement: String,
    category: Option<String>,
    case_sensitive: Option<bool>,
    priority: Option<i32>,
    enabled: Option<bool>,
) -> AppResult<VocabularyEntry> {
    if let Some((conn, bearer)) = paired_vocab_target(&state.pairing_cache).await {
        let remote = VocabRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired vocab target unavailable".into()))?;
        let body = RemoteUpsert {
            find_text,
            replacement,
            category,
            case_sensitive,
            priority,
            enabled,
        };
        let entry = remote.insert(&body).await?;
        info!("Vocabulary entry added (remote)");
        return Ok(entry);
    }
    let now = Utc::now();
    let entry = VocabularyEntry {
        id: Uuid::new_v4(),
        find_text,
        replacement,
        category: VocabularyCategory::from_str(&category.unwrap_or_default()),
        case_sensitive: case_sensitive.unwrap_or(false),
        priority: priority.unwrap_or(0),
        enabled: enabled.unwrap_or(true),
        created_at: now,
        updated_at: now,
    };
    let db = Arc::clone(&state.db);
    let entry_clone = entry.clone();
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        VocabularyRepo::insert(&conn, &entry_clone).map_err(|e| {
            // A duplicate find_text trips the unique index; surface it as a
            // plain, actionable message instead of the raw constraint text.
            // The entry text stays out of logs (PHI guard below) and is only
            // echoed back to the user who typed it.
            if e.is_unique_violation() {
                AppError::Config(format!(
                    "A vocabulary entry for \"{}\" already exists. Edit the existing entry instead.",
                    entry_clone.find_text
                ))
            } else {
                AppError::from(e)
            }
        })
    })
    .await
    .map_err(crate::commands::join_err)??;
    // PHI guard: do not log find_text/replacement — vocabulary entries may
    // contain patient-specific medication/dosage text (AGENTS.md line 6).
    info!("Vocabulary entry added");
    Ok(entry)
}

/// Update an existing vocabulary entry by UUID.
///
/// When paired with an office server, routes through the server's HTTP API.
#[tauri::command]
#[allow(clippy::too_many_arguments)] // Tauri IPC: each field is named on the JS side.
pub async fn update_vocabulary_entry(
    state: tauri::State<'_, AppState>,
    id: String,
    find_text: String,
    replacement: String,
    category: Option<String>,
    case_sensitive: Option<bool>,
    priority: Option<i32>,
    enabled: Option<bool>,
) -> AppResult<VocabularyEntry> {
    let uuid = Uuid::parse_str(&id).map_err(|e| AppError::Other(format!("Invalid ID: {e}")))?;
    if let Some((conn, bearer)) = paired_vocab_target(&state.pairing_cache).await {
        let remote = VocabRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired vocab target unavailable".into()))?;
        let body = RemoteUpsert {
            find_text,
            replacement,
            category,
            case_sensitive,
            priority,
            enabled,
        };
        return remote.update(uuid, &body).await;
    }
    let db = Arc::clone(&state.db);
    let entry = tokio::task::spawn_blocking(move || -> medical_db::DbResult<VocabularyEntry> {
        let conn = db.conn()?;
        let tx = medical_db::unchecked_transaction_immediate(&conn)?;
        let existing = VocabularyRepo::get_by_id(&tx, &uuid)?;
        let entry = VocabularyEntry {
            id: existing.id,
            find_text,
            replacement,
            category: VocabularyCategory::from_str(
                &category.unwrap_or_else(|| existing.category.as_str().to_string()),
            ),
            case_sensitive: case_sensitive.unwrap_or(existing.case_sensitive),
            priority: priority.unwrap_or(existing.priority),
            enabled: enabled.unwrap_or(existing.enabled),
            created_at: existing.created_at,
            updated_at: Utc::now(),
        };
        VocabularyRepo::update(&tx, &entry)?;
        tx.commit()?;
        Ok(entry)
    })
    .await
    .map_err(crate::commands::join_err)?
    .map_err(AppError::from)?;
    Ok(entry)
}

/// Delete a single vocabulary entry by UUID.
#[tauri::command]
pub async fn delete_vocabulary_entry(
    state: tauri::State<'_, AppState>,
    id: String,
) -> AppResult<()> {
    let uuid = Uuid::parse_str(&id).map_err(|e| AppError::Other(format!("Invalid ID: {e}")))?;
    if let Some((conn, bearer)) = paired_vocab_target(&state.pairing_cache).await {
        let remote = VocabRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired vocab target unavailable".into()))?;
        return remote.delete(uuid).await;
    }
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        VocabularyRepo::delete(&conn, &uuid).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Delete all vocabulary entries.
#[tauri::command]
pub async fn delete_all_vocabulary_entries(state: tauri::State<'_, AppState>) -> AppResult<u32> {
    if let Some((conn, bearer)) = paired_vocab_target(&state.pairing_cache).await {
        let remote = VocabRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired vocab target unavailable".into()))?;
        return remote.delete_all().await;
    }
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        VocabularyRepo::delete_all(&conn).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Get vocabulary counts as `(total, enabled)`.
#[tauri::command]
pub async fn get_vocabulary_count(state: tauri::State<'_, AppState>) -> AppResult<(u32, u32)> {
    if let Some((conn, bearer)) = paired_vocab_target(&state.pairing_cache).await {
        let remote = VocabRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired vocab target unavailable".into()))?;
        return remote.count().await;
    }
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        VocabularyRepo::count(&conn).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Import vocabulary entries from a JSON file.
///
/// Accepts either a bare array or a `{ "corrections": [...] }` wrapper.
/// Returns the number of entries imported.
#[tauri::command]
#[instrument(skip(state, file_path))]
pub async fn import_vocabulary_json(
    state: tauri::State<'_, AppState>,
    file_path: String,
) -> AppResult<u32> {
    let file_path = crate::commands::validate_user_path(&file_path)?;
    let content = tokio::fs::read_to_string(&file_path).await?;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ImportFile {
        Wrapped { corrections: Vec<ImportEntry> },
        Bare(Vec<ImportEntry>),
    }
    #[derive(Deserialize)]
    struct ImportEntry {
        find_text: String,
        replacement: String,
        #[serde(default)]
        category: Option<String>,
        #[serde(default)]
        case_sensitive: Option<bool>,
        #[serde(default)]
        priority: Option<i32>,
        #[serde(default)]
        enabled: Option<bool>,
    }

    let data: ImportFile = serde_json::from_str(&content)?;
    let corrections = match data {
        ImportFile::Wrapped { corrections } => corrections,
        ImportFile::Bare(list) => list,
    };

    let now = Utc::now();
    let entries: Vec<VocabularyEntry> = corrections
        .into_iter()
        .filter(|e| !e.find_text.trim().is_empty() && !e.replacement.trim().is_empty())
        .map(|e| VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: e.find_text.trim().to_string(),
            replacement: e.replacement.trim().to_string(),
            category: VocabularyCategory::from_str(&e.category.unwrap_or_default()),
            case_sensitive: e.case_sensitive.unwrap_or(false),
            priority: e.priority.unwrap_or(0),
            enabled: e.enabled.unwrap_or(true),
            created_at: now,
            updated_at: now,
        })
        .collect();

    let count = entries.len() as u32;
    if let Some((conn, bearer)) = paired_vocab_target(&state.pairing_cache).await {
        let remote = VocabRemote::from(&conn, Some(bearer), state.http_client.clone())
            .ok_or_else(|| AppError::Other("paired vocab target unavailable".into()))?;
        for entry in &entries {
            let body = RemoteUpsert {
                find_text: entry.find_text.clone(),
                replacement: entry.replacement.clone(),
                category: Some(entry.category.as_str().to_string()),
                case_sensitive: Some(entry.case_sensitive),
                priority: Some(entry.priority),
                enabled: Some(entry.enabled),
            };
            remote.upsert(&body).await?;
        }
        info!(count, "Imported vocabulary entries (remote)");
        return Ok(count);
    }
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        VocabularyRepo::bulk_upsert(&conn, &entries)?;
        Ok::<_, AppError>(())
    })
    .await
    .map_err(crate::commands::join_err)??;

    info!(count, "Imported vocabulary entries");
    Ok(count)
}

/// Export all vocabulary entries to a JSON file.
///
/// Writes a `{ "version": "1.0", "corrections": [...] }` document.
/// Returns the number of entries exported.
#[tauri::command]
#[instrument(skip(state, file_path))]
pub async fn export_vocabulary_json(
    state: tauri::State<'_, AppState>,
    file_path: String,
) -> AppResult<u32> {
    let file_path = crate::commands::validate_user_path(&file_path)?;
    let entries: Vec<VocabularyEntry> =
        if let Some((conn, bearer)) = paired_vocab_target(&state.pairing_cache).await {
            let remote = VocabRemote::from(&conn, Some(bearer), state.http_client.clone())
                .ok_or_else(|| AppError::Other("paired vocab target unavailable".into()))?;
            remote.list(None).await?
        } else {
            let db = Arc::clone(&state.db);
            tokio::task::spawn_blocking(move || {
                let conn = db.conn()?;
                VocabularyRepo::list_all(&conn).map_err(AppError::from)
            })
            .await
            .map_err(crate::commands::join_err)??
        };

    let count = entries.len() as u32;
    let export = serde_json::json!({
        "version": "1.0",
        "corrections": entries.iter().map(|e| serde_json::json!({
            "find_text": e.find_text,
            "replacement": e.replacement,
            "category": e.category.as_str(),
            "case_sensitive": e.case_sensitive,
            "priority": e.priority,
            "enabled": e.enabled,
        })).collect::<Vec<_>>()
    });

    let json = serde_json::to_string_pretty(&export)?;
    tokio::fs::write(&file_path, json).await?;

    info!(count, "Exported vocabulary entries");
    Ok(count)
}

/// Apply all enabled vocabulary corrections to the given text.
///
/// Returns a `CorrectionResult` with the corrected text and per-entry
/// substitution counts. Used by the frontend's "test correction" feature.
#[tauri::command]
pub async fn test_vocabulary_correction(
    state: tauri::State<'_, AppState>,
    text: String,
) -> AppResult<CorrectionResult> {
    let entries: Vec<VocabularyEntry> =
        if let Some((conn, bearer)) = paired_vocab_target(&state.pairing_cache).await {
            let remote = VocabRemote::from(&conn, Some(bearer), state.http_client.clone())
                .ok_or_else(|| AppError::Other("paired vocab target unavailable".into()))?;
            remote.list_enabled().await?
        } else {
            let db = Arc::clone(&state.db);
            tokio::task::spawn_blocking(move || {
                let conn = db.conn()?;
                VocabularyRepo::list_enabled(&conn).map_err(AppError::from)
            })
            .await
            .map_err(crate::commands::join_err)??
        };

    tokio::task::spawn_blocking(move || vocabulary_corrector::apply_corrections(&text, &entries))
        .await
        .map_err(crate::commands::join_err)
}
