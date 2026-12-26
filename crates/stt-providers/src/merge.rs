//! Merge ASR text segments/words with speaker diarization turns by timestamp overlap.
//!
//! # Core Algorithm
//!
//! - **Fast `O(W + T)` two-pointer sweep**: valid speaker turns are sorted once and
//!   swept with a sliding active set (zero per-word `HashMap` allocations). Unsorted
//!   query ranges automatically fall back to an index-sorted sweep with identical results.
//! - **Per-speaker overlap aggregation & dominance**: overlap is summed per speaker;
//!   a speaker must cover at least `dominance_threshold` (default `70%`) of total overlap
//!   to be assigned, otherwise the range is marked ambiguous (`None`).
//! - **Exclusive-turns fallback**: when overlapping `turns` yield an ambiguous overlap
//!   (`< dominance_threshold`), optional `exclusive_turns` (single foreground speaker per
//!   frame, e.g. from `pyannote/community-1`) are consulted before emitting `None`.
//! - **Nearest-turn collar (`±0.25 s`, configurable)**: when a word or short utterance has
//!   no direct overlap due to ASR/diarizer timestamp jitter, it is assigned to the nearest
//!   turn within `nearest_turn_collar_s` unless two distinct speakers are equidistant.
//! - **Graceful word alignment (`word_spans_graceful`)**: aligns all matchable timed words
//!   without failing an entire long recording on a single mismatched token, interpolating
//!   unmatched gap spans losslessly and reporting alignment coverage statistics.
//! - **Punctuation-aware Viterbi smoothing**: absorbs 1–2 word mid-sentence speaker
//!   flickers into the surrounding speaker while preserving genuine short replies
//!   (`"No."`, `"Yes, yesterday."`, `"Mm-hmm."`) at sentence or pause boundaries.
//!
//! Speaker labels are formatted as `"Speaker N"` (1-based).

use std::ops::Range;

use medical_core::types::TranscriptSegment;

use crate::diarization::SpeakerTurn;
use crate::whisper::WhisperSegment;

/// Minimum overlap (seconds) to consider a speaker turn relevant to a segment.
const MIN_OVERLAP_S: f64 = 0.01;

/// Dominance threshold: a speaker must cover this fraction of the total overlap
/// to be assigned. Below this, the segment is marked ambiguous (None speaker).
const DOMINANCE_THRESHOLD: f64 = 0.7;

/// Default temporal collar (seconds) for attributing words/segments with zero
/// direct overlap to the nearest speaker turn.
pub const DEFAULT_NEAREST_TURN_COLLAR_S: f64 = 0.25;

/// Default minimum word-alignment coverage ratio (`matched_words / total_words`)
/// considered usable before callers flag `word_alignment_incomplete`.
pub const DEFAULT_MIN_ALIGNMENT_COVERAGE: f64 = 0.5;

/// Tie tolerance (seconds) for equidistant nearest-turn collar checks.
const TIE_EPSILON_S: f64 = 1e-6;

/// Viterbi emission penalty for overriding an acoustically observed speaker.
const VITERBI_EMIT_MISMATCH: f64 = 1.0;

/// Viterbi emission penalty for assigning a speaker to an acoustically `None` word.
const VITERBI_EMIT_NONE_FILL: f64 = 0.8;

/// Viterbi transition cost for switching speakers mid-sentence.
///
/// Chosen so `1.0 < T_MID < 1.5`:
/// - 1-word mid-sentence flicker: `2 * 1.35 = 2.70 > 1.0` (absorbed)
/// - 2-word mid-sentence flicker: `2 * 1.35 = 2.70 > 2.0` (absorbed)
/// - 3-word mid-sentence turn: `2 * 1.35 = 2.70 < 3.0` (preserved)
/// - 1-word boundary bleed next to sentence end: `1.0 + 0.25 = 1.25 < 1.35` (snaps cleanly)
const VITERBI_TRANS_MID_SENTENCE: f64 = 1.35;

/// Viterbi transition cost for switching speakers at a sentence or pause boundary.
///
/// Chosen so `2 * T_SENT = 0.50 < 1.0`, preserving genuine 1-word Q&A replies
/// (`"Any chest pain?"` -> `"No."` -> `"Any fever?"`).
const VITERBI_TRANS_SENTENCE_BOUNDARY: f64 = 0.25;

/// Acoustic silence gap (seconds) treated as a turn-taking boundary by Viterbi
/// smoothing even when ASR omits terminal punctuation.
const VITERBI_PAUSE_BOUNDARY_S: f64 = 0.5;

/// Maximum upcoming ASR words skipped while resynchronizing [`word_spans_graceful`].
const MAX_WORD_SKIP: usize = 6;

/// Local text lookahead window (characters) for resynchronizing [`word_spans_graceful`].
const LOCAL_LOOKAHEAD_CHARS: usize = 200;

/// Extended lookahead window (characters) used only with 2-word confirmation when
/// a long stretch of text was omitted from ASR word timestamps.
const EXTENDED_LOOKAHEAD_CHARS: usize = 1000;

/// Options controlling upgraded v2 transcript-to-speaker merging.
#[derive(Debug, Clone)]
pub struct MergeOptions<'a> {
    /// Optional exclusive-mode speaker turns (single foreground speaker per frame,
    /// e.g. from `pyannote/community-1`). Consulted when primary `turns` yield an
    /// ambiguous overlap (`< dominance_threshold`) before emitting `None`.
    pub exclusive_turns: Option<&'a [SpeakerTurn]>,
    /// Maximum temporal distance (seconds) for nearest-turn collar fallback when a
    /// word or segment has no direct overlap due to ASR/diarizer timestamp jitter.
    /// Defaults to [`DEFAULT_NEAREST_TURN_COLLAR_S`] (`0.25` s). Set to `0.0` to disable.
    pub nearest_turn_collar_s: f64,
    /// Minimum fraction of total overlap required for one speaker to dominate a range.
    /// Defaults to `0.7`.
    pub dominance_threshold: f64,
    /// Apply punctuation/sentence-boundary-aware Viterbi smoothing to word-level
    /// speaker sequences. Defaults to `true`.
    pub enable_viterbi_smoothing: bool,
    /// Minimum alignment coverage (`matched_words / total_words`) for
    /// [`WordMergeResult::alignment_acceptable`] to be `true`.
    /// Defaults to [`DEFAULT_MIN_ALIGNMENT_COVERAGE`] (`0.5`).
    pub min_alignment_coverage: f64,
}

impl Default for MergeOptions<'_> {
    fn default() -> Self {
        Self {
            exclusive_turns: None,
            nearest_turn_collar_s: DEFAULT_NEAREST_TURN_COLLAR_S,
            dominance_threshold: DOMINANCE_THRESHOLD,
            enable_viterbi_smoothing: true,
            min_alignment_coverage: DEFAULT_MIN_ALIGNMENT_COVERAGE,
        }
    }
}

/// Coverage statistics reported by [`word_spans_graceful`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WordAlignmentStats {
    /// Number of timed words successfully anchored in the source text.
    pub matched_words: usize,
    /// Total number of timed words supplied by the ASR provider.
    pub total_words: usize,
    /// Number of unmatched text gap spans interpolated/attached.
    pub gap_spans: usize,
    /// Number of alphanumeric characters inside directly anchored spans.
    pub matched_alnum: usize,
    /// Total number of alphanumeric characters in the source transcript text.
    pub total_alnum: usize,
}

impl WordAlignmentStats {
    /// Fraction of supplied timed words matched in `[0.0, 1.0]`.
    ///
    /// Returns `1.0` when both text and words are empty (`total_words == 0 && gap_spans == 0`),
    /// and `0.0` when text is non-empty but no words were supplied.
    pub fn coverage(&self) -> f64 {
        if self.total_words == 0 {
            if self.gap_spans == 0 { 1.0 } else { 0.0 }
        } else {
            self.matched_words as f64 / self.total_words as f64
        }
    }

    /// Fraction of source transcript alphanumeric characters covered by directly
    /// anchored words in `[0.0, 1.0]`.
    ///
    /// Returns `1.0` when `total_alnum == 0` (empty or punctuation-only text).
    pub fn text_coverage(&self) -> f64 {
        if self.total_alnum == 0 {
            1.0
        } else {
            self.matched_alnum as f64 / self.total_alnum as f64
        }
    }

    /// Returns `true` when BOTH word [`coverage`](Self::coverage) AND
    /// alphanumeric [`text_coverage`](Self::text_coverage) meet or exceed
    /// `min_coverage`.
    pub fn meets_threshold(&self, min_coverage: f64) -> bool {
        self.coverage() >= min_coverage && self.text_coverage() >= min_coverage
    }
}

/// One contiguous byte span in the source transcript paired with timing bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct AlignedWordSpan {
    /// Exact byte range into `text`. Adjacent spans partition `0..text.len()` losslessly.
    pub range: Range<usize>,
    /// Start timestamp in seconds (direct from matched word, or interpolated for gap).
    pub start: f64,
    /// End timestamp in seconds (direct from matched word, or interpolated for gap).
    pub end: f64,
    /// `true` if directly anchored to an ASR word; `false` if interpolated from a gap.
    pub matched: bool,
}

/// Output of [`word_spans_graceful`].
#[derive(Debug, Clone, PartialEq)]
pub struct GracefulAlignment {
    /// Lossless contiguous partition of `0..text.len()`.
    pub spans: Vec<AlignedWordSpan>,
    /// Word alignment coverage statistics.
    pub stats: WordAlignmentStats,
}

/// Output of [`merge_words_with_speakers_v2`].
#[derive(Debug, Clone)]
pub struct WordMergeResult {
    /// Lossless transcript segments whose concatenated `text` equals the input
    /// `text` byte-for-byte.
    pub segments: Vec<TranscriptSegment>,
    /// Alignment coverage statistics from [`word_spans_graceful`].
    pub alignment: WordAlignmentStats,
    /// `true` when `alignment.meets_threshold(options.min_alignment_coverage)`.
    pub alignment_acceptable: bool,
}

