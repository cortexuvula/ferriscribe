//! Opt-in local Cohere CLI inference. Audio travels over stdin; CLI output
//! contains PHI and is captured in memory, never inherited by app logs.
use std::{path::PathBuf, process::Stdio};

use async_trait::async_trait;
use futures_core::Stream;
use medical_core::{
    error::{AppError, AppResult},
    traits::SttProvider,
    types::{AudioData, AudioStream, SttConfig, Transcript, TranscriptChunk},
};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::{
    audio_prep,
    diarization::{DiarizationOutput, diarize_best_available_with_legacy_paths},
    merge, models,
    whisper::WhisperSegment,
};

pub struct CohereLocalSttProvider {
    data_dir: PathBuf,
    model: String,
    segmentation: PathBuf,
    embedding: PathBuf,
}

impl CohereLocalSttProvider {
    pub fn new(
        data_dir: PathBuf,
        model: String,
        segmentation: PathBuf,
        embedding: PathBuf,
    ) -> Self {
        Self {
            data_dir,
            model,
            segmentation,
            embedding,
        }
    }
}

fn language_code(language: Option<&str>) -> AppResult<String> {
    let raw = language.unwrap_or("").trim();
    if !medical_core::types::settings::cohere_supports_language(raw) {
        return Err(AppError::stt_provider(
            "Cohere requires a supported explicit two-letter transcription language",
        ));
    }
    let code = raw
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    Ok(code)
}

/// Decision for whether local Cohere should run pyannote diarization or report
/// a skipped/failed metadata state.
///
/// Checking `models_available` FIRST ensures missing pyannote models always
/// report `Skipped` (`diarization_attempted=false, diarization_failed=None`),
/// while installed models with incomplete/missing word alignment explicitly
/// report `diarization_failed = Some("word_alignment_incomplete")` instead of
/// misreporting as missing models.
#[derive(Debug, PartialEq, Eq)]
enum CohereDiarizationPlan {
    Run,
    Skip { failed: Option<&'static str> },
}

fn plan_cohere_diarization(
    diarize_requested: bool,
    models_available: bool,
    text_empty: bool,
    words_empty: bool,
    alignment_complete: bool,
) -> CohereDiarizationPlan {
    if !diarize_requested {
        return CohereDiarizationPlan::Skip { failed: None };
    }
    if !models_available {
        return CohereDiarizationPlan::Skip { failed: None };
    }
    if !text_empty && (words_empty || !alignment_complete) {
        return CohereDiarizationPlan::Skip {
            failed: Some("word_alignment_incomplete"),
        };
    }
    if words_empty {
        return CohereDiarizationPlan::Skip { failed: None };
    }
    CohereDiarizationPlan::Run
}

/// v2.0.0 prints one transcript line followed by `start end word` rows.
/// Errors never include output, since it contains patient information.
fn parse_output(output: &[u8]) -> AppResult<(String, Vec<WhisperSegment>)> {
    let output = std::str::from_utf8(output)
        .map_err(|_| AppError::stt_provider("Invalid Cohere output encoding"))?;
    let mut lines = output.lines();
    let text = lines.next().unwrap_or("").to_owned();
    let mut words = Vec::new();
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let mut fields = line.split_whitespace();
        let invalid = || AppError::stt_provider("Invalid Cohere word timestamp output");
        let start: f64 = fields
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        let end: f64 = fields
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        let word = fields.collect::<Vec<_>>().join(" ");
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end < start || word.is_empty() {
            return Err(invalid());
        }
        words.push(WhisperSegment {
            text: word,
            start,
            end,
        });
    }
    Ok((text, words))
}

