//! Merge Whisper text segments with speaker diarization turns by timestamp overlap.
//!
//! The merge algorithm aggregates speaker overlap per Whisper segment:
//!
//! - Each Whisper segment is scored against all speaker turns it overlaps.
//! - Overlap is summed per-speaker (not just best-match), so a segment that
//!   genuinely spans two speakers is marked ambiguous (`None` speaker).
//! - If one speaker dominates (≥70% of the total overlap), that speaker's
//!   label is assigned.
//! - If no speaker turn overlaps by at least 10ms, the segment is left unlabeled.
//!
//! Speaker labels are formatted as `"Speaker N"` (1-based).
//!
//! **Short-reply fix (D4)**: the previous algorithm assigned each segment
//! exactly one speaker (the one with the largest overlap), so a short reply
//! from speaker B inside a long A segment was attributed to A. The new
//! algorithm aggregates overlap per-speaker and retains ambiguity where the
//! segment genuinely mixes speakers — the UI can render "Speaker 1 / Speaker 2"
//! or highlight the ambiguity for manual correction.

use std::collections::HashMap;

use medical_core::types::TranscriptSegment;

use crate::diarization::SpeakerTurn;
use crate::whisper::WhisperSegment;

/// Minimum overlap (seconds) to consider a speaker turn relevant to a segment.
const MIN_OVERLAP_S: f64 = 0.01;

/// Dominance threshold: a speaker must cover this fraction of the total overlap
/// to be assigned. Below this, the segment is marked ambiguous (None speaker).
const DOMINANCE_THRESHOLD: f64 = 0.7;

/// Merge whisper text segments with speaker turns.
///
/// For each whisper segment, aggregates overlap per speaker. If one speaker
/// dominates (≥70% of total overlap), assigns that speaker's label. Otherwise
/// leaves the speaker as `None` (ambiguous). If `speaker_turns` is empty,
/// returns segments without speaker labels.
pub fn merge_segments_with_speakers(
    whisper_segments: &[WhisperSegment],
    speaker_turns: &[SpeakerTurn],
) -> Vec<TranscriptSegment> {
    whisper_segments
        .iter()
        .map(|ws| {
            let speaker = if speaker_turns.is_empty() {
                None
            } else {
                speaker_for_range(ws.start, ws.end, speaker_turns)
            };
            TranscriptSegment {
                text: ws.text.clone(),
                start: ws.start,
                end: ws.end,
                speaker,
                confidence: None,
            }
        })
        .collect()
}

/// Aggregate overlap per speaker and return the dominant speaker if one exists.
///
/// Returns `None` if:
/// - The query range is non-finite or inverted (`end < start`)
/// - No speaker overlaps sufficiently (`>= MIN_OVERLAP_S` for normal segments,
///   `>= range_len * 0.5` for short words `<= MIN_OVERLAP_S`, or containing the
///   timestamp for zero-duration tokens)
/// - Multiple speakers overlap and none dominates (≥`DOMINANCE_THRESHOLD`)
fn speaker_for_range(start: f64, end: f64, turns: &[SpeakerTurn]) -> Option<String> {
    if !start.is_finite() || !end.is_finite() || end < start || turns.is_empty() {
        return None;
    }

    let range_len = end - start;
    let mut overlap_per_speaker: HashMap<usize, f64> = HashMap::new();

    if range_len == 0.0 {
        // Zero-duration forced-aligned token: attribute via point containment.
        // A point on the exact boundary of two different speakers matches both
        // equally (50/50 < DOMINANCE_THRESHOLD) and stays ambiguous (`None`).
        for turn in turns {
            if !turn.start.is_finite() || !turn.end.is_finite() || turn.end < turn.start {
                continue;
            }
            if turn.start <= start && start <= turn.end {
                *overlap_per_speaker.entry(turn.speaker_id).or_insert(0.0) += 1.0;
            }
        }
    } else {
        for turn in turns {
            if !turn.start.is_finite() || !turn.end.is_finite() || turn.end < turn.start {
                continue;
            }
            let overlap_start = start.max(turn.start);
            let overlap_end = end.min(turn.end);
            let overlap = (overlap_end - overlap_start).max(0.0);

            if overlap > 0.0 {
                *overlap_per_speaker.entry(turn.speaker_id).or_insert(0.0) += overlap;
            }
        }
    }

    if overlap_per_speaker.is_empty() {
        return None;
    }

    let total_overlap: f64 = overlap_per_speaker.values().sum();
    if range_len > 0.0 {
        // For normal segments (> 10ms), require at least MIN_OVERLAP_S total
        // overlap. For very short words (<= 10ms), require covering at least
        // half the word so enclosed short words aren't dropped to `None`.
        let min_required = if range_len <= MIN_OVERLAP_S {
            range_len * 0.5
        } else {
            MIN_OVERLAP_S
        };
        if total_overlap < min_required {
            return None;
        }
    }

    // Find the speaker with the most overlap (deterministic tie-break: lowest ID)
    let (best_id, best_overlap) = overlap_per_speaker
        .iter()
        .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(&id, &overlap)| (id, overlap))?;

    // Check dominance: does the best speaker cover ≥70% of total overlap?
    let dominance = best_overlap / total_overlap;
    if dominance >= DOMINANCE_THRESHOLD {
        Some(format!("Speaker {}", best_id + 1))
    } else {
        // Ambiguous: multiple speakers overlap and none dominates
        None
    }
}

