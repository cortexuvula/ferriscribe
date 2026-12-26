//! Post-decode transcript transforms shared by the app pipeline and the
//! local evaluation harness.
//!
//! These functions were moved verbatim from
//! `src-tauri/src/commands/transcription/helpers.rs` so the local-eval
//! harness (stage B/C of the 3-stage comparison) can apply the EXACT
//! production transforms to raw decoder output without duplicating logic
//! (a copy would drift; this is the single source of truth). The app
//! re-exports them from the same names, so behavior is unchanged.
//!
//! Stage model (see docs/eval/local-eval-accuracy-diarization.md):
//! - Stage A: raw whisper decoder output (segments from `whisper.rs`)
//! - Stage B: saved/stored transcript (after repetition filters)
//! - Stage C: displayed/copied text (after speaker formatting)

use std::borrow::Cow;

use medical_core::types::stt::Transcript;
#[cfg(test)]
use medical_core::types::stt::TranscriptSegment;

/// Detect the repeated-short-phrase pattern Whisper produces when fed silence
/// (classic: "Thank you. Thank you. Thank you. ...").
///
/// Conservative by design: requires at least 3 sentence-like segments that are
/// all identical (case-insensitive, whitespace-normalised) and short. Callers
/// should gate this on a known-silent source so legitimate short transcripts
/// aren't rejected.
pub fn is_repeated_phrase_hallucination(text: &str) -> bool {
    let segments: Vec<String> = text
        .split(['.', '!', '?', '\n', '。', '！', '？'])
        .map(|s| {
            s.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect();
    if segments.len() < 3 {
        return false;
    }
    let first = &segments[0];
    // Long segments are almost never hallucinations — real speech is varied.
    if first.chars().count() > 80 {
        return false;
    }
    segments.iter().all(|s| s == first)
}

/// Normalize a token for repetition-loop comparison by stripping trailing
/// sentence/clause punctuation and lowercasing. Falls back to the lowercased
/// raw token if stripping would make it empty (e.g. standalone `"..."`).
fn normalize_loop_token(tok: &str) -> String {
    let stripped = tok.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | ',' | '!' | '?' | ';' | ':' | '。' | '！' | '？' | '、' | '，'
        )
    });
    if stripped.is_empty() {
        tok.to_lowercase()
    } else {
        stripped.to_lowercase()
    }
}

/// Collapse whisper.cpp repetition loops within a transcript segment.
///
/// Whisper sometimes produces loops like "okay okay okay all right all right
/// all right all right" within a single segment — a decoding pathology, not
/// real speech. This function detects when the segment's tokens repeat a
/// short sub-sequence (1-4 words) 3+ times and collapses the repetition to
/// a single instance.
///
/// Conservative: only collapses when the *entire* segment is dominated by
/// the repeated pattern (the repeated block covers > 60% of the segment).
/// A real sentence that happens to repeat a word ("the patient said the
/// patient said...") won't be touched because the surrounding words break
/// the pattern.
pub fn collapse_repetition_loops(text: &str) -> String {
    let mut current = text.to_string();
    // Bounded fixed-point passes (max 3) so compound loops like
    // "okay okay okay okay all right all right all right all right" collapse
    // cleanly without ever looping unboundedly.
    for _ in 0..3 {
        let tokens: Vec<&str> = current.split_whitespace().collect();
        if tokens.len() < 6 {
            return current; // too short to have a meaningful loop
        }
        let normalized: Vec<String> = tokens.iter().map(|t| normalize_loop_token(t)).collect();

        let mut next: Option<String> = None;
        for pattern_len in 1..=4usize {
            if let Some(collapsed) = try_collapse_pattern(&tokens, &normalized, pattern_len) {
                next = Some(collapsed);
                break;
            }
        }
        match next {
            Some(collapsed) if collapsed != current => current = collapsed,
            _ => break,
        }
    }
    current
}

