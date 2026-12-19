//! Phase P0 Offline Diarization Benchmark & Measurement Harness (content-free).
//!
//! Benchmarks `medical_stt_providers::diarization::SpeakerDiarizer` together
//! with `merge::merge_words_with_speakers` and `merge::merge_segments_with_speakers`
//! using exact NIST/pyannote DER (1-to-1 Hungarian bijection, overlap-aware,
//! 0.0 s and 0.25 s collars), macro-averaged JER, permutation-invariant WDER +
//! `None`% rate, clinical edge metrics, RTF, and Peak RSS.
//!
//! All output (stdout Markdown tables and optional `--json-out` JSONL) is
//! strictly content-free: no transcript text or PHI ever leaves this binary.
//!
//! Run:
//! ```bash
//! cargo run --release -p medical-stt-providers --example diar_bench -- \
//!   [--models-dir <path>] [--max-speakers <N|none>] [--long-minutes <N>] \
//!   [--case <substring>] [--json-out <path>]
//! ```
//!
//! Unit tests (including all `diar_scoring` unit tests):
//! ```bash
//! cargo test -p medical-stt-providers --example diar_bench
//! ```

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use medical_core::types::AudioData;
use medical_stt_providers::audio_prep;
use medical_stt_providers::diar_scoring::{
    ClinicalEdgeMetrics, DEFAULT_SHORT_TURN_THRESHOLD_S, DerReport, JerReport, Segment,
    StageTimings, WderReport, WordAttribution, compute_clinical_edge_metrics, compute_der,
    compute_jer, compute_wder, peak_rss_bytes,
};
use medical_stt_providers::diarization::{DiarizationOutput, SpeakerTurn, diarize_best_available};
use medical_stt_providers::merge::{self, MergeOptions};
use medical_stt_providers::streaming_diar::{LiveDiarizationSession, StreamingDiarizationOutcome};
use medical_stt_providers::whisper::WhisperSegment;
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use serde::{Deserialize, Serialize};

const SAMPLE_RATE: u32 = 16_000;
const SEG_MODEL_NAME: &str = "segmentation-3.0.onnx";
const EMB_MODEL_NAME: &str = "wespeaker_en_voxceleb_CAM++.onnx";

/// Contiguous pure single-speaker interval inside AMI EN2009c (290–380 s):
/// Speaker A speaks solo with zero Speaker B overlap across 23.20 s (3 sliding windows).
const AMI_MONOLOGUE_START_S: f64 = 46.06;
const AMI_MONOLOGUE_END_S: f64 = 69.26;

/// Synthetic word slots per turn for turn-only fixtures (TTS 22 s).
const TTS_WORDS_PER_TURN: usize = 10;

/// Pause threshold and max segment span used to form Whisper-like acoustic segments
/// from oracle word timestamps (speaker-blind, matching real ASR segmentation).
const ACOUSTIC_SEG_PAUSE_S: f64 = 0.5;
const ACOUSTIC_SEG_MAX_DUR_S: f64 = 8.0;

// ───────────────────────── CLI config ─────────────────────────

struct CliArgs {
    models_dir: Option<PathBuf>,
    max_speakers: Option<u32>,
    long_minutes: Option<f64>,
    json_out: Option<PathBuf>,
    case_filter: Option<String>,
}

fn parse_args() -> CliArgs {
    let mut args = std::env::args().skip(1);
    let mut models_dir = None;
    let mut max_speakers = Some(2u32);
    let mut long_minutes = None;
    let mut json_out = None;
    let mut case_filter = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--models-dir" => {
                let v = args.next().expect("--models-dir requires a path");
                models_dir = Some(PathBuf::from(v));
            }
            "--max-speakers" => {
                let v = args.next().expect("--max-speakers requires N or 'none'");
                if v.eq_ignore_ascii_case("none") || v == "0" {
                    max_speakers = None;
                } else {
                    max_speakers = Some(v.parse::<u32>().expect("invalid --max-speakers integer"));
                }
            }
            "--long-minutes" => {
                let v = args.next().expect("--long-minutes requires a number");
                let mins = v.parse::<f64>().expect("invalid --long-minutes value");
                assert!(mins > 0.0 && mins.is_finite(), "--long-minutes must be > 0");
                long_minutes = Some(mins);
            }
            "--json-out" => {
                let v = args.next().expect("--json-out requires a path");
                json_out = Some(PathBuf::from(v));
            }
            "--case" => {
                let v = args.next().expect("--case requires a substring");
                case_filter = Some(v);
            }
            "-h" | "--help" => {
                println!(
                    "Usage: diar_bench [OPTIONS]\n\
                     \n\
                     Options:\n\
                       --models-dir <PATH>      Directory containing pyannote ONNX models\n\
                       --max-speakers <N|none>  max_speakers passed to diarizer (default: 2)\n\
                       --long-minutes <N>       Add stitched N-minute AMI scaling case\n\
                       --case <SUBSTR>          Run only benchmark cases matching SUBSTR\n\
                       --json-out <PATH>        Write content-free JSONL report to PATH\n\
                       -h, --help               Show this help"
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument: {other} (use --help)");
                std::process::exit(2);
            }
        }
    }

    CliArgs {
        models_dir,
        max_speakers,
        long_minutes,
        json_out,
        case_filter,
    }
}

fn has_pyannote_models(dir: &Path) -> bool {
    dir.join(SEG_MODEL_NAME).is_file() && dir.join(EMB_MODEL_NAME).is_file()
}