#[derive(Debug, Clone, Copy)]
struct ValidTurn {
    speaker_id: usize,
    start: f64,
    end: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlapOutcome {
    Dominant(usize),
    Ambiguous,
    NoOverlap,
}

/// Sliding-window `O(W + T)` turn sweeper over sorted valid [`SpeakerTurn`]s.
///
/// Reuses small scratch buffers across queries to avoid per-word `HashMap` allocations.
struct TurnSweeper {
    turns: Vec<ValidTurn>,
    next_idx: usize,
    active: Vec<ValidTurn>,
    collar_s: f64,
    overlap_scratch: Vec<(usize, f64)>,
    dist_scratch: Vec<(usize, f64)>,
}

impl TurnSweeper {
    fn new(raw_turns: &[SpeakerTurn], collar_s: f64) -> Self {
        let mut turns: Vec<ValidTurn> = raw_turns
            .iter()
            .filter(|t| t.start.is_finite() && t.end.is_finite() && t.end >= t.start)
            .map(|t| ValidTurn {
                speaker_id: t.speaker_id,
                start: t.start,
                end: t.end,
            })
            .collect();

        let already_sorted = turns.windows(2).all(|w| {
            w[0].start
                .total_cmp(&w[1].start)
                .then_with(|| w[0].end.total_cmp(&w[1].end))
                .then_with(|| w[0].speaker_id.cmp(&w[1].speaker_id))
                .is_le()
        });
        if !already_sorted {
            turns.sort_by(|a, b| {
                a.start
                    .total_cmp(&b.start)
                    .then_with(|| a.end.total_cmp(&b.end))
                    .then_with(|| a.speaker_id.cmp(&b.speaker_id))
            });
        }

        let effective_collar = if collar_s.is_finite() && collar_s > 0.0 {
            collar_s
        } else {
            0.0
        };

        Self {
            turns,
            next_idx: 0,
            active: Vec::with_capacity(8),
            collar_s: effective_collar,
            overlap_scratch: Vec::with_capacity(8),
            dist_scratch: Vec::with_capacity(8),
        }
    }

    fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }

    /// Advance the sliding active set for a query `[start, end]` (monotonic in `start`).
    fn advance_to(&mut self, start: f64, end: f64) {
        let pad = if self.collar_s > 0.0 {
            self.collar_s + TIE_EPSILON_S
        } else {
            0.0
        };
        let window_start = start - pad;
        let window_end = end + pad;

        while self.next_idx < self.turns.len() && self.turns[self.next_idx].start <= window_end {
            let turn = self.turns[self.next_idx];
            if turn.end >= window_start {
                self.active.push(turn);
            }
            self.next_idx += 1;
        }
        self.active.retain(|t| t.end >= window_start);
    }

    fn classify_overlap(
        &mut self,
        start: f64,
        end: f64,
        dominance_threshold: f64,
    ) -> OverlapOutcome {
        self.overlap_scratch.clear();
        let range_len = end - start;

        if range_len == 0.0 {
            // Zero-duration forced-aligned token: attribute via point containment.
            // A point on the exact boundary of two different speakers matches both
            // equally (50/50 < dominance_threshold) and stays ambiguous (`None`).
            for turn in &self.active {
                if turn.start <= start && start <= turn.end {
                    add_speaker_score(&mut self.overlap_scratch, turn.speaker_id, 1.0);
                }
            }
        } else {
            for turn in &self.active {
                if turn.start >= end || turn.end <= start {
                    continue;
                }
                let overlap = (end.min(turn.end) - start.max(turn.start)).max(0.0);
                if overlap > 0.0 {
                    add_speaker_score(&mut self.overlap_scratch, turn.speaker_id, overlap);
                }
            }
        }

        if self.overlap_scratch.is_empty() {
            return OverlapOutcome::NoOverlap;
        }

        let total_overlap: f64 = self.overlap_scratch.iter().map(|(_, v)| *v).sum();
        if range_len > 0.0 {
            // Smooth continuous floor: require at least half the word up to
            // `MIN_OVERLAP_S` (10 ms), eliminating the discontinuity at 10 ms.
            let min_required = (range_len * 0.5).min(MIN_OVERLAP_S);
            if total_overlap < min_required {
                return OverlapOutcome::NoOverlap;
            }
        }

        // Deterministic tie-break: highest overlap, then lowest speaker_id.
        let (best_id, best_overlap) = self
            .overlap_scratch
            .iter()
            .copied()
            .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .expect("non-empty overlap_scratch");

        let dominance = best_overlap / total_overlap;
        if dominance >= dominance_threshold {
            OverlapOutcome::Dominant(best_id)
        } else {
            OverlapOutcome::Ambiguous
        }
    }

    /// Assign to the nearest turn within `collar_s`, returning `None` on equidistant
    /// ties between two distinct speakers.
    fn nearest_within_collar(&mut self, start: f64, end: f64) -> Option<usize> {
        if self.collar_s <= 0.0 {
            return None;
        }
        self.dist_scratch.clear();

        for turn in &self.active {
            let dist = if turn.end < start {
                start - turn.end
            } else if turn.start > end {
                turn.start - end
            } else {
                0.0
            };
            if dist <= self.collar_s + TIE_EPSILON_S {
                update_min_speaker_dist(&mut self.dist_scratch, turn.speaker_id, dist);
            }
        }

        if self.dist_scratch.is_empty() {
            return None;
        }

        let (best_id, best_dist) = self
            .dist_scratch
            .iter()
            .copied()
            .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)))?;

        let tied = self
            .dist_scratch
            .iter()
            .any(|&(id, dist)| id != best_id && dist <= best_dist + TIE_EPSILON_S);
        if tied { None } else { Some(best_id) }
    }
}

#[inline]
fn add_speaker_score(scratch: &mut Vec<(usize, f64)>, speaker_id: usize, delta: f64) {
    if let Some((_, score)) = scratch.iter_mut().find(|(id, _)| *id == speaker_id) {
        *score += delta;
    } else {
        scratch.push((speaker_id, delta));
    }
}

#[inline]
fn update_min_speaker_dist(scratch: &mut Vec<(usize, f64)>, speaker_id: usize, dist: f64) {
    if let Some((_, best)) = scratch.iter_mut().find(|(id, _)| *id == speaker_id) {
        if dist < *best {
            *best = dist;
        }
    } else {
        scratch.push((speaker_id, dist));
    }
}

#[inline]
fn format_speaker_label(speaker_id: usize) -> String {
    format!("Speaker {}", speaker_id + 1)
}

/// Assign speaker IDs to a slice of `(start, end)` query ranges using an `O(W + T)`
/// two-pointer sweep (or `O(W log W + T log T)` if query ranges are unsorted).
fn assign_speakers_for_ranges(
    ranges: &[(f64, f64)],
    turns: &[SpeakerTurn],
    options: &MergeOptions<'_>,
) -> Vec<Option<usize>> {
    let mut results = vec![None; ranges.len()];
    let mut primary = TurnSweeper::new(turns, options.nearest_turn_collar_s);
    let mut exclusive = options
        .exclusive_turns
        .map(|et| TurnSweeper::new(et, options.nearest_turn_collar_s));

    let has_exclusive = exclusive.as_ref().is_some_and(|e| !e.is_empty());
    if (primary.is_empty() && !has_exclusive) || ranges.is_empty() {
        return results;
    }

    let dominance = if options.dominance_threshold.is_finite() {
        options.dominance_threshold.clamp(0.5, 1.0)
    } else {
        DOMINANCE_THRESHOLD
    };

    // Check whether all valid query ranges are already monotonic by `start`.
    let mut monotonic = true;
    let mut prev_start = f64::NEG_INFINITY;
    for &(start, end) in ranges {
        if start.is_finite() && end.is_finite() && end >= start {
            if start < prev_start {
                monotonic = false;
                break;
            }
            prev_start = start;
        }
    }

    let mut resolve_one = |idx: usize, start: f64, end: f64| {
        if !start.is_finite() || !end.is_finite() || end < start {
            return;
        }
        primary.advance_to(start, end);
        if let Some(excl) = exclusive.as_mut() {
            excl.advance_to(start, end);
        }

        let assigned = match primary.classify_overlap(start, end, dominance) {
            OverlapOutcome::Dominant(id) => Some(id),
            OverlapOutcome::Ambiguous => {
                // Standard overlapping turns were ambiguous (< dominance); fall back
                // to exclusive foreground turns if provided before emitting `None`.
                exclusive.as_mut().and_then(|excl| {
                    match excl.classify_overlap(start, end, dominance) {
                        OverlapOutcome::Dominant(id) => Some(id),
                        OverlapOutcome::Ambiguous | OverlapOutcome::NoOverlap => None,
                    }
                })
            }
            OverlapOutcome::NoOverlap => {
                // If primary turns had no direct overlap, check exclusive direct overlap
                // first (e.g. when only exclusive turns are supplied), then nearest collar.
                let excl_direct = exclusive.as_mut().and_then(|excl| {
                    match excl.classify_overlap(start, end, dominance) {
                        OverlapOutcome::Dominant(id) => Some(id),
                        OverlapOutcome::Ambiguous | OverlapOutcome::NoOverlap => None,
                    }
                });
                if excl_direct.is_some() {
                    excl_direct
                } else if !primary.is_empty() {
                    primary.nearest_within_collar(start, end)
                } else {
                    exclusive
                        .as_mut()
                        .and_then(|excl| excl.nearest_within_collar(start, end))
                }
            }
        };
        results[idx] = assigned;
    };

    if monotonic {
        for (idx, &(start, end)) in ranges.iter().enumerate() {
            resolve_one(idx, start, end);
        }
    } else {
        let mut order: Vec<usize> = ranges
            .iter()
            .enumerate()
            .filter_map(|(i, &(s, e))| (s.is_finite() && e.is_finite() && e >= s).then_some(i))
            .collect();
        order.sort_by(|&a, &b| {
            ranges[a]
                .0
                .total_cmp(&ranges[b].0)
                .then_with(|| ranges[a].1.total_cmp(&ranges[b].1))
                .then_with(|| a.cmp(&b))
        });
        for idx in order {
            let (start, end) = ranges[idx];
            resolve_one(idx, start, end);
        }
    }

    results
}

