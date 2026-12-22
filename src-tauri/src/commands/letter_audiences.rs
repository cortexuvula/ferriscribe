use std::sync::Arc;

use chrono::Utc;
use tracing::info;
use uuid::Uuid;

use medical_core::error::{AppError, AppResult};
use medical_core::types::LetterAudience;
use medical_db::{DbError, LetterAudiencesRepo};

use crate::commands::generation::ensure_audience_prompt_within_cap;
use crate::state::AppState;

/// Maximum character count for an audience's display name.
const MAX_AUDIENCE_NAME_CHARS: usize = 200;

#[tauri::command]
pub async fn list_letter_audiences(
    state: tauri::State<'_, AppState>,
) -> AppResult<Vec<LetterAudience>> {
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        LetterAudiencesRepo::list_all(&conn).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)?
}

#[tauri::command]
pub async fn upsert_letter_audience(
    state: tauri::State<'_, AppState>,
    audience: LetterAudience,
) -> AppResult<LetterAudience> {
    upsert_letter_audience_inner(&state, audience).await
}

pub(crate) async fn upsert_letter_audience_inner(
    state: &AppState,
    mut audience: LetterAudience,
) -> AppResult<LetterAudience> {
    // Reject any attempt to create or modify a built-in audience (covers both
    // Uuid::nil() and client-generated non-nil UUIDs).
    if audience.is_builtin {
        return Err(AppError::InvalidInput(
            "Cannot create or modify a built-in letter audience.".into(),
        ));
    }

    let name = audience.name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::InvalidInput(
            "Audience name cannot be empty.".into(),
        ));
    }
    let name_chars = name.chars().count();
    if name_chars > MAX_AUDIENCE_NAME_CHARS {
        return Err(AppError::InvalidInput(format!(
            "Audience name too long: {name_chars} chars, limit is {MAX_AUDIENCE_NAME_CHARS}."
        )));
    }
    audience.name = name;

    let system_prompt = audience.system_prompt.trim().to_string();
    if system_prompt.is_empty() {
        return Err(AppError::InvalidInput(
            "Audience system prompt cannot be empty.".into(),
        ));
    }
    ensure_audience_prompt_within_cap(Some(&system_prompt), "system prompt")?;
    audience.system_prompt = system_prompt;

    audience.user_template = audience
        .user_template
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    ensure_audience_prompt_within_cap(audience.user_template.as_deref(), "user template")?;

    let now = Utc::now();
    if audience.id == Uuid::nil() {
        audience.id = Uuid::new_v4();
    }
    // Always stamp `created_at = now` for new inserts (including client-generated
    // non-nil UUIDs from the frontend). On update of an existing custom row,
    // `LetterAudiencesRepo::upsert` preserves the original DB `created_at` and
    // we return the re-read persisted row below.
    audience.created_at = now;
    audience.updated_at = now;

    let db = Arc::clone(&state.db);
    let audience_clone = audience.clone();
    let persisted = tokio::task::spawn_blocking(move || -> AppResult<LetterAudience> {
        let conn = db.conn()?;
        LetterAudiencesRepo::upsert(&conn, &audience_clone).map_err(|e| match e {
            DbError::Constraint(msg) => AppError::InvalidInput(msg),
            other => AppError::from(other),
        })?;
        LetterAudiencesRepo::get_by_id(&conn, &audience_clone.id).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)??;

    // PHI guardrail: audience names are physician-authored free text that
    // could embed a recipient name; log the id + name length only.
    info!(
        id = %persisted.id,
        name_len = persisted.name.chars().count(),
        "Upserted letter audience"
    );
    Ok(persisted)
}

