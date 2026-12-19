//! A2993-5: missing original schema25 negatives plus exact schema24 compatibility.
use medical_backup::{
    coverage::BackupScope,
    snapshot::{BuildOptions, StagingMode, build_snapshot, extract_payloads, verify_restored_tree},
};
use medical_core::types::recording::Recording;
use medical_db::{
    Database,
    content_identity::{ContentField, ContentIdentityRepo},
    generated_drafts::{ConflictReason, GeneratedDraftsRepo, NewGeneratedDraft},
    recordings::RecordingsRepo,
};
const DB_KEY: [u8; 32] = [0x95; 32];
const WRAP: [u8; 32] = [0x96; 32];

#[test]
fn a2993_5_schema25_draft_negatives_and_schema24_without_drafts() {
    let src = tempfile::tempdir().unwrap();
    let recordings = src.path().join("recordings");
    std::fs::create_dir(&recordings).unwrap();
    let db_path = src.path().join("medical.db");
    {
        let db = Database::open(&db_path, Some(DB_KEY)).unwrap();
        let conn = db.conn().unwrap();
        let rec = Recording::new("synthetic.wav", recordings.join("absent.wav"));
        RecordingsRepo::insert(&conn, &rec).unwrap();
        medical_db::audio_artifacts::AudioArtifactsRepo::apply_remote_declaration(
            &conn,
            &rec.id,
            medical_db::audio_artifacts::AudioObligation::ExplicitNone,
            None,
        )
        .unwrap();
        let incarnation = ContentIdentityRepo::snapshot(&conn, &rec.id)
            .unwrap()
            .incarnation;
        GeneratedDraftsRepo::insert_in_tx(
            &conn,
            &NewGeneratedDraft {
                job_id: uuid::Uuid::new_v4(),
                recording_id: rec.id,
                incarnation,
                field: ContentField::SoapNote,
                doc_type: "soap".into(),
                body: "FULL synthetic draft".into(),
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
    let dest = tempfile::tempdir().unwrap();
    let receipt = build_snapshot(
        &BuildOptions {
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            dest_dir: dest.path().into(),
            db_key: DB_KEY,
            wrapping_key: WRAP,
            staging: StagingMode::PrivateCopy,
            scope: BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        },
        &medical_db::ownership::try_acquire_shared(src.path()).unwrap(),
    )
    .unwrap();
    let snap = dest.path().join(&receipt.snapshot_id);
    let cases = [
        ("valid25", "", ""),
        (
            "missing-table25",
            "DROP TABLE recording_generated_drafts",
            "table; it is missing",
        ),
        (
            "malformed-bound-json",
            "UPDATE recording_generated_drafts SET bound_metadata_json='{'",
            "bound_metadata_json is not valid JSON",
        ),
        (
            "malformed-input-json",
            "UPDATE recording_generated_drafts SET captured_inputs_json='{'",
            "captured_inputs_json is not valid JSON",
        ),
        (
            "invalid-field",
            "UPDATE recording_generated_drafts SET field='invalid'",
            "unknown content field",
        ),
        (
            "invalid-lifecycle",
            "UPDATE recording_generated_drafts SET lifecycle_state='invalid'",
            "invalid lifecycle_state",
        ),
        (
            "invalid-reason",
            "UPDATE recording_generated_drafts SET conflict_reason='invalid'",
            "invalid conflict_reason",
        ),
        (
            "invalid-doc-type",
            "UPDATE recording_generated_drafts SET doc_type='invalid'",
            "unknown doc_type",
        ),
        (
            "orphan-draft-fk",
            "UPDATE recording_generated_drafts SET recording_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'",
            "",
        ),
        (
            "incarnation-mismatch",
            "UPDATE recording_generated_drafts SET incarnation='bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb'",
            "carry an incarnation other than the recording's current identity incarnation",
        ),
        (
            "schema24-no-drafts",
            "DROP TABLE recording_generated_drafts; DELETE FROM schema_version WHERE version>=25",
            "",
        ),
    ];
    for (label, sql, expected) in cases {
        let staging = tempfile::tempdir().unwrap();
        let extracted = extract_payloads(&snap, &WRAP, staging.path()).unwrap();
        {
            let conn = rusqlite::Connection::open(staging.path().join("medical.db")).unwrap();
            medical_db::encryption::apply_pragma_key(&conn, &DB_KEY).unwrap();
            conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON;")
                .unwrap();
            conn.execute_batch(sql).unwrap();
            let declared: i64 = conn
                .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                declared,
                if label == "schema24-no-drafts" {
                    24
                } else {
                    medical_db::migrations::all_migrations()
                        .last()
                        .unwrap()
                        .version as i64
                },
                "{label}"
            );
            if label == "orphan-draft-fk" {
                let count: i64 = conn.query_row("SELECT COUNT(*) FROM recording_generated_drafts d LEFT JOIN recordings r ON r.id=d.recording_id WHERE r.id IS NULL", [], |r| r.get(0)).unwrap();
                assert_eq!(count, 1, "activated orphan");
            }
        }
        let result = verify_restored_tree(
            staging.path(),
            &WRAP,
            DB_KEY,
            &extracted.manifest,
            &extracted.summary,
        );
        if label == "valid25" || label == "schema24-no-drafts" {
            assert!(result.passed, "{label}: {:?}", result.failures);
            assert_eq!(result.rows_fully_read, 1);
        } else {
            assert!(!result.passed, "{label}: must fail closed");
            if label == "orphan-draft-fk" {
                assert!(
                    result.failures.iter().any(|f| f.contains("foreign key")
                        || f.contains("FK")
                        || f.contains("orphan")
                        || f.contains("missing recording")),
                    "{label}: {:?}",
                    result.failures
                );
            } else {
                assert!(
                    result.failures.iter().any(|f| f.contains(expected)),
                    "{label}: expected {expected}: {:?}",
                    result.failures
                );
            }
        }
        println!(
            "A2993-5 {label}: passed={} failures={:?}",
            result.passed, result.failures
        );
    }
}