/// Merge whisper text segments with speaker turns using default clinical options
/// (`O(W + T)` sweep + `±0.25 s` nearest-turn collar).
///
/// For each whisper segment, aggregates overlap per speaker. If one speaker
/// dominates (≥70% of total overlap), assigns that speaker's label. If no turn
/// overlaps directly, falls back to the nearest speaker turn within `0.25 s`
/// (unless equidistant). Ambiguous multi-speaker overlaps remain `None`.
pub fn merge_segments_with_speakers(
    whisper_segments: &[WhisperSegment],
    speaker_turns: &[SpeakerTurn],
) -> Vec<TranscriptSegment> {
    merge_segments_with_speakers_v2(whisper_segments, speaker_turns, &MergeOptions::default())
}

/// Merge whisper text segments with speaker turns using configurable [`MergeOptions`]
/// (including optional `exclusive_turns` fallback and custom `nearest_turn_collar_s`).
pub fn merge_segments_with_speakers_v2(
    whisper_segments: &[WhisperSegment],
    speaker_turns: &[SpeakerTurn],
    options: &MergeOptions<'_>,
) -> Vec<TranscriptSegment> {
    let ranges: Vec<(f64, f64)> = whisper_segments
        .iter()
        .map(|ws| (ws.start, ws.end))
        .collect();
    let speaker_ids = assign_speakers_for_ranges(&ranges, speaker_turns, options);

    whisper_segments
        .iter()
        .zip(speaker_ids)
        .map(|(ws, speaker_id)| TranscriptSegment {
            text: ws.text.clone(),
            start: ws.start,
            end: ws.end,
            speaker: speaker_id.map(format_speaker_label),
            confidence: None,
        })
        .collect()
}

/// Single-range helper retained for unit tests and internal queries.
#[cfg(test)]
fn speaker_for_range(start: f64, end: f64, turns: &[SpeakerTurn]) -> Option<String> {
    let opts = MergeOptions {
        nearest_turn_collar_s: 0.0,
        ..MergeOptions::default()
    };
    assign_speakers_for_ranges(&[(start, end)], turns, &opts)[0].map(format_speaker_label)
}

/// Locate timed words in the original text (strict alignment).
///
/// Untimed punctuation/symbols and whitespace remain in the source spans; missing
/// or altered spoken words fail alignment and return `None`.
///
/// Tolerates leading/trailing whitespace on timed word tokens (common in
/// `whisper.cpp` / OpenAI-compatible `verbose_json` responses) while retaining
/// every byte of original spacing in the returned ranges.
pub(crate) fn word_spans(text: &str, words: &[WhisperSegment]) -> Option<Vec<Range<usize>>> {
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

/// Gracefully align timed words to verbatim `text` without failing on isolated
/// token mismatches.
///
/// Always returns a lossless contiguous partition of `0..text.len()` (concatenating
/// `&text[span.range]` reproduces `text` byte-for-byte) alongside [`WordAlignmentStats`]
/// so callers can check coverage (e.g. `stats.meets_threshold(0.5)`) instead of
/// dropping diarization for an entire recording over a single formatting mismatch.
pub fn word_spans_graceful(text: &str, words: &[WhisperSegment]) -> GracefulAlignment {
    if text.is_empty() {
        return GracefulAlignment {
            spans: Vec::new(),
            stats: WordAlignmentStats {
                matched_words: 0,
                total_words: words.len(),
                gap_spans: 0,
                matched_alnum: 0,
                total_alnum: 0,
            },
        };
    }

    let total_alnum = count_alnum_chars(text);

    if words.is_empty() {
        return GracefulAlignment {
            spans: vec![AlignedWordSpan {
                range: 0..text.len(),
                start: 0.0,
                end: 0.0,
                matched: false,
            }],
            stats: WordAlignmentStats {
                matched_words: 0,
                total_words: 0,
                gap_spans: 1,
                matched_alnum: 0,
                total_alnum,
            },
        };
    }

    #[derive(Debug, Clone, Copy)]
    struct Anchor {
        word_idx: usize,
        byte_start: usize,
        byte_end: usize,
    }

    let mut anchors: Vec<Anchor> = Vec::with_capacity(words.len());
    let mut cursor = 0usize;
    let mut w_idx = 0usize;

    while w_idx < words.len() && cursor < text.len() {
        let needle = words[w_idx].text.trim();
        if needle.is_empty() {
            w_idx += 1;
            continue;
        }

        // Fast path: immediate match at `cursor` with no alphanumeric characters skipped.
        let next_word = words.get(w_idx + 1).map(|w| w.text.trim());
        if let Some((abs_s, abs_e)) = try_immediate_match(text, cursor, needle, next_word) {
            anchors.push(Anchor {
                word_idx: w_idx,
                byte_start: abs_s,
                byte_end: abs_e,
            });
            cursor = abs_e;
            w_idx += 1;
            continue;
        }

        // Mismatch recovery: resync within a bounded local window first, then an
        // extended window with 2-word confirmation for larger omitted passages.
        if let Some((matched_w, abs_s, abs_e)) =
            find_resync_anchor(text, cursor, words, w_idx, LOCAL_LOOKAHEAD_CHARS, false).or_else(
                || find_resync_anchor(text, cursor, words, w_idx, EXTENDED_LOOKAHEAD_CHARS, true),
            )
        {
            anchors.push(Anchor {
                word_idx: matched_w,
                byte_start: abs_s,
                byte_end: abs_e,
            });
            cursor = abs_e;
            w_idx = matched_w + 1;
        } else {
            // Unmatched extra/corrupted ASR word — skip it and keep advancing.
            w_idx += 1;
        }
    }

    let matched_words = anchors.len();
    if anchors.is_empty() {
        let (start, end) = bounds_for_word_slice(words).unwrap_or((0.0, 0.0));
        return GracefulAlignment {
            spans: vec![AlignedWordSpan {
                range: 0..text.len(),
                start,
                end,
                matched: false,
            }],
            stats: WordAlignmentStats {
                matched_words: 0,
                total_words: words.len(),
                gap_spans: 1,
                matched_alnum: 0,
                total_alnum,
            },
        };
    }

    // Build contiguous lossless spans from the anchors and any inter-anchor alphanumeric gaps.
    let mut spans: Vec<AlignedWordSpan> = Vec::with_capacity(anchors.len() + 4);
    let mut gap_spans = 0usize;

    // 1. Handle leading text before anchors[0].
    let first_anchor = anchors[0];
    let first_word = &words[first_anchor.word_idx];
    let first_span_start = if has_alnum(&text[..first_anchor.byte_start]) {
        let (g_start, g_end) = bounds_for_word_slice(&words[..first_anchor.word_idx])
            .unwrap_or((first_word.start, first_word.start));
        spans.push(AlignedWordSpan {
            range: 0..first_anchor.byte_start,
            start: g_start,
            end: g_end,
            matched: false,
        });
        gap_spans += 1;
        first_anchor.byte_start
    } else {
        // Pure leading whitespace/punctuation attaches to the first anchor (matching `word_spans`).
        0
    };

    // 2. Emit each anchor and any alphanumeric gap before the next anchor.
    let mut current_start = first_span_start;
    for i in 0..anchors.len() {
        let anchor = anchors[i];
        let w = &words[anchor.word_idx];

        if let Some(next_anchor) = anchors.get(i + 1) {
            let between = &text[anchor.byte_end..next_anchor.byte_start];
            if let Some(first_alnum_rel) = first_alnum_byte_offset(between) {
                // Keep punctuation/whitespace immediately trailing `anchor` attached to it,
                // then emit an interpolated gap span covering the unmatched text up to `next_anchor`.
                let gap_start = anchor.byte_end + first_alnum_rel;
                spans.push(AlignedWordSpan {
                    range: current_start..gap_start,
                    start: w.start,
                    end: w.end,
                    matched: true,
                });

                let next_w = &words[next_anchor.word_idx];
                let (gap_t_start, gap_t_end) = interpolate_gap_bounds(
                    w,
                    next_w,
                    &words[anchor.word_idx + 1..next_anchor.word_idx],
                );
                spans.push(AlignedWordSpan {
                    range: gap_start..next_anchor.byte_start,
                    start: gap_t_start,
                    end: gap_t_end,
                    matched: false,
                });
                gap_spans += 1;
                current_start = next_anchor.byte_start;
            } else {
                // Pure whitespace/punctuation attaches to the trailing edge of `anchor`
                // (identical to strict `word_spans`).
                spans.push(AlignedWordSpan {
                    range: current_start..next_anchor.byte_start,
                    start: w.start,
                    end: w.end,
                    matched: true,
                });
                current_start = next_anchor.byte_start;
            }
        } else {
            // Final anchor: check trailing text after `anchor.byte_end`.
            let tail = &text[anchor.byte_end..];
            if let Some(first_alnum_rel) = first_alnum_byte_offset(tail) {
                let gap_start = anchor.byte_end + first_alnum_rel;
                spans.push(AlignedWordSpan {
                    range: current_start..gap_start,
                    start: w.start,
                    end: w.end,
                    matched: true,
                });
                let (g_start, g_end) =
                    bounds_for_word_slice(&words[anchor.word_idx + 1..]).unwrap_or((w.end, w.end));
                spans.push(AlignedWordSpan {
                    range: gap_start..text.len(),
                    start: g_start,
                    end: g_end,
                    matched: false,
                });
                gap_spans += 1;
            } else {
                spans.push(AlignedWordSpan {
                    range: current_start..text.len(),
                    start: w.start,
                    end: w.end,
                    matched: true,
                });
            }
        }
    }

    let matched_alnum: usize = spans
        .iter()
        .filter(|s| s.matched)
        .map(|s| count_alnum_chars(&text[s.range.clone()]))
        .sum();

    GracefulAlignment {
        spans,
        stats: WordAlignmentStats {
            matched_words,
            total_words: words.len(),
            gap_spans,
            matched_alnum,
            total_alnum,
        },
    }
}

fn count_alnum_chars(s: &str) -> usize {
    s.chars().filter(|c| c.is_alphanumeric()).count()
}

fn has_alnum(s: &str) -> bool {
    s.chars().any(char::is_alphanumeric)
}

fn first_alnum_byte_offset(s: &str) -> Option<usize> {
    s.char_indices()
        .find(|&(_, c)| c.is_alphanumeric())
        .map(|(i, _)| i)
}

fn count_alnum_tokens(s: &str) -> usize {
    let mut count = 0usize;
    let mut in_token = false;
    for c in s.chars() {
        if c.is_alphanumeric() {
            if !in_token {
                count += 1;
                in_token = true;
            }
        } else {
            in_token = false;
        }
    }
    count
}

fn slice_up_to_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

#[inline]
fn normalize_match_char(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{2032}' => '\'',
        '\u{201C}' | '\u{201D}' => '"',
        '\u{2013}' | '\u{2014}' => '-',
        other => other,
    }
}

