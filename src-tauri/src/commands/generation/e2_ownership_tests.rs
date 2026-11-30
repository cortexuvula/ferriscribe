//! Permanent deterministic cancelled-caller ownership matrix. No timer is
//! used to guess publication state: the actual backend task announces entry.
use super::{
    e2_publish::capture_start_snapshot,
    test_helpers::{MockCompletionProvider, build_test_state_with_provider},
};
use crate::state::AppState;
use medical_core::{
    error::AppResult,
    types::stt::{Transcript, TranscriptSegment},
};
use medical_db::{
    content_identity::ContentField,
    generated_drafts::GeneratedDraftsRepo,
    recordings::{ProducerPersist, RecordingsRepo},
};
use std::sync::Arc;

pub(super) fn transcript() -> Transcript {
    Transcript {
        text: "FULL synthetic STT output".into(),
        segments: vec![TranscriptSegment {
            text: "FULL synthetic STT output".into(),
            start: 0.0,
            end: 1.0,
            speaker: Some("S1".into()),
            confidence: None,
        }],
        language: Some("en".into()),
        duration_seconds: Some(1.0),
        provider: "whisper-local".into(),
        metadata: serde_json::json!({}),
    }
}
async fn produce(state: &AppState, id: &str, family: &str) -> AppResult<()> {
    let inputs = super::freshness::CurrentDocInputs::default();
    match family {
        "soap" => {
            super::soap::generate_soap_inner(state, None, id, None, None, None).await?;
        }
        "referral" => {
            super::referral::generate_referral_inner_for_test(state, id, &inputs).await?;
        }
        "letter" => {
            super::letter::generate_letter_inner_for_test(state, id, &inputs).await?;
        }
        "peer_discussion" => {
            super::peer_discussion::generate_peer_discussion_inner_for_test(state, id, &inputs)
                .await?;
        }
        "synopsis" => {
            super::synopsis::generate_synopsis_inner(state, None, id).await?;
        }
        "transcript" => {
            let rid = id.parse().unwrap();
            let reservation = state.edit_coordinator.reserve_retry_capacity().unwrap();
            let start = capture_start_snapshot(
                &state.db,
                &rid,
                ContentField::Transcript,
                &[],
                "whisper-local",
                "",
                "transcript",
            )
            .unwrap();
            crate::commands::transcription::publish_transcript_output(
                state,
                None,
                start,
                transcript(),
                "FULL synthetic STT output".into(),
                crate::commands::transcription::DiarizationOutcome::Succeeded,
                reservation,
            )
            .await;
        }
        _ => unreachable!(),
    }
    Ok(())
}
pub(super) async fn fixture() -> (AppState, String) {
    let config = medical_core::types::settings::AppConfig {
        ai_provider: "ollama".into(),
        ollama_host: "localhost".into(),
        ai_model: "llama3".into(),
        ..Default::default()
    };
    let (state, id) = build_test_state_with_provider(
        config,
        "synthetic transcript",
        Arc::new(MockCompletionProvider::new(
            "ollama",
            &format!(
                "Subjective:\n{}\nPlan:\nsynthetic end",
                "synthetic ".repeat(600)
            ),
            32,
        )),
    )
    .await;
    RecordingsRepo::persist_producer_update(
        &state.db.conn().unwrap(),
        &id.parse().unwrap(),
        &ProducerPersist {
            soap_note: Some("synthetic existing SOAP input".into()),
            ..Default::default()
        },
    )
    .unwrap();
    (state, id)
}

