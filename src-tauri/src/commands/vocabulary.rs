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

/// Map a vocabulary insert `DbError` into an `AppError`, translating unique
/// constraint violations on `find_text` into an actionable config error
/// without logging entry content.
fn map_insert_error(e: medical_db::DbError, find_text: &str) -> AppError {
    if e.is_unique_violation() {
        AppError::Config(format!(
            "A vocabulary entry for \"{find_text}\" already exists. Edit the existing entry instead."
        ))
    } else {
        AppError::from(e)
    }
}

fn parse_vocabulary_uuid(id: &str) -> AppResult<Uuid> {
    Uuid::parse_str(id).map_err(|e| AppError::Other(format!("Invalid ID: {e}")))
}

/// Validate and normalize a vocabulary entry's `find_text` and `replacement`:
/// - `find_text` is trimmed and rejected if empty/whitespace-only (preventing
///   malformed `\B \B` rules).
/// - `replacement` is trimmed and any `\r\n`, `\r`, or blank lines (`\n\n+`
///   including whitespace-only separator lines) are collapsed so substitutions
///   cannot inject paragraph breaks that split `TranscriptView` speaker blocks.
fn normalize_vocabulary_inputs(find_text: &str, replacement: &str) -> AppResult<(String, String)> {
    let clean_find = find_text.trim();
    if clean_find.is_empty() {
        return Err(AppError::InvalidInput(
            "Vocabulary find text cannot be empty".to_string(),
        ));
    }
    Ok((clean_find.to_string(), sanitize_replacement(replacement)))
}

fn sanitize_replacement(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(trimmed);
    }
    out
}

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

fn parse_import_vocabulary_json(
    content: &str,
    now: chrono::DateTime<Utc>,
) -> AppResult<Vec<VocabularyEntry>> {
    let data: ImportFile = serde_json::from_str(content)?;
    let corrections = match data {
        ImportFile::Wrapped { corrections } => corrections,
        ImportFile::Bare(list) => list,
    };
    Ok(corrections
        .into_iter()
        .filter(|e| !e.find_text.trim().is_empty() && !e.replacement.trim().is_empty())
        .map(|e| VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: e.find_text.trim().to_string(),
            replacement: sanitize_replacement(&e.replacement),
            category: VocabularyCategory::from_str(&e.category.unwrap_or_default()),
            case_sensitive: e.case_sensitive.unwrap_or(false),
            priority: e.priority.unwrap_or(0),
            enabled: e.enabled.unwrap_or(true),
            created_at: now,
            updated_at: now,
        })
        .collect())
}