/// If the tokens contain a repeating `pattern_len`-word block (3+ consecutive
/// times, starting at any token offset) that dominates the segment (> 60% of
/// tokens), collapse that repeated block to a single instance while preserving
/// any prefix and suffix tokens.
fn try_collapse_pattern(
    tokens: &[&str],
    normalized: &[String],
    pattern_len: usize,
) -> Option<String> {
    if tokens.len() < pattern_len * 3 {
        return None;
    }

    let max_start = tokens.len() - pattern_len * 3;
    let mut best: Option<(usize, usize, usize)> = None; // (repeated_tokens, start, end)

    let mut start = 0usize;
    while start <= max_start {
        let pattern_norm = &normalized[start..start + pattern_len];
        let mut reps = 1usize;
        let mut end = start + pattern_len;
        while end + pattern_len <= tokens.len()
            && normalized[end..end + pattern_len] == *pattern_norm
        {
            reps += 1;
            end += pattern_len;
        }

        if reps >= 3 {
            let repeated_count = reps * pattern_len;
            // Strict > 60% dominance threshold (`repeated_count / tokens.len() > 3/5`).
            if repeated_count * 5 > tokens.len() * 3
                && best.is_none_or(|(best_count, _, _)| repeated_count > best_count)
            {
                best = Some((repeated_count, start, end));
            }
            // Jump past the already-scanned run to avoid O(n^2) re-scanning.
            start = end;
        } else {
            start += 1;
        }
    }

    let (_, start, end) = best?;
    let mut parts: Vec<&str> = Vec::with_capacity(tokens.len() - (end - start) + pattern_len);
    parts.extend_from_slice(&tokens[..start]);
    parts.extend_from_slice(&tokens[start..start + pattern_len]);
    parts.extend_from_slice(&tokens[end..]);
    Some(parts.join(" "))
}

/// Cohere verbatim output must bypass Whisper-specific cleanup and retries.
pub fn is_cohere_transcript(transcript: &Transcript) -> bool {
    transcript.provider == "cohere-local"
        || (transcript.provider == "remote"
            && transcript
                .metadata
                .get("stt_engine")
                .and_then(|v| v.as_str())
                == Some("cohere"))
}

/// Apply repetition-loop collapse to each segment of a transcript, returning
/// a new transcript text. Called after whisper transcription but before
/// formatting/storage.
pub fn filter_segment_repetitions(transcript: &mut Transcript) {
    if is_cohere_transcript(transcript) {
        return;
    }
    let mut changed = false;
    for seg in &mut transcript.segments {
        let original = &seg.text;
        let collapsed = collapse_repetition_loops(original);
        if collapsed != *original {
            tracing::warn!(
                original_len = original.len(),
                collapsed_len = collapsed.len(),
                "collapsed whisper repetition loop in segment"
            );
            seg.text = collapsed;
            changed = true;
        }
    }
    // Rebuild transcript.text if any segment was modified, so downstream
    // code (hallucination guard, formatting) sees consistent content.
    if changed {
        transcript.text = transcript
            .segments
            .iter()
            .map(|s| s.text.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }
}

/// Normalize an optional speaker label for comparison and rendering:
/// whitespace-only labels are treated the same as `None`.
fn normalized_speaker(speaker: Option<&str>) -> Option<&str> {
    speaker.map(str::trim).filter(|s| !s.is_empty())
}

/// Filter runs of 3+ consecutive identical segments from the same speaker —
/// whisper.cpp repetition hallucinations that occur when the decoder gets
/// stuck in a high-probability loop during low-energy/noisy audio.
///
/// Clinical fidelity rules:
/// - Runs break on speaker change so cross-speaker exchanges like
///   `Patient: "No." / Clinician: "No." / Patient: "No."` are never dropped.
/// - Substantive multi-word statements (`>= 3` words, e.g. `"Take 500 mg
///   twice a day"` echoed into a trailing pause) retain their first occurrence
///   (`i+1..run_end` dropped) so real clinical speech is never erased.
/// - Short filler hallucinations (`< 3` words, e.g. `"so"` × 6, `"thank you"` × 3)
///   drop the entire run (`i..run_end`).
/// - Empty/whitespace segments are skipped when grouping runs and filtered out
///   when rebuilding `transcript.text`.
pub fn filter_cross_segment_repetitions(transcript: &mut Transcript) {
    if is_cohere_transcript(transcript) {
        return;
    }
    const MIN_RUN_LEN: usize = 3;
    const SUBSTANTIVE_MIN_WORDS: usize = 3;

    let segments = &transcript.segments;
    if segments.len() < MIN_RUN_LEN {
        return;
    }

    // Collect indices of non-empty segments so intervening blank segments
    // cannot fragment an identical-segment run.
    let non_empty: Vec<usize> = segments
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.text.trim().is_empty())
        .map(|(idx, _)| idx)
        .collect();
    if non_empty.len() < MIN_RUN_LEN {
        return;
    }

    let mut drop_indices: Vec<usize> = Vec::new();
    let mut pos = 0usize;
    while pos < non_empty.len() {
        let first_idx = non_empty[pos];
        let current_key = segments[first_idx].text.trim().to_lowercase();
        let current_speaker = normalized_speaker(segments[first_idx].speaker.as_deref());

        let mut run_end_pos = pos + 1;
        while run_end_pos < non_empty.len() {
            let next_seg = &segments[non_empty[run_end_pos]];
            if normalized_speaker(next_seg.speaker.as_deref()) == current_speaker
                && next_seg.text.trim().to_lowercase() == current_key
            {
                run_end_pos += 1;
            } else {
                break;
            }
        }

        let run_len = run_end_pos - pos;
        if run_len >= MIN_RUN_LEN {
            let keep_first = current_key.split_whitespace().count() >= SUBSTANTIVE_MIN_WORDS;
            // PHI guard: log the length and counts only — segment text is
            // transcript content and must never reach the persistent log.
            tracing::warn!(
                text_len = current_key.len(),
                run_len,
                keep_first,
                "filtering cross-segment repetition (whisper hallucination)"
            );
            let drop_start = if keep_first { pos + 1 } else { pos };
            drop_indices.extend(non_empty[drop_start..run_end_pos].iter().copied());
        }
        pos = run_end_pos;
    }

    if drop_indices.is_empty() {
        return;
    }

    // Retain only segments not in the drop set.
    let drop_set: std::collections::HashSet<usize> = drop_indices.into_iter().collect();
    transcript.segments = transcript
        .segments
        .iter()
        .enumerate()
        .filter(|(idx, _)| !drop_set.contains(idx))
        .map(|(_, seg)| seg.clone())
        .collect();

    // Rebuild the joined text so downstream guards see the filtered result.
    transcript.text = transcript
        .segments
        .iter()
        .map(|s| s.text.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
}

/// Prevent embedded blank lines (`\n\n`, `\r\n`, or leading/trailing `\n`)
/// inside a segment body from splitting speaker paragraph blocks in
/// `format_transcript_with_speakers` / `TranscriptView`. Preserves leading
/// and trailing horizontal spaces for Cohere lossless spacing.
fn sanitize_segment_body(text: &str) -> Cow<'_, str> {
    if !text.contains('\n') && !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for line in normalized.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    Cow::Owned(out)
}