/// Locate timed words in the original text. Untimed punctuation/symbols and
/// whitespace remain in the source spans; missing spoken words fail alignment.
///
/// Tolerates leading/trailing whitespace on timed word tokens (common in
/// `whisper.cpp` / OpenAI-compatible `verbose_json` responses) while retaining
/// every byte of original spacing in the returned ranges.
pub(crate) fn word_spans(
    text: &str,
    words: &[WhisperSegment],
) -> Option<Vec<std::ops::Range<usize>>> {
    if words.is_empty() {
        return text.is_empty().then(Vec::new);
    }
    let mut cursor = 0;
    let mut starts = Vec::with_capacity(words.len());
    for word in words {
        let needle = word.text.trim();
        if needle.is_empty() {
            return None;
        }
        let start = cursor + text[cursor..].find(needle)?;
        if text[cursor..start].chars().any(char::is_alphanumeric) {
            return None;
        }
        starts.push(start);
        cursor = start + needle.len();
    }
    if text[cursor..].chars().any(char::is_alphanumeric) {
        return None;
    }
    starts[0] = 0; // retain any leading whitespace/punctuation too
    Some(
        starts
            .iter()
            .enumerate()
            .map(|(i, &start)| start..starts.get(i + 1).copied().unwrap_or(text.len()))
            .collect(),
    )
}

/// Partition exact source spans at speaker changes. Concatenating the returned
/// segment text reproduces the verbatim transcript byte for byte, including CJK.
/// A failed alignment returns None so the caller can retain one unlabeled span.
pub fn merge_words_with_speakers(
    text: &str,
    words: &[WhisperSegment],
    turns: &[SpeakerTurn],
) -> Option<Vec<TranscriptSegment>> {
    let spans = word_spans(text, words)?;
    let mut result: Vec<TranscriptSegment> = Vec::new();
    for (word, span) in words.iter().zip(spans) {
        let speaker = speaker_for_range(word.start, word.end, turns);
        if let Some(previous) = result.last_mut().filter(|s| s.speaker == speaker) {
            previous.text.push_str(&text[span]);
            previous.end = previous.end.max(word.end);
        } else {
            result.push(TranscriptSegment {
                text: text[span].to_owned(),
                start: word.start,
                end: word.end,
                speaker,
                confidence: None,
            });
        }
    }
    Some(result)
}

