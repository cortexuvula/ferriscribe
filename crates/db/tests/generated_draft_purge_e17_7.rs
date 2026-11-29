//! E17-7: the FOUR actual public purge APIs, durable three-state drafts,
//! activated post-cascade faults, same-connection recovery and reincarnation.
//! No production seams or substitute DELETE implementations. Synthetic only.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use medical_core::types::recording::Recording;
use medical_db::Database;
use medical_db::content_edit::{EditOperation, EditReceipt, EditReceiptRepo, ReceiptOutcome};
use medical_db::content_identity::{ContentField, ContentIdentityRepo, FieldMutationIdentity};
use medical_db::content_sync::ContentSyncRepo;
use medical_db::generated_drafts::{
    ConflictReason, DraftLifecycle, GeneratedDraftsRepo, NewGeneratedDraft,
};
use medical_db::recordings::RecordingsRepo;
use medical_db::vectors::VectorsRepo;
use rusqlite::{Connection, types::Value};
use uuid::Uuid;

const KEY: [u8; 32] = [0xE7; 32];
const CREATED: &str = "2026-01-01T00:00:00+00:00";
const DELETED: &str = "2026-01-02T00:00:00+00:00";
const PURGE_NOW: &str = "2026-03-01T00:00:00+00:00";

#[derive(Clone, Copy, Debug)]
enum Api {
    Plain,
    Ledger,
    Age,
    Snapshot,
}

impl Api {
    fn purge(self, conn: &Connection, id: Uuid) -> medical_db::DbResult<Vec<Uuid>> {
        match self {
            Self::Plain => RecordingsRepo::purge_soft_deleted(conn, &[id]),
            Self::Ledger => RecordingsRepo::purge_soft_deleted_with_ledger(conn, &[id]),
            Self::Age => RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
                conn,
                &[id],
                30,
                DateTime::parse_from_rfc3339(PURGE_NOW)
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            Self::Snapshot => {
                let (snapshot, protected) = RecordingsRepo::list_soft_deleted_snapshot(conn)?;
                assert_eq!(protected, 0);
                assert_eq!(snapshot.len(), 1, "nonempty exact-set production snapshot");
                assert_eq!(snapshot[0].id, id);
                let result =
                    RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(conn, &snapshot)?;
                assert!(result.changed.is_empty());
                assert!(result.protected.is_empty());
                Ok(result.purged.into_iter().map(|(id, _)| id).collect())
            }
        }
    }
}

struct Fixture {
    db: Database,
    path: PathBuf,
    id: Uuid,
    drafts: [Uuid; 3],
    audio: String,
}

fn field_identity(conn: &Connection, id: Uuid) -> FieldMutationIdentity {
    ContentIdentityRepo::snapshot(conn, &id)
        .unwrap()
        .fields
        .into_iter()
        .find(|f| f.field == ContentField::SoapNote)
        .unwrap()
}

