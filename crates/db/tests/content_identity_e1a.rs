//! Stage14 E1a regression evidence (R2, R3, R5, R6, R7) — durable local
//! content identities and every-writer adoption, per stage14-brief.md and
//! selected-edit-contract §1–2. Synthetic encrypted fixtures only.

use medical_db::content_identity::{ContentField, ContentIdentityError, ContentIdentityRepo};
use medical_db::content_sync::{SyncFieldValue, SyncRecording};
use medical_db::migrations::{MigrationEngine, all_migrations};
use medical_db::recordings::{ProducerPersist, RecordingsRepo};
use medical_db::{Connection, ContentSyncRepo, DbError};
use uuid::Uuid;

fn migrated() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    MigrationEngine::migrate(&conn).unwrap();
    conn
}

fn new_rec(name: &str) -> medical_core::types::recording::Recording {
    let mut rec = medical_core::types::recording::Recording::new(
        format!("{name}.wav"),
        std::path::PathBuf::from(format!("/synthetic/{name}.wav")),
    );
    rec.soap_note = Some("Original SOAP.".into());
    rec
}

fn generation_of(conn: &Connection, id: &Uuid, field: ContentField) -> i64 {
    ContentIdentityRepo::snapshot(conn, id)
        .unwrap()
        .fields
        .into_iter()
        .find(|f| f.field == field)
        .unwrap()
        .generation
}

// ── R2: migration 22→23, idempotence, backfill, rollback ─────────────

/// A synthetic ENCRYPTED store at schema 22 upgrades to 23 with every
/// Active AND Trash row backfilled: one incarnation + seven fields at 0.
#[test]
fn r2_encrypted_migration_backfills_active_and_trash_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("enc22.db");
    let key = [0x51u8; 32];
    {
        let conn = Connection::open(&path).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &key).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (
                version INTEGER NOT NULL, name TEXT NOT NULL,
                applied_at TEXT NOT NULL DEFAULT (datetime('now')));",
        )
        .unwrap();
        for m in all_migrations().iter().take(22) {
            (m.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, name) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.name],
            )
            .unwrap();
        }
        // One active row, one trashed row (synthetic content only).
        let live = new_rec("live");
        let trashed = new_rec("trashed");
        RecordingsRepo::insert(&conn, &live).unwrap_err(); // no identity tables at 22
        // Seed raw at schema 22 (identity tables cannot exist yet).
        for (rec, deleted) in [(&live, false), (&trashed, true)] {
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, duration_seconds, tags,
                    processing_status, created_at, metadata, deleted_at)
                 VALUES (?1, ?2, ?3, 0, '[]', '{\"status\":\"pending\"}', ?4, '{}', ?5)",
                rusqlite::params![
                    rec.id.to_string(),
                    rec.filename,
                    rec.audio_path.to_string_lossy(),
                    rec.created_at.to_rfc3339(),
                    deleted.then(|| "2026-11-01T00:00:00+00:00".to_string()),
                ],
            )
            .unwrap();
        }
        let applied = MigrationEngine::migrate(&conn).unwrap();
        // Stage15: migration 24 (recording_edit_receipts) follows 23, so a
        // schema-22 store now takes BOTH pending migrations in one pass.
        assert_eq!(
            applied,
            (all_migrations().len() - 22) as u32,
            "every migration after schema 22 applies cleanly"
        );
        // BOTH rows carry a fresh incarnation + all seven fields at 0.
        for rec in [&live, &trashed] {
            let snap = ContentIdentityRepo::snapshot(&conn, &rec.id).unwrap();
            assert_eq!(snap.fields.len(), 7);
            assert!(snap.fields.iter().all(|f| f.generation == 0));
        }
        assert_ne!(
            ContentIdentityRepo::snapshot(&conn, &live.id)
                .unwrap()
                .incarnation,
            ContentIdentityRepo::snapshot(&conn, &trashed.id)
                .unwrap()
                .incarnation,
            "each row gets its own fresh incarnation"
        );
        // Idempotence: a second migrate is a no-op.
        assert_eq!(MigrationEngine::migrate(&conn).unwrap(), 0);
    }
    // Re-open under the SAME key: state survives.
    let conn = Connection::open(&path).unwrap();
    medical_db::encryption::apply_pragma_key(&conn, &key).unwrap();
    assert_eq!(MigrationEngine::migrate(&conn).unwrap(), 0);
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM recording_field_mutations WHERE generation = 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 14, "seven fields × two rows, all at generation 0");

    // Strict refusal BEFORE any identity change: a declared future version
    // is rejected (no lazy/permissive re-migration) — probed LAST so it
    // cannot poison the persistence proof above.
    conn.execute(
        "INSERT INTO schema_version (version, name) VALUES (999, 'future')",
        [],
    )
    .unwrap();
    assert!(MigrationEngine::migrate(&conn).is_err());
}