fn resolve_models_dir(cli_dir: Option<&Path>) -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = cli_dir {
        candidates.push(p.to_path_buf());
        candidates.push(p.join("pyannote"));
    }
    if let Some(env_dir) = std::env::var_os("FERRISCRIBE_MODELS_DIR") {
        let p = PathBuf::from(env_dir);
        candidates.push(p.clone());
        candidates.push(p.join("pyannote"));
    }
    if let Some(default_dir) = default_pyannote_dir() {
        candidates.push(default_dir);
    }

    for cand in &candidates {
        if has_pyannote_models(cand) {
            return cand.clone();
        }
    }

    let tried = candidates
        .iter()
        .map(|p| format!("  - {}", p.display()))
        .collect::<Vec<_>>()
        .join("\n");
    eprintln!(
        "error: pyannote models ({SEG_MODEL_NAME}, {EMB_MODEL_NAME}) not found.\n\
         Searched:\n{tried}\n\
         Pass --models-dir <path> or set FERRISCRIBE_MODELS_DIR."
    );
    std::process::exit(2);
}

fn default_pyannote_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library")
                .join("Application Support")
                .join("rust-medical-assistant")
                .join("models")
                .join("pyannote")
        })
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            Some(
                PathBuf::from(xdg)
                    .join("rust-medical-assistant")
                    .join("models")
                    .join("pyannote"),
            )
        } else {
            std::env::var_os("HOME").map(|h| {
                PathBuf::from(h)
                    .join(".local")
                    .join("share")
                    .join("rust-medical-assistant")
                    .join("models")
                    .join("pyannote")
            })
        }
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|a| {
            PathBuf::from(a)
                .join("rust-medical-assistant")
                .join("models")
                .join("pyannote")
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

// ───────────────────────── fixtures & synthetic cases ─────────────────────────

#[derive(Deserialize)]
struct AmiWord {
    start: f64,
    end: f64,
    speaker: String,
    // Intentionally omit `word` text: scoring is strictly content-free.
}

#[derive(Deserialize)]
struct AmiTurn {
    speaker: String,
    start: f64,
    end: f64,
}

#[derive(Deserialize)]
struct AmiReference {
    words: Vec<AmiWord>,
    turns: Vec<AmiTurn>,
}

#[derive(Deserialize)]
struct TtsTurn {
    speaker: String,
    start: f64,
    end: f64,
}

#[derive(Deserialize)]
struct TtsGroundTruth {
    turns: Vec<TtsTurn>,
}

/// Content-free timed reference word (timestamps + speaker ID only).
#[derive(Clone)]
struct RefWord {
    start: f64,
    end: f64,
    speaker: String,
}

/// A self-contained benchmark case.
struct BenchCase {
    name: String,
    samples_i16: Vec<i16>,
    ref_turns: Vec<Segment>,
    ref_words: Vec<RefWord>,
    /// Optional explicit acoustic segment spans `(start, end, word_indices)` for
    /// `merge_segments_with_speakers`; when `None`, derived by pause grouping.
    explicit_segments: Option<Vec<(f64, f64, Vec<usize>)>>,
    max_speakers: Option<u32>,
}

/// Decode a 16 kHz mono 16-bit PCM WAV file into `Vec<i16>`.
fn read_wav_i16(path: &Path) -> Vec<i16> {
    let bytes = std::fs::read(path)
        .unwrap_or_else(|e| panic!("failed to read WAV {}: {e}", path.display()));
    assert!(
        bytes.len() >= 44 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "not a valid RIFF/WAVE file: {}",
        path.display()
    );
    let mut pos = 12usize;
    let mut data_range: Option<(usize, usize)> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let start = pos + 8;
        let end = start.saturating_add(sz).min(bytes.len());
        if id == b"data" {
            data_range = Some((start, end));
            break;
        }
        pos = start + sz + (sz % 2);
    }
    let (start, end) = data_range.expect("WAV missing data chunk");
    bytes[start..end]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c))
        .collect()
}

/// Deterministic narrowband 8 kHz degradation: 16 kHz -> 8 kHz (anti-aliased
/// polyphase sinc low-pass at 4 kHz Nyquist) -> 16 kHz via production
/// `audio_prep::to_16k_mono_f32` + `audio_prep::f32_to_i16`.
fn degrade_to_8khz_narrowband(samples_16k: &[i16]) -> Vec<i16> {
    if samples_16k.is_empty() {
        return Vec::new();
    }
    let mono_f32: Vec<f32> = samples_16k.iter().map(|&s| s as f32 / 32_768.0).collect();

    // Step 1: 16 kHz -> 8 kHz (ratio = 0.5) using delay-compensated Blackman-Harris sinc.
    let params = SincInterpolationParameters {
        sinc_len: 256,
        f_cutoff: 0.95,
        interpolation: SincInterpolationType::Linear,
        oversampling_factor: 256,
        window: WindowFunction::BlackmanHarris2,
    };
    const CHUNK: usize = 4096;
    let ratio = 0.5_f64;
    let mut down =
        SincFixedIn::<f32>::new(ratio, 2.0, params, CHUNK, 1).expect("create 16k->8k resampler");
    let delay = down.output_delay();
    let expected_8k = ((mono_f32.len() as f64) * ratio).round() as usize;

    let mut out_8k = Vec::with_capacity(delay + expected_8k + CHUNK);
    let mut in_buf = vec![vec![0.0_f32; CHUNK]];
    let mut pos = 0usize;
    while pos + CHUNK <= mono_f32.len() {
        in_buf[0].copy_from_slice(&mono_f32[pos..pos + CHUNK]);
        let o = down.process(&in_buf, None).expect("downsample chunk");
        out_8k.extend_from_slice(&o[0]);
        pos += CHUNK;
    }
    if pos < mono_f32.len() {
        let tail = mono_f32.len() - pos;
        in_buf[0][..tail].copy_from_slice(&mono_f32[pos..]);
        in_buf[0][tail..].fill(0.0);
        let o = down.process(&in_buf, None).expect("downsample tail");
        out_8k.extend_from_slice(&o[0]);
    }
    while out_8k.len() < delay + expected_8k {
        in_buf[0].fill(0.0);
        let o = down.process(&in_buf, None).expect("flush downsampler");
        if o[0].is_empty() {
            break;
        }
        out_8k.extend_from_slice(&o[0]);
    }
    let start = delay.min(out_8k.len());
    let end = (start + expected_8k).min(out_8k.len());
    let samples_8k = out_8k[start..end].to_vec();

    // Step 2: 8 kHz -> 16 kHz through production audio_prep path.
    let audio = AudioData {
        samples: samples_8k,
        sample_rate: 8_000,
        channels: 1,
    };
    let mut resampled_16k = audio_prep::to_16k_mono_f32(&audio);
    resampled_16k.resize(samples_16k.len(), 0.0);
    audio_prep::f32_to_i16(&resampled_16k)
}

