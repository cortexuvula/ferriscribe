//! D4 merge-path eval, option (b): SYNTHETIC WhisperSegments derived from the
//! GT turns + the REAL diarizer output, scored through the REAL D4 merge
//! (`merge::merge_segments_with_speakers`: per-speaker overlap aggregation,
//! >=70% dominance assigns, else None/ambiguous).
//!
//! Why synthetic segments (option b): the fixture is hard-concatenated with
//! NO silence at handoffs, and on such audio whisper.cpp's segmenter can
//! return ONE giant segment smeared over the whole clip — the merge then
//! correctly returns None (ambiguity rule) and a 0% number measures the
//! segmenter fixture artifact, not the merge. Deriving segments from the GT
//! turns isolates the quantity the D-series tracks: given segmentable turns,
//! how much speaking time does the diarize->merge path attribute correctly?
//!
//! Method:
//!   1. Synthetic segments = the 5 GT turns (start/end from ground truth).
//!      Words per segment: the segment is divided into equal-duration
//!      word slots (declared uniform assumption — synthetic segments carry
//!      no token timings). 10 words per turn.
//!   2. Real diarizer (pyannote segmentation + CAM++ embeddings, prod path)
//!      runs on the fixture audio.
//!   3. Real D4 merge labels each synthetic segment.
//!   4. cluster-id -> GT speaker resolved by exact 1-to-1 optimal Hungarian
//!      bijection via `diar_scoring` (permutation-safe, never many-to-one).
//!   5. Word granularity: a word slot is CORRECT iff its segment is labeled
//!      and the label maps to the GT speaker that covers the majority of
//!      the slot's interval. Attribution = correct word-time / total
//!      word-time. Segment granularity: a segment is CORRECT iff labeled
//!      and >50% of its word-time is in GT turns of the assigned speaker.
//!   6. DER (250 ms collar, exact 1-to-1 Hungarian bijection, overlap-aware)
//!      computed via `diar_scoring::compute_der` — D4 does not touch the
//!      diarizer, so DER is unchanged by the merge.
//!
//! Run: FERRISCRIBE_DIAR_EVAL=<dir with mix_two_speaker_nosilence.wav + pyannote/> \
//!      cargo run -p medical-stt-providers --example d4_merge_eval --release

#[path = "../src/diar_scoring.rs"]
mod diar_scoring;

use std::collections::HashMap;
use std::path::PathBuf;

use diar_scoring::{Segment, compute_der, compute_jer};
use medical_stt_providers::diarization::SpeakerDiarizer;
use medical_stt_providers::merge;
use medical_stt_providers::whisper::WhisperSegment;

/// Words per synthetic turn (uniform word slots — declared assumption).
const WORDS_PER_TURN: usize = 10;