/// Bounded, cancellable child execution. Neither stream is ever included in errors.
async fn run_cli(
    executable: &std::path::Path,
    model_path: &std::path::Path,
    language: &str,
    wav: Vec<u8>,
    cancel: &CancellationToken,
    timeout: std::time::Duration,
) -> AppResult<std::process::Output> {
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }
    let work_dir = executable
        .parent()
        .ok_or_else(|| AppError::stt_provider("Invalid Cohere runtime path"))?;
    let mut child = {
        let mut attempts = 0u8;
        loop {
            match tokio::process::Command::new(executable)
                .current_dir(work_dir)
                .arg("--model-dir")
                .arg(model_path)
                .args([
                    "--transcript-mode",
                    "verbatim",
                    "--word-timestamps",
                    "-l",
                    language,
                    "/dev/stdin",
                ])
                .env("RUST_LOG", "off")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(child) => break child,
                Err(err)
                    if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 5 =>
                {
                    attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    if cancel.is_cancelled() {
                        return Err(AppError::Cancelled);
                    }
                }
                Err(_) => return Err(AppError::stt_provider("Cannot launch Cohere runtime")),
            }
        }
    };
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| AppError::stt_provider("Cannot open Cohere audio pipe"))?;
    let execution = async move {
        let write = async move {
            stdin.write_all(&wav).await?;
            stdin.shutdown().await
        };
        let (written, output) = tokio::join!(write, child.wait_with_output());
        // Inspect child exit status BEFORE checking stdin write errors: an
        // early crash/OOM on >64 KB audio produces `BrokenPipe` on stdin,
        // which would otherwise mask the real process failure.
        let output = output.map_err(|_| AppError::stt_provider("Cohere runtime failed"))?;
        if !output.status.success() {
            return Err(AppError::stt_provider(
                "Cohere transcription failed; check runtime, model and available memory",
            ));
        }
        written.map_err(|_| AppError::stt_provider("Cannot send audio to Cohere runtime"))?;
        Ok(output)
    };
    let output = tokio::select! {
        _ = tokio::time::sleep(timeout) => return Err(AppError::stt_provider("Cohere transcription timed out")),
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        result = execution => result?,
    };
    Ok(output)
}

#[async_trait]
impl SttProvider for CohereLocalSttProvider {
    fn name(&self) -> &str {
        "cohere-local"
    }
    fn supports_streaming(&self) -> bool {
        false
    }
    fn supports_diarization(&self) -> bool {
        models::is_community1_downloaded(&self.data_dir)
            || (models::is_downloaded_file(&self.segmentation)
                && models::is_downloaded_file(&self.embedding))
    }