/// Slice a single-speaker monologue from AMI audio + reference words.
fn build_ami_monologue_case(
    ami_samples: &[i16],
    ami_words: &[RefWord],
    max_speakers: Option<u32>,
) -> BenchCase {
    let start_idx =
        ((AMI_MONOLOGUE_START_S * SAMPLE_RATE as f64).round() as usize).min(ami_samples.len());
    let end_idx =
        ((AMI_MONOLOGUE_END_S * SAMPLE_RATE as f64).round() as usize).min(ami_samples.len());
    let slice = ami_samples[start_idx..end_idx].to_vec();
    let dur_s = slice.len() as f64 / SAMPLE_RATE as f64;

    let ref_words: Vec<RefWord> = ami_words
        .iter()
        .filter(|w| w.start >= AMI_MONOLOGUE_START_S - 1e-6 && w.end <= AMI_MONOLOGUE_END_S + 1e-6)
        .map(|w| RefWord {
            start: (w.start - AMI_MONOLOGUE_START_S).clamp(0.0, dur_s),
            end: (w.end - AMI_MONOLOGUE_START_S).clamp(0.0, dur_s),
            speaker: w.speaker.clone(),
        })
        .collect();

    let spk = ref_words
        .first()
        .map(|w| w.speaker.clone())
        .unwrap_or_else(|| "A".to_string());

    BenchCase {
        name: "ami_monologue_1spk".to_string(),
        samples_i16: slice,
        ref_turns: vec![Segment::new(spk, 0.0, dur_s)],
        ref_words,
        explicit_segments: None,
        max_speakers,
    }
}

/// Deterministically tile the 90 s AMI clip to `target_minutes` for RTF & Peak RSS scaling.
fn build_ami_long_case(
    ami_samples: &[i16],
    ami_turns: &[Segment],
    ami_words: &[RefWord],
    target_minutes: f64,
    max_speakers: Option<u32>,
) -> BenchCase {
    let target_s = target_minutes * 60.0;
    let target_samples = (target_s * SAMPLE_RATE as f64).round() as usize;
    let clip_dur_s = ami_samples.len() as f64 / SAMPLE_RATE as f64;

    let mut samples = Vec::with_capacity(target_samples);
    let mut ref_turns = Vec::new();
    let mut ref_words = Vec::new();
    let mut rep = 0usize;

    while samples.len() < target_samples {
        let offset_s = rep as f64 * clip_dur_s;
        let remaining = target_samples - samples.len();
        let take = remaining.min(ami_samples.len());
        samples.extend_from_slice(&ami_samples[..take]);

        for t in ami_turns {
            let s = offset_s + t.start;
            let e = (offset_s + t.end).min(target_s);
            if e > s + 1e-6 {
                ref_turns.push(Segment::new(t.speaker.clone(), s, e));
            }
        }
        for w in ami_words {
            let s = offset_s + w.start;
            let e = (offset_s + w.end).min(target_s);
            if e > s + 1e-6 {
                ref_words.push(RefWord {
                    start: s,
                    end: e,
                    speaker: w.speaker.clone(),
                });
            }
        }
        rep += 1;
    }

    let label = if (target_minutes.fract()).abs() < 1e-6 {
        format!("ami_long_{}m", target_minutes.round() as usize)
    } else {
        format!("ami_long_{target_minutes:.1}m")
    };

    BenchCase {
        name: label,
        samples_i16: samples,
        ref_turns,
        ref_words,
        explicit_segments: None,
        max_speakers,
    }
}

