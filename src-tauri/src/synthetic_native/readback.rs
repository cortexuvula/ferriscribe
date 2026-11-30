//! Typed, content-free readback of authoritative encrypted synthetic rows.
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize)]
pub(crate) struct DatabaseObservation {
    pub cipher_active: bool,
    pub table_rows: BTreeMap<&'static str, u64>,
    pub digest: String,
}

pub(crate) fn observe(db: &medical_db::Database) -> Result<DatabaseObservation, String> {
    observe_mode(db, false)
}
/// Restore rewrites ONLY recordings.audio_path. All other columns, including
/// complete draft/receipt bodies and identities, remain in this digest.
pub(crate) fn observe_logical(db: &medical_db::Database) -> Result<DatabaseObservation, String> {
    observe_mode(db, true)
}
fn observe_mode(
    db: &medical_db::Database,
    remapped_audio: bool,
) -> Result<DatabaseObservation, String> {
    use rusqlite::types::ValueRef;
    use sha2::{Digest, Sha256};
    let conn = db.conn().map_err(|_| "STAGE19_READBACK_CONNECTION")?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|_| "STAGE19_READBACK_BEGIN")?;
    let cipher: String = tx
        .query_row("PRAGMA cipher_version", [], |row| row.get(0))
        .map_err(|_| "STAGE19_READBACK_CIPHER")?;
    if cipher.is_empty() {
        return Err("STAGE19_READBACK_CIPHER_REQUIRED".into());
    }
    let mut digest = Sha256::new();
    digest.update(b"stage19.synthetic-content/v1");
    let mut table_rows = BTreeMap::new();
    for table in [
        "recordings",
        "recording_content_identity",
        "recording_field_mutations",
        "recording_edit_receipts",
        "recording_generated_drafts",
    ] {
        let header = tx
            .prepare(&format!("SELECT * FROM {table}"))
            .map_err(|_| "STAGE19_READBACK_SCHEMA")?;
        let columns = header.column_count();
        let audio_column = if remapped_audio && table == "recordings" {
            header
                .column_names()
                .iter()
                .position(|name| *name == "audio_path")
        } else {
            None
        };
        digest.update((table.len() as u64).to_le_bytes());
        digest.update(table.as_bytes());
        digest.update((columns as u64).to_le_bytes());
        for column in header.column_names() {
            digest.update((column.len() as u64).to_le_bytes());
            digest.update(column.as_bytes());
        }
        drop(header);
        let order = (1..=columns)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let mut stmt = tx
            .prepare(&format!("SELECT * FROM {table} ORDER BY {order}"))
            .map_err(|_| "STAGE19_READBACK_PREPARE")?;
        let mut rows = stmt.query([]).map_err(|_| "STAGE19_READBACK_QUERY")?;
        let mut count = 0_u64;
        while let Some(row) = rows.next().map_err(|_| "STAGE19_READBACK_ROW")? {
            count = count.checked_add(1).ok_or("STAGE19_READBACK_OVERFLOW")?;
            if count > 10000 {
                return Err("STAGE19_READBACK_FIXTURE_TOO_LARGE".into());
            }
            for index in 0..columns {
                if audio_column == Some(index) {
                    // This is an explicit restore-only location exclusion, not
                    // a payload/count shortcut. The restored audio is separately
                    // authenticated and checked at its actual remapped path.
                    digest.update(b"stage19:authorized-audio-path-remap");
                    continue;
                }
                match row.get_ref(index).map_err(|_| "STAGE19_READBACK_VALUE")? {
                    ValueRef::Null => digest.update([0]),
                    ValueRef::Integer(value) => {
                        digest.update([1]);
                        digest.update(value.to_le_bytes());
                    }
                    ValueRef::Real(value) => {
                        digest.update([2]);
                        digest.update(value.to_bits().to_le_bytes());
                    }
                    ValueRef::Text(value) => {
                        digest.update([3]);
                        digest.update((value.len() as u64).to_le_bytes());
                        digest.update(value);
                    }
                    ValueRef::Blob(value) => {
                        digest.update([4]);
                        digest.update((value.len() as u64).to_le_bytes());
                        digest.update(value);
                    }
                }
            }
        }
        digest.update(count.to_le_bytes());
        table_rows.insert(table, count);
    }
    tx.commit().map_err(|_| "STAGE19_READBACK_END")?;
    Ok(DatabaseObservation {
        cipher_active: true,
        table_rows,
        digest: format!("{:x}", digest.finalize()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage19_readback_detects_changed_payload_at_equal_counts_without_exposing_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.db");
        let db = medical_db::Database::open(&path, Some([31; 32])).unwrap();
        let conn = db.conn().unwrap();
        let mut row = medical_core::types::recording::Recording::new(
            "SYNTHETIC.wav",
            dir.path().join("SYNTHETIC.wav"),
        );
        row.transcript = Some("SYNTHETIC_PAYLOAD_ALPHA".into());
        medical_db::recordings::RecordingsRepo::insert(&conn, &row).unwrap();
        drop(conn);
        let before = observe(&db).unwrap();
        assert!(before.cipher_active);
        assert_eq!(before.table_rows["recordings"], 1);
        let conn = db.conn().unwrap();
        conn.execute(
            "UPDATE recordings SET transcript=?1 WHERE id=?2",
            ["SYNTHETIC_PAYLOAD_BRAVO", &row.id.to_string()],
        )
        .unwrap();
        drop(conn);
        let after = observe(&db).unwrap();
        assert_eq!(after.table_rows, before.table_rows);
        assert_ne!(
            after.digest, before.digest,
            "E19_EQUAL_COUNTS_MUST_NOT_HIDE_CHANGED_PAYLOAD"
        );
        assert_eq!(
            after.digest,
            observe(&db).unwrap().digest,
            "E19_READBACK_MUST_BE_DETERMINISTIC"
        );
        let rendered = serde_json::to_string(&after).unwrap();
        assert!(!rendered.contains("SYNTHETIC_PAYLOAD"));
        assert!(!rendered.contains(&row.id.to_string()));
        assert_ne!(&std::fs::read(path).unwrap()[..16], b"SQLite format 3\0");
    }
}
