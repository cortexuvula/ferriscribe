//! Real STT metadata/publish -> Retry Save -> encrypted v4 -> Skip restore.
use super::e2_publish::{ProducerPublishOutcome, capture_start_snapshot};
use crate::commands::transcription::{DiarizationOutcome, publish_transcript_output};
use medical_db::{
    content_identity::{ContentField, ContentIdentityRepo},
    generated_drafts::GeneratedDraftsRepo,
    recordings::{ProducerPersist, RecordingsRepo},
};
use std::sync::Arc;

fn draft_rows(db: &medical_db::Database) -> Vec<Vec<rusqlite::types::Value>> {
    let c = db.conn().unwrap();
    let mut statement = c
        .prepare("SELECT * FROM recording_generated_drafts ORDER BY draft_id")
        .unwrap();
    let n = statement.column_count();
    statement
        .query_map([], |r| (0..n).map(|i| r.get(i)).collect())
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}
#[tokio::test]
async fn r6_real_stt_retry_save_encrypted_backup_skip_restore_all_columns() {
    let src = tempfile::tempdir().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let restored = tempfile::tempdir().unwrap();
    let recordings = src.path().join("recordings");
    std::fs::create_dir(&recordings).unwrap();
    let path = src.path().join("medical.db");
    let key = [0xC1; 32];
    let wrap = [0xC2; 32];
    let (mut state, id) = super::e2_ownership_tests::fixture().await;
    let rid = id.parse().unwrap();
    let rec = RecordingsRepo::get_by_id(&state.db.conn().unwrap(), &rid).unwrap();
    state.db = Arc::new(medical_db::Database::open(&path, Some(key)).unwrap());
    state.edit_coordinator = Arc::new(crate::edit_coordinator::EditCoordinator::new(
        state.db.clone(),
    ));
    RecordingsRepo::insert(&state.db.conn().unwrap(), &rec).unwrap();
    medical_db::audio_artifacts::AudioArtifactsRepo::apply_remote_declaration(
        &state.db.conn().unwrap(),
        &rid,
        medical_db::audio_artifacts::AudioObligation::ExplicitNone,
        None,
    )
    .unwrap();
    for index in 0..3 {
        RecordingsRepo::set_processing_status(
            &state.db.conn().unwrap(),
            &rid,
            &medical_core::types::recording::ProcessingStatus::Processing {
                started_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        let start = capture_start_snapshot(
            &state.db,
            &rid,
            ContentField::Transcript,
            &[],
            "pending",
            "",
            "transcript",
        )
        .unwrap();
        RecordingsRepo::persist_producer_update(
            &state.db.conn().unwrap(),
            &rid,
            &ProducerPersist {
                transcript: Some(format!("clinician text {index}")),
                ..Default::default()
            },
        )
        .unwrap();
        if index == 1 {
            state.db.conn().unwrap().execute_batch("CREATE TRIGGER r6_stt_fault BEFORE INSERT ON recording_generated_drafts BEGIN SELECT RAISE(ABORT,'synthetic insert fault'); END;").unwrap();
        }
        let outcome = publish_transcript_output(
            &state,
            None,
            start,
            super::e2_ownership_tests::transcript(),
            format!("FULL synthetic STT body {index}"),
            DiarizationOutcome::Succeeded,
            state.edit_coordinator.reserve_retry_capacity().unwrap(),
        )
        .await;
        let draft_id = match outcome {
            ProducerPublishOutcome::DraftRetained { draft_id, .. } => draft_id,
            ProducerPublishOutcome::PreservationFailed { job_id, .. } if index == 1 => {
                assert_eq!(state.edit_coordinator.retry_draft_count(), 1);
                assert!(state.edit_coordinator.persist_all_retry_drafts().await > 0);
                state
                    .db
                    .conn()
                    .unwrap()
                    .execute_batch("DROP TRIGGER r6_stt_fault")
                    .unwrap();
                state
                    .edit_coordinator
                    .retry_preserve_draft(job_id)
                    .await
                    .unwrap();
                GeneratedDraftsRepo::find_by_job_id(&state.db.conn().unwrap(), &job_id)
                    .unwrap()
                    .unwrap()
                    .draft_id
            }
            other => panic!("real STT conflict output must be retained: {other:?}"),
        };
        let draft = GeneratedDraftsRepo::find_by_draft_id(&state.db.conn().unwrap(), &draft_id)
            .unwrap()
            .unwrap();
        assert_eq!(draft.provider_name, "whisper-local");
        assert_eq!(draft.model_name, "");
        assert_eq!(draft.body, format!("FULL synthetic STT body {index}"));
        let bound: serde_json::Value = serde_json::from_str(&draft.bound_metadata_json).unwrap();
        assert_eq!(bound["transcript_segments"][0]["speaker"], "S1");
        assert_eq!(bound["transcript_format_version"], 2);
        assert_eq!(bound["stt_provider"], "whisper-local");
        if index == 1 {
            let identity = ContentIdentityRepo::snapshot(&state.db.conn().unwrap(), &rid).unwrap();
            let generation = identity
                .fields
                .iter()
                .find(|f| f.field == ContentField::Transcript)
                .unwrap()
                .generation;
            let applied = crate::commands::generated_drafts::apply_generated_draft_inner(
                None,
                &state,
                crate::commands::generated_drafts::ApplyDraftRequest {
                    draft_id: draft_id.to_string(),
                    expected_recording_id: id.clone(),
                    expected_incarnation: identity.incarnation.to_string(),
                    expected_field: "transcript".into(),
                    expected_generation: generation.to_string(),
                    operation_id: Some(uuid::Uuid::new_v4().to_string()),
                },
            )
            .await
            .unwrap();
            assert!(matches!(
                applied,
                crate::commands::generated_drafts::ApplyDraftResult::Applied { .. }
            ));
        } else if index == 2 {
            GeneratedDraftsRepo::dismiss_in_tx(
                &state.db.conn().unwrap(),
                &draft_id,
                &chrono::Utc::now().to_rfc3339(),
            )
            .unwrap();
        }
    }
    let expected = draft_rows(&state.db);
    assert_eq!(expected.len(), 3);
    assert_eq!(state.edit_coordinator.persist_all_retry_drafts().await, 0);
    let source = medical_db::ownership::try_acquire_shared(src.path()).unwrap();
    let receipt = medical_backup::snapshot::build_snapshot(
        &medical_backup::snapshot::BuildOptions {
            db_path: path,
            recordings_dir: recordings,
            keystore_path: None,
            dest_dir: backups.path().into(),
            db_key: key,
            wrapping_key: wrap,
            staging: medical_backup::snapshot::StagingMode::PrivateCopy,
            scope: medical_backup::coverage::BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        },
        &source,
    )
    .unwrap();
    let destination = medical_db::ownership::try_acquire_exclusive(
        restored.path(),
        medical_db::ownership::LeaseMode::ExclusiveMaintenance,
    )
    .unwrap();
    let report = medical_backup::snapshot::restore_snapshot(
        &backups.path().join(&receipt.snapshot_id),
        &wrap,
        restored.path(),
        medical_backup::snapshot::KeyInstall::Skip,
        false,
        &destination,
    )
    .unwrap();
    assert!(
        report.tree_verification.passed,
        "{:?}",
        report.tree_verification.failures
    );
    assert_eq!(
        report.key_install,
        medical_backup::snapshot::KeyInstallOutcome::Skipped
    );
    let restored_db =
        medical_db::Database::open(&restored.path().join("medical.db"), Some(key)).unwrap();
    assert_eq!(
        draft_rows(&restored_db),
        expected,
        "all columns/bodies/identities/lifecycles must roundtrip exactly"
    );
}