fn load_cases(cli: &CliArgs) -> Vec<BenchCase> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // 1. AMI SDM 90 s (real room audio, 361 oracle words, 7.1% overlap)
    let ami_dir = manifest_dir.join("tests").join("diar_eval_ami");
    let ami_samples = read_wav_i16(&ami_dir.join("ami_en2009c_290-380_sdm.wav"));
    let ami_ref: AmiReference = serde_json::from_str(
        &std::fs::read_to_string(ami_dir.join("ami_en2009c_290-380_reference.json"))
            .expect("read AMI reference JSON"),
    )
    .expect("parse AMI reference JSON");

    let ami_turns: Vec<Segment> = ami_ref
        .turns
        .iter()
        .map(|t| Segment::new(t.speaker.clone(), t.start, t.end))
        .collect();
    let ami_words: Vec<RefWord> = ami_ref
        .words
        .iter()
        .map(|w| RefWord {
            start: w.start,
            end: w.end,
            speaker: w.speaker.clone(),
        })
        .collect();

    // 2. TTS 22 s two-speaker no-silence smoke fixture
    let tts_dir = manifest_dir.join("tests").join("diar_eval");
    let tts_samples = read_wav_i16(&tts_dir.join("mix_two_speaker_nosilence.wav"));
    let tts_gt: TtsGroundTruth = serde_json::from_str(
        &std::fs::read_to_string(tts_dir.join("ground_truth.json"))
            .expect("read TTS ground_truth.json"),
    )
    .expect("parse TTS ground_truth.json");

    let tts_turns: Vec<Segment> = tts_gt
        .turns
        .iter()
        .map(|t| Segment::new(t.speaker.clone(), t.start, t.end))
        .collect();
    let mut tts_words = Vec::with_capacity(tts_turns.len() * TTS_WORDS_PER_TURN);
    let mut tts_explicit_segs = Vec::with_capacity(tts_turns.len());
    for t in &tts_turns {
        let dur = (t.end - t.start) / TTS_WORDS_PER_TURN as f64;
        let mut idxs = Vec::with_capacity(TTS_WORDS_PER_TURN);
        for k in 0..TTS_WORDS_PER_TURN {
            idxs.push(tts_words.len());
            tts_words.push(RefWord {
                start: t.start + k as f64 * dur,
                end: t.start + (k + 1) as f64 * dur,
                speaker: t.speaker.clone(),
            });
        }
        tts_explicit_segs.push((t.start, t.end, idxs));
    }

    // 3. 8 kHz narrowband downsampled AMI
    let ami_8k_samples = degrade_to_8khz_narrowband(&ami_samples);

    // 4. 1-speaker monologue sliced from AMI
    let ami_monologue = build_ami_monologue_case(&ami_samples, &ami_words, cli.max_speakers);

    let mut cases = vec![
        BenchCase {
            name: "ami_sdm_90s".to_string(),
            samples_i16: ami_samples.clone(),
            ref_turns: ami_turns.clone(),
            ref_words: ami_words.clone(),
            explicit_segments: None,
            max_speakers: cli.max_speakers,
        },
        BenchCase {
            name: "tts_nosilence_22s".to_string(),
            samples_i16: tts_samples,
            ref_turns: tts_turns,
            ref_words: tts_words,
            explicit_segments: Some(tts_explicit_segs),
            max_speakers: cli.max_speakers,
        },
        BenchCase {
            name: "ami_8khz_narrowband".to_string(),
            samples_i16: ami_8k_samples,
            ref_turns: ami_turns.clone(),
            ref_words: ami_words.clone(),
            explicit_segments: None,
            max_speakers: cli.max_speakers,
        },
        ami_monologue,
    ];

    if let Some(mins) = cli.long_minutes {
        cases.push(build_ami_long_case(
            &ami_samples,
            &ami_turns,
            &ami_words,
            mins,
            cli.max_speakers,
        ));
    }

    if let Some(ref filter) = cli.case_filter {
        cases.retain(|c| c.name.contains(filter.as_str()));
    }

    cases
}

// ───────────────────────── merge & scoring ─────────────────────────

/// Group time-sorted oracle words into Whisper-like acoustic segments using only
/// inter-word pauses and a max segment duration (speaker-blind, matching Whisper).
fn group_acoustic_segments(words: &[RefWord]) -> Vec<(f64, f64, Vec<usize>)> {
    if words.is_empty() {
        return Vec::new();
    }
    let mut segs: Vec<(f64, f64, Vec<usize>)> = Vec::new();
    let mut cur_start = words[0].start;
    let mut cur_end = words[0].end;
    let mut cur_idxs = vec![0usize];

    for (i, w) in words.iter().enumerate().skip(1) {
        let gap = w.start - cur_end;
        let span = w.end - cur_start;
        if gap > ACOUSTIC_SEG_PAUSE_S || span > ACOUSTIC_SEG_MAX_DUR_S {
            segs.push((cur_start, cur_end, cur_idxs));
            cur_start = w.start;
            cur_end = w.end;
            cur_idxs = vec![i];
        } else {
            cur_end = cur_end.max(w.end);
            cur_idxs.push(i);
        }
    }
    segs.push((cur_start, cur_end, cur_idxs));
    segs
}

/// Run `merge::merge_words_with_speakers_v2` using opaque content-free word tokens
/// and configurable [`MergeOptions`], recovering the exact predicted `Option<String>`
/// speaker per word.
fn score_word_merge_with_options(
    words: &[RefWord],
    turns: &[SpeakerTurn],
    options: &MergeOptions<'_>,
) -> (WderReport, f64) {
    if words.is_empty() {
        return (compute_wder(&[]), 0.0);
    }

    let mut text = String::new();
    let mut byte_starts = Vec::with_capacity(words.len());
    let mut whisper_words = Vec::with_capacity(words.len());
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            text.push(' ');
        }
        let tok = format!("w{i}");
        byte_starts.push(text.len());
        text.push_str(&tok);
        whisper_words.push(WhisperSegment {
            text: tok,
            start: w.start,
            end: w.end,
        });
    }

    let t0 = Instant::now();
    let merged =
        merge::merge_words_with_speakers_v2(&text, &whisper_words, turns, options).segments;
    let merge_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Map each word's byte start back to the merged segment that owns it.
    let mut seg_ranges: Vec<(usize, usize, Option<String>)> = Vec::with_capacity(merged.len());
    let mut cursor = 0usize;
    for seg in merged {
        let end = cursor + seg.text.len();
        seg_ranges.push((cursor, end, seg.speaker));
        cursor = end;
    }

    let mut attrs = Vec::with_capacity(words.len());
    let mut seg_idx = 0usize;
    for (i, w) in words.iter().enumerate() {
        let pos = byte_starts[i];
        while seg_idx + 1 < seg_ranges.len() && pos >= seg_ranges[seg_idx].1 {
            seg_idx += 1;
        }
        let hyp_speaker = seg_ranges.get(seg_idx).and_then(|(_, _, spk)| spk.clone());
        attrs.push(WordAttribution {
            ref_speaker: w.speaker.clone(),
            hyp_speaker,
        });
    }

    (compute_wder(&attrs), merge_ms)
}

