use super::*;
use edit_coordinator::{
    EditCoordinator, RegisterOutcome, RegisterRequest, SaveOutcome, TrustedContext,
};

#[tokio::test]
async fn a2993_2_fixed_clock_aba_stale_producer_refuses_all_six_targets() {
    const CLOCK: &str = "2026-01-01T00:00:00.000000000+00:00";
    for field in [
        ContentField::Transcript,
        ContentField::SoapNote,
        ContentField::Referral,
        ContentField::Letter,
        ContentField::PeerDiscussion,
        ContentField::Synopsis,
    ] {
        let config = medical_core::types::settings::AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "localhost".into(),
            ..Default::default()
        };
        let (mut state, id) = commands::generation::test_helpers::build_test_state_with_provider(
            config,
            "initial transcript",
            Arc::new(
                commands::generation::test_helpers::MockCompletionProvider::new(
                    "ollama",
                    "synthetic",
                    1,
                ),
            ),
        )
        .await;
        state.edit_coordinator = Arc::new(EditCoordinator::with_clock_for_tests(
            state.db.clone(),
            Arc::new(|| CLOCK.to_string()),
        ));
        let rid = id.parse().unwrap();
        let identity = ContentIdentityRepo::snapshot(&state.db.conn().unwrap(), &rid).unwrap();
        let ctx = TrustedContext {
            webview_label: "main".into(),
        };
        let session = state.edit_coordinator.begin_session(&ctx).await.unwrap();
        let initial = identity
            .fields
            .iter()
            .find(|f| f.field == field)
            .unwrap()
            .generation;
        let mut start = None;
        for (step, value) in ["A", "B", "A"].into_iter().enumerate() {
            let (op, registered) = state
                .edit_coordinator
                .register_operation(
                    &ctx,
                    RegisterRequest {
                        operation_id: Uuid::new_v4(),
                        app_epoch: session.app_epoch,
                        session_id: session.session_id,
                        recording_id: rid,
                        incarnation: identity.incarnation,
                        field,
                        sequence: (step + 1).to_string(),
                        expected_generation: (initial + step as i64).to_string(),
                        value: value.into(),
                    },
                )
                .await
                .unwrap();
            assert!(matches!(registered, RegisterOutcome::Accepted));
            let saved = state
                .edit_coordinator
                .save_operation(&ctx, &op.operation_id)
                .await
                .unwrap();
            assert!(matches!(saved, SaveOutcome::Applied(_)), "{saved:?}");
            let conn = state.db.conn().unwrap();
            let stamp_field = if field == ContentField::Synopsis {
                "metadata"
            } else {
                field.as_str()
            };
            let revision = medical_db::content_sync::ContentSyncRepo::revisions_for(&conn, &rid)
                .unwrap()
                .into_iter()
                .find(|r| r.field == stamp_field)
                .unwrap();
            assert_eq!(revision.updated_at, CLOCK);
            assert_eq!(
                conn.query_row(
                    "SELECT updated_at FROM recordings WHERE id=?1",
                    [id.clone()],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                CLOCK
            );
            assert_eq!(
                ContentIdentityRepo::snapshot(&conn, &rid)
                    .unwrap()
                    .fields
                    .iter()
                    .find(|f| f.field == field)
                    .unwrap()
                    .generation,
                initial + step as i64 + 1
            );
            drop(conn);
            if step == 0 {
                let doc = if field == ContentField::SoapNote {
                    "soap"
                } else {
                    field.as_str()
                };
                start = Some(
                    commands::generation::e2_publish::capture_start_snapshot(
                        &state.db,
                        &rid,
                        field,
                        &[],
                        "synthetic",
                        "synthetic",
                        doc,
                    )
                    .unwrap(),
                );
            }
        }
        let before = aba_content_rows(&state.db.conn().unwrap(), field);
        let result = commands::generation::e2_publish::publish_or_create_draft(
            &state.db,
            &start.unwrap(),
            "FULL stale producer body",
            "{}",
            vec![],
            vec![],
            true,
            CLOCK,
        );
        assert!(
            matches!(
                result,
                commands::generation::e2_publish::ProducerPublishOutcome::DraftRetained { .. }
            ),
            "{field:?}: {result:?}"
        );
        let conn = state.db.conn().unwrap();
        let drafts = GeneratedDraftsRepo::list_for_recording(&conn, &rid, false, None).unwrap();
        assert_eq!(drafts.len(), 1);
        assert_eq!(
            drafts[0].conflict_reason.as_str(),
            "target_modified_since_start"
        );
        assert_eq!(drafts[0].body, "FULL stale producer body");
        assert_eq!(drafts[0].captured_target_generation, initial + 1);
        assert_eq!(drafts[0].observed_target_generation, initial + 3);
        for (table, rows) in &before {
            if table != "recording_generated_drafts" {
                assert_eq!(
                    &aba_content_rows(&conn, field)
                        .into_iter()
                        .find(|(t, _)| t == table)
                        .unwrap()
                        .1,
                    rows,
                    "{field:?} {table}: stale producer must not write"
                );
            }
        }
        println!(
            "A2993-2 fixed-clock {field:?}: A→B→A equal row/LWW stamps, generation advanced twice after producer capture, retained stale output"
        );
    }
}

// Transcript conflict is required to recover processing_status to Completed.
// Exclude exactly that status column/revision, never text/metadata identities.
fn aba_content_rows(
    conn: &rusqlite::Connection,
    field: ContentField,
) -> Vec<(String, Vec<Vec<rusqlite::types::Value>>)> {
    let mut tables = database_rows(conn);
    if field == ContentField::Transcript {
        // rusqlite 0.42 gates `FromSql for usize` behind `fallible_uint`;
        // table_info's cid is a non-negative column index.
        let status_index: usize = conn
            .prepare("PRAGMA table_info(recordings)")
            .unwrap()
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)? as usize, r.get::<_, String>(1)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .find(|(_, name)| name == "processing_status")
            .unwrap()
            .0;
        for (table, rows) in &mut tables {
            if table == "recordings" {
                for row in rows {
                    row[status_index] = rusqlite::types::Value::Null;
                }
            } else if table == "recording_field_revisions" {
                rows.retain(|r| r[1] != rusqlite::types::Value::Text("processing_status".into()));
            }
        }
    }
    tables
}