fn build_export_vocabulary_json(entries: &[VocabularyEntry]) -> serde_json::Value {
    serde_json::json!({
        "version": "1.0",
        "corrections": entries.iter().map(|e| serde_json::json!({
            "find_text": e.find_text,
            "replacement": e.replacement,
            "category": e.category.as_str(),
            "case_sensitive": e.case_sensitive,
            "priority": e.priority,
            "enabled": e.enabled,
        })).collect::<Vec<_>>()
    })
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
    let (find_text, replacement) = normalize_vocabulary_inputs(&find_text, &replacement)?;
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
        VocabularyRepo::insert(&conn, &entry_clone)
            .map_err(|e| map_insert_error(e, &entry_clone.find_text))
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
    let uuid = parse_vocabulary_uuid(&id)?;
    let (find_text, replacement) = normalize_vocabulary_inputs(&find_text, &replacement)?;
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
    let uuid = parse_vocabulary_uuid(&id)?;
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
    let entries = parse_import_vocabulary_json(&content, Utc::now())?;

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
    let export = build_export_vocabulary_json(&entries);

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

#[cfg(test)]
mod tests {
    use super::*;
    use medical_db::Database;

    #[test]
    fn parse_vocabulary_uuid_accepts_valid_and_rejects_malformed() {
        let id = Uuid::new_v4();
        assert_eq!(parse_vocabulary_uuid(&id.to_string()).unwrap(), id);

        let err = parse_vocabulary_uuid("not-a-uuid").unwrap_err();
        assert!(
            err.to_string().contains("Invalid ID:"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn normalize_vocabulary_inputs_rejects_blank_find_and_strips_blank_lines() {
        assert!(matches!(
            normalize_vocabulary_inputs("   ", "replacement"),
            Err(AppError::InvalidInput(_))
        ));
        assert!(matches!(
            normalize_vocabulary_inputs("", "replacement"),
            Err(AppError::InvalidInput(_))
        ));

        let (find, repl) =
            normalize_vocabulary_inputs("  htn  ", "  hypertension\n\n  high BP  ").unwrap();
        assert_eq!(find, "htn");
        assert_eq!(repl, "hypertension\nhigh BP");
        assert!(!repl.contains("\n\n"));

        let (_, repl_crlf) =
            normalize_vocabulary_inputs("dm", "line1\r\n   \r\nline2\r\rline3").unwrap();
        assert_eq!(repl_crlf, "line1\nline2\nline3");
    }

    #[test]
    fn parse_import_accepts_wrapped_and_bare_arrays_and_filters_blanks() {
        let now = Utc::now();

        let wrapped = r#"{
            "version": "1.0",
            "corrections": [
                { "find_text": "  metforman  ", "replacement": "  metformin  ", "category": "medication", "case_sensitive": true, "priority": 5, "enabled": false },
                { "find_text": "   ", "replacement": "ignored" },
                { "find_text": "ignored", "replacement": "" }
            ]
        }"#;
        let parsed = parse_import_vocabulary_json(wrapped, now).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].find_text, "metforman");
        assert_eq!(parsed[0].replacement, "metformin");
        assert_eq!(parsed[0].category, VocabularyCategory::MedicationNames);
        assert!(parsed[0].case_sensitive);
        assert_eq!(parsed[0].priority, 5);
        assert!(!parsed[0].enabled);

        let bare = r#"[
            { "find_text": "htn", "replacement": "hypertension" }
        ]"#;
        let parsed_bare = parse_import_vocabulary_json(bare, now).unwrap();
        assert_eq!(parsed_bare.len(), 1);
        assert_eq!(parsed_bare[0].find_text, "htn");
        assert_eq!(parsed_bare[0].replacement, "hypertension");
        assert!(!parsed_bare[0].case_sensitive);
        assert_eq!(parsed_bare[0].priority, 0);
        assert!(parsed_bare[0].enabled);

        assert!(parse_import_vocabulary_json("{invalid json", now).is_err());
    }

    #[test]
    fn export_and_import_round_trip_preserves_all_fields() {
        let now = Utc::now();
        let original = vec![
            VocabularyEntry {
                id: Uuid::new_v4(),
                find_text: "lysinopril".into(),
                replacement: "lisinopril".into(),
                category: VocabularyCategory::MedicationNames,
                case_sensitive: false,
                priority: 10,
                enabled: true,
                created_at: now,
                updated_at: now,
            },
            VocabularyEntry {
                id: Uuid::new_v4(),
                find_text: "COPD".into(),
                replacement: "chronic obstructive pulmonary disease".into(),
                category: VocabularyCategory::Abbreviations,
                case_sensitive: true,
                priority: 2,
                enabled: false,
                created_at: now,
                updated_at: now,
            },
        ];

        let exported = build_export_vocabulary_json(&original);
        assert_eq!(exported["version"], "1.0");
        let serialized = serde_json::to_string_pretty(&exported).unwrap();
        let reimported = parse_import_vocabulary_json(&serialized, now).unwrap();

        assert_eq!(reimported.len(), 2);
        assert_eq!(reimported[0].find_text, "lysinopril");
        assert_eq!(reimported[0].replacement, "lisinopril");
        assert_eq!(reimported[0].category, VocabularyCategory::MedicationNames);
        assert!(!reimported[0].case_sensitive);
        assert_eq!(reimported[0].priority, 10);
        assert!(reimported[0].enabled);

        assert_eq!(reimported[1].find_text, "COPD");
        assert_eq!(reimported[1].category, VocabularyCategory::Abbreviations);
        assert!(reimported[1].case_sensitive);
        assert_eq!(reimported[1].priority, 2);
        assert!(!reimported[1].enabled);
    }

    #[test]
    fn duplicate_insert_maps_unique_violation_to_config_error_and_corrector_applies_enabled_only() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let now = Utc::now();

        let enabled_entry = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "metforman".into(),
            replacement: "metformin".into(),
            category: VocabularyCategory::MedicationNames,
            case_sensitive: false,
            priority: 1,
            enabled: true,
            created_at: now,
            updated_at: now,
        };
        VocabularyRepo::insert(&conn, &enabled_entry).unwrap();

        let duplicate = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "metforman".into(),
            replacement: "metformin ER".into(),
            ..enabled_entry.clone()
        };
        let raw_err = VocabularyRepo::insert(&conn, &duplicate).unwrap_err();
        let mapped = map_insert_error(raw_err, &duplicate.find_text);
        assert!(
            matches!(mapped, AppError::Config(ref msg) if msg.contains("already exists")),
            "expected AppError::Config for duplicate find_text, got: {mapped:?}"
        );

        let disabled_entry = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "htn".into(),
            replacement: "hypertension".into(),
            category: VocabularyCategory::Abbreviations,
            case_sensitive: false,
            priority: 0,
            enabled: false,
            created_at: now,
            updated_at: now,
        };
        VocabularyRepo::insert(&conn, &disabled_entry).unwrap();

        assert_eq!(VocabularyRepo::count(&conn).unwrap(), (2, 1));
        let enabled = VocabularyRepo::list_enabled(&conn).unwrap();
        let result = vocabulary_corrector::apply_corrections(
            "Continue metforman 500 mg daily for htn.",
            &enabled,
        );
        assert_eq!(
            result.corrected_text,
            "Continue metformin 500 mg daily for htn."
        );
        assert_eq!(result.total_replacements, 1);
    }

    #[tokio::test]
    async fn paired_vocab_target_requires_paired_vocab_port_and_bearer() {
        use crate::commands::sharing::PairedConnection;
        use crate::testutil::StringSecretMockGuard;
        use medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT;
        use std::collections::HashMap;

        let _guard = crate::commands::sharing::test_app_data_guard().await;
        let dir = crate::commands::sharing::test_app_data_dir().expect("seam dir");
        let path = dir.join("sharing-paired.json");
        let cache = Arc::new(state::PairingCache::new());

        // Clear any leftover paired file in test app-data dir.
        let _ = std::fs::remove_file(&path);
        cache.invalidate();

        // 1. Unpaired -> None.
        {
            let _secrets = StringSecretMockGuard::empty();
            assert!(paired_vocab_target(&cache).await.is_none());
        }

        // 2. Paired without vocab port -> None even if bearer exists.
        let mut conn = PairedConnection {
            lan: Some("192.168.1.20".into()),
            tailscale: None,
            ports: medical_sharing::qr::PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: None,
                omlx: None,
                vocab: None,
            },
            label: "clinic-office".into(),
            tls_fingerprint: None,
        };
        std::fs::write(&path, serde_json::to_string(&conn).unwrap()).unwrap();
        cache.invalidate();
        {
            let mut map = HashMap::new();
            map.insert(
                KEYCHAIN_SHARING_BEARER_ACCOUNT.to_string(),
                "synthetic-vocab-bearer".to_string(),
            );
            let _secrets = StringSecretMockGuard::with_secrets(map);
            assert!(paired_vocab_target(&cache).await.is_none());
        }

        // 3. Paired with vocab port, missing bearer -> None.
        conn.ports.vocab = Some(11437);
        std::fs::write(&path, serde_json::to_string(&conn).unwrap()).unwrap();
        cache.invalidate();
        {
            let _secrets = StringSecretMockGuard::empty();
            assert!(paired_vocab_target(&cache).await.is_none());
        }

        // 4. Paired with vocab port AND bearer -> Some((conn, bearer)).
        cache.invalidate();
        {
            let mut map = HashMap::new();
            map.insert(
                KEYCHAIN_SHARING_BEARER_ACCOUNT.to_string(),
                "synthetic-vocab-bearer".to_string(),
            );
            let _secrets = StringSecretMockGuard::with_secrets(map);
            let (resolved, bearer) = paired_vocab_target(&cache)
                .await
                .expect("paired client with vocab port and bearer must resolve");
            assert_eq!(resolved.ports.vocab, Some(11437));
            assert_eq!(bearer, "synthetic-vocab-bearer");
        }

        let _ = std::fs::remove_file(&path);
        cache.invalidate();
    }
}