/// Build the speaker-attributed stored/copied text for a transcript.
///
/// Moved verbatim from
/// `src-tauri/src/commands/transcription/inner.rs::format_transcript_with_speakers`
/// so the harness's stage C matches production byte-for-byte.
///
/// - No speaker labels on non-empty segments → the flat joined text.
/// - SRT-style `HH:MM:SS,mmm --> HH:MM:SS,mmm` timestamp, then `[Speaker N]`
///   (1-based, matching merge.rs) or the shared `[Speaker unassigned]` marker
///   for spans diarization could not attribute — an unlabeled span must NEVER
///   inherit the previous speaker's label (DATA INTEGRITY: the stored text is
///   pasted into clinical notes and fed to the SOAP prompt verbatim).
pub fn format_transcript_with_speakers(transcript: &Transcript) -> String {
    let any_speakers = transcript
        .segments
        .iter()
        .any(|s| normalized_speaker(s.speaker.as_deref()).is_some() && !s.text.trim().is_empty());
    if !any_speakers {
        return transcript.text.clone();
    }

    let is_cohere = is_cohere_transcript(transcript);
    let mut result = String::new();

    for seg in &transcript.segments {
        if seg.text.trim().is_empty() {
            continue;
        }
        let raw_text = if is_cohere {
            seg.text.as_str()
        } else {
            seg.text.trim()
        };
        let text = sanitize_segment_body(raw_text);
        if text.trim().is_empty() {
            continue;
        }
        let speaker = normalized_speaker(seg.speaker.as_deref());

        if !result.is_empty() {
            result.push_str("\n\n");
        }

        // SRT-style timestamp: HH:MM:SS,mmm --> HH:MM:SS,mmm
        result.push_str(&format_srt_timestamp(seg.start, seg.end));
        result.push(' ');

        match speaker {
            Some(label) => result.push_str(&format!("[{label}] ")),
            None => {
                result.push_str(crate::transcript_markers::SPEAKER_UNASSIGNED_MARKER);
                result.push(' ');
            }
        }

        result.push('\n');
        result.push_str(text.as_ref());
    }

    result
}

