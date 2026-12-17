//! Context template CRUD handlers for the `/v1/context-templates` routes.
//!
//! Templates live inside AppConfig.custom_context_templates (Vec<ContextTemplate>)
//! in the SQLCipher settings row, so each mutation is read-modify-write of
//! the whole settings blob. SettingsRepo is sync; we wrap in spawn_blocking
//! to keep the axum runtime free.

use std::sync::Arc;

use axum::Json;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, StatusCode};
use medical_core::types::settings::ContextTemplate;
use medical_db::settings::SettingsRepo;
use serde::Deserialize;
use tracing::{debug, info, warn};

use super::{ApiState, authorize};

#[derive(Deserialize)]
pub(super) struct TemplateUpsertBody {
    name: String,
    body: String,
}

#[derive(Deserialize)]
pub(super) struct TemplateRenameBody {
    old_name: String,
    new_name: String,
}

#[derive(Deserialize)]
pub(super) struct TemplateDeleteBody {
    name: String,
}

fn ctx_templates_load_sorted(
    db: &medical_db::Database,
) -> Result<Vec<ContextTemplate>, medical_core::error::AppError> {
    let conn = db.conn()?;
    let mut cfg = SettingsRepo::load_config(&conn)?;
    cfg.migrate();
    let mut t = cfg.custom_context_templates;
    t.sort_by_key(|a| a.name.to_lowercase());
    Ok(t)
}