/// Legacy v1 word merge options (zero collar, no Viterbi smoothing, no exclusive turns).
fn merge_v1_options() -> MergeOptions<'static> {
    MergeOptions {
        exclusive_turns: None,
        nearest_turn_collar_s: 0.0,
        enable_viterbi_smoothing: false,
        ..MergeOptions::default()
    }
}

/// Run `merge::merge_words_with_speakers_v2` with default v2 options.
#[cfg(test)]
fn score_word_merge(words: &[RefWord], turns: &[SpeakerTurn]) -> (WderReport, f64) {
    score_word_merge_with_options(words, turns, &MergeOptions::default())
}

/// Run `merge::merge_segments_with_speakers_v2` on acoustic segments and propagate
/// each segment's assigned speaker down to its constituent words for WDER.
fn score_segment_merge_with_options(
    words: &[RefWord],
    explicit_segments: Option<&[(f64, f64, Vec<usize>)]>,
    turns: &[SpeakerTurn],
    options: &MergeOptions<'_>,
) -> (WderReport, f64) {
    if words.is_empty() {
        return (compute_wder(&[]), 0.0);
    }

    let owned_segs;
    let segments = match explicit_segments {
        Some(s) => s,
        None => {
            owned_segs = group_acoustic_segments(words);
            &owned_segs
        }
    };

    let whisper_segs: Vec<WhisperSegment> = segments
        .iter()
        .enumerate()
        .map(|(k, (s, e, _))| WhisperSegment {
            text: format!("seg{k}"),
            start: *s,
            end: *e,
        })
        .collect();

    let t0 = Instant::now();
    let merged = merge::merge_segments_with_speakers_v2(&whisper_segs, turns, options);
    let merge_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut word_hyp: Vec<Option<String>> = vec![None; words.len()];
    for (seg_meta, merged_seg) in segments.iter().zip(merged.iter()) {
        for &w_idx in &seg_meta.2 {
            word_hyp[w_idx] = merged_seg.speaker.clone();
        }
    }

    let attrs: Vec<WordAttribution> = words
        .iter()
        .zip(word_hyp)
        .map(|(w, hyp_speaker)| WordAttribution {
            ref_speaker: w.speaker.clone(),
            hyp_speaker,
        })
        .collect();

    (compute_wder(&attrs), merge_ms)
}

#[cfg(test)]
fn score_segment_merge(
    words: &[RefWord],
    explicit_segments: Option<&[(f64, f64, Vec<usize>)]>,
    turns: &[SpeakerTurn],
) -> (WderReport, f64) {
    score_segment_merge_with_options(words, explicit_segments, turns, &MergeOptions::default())
}

// ───────────────────────── report & runner ─────────────────────────

#[derive(Serialize)]
struct StreamingReport {
    case: String,
    engine: String,
    push_total_ms: f64,
    post_stop_finish_ms: f64,
    der_0s: Option<DerReport>,
    der_250ms: Option<DerReport>,
    wder_v2: Option<WderReport>,
    fallback_reason: Option<String>,
}

#[derive(Serialize)]
struct CaseReport {
    case: String,
    engine: String,
    audio_duration_s: f64,
    max_speakers: Option<u32>,
    hyp_turns: usize,
    der_0s: DerReport,
    der_250ms: DerReport,
    jer_0s: JerReport,
    wder_words_v1: WderReport,
    wder_words: WderReport,
    wder_segments_v1: WderReport,
    wder_segments: WderReport,
    clinical_edge: ClinicalEdgeMetrics,
    timings: StageTimings,
    warm_ms: Option<f64>,
    warm_rtf: Option<f64>,
}

fn samples_i16_to_f32(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|&s| s as f32 / 32_768.0).collect()
}