/// Checks if `haystack` starts with `needle` under case-insensitive + smart-quote matching,
/// returning the exact byte length consumed in `haystack`.
fn starts_with_relaxed(haystack: &str, needle: &str) -> Option<usize> {
    if haystack.starts_with(needle) {
        return Some(needle.len());
    }
    let mut h_chars = haystack.char_indices();
    let mut consumed = 0usize;
    for nc in needle.chars() {
        let (idx, hc) = h_chars.next()?;
        let n_norm = normalize_match_char(nc);
        let h_norm = normalize_match_char(hc);
        if n_norm != h_norm && !n_norm.to_lowercase().eq(h_norm.to_lowercase()) {
            return None;
        }
        consumed = idx + hc.len_utf8();
    }
    Some(consumed)
}

/// Finds the first occurrence of `needle` inside `haystack` (exact first, then relaxed),
/// returning valid UTF-8 `(byte_start, byte_end)` offsets relative to `haystack`.
fn find_needle_relaxed(
    haystack: &str,
    needle: &str,
    full_text: &str,
    base_offset: usize,
    require_ascii_boundaries: bool,
) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    // Try fast exact scan first when boundaries aren't needed or match cleanly.
    let mut search_from = 0usize;
    while let Some(pos) = haystack[search_from..].find(needle) {
        let rel_s = search_from + pos;
        let rel_e = rel_s + needle.len();
        if !require_ascii_boundaries
            || ascii_word_boundaries_ok(full_text, base_offset + rel_s, base_offset + rel_e, needle)
        {
            return Some((rel_s, rel_e));
        }
        let step = haystack[rel_s..].chars().next().map_or(1, char::len_utf8);
        search_from = rel_s + step;
    }

    // Fallback: case-insensitive / smart-punctuation scan across char boundaries.
    for (rel_s, _) in haystack.char_indices() {
        if let Some(len) = starts_with_relaxed(&haystack[rel_s..], needle) {
            let rel_e = rel_s + len;
            if !require_ascii_boundaries
                || ascii_word_boundaries_ok(
                    full_text,
                    base_offset + rel_s,
                    base_offset + rel_e,
                    needle,
                )
            {
                return Some((rel_s, rel_e));
            }
        }
    }
    None
}

fn ascii_word_boundaries_ok(text: &str, abs_s: usize, abs_e: usize, needle: &str) -> bool {
    let starts_ascii_alnum = needle
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let ends_ascii_alnum = needle
        .chars()
        .last()
        .is_some_and(|c| c.is_ascii_alphanumeric());

    if starts_ascii_alnum
        && text[..abs_s]
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return false;
    }
    if ends_ascii_alnum
        && text[abs_e..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return false;
    }
    true
}

/// Attempts an immediate match of `needle` at `cursor` (skipping only non-alphanumeric
/// whitespace/punctuation). Protects against slicing inside an ASCII word unless the
/// very next ASR token continues that word (e.g. `"20"` + `"mg"` or `"don"` + `"'t"`).
fn try_immediate_match(
    text: &str,
    cursor: usize,
    needle: &str,
    next_word: Option<&str>,
) -> Option<(usize, usize)> {
    let rem = &text[cursor..];
    // Search within a tight window up to the first alphanumeric + needle width.
    let first_alnum = first_alnum_byte_offset(rem).unwrap_or(rem.len());
    let mut scan_end = (first_alnum + needle.len().saturating_mul(2) + 8).min(rem.len());
    while scan_end < rem.len() && !rem.is_char_boundary(scan_end) {
        scan_end += 1;
    }
    let window = &rem[..scan_end];
    let matched = find_needle_relaxed(window, needle, text, cursor, false)
        .map(|(s, e)| (s, e, needle))
        .or_else(|| {
            // Fallback when ASR word carries stray surrounding punctuation not in `text`
            // (e.g. word token `"Hello,"` against verbatim `"Hello world"`).
            let stripped = needle.trim_matches(|c: char| !c.is_alphanumeric());
            if stripped.is_empty() || stripped.len() == needle.len() {
                None
            } else {
                find_needle_relaxed(window, stripped, text, cursor, false)
                    .map(|(s, e)| (s, e, stripped))
            }
        });
    let (rel_s, rel_e, effective_needle) = matched?;
    if has_alnum(&rem[..rel_s]) {
        return None;
    }
    let abs_s = cursor + rel_s;
    let abs_e = cursor + rel_e;

    // Guard against matching a truncated prefix of an ASCII word (e.g. `"metform"`
    // inside `"metformin"`, or `"(metform)"` via the stripped fallback) unless the
    // next ASR token starts immediately at `abs_e`.
    if !ascii_word_boundaries_ok(text, abs_s, abs_e, effective_needle) {
        let next_continues = next_word
            .is_some_and(|nw| !nw.is_empty() && starts_with_relaxed(&text[abs_e..], nw).is_some());
        // Also allow if the char before `abs_s` was already matched immediately (continuation).
        let starts_clean = !effective_needle
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
            || !text[..abs_s]
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            || abs_s == cursor;
        if !(starts_clean && next_continues) {
            return None;
        }
    }

    Some((abs_s, abs_e))
}

/// Finds all non-overlapping occurrences of `needle` inside `haystack` (relaxed
/// case/smart-quote matching) honoring optional ASCII word boundaries.
fn find_all_needles_relaxed(
    haystack: &str,
    needle: &str,
    full_text: &str,
    base_offset: usize,
    require_ascii_boundaries: bool,
) -> Vec<(usize, usize)> {
    let mut matches = Vec::new();
    if needle.is_empty() {
        return matches;
    }
    let mut cursor = 0usize;
    while cursor < haystack.len() {
        let Some((rel_s, rel_e)) = find_needle_relaxed(
            &haystack[cursor..],
            needle,
            full_text,
            base_offset + cursor,
            require_ascii_boundaries,
        ) else {
            break;
        };
        let abs_rel_s = cursor + rel_s;
        let abs_rel_e = cursor + rel_e;
        matches.push((abs_rel_s, abs_rel_e));
        let step = haystack[abs_rel_s..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        cursor = abs_rel_s + step;
    }
    matches
}

/// Searches for the lowest-cost resynchronization anchor `(word_idx, abs_s, abs_e)`
/// within `MAX_WORD_SKIP` words and `lookahead_chars` of `text[cursor..]`.
///
/// Evaluates all occurrences of each candidate word (not just the first) and
/// includes a stripped-punctuation fallback matching [`try_immediate_match`].
fn find_resync_anchor(
    text: &str,
    cursor: usize,
    words: &[WhisperSegment],
    start_w: usize,
    lookahead_chars: usize,
    require_confirmation: bool,
) -> Option<(usize, usize, usize)> {
    let window = slice_up_to_chars(&text[cursor..], lookahead_chars);
    let max_off = MAX_WORD_SKIP.min(words.len().saturating_sub(start_w + 1));

    // Candidate tuple: (effective_score, w_off, rel_s, abs_s, abs_e).
    // Confirmed candidates pay no extra penalty; unconfirmed candidates in the local
    // window pay a +2 penalty so a nearby genuine anchor whose successor happens to be
    // corrupted still beats a distant confirmed jump, while an unconfirmed jump loses
    // to a clean next-word anchor at skipped_tokens == 0.
    let mut best: Option<(usize, usize, usize, usize, usize)> = None;

    for w_off in 0..=max_off {
        let cand_w = start_w + w_off;
        let needle = words[cand_w].text.trim();
        if needle.is_empty() {
            continue;
        }
        let mut occurrences = find_all_needles_relaxed(window, needle, text, cursor, true);
        let stripped = needle.trim_matches(|c: char| !c.is_alphanumeric());
        if !stripped.is_empty() && stripped.len() != needle.len() {
            for occ in find_all_needles_relaxed(window, stripped, text, cursor, true) {
                if !occurrences.contains(&occ) {
                    occurrences.push(occ);
                }
            }
        }
        if occurrences.is_empty() {
            continue;
        }

        let next_idx = (cand_w + 1..words.len()).find(|&idx| !words[idx].text.trim().is_empty());

        for (rel_s, rel_e) in occurrences {
            let skipped_tokens = count_alnum_tokens(&window[..rel_s]);
            let base_cost = w_off + skipped_tokens;
            let abs_s = cursor + rel_s;
            let abs_e = cursor + rel_e;

            // Check if the next non-empty word confirms this anchor immediately after `abs_e`.
            let confirmed = if skipped_tokens == 0 && !require_confirmation {
                true
            } else if let Some(n_idx) = next_idx {
                let next_needle = words[n_idx].text.trim();
                let after_next = words.get(n_idx + 1).map(|w| w.text.trim());
                try_immediate_match(text, abs_e, next_needle, after_next).is_some()
            } else {
                // Last word in transcript: confirm if reasonably specific or close.
                !require_confirmation && (skipped_tokens <= 2 || needle.chars().count() >= 3)
            };

            if require_confirmation && !confirmed {
                continue;
            }

            let effective_score = if confirmed { base_cost } else { base_cost + 2 };
            let better = best.is_none_or(|(best_score, best_off, best_rel_s, _, _)| {
                (effective_score, w_off, rel_s) < (best_score, best_off, best_rel_s)
            });
            if better {
                best = Some((effective_score, w_off, rel_s, abs_s, abs_e));
            }
        }
    }

    best.map(|(_, w_off, _, abs_s, abs_e)| (start_w + w_off, abs_s, abs_e))
}

fn bounds_for_word_slice(words: &[WhisperSegment]) -> Option<(f64, f64)> {
    let mut min_start = f64::INFINITY;
    let mut max_end = f64::NEG_INFINITY;
    for w in words {
        if w.start.is_finite() && w.end.is_finite() && w.end >= w.start {
            min_start = min_start.min(w.start);
            max_end = max_end.max(w.end);
        }
    }
    if min_start.is_finite() && max_end.is_finite() {
        Some((min_start, max_end))
    } else {
        None
    }
}

fn interpolate_gap_bounds(
    left: &WhisperSegment,
    right: &WhisperSegment,
    skipped_words: &[WhisperSegment],
) -> (f64, f64) {
    if let Some((s, e)) = bounds_for_word_slice(skipped_words) {
        return (s, e);
    }
    if left.end.is_finite() && right.start.is_finite() {
        if left.end <= right.start {
            (left.end, right.start)
        } else {
            let mid = (left.end + right.start) * 0.5;
            (mid, mid)
        }
    } else if left.end.is_finite() {
        (left.end, left.end)
    } else if right.start.is_finite() {
        (right.start, right.start)
    } else {
        (0.0, 0.0)
    }
}

/// Returns `true` if `span_text` ends a sentence (`.`, `?`, `!`, CJK equivalents, `…`),
/// excluding common clinical honorific abbreviations like `Dr.`, `Mr.`, `Mrs.`, `Ms.`.
fn ends_with_sentence_boundary(span_text: &str) -> bool {
    let trimmed = span_text.trim_end();
    // Strip trailing closing quotes/parentheses/brackets.
    let core = trimmed.trim_end_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | ')' | ']' | '}' | '\u{201D}' | '\u{2019}' | '\u{300D}' | '\u{300F}'
        )
    });
    let Some(last) = core.chars().last() else {
        return false;
    };
    if !matches!(
        last,
        '.' | '?' | '!' | '\u{3002}' | '\u{FF1F}' | '\u{FF01}' | '\u{2026}'
    ) {
        return false;
    }
    if last == '.' {
        // Extract the trailing word token to avoid treating honorifics as sentence ends.
        let token = core
            .rsplit(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | '"' | '\''))
            .next()
            .unwrap_or("");
        let lower = token.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "dr."
                | "mr."
                | "mrs."
                | "ms."
                | "prof."
                | "sr."
                | "jr."
                | "st."
                | "vs."
                | "p.r.n."
                | "b.i.d."
                | "t.i.d."
                | "q.i.d."
                | "q.d."
                | "q.h.s."
                | "a.m."
                | "p.m."
                | "i.e."
                | "e.g."
        ) {
            return false;
        }
    }
    true
}

