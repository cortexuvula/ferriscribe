//! Main-thread synthetic Wry dispatch tests. Providers are injected, not commands.
//! All command/HTTP dispatch, CAS, event forwarding and job reads are real.
use super::*;
use medical_core::{
    error::AppResult,
    types::{
        AudioData, AudioStream, CompletionRequest, CompletionResponse, ModelInfo, SttConfig,
        Transcript, TranscriptChunk, TranscriptSegment, UsageInfo,
    },
};
use medical_db::{
    content_identity::{ContentField, ContentIdentityRepo},
    generated_drafts::GeneratedDraftsRepo,
    recordings::{ProducerPersist, RecordingsRepo},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tauri::Manager;
use tokio::sync::Notify;
use uuid::Uuid;

const STT_TEXT: &str = "FULL synthetic STT output from Stage1";
const GENERATED: &str = "FULL synthetic generated document";
struct Stt {
    db: Arc<medical_db::Database>,
    id: Uuid,
    conflict: bool,
}
#[async_trait::async_trait]
impl medical_core::traits::SttProvider for Stt {
    fn name(&self) -> &str {
        "whisper-local"
    }
    fn supports_streaming(&self) -> bool {
        false
    }
    fn supports_diarization(&self) -> bool {
        false
    }
    async fn transcribe(
        &self,
        audio: AudioData,
        _: SttConfig,
        _: tokio_util::sync::CancellationToken,
    ) -> AppResult<Transcript> {
        assert!(!audio.samples.is_empty());
        if self.conflict {
            RecordingsRepo::persist_producer_update(
                &self.db.conn().unwrap(),
                &self.id,
                &ProducerPersist {
                    transcript: Some("clinician during STT".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        Ok(Transcript {
            text: STT_TEXT.into(),
            segments: vec![TranscriptSegment {
                text: STT_TEXT.into(),
                start: 0.0,
                end: 1.0,
                speaker: None,
                confidence: None,
            }],
            language: Some("en".into()),
            duration_seconds: Some(1.0),
            provider: "whisper-local".into(),
            metadata: json!({}),
        })
    }
    async fn transcribe_stream(
        &self,
        _: AudioStream,
        _: SttConfig,
    ) -> AppResult<Box<dyn futures_util::Stream<Item = AppResult<TranscriptChunk>> + Send + Unpin>>
    {
        Err(medical_core::error::AppError::Other(
            "unused synthetic STT stream".into(),
        ))
    }
}
#[derive(Default)]
struct Control {
    calls: AtomicUsize,
    entered: Notify,
    release: Notify,
    db: std::sync::OnceLock<Arc<medical_db::Database>>,
    id: std::sync::OnceLock<Uuid>,
    stage2_generation: std::sync::Mutex<Option<i64>>,
}
struct Ai {
    control: Arc<Control>,
    pause: bool,
    stage2: bool,
}
#[async_trait::async_trait]
impl medical_core::traits::AiProvider for Ai {
    fn name(&self) -> &str {
        "ollama"
    }
    async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
        Ok(vec![])
    }
    async fn complete(&self, request: CompletionRequest) -> AppResult<CompletionResponse> {
        self.control.calls.fetch_add(1, Ordering::SeqCst);
        if self.stage2 {
            let db = self.control.db.get().unwrap();
            let id = self.control.id.get().unwrap();
            let conn = db.conn().unwrap();
            assert_eq!(
                RecordingsRepo::get_by_id(&conn, id)
                    .unwrap()
                    .transcript
                    .as_deref(),
                Some(STT_TEXT)
            );
            let current = ContentIdentityRepo::snapshot(&conn, id).unwrap();
            *self.control.stage2_generation.lock().unwrap() = Some(
                current
                    .fields
                    .iter()
                    .find(|f| f.field == ContentField::Transcript)
                    .unwrap()
                    .generation,
            );
            // Assert the actual Stage2 request uses the newly committed STT body.
            assert!(format!("{request:?}").contains(STT_TEXT));
        }
        if self.pause {
            self.control.entered.notify_one();
            tokio::time::timeout(
                std::time::Duration::from_secs(15),
                self.control.release.notified(),
            )
            .await
            .unwrap();
        }
        Ok(CompletionResponse {
            content: GENERATED.into(),
            model: "synthetic".into(),
            usage: UsageInfo {
                prompt_tokens: 10,
                completion_tokens: 10,
                total_tokens: 20,
                decode_tokens_per_second: None,
            },
            tool_calls: vec![],
        })
    }
    async fn complete_stream(
        &self,
        req: CompletionRequest,
    ) -> AppResult<
        Box<
            dyn futures_util::Stream<Item = AppResult<medical_core::types::StreamChunk>>
                + Send
                + Unpin
                + 'static,
        >,
    > {
        let response = self.complete(req).await?;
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
            "unused synthetic tools".into(),
        ))
    }
}
fn config() -> medical_core::types::settings::AppConfig {
    medical_core::types::settings::AppConfig {
        ai_provider: "ollama".into(),
        ollama_host: "localhost".into(),
        ai_model: "synthetic".into(),
        vocabulary_enabled: false,
        ..Default::default()
    }
}
fn fault(db: &medical_db::Database, enabled: bool) {
    db.conn().unwrap().execute_batch(if enabled { "CREATE TRIGGER a2993_refuse BEFORE INSERT ON recording_generated_drafts BEGIN SELECT RAISE(ABORT,'a2993 synthetic INSERT fault'); END;" } else { "DROP TRIGGER a2993_refuse" }).unwrap();
}
async fn pipeline(app: &tauri::AppHandle, mode: &str) {
    let control = Arc::new(Control::default());
    let (mut state, id) = commands::generation::test_helpers::build_test_state_with_provider(
        config(),
        "before STT",
        Arc::new(Ai {
            control: control.clone(),
            pause: false,
            stage2: true,
        }),
    )
    .await;
    let rid = id.parse().unwrap();
    let dir = tempfile::tempdir().unwrap();
    state.data_dir = dir.path().to_path_buf();
    let audio = dir.path().join("synthetic.wav");
    let mut wav = hound::WavWriter::create(
        &audio,
        hound::WavSpec {
            channels: 1,
            sample_rate: 16000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    for i in 0..16000 {
        wav.write_sample::<i16>(if i % 2 == 0 { 1000 } else { -1000 })
            .unwrap();
    }
    wav.finalize().unwrap();
    state
        .db
        .conn()
        .unwrap()
        .execute(
            "UPDATE recordings SET audio_path=?1 WHERE id=?2",
            rusqlite::params![audio.to_str().unwrap(), id],
        )
        .unwrap();
    control.db.set(state.db.clone()).ok().unwrap();
    control.id.set(rid).unwrap();
    *state.stt_providers.lock().await = Some(Arc::new(Stt {
        db: state.db.clone(),
        id: rid,
        conflict: mode != "clean",
    }));
    if mode == "preservation_failed" {
        fault(&state.db, true);
    }
    let initial = ContentIdentityRepo::snapshot(&state.db.conn().unwrap(), &rid)
        .unwrap()
        .fields
        .into_iter()
        .find(|f| f.field == ContentField::Transcript)
        .unwrap()
        .generation;
    assert!(app.manage(state));
    let result = commands::pipeline::process_recording(
        app.clone(),
        app.state::<state::AppState>(),
        id.clone(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let state = app.state::<state::AppState>();
    let rec = RecordingsRepo::get_by_id(&state.db.conn().unwrap(), &rid).unwrap();
    let drafts =
        GeneratedDraftsRepo::list_for_recording(&state.db.conn().unwrap(), &rid, false, None)
            .unwrap();
    match mode {
        "clean" => {
            assert_eq!(result.outcome, "applied");
            assert_eq!(control.calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                *control.stage2_generation.lock().unwrap(),
                Some(initial + 1)
            );
            assert_eq!(rec.transcript.as_deref(), Some(STT_TEXT));
            assert_eq!(rec.soap_note.as_deref(), Some(GENERATED));
            assert!(drafts.is_empty());
        }
        "draft_retained" => {
            assert_eq!(result.outcome, "draft_retained");
            assert_eq!(control.calls.load(Ordering::SeqCst), 0);
            assert_eq!(result.stage, job_stages::TRANSCRIBING);
            assert_eq!(rec.transcript.as_deref(), Some("clinician during STT"));
            assert!(rec.soap_note.is_none());
            assert_eq!(drafts.len(), 1);
            assert_eq!(drafts[0].body, STT_TEXT);
            assert_eq!(
                drafts[0].conflict_reason.as_str(),
                "target_modified_since_start"
            );
        }
        _ => {
            assert_eq!(result.outcome, "preservation_failed");
            assert_eq!(control.calls.load(Ordering::SeqCst), 0);
            assert!(rec.soap_note.is_none());
            assert!(drafts.is_empty());
            assert_eq!(state.edit_coordinator.retry_draft_count(), 1);
            assert_eq!(state.edit_coordinator.list_retry_drafts()[0].body, STT_TEXT);
            fault(&state.db, false);
            assert_eq!(state.edit_coordinator.persist_all_retry_drafts().await, 0);
            assert!(!state.edit_coordinator.has_retry_drafts());
        }
    }
    drop(state);
    assert!(app.unmanage::<state::AppState>().is_some());
    println!(
        "A2993-2 pipeline {mode}: real dispatch verified; Stage2 calls={}",
        control.calls.load(Ordering::SeqCst)
    );
}
async fn mobile(app: &tauri::AppHandle, mode: &str) {
    let control = Arc::new(Control::default());
    let (state, id) = commands::generation::test_helpers::build_test_state_with_provider(
        config(),
        "initial mobile transcript",
        Arc::new(Ai {
            control: control.clone(),
            pause: true,
            stage2: false,
        }),
    )
    .await;
    let rid = id.parse().unwrap();
    let db = state.db.clone();
    RecordingsRepo::persist_producer_update(
        &db.conn().unwrap(),
        &rid,
        &ProducerPersist {
            soap_note: Some("synthetic prerequisite SOAP".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let initial = ContentIdentityRepo::snapshot(&db.conn().unwrap(), &rid).unwrap();
    if mode == "preservation_failed" {
        fault(&db, true);
    }
    let tmp = tempfile::tempdir().unwrap();
    let tokens = Arc::new(
        medical_sharing::token_store::TokenStore::open(
            tmp.path().join("synthetic-tokens.db"),
            &[0x99; 32],
        )
        .unwrap(),
    );
    let issued = tokens.issue("a2993-synthetic-only").unwrap();
    // Production spawn is the only exposed combined generate-route dispatcher.
    // No sharing settings/startup or installed application is involved.
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reserved.local_addr().unwrap().port();
    drop(reserved);
    assert!(app.manage(state));
    let server = sharing_vocab_api::spawn(db.clone(), tokens, port, tmp.path().into(), app.clone())
        .await
        .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let post = client
        .post(format!("{base}/v1/recordings/{id}/generate/referral"))
        .bearer_auth(&issued.token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), reqwest::StatusCode::ACCEPTED);
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        control.entered.notified(),
    )
    .await
    .unwrap();
    if mode != "clean" {
        let put = client
            .put(format!("{base}/v1/recordings/{id}/documents/referral"))
            .bearer_auth(&issued.token)
            .json(&json!({"content":"phone edit DURING dispatched generation"}))
            .send()
            .await
            .unwrap();
        assert_eq!(put.status(), reqwest::StatusCode::NO_CONTENT);
        let current = ContentIdentityRepo::snapshot(&db.conn().unwrap(), &rid).unwrap();
        assert_eq!(
            current
                .fields
                .iter()
                .find(|f| f.field == ContentField::Referral)
                .unwrap()
                .generation,
            initial
                .fields
                .iter()
                .find(|f| f.field == ContentField::Referral)
                .unwrap()
                .generation
                + 1
        );
    }
    control.release.notify_one();
    let job: Value = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let value: Value = client
                .get(format!("{base}/v1/jobs/{id}"))
                .bearer_auth(&issued.token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if [
                job_stages::COMPLETED,
                job_stages::DRAFT_RETAINED,
                job_stages::PRESERVATION_FAILED,
                job_stages::FAILED,
            ]
            .contains(&value["stage"].as_str().unwrap_or(""))
            {
                break value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        job["stage"],
        match mode {
            "clean" => job_stages::COMPLETED,
            "draft_retained" => job_stages::DRAFT_RETAINED,
            _ => job_stages::PRESERVATION_FAILED,
        },
        "{job}"
    );
    assert_eq!(control.calls.load(Ordering::SeqCst), 1);
    let rec = RecordingsRepo::get_by_id(&db.conn().unwrap(), &rid).unwrap();
    let drafts =
        GeneratedDraftsRepo::list_for_recording(&db.conn().unwrap(), &rid, false, None).unwrap();
    if mode == "clean" {
        assert_eq!(rec.referral.as_deref(), Some(GENERATED));
        assert!(drafts.is_empty());
    } else {
        assert_eq!(
            rec.referral.as_deref(),
            Some("phone edit DURING dispatched generation")
        );
        if mode == "draft_retained" {
            assert_eq!(drafts.len(), 1);
            assert_eq!(drafts[0].body, GENERATED);
        } else {
            assert!(drafts.is_empty());
            let state = app.state::<state::AppState>();
            assert_eq!(state.edit_coordinator.retry_draft_count(), 1);
            assert_eq!(
                state.edit_coordinator.list_retry_drafts()[0].body,
                GENERATED
            );
            fault(&db, false);
            assert_eq!(state.edit_coordinator.persist_all_retry_drafts().await, 0);
        }
    }
    (server.detach)();
    server.server.abort();
    let _ = server.server.await;
    assert!(app.unmanage::<state::AppState>().is_some());
    println!("A2993-2 mobile {mode}: real POST202/provider/PUT/identity/jobs journey; job={job}");
}
pub async fn run(app: tauri::AppHandle) {
    for mode in ["draft_retained", "preservation_failed", "clean"] {
        pipeline(&app, mode).await;
    }
    for mode in ["draft_retained", "preservation_failed", "clean"] {
        mobile(&app, mode).await;
    }
    println!("A2993-2 COMBINED DISPATCH: 6/6 synthetic journeys PASS");
}