fn run_case(models_dir: &Path, case: &BenchCase, measure_warm: bool) -> CaseReport {
    let audio_duration_s = case.samples_i16.len() as f64 / SAMPLE_RATE as f64;
    let samples_f32 = samples_i16_to_f32(&case.samples_i16);
    let max_spk = case.max_speakers.map(|m| m as usize);

    let t0 = Instant::now();
    let output: DiarizationOutput =
        diarize_best_available(models_dir, &samples_f32, SAMPLE_RATE, max_spk, None, None)
            .unwrap_or_else(|e| panic!("diarize_best_available failed on {}: {e}", case.name));
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let (warm_ms, warm_rtf) = if measure_warm {
        let tw = Instant::now();
        let _ = diarize_best_available(models_dir, &samples_f32, SAMPLE_RATE, max_spk, None, None)
            .unwrap_or_else(|e| panic!("warm diarize failed on {}: {e}", case.name));
        let ms = tw.elapsed().as_secs_f64() * 1000.0;
        let rtf = if audio_duration_s > 0.0 {
            (ms / 1000.0) / audio_duration_s
        } else {
            0.0
        };
        (Some(ms), Some(rtf))
    } else {
        (None, None)
    };

    let hyp_segments: Vec<Segment> = output
        .turns
        .iter()
        .map(|t| Segment::new(format!("Speaker {}", t.speaker_id + 1), t.start, t.end))
        .collect();

    let der_0s = compute_der(&case.ref_turns, &hyp_segments, 0.0);
    let der_250ms = compute_der(&case.ref_turns, &hyp_segments, 0.25);
    let jer_0s = compute_jer(&case.ref_turns, &hyp_segments, 0.0);

    let v1_opts = merge_v1_options();
    let v2_opts = MergeOptions {
        exclusive_turns: output.exclusive_turns.as_deref(),
        ..MergeOptions::default()
    };

    let (wder_words_v1, _) =
        score_word_merge_with_options(&case.ref_words, &output.turns, &v1_opts);
    let (wder_words, merge_words_ms) =
        score_word_merge_with_options(&case.ref_words, &output.turns, &v2_opts);
    let (wder_segments_v1, _) = score_segment_merge_with_options(
        &case.ref_words,
        case.explicit_segments.as_deref(),
        &output.turns,
        &v1_opts,
    );
    let (wder_segments, merge_segments_ms) = score_segment_merge_with_options(
        &case.ref_words,
        case.explicit_segments.as_deref(),
        &output.turns,
        &v2_opts,
    );
    let clinical_edge = compute_clinical_edge_metrics(
        &case.ref_turns,
        &hyp_segments,
        DEFAULT_SHORT_TURN_THRESHOLD_S,
    );

    let mut timings = StageTimings::from_total(total_ms, audio_duration_s);
    timings.merge_words_ms = Some(merge_words_ms);
    timings.merge_segments_ms = Some(merge_segments_ms);
    timings.peak_rss_bytes = peak_rss_bytes();

    CaseReport {
        case: case.name.clone(),
        engine: output.engine.to_string(),
        audio_duration_s,
        max_speakers: case.max_speakers,
        hyp_turns: output.turns.len(),
        der_0s,
        der_250ms,
        jer_0s,
        wder_words_v1,
        wder_words,
        wder_segments_v1,
        wder_segments,
        clinical_edge,
        timings,
        warm_ms,
        warm_rtf,
    }
}

fn run_streaming_case(models_dir: &Path, case: &BenchCase) -> StreamingReport {
    let samples_f32 = samples_i16_to_f32(&case.samples_i16);
    let max_spk = case.max_speakers.map(|m| m as usize);
    let mut session =
        LiveDiarizationSession::new(SAMPLE_RATE, 1, models_dir.to_path_buf(), max_spk)
            .expect("create LiveDiarizationSession");
    let engine = session.engine().to_string();

    // Feed audio in 50 ms live-capture chunks (800 samples at 16 kHz).
    let chunk_size = (SAMPLE_RATE as usize) / 20;
    let t_push = Instant::now();
    for chunk in samples_f32.chunks(chunk_size) {
        session
            .push_samples(chunk)
            .expect("streaming push_samples failed");
    }
    let push_total_ms = t_push.elapsed().as_secs_f64() * 1000.0;

    let t_finish = Instant::now();
    let outcome = session.finish(None).expect("streaming finish failed");
    let post_stop_finish_ms = t_finish.elapsed().as_secs_f64() * 1000.0;

    match outcome {
        StreamingDiarizationOutcome::Ready(out) => {
            let hyp_segments: Vec<Segment> = out
                .turns
                .iter()
                .map(|t| Segment::new(format!("Speaker {}", t.speaker_id + 1), t.start, t.end))
                .collect();
            let der_0s = compute_der(&case.ref_turns, &hyp_segments, 0.0);
            let der_250ms = compute_der(&case.ref_turns, &hyp_segments, 0.25);
            let v2_opts = MergeOptions {
                exclusive_turns: out.exclusive_turns.as_deref(),
                ..MergeOptions::default()
            };
            let (wder_v2, _) = score_word_merge_with_options(&case.ref_words, &out.turns, &v2_opts);
            StreamingReport {
                case: case.name.clone(),
                engine: out.engine.to_string(),
                push_total_ms,
                post_stop_finish_ms,
                der_0s: Some(der_0s),
                der_250ms: Some(der_250ms),
                wder_v2: Some(wder_v2),
                fallback_reason: None,
            }
        }
        StreamingDiarizationOutcome::FallbackNeeded(reason) => StreamingReport {
            case: case.name.clone(),
            engine,
            push_total_ms,
            post_stop_finish_ms,
            der_0s: None,
            der_250ms: None,
            wder_v2: None,
            fallback_reason: Some(reason.to_string()),
        },
    }
}

fn fmt_pct(v: f64) -> String {
    format!("{:.1}%", v * 100.0)
}

fn fmt_rss_mib(bytes: Option<u64>) -> String {
    match bytes {
        Some(b) => format!("{:.1}", b as f64 / (1024.0 * 1024.0)),
        None => "n/a".to_string(),
    }
}