#[inline]
fn pause_exceeds_boundary(prev: (f64, f64), curr: (f64, f64)) -> bool {
    prev.1.is_finite() && curr.0.is_finite() && (curr.0 - prev.1) >= VITERBI_PAUSE_BOUNDARY_S
}

/// Smooth a word-level speaker sequence with a punctuation- and pause-aware Viterbi HMM.
///
/// - Absorbs 1–2 word mid-sentence speaker flickers (e.g. `"I take [S2: metformin] every morning."`).
/// - Preserves genuine short complete replies at sentence/pause boundaries
///   (`"Any chest pain?"` -> `"No."`, `"Yes, yesterday."`, `"Mm-hmm."`).
/// - Runs in `O(W * K)` time where `K` is the number of distinct speakers.
fn smooth_word_speakers(
    span_texts: &[&str],
    timestamps: &[(f64, f64)],
    raw_speakers: &[Option<usize>],
) -> Vec<Option<usize>> {
    let n = raw_speakers.len();
    if n <= 1 {
        return raw_speakers.to_vec();
    }

    // Collect distinct observed speakers in deterministic ascending order.
    let mut speakers: Vec<usize> = Vec::new();
    for spk in raw_speakers.iter().flatten() {
        if !speakers.contains(spk) {
            speakers.push(*spk);
        }
    }
    if speakers.is_empty() {
        return raw_speakers.to_vec();
    }
    speakers.sort_unstable();

    // States: `0..k` represent `Some(speakers[state])`; state `k` represents `None`.
    let k = speakers.len();
    let num_states = k + 1;
    let none_state = k;

    let mut dp_prev = vec![f64::INFINITY; num_states];
    let mut dp_curr = vec![f64::INFINITY; num_states];
    let mut backptr = vec![0usize; n * num_states];

    // Initialize t = 0.
    let obs0 = raw_speakers[0].and_then(|id| speakers.binary_search(&id).ok());
    for (s, slot) in dp_prev.iter_mut().enumerate() {
        *slot = emission_cost(obs0, s, none_state);
    }

    // Forward pass: O(W * num_states) using best + second-best previous states.
    for t in 1..n {
        let is_boundary = ends_with_sentence_boundary(span_texts[t - 1])
            || pause_exceeds_boundary(timestamps[t - 1], timestamps[t]);
        let trans_cost = if is_boundary {
            VITERBI_TRANS_SENTENCE_BOUNDARY
        } else {
            VITERBI_TRANS_MID_SENTENCE
        };

        let mut best1_state = 0usize;
        let mut best1_cost = f64::INFINITY;
        let mut best2_state = 0usize;
        let mut best2_cost = f64::INFINITY;
        for (s, &cost) in dp_prev.iter().enumerate() {
            if cost < best1_cost {
                best2_cost = best1_cost;
                best2_state = best1_state;
                best1_cost = cost;
                best1_state = s;
            } else if cost < best2_cost {
                best2_cost = cost;
                best2_state = s;
            }
        }

        let obs_t = raw_speakers[t].and_then(|id| speakers.binary_search(&id).ok());
        let row = t * num_states;
        for s in 0..num_states {
            let emit = emission_cost(obs_t, s, none_state);
            if !emit.is_finite() {
                dp_curr[s] = f64::INFINITY;
                backptr[row + s] = best1_state;
                continue;
            }
            let stay_cost = dp_prev[s];
            let (switch_prev, switch_base) = if best1_state != s {
                (best1_state, best1_cost)
            } else {
                (best2_state, best2_cost)
            };
            let switch_cost = switch_base + trans_cost;

            if stay_cost <= switch_cost {
                dp_curr[s] = stay_cost + emit;
                backptr[row + s] = s;
            } else {
                dp_curr[s] = switch_cost + emit;
                backptr[row + s] = switch_prev;
            }
        }
        std::mem::swap(&mut dp_prev, &mut dp_curr);
    }

    // Pick lowest-cost terminal state (deterministic tie-break: lowest state index).
    let mut best_state = 0usize;
    let mut best_cost = f64::INFINITY;
    for (s, &cost) in dp_prev.iter().enumerate() {
        if cost < best_cost {
            best_cost = cost;
            best_state = s;
        }
    }

    // Backtrack.
    let mut states = vec![0usize; n];
    states[n - 1] = best_state;
    for t in (1..n).rev() {
        states[t - 1] = backptr[t * num_states + states[t]];
    }

    states
        .into_iter()
        .map(|s| {
            if s == none_state {
                None
            } else {
                Some(speakers[s])
            }
        })
        .collect()
}

#[inline]
fn emission_cost(obs: Option<usize>, state: usize, none_state: usize) -> f64 {
    match obs {
        Some(obs_s) => {
            if state == obs_s {
                0.0
            } else if state == none_state {
                // Never degrade an acoustically attributed word into `None`.
                f64::INFINITY
            } else {
                VITERBI_EMIT_MISMATCH
            }
        }
        None => {
            if state == none_state {
                0.0
            } else {
                VITERBI_EMIT_NONE_FILL
            }
        }
    }
}

/// Partition exact source spans at speaker changes using strict word alignment.
///
/// Concatenating the returned segment text reproduces the verbatim transcript byte for
/// byte, including CJK. A failed alignment returns `None` so legacy callers can retain
/// one unlabeled span.
///
/// Upgraded internally with the `O(W + T)` two-pointer sweep, `±0.25 s` nearest-turn
/// collar, and punctuation-aware Viterbi smoothing.
pub fn merge_words_with_speakers(
    text: &str,
    words: &[WhisperSegment],
    turns: &[SpeakerTurn],
) -> Option<Vec<TranscriptSegment>> {
    let spans = word_spans(text, words)?;
    if spans.is_empty() {
        return Some(Vec::new());
    }

    let options = MergeOptions::default();
    let ranges: Vec<(f64, f64)> = words.iter().map(|w| (w.start, w.end)).collect();
    let raw_speakers = assign_speakers_for_ranges(&ranges, turns, &options);
    let final_speakers = if options.enable_viterbi_smoothing {
        let span_texts: Vec<&str> = spans.iter().map(|r| &text[r.clone()]).collect();
        smooth_word_speakers(&span_texts, &ranges, &raw_speakers)
    } else {
        raw_speakers
    };

    Some(coalesce_word_segments(
        text,
        spans.iter().cloned(),
        ranges.iter().copied(),
        final_speakers,
    ))
}

/// Upgraded v2 clinical word-level merge with graceful partial alignment,
/// exclusive-turns fallback, configurable nearest-turn collar, and Viterbi smoothing.
///
/// Never drops verbatim text: even when word alignment coverage is below
/// `options.min_alignment_coverage`, concatenating `result.segments[..].text`
/// reproduces `text` byte-for-byte, and `result.alignment_acceptable` indicates
/// whether alignment coverage (both word and alphanumeric text coverage) met
/// the threshold.
pub fn merge_words_with_speakers_v2(
    text: &str,
    words: &[WhisperSegment],
    turns: &[SpeakerTurn],
    options: &MergeOptions<'_>,
) -> WordMergeResult {
    let aligned = word_spans_graceful(text, words);
    merge_aligned_words_v2(text, &aligned, turns, options)
}