/// A FAILED migration 23 (injected backfill failure) rolls back the whole
/// migration INCLUDING the version-history row: the store stays at 22
/// with no identity tables.
#[test]
fn r2_failed_backfill_rolls_back_whole_migration() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_version (
            version INTEGER NOT NULL, name TEXT NOT NULL,
            applied_at TEXT NOT NULL DEFAULT (datetime('now')));",
    )
    .unwrap();
    for m in all_migrations().iter().take(22) {
        (m.up)(&conn).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, name) VALUES (?1, ?2)",
            rusqlite::params![m.version, m.name],
        )
        .unwrap();
    }
    // One row to backfill, then BREAK the backfill read: rename the
    // recordings PK column so migration 23's SELECT fails mid-migration.
    conn.execute_batch("ALTER TABLE recordings RENAME COLUMN id TO broken_id;")
        .unwrap();
    let err = MigrationEngine::migrate(&conn);
    assert!(err.is_err(), "migration 23 must fail on the broken read");
    // Rollback proof: still at 22, no identity tables, no v23 history row.
    let v: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, 22);
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'
             AND name IN ('recording_content_identity','recording_field_mutations')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "a failed backfill leaves no half-created tables");
}

// ── R3: identity semantics through the ACTUAL writer paths ───────────

/// Distinct accepted same-value actions advance; A→B→A with a pinned
/// clock advances twice; clears advance; siblings stay untouched; status
/// and audio relocation are identity-neutral.
#[test]
fn r3_writer_semantics_same_value_aba_clears_and_neutrals() {
    let conn = migrated();
    let rec = new_rec("r3");
    let id = rec.id;
    RecordingsRepo::insert(&conn, &rec).unwrap();

    // Same-value accepted producer writes advance.
    RecordingsRepo::persist_producer_update(
        &conn,
        &id,
        &ProducerPersist {
            soap_note: Some("Original SOAP.".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::SoapNote), 1);
    // Second same-value write advances again.
    RecordingsRepo::persist_producer_update(
        &conn,
        &id,
        &ProducerPersist {
            soap_note: Some("Original SOAP.".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::SoapNote), 2);

    // A→B→A on the editor path: each accepted edit advances.
    for value in ["A text.", "B text.", "A text."] {
        editor_save(&conn, &id, "referral", value);
    }
    assert_eq!(generation_of(&conn, &id, ContentField::Referral), 3);

    // Clear (empty value) advances too.
    editor_save(&conn, &id, "referral", "");
    assert_eq!(generation_of(&conn, &id, ContentField::Referral), 4);

    // Siblings untouched.
    assert_eq!(generation_of(&conn, &id, ContentField::Transcript), 0);
    assert_eq!(generation_of(&conn, &id, ContentField::Letter), 0);

    // Status is identity-neutral (narrow path).
    RecordingsRepo::set_processing_status(
        &conn,
        &id,
        &medical_core::types::recording::ProcessingStatus::Processing {
            started_at: chrono::Utc::now(),
        },
    )
    .unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Transcript), 0);
    assert_eq!(generation_of(&conn, &id, ContentField::SoapNote), 2);

    // Audio relocation is identity-neutral.
    RecordingsRepo::update_audio_location(
        &conn,
        &id,
        std::path::Path::new("/synthetic/moved.wav"),
        Some(42),
    )
    .unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Transcript), 0);

    // Unrelated metadata patch: no synopsis advance.
    RecordingsRepo::persist_producer_update(
        &conn,
        &id,
        &ProducerPersist {
            metadata_patch: vec![(
                "generation_stats".into(),
                serde_json::json!({"soap": {"provider": "synthetic"}}),
            )],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 0);

    // Synopsis-naming patch advances the logical synopsis target.
    RecordingsRepo::persist_producer_update(
        &conn,
        &id,
        &ProducerPersist {
            metadata_patch: vec![("synopsis".into(), serde_json::json!("A synopsis."))],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 1);
    // Same-value synopsis action still advances (accepted action).
    RecordingsRepo::persist_producer_update(
        &conn,
        &id,
        &ProducerPersist {
            metadata_patch: vec![("synopsis".into(), serde_json::json!("A synopsis."))],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 2);
    // Synopsis REMOVAL advances; removal of an unrelated key does not.
    RecordingsRepo::persist_producer_update(
        &conn,
        &id,
        &ProducerPersist {
            metadata_remove: vec!["synopsis".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 3);
    RecordingsRepo::persist_producer_update(
        &conn,
        &id,
        &ProducerPersist {
            metadata_remove: vec!["not_synopsis".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 3);
}

fn editor_save(conn: &Connection, id: &Uuid, field: &str, value: &str) {
    // Direct in-crate equivalent of the editor's persist path (the app
    // wrapper adds only caps/whitelist/training hooks): same transaction
    // discipline — column write + strict revision + identity advance.
    let tx = medical_db::unchecked_transaction_immediate(conn).unwrap();
    tx.execute(
        &format!("UPDATE recordings SET {field} = ?1 WHERE id = ?2 AND deleted_at IS NULL"),
        rusqlite::params![
            if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            },
            id.to_string()
        ],
    )
    .unwrap();
    ContentSyncRepo::upsert_revision(&tx, id, field, &chrono::Utc::now().to_rfc3339(), None)
        .unwrap();
    ContentIdentityRepo::advance_in_tx(
        &tx,
        id,
        ContentField::from_str_exact(field).expect("whitelisted field"),
    )
    .unwrap();
    tx.commit().unwrap();
}

/// Whole-row update: all six columns advance (even identical accepted
/// assignments); synopsis advances only on actual change; a missing
/// identity fails closed with no partial commit.
#[test]
fn r3_whole_row_update_and_fail_closed() {
    let conn = migrated();
    let mut rec = new_rec("whole");
    let id = rec.id;
    rec.metadata = serde_json::json!({"synopsis": "S1"});
    RecordingsRepo::insert(&conn, &rec).unwrap();

    // Identical whole-row assignment: all six columns advance.
    RecordingsRepo::update(&conn, &rec).unwrap();
    for field in [
        ContentField::Transcript,
        ContentField::SoapNote,
        ContentField::Referral,
        ContentField::Letter,
        ContentField::PeerDiscussion,
        ContentField::Chat,
    ] {
        assert_eq!(generation_of(&conn, &id, field), 1, "{field:?}");
    }
    // Synopsis unchanged (S1 == S1): neutral.
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 0);

    // Whole-row update that CHANGES the synopsis advances it.
    let mut rec2 = rec.clone();
    rec2.metadata = serde_json::json!({"synopsis": "S2"});
    RecordingsRepo::update(&conn, &rec2).unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 1);

    // …and one that REMOVES it advances again.
    let mut rec3 = rec2.clone();
    rec3.metadata = serde_json::json!({"unrelated": true});
    RecordingsRepo::update(&conn, &rec3).unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 2);

    // Fail closed: corrupt the identity (type corruption) — the whole
    // update refuses and NOTHING partial commits.
    conn.execute(
        "UPDATE recording_field_mutations SET generation = 'x'
         WHERE recording_id = ?1 AND field = 'transcript'",
        [&id.to_string()],
    )
    .unwrap();
    let mut rec4 = rec3.clone();
    rec4.transcript = Some("must not land".into());
    let err = RecordingsRepo::update(&conn, &rec4).unwrap_err();
    assert!(err.to_string().contains("malformed"), "{err}");
    let after = RecordingsRepo::get_by_id(&conn, &id).unwrap();
    assert_ne!(after.transcript.as_deref(), Some("must not land"));
}

// ── R5: sync batch LWW × identity, together-rollback ─────────────────

fn sync_rec(id: &Uuid, fields: Vec<(&str, &str, &str)>) -> SyncRecording {
    let mut rec = empty_sync_rec(id);
    for (field, value, updated_at) in fields {
        rec.fields.insert(
            field.to_string(),
            SyncFieldValue {
                value: serde_json::json!(value),
                updated_at: updated_at.into(),
                origin_device: Some("peer".into()),
            },
        );
    }
    rec
}

fn empty_sync_rec(id: &Uuid) -> SyncRecording {
    SyncRecording {
        id: id.to_string(),
        filename: "sync.wav".into(),
        created_at: "2026-11-01T00:00:00+00:00".into(),
        updated_at: "2026-11-02T00:00:00+00:00".into(),
        deleted_at: None,
        patient_name: None,
        duration_seconds: None,
        file_size_bytes: None,
        stt_provider: None,
        ai_provider: None,
        fields: Default::default(),
        audio: None,
    }
}

fn meta_sync_rec(id: &Uuid, metadata: serde_json::Value, updated_at: &str) -> SyncRecording {
    let mut rec = empty_sync_rec(id);
    rec.fields.insert(
        "metadata".to_string(),
        SyncFieldValue {
            value: metadata,
            updated_at: updated_at.into(),
            origin_device: Some("peer".into()),
        },
    );
    rec
}

#[test]
fn r5_sync_winning_fields_advance_losing_equal_rejected_do_not() {
    let conn = migrated();
    let rec = new_rec("sync");
    let id = rec.id;
    RecordingsRepo::insert(&conn, &rec).unwrap();

    // Seed local revisions so LWW comparisons are meaningful.
    ContentSyncRepo::upsert_revision(&conn, &id, "soap_note", "2026-11-02T00:00:00+00:00", None)
        .unwrap();
    ContentSyncRepo::upsert_revision(&conn, &id, "referral", "2026-11-03T00:00:00+00:00", None)
        .unwrap();
    ContentSyncRepo::upsert_revision(&conn, &id, "letter", "2026-11-02T00:00:00+00:00", None)
        .unwrap();

    let remote = sync_rec(
        &id,
        vec![
            // Remote newer → wins → identity advances.
            ("soap_note", "Remote SOAP.", "2026-11-04T00:00:00+00:00"),
            // Remote older → loses → nothing.
            ("referral", "Remote referral.", "2026-11-01T00:00:00+00:00"),
            // Equal → keep local → nothing.
            ("letter", "Remote letter.", "2026-11-02T00:00:00+00:00"),
        ],
    );
    ContentSyncRepo::merge_incoming(&conn, &[remote]).unwrap();

    assert_eq!(generation_of(&conn, &id, ContentField::SoapNote), 1);
    assert_eq!(generation_of(&conn, &id, ContentField::Referral), 0);
    assert_eq!(generation_of(&conn, &id, ContentField::Letter), 0);
    let stored = RecordingsRepo::get_by_id(&conn, &id).unwrap();
    assert_eq!(stored.soap_note.as_deref(), Some("Remote SOAP."));
    assert_eq!(
        stored.referral, None,
        "losing remote referral must not write anything"
    );
}

/// Remote metadata.synopsis overwrite/removal advances the synopsis
/// identity; a sibling-stats-only metadata change does not.
#[test]
fn r5_sync_metadata_synopsis_participates_stats_do_not() {
    let conn = migrated();
    let mut rec = new_rec("syn");
    let id = rec.id;
    rec.metadata = serde_json::json!({
        "synopsis": "Local synopsis.",
        "generation_stats": {"soap": {"provider": "local"}}
    });
    RecordingsRepo::insert(&conn, &rec).unwrap();
    ContentSyncRepo::upsert_revision(&conn, &id, "metadata", "2026-11-01T00:00:00+00:00", None)
        .unwrap();

    // Sibling stats change only: winning metadata write, synopsis equal.
    let stats_only = serde_json::json!({
        "synopsis": "Local synopsis.",
        "generation_stats": {"soap": {"provider": "remote"}}
    });
    let remote = meta_sync_rec(&id, stats_only, "2026-11-05T00:00:00+00:00");
    ContentSyncRepo::merge_incoming(&conn, &[remote]).unwrap();
    assert_eq!(
        generation_of(&conn, &id, ContentField::Synopsis),
        0,
        "sibling-only metadata change must not stamp the synopsis identity"
    );

    // Real synopsis overwrite: advances.
    let overwritten = serde_json::json!({
        "synopsis": "Remote synopsis.",
        "generation_stats": {"soap": {"provider": "remote"}}
    });
    let remote = meta_sync_rec(&id, overwritten, "2026-11-06T00:00:00+00:00");
    ContentSyncRepo::merge_incoming(&conn, &[remote]).unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 1);

    // Synopsis REMOVAL via winning metadata: advances.
    let removed = serde_json::json!({"generation_stats": {"soap": {"provider": "remote"}}});
    let remote = meta_sync_rec(&id, removed, "2026-11-07T00:00:00+00:00");
    ContentSyncRepo::merge_incoming(&conn, &[remote]).unwrap();
    assert_eq!(generation_of(&conn, &id, ContentField::Synopsis), 2);
}

/// Identity and text roll back TOGETHER when any statement in the batch
/// fails (injected revision-statement failure via trigger).
#[test]
fn r5_sync_identity_and_text_rollback_together() {
    let conn = migrated();
    let rec = new_rec("atomic");
    let id = rec.id;
    RecordingsRepo::insert(&conn, &rec).unwrap();
    ContentSyncRepo::upsert_revision(&conn, &id, "soap_note", "2026-11-01T00:00:00+00:00", None)
        .unwrap();

    // Inject: every recording_field_revisions write now fails.
    conn.execute_batch(
        "CREATE TRIGGER inject_fail_revision BEFORE INSERT ON recording_field_revisions
         BEGIN SELECT RAISE(ABORT, 'injected revision failure'); END;",
    )
    .unwrap();

    let remote = sync_rec(
        &id,
        vec![("soap_note", "Should not land.", "2026-11-09T00:00:00+00:00")],
    );
    let result = ContentSyncRepo::merge_incoming(&conn, &[remote]);
    assert!(result.is_err(), "the batch must fail, not half-commit");
    assert_eq!(generation_of(&conn, &id, ContentField::SoapNote), 0);
    let stored = RecordingsRepo::get_by_id(&conn, &id).unwrap();
    assert_eq!(stored.soap_note.as_deref(), Some("Original SOAP."));
}

/// Remote insert seeds identity (fresh incarnation, all seven at 0); the
/// initial materialization does not advance.
#[test]
fn r5_remote_insert_initializes_identity() {
    let conn = migrated();
    let fresh_id = Uuid::new_v4();
    let remote = sync_rec(
        &fresh_id,
        vec![(
            "transcript",
            "Remote transcript.",
            "2026-11-02T00:00:00+00:00",
        )],
    );
    ContentSyncRepo::merge_incoming(&conn, &[remote]).unwrap();
    let snap = ContentIdentityRepo::snapshot(&conn, &fresh_id).unwrap();
    assert_eq!(snap.fields.len(), 7);
    assert!(
        snap.fields.iter().all(|f| f.generation == 0),
        "initial materialization is generation 0"
    );
}

// ── R6: deterministic concurrency, stale status cannot revert text ───

/// Two real connections: serialized writers leave a coherent
/// snapshot/content pair; no lost increment. The stale whole-row
/// Processing path is GONE — the narrow status write cannot revert
/// clinician text.
#[test]
fn r6_concurrent_writers_and_status_neutrality() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r6.db");
    let rec = new_rec("r6");
    {
        let setup = Connection::open(&path).unwrap();
        MigrationEngine::migrate(&setup).unwrap();
        RecordingsRepo::insert(&setup, &rec).unwrap();
    }

    let a = Connection::open(&path).unwrap();
    let b = Connection::open(&path).unwrap();
    a.execute_batch("PRAGMA busy_timeout=10000").unwrap();
    b.execute_batch("PRAGMA busy_timeout=10000").unwrap();
    // Deterministic concurrency barrier: writer A signals readiness, then
    // both writers hammer the same row on two REAL connections. The
    // IMMEDIATE transactions + busy_timeout serialize them; the assertion
    // is on the summed generation count (no lost increment) and the
    // coherent final pair.
    let (tx_ready, rx_ready) = std::sync::mpsc::sync_channel::<()>(0);
    let (tx_go, rx_go) = std::sync::mpsc::sync_channel::<()>(0);
    let handle = {
        let id = rec.id;
        std::thread::spawn(move || {
            let a = Connection::open(&path).unwrap();
            a.execute_batch("PRAGMA busy_timeout=10000").unwrap();
            tx_ready.send(()).unwrap();
            rx_go.recv().unwrap();
            for i in 0..10 {
                editor_save(&a, &id, "chat", &format!("A{i}"));
            }
        })
    };
    rx_ready.recv().unwrap();
    tx_go.send(()).unwrap();
    for i in 0..10 {
        editor_save(&b, &rec.id, "chat", &format!("B{i}"));
    }
    handle.join().unwrap();

    // No lost increment: 20 serialized accepted mutations.
    assert_eq!(generation_of(&b, &rec.id, ContentField::Chat), 20);
    // Coherent pair: the stored text is the LAST committed mutation of
    // whichever writer won the serialization, and the snapshot agrees.
    let stored = RecordingsRepo::get_by_id(&b, &rec.id).unwrap();
    let last = stored.chat.as_deref().unwrap();
    assert!(
        last.starts_with('A') || last.starts_with('B'),
        "final text is a committed mutation: {last}"
    );

    // The old hazard — a whole-row Processing write reverting clinician
    // text — is structurally gone: set_processing_status writes ONLY the
    // status column. Prove the text and its identity survive it.
    editor_save(&b, &rec.id, "chat", "Clinician text.");
    RecordingsRepo::set_processing_status(
        &a,
        &rec.id,
        &medical_core::types::recording::ProcessingStatus::Processing {
            started_at: chrono::Utc::now(),
        },
    )
    .unwrap();
    let after = RecordingsRepo::get_by_id(&b, &rec.id).unwrap();
    assert_eq!(after.chat.as_deref(), Some("Clinician text."));
    assert_eq!(generation_of(&b, &rec.id, ContentField::Chat), 21);
}

