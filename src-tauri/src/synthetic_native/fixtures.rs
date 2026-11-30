//! Owned synthetic editor fixtures and content-free durable observation.
use medical_db::content_identity::ContentIdentityRepo;
use serde::Serialize;
use uuid::Uuid;
pub const RECORDINGS: [Uuid; 2] = [
    Uuid::from_u128(0x00000000000040008000000000000019),
    Uuid::from_u128(0x00000000000040008000000000000020),
];

pub(super) fn seed(db: &medical_db::Database, data: &std::path::Path) -> Result<(), String> {
    use medical_core::types::{recording::Recording, settings::AppConfig};
    use medical_db::{recordings::RecordingsRepo, settings::SettingsRepo};
    let conn = db.conn().map_err(|_| "STAGE19_FIXTURE_CONNECTION")?;
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM recordings", [], |r| r.get(0))
        .map_err(|_| "STAGE19_FIXTURE_COUNT")?;
    if rows == 2 {
        for id in RECORDINGS {
            ContentIdentityRepo::snapshot(&conn, &id)
                .map_err(|_| "STAGE19_FIXTURE_EXISTING_IDENTITY")?;
        }
        return Ok(());
    }
    if rows != 0 {
        return Err("STAGE19_FIXTURE_PARTIAL_OR_FOREIGN_STORE".into());
    }
    let config = AppConfig {
        onboarding_completed: true,
        tos_accepted_at: Some("2026-01-01T00:00:00Z".into()),
        auto_update_check: false,
        ai_provider: "ollama".into(),
        ai_model: "SYNTHETIC_STAGE19".into(),
        ..AppConfig::default()
    };
    SettingsRepo::save_config(&conn, &config).map_err(|_| "STAGE19_FIXTURE_SETTINGS")?;
    let tx =
        medical_db::unchecked_transaction_immediate(&conn).map_err(|_| "STAGE19_FIXTURE_BEGIN")?;
    for (index, id) in RECORDINGS.into_iter().enumerate() {
        let mut row = Recording::new(
            format!("SYNTHETIC_STAGE19_{index}.wav"),
            data.join(format!("SYNTHETIC_STAGE19_{index}.wav")),
        );
        row.id = id;
        row.transcript = Some(format!("SYNTHETIC_STAGE19_TRANSCRIPT_{index}"));
        row.soap_note = Some(format!("SYNTHETIC_STAGE19_DOCUMENT_{index}"));
        RecordingsRepo::insert(&tx, &row).map_err(|_| "STAGE19_FIXTURE_INSERT")?;
    }
    tx.commit().map_err(|_| "STAGE19_FIXTURE_COMMIT")?;
    Ok(())
}
#[derive(Serialize)]
pub(crate) struct FieldReadback {
    pub field: &'static str,
    pub generation: String,
    pub value_digest: String,
    pub is_null: bool,
}
#[derive(Serialize)]
pub(crate) struct RowReadback {
    pub id: Uuid,
    pub incarnation: Uuid,
    pub fields: Vec<FieldReadback>,
}
pub(crate) fn read(db: &medical_db::Database, id: Uuid) -> Result<RowReadback, String> {
    use sha2::{Digest, Sha256};
    let conn = db.conn().map_err(|_| "STAGE19_ROW_READ_CONNECTION")?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|_| "STAGE19_ROW_READ_BEGIN")?;
    let snapshot =
        ContentIdentityRepo::snapshot(&tx, &id).map_err(|_| "STAGE19_ROW_READ_IDENTITY")?;
    let mut fields = Vec::new();
    for identity in snapshot.fields {
        let value: Option<String> = if let Some(column) = identity.field.column() {
            tx.query_row(
                &format!("SELECT {column} FROM recordings WHERE id=?1"),
                [id.to_string()],
                |r| r.get(0),
            )
            .map_err(|_| "STAGE19_ROW_READ_PAYLOAD")?
        } else {
            let raw: Option<String> = tx
                .query_row(
                    "SELECT metadata FROM recordings WHERE id=?1",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .map_err(|_| "STAGE19_ROW_READ_METADATA")?;
            let parsed: serde_json::Value = serde_json::from_str(raw.as_deref().unwrap_or("{}"))
                .map_err(|_| "STAGE19_ROW_METADATA_DECODE")?;
            match parsed.get("synopsis") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(v)) => Some(v.clone()),
                _ => return Err("STAGE19_ROW_SYNOPSIS_TYPE".into()),
            }
        };
        fields.push(FieldReadback {
            field: identity.field.as_str(),
            generation: identity.generation.to_string(),
            is_null: value.is_none(),
            value_digest: hex::encode(Sha256::digest(value.as_deref().unwrap_or("").as_bytes())),
        });
    }
    tx.commit().map_err(|_| "STAGE19_ROW_READ_END")?;
    Ok(RowReadback {
        id,
        incarnation: snapshot.incarnation,
        fields,
    })
}
#[tauri::command]
pub(crate) fn stage19_seed_editor(
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
) -> Result<[Uuid; 2], String> {
    if webview.label() != "main" || state.data_dir != super::launch::data_dir() {
        return Err("STAGE19_FIXTURE_SCOPE_REFUSED".into());
    }
    seed(&state.db, &state.data_dir)?;
    Ok(RECORDINGS)
}
#[tauri::command]
pub(crate) fn stage19_read_editor(
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
    recording_id: Uuid,
) -> Result<RowReadback, String> {
    if webview.label() != "main" || !RECORDINGS.contains(&recording_id) {
        return Err("STAGE19_FIXTURE_ROW_REFUSED".into());
    }
    read(&state.db, recording_id)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage19_fixture_uses_encrypted_real_insert_and_does_not_reseed_after_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.db");
        let db = medical_db::Database::open(&path, Some([31; 32])).unwrap();
        seed(&db, dir.path()).unwrap();
        let initial = read(&db, RECORDINGS[0]);
        assert!(
            initial.is_ok(),
            "STAGE19_EDITOR_FIXTURE_MUST_INSERT_REAL_IDENTITIES"
        );
        let conn = db.conn().unwrap();
        conn.execute(
            "UPDATE recordings SET transcript='SYNTHETIC_NEWER' WHERE id=?1",
            [RECORDINGS[0].to_string()],
        )
        .unwrap();
        drop(conn);
        let changed = read(&db, RECORDINGS[0]).unwrap();
        seed(&db, dir.path()).unwrap();
        let restored = read(&db, RECORDINGS[0]).unwrap();
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(&changed).unwrap(),
            "STAGE19_SEED_MUST_NOT_ERASE_EXISTING_WORK"
        );
        assert_ne!(&std::fs::read(path).unwrap()[..16], b"SQLite format 3\0");
    }
}