/// Merge a precomputed [`GracefulAlignment`] (from [`word_spans_graceful`])
/// with speaker turns, avoiding redundant word-alignment passes when callers
/// inspect `aligned.stats` before merging.
pub fn merge_aligned_words_v2(
    text: &str,
    aligned: &GracefulAlignment,
    turns: &[SpeakerTurn],
    options: &MergeOptions<'_>,
) -> WordMergeResult {
    let alignment_acceptable = aligned
        .stats
        .meets_threshold(options.min_alignment_coverage);

    if aligned.spans.is_empty() {
        return WordMergeResult {
            segments: Vec::new(),
            alignment: aligned.stats,
            alignment_acceptable,
        };
    }

    // If zero words could be anchored in `text`, do not fabricate speaker boundaries;
    // return the single lossless unlabeled span covering `0..text.len()`.
    if aligned.stats.matched_words == 0 {
        let (start, end) = aligned
            .spans
            .first()
            .map(|s| (s.start, s.end))
            .unwrap_or((0.0, 0.0));
        return WordMergeResult {
            segments: vec![TranscriptSegment {
                text: text.to_owned(),
                start,
                end,
                speaker: None,
                confidence: None,
            }],
            alignment: aligned.stats,
            alignment_acceptable,
        };
    }

    let ranges: Vec<(f64, f64)> = aligned.spans.iter().map(|s| (s.start, s.end)).collect();
    let raw_speakers = assign_speakers_for_ranges(&ranges, turns, options);
    let final_speakers = if options.enable_viterbi_smoothing {
        let span_texts: Vec<&str> = aligned
            .spans
            .iter()
            .map(|s| &text[s.range.clone()])
            .collect();
        smooth_word_speakers(&span_texts, &ranges, &raw_speakers)
    } else {
        raw_speakers
    };

    let segments = coalesce_word_segments(
        text,
        aligned.spans.iter().map(|s| s.range.clone()),
        ranges.iter().copied(),
        final_speakers,
    );

    WordMergeResult {
        segments,
        alignment: aligned.stats,
        alignment_acceptable,
    }
}