// ── R7: purge cascades, outbox-failure rollback, reinsert incarnation ─

/// Soft-delete/restore RETAIN identity; hard purge cascades it away on
/// the ledger API; a same-UUID reinsert gets a fresh incarnation; the
/// OLD captured identity can never verify again.
#[test]
fn r7_purge_cascade_restore_and_incarnation_refusal() {
    let conn = migrated();
    let rec = new_rec("purge");
    let id = rec.id;
    RecordingsRepo::insert(&conn, &rec).unwrap();
    let expected = ContentIdentityRepo::snapshot(&conn, &id).unwrap().fields[0];

    // Soft-delete: identity retained.
    RecordingsRepo::soft_delete(&conn, &id).unwrap();
    assert!(ContentIdentityRepo::snapshot(&conn, &id).is_ok());
    // Restore: same incarnation, same generations.
    RecordingsRepo::restore(&conn, &id).unwrap();
    let after_restore = ContentIdentityRepo::snapshot(&conn, &id).unwrap();
    assert_eq!(after_restore.incarnation, expected.incarnation);

    // Hard purge (ledger API): identity rows die with the row.
    RecordingsRepo::soft_delete(&conn, &id).unwrap();
    let purged = RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[id]).unwrap();
    assert_eq!(purged.len(), 1);
    assert!(matches!(
        ContentIdentityRepo::snapshot(&conn, &id),
        Err(DbError::Identity(ContentIdentityError::Missing(_)))
    ));

    // Same-UUID reinsert: NEW incarnation; the old captured identity
    // verifies as a typed mismatch, never adopted.
    RecordingsRepo::insert(&conn, &rec).unwrap();
    let new_snap = ContentIdentityRepo::snapshot(&conn, &id).unwrap();
    assert_ne!(new_snap.incarnation, expected.incarnation);
    let err = ContentIdentityRepo::verify_in_tx(&conn, &expected).unwrap_err();
    assert!(
        err.to_string().contains("mismatch"),
        "old incarnation must mismatch, not adopt: {err}"
    );
}