fn main() {
    let Some(dir) = std::env::var_os("FERRISCRIBE_DIAR_EVAL") else {
        eprintln!("skipping: set FERRISCRIBE_DIAR_EVAL=<staging dir>");
        std::process::exit(2);
    };
    let root = PathBuf::from(&dir);
    let mix = root.join("mix_two_speaker_nosilence.wav");
    let models = root.join("pyannote");
    for (what, p) in [("fixture", &mix), ("pyannote models", &models)] {
        assert!(p.exists(), "missing {what}: {}", p.display());
    }

    // ---- Decode fixture WAV (16 kHz mono i16) — same parser as the eval test.
    let bytes = std::fs::read(&mix).expect("read mix wav");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let mut pos = 12;
    let mut data: Option<(usize, usize)> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if id == b"data" {
            data = Some((pos + 8, sz));
        }
        pos += 8 + sz + (sz % 2);
    }
    let (doff, dsz) = data.expect("data chunk");
    let samples: Vec<i16> = bytes[doff..doff + dsz]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c))
        .collect();
    let duration_s = samples.len() as f64 / 16000.0;

    // ---- GT: spk_A/spk_B alternating, boundaries 5.0 / 9.7 / 14.0 / 18.0.
    let gt_boundaries = [5.0_f64, 9.7, 14.0, 18.0];
    let mut gt_turns: Vec<(usize, f64, f64)> = Vec::new();
    let mut speaker = 0usize;
    let mut prev = 0.0;
    for &b in gt_boundaries.iter().chain(std::iter::once(&duration_s)) {
        gt_turns.push((speaker, prev, b));
        prev = b;
        speaker = 1 - speaker;
    }

    // ---- (1) Synthetic WhisperSegments = GT turns (option b).
    let synth: Vec<WhisperSegment> = gt_turns
        .iter()
        .enumerate()
        .map(|(i, &(_, s, e))| WhisperSegment {
            text: format!("synthetic turn {i}"),
            start: s,
            end: e,
        })
        .collect();
    // Uniform word slots per segment.
    let seg_words: Vec<Vec<(f64, f64)>> = gt_turns
        .iter()
        .map(|&(_, s, e)| {
            let dur = (e - s) / WORDS_PER_TURN as f64;
            (0..WORDS_PER_TURN)
                .map(|k| (s + k as f64 * dur, s + (k + 1) as f64 * dur))
                .collect()
        })
        .collect();

    // ---- (2) Real diarizer on the fixture audio (prod path).
    let diarizer = SpeakerDiarizer::new(
        models.join("segmentation-3.0.onnx"),
        models.join("wespeaker_en_voxceleb_CAM++.onnx"),
    );
    let turns = diarizer.diarize(&samples, 16000, None).expect("diarize");
    eprintln!(
        "diarize: {} turns: {:?}",
        turns.len(),
        turns
            .iter()
            .map(|t| (t.speaker_id, (t.start, t.end)))
            .collect::<Vec<_>>()
    );

    // ---- (3) THE MERGE UNDER TEST (real D4 code, unchanged).
    let merged = merge::merge_segments_with_speakers(&synth, &turns);
    let n_none = merged.iter().filter(|s| s.speaker.is_none()).count();
    eprintln!(
        "merge: {} segments, {} None-speaker (ambiguous)",
        merged.len(),
        n_none
    );
    for s in &merged {
        eprintln!(
            "  [ {:.3} .. {:.3} ] {:?} {}",
            s.start, s.end, s.speaker, s.text
        );
    }

    // ---- (4) Exact 1-to-1 optimal speaker bijection + DER/JER via diar_scoring.
    let ref_segments: Vec<Segment> = gt_turns
        .iter()
        .map(|&(gsp, gs, ge)| Segment::new(gsp.to_string(), gs, ge))
        .collect();
    let hyp_segments: Vec<Segment> = turns
        .iter()
        .map(|t| Segment::new(t.speaker_id.to_string(), t.start, t.end))
        .collect();
    let der_report = compute_der(&ref_segments, &hyp_segments, 0.25);
    let jer_report = compute_jer(&ref_segments, &hyp_segments, 0.0);

    let cluster_to_gt: HashMap<usize, usize> = der_report
        .speaker_mapping
        .iter()
        .filter_map(|(h, r)| Some((h.parse::<usize>().ok()?, r.parse::<usize>().ok()?)))
        .collect();
    eprintln!(
        "cluster->GT speaker map (1-to-1 Hungarian): {:?}",
        cluster_to_gt
    );

    // ---- (5) Score at word and segment granularity.
    let mut total_word_time = 0.0f64;
    let mut credited_word_time = 0.0f64;
    let mut seg_correct = 0usize;
    for (si, s) in merged.iter().enumerate() {
        let words = seg_words.get(si).map(|w| w.as_slice()).unwrap_or(&[]);
        let seg_total: f64 = words.iter().map(|&(t0, t1)| (t1 - t0).max(0.0)).sum();
        total_word_time += seg_total;
        let assigned_gt = s.speaker.as_ref().and_then(|lbl| {
            lbl.rsplit(' ')
                .next()
                .and_then(|tok| tok.parse::<usize>().ok())
                .and_then(|spk| cluster_to_gt.get(&(spk - 1)).copied())
        });
        let mut seg_credit = 0.0f64;
        for &(t0, t1) in words {
            // Word slot's GT speaker = majority overlap of the slot interval.
            let mut best_gt: Option<(usize, f64)> = None;
            for &(gsp, gs, ge) in &gt_turns {
                let o = (t1.min(ge) - t0.max(gs)).max(0.0);
                if best_gt.is_none() || o > best_gt.unwrap().1 {
                    best_gt = Some((gsp, o));
                }
            }
            if let Some((_, o)) = best_gt.filter(|(g, _)| Some(*g) == assigned_gt) {
                seg_credit += o;
            }
        }
        credited_word_time += seg_credit;
        let frac = if seg_total > 0.0 {
            seg_credit / seg_total
        } else {
            0.0
        };
        let correct = assigned_gt.is_some() && frac > 0.5;
        if correct {
            seg_correct += 1;
        }
        eprintln!(
            "score seg {si}: label={:?} word_time={:.2}s credit={:.2}s frac={:.1}% correct={}",
            s.speaker,
            seg_total,
            seg_credit,
            frac * 100.0,
            correct
        );
    }

    let accuracy = if total_word_time > 0.0 {
        credited_word_time / total_word_time
    } else {
        0.0
    };

    // ---- (6) DER (250 ms collar) + JER (0 ms collar) from diar_scoring.
    let der = der_report.total_der;

    eprintln!(
        "word-granularity attribution: {:.2}s / {:.2}s = {:.1}%",
        credited_word_time,
        total_word_time,
        accuracy * 100.0
    );
    eprintln!(
        "segment granularity: {}/{} correct, {} None-labeled",
        seg_correct,
        merged.len(),
        n_none
    );
    eprintln!(
        "DER (250ms collar, 1-to-1): {:.1}% (miss={:.1}% fa={:.1}% conf={:.1}%) JER@0s: {:.1}%",
        der * 100.0,
        der_report.miss_rate * 100.0,
        der_report.fa_rate * 100.0,
        der_report.confusion_rate * 100.0,
        jer_report.jer * 100.0,
    );

    println!(
        "RESULT: method=option-b-synthetic-segments attribution_pct={:.1} word_time={:.2} credited={:.2} seg_correct={} seg_total={} none_segs={} der_pct={:.1} jer_pct={:.1}",
        accuracy * 100.0,
        total_word_time,
        credited_word_time,
        seg_correct,
        merged.len(),
        n_none,
        der * 100.0,
        jer_report.jer * 100.0,
    );
}
