//! Additive test crate. Compile the UNMODIFIED production module graph at its
//! real crate-relative paths, so crate-private cores can be exercised without
//! editing any of the 1409 frozen members or introducing production test seams.
#![allow(dead_code, unused_imports)]
#[path = "../src/cleanup_drain.rs"]
mod cleanup_drain;
#[path = "../src/commands/mod.rs"]
mod commands;
#[path = "../src/conditions_remote.rs"]
mod conditions_remote;
#[path = "../src/content_remote.rs"]
mod content_remote;
#[path = "../src/corpus_export/mod.rs"]
mod corpus_export;
#[path = "../src/edit_coordinator.rs"]
mod edit_coordinator;
#[path = "../src/job_stages.rs"]
mod job_stages;
#[path = "../src/live_diarization.rs"]
mod live_diarization;
#[path = "../src/office_api_client.rs"]
mod office_api_client;
#[path = "../src/phi_safe_log.rs"]
mod phi_safe_log;
#[path = "../src/screen_capture.rs"]
mod screen_capture;
#[path = "../src/sharing_vocab_api/mod.rs"]
mod sharing_vocab_api;
#[path = "../src/state.rs"]
mod state;
#[path = "../src/sweeps.rs"]
mod sweeps;
#[path = "../src/sync_sparse_fields.rs"]
mod sync_sparse_fields;
#[path = "../src/templates_remote.rs"]
mod templates_remote;
#[path = "../src/testutil.rs"]
mod testutil;
#[cfg(desktop)]
#[path = "../src/tray.rs"]
mod tray;
#[path = "../src/user_dict_remote.rs"]
mod user_dict_remote;
#[path = "../src/vocab_remote.rs"]
mod vocab_remote;
static LOG_GUARD: std::sync::Mutex<Option<tracing_appender::non_blocking::WorkerGuard>> =
    std::sync::Mutex::new(None);
fn log_dir() -> std::path::PathBuf {
    let path = std::env::temp_dir().join("a2993-synthetic-logs");
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[path = "a2993_aba.rs.inc"]
mod a2993_aba;
#[path = "a2993_bridge.rs.inc"]
mod a2993_bridge;

use medical_core::{
    error::AppResult,
    types::{CompletionRequest, CompletionResponse, ModelInfo, UsageInfo},
};
use medical_db::{
    content_identity::{ContentField, ContentIdentityRepo},
    generated_drafts::GeneratedDraftsRepo,
    recordings::{ProducerPersist, RecordingsRepo},
};
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

#[derive(Default)]
struct DuringInference {
    db: OnceLock<Arc<medical_db::Database>>,
    id: OnceLock<Uuid>,
    edit_field: OnceLock<ContentField>,
}
struct InputEditingProvider(Arc<DuringInference>);
#[async_trait::async_trait]
impl medical_core::traits::AiProvider for InputEditingProvider {
    fn name(&self) -> &str {
        "ollama"
    }
    async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
        Ok(vec![])
    }
    async fn complete(&self, _: CompletionRequest) -> AppResult<CompletionResponse> {
        let db = self.0.db.get().unwrap();
        let id = self.0.id.get().unwrap();
        let update = match self.0.edit_field.get().unwrap() {
            ContentField::Transcript => ProducerPersist {
                transcript: Some("DURING input edit".into()),
                ..Default::default()
            },
            ContentField::SoapNote => ProducerPersist {
                soap_note: Some("DURING input edit".into()),
                ..Default::default()
            },
            _ => unreachable!(),
        };
        RecordingsRepo::persist_producer_update(&db.conn().unwrap(), id, &update).unwrap();
        Ok(CompletionResponse {
            content: "FULL derived synthetic output".into(),
            model: "synthetic".into(),
            usage: UsageInfo {
                prompt_tokens: 10,
                completion_tokens: 10,
                total_tokens: 20,
                decode_tokens_per_second: None,
            },
            tool_calls: vec![],
            finish_reason: None,
        })
    }
    async fn complete_stream(
        &self,
        request: CompletionRequest,
    ) -> AppResult<
        Box<
            dyn futures_util::Stream<Item = AppResult<medical_core::types::StreamChunk>>
                + Send
                + Unpin
                + 'static,
        >,
    > {
        let response = self.complete(request).await?;
        Ok(Box::new(futures_util::stream::iter(vec![Ok(
            medical_core::types::StreamChunk::Delta {
                text: response.content,
            },
        )])))
    }
    async fn complete_with_tools(
        &self,
        _: CompletionRequest,
        _: Vec<medical_core::types::ToolDef>,
    ) -> AppResult<medical_core::types::ToolCompletionResponse> {
        Err(medical_core::error::AppError::Other(
            "unused synthetic tool completion".into(),
        ))
    }
}