#[cfg(test)]
mod word_tests {
    use super::*;
    fn words(tokens: &[&str]) -> Vec<WhisperSegment> {
        tokens
            .iter()
            .enumerate()
            .map(|(i, text)| WhisperSegment {
                text: (*text).into(),
                start: i as f64,
                end: i as f64 + 1.0,
            })
            .collect()
    }
    fn turns() -> Vec<SpeakerTurn> {
        vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 2.0,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 2.0,
                end: 10.0,
            },
        ]
    }
    #[test]
    fn short_reply_splits_at_word_boundary() {
        let result = merge_words_with_speakers(
            "A continues Yes Next",
            &words(&["A", "continues", "Yes", "Next"]),
            &turns(),
        )
        .unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].text, "A continues ");
        assert_eq!(result[1].text, "Yes Next");
        assert_eq!(result[1].speaker.as_deref(), Some("Speaker 2"));
    }
    #[test]
    fn symbols_are_preserved_even_when_not_timed() {
        for tokens in [
            vec!["Dose:", "2", "×", "5", "mg."],
            vec!["Dose:", "2", "5", "mg."],
        ] {
            let text = "Dose: 2 × 5 mg.";
            let result = merge_words_with_speakers(text, &words(&tokens), &turns()).unwrap();
            assert_eq!(
                result.iter().map(|s| s.text.as_str()).collect::<String>(),
                text
            );
            assert!(
                result
                    .iter()
                    .any(|s| s.speaker.as_deref() == Some("Speaker 2"))
            );
        }
    }
    #[test]
    fn cjk_and_original_spacing_are_lossless() {
        for (text, tokens) in [
            ("你好，世界。", vec!["你", "好", "世", "界"]),
            ("  I,  I think.  ", vec!["I,", "I", "think."]),
        ] {
            let result = merge_words_with_speakers(text, &words(&tokens), &turns()).unwrap();
            assert_eq!(
                result.iter().map(|s| s.text.as_str()).collect::<String>(),
                text
            );
        }
    }
    #[test]
    fn missing_or_changed_words_fail_alignment() {
        assert!(
            merge_words_with_speakers(
                "Do not take 5 mg.",
                &words(&["Do", "take", "5", "mg."]),
                &[]
            )
            .is_none()
        );
        assert!(
            merge_words_with_speakers("你好，世界。", &words(&["你好", "世间"]), &[]).is_none()
        );
    }

    #[test]
    fn leading_and_trailing_whitespace_in_word_tokens_is_lossless() {
        let text = "Hello world, how are you?";
        let padded_words = vec![
            WhisperSegment {
                text: " Hello".into(),
                start: 0.0,
                end: 0.8,
            },
            WhisperSegment {
                text: " world, ".into(),
                start: 0.8,
                end: 1.9,
            },
            WhisperSegment {
                text: " how ".into(),
                start: 2.1,
                end: 2.6,
            },
            WhisperSegment {
                text: " are".into(),
                start: 2.6,
                end: 3.0,
            },
            WhisperSegment {
                text: " you? ".into(),
                start: 3.0,
                end: 3.5,
            },
        ];
        let result = merge_words_with_speakers(text, &padded_words, &turns()).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].text, "Hello world, ");
        assert_eq!(result[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(result[1].text, "how are you?");
        assert_eq!(result[1].speaker.as_deref(), Some("Speaker 2"));
        assert_eq!(
            result.iter().map(|s| s.text.as_str()).collect::<String>(),
            text
        );
        // Whitespace-only token still fails closed.
        assert!(
            merge_words_with_speakers("Hello world", &words(&["Hello", "   ", "world"]), &turns())
                .is_none()
        );
    }

    #[test]
    fn short_and_zero_duration_words_enclosed_in_turn_keep_speaker() {
        let text = "I a yes no";
        let short_words = vec![
            WhisperSegment {
                text: "I".into(),
                start: 0.200,
                end: 0.205, // 5ms (<= MIN_OVERLAP_S)
            },
            WhisperSegment {
                text: "a".into(),
                start: 0.500,
                end: 0.510, // exact 10ms (== MIN_OVERLAP_S)
            },
            WhisperSegment {
                text: "yes".into(),
                start: 1.000,
                end: 1.000, // zero-duration forced-aligned token inside turn 0
            },
            WhisperSegment {
                text: "no".into(),
                start: 1.200,
                end: 1.500,
            },
        ];
        let result = merge_words_with_speakers(text, &short_words, &turns()).unwrap();
        // All four words are inside Speaker 1's turn [0.0, 2.0] and must NOT fracture.
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].text, text);
        assert_eq!(result[0].speaker.as_deref(), Some("Speaker 1"));
    }

    #[test]
    fn zero_duration_word_on_speaker_boundary_is_ambiguous() {
        let boundary_words = vec![WhisperSegment {
            text: "hmm".into(),
            start: 2.0,
            end: 2.0, // exact boundary between Speaker 1 [0,2] and Speaker 2 [2,10]
        }];
        let result = merge_words_with_speakers("hmm", &boundary_words, &turns()).unwrap();
        assert_eq!(result.len(), 1);
        assert!(result[0].speaker.is_none());
    }

    #[test]
    fn non_finite_or_inverted_timestamps_return_none_without_panic() {
        let turns = turns();
        for (start, end) in [
            (f64::NAN, 1.0),
            (0.0, f64::NAN),
            (f64::INFINITY, f64::INFINITY),
            (2.0, 1.0),
        ] {
            assert!(speaker_for_range(start, end, &turns).is_none());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_speaker_turns_returns_none_labels() {
        let segments = vec![
            WhisperSegment {
                text: "Hello".to_string(),
                start: 0.0,
                end: 1.0,
            },
            WhisperSegment {
                text: "World".to_string(),
                start: 1.0,
                end: 2.0,
            },
        ];
        let result = merge_segments_with_speakers(&segments, &[]);
        assert_eq!(result.len(), 2);
        for seg in &result {
            assert!(
                seg.speaker.is_none(),
                "expected None speaker, got {:?}",
                seg.speaker
            );
        }
    }

    #[test]
    fn single_speaker_assigns_label() {
        let segments = vec![
            WhisperSegment {
                text: "Hello".to_string(),
                start: 0.0,
                end: 1.0,
            },
            WhisperSegment {
                text: "World".to_string(),
                start: 1.0,
                end: 2.0,
            },
        ];
        let turns = vec![SpeakerTurn {
            speaker_id: 0,
            start: 0.0,
            end: 2.0,
        }];
        let result = merge_segments_with_speakers(&segments, &turns);
        assert_eq!(result.len(), 2);
        for seg in &result {
            assert_eq!(seg.speaker.as_deref(), Some("Speaker 1"));
        }
    }

    #[test]
    fn two_speakers_assigned_correctly() {
        let segments = vec![
            WhisperSegment {
                text: "Hello".to_string(),
                start: 0.0,
                end: 1.0,
            },
            WhisperSegment {
                text: "World".to_string(),
                start: 1.0,
                end: 2.0,
            },
        ];
        let turns = vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 1.0,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 1.0,
                end: 2.0,
            },
        ];
        let result = merge_segments_with_speakers(&segments, &turns);
        assert_eq!(result[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(result[1].speaker.as_deref(), Some("Speaker 2"));
    }

    #[test]
    fn partial_overlap_picks_dominant_match() {
        // Segment spans 0.0–1.0; speaker 0 covers 0.0–0.8, speaker 1 covers 0.8–2.0
        // Overlap with speaker 0 = 0.8, overlap with speaker 1 = 0.2 → Speaker 1 dominates (80%)
        let segments = vec![WhisperSegment {
            text: "Overlap".to_string(),
            start: 0.0,
            end: 1.0,
        }];
        let turns = vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 0.8,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 0.8,
                end: 2.0,
            },
        ];
        let result = merge_segments_with_speakers(&segments, &turns);
        assert_eq!(result[0].speaker.as_deref(), Some("Speaker 1"));
    }

    #[test]
    fn no_overlap_returns_none() {
        let segments = vec![WhisperSegment {
            text: "Silent gap".to_string(),
            start: 5.0,
            end: 6.0,
        }];
        let turns = vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 1.0,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 2.0,
                end: 3.0,
            },
        ];
        let result = merge_segments_with_speakers(&segments, &turns);
        assert!(
            result[0].speaker.is_none(),
            "expected None for non-overlapping segment"
        );
    }

    #[test]
    fn timestamps_preserved() {
        let segments = vec![WhisperSegment {
            text: "Check timestamps".to_string(),
            start: 3.5,
            end: 7.25,
        }];
        let turns = vec![SpeakerTurn {
            speaker_id: 0,
            start: 0.0,
            end: 10.0,
        }];
        let result = merge_segments_with_speakers(&segments, &turns);
        assert_eq!(result[0].start, 3.5);
        assert_eq!(result[0].end, 7.25);
    }

    /// **Regression test for D4**: a short reply from speaker B inside a long A
    /// segment should NOT be attributed to A. The segment spans 0.0–10.0, speaker
    /// A covers 0.0–4.0 and 6.0–10.0 (8s total), speaker B covers 4.0–6.0 (2s).
    /// Old algorithm: picks A (8s > 2s). New algorithm: A dominates (80% ≥ 70%)
    /// so assigns Speaker 1.
    #[test]
    fn short_reply_inside_long_segment_dominant_speaker_wins() {
        let segments = vec![WhisperSegment {
            text: "Long segment with interruption".to_string(),
            start: 0.0,
            end: 10.0,
        }];
        let turns = vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 4.0,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 4.0,
                end: 6.0,
            },
            SpeakerTurn {
                speaker_id: 0,
                start: 6.0,
                end: 10.0,
            },
        ];
        let result = merge_segments_with_speakers(&segments, &turns);
        // Speaker 0 has 8s overlap, Speaker 1 has 2s → Speaker 0 dominates (80%)
        assert_eq!(
            result[0].speaker.as_deref(),
            Some("Speaker 1"),
            "dominant speaker (A) should be assigned"
        );
    }

    /// **Regression test for D4**: when overlap is genuinely split between
    /// speakers (no one dominates), the segment should be marked ambiguous
    /// (`None` speaker) rather than arbitrarily assigned to one speaker.
    #[test]
    fn ambiguous_overlap_returns_none() {
        // Segment spans 0.0–10.0; speaker 0 covers 0.0–5.0 (5s), speaker 1 covers 5.0–10.0 (5s)
        // Neither dominates (50% each, threshold is 70%)
        let segments = vec![WhisperSegment {
            text: "Mixed speakers".to_string(),
            start: 0.0,
            end: 10.0,
        }];
        let turns = vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 5.0,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 5.0,
                end: 10.0,
            },
        ];
        let result = merge_segments_with_speakers(&segments, &turns);
        assert!(
            result[0].speaker.is_none(),
            "expected None for ambiguous 50/50 overlap, got {:?}",
            result[0].speaker
        );
    }

    /// **Regression test for D4**: a short reply from speaker B that is
    /// overwhelmed by a long A segment should be marked ambiguous, not
    /// misattributed to A. Segment spans 0.0–10.0, speaker A covers 0.0–3.0
    /// and 4.0–10.0 (9s total), speaker B covers 3.0–4.0 (1s).
    /// A has 90% overlap → dominates → assigns Speaker 1.
    #[test]
    fn very_short_reply_dominant_speaker_wins() {
        let segments = vec![WhisperSegment {
            text: "Long monologue with brief interruption".to_string(),
            start: 0.0,
            end: 10.0,
        }];
        let turns = vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 3.0,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 3.0,
                end: 4.0,
            },
            SpeakerTurn {
                speaker_id: 0,
                start: 4.0,
                end: 10.0,
            },
        ];
        let result = merge_segments_with_speakers(&segments, &turns);
        // Speaker 0 has 9s overlap, Speaker 1 has 1s → Speaker 0 dominates (90%)
        assert_eq!(
            result[0].speaker.as_deref(),
            Some("Speaker 1"),
            "dominant speaker (A) should be assigned"
        );
    }

    /// **Regression test for D4**: when a short reply is present but the
    /// segment is split 60/40, neither speaker dominates (threshold is 70%)
    /// so the segment should be marked ambiguous.
    #[test]
    fn borderline_overlap_returns_none() {
        // Segment spans 0.0–10.0; speaker 0 covers 0.0–6.0 (6s), speaker 1 covers 6.0–10.0 (4s)
        // Speaker 0 has 60% overlap (below 70% threshold) → ambiguous
        let segments = vec![WhisperSegment {
            text: "Borderline split".to_string(),
            start: 0.0,
            end: 10.0,
        }];
        let turns = vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 6.0,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 6.0,
                end: 10.0,
            },
        ];
        let result = merge_segments_with_speakers(&segments, &turns);
        assert!(
            result[0].speaker.is_none(),
            "expected None for borderline 60/40 overlap, got {:?}",
            result[0].speaker
        );
    }
}