/// Format a start/end timestamp pair (in seconds) as an SRT-style range:
/// `00:00:01,340 --> 00:00:03,750`
pub fn format_srt_timestamp(start: f64, end: f64) -> String {
    format!("{} --> {}", format_srt_time(start), format_srt_time(end))
}

/// Format a single timestamp (in seconds) as `HH:MM:SS,mmm`.
///
/// Non-finite (`NaN`, `±∞`) and negative values clamp to `00:00:00,000`;
/// finite values at or above 100 hours clamp to `99:59:59,999` so the `HH`
/// field stays two digits for downstream SRT header parsers.
pub fn format_srt_time(t: f64) -> String {
    const MAX_MS: u64 = 99 * 3_600_000 + 59 * 60_000 + 59 * 1_000 + 999;
    let total_ms = if !t.is_finite() || t <= 0.0 {
        0u64
    } else {
        let ms = (t * 1000.0).round();
        if !ms.is_finite() || ms >= MAX_MS as f64 {
            MAX_MS
        } else {
            ms as u64
        }
    };
    let hours = total_ms / 3_600_000;
    let minutes = (total_ms % 3_600_000) / 60_000;
    let seconds = (total_ms % 60_000) / 1_000;
    let millis = total_ms % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02},{millis:03}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(text: &str, start: f64) -> TranscriptSegment {
        TranscriptSegment {
            text: text.to_string(),
            start,
            end: start + 2.0,
            speaker: None,
            confidence: None,
        }
    }

    fn mk_transcript(segments: Vec<TranscriptSegment>) -> Transcript {
        let text = segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        Transcript {
            text,
            segments,
            language: None,
            duration_seconds: None,
            provider: "test".to_string(),
            metadata: serde_json::json!({}),
        }
    }

    // ---- is_repeated_phrase_hallucination ----

    #[test]
    fn detects_thank_you_hallucination() {
        assert!(is_repeated_phrase_hallucination(
            "Thank you. Thank you. Thank you. Thank you."
        ));
    }

    #[test]
    fn detects_case_insensitive_repetition() {
        assert!(is_repeated_phrase_hallucination("Okay. okay. OKAY. Okay."));
    }

    #[test]
    fn rejects_varied_speech() {
        assert!(!is_repeated_phrase_hallucination(
            "Hello there. How are you today? I am fine."
        ));
    }

    #[test]
    fn rejects_short_transcript() {
        assert!(!is_repeated_phrase_hallucination("Thank you. Thank you."));
    }

    #[test]
    fn rejects_empty_transcript() {
        assert!(!is_repeated_phrase_hallucination(""));
    }

    #[test]
    fn rejects_long_repeated_segments() {
        let long = "word ".repeat(30);
        let text = format!("{long}. {long}. {long}.");
        assert!(!is_repeated_phrase_hallucination(&text));
    }

    // ---- collapse_repetition_loops / filter_segment_repetitions ----

    #[test]
    fn collapse_single_word_loop() {
        let collapsed = collapse_repetition_loops("okay okay okay okay okay okay");
        assert_eq!(collapsed, "okay");
    }

    #[test]
    fn collapse_multi_word_loop() {
        let collapsed = collapse_repetition_loops(
            "all right all right all right all right all right all right",
        );
        assert_eq!(collapsed, "all right");
    }

    #[test]
    fn keeps_short_text() {
        assert_eq!(collapse_repetition_loops("okay okay"), "okay okay");
    }

    #[test]
    fn keeps_normal_text() {
        let text = "the patient reports chest pain on exertion";
        assert_eq!(collapse_repetition_loops(text), text);
    }

    // ---- filter_cross_segment_repetitions ----

    #[test]
    fn filter_cross_segment_repetitions_strips_trailing_so_so_so() {
        let mut t = mk_transcript(vec![
            seg("first sentence here", 0.0),
            seg("so", 2.0),
            seg("so", 4.0),
            seg("so", 6.0),
        ]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(t.segments.len(), 1);
        assert_eq!(t.segments[0].text, "first sentence here");
        assert_eq!(t.text, "first sentence here");
    }

    #[test]
    fn filter_cross_segment_repetitions_keeps_distinct_segments() {
        let mut t = mk_transcript(vec![
            seg("first", 0.0),
            seg("second", 2.0),
            seg("third", 4.0),
        ]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(t.segments.len(), 3);
    }

    #[test]
    fn filter_cross_segment_repetitions_keeps_short_runs() {
        let mut t = mk_transcript(vec![seg("so", 0.0), seg("so", 2.0)]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(t.segments.len(), 2);
    }

    #[test]
    fn filter_cross_segment_repetitions_keeps_first_copy_of_substantive_echoes() {
        let phrase = "I see a counsellor once every two weeks";
        let mut t = mk_transcript(vec![
            seg("intro", 0.0),
            seg(phrase, 2.0),
            seg(phrase, 4.0),
            seg(phrase, 6.0),
            seg("outro", 8.0),
        ]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(t.segments.len(), 3);
        assert_eq!(t.segments[0].text, "intro");
        assert_eq!(t.segments[1].text, phrase);
        assert_eq!(t.segments[2].text, "outro");
        assert_eq!(t.text, format!("intro {phrase} outro"));
    }

    #[test]
    fn filter_cross_segment_repetitions_breaks_runs_on_speaker_change() {
        let mut s1 = seg("No.", 0.0);
        s1.speaker = Some("Speaker 1".to_string());
        let mut s2 = seg("No.", 2.0);
        s2.speaker = Some("Speaker 2".to_string());
        let mut s3 = seg("No.", 4.0);
        s3.speaker = Some("Speaker 1".to_string());
        let mut t = mk_transcript(vec![s1, s2, s3]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(
            t.segments.len(),
            3,
            "cross-speaker negations must never be dropped"
        );
        assert_eq!(t.text, "No. No. No.");
    }

    #[test]
    fn filter_cross_segment_repetitions_skips_empty_segments_and_avoids_double_spaces() {
        let mut t = mk_transcript(vec![
            seg("hello", 0.0),
            seg("   ", 1.0),
            seg("so", 2.0),
            seg("", 3.0),
            seg("so", 4.0),
            seg("so", 6.0),
        ]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(t.text, "hello");
    }

    #[test]
    fn repeated_phrase_hallucination_normalizes_whitespace_and_cjk_punctuation() {
        assert!(is_repeated_phrase_hallucination(
            "Thank  you. Thank\tyou. Thank   you."
        ));
        assert!(is_repeated_phrase_hallucination("谢谢。谢谢。谢谢。"));
        assert!(is_repeated_phrase_hallucination(
            "ありがとう！ありがとう！ありがとう！"
        ));
        assert!(is_repeated_phrase_hallucination("はい？はい？はい？"));
    }

    #[test]
    fn collapse_repetition_loops_handles_unanchored_trailing_and_punctuated_loops() {
        // Docstring example (loop starts at token 3, not token 0).
        assert_eq!(
            collapse_repetition_loops("okay okay okay all right all right all right all right"),
            "okay okay okay all right"
        );
        // Trailing Whisper loop with varied trailing punctuation.
        assert_eq!(
            collapse_repetition_loops(
                "Take 500 mg daily, okay, okay. okay! okay, okay, okay, okay, okay."
            ),
            "Take 500 mg daily, okay,"
        );
        // Real clinical sentence with only 2 repeats stays intact.
        let real = "The patient said the patient said the pain started yesterday morning";
        assert_eq!(collapse_repetition_loops(real), real);
    }

    #[test]
    fn format_srt_time_clamps_non_finite_negative_and_overflowing_values() {
        assert_eq!(format_srt_time(-3.5), "00:00:00,000");
        assert_eq!(format_srt_time(f64::NAN), "00:00:00,000");
        assert_eq!(format_srt_time(f64::INFINITY), "00:00:00,000");
        assert_eq!(format_srt_time(f64::NEG_INFINITY), "00:00:00,000");
        assert_eq!(format_srt_time(1e12), "99:59:59,999");
    }

    #[test]
    fn format_transcript_with_speakers_sanitizes_blank_lines_and_empty_speakers() {
        // Empty speaker / empty text should not trigger speaker formatting.
        let mut blank_sp = seg("hello world", 0.0);
        blank_sp.speaker = Some("   ".to_string());
        let mut empty_txt = seg("   ", 1.0);
        empty_txt.speaker = Some("Speaker 1".to_string());
        let t_flat = Transcript {
            text: "hello world".to_string(),
            segments: vec![blank_sp, empty_txt],
            language: None,
            duration_seconds: None,
            provider: "test".to_string(),
            metadata: serde_json::json!({}),
        };
        assert_eq!(format_transcript_with_speakers(&t_flat), "hello world");

        // Embedded `\n\n` inside segment text must not split speaker paragraph.
        let mut s1 = seg("Line one.\n\nLine two.", 0.0);
        s1.speaker = Some("Speaker 1".to_string());
        let mut s2 = seg("   ", 2.0);
        s2.speaker = Some("Speaker 2".to_string());
        let mut t = mk_transcript(vec![s1, s2]);
        t.provider = "cohere-local".to_string();
        let out = format_transcript_with_speakers(&t);
        assert_eq!(
            out.split("\n\n").count(),
            1,
            "whitespace-only Cohere segment skipped and embedded blank line collapsed: {out:?}"
        );
        assert!(out.contains("Line one.\nLine two."), "{out:?}");
    }

    // ---- format_transcript_with_speakers ----

    #[test]
    fn format_without_speakers_returns_flat_text() {
        let t = mk_transcript(vec![seg("hello world", 0.0)]);
        assert_eq!(format_transcript_with_speakers(&t), "hello world");
    }

    #[test]
    fn format_with_speakers_uses_srt_timestamps_and_one_based_labels() {
        let mut s1 = seg("hello", 1.34);
        s1.speaker = Some("Speaker 1".to_string());
        let t = mk_transcript(vec![s1]);
        let out = format_transcript_with_speakers(&t);
        assert!(
            out.contains("00:00:01,340 --> 00:00:03,340 [Speaker 1]"),
            "{out}"
        );
        assert!(out.contains("\nhello"));
    }

    #[test]
    fn format_unlabeled_span_uses_shared_marker_not_inherited_label() {
        let mut s1 = seg("first", 0.0);
        s1.speaker = Some("Speaker 1".to_string());
        let s2 = seg("second", 2.0); // no label — must NOT inherit Speaker 1
        let t = mk_transcript(vec![s1, s2]);
        let out = format_transcript_with_speakers(&t);
        assert!(!out.contains("[Speaker 1]\nsecond"), "{out}");
        assert!(
            out.contains(crate::transcript_markers::SPEAKER_UNASSIGNED_MARKER),
            "{out}"
        );
    }

    // ---- srt time formatting ----

    #[test]
    fn srt_time_formats() {
        assert_eq!(format_srt_time(0.0), "00:00:00,000");
        assert_eq!(format_srt_time(1.34), "00:00:01,340");
        assert_eq!(format_srt_time(3661.5), "01:01:01,500");
    }

    #[test]
    fn cohere_local_and_remote_bypass_whisper_repetition_filters() {
        for (provider, metadata) in [
            ("cohere-local", serde_json::Value::Null),
            ("remote", serde_json::json!({"stt_engine": "cohere"})),
        ] {
            let mut t = mk_transcript(vec![
                seg("yes yes yes yes yes yes", 0.0),
                seg("so", 2.0),
                seg("so", 4.0),
                seg("so", 6.0),
            ]);
            t.provider = provider.to_string();
            t.metadata = metadata;
            assert!(is_cohere_transcript(&t));
            let before = t.text.clone();
            filter_segment_repetitions(&mut t);
            filter_cross_segment_repetitions(&mut t);
            assert_eq!(t.text, before);
            assert_eq!(t.segments.len(), 4);
        }
    }

    #[test]
    fn cohere_speaker_formatting_preserves_segment_whitespace() {
        let mut s1 = seg("Hello ", 0.0);
        s1.speaker = Some("Speaker 1".to_string());
        let mut s2 = seg("world", 1.0);
        s2.speaker = Some("Speaker 2".to_string());
        let mut t = mk_transcript(vec![s1, s2]);
        t.provider = "cohere-local".to_string();
        let out = format_transcript_with_speakers(&t);
        let bodies: String = out
            .split("\n\n")
            .map(|b| b.split_once('\n').unwrap().1)
            .collect();
        assert_eq!(bodies, "Hello world");
    }
}