fn coalesce_word_segments<I, R>(
    text: &str,
    spans: I,
    ranges: R,
    speakers: Vec<Option<usize>>,
) -> Vec<TranscriptSegment>
where
    I: IntoIterator<Item = Range<usize>>,
    R: IntoIterator<Item = (f64, f64)>,
{
    let mut result: Vec<TranscriptSegment> = Vec::new();
    for ((span, (start, end)), speaker_id) in spans.into_iter().zip(ranges).zip(speakers) {
        let speaker = speaker_id.map(format_speaker_label);
        if let Some(previous) = result.last_mut().filter(|s| s.speaker == speaker) {
            previous.text.push_str(&text[span]);
            previous.end = previous.end.max(end);
        } else {
            result.push(TranscriptSegment {
                text: text[span].to_owned(),
                start,
                end,
                speaker,
                confidence: None,
            });
        }
    }
    result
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
        // Whitespace-only token still fails closed in strict v1 alignment.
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
        assert_eq!(
            result[0].speaker.as_deref(),
            Some("Speaker 1"),
            "dominant speaker (A) should be assigned"
        );
    }

    #[test]
    fn ambiguous_overlap_returns_none() {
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
        assert_eq!(
            result[0].speaker.as_deref(),
            Some("Speaker 1"),
            "dominant speaker (A) should be assigned"
        );
    }

    #[test]
    fn borderline_overlap_returns_none() {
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

#[cfg(test)]
mod v2_tests {
    use super::*;
    use std::collections::HashMap;

    fn seg(text: &str, start: f64, end: f64) -> WhisperSegment {
        WhisperSegment {
            text: text.into(),
            start,
            end,
        }
    }

    fn turn(speaker_id: usize, start: f64, end: f64) -> SpeakerTurn {
        SpeakerTurn {
            speaker_id,
            start,
            end,
        }
    }

    /// Reference naive O(W * T) overlap + collar oracle for equivalence testing.
    fn brute_force_speaker(
        start: f64,
        end: f64,
        turns: &[SpeakerTurn],
        exclusive_turns: Option<&[SpeakerTurn]>,
        collar_s: f64,
    ) -> Option<usize> {
        if !start.is_finite() || !end.is_finite() || end < start {
            return None;
        }
        let eval_overlap = |ts: &[SpeakerTurn]| -> OverlapOutcome {
            let range_len = end - start;
            let mut map: HashMap<usize, f64> = HashMap::new();
            for t in ts {
                if !t.start.is_finite() || !t.end.is_finite() || t.end < t.start {
                    continue;
                }
                if range_len == 0.0 {
                    if t.start <= start && start <= t.end {
                        *map.entry(t.speaker_id).or_insert(0.0) += 1.0;
                    }
                } else {
                    let ov = (end.min(t.end) - start.max(t.start)).max(0.0);
                    if ov > 0.0 {
                        *map.entry(t.speaker_id).or_insert(0.0) += ov;
                    }
                }
            }
            if map.is_empty() {
                return OverlapOutcome::NoOverlap;
            }
            let total: f64 = map.values().sum();
            if range_len > 0.0 {
                let min_req = if range_len <= MIN_OVERLAP_S {
                    range_len * 0.5
                } else {
                    MIN_OVERLAP_S
                };
                if total < min_req {
                    return OverlapOutcome::NoOverlap;
                }
            }
            let (best_id, best_ov) = map
                .into_iter()
                .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .unwrap();
            if best_ov / total >= DOMINANCE_THRESHOLD {
                OverlapOutcome::Dominant(best_id)
            } else {
                OverlapOutcome::Ambiguous
            }
        };

        let eval_collar = |ts: &[SpeakerTurn]| -> Option<usize> {
            if collar_s <= 0.0 {
                return None;
            }
            let mut dists: HashMap<usize, f64> = HashMap::new();
            for t in ts {
                if !t.start.is_finite() || !t.end.is_finite() || t.end < t.start {
                    continue;
                }
                let d = if t.end < start {
                    start - t.end
                } else if t.start > end {
                    t.start - end
                } else {
                    0.0
                };
                if d <= collar_s + TIE_EPSILON_S {
                    dists
                        .entry(t.speaker_id)
                        .and_modify(|cur| *cur = cur.min(d))
                        .or_insert(d);
                }
            }
            if dists.is_empty() {
                return None;
            }
            let (best_id, best_d) = dists
                .iter()
                .map(|(&k, &v)| (k, v))
                .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)))?;
            let tied = dists
                .iter()
                .any(|(&id, &d)| id != best_id && d <= best_d + TIE_EPSILON_S);
            if tied { None } else { Some(best_id) }
        };

        match eval_overlap(turns) {
            OverlapOutcome::Dominant(id) => Some(id),
            OverlapOutcome::Ambiguous => exclusive_turns.and_then(|et| match eval_overlap(et) {
                OverlapOutcome::Dominant(id) => Some(id),
                _ => None,
            }),
            OverlapOutcome::NoOverlap => {
                if let Some(et) = exclusive_turns
                    && let OverlapOutcome::Dominant(id) = eval_overlap(et)
                {
                    return Some(id);
                }
                let has_valid_primary = turns
                    .iter()
                    .any(|t| t.start.is_finite() && t.end.is_finite() && t.end >= t.start);
                if has_valid_primary {
                    eval_collar(turns)
                } else {
                    exclusive_turns.and_then(eval_collar)
                }
            }
        }
    }

    #[test]
    fn graceful_alignment_recovers_from_missing_and_altered_words() {
        // Missing word `"not"` in ASR word timestamps + corrupted token `"metform"` vs `"metformin"`.
        let text = "Do not take metformin 500 mg every morning.";
        let words = vec![
            seg("Do", 0.0, 0.3),
            seg("take", 0.6, 0.9),
            seg("WRONG_TOKEN", 1.0, 1.5),
            seg("500", 1.6, 2.0),
            seg("mg", 2.0, 2.3),
            seg("every", 2.4, 2.7),
            seg("morning.", 2.7, 3.2),
        ];
        let turns = vec![turn(0, 0.0, 1.6), turn(1, 1.6, 3.5)];

        let res = merge_words_with_speakers_v2(text, &words, &turns, &MergeOptions::default());

        // Verbatim text MUST be reproduced byte-for-byte.
        let joined: String = res.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, text);

        // 6 of 7 timed words matched (~85.7%) -> well above 50% threshold.
        assert_eq!(res.alignment.matched_words, 6);
        assert_eq!(res.alignment.total_words, 7);
        assert!(res.alignment_acceptable);
        assert!(res.alignment.coverage() > 0.85);
        assert!(res.alignment.gap_spans >= 2);

        // Speaker transition around 1.6s is preserved despite the mismatched tokens!
        assert!(
            res.segments
                .iter()
                .any(|s| s.speaker.as_deref() == Some("Speaker 1"))
        );
        assert!(
            res.segments
                .iter()
                .any(|s| s.speaker.as_deref() == Some("Speaker 2"))
        );
    }

    #[test]
    fn graceful_alignment_handles_extra_hallucinated_common_word_without_jumping_ahead() {
        // Extra `"the"` before `"metformin"` must NOT jump ahead to `"the"` before `"diabetes"`.
        let text = "I take metformin every day for the diabetes.";
        let words = vec![
            seg("I", 0.0, 0.2),
            seg("take", 0.2, 0.5),
            seg("the", 0.5, 0.6), // hallucinated extra common word
            seg("metformin", 0.6, 1.2),
            seg("every", 1.2, 1.5),
            seg("day", 1.5, 1.8),
            seg("for", 1.8, 2.0),
            seg("the", 2.0, 2.2),
            seg("diabetes.", 2.2, 2.8),
        ];
        let aligned = word_spans_graceful(text, &words);
        assert_eq!(aligned.stats.matched_words, 8);
        assert_eq!(aligned.stats.total_words, 9);
        assert!(aligned.stats.meets_threshold(0.5));
        let reconstructed: String = aligned
            .spans
            .iter()
            .map(|s| &text[s.range.clone()])
            .collect();
        assert_eq!(reconstructed, text);
    }

    #[test]
    fn graceful_alignment_flags_broken_coverage_below_threshold_losslessly() {
        let text = "Patient reports chest tightness when climbing stairs.";
        let words = vec![
            seg("completely", 0.0, 0.5),
            seg("unrelated", 0.5, 1.0),
            seg("tokens", 1.0, 1.5),
            seg("here", 1.5, 2.0),
        ];
        let turns = vec![turn(0, 0.0, 2.0)];

        let res = merge_words_with_speakers_v2(text, &words, &turns, &MergeOptions::default());
        assert!(!res.alignment_acceptable);
        assert_eq!(res.alignment.matched_words, 0);
        assert_eq!(res.alignment.coverage(), 0.0);
        assert_eq!(res.segments.len(), 1);
        assert_eq!(res.segments[0].text, text);
        assert!(res.segments[0].speaker.is_none());
    }

    #[test]
    fn exclusive_turns_resolve_ambiguous_overlap_instead_of_none() {
        // Overlapping primary turns: both Speaker 1 and Speaker 2 active during [1.0, 2.0]
        // (50/50 -> ambiguous without exclusive_turns).
        let segments = vec![seg("Yes I took it", 1.0, 2.0)];
        let turns = vec![turn(0, 0.0, 2.0), turn(1, 1.0, 3.0)];
        let exclusive = vec![turn(0, 0.0, 1.0), turn(1, 1.0, 3.0)];

        // Without exclusive_turns -> None (ambiguous).
        let without = merge_segments_with_speakers_v2(&segments, &turns, &MergeOptions::default());
        assert!(without[0].speaker.is_none());

        // With exclusive_turns -> resolves to Speaker 2!
        let opts = MergeOptions {
            exclusive_turns: Some(&exclusive),
            ..MergeOptions::default()
        };
        let with_excl = merge_segments_with_speakers_v2(&segments, &turns, &opts);
        assert_eq!(with_excl[0].speaker.as_deref(), Some("Speaker 2"));
    }

    #[test]
    fn nearest_turn_collar_assigns_jittered_word_and_abstains_on_tie_or_far_gap() {
        let turns = vec![turn(0, 0.0, 1.0), turn(1, 2.0, 3.0)];
        let segments = vec![
            // +180 ms past Speaker 1 (within ±0.25 s collar) -> Speaker 1
            seg("jitter-right", 1.18, 1.25),
            // -200 ms before Speaker 2 (within ±0.25 s collar) -> Speaker 2
            seg("jitter-left", 1.75, 1.80),
            // 500 ms from both turns (outside ±0.25 s collar) -> None
            seg("far-gap", 1.45, 1.55),
        ];

        let res = merge_segments_with_speakers_v2(&segments, &turns, &MergeOptions::default());
        assert_eq!(res[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(res[1].speaker.as_deref(), Some("Speaker 2"));
        assert!(res[2].speaker.is_none());

        // Equidistant tie within collar: Speaker 1 ends at 1.0, Speaker 2 starts at 1.4,
        // word at [1.15, 1.25] is 0.15 s from both -> must remain None!
        let close_turns = vec![turn(0, 0.0, 1.0), turn(1, 1.4, 2.5)];
        let tie_seg = vec![seg("equidistant", 1.15, 1.25)];
        let tie_res =
            merge_segments_with_speakers_v2(&tie_seg, &close_turns, &MergeOptions::default());
        assert!(
            tie_res[0].speaker.is_none(),
            "equidistant tie within collar must remain None, got {:?}",
            tie_res[0].speaker
        );

        // Disabling collar (`0.0`) leaves jittered words as None.
        let no_collar = MergeOptions {
            nearest_turn_collar_s: 0.0,
            ..MergeOptions::default()
        };
        let disabled = merge_segments_with_speakers_v2(&segments, &turns, &no_collar);
        assert!(disabled[0].speaker.is_none());
        assert!(disabled[1].speaker.is_none());
    }

    #[test]
    fn viterbi_absorbs_mid_sentence_flicker_of_one_or_two_words() {
        // 1-word mid-sentence flicker: `"I take [S2: metformin] every morning."`
        let text1 = "I take metformin every morning.";
        let words1 = vec![
            seg("I", 0.0, 0.3),
            seg("take", 0.3, 0.6),
            seg("metformin", 0.6, 1.1), // misattributed to S2
            seg("every", 1.1, 1.4),
            seg("morning.", 1.4, 1.9),
        ];
        let turns1 = vec![turn(0, 0.0, 0.6), turn(1, 0.6, 1.1), turn(0, 1.1, 2.0)];
        let res1 = merge_words_with_speakers_v2(text1, &words1, &turns1, &MergeOptions::default());
        assert_eq!(res1.segments.len(), 1);
        assert_eq!(res1.segments[0].text, text1);
        assert_eq!(res1.segments[0].speaker.as_deref(), Some("Speaker 1"));

        // 2-word mid-sentence flicker: `"I take [S2: 500 mg] every morning."`
        let text2 = "I take 500 mg every morning.";
        let words2 = vec![
            seg("I", 0.0, 0.3),
            seg("take", 0.3, 0.6),
            seg("500", 0.6, 0.9),
            seg("mg", 0.9, 1.2),
            seg("every", 1.2, 1.5),
            seg("morning.", 1.5, 2.0),
        ];
        let turns2 = vec![turn(0, 0.0, 0.6), turn(1, 0.6, 1.2), turn(0, 1.2, 2.1)];
        let res2 = merge_words_with_speakers_v2(text2, &words2, &turns2, &MergeOptions::default());
        assert_eq!(res2.segments.len(), 1);
        assert_eq!(res2.segments[0].text, text2);
        assert_eq!(res2.segments[0].speaker.as_deref(), Some("Speaker 1"));

        // Verify the flicker really existed when Viterbi smoothing is turned off.
        let unsmoothed = merge_words_with_speakers_v2(
            text1,
            &words1,
            &turns1,
            &MergeOptions {
                enable_viterbi_smoothing: false,
                ..MergeOptions::default()
            },
        );
        assert_eq!(unsmoothed.segments.len(), 3);
    }

    #[test]
    fn viterbi_preserves_short_complete_qa_replies_at_sentence_boundaries() {
        // `"Any chest pain?"` (S1) -> `"No."` (S2) -> `"Any fever?"` (S1) -> `"Yeah."` (S2)
        let text = "Any chest pain? No. Any fever? Yeah.";
        let words = vec![
            seg("Any", 0.0, 0.3),
            seg("chest", 0.3, 0.7),
            seg("pain?", 0.7, 1.0),
            seg("No.", 1.1, 1.4),
            seg("Any", 1.5, 1.8),
            seg("fever?", 1.8, 2.2),
            seg("Yeah.", 2.3, 2.7),
        ];
        let turns = vec![
            turn(0, 0.0, 1.05),
            turn(1, 1.05, 1.45),
            turn(0, 1.45, 2.25),
            turn(1, 2.25, 2.8),
        ];

        let res = merge_words_with_speakers_v2(text, &words, &turns, &MergeOptions::default());
        assert_eq!(res.segments.len(), 4);
        assert_eq!(res.segments[0].text, "Any chest pain? ");
        assert_eq!(res.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(res.segments[1].text, "No. ");
        assert_eq!(res.segments[1].speaker.as_deref(), Some("Speaker 2"));
        assert_eq!(res.segments[2].text, "Any fever? ");
        assert_eq!(res.segments[2].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(res.segments[3].text, "Yeah.");
        assert_eq!(res.segments[3].speaker.as_deref(), Some("Speaker 2"));
    }

    #[test]
    fn viterbi_preserves_two_word_reply_and_does_not_split_honorifics() {
        // Short 2-word reply `"Yes, yesterday."` preserved at sentence boundary.
        let text = "Did it start recently? Yes, yesterday. Dr. Patel called.";
        let words = vec![
            seg("Did", 0.0, 0.2),
            seg("it", 0.2, 0.4),
            seg("start", 0.4, 0.7),
            seg("recently?", 0.7, 1.1),
            seg("Yes,", 1.2, 1.5),
            seg("yesterday.", 1.5, 2.0),
            seg("Dr.", 2.1, 2.4),
            seg("Patel", 2.4, 2.8), // 1-word flicker after `"Dr."` — NOT a sentence boundary!
            seg("called.", 2.8, 3.2),
        ];
        let turns = vec![
            turn(0, 0.0, 1.15),
            turn(1, 1.15, 2.05),
            turn(0, 2.05, 2.4),
            turn(1, 2.4, 2.8), // flicker on "Patel"
            turn(0, 2.8, 3.3),
        ];
        let res = merge_words_with_speakers_v2(text, &words, &turns, &MergeOptions::default());
        assert_eq!(res.segments.len(), 3);
        assert_eq!(res.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(res.segments[1].text, "Yes, yesterday. ");
        assert_eq!(res.segments[1].speaker.as_deref(), Some("Speaker 2"));
        assert_eq!(res.segments[2].text, "Dr. Patel called.");
        assert_eq!(res.segments[2].speaker.as_deref(), Some("Speaker 1"));
    }

    #[test]
    fn viterbi_preserves_mm_hmm_reply_and_snaps_single_word_boundary_bleed() {
        // `"Any chest [S2: pain?]"` -> `"Mm-hmm."` (S2) -> `"Any fever?"` (S1)
        // Here `"pain?"` bled by 1 word into S2 before the question mark, while `"Mm-hmm."`
        // is a genuine complete short reply between two sentence boundaries.
        let text = "Any chest pain? Mm-hmm. Any fever?";
        let words = vec![
            seg("Any", 0.0, 0.3),
            seg("chest", 0.3, 0.6),
            seg("pain?", 0.6, 1.0), // 1-word bleed into S2 right before `?`
            seg("Mm-hmm.", 1.1, 1.5),
            seg("Any", 1.6, 1.9),
            seg("fever?", 1.9, 2.3),
        ];
        let turns = vec![turn(0, 0.0, 0.6), turn(1, 0.6, 1.55), turn(0, 1.55, 2.4)];
        let res = merge_words_with_speakers_v2(text, &words, &turns, &MergeOptions::default());
        assert_eq!(res.segments.len(), 3);
        assert_eq!(res.segments[0].text, "Any chest pain? ");
        assert_eq!(res.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(res.segments[1].text, "Mm-hmm. ");
        assert_eq!(res.segments[1].speaker.as_deref(), Some("Speaker 2"));
        assert_eq!(res.segments[2].text, "Any fever?");
        assert_eq!(res.segments[2].speaker.as_deref(), Some("Speaker 1"));
    }

    #[test]
    fn graceful_alignment_preserves_cjk_losslessly_on_partial_mismatch() {
        let text = "你好，世界。再见。";
        let words = vec![
            seg("你好", 0.0, 0.8),
            seg("世间", 0.8, 1.5), // mismatched char
            seg("再见", 1.6, 2.4),
        ];
        let turns = vec![turn(0, 0.0, 1.5), turn(1, 1.5, 2.5)];
        let res = merge_words_with_speakers_v2(text, &words, &turns, &MergeOptions::default());
        let joined: String = res.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, text);
        assert_eq!(res.alignment.matched_words, 2);
        assert_eq!(res.alignment.total_words, 3);
        assert!(res.alignment_acceptable);
    }

    #[test]
    fn two_pointer_sweep_matches_brute_force_on_unsorted_overlapping_inputs() {
        // Deliberately unsorted, overlapping turns (including a long background turn,
        // overlapping multi-speaker turns, invalid NaN/inverted turns, and gaps).
        let unsorted_turns = vec![
            turn(2, 8.0, 12.0),
            turn(0, 0.0, 15.0), // spans almost entire timeline!
            turn(1, 2.0, 5.0),
            turn(1, 1.5, 2.2),
            turn(0, f64::NAN, 1.0),
            turn(1, 6.0, 5.0), // inverted
            turn(2, 18.0, 20.0),
            turn(0, 16.0, 17.0),
        ];
        let unsorted_exclusive = vec![
            turn(1, 2.0, 5.0),
            turn(0, 0.0, 2.0),
            turn(2, 8.0, 12.0),
            turn(0, 5.0, 8.0),
            turn(0, 12.0, 15.0),
        ];

        // Deliberately unsorted query ranges (including zero-duration, collar-jitter,
        // far-gap, invalid NaN/inverted, and ambiguous overlap ranges).
        let unsorted_ranges = vec![
            (17.15, 17.25), // collar to Speaker 1 [16, 17]
            (2.5, 4.5),     // ambiguous in primary (S0 & S1), resolved by exclusive (S1)
            (0.5, 1.2),     // dominant S0
            (25.0, 26.0),   // far gap -> None
            (f64::NAN, 1.0),
            (5.0, 4.0),     // inverted
            (9.0, 11.0),    // ambiguous in primary (S0 & S2), resolved by exclusive (S2)
            (2.0, 2.0),     // zero-duration on boundary
            (15.20, 15.30), // collar to S0 [0, 15]
            (17.5, 17.6),   // outside collar from both [16,17] and [18,20]
            (6.0, 7.0),     // dominant S0
        ];

        for collar in [0.0, 0.25] {
            for excl in [None, Some(unsorted_exclusive.as_slice())] {
                let opts = MergeOptions {
                    exclusive_turns: excl,
                    nearest_turn_collar_s: collar,
                    ..MergeOptions::default()
                };
                let fast = assign_speakers_for_ranges(&unsorted_ranges, &unsorted_turns, &opts);
                let expected: Vec<Option<usize>> = unsorted_ranges
                    .iter()
                    .map(|&(s, e)| brute_force_speaker(s, e, &unsorted_turns, excl, collar))
                    .collect();
                assert_eq!(
                    fast,
                    expected,
                    "sweep mismatch for collar={collar}, has_excl={}",
                    excl.is_some()
                );
            }
        }
    }

    #[test]
    fn collar_exact_ieee754_boundary_matches_brute_force_without_eviction() {
        // Regression test: `0.55_f64 - 0.25_f64 == 0.30000000000000004 > 0.3`,
        // so `advance_to` must include `TIE_EPSILON_S` in its sweep window to stay
        // consistent with `nearest_within_collar` and `brute_force_speaker`.
        let turns = vec![turn(0, 0.0, 0.3)];
        let ranges = vec![(0.55, 0.65)];
        let opts = MergeOptions {
            nearest_turn_collar_s: 0.25,
            ..MergeOptions::default()
        };
        let fast = assign_speakers_for_ranges(&ranges, &turns, &opts);
        let expected = brute_force_speaker(0.55, 0.65, &turns, None, 0.25);
        assert_eq!(expected, Some(0));
        assert_eq!(fast, vec![Some(0)]);

        // Symmetric right-side IEEE-754 boundary (`0.3 + 0.25` vs `0.55`).
        let turns_right = vec![turn(1, 0.55, 0.9)];
        let ranges_left = vec![(0.2, 0.3)];
        let fast_left = assign_speakers_for_ranges(&ranges_left, &turns_right, &opts);
        let expected_left = brute_force_speaker(0.2, 0.3, &turns_right, None, 0.25);
        assert_eq!(expected_left, Some(1));
        assert_eq!(fast_left, vec![Some(1)]);
    }

    #[test]
    fn stripped_punctuation_fallback_enforces_ascii_word_boundaries() {
        // `"(metform)"` stripped to `"metform"` must NOT slice mid-word inside `"metformin"`.
        let text = "I take metformin daily.";
        let words = vec![
            seg("I", 0.0, 0.2),
            seg("take", 0.2, 0.5),
            seg("(metform)", 0.5, 1.0),
            seg("daily.", 1.0, 1.5),
        ];
        let aligned = word_spans_graceful(text, &words);
        assert_eq!(aligned.stats.matched_words, 3);
        let gap_texts: Vec<&str> = aligned
            .spans
            .iter()
            .filter(|s| !s.matched)
            .map(|s| &text[s.range.clone()])
            .collect();
        assert_eq!(gap_texts, vec!["metformin "]);

        // `"Hello,"` stripped to `"Hello"` must NOT slice inside `"HelloWorld"`,
        // while matching the whole word `"Hello"` cleanly in `"Hello world"`.
        let aligned_compound = word_spans_graceful(
            "HelloWorld test",
            &[seg("Hello,", 0.0, 0.5), seg("test", 0.5, 1.0)],
        );
        assert_eq!(aligned_compound.stats.matched_words, 1);

        let aligned_clean = word_spans_graceful(
            "Hello world",
            &[seg("Hello,", 0.0, 0.5), seg("world", 0.5, 1.0)],
        );
        assert_eq!(aligned_clean.stats.matched_words, 2);
        let joined: String = aligned_clean
            .spans
            .iter()
            .map(|s| &"Hello world"[s.range.clone()])
            .collect();
        assert_eq!(joined, "Hello world");
    }

    #[test]
    fn alignment_acceptable_rejects_truncated_word_list_via_alnum_text_coverage() {
        // 1/1 supplied word matches (100% word coverage), but covers only 4 of
        // ~60 alphanumeric characters in the transcript -> must NOT be acceptable.
        let text = "Take metformin five hundred milligrams twice daily with meals for blood sugar control.";
        let truncated_words = vec![seg("Take", 0.0, 0.3)];
        let turns = vec![turn(0, 0.0, 5.0)];
        let opts = MergeOptions::default();

        let res = merge_words_with_speakers_v2(text, &truncated_words, &turns, &opts);
        assert!((res.alignment.coverage() - 1.0).abs() < 1e-9);
        assert!(res.alignment.text_coverage() < 0.2);
        assert!(
            !res.alignment_acceptable,
            "truncated 1-word list on long transcript must report alignment_acceptable == false"
        );

        // `merge_aligned_words_v2` produces identical output without re-running alignment.
        let aligned = word_spans_graceful(text, &truncated_words);
        let res2 = merge_aligned_words_v2(text, &aligned, &turns, &opts);
        assert_eq!(res.segments.len(), res2.segments.len());
        for (a, b) in res.segments.iter().zip(res2.segments.iter()) {
            assert_eq!(a.text, b.text);
            assert_eq!(a.start, b.start);
            assert_eq!(a.end, b.end);
            assert_eq!(a.speaker, b.speaker);
        }
        assert_eq!(res.alignment, res2.alignment);
        assert_eq!(res.alignment_acceptable, res2.alignment_acceptable);
    }

    #[test]
    fn resync_anchor_checks_subsequent_occurrences_and_stripped_punctuation() {
        // `"the"` appears twice after an omitted passage: the first `"the"` is
        // inside the gap (`the quick`), while the second `"the"` is confirmed by
        // `"patient"` (`the patient reported`). Resync must lock onto the second
        // confirmed occurrence rather than stopping at the first unconfirmed `"the"`.
        let text = "Intro the quick gap here the patient reported pain.";
        let words = vec![
            seg("Intro", 0.0, 0.4),
            seg("the", 2.0, 2.2),
            seg("patient", 2.2, 2.6),
            seg("reported", 2.6, 3.0),
            seg("pain.", 3.0, 3.5),
        ];
        let aligned = word_spans_graceful(text, &words);
        assert_eq!(aligned.stats.matched_words, 5);
        // Verify `"patient"` matched cleanly right after the second `"the"`.
        let matched_texts: Vec<&str> = aligned
            .spans
            .iter()
            .filter(|s| s.matched)
            .map(|s| text[s.range.clone()].trim())
            .collect();
        assert_eq!(
            matched_texts,
            vec!["Intro", "the", "patient", "reported", "pain."]
        );

        // Stripped-punctuation fallback during resync: ASR word `"patient,"` with
        // stray comma must still anchor onto `"patient"` after a mismatched word.
        let text2 = "Hello skipped patient reported pain";
        let words2 = vec![
            seg("Hello", 0.0, 0.4),
            seg("WRONG", 0.4, 0.8),
            seg("patient,", 0.8, 1.2),
            seg("reported", 1.2, 1.6),
            seg("pain", 1.6, 2.0),
        ];
        let aligned2 = word_spans_graceful(text2, &words2);
        assert_eq!(aligned2.stats.matched_words, 4);
    }

    #[test]
    fn clinical_abbreviations_are_not_sentence_boundaries_and_overlap_floor_is_smooth() {
        for abbr in [
            "p.r.n.", "b.i.d.", "t.i.d.", "q.d.", "a.m.", "p.m.", "i.e.", "e.g.",
        ] {
            assert!(
                !ends_with_sentence_boundary(&format!("Take {abbr}")),
                "clinical abbreviation `{abbr}` must not trigger sentence-boundary split"
            );
        }
        assert!(ends_with_sentence_boundary("Take daily."));

        // Smooth overlap floor at 15 ms word (8 ms Speaker 0 + 1 ms Speaker 1 = 9 ms >= 7.5 ms).
        // Previously `min_required` jumped to 10 ms above 10 ms, causing `NoOverlap` -> tie `None`.
        let turns = vec![turn(0, 0.0, 1.008), turn(1, 1.014, 2.0)];
        let opts = MergeOptions::default();
        let assigned = assign_speakers_for_ranges(&[(1.000, 1.015)], &turns, &opts);
        assert_eq!(
            assigned,
            vec![Some(0)],
            "15 ms word with 8 ms / 1 ms overlap must resolve cleanly to Speaker 0"
        );
    }
}