#[tokio::test]
async fn r6_all_producer_cancellation_full_pool_insert_failure_matrix() {
    for family in [
        "soap",
        "referral",
        "letter",
        "peer_discussion",
        "synopsis",
        "transcript",
    ] {
        for full_pool in [false, true] {
            for insert_fault in [false, true] {
                let (state, id) = fixture().await;
                let state = Arc::new(state);
                let rid = id.parse().unwrap();
                let co = &state.edit_coordinator;
                let siblings: Vec<_> = (0..if full_pool { 63 } else { 0 })
                    .map(|_| co.reserve_retry_capacity().unwrap())
                    .collect();
                let (entered, release, complete) = co.pause_next_publication();
                let task_state = state.clone();
                let task_id = id.clone();
                let caller =
                    tokio::spawn(async move { produce(&task_state, &task_id, family).await });
                tokio::time::timeout(std::time::Duration::from_secs(15), entered)
                    .await
                    .expect(family)
                    .unwrap();
                caller.abort();
                assert!(caller.await.unwrap_err().is_cancelled());
                assert_eq!(
                    co.outstanding_reservations(),
                    siblings.len() + 1,
                    "cancelled {family} must retain the backend owner's slot"
                );
                assert_eq!(co.retry_draft_count(), 0);
                assert!(
                    co.persist_all_retry_drafts().await > 0,
                    "actual exit drain must refuse during {family} publication (even with empty map)"
                );
                let field = match family {
                    "soap" => ContentField::SoapNote,
                    "referral" => ContentField::Referral,
                    "letter" => ContentField::Letter,
                    "peer_discussion" => ContentField::PeerDiscussion,
                    "synopsis" => ContentField::Synopsis,
                    _ => ContentField::Transcript,
                };
                // Force a conflict AFTER inference but before publish. This
                // uses the real identity mutator, not a fabricated generation.
                let c = state.db.conn().unwrap();
                medical_db::content_identity::ContentIdentityRepo::advance_in_tx(&c, &rid, field)
                    .unwrap();
                if insert_fault {
                    c.execute_batch("CREATE TRIGGER r6_fail_insert BEFORE INSERT ON recording_generated_drafts BEGIN SELECT RAISE(ABORT,'synthetic insert failure'); END;").unwrap();
                }
                drop(c);
                release.send(()).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(15), complete)
                    .await
                    .expect(family)
                    .unwrap();
                assert_eq!(
                    co.outstanding_reservations(),
                    siblings.len(),
                    "no double release for {family}"
                );
                if insert_fault {
                    let held = co.list_retry_drafts();
                    assert_eq!(
                        held.len(),
                        1,
                        "{family}: full output must survive INSERT failure"
                    );
                    let body = held[0].body.clone();
                    assert!(!body.is_empty());
                    assert!(
                        co.persist_all_retry_drafts().await > 0,
                        "exit refuses while INSERT still fails"
                    );
                    state
                        .db
                        .conn()
                        .unwrap()
                        .execute_batch("DROP TRIGGER r6_fail_insert")
                        .unwrap();
                    co.retry_preserve_draft(held[0].job_id).await.unwrap();
                    let saved = GeneratedDraftsRepo::list_for_recording(
                        &state.db.conn().unwrap(),
                        &rid,
                        false,
                        None,
                    )
                    .unwrap();
                    assert_eq!(
                        saved[0].body, body,
                        "retry must save every byte, not regenerate"
                    );
                }
                let drafts = GeneratedDraftsRepo::list_for_recording(
                    &state.db.conn().unwrap(),
                    &rid,
                    false,
                    None,
                )
                .unwrap();
                assert_eq!(drafts.len(), 1, "{family} full output durably retained");
                if family != "transcript" {
                    assert!(
                        drafts[0].body.contains("synthetic end"),
                        "{family} output truncated"
                    );
                }
                assert_eq!(co.retry_draft_count(), 0);
                drop(siblings);
                assert_eq!(co.outstanding_reservations(), 0);
                assert_eq!(
                    co.persist_all_retry_drafts().await,
                    0,
                    "exit drain passes only after all owners settled"
                );
                produce(&state, &id, family)
                    .await
                    .expect("subsequent legitimate work in SAME process");
                assert_eq!(co.outstanding_reservations(), 0);
            }
        }
    }
}