pub(super) async fn templates_list_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    headers: HeaderMap,
) -> Result<Json<Vec<ContextTemplate>>, StatusCode> {
    let _ = authorize(&state, &headers)?;
    let db = Arc::clone(&state.db);
    let list = tokio::task::spawn_blocking(move || ctx_templates_load_sorted(&db))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|e| {
            warn!("templates list failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    debug!(count = list.len(), "vocab_api: templates list");
    Ok(Json(list))
}

pub(super) async fn templates_upsert_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    headers: HeaderMap,
    Json(body): Json<TemplateUpsertBody>,
) -> Result<Json<ContextTemplate>, StatusCode> {
    let _ = authorize(&state, &headers)?;
    let name = body.name.trim().to_string();
    let body_text = body.body.trim().to_string();
    if name.is_empty() || body_text.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Serialize template writers (same discipline as the merge handlers):
    // each does a whole-config read-modify-write, and two concurrent
    // writers would silently drop one's change — or clobber unrelated
    // settings fields saved in the interleaving.
    let _merge_guard = state.merge_lock.lock().await;
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    let db = Arc::clone(&state.db);
    let entry = tokio::task::spawn_blocking(
        move || -> Result<ContextTemplate, medical_core::error::AppError> {
            let _mutation = mutation;
            let conn = db.conn()?;
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| medical_core::error::AppError::from(medical_db::DbError::from(e)))?;
            let mut cfg = SettingsRepo::load_config(&tx)?;
            cfg.migrate();
            let entry = ContextTemplate {
                name: name.clone(),
                body: body_text.clone(),
            };
            if let Some(existing) = cfg
                .custom_context_templates
                .iter_mut()
                .find(|t| t.name == name)
            {
                existing.body = body_text;
            } else {
                cfg.custom_context_templates.push(entry.clone());
            }
            cfg.custom_context_templates
                .sort_by_key(|a| a.name.to_lowercase());
            SettingsRepo::save_config(&tx, &cfg)?;
            tx.commit()
                .map_err(|e| medical_core::error::AppError::from(medical_db::DbError::from(e)))?;
            Ok(entry)
        },
    )
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|e| {
        warn!("templates upsert failed: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    info!(name_len = entry.name.len(), "vocab_api: template upserted");
    Ok(Json(entry))
}

pub(super) async fn templates_rename_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    headers: HeaderMap,
    Json(body): Json<TemplateRenameBody>,
) -> Result<Json<ContextTemplate>, StatusCode> {
    let _ = authorize(&state, &headers)?;
    let new_name = body.new_name.trim().to_string();
    if new_name.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let old_name = body.old_name;
    let _merge_guard = state.merge_lock.lock().await;
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    let db = Arc::clone(&state.db);
    enum TemplateMutationErr {
        Conflict,
        NotFound,
        Internal(medical_core::error::AppError),
    }

    let entry =
        tokio::task::spawn_blocking(move || -> Result<ContextTemplate, TemplateMutationErr> {
            let _mutation = mutation;
            let conn = db.conn().map_err(|e| {
                TemplateMutationErr::Internal(medical_core::error::AppError::from(e))
            })?;
            let tx = conn.unchecked_transaction().map_err(|e| {
                TemplateMutationErr::Internal(medical_core::error::AppError::from(
                    medical_db::DbError::from(e),
                ))
            })?;
            let mut cfg = SettingsRepo::load_config(&tx).map_err(|e| {
                TemplateMutationErr::Internal(medical_core::error::AppError::from(e))
            })?;
            cfg.migrate();
            if old_name == new_name {
                return cfg
                    .custom_context_templates
                    .iter()
                    .find(|t| t.name == old_name)
                    .cloned()
                    .ok_or(TemplateMutationErr::NotFound);
            }
            if cfg
                .custom_context_templates
                .iter()
                .any(|t| t.name == new_name)
            {
                return Err(TemplateMutationErr::Conflict);
            }
            let idx = cfg
                .custom_context_templates
                .iter()
                .position(|t| t.name == old_name)
                .ok_or(TemplateMutationErr::NotFound)?;
            cfg.custom_context_templates[idx].name = new_name.clone();
            let renamed = cfg.custom_context_templates[idx].clone();
            cfg.custom_context_templates
                .sort_by_key(|a| a.name.to_lowercase());
            SettingsRepo::save_config(&tx, &cfg).map_err(|e| {
                TemplateMutationErr::Internal(medical_core::error::AppError::from(e))
            })?;
            tx.commit().map_err(|e| {
                TemplateMutationErr::Internal(medical_core::error::AppError::from(
                    medical_db::DbError::from(e),
                ))
            })?;
            Ok(renamed)
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|e| match e {
            TemplateMutationErr::Conflict => StatusCode::CONFLICT,
            TemplateMutationErr::NotFound => StatusCode::NOT_FOUND,
            TemplateMutationErr::Internal(err) => {
                warn!("templates rename: {err}");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })?;
    Ok(Json(entry))
}

pub(super) async fn templates_delete_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    headers: HeaderMap,
    Json(body): Json<TemplateDeleteBody>,
) -> Result<StatusCode, StatusCode> {
    let _ = authorize(&state, &headers)?;
    let name = body.name;
    let _merge_guard = state.merge_lock.lock().await;
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    let db = Arc::clone(&state.db);
    enum DeleteErr {
        NotFound,
        Internal(medical_core::error::AppError),
    }
    tokio::task::spawn_blocking(move || -> Result<(), DeleteErr> {
        let _mutation = mutation;
        let conn = db
            .conn()
            .map_err(|e| DeleteErr::Internal(medical_core::error::AppError::from(e)))?;
        let tx = conn.unchecked_transaction().map_err(|e| {
            DeleteErr::Internal(medical_core::error::AppError::from(
                medical_db::DbError::from(e),
            ))
        })?;
        let mut cfg = SettingsRepo::load_config(&tx)
            .map_err(|e| DeleteErr::Internal(medical_core::error::AppError::from(e)))?;
        cfg.migrate();
        let idx = cfg
            .custom_context_templates
            .iter()
            .position(|t| t.name == name)
            .ok_or(DeleteErr::NotFound)?;
        cfg.custom_context_templates.remove(idx);
        SettingsRepo::save_config(&tx, &cfg)
            .map_err(|e| DeleteErr::Internal(medical_core::error::AppError::from(e)))?;
        tx.commit().map_err(|e| {
            DeleteErr::Internal(medical_core::error::AppError::from(
                medical_db::DbError::from(e),
            ))
        })?;
        Ok(())
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|e| match e {
        DeleteErr::NotFound => StatusCode::NOT_FOUND,
        DeleteErr::Internal(err) => {
            warn!("templates delete: {err}");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    })?;
    Ok(StatusCode::NO_CONTENT)
}