    async fn transcribe(
        &self,
        audio: AudioData,
        config: SttConfig,
        cancel: CancellationToken,
    ) -> AppResult<Transcript> {
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let language = language_code(config.language.as_deref())?;
        let model_path = models::cohere_model_path(&self.data_dir, &self.model)
            .map_err(|e| AppError::stt_provider(e.to_string()))?;
        let duration = audio.duration_seconds();
        // Prepare audio outside COHERE_LOCK so CPU preprocessing never stalls
        // downloads or deletions. Apply `boost_quiet_audio` (consistent with
        // Whisper and remote Cohere) so low-level loopback recordings retain
        // full dynamic range before i16 quantization, while skipping
        // Whisper-specific trailing-silence trimming. Keep the 16 kHz f32
        // buffer for zero-round-trip local diarization.
        let (samples_f32, wav) = tokio::task::spawn_blocking(move || {
            let mut samples = audio_prep::to_16k_mono_f32(&audio);
            if samples.is_empty() {
                return (Vec::new(), Vec::new());
            }
            let gain = audio_prep::boost_quiet_audio(&mut samples);
            if gain > 1.0 {
                tracing::info!(gain, "boosted quiet recording before Cohere transcription");
            }
            let pcm = audio_prep::f32_to_i16(&samples);
            let wav = audio_prep::write_pcm16_wav_bytes(&pcm, 16000);
            (samples, wav)
        })
        .await
        .map_err(|_| AppError::stt_provider("Cohere audio preparation failed"))?;
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        if samples_f32.is_empty() {
            tracing::info!("Skipping Cohere CLI inference: preprocessed audio buffer is empty");
            return Ok(Transcript {
                text: String::new(),
                segments: Vec::new(),
                language: Some(language),
                duration_seconds: Some(duration),
                provider: "cohere-local".into(),
                metadata: serde_json::json!({
                    "local_stt_engine": "cohere",
                    "cohere_model": self.model,
                    "diarization": false,
                    "diarization_engine": Option::<&str>::None,
                    "diarization_raw": Option::<serde_json::Value>::None,
                    "diarization_attempted": false,
                    "diarization_failed": Option::<&str>::None,
                    "word_alignment_complete": true,
                }),
            });
        }

        // Hold a shared READ guard only while checking/executing the Cohere
        // runtime and model files, allowing concurrent Cohere transcriptions
        // while excluding concurrent deletion/publication.
        let read_guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::Cancelled),
            guard = models::COHERE_LOCK.read() => guard,
        };
        let data_dir = self.data_dir.clone();
        let model = self.model.clone();
        let model_ready =
            tokio::task::spawn_blocking(move || models::cohere_model_ready(&data_dir, &model))
                .await
                .map_err(|_| AppError::stt_provider("Cohere model verification failed"))?;
        if !model_ready {
            return Err(AppError::stt_provider(
                "Download the Cohere runtime and selected model in Settings → Audio / STT",
            ));
        }
        let runtime_dir = self.data_dir.clone();
        let executable =
            tokio::task::spawn_blocking(move || models::verified_cohere_runtime(&runtime_dir))
                .await
                .map_err(|_| AppError::stt_provider("Cohere runtime verification failed"))?
                .map_err(|_| {
                    AppError::stt_provider(
                        "Cohere runtime integrity verification failed; download the runtime again",
                    )
                })?;

        // Run Cohere CLI and local diarization CONCURRENTLY via `tokio::join!`.
        // `COHERE_LOCK.read()` is moved into `cohere_fut` and dropped immediately
        // when `run_cli` finishes — NEVER held while waiting for diarization.
        // When `config.precomputed_diarization` is supplied, skip running local
        // diarization and merge directly with the precomputed turns.
        let precomputed = config
            .diarize
            .then_some(config.precomputed_diarization.as_ref())
            .flatten()
            .map(DiarizationOutput::from_precomputed);
        let models_available = self.supports_diarization();
        let has_diarization_source = precomputed.is_some() || models_available;
        let should_run_diarization = config.diarize && precomputed.is_none() && models_available;
        let diar_cancel = cancel.child_token();
        let diar_cancel_on_cli_err = diar_cancel.clone();

        let cohere_fut = async {
            let _guard = read_guard;
            let res = run_cli(
                &executable,
                &model_path,
                &language,
                wav,
                &cancel,
                std::time::Duration::from_secs(1800),
            )
            .await;
            // Release COHERE_LOCK immediately after the CLI exits — local
            // diarization does not touch Cohere runtime or model files.
            drop(_guard);
            if res.is_err() {
                diar_cancel_on_cli_err.cancel();
            }
            res
        };

        let diar_fut = async {
            if !should_run_diarization {
                return None;
            }
            let data_dir = self.data_dir.clone();
            let segmentation = self.segmentation.clone();
            let embedding = self.embedding.clone();
            let max_speakers = config.num_speakers.map(|m| m as usize);
            let diar_cancel_worker = diar_cancel.clone();
            #[cfg(target_os = "macos")]
            let max_workers = Some(4);
            #[cfg(not(target_os = "macos"))]
            let max_workers = None;
            let res = tokio::task::spawn_blocking(move || {
                diarize_best_available_with_legacy_paths(
                    Some(&data_dir),
                    &segmentation,
                    &embedding,
                    &samples_f32,
                    16000,
                    max_speakers,
                    max_workers,
                    Some(&diar_cancel_worker),
                )
            })
            .await;
            Some(res)
        };

        let (cohere_result, diar_result) = tokio::join!(cohere_fut, diar_fut);
        let output = cohere_result?;

        let (text, words) = parse_output(&output.stdout)?;
        // Graceful partial alignment: allow isolated token mismatches as long as
        // both word and verbatim-text coverage reach >= 0.5; only flag
        // `word_alignment_incomplete` when coverage falls below 0.5.
        let aligned = merge::word_spans_graceful(&text, &words);
        let alignment_complete = text.is_empty()
            || (!words.is_empty()
                && crate::is_word_alignment_usable(
                    &text,
                    &aligned,
                    merge::DEFAULT_MIN_ALIGNMENT_COVERAGE,
                ));
        let diarization_plan = plan_cohere_diarization(
            config.diarize,
            has_diarization_source,
            text.is_empty(),
            words.is_empty(),
            alignment_complete,
        );
        let (turns, exclusive_turns, diarization_engine, diarization_attempted, diarization_failed) =
            match diarization_plan {
                CohereDiarizationPlan::Run => {
                    if let Some(pre) = precomputed {
                        (pre.turns, pre.exclusive_turns, Some(pre.engine), true, None)
                    } else {
                        match diar_result {
                            Some(Ok(Ok(out))) => {
                                (out.turns, out.exclusive_turns, Some(out.engine), true, None)
                            }
                            Some(Ok(Err(AppError::Cancelled))) => (vec![], None, None, true, None),
                            Some(Ok(Err(e))) => {
                                tracing::warn!(
                                    error = %e,
                                    "Cohere speaker diarization failed — proceeding without speaker labels"
                                );
                                (
                                    vec![],
                                    None,
                                    None,
                                    true,
                                    Some("Cohere speaker diarization failed"),
                                )
                            }
                            Some(Err(e)) => {
                                tracing::warn!(
                                    error = %e,
                                    "Cohere speaker diarization task panicked — proceeding without speaker labels"
                                );
                                (
                                    vec![],
                                    None,
                                    None,
                                    true,
                                    Some("Cohere speaker diarization failed"),
                                )
                            }
                            None => (vec![], None, None, false, None),
                        }
                    }
                }
                CohereDiarizationPlan::Skip { failed } => {
                    if config.diarize && !has_diarization_source {
                        tracing::warn!(
                            "Diarization requested but diarization models not found — skipping"
                        );
                    }
                    (vec![], None, None, false, failed)
                }
            };
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let merge_opts = merge::MergeOptions {
            exclusive_turns: exclusive_turns.as_deref(),
            ..merge::MergeOptions::default()
        };
        let mut segments = if alignment_complete && !words.is_empty() {
            merge::merge_words_with_speakers_v2(&text, &words, &turns, &merge_opts).segments
        } else {
            Vec::new()
        };
        if (!alignment_complete || segments.is_empty()) && !text.is_empty() {
            segments.clear();
            segments.push(medical_core::types::TranscriptSegment {
                text: text.clone(),
                start: 0.0,
                end: duration,
                speaker: None,
                confidence: None,
            });
        }
        let diarization_raw = crate::diarization::DiarizationOutput::serialize_raw_metadata(
            &turns,
            exclusive_turns.as_deref(),
            diarization_engine,
            diarization_attempted,
            diarization_failed,
        );
        Ok(Transcript {
            text,
            segments,
            language: Some(language),
            duration_seconds: Some(duration),
            provider: "cohere-local".into(),
            metadata: serde_json::json!({
                "local_stt_engine": "cohere",
                "cohere_model": self.model,
                "diarization": !turns.is_empty(),
                "diarization_engine": diarization_engine,
                "diarization_raw": diarization_raw,
                "diarization_attempted": diarization_attempted,
                "diarization_failed": diarization_failed,
                "word_alignment_complete": alignment_complete,
            }),
        })
    }

    async fn transcribe_stream(
        &self,
        _stream: AudioStream,
        _config: SttConfig,
    ) -> AppResult<Box<dyn Stream<Item = AppResult<TranscriptChunk>> + Send + Unpin>> {
        Err(AppError::stt_provider(
            "Cohere does not support streaming transcription",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_verbatim_text_and_timed_words() {
        let (text, words) = parse_output(
            b"I, I think.\n   0.10    0.20  I,\n   0.25    0.30  I\n   0.30    0.80  think.\n",
        )
        .unwrap();
        assert_eq!(text, "I, I think.");
        assert_eq!(words.len(), 3);
        assert_eq!(words[0].text, "I,");
        assert_eq!(words[2].end, 0.8);
    }
    #[test]
    fn rejects_invalid_timestamps_without_echoing_output() {
        for row in [
            "NaN 1 sensitive",
            "-1 1 sensitive",
            "2 1 sensitive",
            "0 inf sensitive",
            "0 1",
            "bad",
        ] {
            let err = parse_output(format!("Synthetic\n{row}\n").as_bytes()).unwrap_err();
            assert!(!err.to_string().contains("sensitive"));
        }
        assert!(parse_output(b"\xff").is_err());
        assert!(parse_output(b"\n").unwrap().1.is_empty());
    }
    #[test]
    fn explicit_language_is_required_and_locale_is_normalized() {
        assert_eq!(language_code(Some("fr-CA")).unwrap(), "fr");
        assert!(language_code(None).is_err());
        assert!(language_code(Some("")).is_err());
        assert!(language_code(Some("hi-IN")).is_err());
        assert!(language_code(Some("auto")).is_err());
        assert!(language_code(Some("xx")).is_err());
    }
    #[cfg(unix)]
    fn fake_runtime(script: &str) -> (tempfile::TempDir, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("transcribe");
        std::fs::write(&runtime, script).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, runtime)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_receives_verbatim_word_timestamps_language_and_audio_pipe() {
        let (_dir, runtime) = fake_runtime(
            r#"#!/bin/sh
[ "$1" = '--model-dir' ] || exit 1
[ "$3" = '--transcript-mode' ] && [ "$4" = 'verbatim' ] || exit 2
[ "$5" = '--word-timestamps' ] && [ "$6" = '-l' ] && [ "$7" = 'fr' ] || exit 3
[ "$8" = '/dev/stdin' ] || exit 4
header=$(dd bs=1 count=4 2>/dev/null)
[ "$header" = 'RIFF' ] || exit 5
cat > /dev/null
printf 'Synthetic test.\n 0.00 0.25 Synthetic\n 0.25 0.50 test.\n'
"#,
        );
        let wav = audio_prep::write_pcm16_wav_bytes(&[0; 16000], 16000);
        let output = run_cli(
            &runtime,
            _dir.path(),
            "fr",
            wav,
            &CancellationToken::new(),
            std::time::Duration::from_secs(10),
        )
        .await
        .unwrap();
        let (text, words) = parse_output(&output.stdout).unwrap();
        assert_eq!(text, "Synthetic test.");
        let segments = merge::merge_words_with_speakers(&text, &words, &[]).unwrap();
        assert_eq!(segments[0].text, text);
    }

    #[test]
    fn incomplete_alignment_cannot_be_attributed() {
        let (text, words) =
            parse_output(b"Synthetic complete text.\n 0.0 0.5 Synthetic\n").unwrap();
        assert!(merge::merge_words_with_speakers(&text, &words, &[]).is_none());
        assert_eq!(text, "Synthetic complete text.");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn early_exit_never_echoes_child_output() {
        let (_dir, runtime) = fake_runtime(
            "#!/bin/sh\nprintf 'sensitive transcript'\nprintf 'sensitive transcript' >&2\nexit 7\n",
        );
        let error = run_cli(
            &runtime,
            _dir.path(),
            "en",
            vec![0; 100000],
            &CancellationToken::new(),
            std::time::Duration::from_secs(10),
        )
        .await
        .unwrap_err();
        assert!(!error.to_string().contains("sensitive"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_stdout_is_drained_while_audio_write_waits_for_stdin() {
        let (dir, runtime) = fake_runtime(
            "#!/bin/sh\ndd if=/dev/zero bs=65536 count=16 2>/dev/null\ncat > /dev/null\n",
        );
        let output = run_cli(
            &runtime,
            dir.path(),
            "en",
            vec![0; 2 * 1024 * 1024],
            &CancellationToken::new(),
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(output.stdout.len(), 1024 * 1024);
    }

    #[cfg(unix)]
    async fn assert_child_exited(marker: &std::path::Path) {
        let pid = std::fs::read_to_string(marker).expect("child launched");
        for _ in 0..50 {
            if !tokio::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .unwrap()
                .success()
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("Cohere child remained alive");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hung_child_timeout_kills_process() {
        let (_dir, runtime) =
            fake_runtime("#!/bin/sh\nprintf '%s' $$ > child.pid\nexec sleep 30\n");
        let error = run_cli(
            &runtime,
            _dir.path(),
            "en",
            vec![],
            &CancellationToken::new(),
            std::time::Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("timed out"),
            "expected timeout error, got: {error}"
        );
        assert_child_exited(&_dir.path().join("child.pid")).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_after_launch_with_blocked_stdin_kills_process() {
        let (_dir, runtime) =
            fake_runtime("#!/bin/sh\nprintf '%s' $$ > child.pid\nexec sleep 30\n");
        let cancel = CancellationToken::new();
        let marker = _dir.path().join("child.pid");
        let cancelled = cancel.clone();
        let signal = async {
            while !marker.is_file() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            cancelled.cancel();
        };
        let (result, _) = tokio::join!(
            run_cli(
                &runtime,
                _dir.path(),
                "en",
                vec![0; 8 * 1024 * 1024],
                &cancel,
                std::time::Duration::from_secs(2)
            ),
            signal
        );
        assert!(matches!(result, Err(AppError::Cancelled)));
        assert_child_exited(&marker).await;
    }

    #[tokio::test]
    async fn pre_cancelled_does_not_launch_cli() {
        let provider = CohereLocalSttProvider::new(
            "/missing".into(),
            "cohere-transcribe-2.0".into(),
            "seg".into(),
            "emb".into(),
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = provider
            .transcribe(
                AudioData {
                    samples: vec![],
                    sample_rate: 16000,
                    channels: 1,
                },
                SttConfig::default(),
                cancel,
            )
            .await;
        assert!(matches!(result, Err(AppError::Cancelled)));
    }

    #[test]
    fn language_code_trims_surrounding_whitespace() {
        assert_eq!(language_code(Some("  fr-CA  ")).unwrap(), "fr");
        assert_eq!(language_code(Some(" EN_US ")).unwrap(), "en");
    }

    #[test]
    fn diarization_plan_checks_models_first_and_flags_incomplete_alignment() {
        // Diarization disabled -> skip with no failure.
        assert_eq!(
            plan_cohere_diarization(false, true, false, false, false),
            CohereDiarizationPlan::Skip { failed: None }
        );
        // Models missing + incomplete alignment -> skip with None (models_unavailable),
        // NEVER word_alignment_incomplete.
        assert_eq!(
            plan_cohere_diarization(true, false, false, false, false),
            CohereDiarizationPlan::Skip { failed: None }
        );
        // Models present + incomplete alignment -> explicit word_alignment_incomplete
        // (must not be misclassified as missing models).
        assert_eq!(
            plan_cohere_diarization(true, true, false, false, false),
            CohereDiarizationPlan::Skip {
                failed: Some("word_alignment_incomplete"),
            }
        );
        // Models present + non-empty text with zero timed words -> word_alignment_incomplete.
        assert_eq!(
            plan_cohere_diarization(true, true, false, true, false),
            CohereDiarizationPlan::Skip {
                failed: Some("word_alignment_incomplete"),
            }
        );
        // Models present + complete alignment -> Run.
        assert_eq!(
            plan_cohere_diarization(true, true, false, false, true),
            CohereDiarizationPlan::Run
        );
    }

    #[test]
    fn cohere_supports_diarization_rejects_zero_byte_and_truncated_catalog_models() {
        let dir = tempfile::tempdir().unwrap();
        let seg = dir.path().join("segmentation-3.0.onnx");
        let emb = dir.path().join("wespeaker_en_voxceleb_CAM++.onnx");
        let provider = CohereLocalSttProvider::new(
            dir.path().to_path_buf(),
            "cohere-transcribe-2.0".into(),
            seg.clone(),
            emb.clone(),
        );
        assert!(!provider.supports_diarization());

        std::fs::write(&seg, b"").unwrap();
        std::fs::write(&emb, b"").unwrap();
        assert!(!provider.supports_diarization());

        std::fs::write(&seg, b"short").unwrap();
        std::fs::write(&emb, b"short").unwrap();
        assert!(!provider.supports_diarization());

        std::fs::File::create(&seg)
            .unwrap()
            .set_len(5_983_836)
            .unwrap();
        std::fs::File::create(&emb)
            .unwrap()
            .set_len(29_292_684)
            .unwrap();
        assert!(provider.supports_diarization());
    }

    #[test]
    fn cohere_transcribe_runs_cli_and_diarization_via_join_and_drops_lock_inside_cli_future() {
        let src = include_str!("cohere_provider.rs");
        let body = src
            .split("async fn transcribe(")
            .nth(1)
            .and_then(|rest| rest.split("async fn transcribe_stream(").next())
            .expect("transcribe body must exist");
        assert!(
            body.contains("tokio::join!(cohere_fut, diar_fut)"),
            "Cohere must run CLI and diarization concurrently via tokio::join!"
        );
        let cohere_fut_body = body
            .split("let cohere_fut = async {")
            .nth(1)
            .and_then(|rest| rest.split("let diar_fut = async {").next())
            .expect("cohere_fut body must exist");
        assert!(
            cohere_fut_body.contains("drop(_guard);"),
            "COHERE_LOCK read guard must be dropped inside cohere_fut right after run_cli"
        );
        assert!(
            body.contains("diarize_best_available_with_legacy_paths"),
            "Cohere must use zero-round-trip auto-engine f32 diarization"
        );
    }

    #[test]
    fn cohere_supports_diarization_true_when_only_community1_models_present() {
        let dir = tempfile::tempdir().unwrap();
        let seg = models::pyannote_model_path(dir.path(), "segmentation-3.0.onnx");
        let emb = models::pyannote_model_path(dir.path(), "wespeaker_en_voxceleb_CAM++.onnx");
        let provider = CohereLocalSttProvider::new(
            dir.path().to_path_buf(),
            "cohere-transcribe-2.0".into(),
            seg,
            emb,
        );
        assert!(!provider.supports_diarization());

        let c1_dir = models::community1_dir(dir.path());
        std::fs::create_dir_all(&c1_dir).unwrap();
        for entry in models::COMMUNITY1_CATALOG {
            std::fs::File::create(c1_dir.join(entry.filename))
                .unwrap()
                .set_len(entry.size_bytes)
                .unwrap();
        }
        assert!(provider.supports_diarization());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn early_exit_on_large_audio_reports_process_failure_not_broken_pipe() {
        // Exit immediately without draining stdin while parent writes 512 KiB
        // (well above the ~64 KiB OS pipe buffer, forcing EPIPE on stdin).
        let (_dir, runtime) = fake_runtime("#!/bin/sh\nexit 137\n");
        let err = run_cli(
            &runtime,
            _dir.path(),
            "en",
            vec![0; 512 * 1024],
            &CancellationToken::new(),
            std::time::Duration::from_secs(10),
        )
        .await
        .expect_err("early crash must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("Cohere transcription failed"),
            "early exit must report process failure, not BrokenPipe; got: {msg}"
        );
        assert!(
            !msg.contains("Cannot send audio"),
            "must not mask early crash as pipe write error; got: {msg}"
        );
    }

    #[tokio::test]
    async fn empty_and_corrupt_header_audio_short_circuit_before_cohere_cli() {
        let provider = CohereLocalSttProvider::new(
            PathBuf::from("/nonexistent-cohere-dir"),
            "cohere-transcribe-2.0".into(),
            PathBuf::from("/nonexistent/seg.onnx"),
            PathBuf::from("/nonexistent/emb.onnx"),
        );
        let cfg = SttConfig {
            language: Some("en".into()),
            ..Default::default()
        };
        for audio in [
            AudioData {
                samples: vec![],
                sample_rate: 16_000,
                channels: 1,
            },
            AudioData {
                samples: vec![0.5; 512],
                sample_rate: 0,
                channels: 1,
            },
        ] {
            let t = provider
                .transcribe(audio, cfg.clone(), CancellationToken::new())
                .await
                .expect("empty/corrupt-header audio must short-circuit before runtime check");
            assert!(t.text.is_empty());
            assert!(t.segments.is_empty());
            assert_eq!(t.provider, "cohere-local");
        }
    }
}