fn make_fixture() -> Fixture {
    let dir = std::env::temp_dir().join(format!("e17-7-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("synthetic-encrypted.db");
    // A real encrypted on-disk DB, reopened before the purge: these are durable
    // generated-draft rows, not retry memory or in-transaction-only fixtures.
    let db = Database::open(&path, Some(KEY)).unwrap();
    let id = Uuid::new_v4();
    let audio = dir.join("synthetic-not-created.enc");
    let mut rec = Recording::new("synthetic.wav", audio.clone());
    rec.id = id;
    rec.created_at = DateTime::parse_from_rfc3339(CREATED)
        .unwrap()
        .with_timezone(&Utc);
    let mut drafts = Vec::new();
    {
        let conn = db.conn().unwrap();
        assert_eq!(
            conn.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        RecordingsRepo::insert(&conn, &rec).unwrap();
        let incarnation = ContentIdentityRepo::snapshot(&conn, &id)
            .unwrap()
            .incarnation;
        for lifecycle in [
            DraftLifecycle::Unapplied,
            DraftLifecycle::Applied,
            DraftLifecycle::Dismissed,
        ] {
            let current = field_identity(&conn, id);
            let job_id = Uuid::new_v4();
            let tx = conn.unchecked_transaction().unwrap();
            assert!(
                GeneratedDraftsRepo::insert_in_tx(
                    &tx,
                    &NewGeneratedDraft {
                        job_id,
                        recording_id: id,
                        incarnation,
                        field: ContentField::SoapNote,
                        doc_type: "soap".into(),
                        body: format!("synthetic {lifecycle:?} generated body"),
                        bound_metadata_json: r#"{"metadata_patch":{"synthetic_draft":true}}"#
                            .into(),
                        captured_target_generation: current.generation,
                        captured_inputs_json: "{}".into(),
                        observed_target_generation: current.generation,
                        provider_name: "synthetic-provider".into(),
                        model_name: "synthetic-model".into(),
                        conflict_reason: ConflictReason::FrontierDirtyOrUncertain,
                        created_at: rec.created_at,
                    }
                )
                .unwrap()
                .is_none()
            );
            let draft = GeneratedDraftsRepo::find_by_job_id(&tx, &job_id)
                .unwrap()
                .unwrap();
            match lifecycle {
                DraftLifecycle::Unapplied => {}
                DraftLifecycle::Applied => {
                    let result = GeneratedDraftsRepo::apply_in_tx(
                        &tx,
                        &draft.draft_id,
                        Uuid::new_v4(),
                        CREATED,
                    )
                    .unwrap();
                    assert_eq!(result.generation, current.generation + 1);
                }
                DraftLifecycle::Dismissed => {
                    GeneratedDraftsRepo::dismiss_in_tx(&tx, &draft.draft_id, CREATED).unwrap()
                }
            }
            tx.commit().unwrap();
            drafts.push(draft.draft_id);
        }
        // Retain a real edit receipt as well as identities and drafts. The
        // semantic mutation and receipt share one transaction.
        let expected = field_identity(&conn, id);
        let tx = conn.unchecked_transaction().unwrap();
        ContentIdentityRepo::verify_in_tx(&tx, &expected).unwrap();
        tx.execute(
            "UPDATE recordings SET soap_note = 'synthetic clinician text' WHERE id = ?1",
            [id.to_string()],
        )
        .unwrap();
        let result = ContentIdentityRepo::advance_in_tx(&tx, &id, ContentField::SoapNote).unwrap();
        EditReceiptRepo::insert_in_tx(
            &tx,
            &EditReceipt {
                operation: EditOperation {
                    operation_id: Uuid::new_v4(),
                    app_epoch: Uuid::new_v4(),
                    session_id: Uuid::new_v4(),
                    recording_id: id,
                    incarnation,
                    field: ContentField::SoapNote,
                    sequence: 1,
                    expected_generation: expected.generation,
                },
                value_digest: EditOperation::value_digest("synthetic clinician text"),
                result_generation: result.generation,
                outcome: ReceiptOutcome::Applied,
            },
        )
        .unwrap();
        tx.commit().unwrap();
        for i in 0..2 {
            VectorsRepo::insert_chunk(
                &conn,
                &format!("{id}-chunk-{i}"),
                &id.to_string(),
                "synthetic chunk",
                None,
                i,
                "{}",
            )
            .unwrap();
        }
        ContentSyncRepo::set_pending_file_removals(&conn, &[]).unwrap();
    }
    drop(db);
    let db = Database::open(&path, Some(KEY)).unwrap();
    let fixture = Fixture {
        db,
        path,
        id,
        drafts: drafts.try_into().unwrap(),
        audio: audio.to_string_lossy().into_owned(),
    };
    {
        let conn = fixture.db.conn().unwrap();
        fixture.assert_present(&conn);
    }
    fixture
}

fn table_rows(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .unwrap();
    let cols = stmt.column_count();
    stmt.query_map([], |row| (0..cols).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn dependent_rows(conn: &Connection) -> Vec<Vec<Vec<Value>>> {
    [
        "recording_content_identity",
        "recording_field_mutations",
        "recording_edit_receipts",
        "recording_generated_drafts",
    ]
    .iter()
    .map(|t| table_rows(conn, t))
    .collect()
}

fn full_state(conn: &Connection) -> Vec<Vec<Vec<Value>>> {
    [
        "recordings",
        "recording_content_identity",
        "recording_field_mutations",
        "recording_edit_receipts",
        "recording_generated_drafts",
        "document_chunks",
        "recording_field_revisions",
        "purged_recordings",
        "sync_state",
    ]
    .iter()
    .map(|t| table_rows(conn, t))
    .collect()
}

impl Fixture {
    fn assert_present(&self, conn: &Connection) {
        assert_eq!(table_rows(conn, "recordings").len(), 1);
        assert_eq!(table_rows(conn, "recording_content_identity").len(), 1);
        assert_eq!(
            table_rows(conn, "recording_field_mutations").len(),
            ContentField::ALL.len()
        );
        assert_eq!(
            EditReceiptRepo::count_for_recording(conn, &self.id).unwrap(),
            1
        );
        assert_eq!(table_rows(conn, "document_chunks").len(), 2);
        let rows = GeneratedDraftsRepo::list_for_recording(conn, &self.id, true, None).unwrap();
        assert_eq!(rows.len(), 3);
        for (id, lifecycle) in self.drafts.iter().zip([
            DraftLifecycle::Unapplied,
            DraftLifecycle::Applied,
            DraftLifecycle::Dismissed,
        ]) {
            let draft = rows.iter().find(|d| d.draft_id == *id).unwrap();
            assert_eq!(draft.lifecycle_state, lifecycle);
            assert_eq!(
                draft.body,
                format!("synthetic {lifecycle:?} generated body")
            );
            assert_eq!(
                draft.bound_metadata_json,
                r#"{"metadata_patch":{"synthetic_draft":true}}"#
            );
            assert_eq!(
                draft.resolved_at.is_some(),
                lifecycle != DraftLifecycle::Unapplied
            );
            assert_eq!(
                draft.applied_operation_id.is_some(),
                lifecycle == DraftLifecycle::Applied
            );
            assert_eq!(
                draft.applied_result_generation.is_some(),
                lifecycle == DraftLifecycle::Applied
            );
        }
    }

    fn trash(&self, conn: &Connection) {
        RecordingsRepo::soft_delete(conn, &self.id).unwrap();
        // Backdating is fixture setup, not a purge substitute. Preserve the
        // external-content FTS invariant around its UPDATE trigger, matching
        // the established Stage08 synthetic retention fixture.
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute(
            "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name FROM recordings WHERE id = ?1",
            [self.id.to_string()],
        ).unwrap();
        tx.execute(
            "UPDATE recordings SET deleted_at = ?1 WHERE id = ?2",
            rusqlite::params![DELETED, self.id.to_string()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name FROM recordings WHERE id = ?1",
            [self.id.to_string()],
        ).unwrap();
        tx.commit().unwrap();
    }

    fn assert_purged(&self, conn: &Connection, api: Api) {
        for table in [
            "recordings",
            "recording_content_identity",
            "recording_field_mutations",
            "recording_edit_receipts",
            "recording_generated_drafts",
            "document_chunks",
        ] {
            assert!(
                table_rows(conn, table).is_empty(),
                "{api:?}: {table} must cascade atomically"
            );
        }
        let queue = ContentSyncRepo::get_pending_file_removals(conn).unwrap();
        assert_eq!(queue.len(), 1, "nonempty binding must reach the outbox");
        assert_eq!(queue[0].path, self.audio);
        assert_eq!(
            table_rows(conn, "purged_recordings").len(),
            usize::from(!matches!(api, Api::Plain))
        );
        assert!(conn.is_autocommit());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            0
        );
    }
}

fn cascade_retention_and_reincarnation(api: Api) {
    let f = make_fixture();
    let conn = f.db.conn().unwrap();
    let original = dependent_rows(&conn);
    let stale_identity = field_identity(&conn, f.id);
    f.trash(&conn);
    f.assert_present(&conn);
    assert_eq!(
        dependent_rows(&conn),
        original,
        "soft-delete retains ALL lifecycle rows byte-for-byte"
    );
    // Trash refuses Active apply/dismiss and leaves every dependent untouched.
    let tx = conn.unchecked_transaction().unwrap();
    assert!(GeneratedDraftsRepo::apply_in_tx(&tx, &f.drafts[0], Uuid::new_v4(), CREATED).is_err());
    assert!(GeneratedDraftsRepo::dismiss_in_tx(&tx, &f.drafts[0], CREATED).is_err());
    tx.rollback().unwrap();
    assert_eq!(dependent_rows(&conn), original);
    RecordingsRepo::restore(&conn, &f.id).unwrap();
    assert_eq!(
        dependent_rows(&conn),
        original,
        "restore retains all three states"
    );
    f.assert_present(&conn);
    f.trash(&conn);
    assert_eq!(api.purge(&conn, f.id).unwrap(), vec![f.id]);
    f.assert_purged(&conn, api);

    // Reuse the UUID through the real INSERT boundary. Generation may collide;
    // incarnation must not. Old draft IDs must never write the replacement.
    let mut replacement =
        Recording::new("replacement.wav", f.path.with_extension("replacement.enc"));
    replacement.id = f.id;
    RecordingsRepo::insert(&conn, &replacement).unwrap();
    let fresh = field_identity(&conn, f.id);
    assert_ne!(fresh.incarnation, stale_identity.incarnation);
    let before = full_state(&conn);
    assert!(ContentIdentityRepo::verify_in_tx(&conn, &stale_identity).is_err());
    for old_id in f.drafts {
        let tx = conn.unchecked_transaction().unwrap();
        let err =
            GeneratedDraftsRepo::apply_in_tx(&tx, &old_id, Uuid::new_v4(), CREATED).unwrap_err();
        assert!(
            matches!(err, medical_db::DbError::NotFound(_)),
            "stale Apply must refuse missing cascaded draft: {err}"
        );
        tx.rollback().unwrap();
    }
    assert_eq!(
        full_state(&conn),
        before,
        "stale identities/Apply cannot mutate the reincarnation"
    );
}

#[derive(Clone, Copy)]
enum Fault {
    Chunk,
    Outbox,
}

fn fault_rollback_and_recovery(api: Api, fault: Fault) {
    let f = make_fixture();
    let conn = f.db.conn().unwrap();
    f.trash(&conn);
    f.assert_present(&conn);
    // Both triggers are deliberately after the recordings DELETE/FK cascades:
    // matching the marker proves the fault activated, not just a generic Err.
    let (sql, marker) = match fault {
        Fault::Chunk => (
            "CREATE TEMP TRIGGER e17_7_fault BEFORE DELETE ON document_chunks BEGIN SELECT RAISE(ABORT, 'E17_7_CHUNK_FAULT'); END",
            "E17_7_CHUNK_FAULT",
        ),
        Fault::Outbox => (
            "CREATE TEMP TRIGGER e17_7_fault BEFORE INSERT ON sync_state WHEN NEW.key = 'pending_file_removals' BEGIN SELECT RAISE(ABORT, 'E17_7_OUTBOX_FAULT'); END",
            "E17_7_OUTBOX_FAULT",
        ),
    };
    conn.execute_batch(sql).unwrap();
    let before = full_state(&conn);
    let error = api.purge(&conn, f.id).unwrap_err();
    assert!(
        error.to_string().contains(marker),
        "required activated fault {marker}, got {error}"
    );
    assert!(
        conn.is_autocommit(),
        "failed purge must release its transaction"
    );
    assert_eq!(
        full_state(&conn),
        before,
        "recording + identities + receipt + ALL THREE draft states + chunks + outbox roll back byte-for-byte"
    );
    f.assert_present(&conn);
    conn.execute_batch("DROP TRIGGER e17_7_fault").unwrap();
    assert_eq!(
        api.purge(&conn, f.id).unwrap(),
        vec![f.id],
        "same-connection retry, no pool reconnect"
    );
    f.assert_purged(&conn, api);
}

macro_rules! witnesses {
    ($cascade:ident, $chunk:ident, $outbox:ident, $api:expr) => {
        #[test]
        fn $cascade() {
            cascade_retention_and_reincarnation($api);
        }
        #[test]
        fn $chunk() {
            fault_rollback_and_recovery($api, Fault::Chunk);
        }
        #[test]
        fn $outbox() {
            fault_rollback_and_recovery($api, Fault::Outbox);
        }
    };
}

witnesses!(
    e17_7_purge_soft_deleted_three_states_retention_cascade_reincarnation,
    e17_7_purge_soft_deleted_chunk_rollback_recovery,
    e17_7_purge_soft_deleted_outbox_rollback_recovery,
    Api::Plain
);
witnesses!(
    e17_7_purge_soft_deleted_with_ledger_three_states_retention_cascade_reincarnation,
    e17_7_purge_soft_deleted_with_ledger_chunk_rollback_recovery,
    e17_7_purge_soft_deleted_with_ledger_outbox_rollback_recovery,
    Api::Ledger
);
witnesses!(
    e17_7_purge_soft_deleted_older_than_with_ledger_three_states_retention_cascade_reincarnation,
    e17_7_purge_soft_deleted_older_than_with_ledger_chunk_rollback_recovery,
    e17_7_purge_soft_deleted_older_than_with_ledger_outbox_rollback_recovery,
    Api::Age
);
witnesses!(
    e17_7_purge_soft_deleted_snapshot_with_ledger_three_states_retention_cascade_reincarnation,
    e17_7_purge_soft_deleted_snapshot_with_ledger_chunk_rollback_recovery,
    e17_7_purge_soft_deleted_snapshot_with_ledger_outbox_rollback_recovery,
    Api::Snapshot
);
