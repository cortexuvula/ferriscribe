//! A2993-1: real schema-25 draft constraints and whole-transaction rollback.
use medical_core::types::recording::Recording;
use medical_db::{
    Database,
    content_identity::{ContentField, ContentIdentityRepo},
    generated_drafts::{ConflictReason, GeneratedDraftsRepo, NewGeneratedDraft},
    recordings::RecordingsRepo,
};
use rusqlite::{Connection, types::Value};
use uuid::Uuid;

fn rows(conn: &Connection) -> Vec<(String, Vec<Vec<Value>>)> {
    let names: Vec<String> = conn.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    names
        .into_iter()
        .map(|name| {
            let query = format!("SELECT * FROM \"{name}\"");
            let n = conn.prepare(&query).unwrap().column_count();
            let order = (1..=n).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
            let mut stmt = conn.prepare(&format!("{query} ORDER BY {order}")).unwrap();
            let values = stmt
                .query_map([], |r| {
                    (0..n).map(|i| r.get(i)).collect::<Result<Vec<Value>, _>>()
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            (name, values)
        })
        .collect()
}

#[test]
fn a2993_1_invalid_draft_insert_rolls_back_every_row() {
    const KEY: [u8; 32] = [0x93; 32];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.db");
    let db = Database::open(&path, Some(KEY)).unwrap();
    let id = Uuid::new_v4();
    {
        let conn = db.conn().unwrap();
        let mut rec = Recording::new("synthetic.wav", dir.path().join("absent.wav"));
        rec.id = id;
        RecordingsRepo::insert(&conn, &rec).unwrap();
        let incarnation = ContentIdentityRepo::snapshot(&conn, &id)
            .unwrap()
            .incarnation;
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: Uuid::new_v4(),
                recording_id: id,
                incarnation,
                field: ContentField::SoapNote,
                doc_type: "soap".into(),
                body: "COMPLETE synthetic body".into(),
                bound_metadata_json: "{}".into(),
                captured_target_generation: 0,
                captured_inputs_json: "{}".into(),
                observed_target_generation: 0,
                provider_name: "synthetic".into(),
                model_name: "synthetic".into(),
                conflict_reason: ConflictReason::FrontierDirtyOrUncertain,
                created_at: chrono::Utc::now(),
            },
        )
        .unwrap();
    }
    let cases = [
        ("invalid-field", "field", "'chat'", "CHECK"),
        ("invalid-lifecycle", "lifecycle_state", "'unknown'", "CHECK"),
        (
            "invalid-conflict-reason",
            "conflict_reason",
            "'unknown'",
            "CHECK",
        ),
        (
            "negative-captured-generation",
            "captured_target_generation",
            "-1",
            "CHECK",
        ),
        (
            "negative-observed-generation",
            "observed_target_generation",
            "-1",
            "CHECK",
        ),
        (
            "negative-applied-generation",
            "applied_result_generation",
            "-1",
            "CHECK",
        ),
        (
            "orphan-recording",
            "recording_id",
            "'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'",
            "FOREIGN KEY",
        ),
    ];
    let conn = db.conn().unwrap();
    assert_eq!(
        conn.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    let before = rows(&conn);
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(recording_generated_drafts)")
        .unwrap()
        .query_map([], |r| r.get(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (label, column, invalid, reason) in cases {
        let tx = medical_db::unchecked_transaction_immediate(&conn).unwrap();
        tx.execute(
            "UPDATE recordings SET transcript='MUST ROLLBACK' WHERE id=?1",
            [id.to_string()],
        )
        .unwrap();
        let expressions: Vec<String> = columns
            .iter()
            .map(|c| {
                if c == column {
                    invalid.to_string()
                } else if c == "draft_id" || c == "job_id" {
                    format!("'{}'", Uuid::new_v4())
                } else {
                    format!("\"{c}\"")
                }
            })
            .collect();
        let error = tx.execute(&format!("INSERT INTO recording_generated_drafts ({}) SELECT {} FROM recording_generated_drafts LIMIT 1", columns.join(","), expressions.join(",")), []).expect_err(label);
        assert!(error.to_string().contains(reason), "{label}: {error}");
        tx.rollback().unwrap();
        assert_eq!(
            rows(&conn),
            before,
            "{label}: whole database must roll back"
        );
        println!("A2993-1 {label}: genuine {reason} refusal, complete rollback");
    }
    drop(conn);
    drop(db);
    let reopened = Database::open(&path, Some(KEY)).unwrap();
    assert_eq!(
        rows(&reopened.conn().unwrap()),
        before,
        "durable reopen is exact"
    );
}