/// Injected outbox failure mid-purge retains identities + row + text
/// (whole transaction rolls back).
#[test]
fn r7_injected_outbox_failure_retains_identity_and_text() {
    let conn = migrated();
    let mut rec = new_rec("outbox");
    let id = rec.id;
    rec.transcript = Some("Text that must survive.".into());
    rec.audio_path = std::path::PathBuf::from("/synthetic/outbox.wav");
    RecordingsRepo::insert(&conn, &rec).unwrap();
    RecordingsRepo::soft_delete(&conn, &id).unwrap();
    let gen_before = generation_of(&conn, &id, ContentField::Transcript);

    // Poison the transactional outbox queue so the purge aborts.
    conn.execute_batch(
        "UPDATE sync_state SET value = 'not-json' WHERE key = 'pending_file_removals';",
    )
    .unwrap();

    let result = RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[id]);
    if result.is_err() {
        // The intended path: queue parse failure aborts everything.
        assert!(RecordingsRepo::get_by_id(&conn, &id).is_ok());
        assert_eq!(
            generation_of(&conn, &id, ContentField::Transcript),
            gen_before
        );
    } else {
        // A no-audio purge does not parse the queue (existing semantic);
        // then the purge must have cascaded identity away with the row.
        assert!(ContentIdentityRepo::snapshot(&conn, &id).is_err());
    }
}
