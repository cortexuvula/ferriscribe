//! Vocabulary rule CRUD handlers for the `/v1/vocabulary` routes.
//!
//! Authentication is enforced once by the router's `require_bearer_auth`
//! middleware (`sharing_vocab_api/mod.rs`); handlers do not repeat `authorize`.

use std::sync::Arc;

use axum::Json;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State as AxumState;
use axum::http::StatusCode;
use chrono::Utc;
use medical_core::types::vocabulary::{VocabularyCategory, VocabularyEntry};
use medical_db::Database;
use medical_db::vocabulary::VocabularyRepo;
use serde::Deserialize;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::ApiState;

#[derive(Deserialize)]
pub(super) struct ListQuery {
    pub(super) category: Option<String>,
    #[serde(default)]
    pub(super) enabled: Option<String>,
}

/// Parse an optional `?enabled=` query param (`1`/`true`/`yes` → `Some(true)`,
/// `0`/`false`/`no` → `Some(false)`, omitted/unrecognized → `None`).
fn parse_enabled_filter(raw: Option<&str>) -> Option<bool> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn list_entries_from_conn(
    conn: &medical_db::Connection,
    category: Option<&str>,
    enabled: Option<&str>,
) -> medical_db::DbResult<Vec<VocabularyEntry>> {
    let enabled_filter = parse_enabled_filter(enabled);
    let mut list = match (category, enabled_filter) {
        (Some(cat), Some(true)) => {
            let cat = VocabularyCategory::from_str(cat);
            VocabularyRepo::list_by_category_enabled(conn, &cat)?
        }
        (Some(cat), _) => {
            let cat = VocabularyCategory::from_str(cat);
            VocabularyRepo::list_by_category(conn, &cat)?
        }
        (None, Some(true)) => VocabularyRepo::list_enabled(conn)?,
        (None, _) => VocabularyRepo::list_all(conn)?,
    };
    if enabled_filter == Some(false) {
        list.retain(|e| !e.enabled);
    }
    Ok(list)
}

fn update_entry_in_conn(
    conn: &medical_db::Connection,
    uuid: &Uuid,
    body: UpsertBody,
) -> medical_db::DbResult<VocabularyEntry> {
    let tx = medical_db::unchecked_transaction_immediate(conn)?;
    let existing = VocabularyRepo::get_by_id(&tx, uuid)?;
    let entry = VocabularyEntry {
        id: existing.id,
        find_text: body.find_text,
        replacement: body.replacement,
        category: VocabularyCategory::from_str(
            &body
                .category
                .unwrap_or_else(|| existing.category.as_str().to_string()),
        ),
        case_sensitive: body.case_sensitive.unwrap_or(existing.case_sensitive),
        priority: body.priority.unwrap_or(existing.priority),
        enabled: body.enabled.unwrap_or(existing.enabled),
        created_at: existing.created_at,
        updated_at: Utc::now(),
    };
    VocabularyRepo::update(&tx, &entry)?;
    tx.commit()?;
    Ok(entry)
}

pub(super) async fn list_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Vec<VocabularyEntry>>, StatusCode> {
    let db = Arc::clone(&state.db);
    let entries = tokio::task::spawn_blocking(
        move || -> Result<Vec<VocabularyEntry>, medical_core::error::AppError> {
            let conn = db.conn()?;
            list_entries_from_conn(&conn, q.category.as_deref(), q.enabled.as_deref())
                .map_err(medical_core::error::AppError::from)
        },
    )
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|e| {
        warn!("vocab_api list failed: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    debug!(count = entries.len(), "vocab_api: list");
    Ok(Json(entries))
}

pub(super) async fn count_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
) -> Result<Json<(u32, u32)>, StatusCode> {
    let db: Arc<Database> = Arc::clone(&state.db);
    let counts = tokio::task::spawn_blocking(
        move || -> Result<(u32, u32), medical_core::error::AppError> {
            let conn = db.conn()?;
            VocabularyRepo::count(&conn).map_err(medical_core::error::AppError::from)
        },
    )
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(counts))
}