fn print_markdown_summary(reports: &[CaseReport], streaming: &[StreamingReport]) {
    println!("### Diarization Benchmark Summary (content-free)\n");
    println!(
        "| Case | Engine | Dur (s) | DER@0s | Miss / FA / Conf (0s) | DER@0.25s | JER@0s | WDER v2 (word / seg) | None% v2 (word / seg) | Spk (p/r, err, 1-split) | Short<1.5s Rec | Time (ms) | Warm (ms / RTF) | Peak RSS (MiB) |"
    );
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");

    for r in reports {
        let short_rec = match r.clinical_edge.short_turn_recall {
            Some(rec) => format!(
                "{:.1}% ({}/{})",
                rec * 100.0,
                r.clinical_edge.short_turn_detected,
                r.clinical_edge.short_turn_count
            ),
            None => "n/a".to_string(),
        };
        let split_flag = if r.clinical_edge.ref_speakers == 1 {
            if r.clinical_edge.single_speaker_false_split {
                "SPLIT"
            } else {
                "ok"
            }
        } else {
            "-"
        };
        let warm_str = match (r.warm_ms, r.warm_rtf) {
            (Some(ms), Some(rtf)) => format!("{ms:.1} / {rtf:.3}x"),
            _ => format!("{:.1} / {:.3}x", r.timings.total_ms, r.timings.rtf),
        };
        println!(
            "| `{}` | `{}` | {:.1} | {} | {} / {} / {} | {} | {} | {} / {} | {} / {} | {}/{}, {}, {} | {} | {:.1} | {} | {} |",
            r.case,
            r.engine,
            r.audio_duration_s,
            fmt_pct(r.der_0s.total_der),
            fmt_pct(r.der_0s.miss_rate),
            fmt_pct(r.der_0s.fa_rate),
            fmt_pct(r.der_0s.confusion_rate),
            fmt_pct(r.der_250ms.total_der),
            fmt_pct(r.jer_0s.jer),
            fmt_pct(r.wder_words.wder),
            fmt_pct(r.wder_segments.wder),
            fmt_pct(r.wder_words.unattributed_rate),
            fmt_pct(r.wder_segments.unattributed_rate),
            r.clinical_edge.pred_speakers,
            r.clinical_edge.ref_speakers,
            r.clinical_edge.speaker_count_error,
            split_flag,
            short_rec,
            r.timings.total_ms,
            warm_str,
            fmt_rss_mib(r.timings.peak_rss_bytes),
        );
    }

    println!("\n#### Merge v1 (Legacy) vs Merge v2 (Collar ±0.25s + Viterbi + Exclusive)\n");
    println!(
        "| Case | Word WDER v1 → v2 | Word None% v1 → v2 | Seg WDER v1 → v2 | Seg None% v1 → v2 |"
    );
    println!("|---|---:|---:|---:|---:|");
    for r in reports {
        println!(
            "| `{}` | {} → {} | {} → {} | {} → {} | {} → {} |",
            r.case,
            fmt_pct(r.wder_words_v1.wder),
            fmt_pct(r.wder_words.wder),
            fmt_pct(r.wder_words_v1.unattributed_rate),
            fmt_pct(r.wder_words.unattributed_rate),
            fmt_pct(r.wder_segments_v1.wder),
            fmt_pct(r.wder_segments.wder),
            fmt_pct(r.wder_segments_v1.unattributed_rate),
            fmt_pct(r.wder_segments.unattributed_rate),
        );
    }

    println!("\n#### DER@0.25s Decomposition\n");
    println!(
        "| Case | Scored Speech (s) | Overlap (s) | DER@0.25s | Miss | FA | Conf | Hyp Turns |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|");
    for r in reports {
        println!(
            "| `{}` | {:.2} | {:.2} | {} | {} | {} | {} | {} |",
            r.case,
            r.der_250ms.scored_speech_s,
            r.der_0s.overlap_speech_s,
            fmt_pct(r.der_250ms.total_der),
            fmt_pct(r.der_250ms.miss_rate),
            fmt_pct(r.der_250ms.fa_rate),
            fmt_pct(r.der_250ms.confusion_rate),
            r.hyp_turns,
        );
    }

    if !streaming.is_empty() {
        println!("\n#### Phase P4 Live Streaming Diarization (Post-Stop Latency & Parity)\n");
        println!(
            "| Case | Engine | In-Recording Push Total (ms) | Post-Stop `finish()` (ms) | Stream DER@0s | Stream DER@0.25s | Stream WDER v2 | Status |"
        );
        println!("|---|---|---:|---:|---:|---:|---:|---|");
        for s in streaming {
            let der0 = s
                .der_0s
                .as_ref()
                .map_or_else(|| "n/a".into(), |d| fmt_pct(d.total_der));
            let der25 = s
                .der_250ms
                .as_ref()
                .map_or_else(|| "n/a".into(), |d| fmt_pct(d.total_der));
            let wder = s
                .wder_v2
                .as_ref()
                .map_or_else(|| "n/a".into(), |w| fmt_pct(w.wder));
            let status = s
                .fallback_reason
                .as_deref()
                .map_or_else(|| "Ready".into(), |r| format!("Fallback({r})"));
            println!(
                "| `{}` | `{}` | {:.1} | {:.1} | {} | {} | {} | {} |",
                s.case, s.engine, s.push_total_ms, s.post_stop_finish_ms, der0, der25, wder, status
            );
        }
    }
}