#[tauri::command]
pub async fn delete_letter_audience(state: tauri::State<'_, AppState>, id: Uuid) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        LetterAudiencesRepo::delete(&conn, &id).map_err(|e| match e {
            DbError::Constraint(msg) => AppError::Other(msg),
            DbError::NotFound(msg) => AppError::Other(msg),
            other => AppError::database(other.to_string()),
        })
    })
    .await
    .map_err(crate::commands::join_err)??;
    info!(%id, "Deleted letter audience");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::generation::MAX_CONTEXT_CHARS;
    use crate::commands::generation::test_helpers::build_test_state_with_recording;
    use medical_core::types::settings::AppConfig;

    #[tokio::test]
    async fn upsert_allows_new_custom_with_nil_and_client_generated_uuid() {
        let (state, _rid) =
            build_test_state_with_recording(AppConfig::default(), "transcript").await;

        // Case 1: Uuid::nil() -> server generates v4 UUID
        let mut nil_aud =
            LetterAudience::new("  Employer  ", "  Be concise.  ", Some("   ".into()));
        nil_aud.id = Uuid::nil();
        let created = upsert_letter_audience_inner(&state, nil_aud)
            .await
            .expect("nil UUID custom insert succeeds");
        assert_ne!(created.id, Uuid::nil());
        assert_eq!(created.name, "Employer");
        assert_eq!(created.system_prompt, "Be concise.");
        assert_eq!(created.user_template, None);
        assert!(!created.is_builtin);

        // Case 2: Client-generated non-nil UUID (how LetterAudiences.svelte creates new rows)
        let client_id = Uuid::new_v4();
        let stale_ts = Utc::now() - chrono::Duration::days(30);
        let client_aud = LetterAudience {
            id: client_id,
            name: "School Nurse".into(),
            system_prompt: "Write a clear school accommodation note.".into(),
            user_template: Some("  Template for {letter_type}  ".into()),
            is_builtin: false,
            created_at: stale_ts,
            updated_at: stale_ts,
        };
        let created2 = upsert_letter_audience_inner(&state, client_aud)
            .await
            .expect("client-generated UUID custom insert succeeds");
        assert_eq!(created2.id, client_id);
        assert_eq!(
            created2.user_template.as_deref(),
            Some("Template for {letter_type}")
        );
        assert!(
            created2.created_at > stale_ts,
            "new insert with client UUID must stamp created_at = now"
        );
        assert!(!created2.is_builtin);
    }

    #[tokio::test]
    async fn upsert_rejects_builtin_creation_with_nil_or_non_nil_uuid() {
        let (state, _rid) =
            build_test_state_with_recording(AppConfig::default(), "transcript").await;

        let mut nil_builtin = LetterAudience::builtin(Uuid::nil(), "Fake", "Prompt", None);
        let err = upsert_letter_audience_inner(&state, nil_builtin.clone())
            .await
            .expect_err("must reject is_builtin=true with nil UUID");
        assert!(matches!(err, AppError::InvalidInput(_)));

        // Non-nil random UUID with is_builtin=true must also be rejected!
        nil_builtin.id = Uuid::new_v4();
        let random_id = nil_builtin.id;
        let err2 = upsert_letter_audience_inner(&state, nil_builtin)
            .await
            .expect_err("must reject is_builtin=true with non-nil UUID");
        assert!(matches!(err2, AppError::InvalidInput(_)));

        // Verify nothing was inserted
        let conn = state.db.conn().unwrap();
        assert!(LetterAudiencesRepo::get_by_id(&conn, &random_id).is_err());
    }

    #[tokio::test]
    async fn upsert_rejects_overwriting_existing_builtin_audience() {
        let (state, _rid) =
            build_test_state_with_recording(AppConfig::default(), "transcript").await;
        let builtin_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let before = {
            let conn = state.db.conn().unwrap();
            LetterAudiencesRepo::get_by_id(&conn, &builtin_id).unwrap()
        };

        // Even with is_builtin=false, targeting an existing built-in ID must fail
        let mut overwrite = LetterAudience::new("Hijacked", "Bad prompt", None);
        overwrite.id = builtin_id;
        let err = upsert_letter_audience_inner(&state, overwrite)
            .await
            .expect_err("must reject overwriting existing built-in row");
        assert!(matches!(err, AppError::InvalidInput(_)));

        let after = {
            let conn = state.db.conn().unwrap();
            LetterAudiencesRepo::get_by_id(&conn, &builtin_id).unwrap()
        };
        assert_eq!(after.name, before.name);
        assert_eq!(after.system_prompt, before.system_prompt);
        assert!(after.is_builtin);
    }

    #[tokio::test]
    async fn upsert_validates_non_empty_and_char_caps() {
        let (state, _rid) =
            build_test_state_with_recording(AppConfig::default(), "transcript").await;

        let blank_name = LetterAudience::new("   ", "Valid prompt", None);
        assert!(matches!(
            upsert_letter_audience_inner(&state, blank_name).await,
            Err(AppError::InvalidInput(_))
        ));

        let blank_prompt = LetterAudience::new("Valid", "   \n  ", None);
        assert!(matches!(
            upsert_letter_audience_inner(&state, blank_prompt).await,
            Err(AppError::InvalidInput(_))
        ));

        let huge_prompt = LetterAudience::new("Valid", "a".repeat(MAX_CONTEXT_CHARS + 1), None);
        assert!(matches!(
            upsert_letter_audience_inner(&state, huge_prompt).await,
            Err(AppError::InvalidInput(_))
        ));

        let huge_tmpl = LetterAudience::new(
            "Valid",
            "Valid prompt",
            Some("b".repeat(MAX_CONTEXT_CHARS + 1)),
        );
        assert!(matches!(
            upsert_letter_audience_inner(&state, huge_tmpl).await,
            Err(AppError::InvalidInput(_))
        ));

        // Multi-byte Unicode at exact cap must succeed (counted by chars, not UTF-8 bytes)
        let unicode_at_cap = LetterAudience::new("Valid", "é".repeat(MAX_CONTEXT_CHARS), None);
        assert!(
            upsert_letter_audience_inner(&state, unicode_at_cap)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn upsert_returns_persisted_row_preserving_original_created_at() {
        let (state, _rid) =
            build_test_state_with_recording(AppConfig::default(), "transcript").await;

        let first = upsert_letter_audience_inner(
            &state,
            LetterAudience::new("First", "First prompt", None),
        )
        .await
        .expect("insert");

        // Advance updated payload with a bogus created_at; DB must preserve original
        let mut update = first.clone();
        update.name = "Second".into();
        update.system_prompt = "Second prompt".into();
        update.created_at = first.created_at + chrono::Duration::hours(5);

        let second = upsert_letter_audience_inner(&state, update)
            .await
            .expect("update");
        assert_eq!(second.id, first.id);
        assert_eq!(second.name, "Second");
        assert_eq!(second.system_prompt, "Second prompt");
        assert_eq!(
            second.created_at, first.created_at,
            "returned row must reflect persisted DB created_at, not caller input"
        );
    }
}