#[derive(Deserialize)]
pub(super) struct UpsertBody {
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

pub(super) async fn insert_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Json(body): Json<UpsertBody>,
) -> Result<Json<VocabularyEntry>, StatusCode> {
    let now = Utc::now();
    let entry = VocabularyEntry {
        id: Uuid::new_v4(),
        find_text: body.find_text,
        replacement: body.replacement,
        category: VocabularyCategory::from_str(&body.category.unwrap_or_default()),
        case_sensitive: body.case_sensitive.unwrap_or(false),
        priority: body.priority.unwrap_or(0),
        enabled: body.enabled.unwrap_or(true),
        created_at: now,
        updated_at: now,
    };
    let db = Arc::clone(&state.db);
    let entry_clone = entry.clone();
    let insert_result = tokio::task::spawn_blocking(move || -> Result<(), medical_db::DbError> {
        let conn = db.conn()?;
        VocabularyRepo::insert(&conn, &entry_clone)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match insert_result {
        Ok(()) => {}
        // A duplicate find_text is a client-input problem, not a server
        // fault — 409 lets the client show its already-exists message
        // instead of a generic 500.
        Err(e) if e.is_unique_violation() => return Err(StatusCode::CONFLICT),
        Err(e) => {
            // Constraint text names the column, not the row value — safe to log.
            warn!("vocab_api insert failed: {e}");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    }
    info!(
        find_len = entry.find_text.len(),
        "vocab_api: inserted entry"
    );
    Ok(Json(entry))
}

pub(super) async fn upsert_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Json(body): Json<UpsertBody>,
) -> Result<Json<VocabularyEntry>, StatusCode> {
    let now = Utc::now();
    let entry = VocabularyEntry {
        id: Uuid::new_v4(),
        find_text: body.find_text,
        replacement: body.replacement,
        category: VocabularyCategory::from_str(&body.category.unwrap_or_default()),
        case_sensitive: body.case_sensitive.unwrap_or(false),
        priority: body.priority.unwrap_or(0),
        enabled: body.enabled.unwrap_or(true),
        created_at: now,
        updated_at: now,
    };
    let db = Arc::clone(&state.db);
    let persisted =
        tokio::task::spawn_blocking(move || -> Result<VocabularyEntry, medical_db::DbError> {
            let conn = db.conn()?;
            // Single atomic UPSERT ... RETURNING * (preserves the existing
            // row's id and created_at on conflict without scanning the table).
            VocabularyRepo::upsert_returning(&conn, &entry)
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let persisted = match persisted {
        Ok(e) => e,
        Err(e) => {
            warn!("vocab_api upsert failed: {e}");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    info!(
        find_len = persisted.find_text.len(),
        "vocab_api: upserted entry"
    );
    Ok(Json(persisted))
}

pub(super) async fn update_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Path(id): Path<String>,
    Json(body): Json<UpsertBody>,
) -> Result<Json<VocabularyEntry>, StatusCode> {
    let uuid = Uuid::parse_str(&id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let db = Arc::clone(&state.db);
    let update_result =
        tokio::task::spawn_blocking(move || -> Result<VocabularyEntry, medical_db::DbError> {
            let conn = db.conn()?;
            update_entry_in_conn(&conn, &uuid, body)
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match update_result {
        Ok(entry) => Ok(Json(entry)),
        Err(e) if e.is_unique_violation() => Err(StatusCode::CONFLICT),
        Err(medical_db::DbError::NotFound(_)) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            warn!("vocab_api update failed: {e}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub(super) async fn delete_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Path(id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let uuid = Uuid::parse_str(&id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || -> Result<(), medical_core::error::AppError> {
        let conn = db.conn()?;
        VocabularyRepo::delete(&conn, &uuid).map_err(medical_core::error::AppError::from)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_all_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
) -> Result<Json<u32>, StatusCode> {
    let db = Arc::clone(&state.db);
    let n = tokio::task::spawn_blocking(move || -> Result<u32, medical_core::error::AppError> {
        let conn = db.conn()?;
        VocabularyRepo::delete_all(&conn).map_err(medical_core::error::AppError::from)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    info!(count = n, "vocab_api: deleted all entries");
    Ok(Json(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_enabled_filter_accepts_numeric_and_boolean_forms() {
        assert_eq!(parse_enabled_filter(Some("1")), Some(true));
        assert_eq!(parse_enabled_filter(Some("true")), Some(true));
        assert_eq!(parse_enabled_filter(Some(" TRUE ")), Some(true));
        assert_eq!(parse_enabled_filter(Some("0")), Some(false));
        assert_eq!(parse_enabled_filter(Some("false")), Some(false));
        assert_eq!(parse_enabled_filter(None), None);
        assert_eq!(parse_enabled_filter(Some("bogus")), None);
    }

    #[test]
    fn list_entries_from_conn_filters_by_enabled_and_category() {
        let db = Database::open_in_memory().expect("in-memory db");
        let conn = db.conn().expect("conn");
        let now = Utc::now();

        let htn = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "htn".into(),
            replacement: "hypertension".into(),
            category: VocabularyCategory::Abbreviations,
            case_sensitive: false,
            priority: 1,
            enabled: true,
            created_at: now,
            updated_at: now,
        };
        let sob = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "sob".into(),
            replacement: "shortness of breath".into(),
            category: VocabularyCategory::Abbreviations,
            case_sensitive: false,
            priority: 0,
            enabled: false,
            created_at: now,
            updated_at: now,
        };
        let med = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "lisinopril".into(),
            replacement: "Lisinopril".into(),
            category: VocabularyCategory::MedicationNames,
            case_sensitive: false,
            priority: 0,
            enabled: true,
            created_at: now,
            updated_at: now,
        };
        VocabularyRepo::bulk_upsert(&conn, &[htn, sob, med]).expect("seed");

        assert_eq!(
            list_entries_from_conn(&conn, None, None)
                .expect("all")
                .len(),
            3
        );
        let enabled_only = list_entries_from_conn(&conn, None, Some("1")).expect("enabled=1");
        assert_eq!(enabled_only.len(), 2);
        assert!(enabled_only.iter().all(|e| e.enabled));

        let cat_enabled =
            list_entries_from_conn(&conn, Some("abbreviations"), Some("true")).expect("cat+true");
        assert_eq!(cat_enabled.len(), 1);
        assert_eq!(cat_enabled[0].find_text, "htn");

        let disabled_only = list_entries_from_conn(&conn, None, Some("0")).expect("enabled=0");
        assert_eq!(disabled_only.len(), 1);
        assert_eq!(disabled_only[0].find_text, "sob");
    }

    #[test]
    fn update_entry_in_conn_updates_atomically_and_reports_not_found_and_conflict() {
        let db = Database::open_in_memory().expect("in-memory db");
        let conn = db.conn().expect("conn");
        let now = Utc::now();

        let e1 = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "htn".into(),
            replacement: "hypertension".into(),
            category: VocabularyCategory::Abbreviations,
            case_sensitive: false,
            priority: 1,
            enabled: true,
            created_at: now,
            updated_at: now,
        };
        let e2 = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "dm".into(),
            replacement: "diabetes".into(),
            category: VocabularyCategory::Abbreviations,
            case_sensitive: false,
            priority: 1,
            enabled: true,
            created_at: now,
            updated_at: now,
        };
        VocabularyRepo::bulk_upsert(&conn, &[e1.clone(), e2]).expect("seed");

        // Update succeeds preserving id, created_at, and unspecified fields.
        let updated = update_entry_in_conn(
            &conn,
            &e1.id,
            UpsertBody {
                find_text: "htn".into(),
                replacement: "essential hypertension".into(),
                category: None,
                case_sensitive: None,
                priority: Some(5),
                enabled: Some(false),
            },
        )
        .expect("update");
        assert_eq!(updated.id, e1.id);
        assert_eq!(updated.created_at, e1.created_at);
        assert_eq!(updated.category, VocabularyCategory::Abbreviations);
        assert_eq!(updated.priority, 5);
        assert!(!updated.enabled);

        // Missing id → NotFound.
        let missing = update_entry_in_conn(
            &conn,
            &Uuid::new_v4(),
            UpsertBody {
                find_text: "x".into(),
                replacement: "y".into(),
                category: None,
                case_sensitive: None,
                priority: None,
                enabled: None,
            },
        );
        assert!(matches!(missing, Err(medical_db::DbError::NotFound(_))));

        // Duplicate find_text → unique violation (mapped to 409 by handler).
        let conflict = update_entry_in_conn(
            &conn,
            &e1.id,
            UpsertBody {
                find_text: "dm".into(),
                replacement: "dup".into(),
                category: None,
                case_sensitive: None,
                priority: None,
                enabled: None,
            },
        )
        .expect_err("duplicate find_text must fail");
        assert!(conflict.is_unique_violation());
    }
}