#[tokio::test]
async fn a2993_2_derived_family_input_edits_during_real_inference() {
    for family in ["referral", "letter", "peer_discussion", "synopsis"] {
        let edits = Arc::new(DuringInference::default());
        let config = medical_core::types::settings::AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "localhost".into(),
            ai_model: "synthetic".into(),
            ..Default::default()
        };
        let (state, id) = commands::generation::test_helpers::build_test_state_with_provider(
            config,
            "initial input",
            Arc::new(InputEditingProvider(edits.clone())),
        )
        .await;
        let rid = id.parse().unwrap();
        let conn = state.db.conn().unwrap();
        RecordingsRepo::persist_producer_update(
            &conn,
            &rid,
            &ProducerPersist {
                soap_note: Some("initial SOAP".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let target = match family {
            "referral" => ContentField::Referral,
            "letter" => ContentField::Letter,
            "peer_discussion" => ContentField::PeerDiscussion,
            _ => ContentField::Synopsis,
        };
        let before = ContentIdentityRepo::snapshot(&conn, &rid).unwrap();
        drop(conn);
        edits.db.set(state.db.clone()).ok().unwrap();
        edits.id.set(rid).unwrap();
        edits
            .edit_field
            .set(if family == "peer_discussion" {
                ContentField::Transcript
            } else {
                ContentField::SoapNote
            })
            .unwrap();
        let inputs = commands::generation::freshness::CurrentDocInputs::default();
        match family {
            "referral" => {
                commands::generation::referral::generate_referral_inner_for_test(
                    &state, &id, &inputs,
                )
                .await
                .unwrap();
            }
            "letter" => {
                commands::generation::letter::generate_letter_inner_for_test(&state, &id, &inputs)
                    .await
                    .unwrap();
            }
            "peer_discussion" => {
                commands::generation::peer_discussion::generate_peer_discussion_inner_for_test(
                    &state, &id, &inputs,
                )
                .await
                .unwrap();
            }
            _ => {
                assert_eq!(
                    commands::generation::synopsis::generate_synopsis_inner(&state, None, &id)
                        .await
                        .unwrap()
                        .outcome,
                    "draft_retained"
                );
            }
        }
        let conn = state.db.conn().unwrap();
        let after = ContentIdentityRepo::snapshot(&conn, &rid).unwrap();
        let old_target = before.fields.iter().find(|f| f.field == target).unwrap();
        assert_eq!(
            after.fields.iter().find(|f| f.field == target).unwrap(),
            old_target,
            "{family}: no target identity advance"
        );
        let drafts = GeneratedDraftsRepo::list_for_recording(&conn, &rid, false, None).unwrap();
        assert_eq!(drafts.len(), 1, "{family}");
        assert_eq!(drafts[0].field, target);
        assert_eq!(drafts[0].body, "FULL derived synthetic output");
        assert_eq!(
            drafts[0].conflict_reason.as_str(),
            "input_modified_since_start"
        );
        let recording = RecordingsRepo::get_by_id(&conn, &rid).unwrap();
        assert!(
            recording.referral.is_none()
                && recording.letter.is_none()
                && recording.peer_discussion.is_none()
        );
        assert!(recording.metadata.get("synopsis").is_none());
        println!(
            "A2993-2 {family}: during-inference effective-input conflict retained complete body"
        );
    }
}

#[tokio::test]
async fn a2993_4_real_apply_stale_live_identity_returns_conflict_without_writes() {
    let config = medical_core::types::settings::AppConfig {
        ai_provider: "ollama".into(),
        ollama_host: "localhost".into(),
        ..Default::default()
    };
    let (state, id) = commands::generation::test_helpers::build_test_state_with_provider(
        config,
        "synthetic input",
        Arc::new(
            commands::generation::test_helpers::MockCompletionProvider::new("ollama", "output", 1),
        ),
    )
    .await;
    let rid = id.parse().unwrap();
    let start = commands::generation::e2_publish::capture_start_snapshot(
        &state.db,
        &rid,
        ContentField::SoapNote,
        &[ContentField::Transcript],
        "ollama",
        "synthetic",
        "soap",
    )
    .unwrap();
    let retained = commands::generation::e2_publish::publish_or_create_draft(
        &state.db,
        &start,
        "FULL unapplied body",
        "{}",
        vec![],
        vec![],
        false,
        "2026-01-01T00:00:00Z",
    );
    assert!(
        matches!(
            retained,
            commands::generation::e2_publish::ProducerPublishOutcome::DraftRetained { .. }
        ),
        "fixture must retain: {retained:?}"
    );
    let conn = state.db.conn().unwrap();
    let draft = GeneratedDraftsRepo::list_for_recording(&conn, &rid, false, None)
        .unwrap()
        .remove(0);
    let inspected = ContentIdentityRepo::snapshot(&conn, &rid)
        .unwrap()
        .fields
        .into_iter()
        .find(|f| f.field == ContentField::SoapNote)
        .unwrap();
    RecordingsRepo::persist_producer_update(
        &conn,
        &rid,
        &ProducerPersist {
            soap_note: Some("clinician intervening LIVE edit".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let before = database_rows(&conn);
    drop(conn);
    let result = commands::generated_drafts::apply_generated_draft_inner(
        None,
        &state,
        commands::generated_drafts::ApplyDraftRequest {
            draft_id: draft.draft_id.to_string(),
            expected_recording_id: id,
            expected_incarnation: inspected.incarnation.to_string(),
            expected_field: "soap_note".into(),
            expected_generation: inspected.generation.to_string(),
            operation_id: Some(Uuid::new_v4().to_string()),
        },
    )
    .await
    .unwrap();
    match result {
        commands::generated_drafts::ApplyDraftResult::Conflict {
            message,
            current_generation,
        } => {
            assert_eq!(message, "Intervening edit detected — please refresh.");
            assert_eq!(current_generation, (inspected.generation + 1).to_string());
        }
        other => panic!("real authoritative identity check must return typed Conflict: {other:?}"),
    }
    assert_eq!(
        database_rows(&state.db.conn().unwrap()),
        before,
        "no row, metadata, identity, provenance or lifecycle overwrite"
    );
    println!("A2993-4: real live-row stale-identity Conflict, every table unchanged");
}

fn database_rows(conn: &rusqlite::Connection) -> Vec<(String, Vec<Vec<rusqlite::types::Value>>)> {
    let names: Vec<String> = conn.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    names
        .into_iter()
        .map(|name| {
            let query = format!("SELECT * FROM \"{name}\"");
            let n = conn.prepare(&query).unwrap().column_count();
            let order = (1..=n).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
            let mut stmt = conn.prepare(&format!("{query} ORDER BY {order}")).unwrap();
            let rows = stmt
                .query_map([], |r| {
                    (0..n)
                        .map(|i| r.get(i))
                        .collect::<Result<Vec<rusqlite::types::Value>, _>>()
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            (name, rows)
        })
        .collect()
}