fn main() {
    let cli = parse_args();
    let models_dir = resolve_models_dir(cli.models_dir.as_deref());

    eprintln!(
        "diar_bench: models={} max_speakers={:?}",
        models_dir.display(),
        cli.max_speakers
    );

    let cases = load_cases(&cli);
    assert!(!cases.is_empty(), "no benchmark cases selected");

    let mut reports = Vec::with_capacity(cases.len());

    for (idx, case) in cases.iter().enumerate() {
        eprintln!(
            "running case={} dur_s={:.1} words={} turns={}...",
            case.name,
            case.samples_i16.len() as f64 / SAMPLE_RATE as f64,
            case.ref_words.len(),
            case.ref_turns.len(),
        );
        // Measure warm repeat on the first case (ami_sdm_90s) to report both cold & warm P1 speed.
        reports.push(run_case(&models_dir, case, idx == 0));
    }

    let mut streaming_reports = Vec::new();
    for case in cases
        .iter()
        .filter(|c| c.name == "ami_sdm_90s" || c.name == "tts_nosilence_22s")
    {
        eprintln!("running streaming_diar case={}...", case.name);
        streaming_reports.push(run_streaming_case(&models_dir, case));
        if case.name == "ami_sdm_90s" {
            // Also benchmark a normal-level clinic-mic gain version (RMS ~ 0.05)
            // so we measure both far-field ultra-quiet fallback AND 90 s live post-stop latency!
            let mut norm_f32 = samples_i16_to_f32(&case.samples_i16);
            let rms = (norm_f32
                .iter()
                .map(|&s| (s as f64) * (s as f64))
                .sum::<f64>()
                / norm_f32.len().max(1) as f64)
                .sqrt() as f32;
            if rms > 0.0 && rms < 0.05 {
                let gain = (0.05 / rms).min(10.0);
                for s in &mut norm_f32 {
                    *s = (*s * gain).clamp(-1.0, 1.0);
                }
            }
            let norm_case = BenchCase {
                name: "ami_sdm_90s_norm".to_string(),
                samples_i16: audio_prep::f32_to_i16(&norm_f32),
                ref_turns: case.ref_turns.clone(),
                ref_words: case.ref_words.clone(),
                explicit_segments: case.explicit_segments.clone(),
                max_speakers: case.max_speakers,
            };
            eprintln!("running streaming_diar case={}...", norm_case.name);
            streaming_reports.push(run_streaming_case(&models_dir, &norm_case));
        }
    }

    print_markdown_summary(&reports, &streaming_reports);

    if let Some(ref json_path) = cli.json_out {
        if let Some(parent) = json_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).expect("create json-out parent dir");
        }
        let mut f = File::create(json_path)
            .unwrap_or_else(|e| panic!("create {}: {e}", json_path.display()));
        for r in &reports {
            let mut line = serde_json::to_string(r).expect("serialize case report");
            line.push('\n');
            f.write_all(line.as_bytes()).expect("write jsonl line");
        }
        eprintln!(
            "wrote {} JSONL report line(s) to {}",
            reports.len(),
            json_path.display()
        );
    }
}

#[cfg(test)]
mod bench_tests {
    use super::*;

    #[test]
    fn narrowband_8khz_preserves_length_and_signal_energy() {
        // 1 s of 440 Hz sine wave at 16 kHz (well below 4 kHz Nyquist).
        let n = SAMPLE_RATE as usize;
        let orig: Vec<i16> = (0..n)
            .map(|i| {
                let t = i as f64 / SAMPLE_RATE as f64;
                ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 12_000.0) as i16
            })
            .collect();
        let degraded = degrade_to_8khz_narrowband(&orig);
        assert_eq!(degraded.len(), orig.len(), "sample count preserved");
        let rms = (degraded.iter().map(|&s| (s as f64).powi(2)).sum::<f64>()
            / degraded.len() as f64)
            .sqrt();
        assert!(
            rms > 6_000.0,
            "440 Hz passband tone should survive 8 kHz narrowband filtering, got rms={rms:.1}"
        );
    }

    #[test]
    fn word_and_segment_merge_scoring_handles_swapped_labels_and_unattributed() {
        let words = vec![
            RefWord {
                start: 0.0,
                end: 1.0,
                speaker: "A".into(),
            },
            RefWord {
                start: 1.0,
                end: 2.0,
                speaker: "A".into(),
            },
            RefWord {
                start: 2.0,
                end: 3.0,
                speaker: "B".into(),
            },
            RefWord {
                start: 3.0,
                end: 4.0,
                speaker: "B".into(),
            },
        ];
        // Diarizer swaps speaker IDs (1 for A, 0 for B).
        let turns = vec![
            SpeakerTurn {
                speaker_id: 1,
                start: 0.0,
                end: 2.0,
            },
            SpeakerTurn {
                speaker_id: 0,
                start: 2.0,
                end: 4.0,
            },
        ];

        let (word_wder, _) = score_word_merge(&words, &turns);
        assert_eq!(word_wder.total_words, 4);
        assert_eq!(word_wder.correct_words, 4);
        assert_eq!(word_wder.unattributed_words, 0);
        assert!(word_wder.wder.abs() < 1e-9);

        // Acoustic grouping merges all 4 words (no >0.5s pause) into 1 segment spanning
        // 50% Speaker 2 + 50% Speaker 1 -> merge_segments_with_speakers returns None (ambiguous)!
        let (seg_wder, _) = score_segment_merge(&words, None, &turns);
        assert_eq!(seg_wder.total_words, 4);
        assert_eq!(seg_wder.unattributed_words, 4);
        assert!((seg_wder.unattributed_rate - 1.0).abs() < 1e-9);
    }

    #[test]
    fn ami_and_tts_fixtures_parse_cleanly() {
        let cli = CliArgs {
            models_dir: None,
            max_speakers: Some(2),
            long_minutes: None,
            json_out: None,
            case_filter: None,
        };
        let cases = load_cases(&cli);
        assert_eq!(cases.len(), 4);
        assert_eq!(cases[0].name, "ami_sdm_90s");
        assert_eq!(cases[0].ref_words.len(), 361);
        assert_eq!(cases[1].name, "tts_nosilence_22s");
        assert_eq!(cases[1].ref_turns.len(), 5);
        assert_eq!(cases[2].name, "ami_8khz_narrowband");
        assert_eq!(cases[2].samples_i16.len(), cases[0].samples_i16.len());
        assert_eq!(cases[3].name, "ami_monologue_1spk");
        assert_eq!(cases[3].ref_turns.len(), 1);
        assert_eq!(cases[3].ref_words.len(), 92);
    }
}
