//! TPST-verified local-LLM diarization refinement and conservative clinical role tagging.
//!
//! All inference flows exclusively through [`medical_core::traits::ai_provider::AiProvider`]
//! backed by local inference servers (Ollama, LM Studio, oMLX — never hosted cloud APIs).
//!
//! # Features
//!
//! 1. **Deterministic TPST (Text-Preserving Speaker Transfer) Seam Cleanup** ([`refine_turn_seams`]):
//!    - Asks the local LLM ONLY for structured JSON boundary word-shift indices
//!      (`[{ "boundary_index": usize, "shift_words": isize }]`, clamped to `|shift_words| <= 3`)
//!      or speaker reassignments on short `[Speaker unassigned]` spans.
//!    - Never asks the LLM to rewrite transcript text.
//!    - Enforces a hard programmatic verbatim invariant ([`verify_verbatim_text`]) ensuring the
//!      concatenated word sequence before and after refinement is byte-for-byte identical.
//!      Any malformed output, out-of-bounds index, invented speaker label, provider error, or
//!      verbatim violation returns the original segments untouched.
//!
//! 2. **Conservative Clinical Role Tagging** ([`infer_clinical_roles`]):
//!    - Asks the local LLM to classify neutral `"Speaker N"` labels into `"Clinician"`,
//!      `"Patient"`, or `"Unknown"` with an explicit `"high" | "medium" | "low"` confidence.
//!    - Strictly anti-fabrication: relabels ONLY when `confidence == "high"`, roles are
//!      strictly distinct (one `"Clinician"`, one `"Patient"` — never duplicates), and every
//!      label belongs to the closed allowlist. On any ambiguity, lower confidence, parse error,
//!      or LLM error, neutral `"Speaker N"` labels are preserved untouched.
//!
//! # HIPAA / PHI Logging Guarantee
//!
//! This module NEVER logs transcript text, prompts, speaker utterances, or raw LLM responses.
//! Tracing events carry only numeric counts and static outcome/error category tags.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use medical_core::error::AppError;
use medical_core::traits::ai_provider::AiProvider;
use medical_core::types::ai::{
    CompletionRequest, Message, MessageContent, REASONING_EFFORT_DISABLE, Role,
};
use medical_core::types::stt::TranscriptSegment;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::transcript_markers::SPEAKER_UNASSIGNED_MARKER;

/// Hard upper bound on how many words may be transferred across a single turn boundary.
pub const MAX_BOUNDARY_SHIFT_WORDS: usize = 3;

/// Default maximum word count for an unassigned (`speaker: None`) segment eligible
/// for LLM speaker reassignment from neighboring context.
pub const MAX_UNASSIGNED_SPAN_WORDS: usize = 6;

/// Default maximum number of candidate seam contexts sent per LLM request.
pub const DEFAULT_MAX_BOUNDARIES_PER_CALL: usize = 24;

/// Default maximum number of attributed segments sampled for clinical role tagging.
pub const DEFAULT_MAX_EXCERPT_SEGMENTS: usize = 40;

/// Default character budget for the clinical role tagging transcript excerpt.
pub const DEFAULT_MAX_EXCERPT_CHARS: usize = 4_000;

/// Maximum tokens requested from the local LLM for structured JSON classification.
const MAX_REFINE_TOKENS: u32 = 1024;

/// Default per-request wall-clock timeout for each local LLM refinement call
/// (bounded well below the 15-minute general completion budget so post-STT
/// refinement cannot hang indefinitely).
pub const DEFAULT_REFINE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Number of words shown on each side of a candidate turn seam in the LLM prompt.
const SEAM_CONTEXT_WORDS: usize = 8;

/// Allowed concrete clinical role label for the clinician/provider.
pub const CLINICAL_ROLE_CLINICIAN: &str = "Clinician";

/// Allowed concrete clinical role label for the patient.
pub const CLINICAL_ROLE_PATIENT: &str = "Patient";

/// Explicit abstention label returned by the LLM when a speaker's role is uncertain.
pub const CLINICAL_ROLE_UNKNOWN: &str = "Unknown";

// ============================================================================
// Verbatim Text Invariant
// ============================================================================

/// True for CJK / Kana / CJK-punctuation characters from scripts that do not
/// delimit words with ASCII spaces.
fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3000..=0x303F // CJK Symbols and Punctuation
            | 0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0xFF00..=0xFFEF // Halfwidth and Fullwidth Forms
    )
}

/// True if `token` contains unspaced multi-character CJK text (where whitespace
/// word shifting would move an entire clause/sentence as 1 "word").
fn is_unspaced_cjk_token(token: &str) -> bool {
    token.chars().filter(|&c| is_cjk_char(c)).count() > 1
}

/// True if `text` is predominantly unspaced CJK text where whitespace-based
/// word shifting is unsafe.
fn has_unspaced_cjk_segment(text: &str) -> bool {
    text.split_whitespace().any(is_unspaced_cjk_token)
}

/// Tokenize segments for verbatim verification: splits on whitespace AND splits
/// individual CJK characters so lossless CJK coalescing (`"你好"` + `"世界"` ->
/// `"你好世界"`) verifies cleanly while any non-CJK word split/merge (`"chest pain"`
/// -> `"chestpain"` or `"che st"`) is rejected.
fn verbatim_tokens(segments: &[TranscriptSegment]) -> Vec<String> {
    let mut tokens = Vec::new();
    for seg in segments {
        for ws_tok in seg.text.split_whitespace() {
            let mut non_cjk = String::new();
            for ch in ws_tok.chars() {
                if is_cjk_char(ch) {
                    if !non_cjk.is_empty() {
                        tokens.push(std::mem::take(&mut non_cjk));
                    }
                    tokens.push(ch.to_string());
                } else {
                    non_cjk.push(ch);
                }
            }
            if !non_cjk.is_empty() {
                tokens.push(non_cjk);
            }
        }
    }
    tokens
}

/// Count whitespace runs sitting directly between two CJK characters inside
/// segments. Used by [`verify_verbatim_text`] to reject bogus ASCII spaces
/// injected into non-spaced CJK scripts (e.g. `"你好世界"` -> `"你好 世 界"`).
fn count_cjk_space_boundaries(segments: &[TranscriptSegment]) -> usize {
    let mut count = 0usize;
    for seg in segments {
        let mut prev_non_ws: Option<char> = None;
        let mut saw_ws = false;
        for ch in seg.text.chars() {
            if ch.is_whitespace() {
                if prev_non_ws.is_some() {
                    saw_ws = true;
                }
            } else {
                if saw_ws && prev_non_ws.is_some_and(is_cjk_char) && is_cjk_char(ch) {
                    count += 1;
                }
                prev_non_ws = Some(ch);
                saw_ws = false;
            }
        }
    }
    count
}

/// Programmatically verify that `before` and `after` contain the exact same
/// verbatim token sequence byte-for-byte — zero added, deleted, altered, split,
/// or merged words, and zero bogus whitespace injected into non-spaced CJK scripts.
pub fn verify_verbatim_text(before: &[TranscriptSegment], after: &[TranscriptSegment]) -> bool {
    if verbatim_tokens(before) != verbatim_tokens(after) {
        return false;
    }
    count_cjk_space_boundaries(after) <= count_cjk_space_boundaries(before)
}

/// Return exact byte ranges of whitespace-delimited tokens in `text`.
fn word_byte_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                spans.push(s..idx);
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        spans.push(s..text.len());
    }
    spans
}

/// Append `piece` onto `dst` without injecting bogus spaces when either side
/// already carries edge whitespace (Cohere lossless spacing) or both sides are
/// CJK characters.
fn append_preserving_spacing(dst: &mut String, piece: &str) {
    if piece.is_empty() {
        return;
    }
    if dst.is_empty() {
        dst.push_str(piece);
        return;
    }
    let dst_last = dst.chars().last();
    let piece_first = piece.chars().next();
    let already_spaced =
        dst_last.is_some_and(char::is_whitespace) || piece_first.is_some_and(char::is_whitespace);
    let both_cjk = dst_last.is_some_and(is_cjk_char) && piece_first.is_some_and(is_cjk_char);
    if !already_spaced && !both_cjk {
        dst.push(' ');
    }
    dst.push_str(piece);
}

// ============================================================================
// Feature A: Deterministic TPST Seam Cleanup
// ============================================================================

/// Configuration for [`refine_turn_seams`] / [`refine_turn_seams_cancellable`].
#[derive(Debug, Clone)]
pub struct SeamRefinementConfig {
    /// Local LLM model identifier (e.g. `"qwen3:8b"`). Must be non-empty.
    pub model: String,
    /// Maximum words allowed to move across any single seam (clamped to `1..=MAX_BOUNDARY_SHIFT_WORDS`).
    pub max_shift_words: usize,
    /// Maximum words in a `speaker: None` segment eligible for reassignment.
    pub max_unassigned_span_words: usize,
    /// Maximum candidate seams/unassigned spans sent per local LLM call.
    pub max_boundaries_per_call: usize,
    /// Explicit per-request timeout applied to each chunk LLM call.
    pub request_timeout: Duration,
}

impl SeamRefinementConfig {
    /// Create a default configuration targeting the specified local model.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            max_shift_words: MAX_BOUNDARY_SHIFT_WORDS,
            max_unassigned_span_words: MAX_UNASSIGNED_SPAN_WORDS,
            max_boundaries_per_call: DEFAULT_MAX_BOUNDARIES_PER_CALL,
            request_timeout: DEFAULT_REFINE_REQUEST_TIMEOUT,
        }
    }

    fn effective_max_shift(&self) -> usize {
        self.max_shift_words.clamp(1, MAX_BOUNDARY_SHIFT_WORDS)
    }

    fn effective_chunk_size(&self) -> usize {
        self.max_boundaries_per_call.max(1)
    }

    fn effective_request_timeout(&self) -> Duration {
        if self.request_timeout.is_zero() {
            DEFAULT_REFINE_REQUEST_TIMEOUT
        } else {
            self.request_timeout
        }
    }
}

/// A single structured boundary-shift decision returned by the local LLM.
///
/// Sign convention at `boundary_index` (the seam between `segments[boundary_index]`
/// and `segments[boundary_index + 1]`):
/// - `shift_words > 0`: move `shift_words` trailing words right from `segments[boundary_index]`
///   to the start of `segments[boundary_index + 1]`.
/// - `shift_words < 0`: move `|shift_words|` leading words left from `segments[boundary_index + 1]`
///   to the end of `segments[boundary_index]`.
/// - `shift_words == 0`: no change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryShift {
    pub boundary_index: usize,
    pub shift_words: isize,
}

/// A structured reassignment decision for a short `[Speaker unassigned]` (`speaker: None`) segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnassignedReassignment {
    pub segment_index: usize,
    pub speaker: String,
}

/// High-level, PHI-free outcome of [`refine_turn_seams`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeamRefinementOutcome {
    /// One or more boundary shifts or unassigned reassignments were applied and verified verbatim.
    Applied,
    /// Local LLM confirmed no boundary changes were required.
    NoChanges,
    /// Skipped because the model ID was empty or no eligible seams/unassigned spans existed.
    Skipped,
    /// Local LLM provider returned an error or timed out; original segments preserved unchanged.
    ProviderError,
    /// Refinement was cancelled via `CancellationToken`; original segments preserved unchanged.
    Cancelled,
    /// LLM output could not be parsed as valid structured JSON; original segments preserved.
    MalformedResponse,
    /// LLM returned an out-of-bounds index, duplicate index, or invalid speaker; original preserved.
    InvalidDecision,
    /// Post-application verbatim check failed; original segments preserved.
    VerbatimViolation,
}

/// Result of [`refine_turn_seams`].
#[derive(Debug, Clone)]
pub struct SeamRefinementResult {
    /// Refined segments if accepted, or original segments unchanged on any error/rejection.
    pub segments: Vec<TranscriptSegment>,
    /// Number of boundary word shifts applied.
    pub shifts_applied: usize,
    /// Number of short `[Speaker unassigned]` segments reassigned.
    pub reassignments_applied: usize,
    /// Number of boundary shift decisions clamped to `±max_shift_words`.
    pub shifts_clamped: usize,
    /// PHI-free outcome classification.
    pub outcome: SeamRefinementOutcome,
}

/// Deterministic error variants from [`apply_seam_decisions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeamDecisionError {
    OutOfBoundsBoundary,
    SameSpeakerBoundary,
    DuplicateBoundary,
    OverlappingShift,
    ConflictingReassignmentShift,
    NonSpacedScriptShift,
    OutOfBoundsSegment,
    DuplicateSegment,
    SegmentAlreadyAssigned,
    UnassignedSpanTooLong,
    UnknownSpeakerLabel,
    VerbatimViolation,
}

/// Output of deterministic [`apply_seam_decisions`].
#[derive(Debug, Clone)]
pub struct AppliedSeamDecisions {
    pub segments: Vec<TranscriptSegment>,
    pub shifts_applied: usize,
    pub reassignments_applied: usize,
    pub shifts_clamped: usize,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSeamArrayItem {
    Shift(BoundaryShift),
    Reassign(UnassignedReassignment),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeamObject {
    #[serde(default)]
    shifts: Vec<BoundaryShift>,
    #[serde(default)]
    reassignments: Vec<UnassignedReassignment>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSeamPayload {
    Array(Vec<RawSeamArrayItem>),
    Object(RawSeamObject),
}

/// Parse structured JSON seam decisions from a local LLM response.
fn parse_seam_decisions(raw: &str) -> Option<(Vec<BoundaryShift>, Vec<UnassignedReassignment>)> {
    let json_slice = extract_json_payload(raw)?;
    let parsed: RawSeamPayload = serde_json::from_str(json_slice).ok()?;
    match parsed {
        RawSeamPayload::Array(items) => {
            let mut shifts = Vec::new();
            let mut reassignments = Vec::new();
            for item in items {
                match item {
                    RawSeamArrayItem::Shift(s) => shifts.push(s),
                    RawSeamArrayItem::Reassign(r) => reassignments.push(r),
                }
            }
            Some((shifts, reassignments))
        }
        RawSeamPayload::Object(obj) => Some((obj.shifts, obj.reassignments)),
    }
}

/// Deterministically apply validated boundary word shifts and short unassigned-span
/// reassignments to `segments`, enforcing [`verify_verbatim_text`] before returning.
///
/// Shifts are computed strictly against original segment token boundaries (so
/// adjacent shifts can never cascade/teleport words across turns and crossing
/// shifts on the same segment are rejected), `SameSpeakerBoundary` is validated
/// against post-reassignment speakers (and shifts incident to a reassigned span
/// are rejected), untouched segments retain their exact original substrings and
/// whitespace, and unspaced CJK word shifts are rejected to avoid moving whole
/// clauses.
pub fn apply_seam_decisions(
    segments: &[TranscriptSegment],
    shifts: &[BoundaryShift],
    reassignments: &[UnassignedReassignment],
    max_shift_words: usize,
    max_unassigned_span_words: usize,
) -> Result<AppliedSeamDecisions, SeamDecisionError> {
    let max_shift = max_shift_words.clamp(1, MAX_BOUNDARY_SHIFT_WORDS);

    // Collect existing speaker labels so the LLM can never invent a new speaker.
    let existing_speakers: HashSet<&str> = segments
        .iter()
        .filter_map(|s| s.speaker.as_deref())
        .collect();

    // Validate all unassigned-span reassignments up front so we know the exact
    // post-reassignment speaker labels before validating boundary shifts.
    let mut seen_segments: HashSet<usize> = HashSet::with_capacity(reassignments.len());
    let mut validated_reassignments: Vec<(usize, &str)> = Vec::with_capacity(reassignments.len());
    for r in reassignments {
        if r.segment_index >= segments.len() {
            return Err(SeamDecisionError::OutOfBoundsSegment);
        }
        if !seen_segments.insert(r.segment_index) {
            return Err(SeamDecisionError::DuplicateSegment);
        }
        if segments[r.segment_index].speaker.is_some() {
            return Err(SeamDecisionError::SegmentAlreadyAssigned);
        }
        let word_count = segments[r.segment_index].text.split_whitespace().count();
        if word_count > max_unassigned_span_words {
            return Err(SeamDecisionError::UnassignedSpanTooLong);
        }
        let target = r.speaker.trim();
        if target.is_empty() || !existing_speakers.contains(target) {
            return Err(SeamDecisionError::UnknownSpeakerLabel);
        }
        validated_reassignments.push((r.segment_index, target));
    }

    let mut post_speakers: Vec<Option<String>> =
        segments.iter().map(|s| s.speaker.clone()).collect();
    for &(seg_idx, speaker) in &validated_reassignments {
        post_speakers[seg_idx] = Some(speaker.to_owned());
    }

    // Validate all shifts against original boundaries and post-reassignment speakers.
    let orig_spans: Vec<Vec<std::ops::Range<usize>>> =
        segments.iter().map(|s| word_byte_spans(&s.text)).collect();
    let mut seen_boundaries: HashSet<usize> = HashSet::with_capacity(shifts.len());
    let mut validated_shifts: Vec<(usize, isize, bool)> = Vec::with_capacity(shifts.len());
    for s in shifts {
        if s.boundary_index.saturating_add(1) >= segments.len() {
            return Err(SeamDecisionError::OutOfBoundsBoundary);
        }
        if !seen_boundaries.insert(s.boundary_index) {
            return Err(SeamDecisionError::DuplicateBoundary);
        }
        let b = s.boundary_index;
        if segments[b].speaker == segments[b + 1].speaker
            || post_speakers[b] == post_speakers[b + 1]
        {
            return Err(SeamDecisionError::SameSpeakerBoundary);
        }
        if s.shift_words == 0 {
            continue;
        }
        if seen_segments.contains(&b) || seen_segments.contains(&(b + 1)) {
            return Err(SeamDecisionError::ConflictingReassignmentShift);
        }
        let max_signed = max_shift as isize;
        let clamped = s.shift_words.unsigned_abs() > max_shift;
        let effective = s.shift_words.clamp(-max_signed, max_signed);
        validated_shifts.push((b, effective, clamped));
    }

    if validated_shifts.is_empty() && validated_reassignments.is_empty() {
        return Ok(AppliedSeamDecisions {
            segments: segments.to_vec(),
            shifts_applied: 0,
            reassignments_applied: 0,
            shifts_clamped: 0,
        });
    }

    // Compute per-segment outgoing cuts strictly against ORIGINAL token spans so
    // adjacent shifts cannot cascade/teleport words across segments.
    let n = segments.len();
    let mut take_left = vec![0usize; n]; // leading words moved LEFT from seg i -> i-1
    let mut take_right = vec![0usize; n]; // trailing words moved RIGHT from seg i -> i+1
    let mut shifts_applied = 0usize;
    let mut shifts_clamped = 0usize;

    validated_shifts.sort_by_key(|&(idx, _, _)| idx);
    for (b, shift_words, was_clamped) in validated_shifts {
        if was_clamped {
            shifts_clamped += 1;
        }
        let count = shift_words.unsigned_abs();
        if shift_words > 0 {
            let left_len = orig_spans[b].len();
            let k = count.min(left_len);
            if k == 0 {
                continue;
            }
            // Reject shifting unspaced CJK multi-character tokens.
            let moved_slice = &orig_spans[b][left_len - k..];
            if moved_slice
                .iter()
                .any(|r| is_unspaced_cjk_token(&segments[b].text[r.clone()]))
            {
                return Err(SeamDecisionError::NonSpacedScriptShift);
            }
            take_right[b] = k;
            shifts_applied += 1;
        } else if shift_words < 0 {
            let right_len = orig_spans[b + 1].len();
            let k = count.min(right_len);
            if k == 0 {
                continue;
            }
            let moved_slice = &orig_spans[b + 1][..k];
            if moved_slice
                .iter()
                .any(|r| is_unspaced_cjk_token(&segments[b + 1].text[r.clone()]))
            {
                return Err(SeamDecisionError::NonSpacedScriptShift);
            }
            take_left[b + 1] = k;
            shifts_applied += 1;
        }
    }

    // Reject crossing/overlapping shifts on any original segment.
    for i in 0..n {
        if take_left[i] + take_right[i] > orig_spans[i].len() {
            return Err(SeamDecisionError::OverlappingShift);
        }
    }

    // Extract original substrings and interpolated timestamps for each segment.
    let mut new_starts: Vec<f64> = segments.iter().map(|s| s.start).collect();
    let mut new_ends: Vec<f64> = segments.iter().map(|s| s.end).collect();
    let mut left_out: Vec<&str> = vec![""; n];
    let mut kept_text: Vec<&str> = vec![""; n];
    let mut right_out: Vec<&str> = vec![""; n];

    for i in 0..n {
        let text = &segments[i].text;
        let spans = &orig_spans[i];
        let len = spans.len();
        let tl = take_left[i];
        let tr = take_right[i];

        if tl > 0 {
            left_out[i] = &text[spans[0].start..spans[tl - 1].end];
            let s0 = segments[i].start;
            let e0 = segments[i].end;
            if s0.is_finite() && e0.is_finite() && e0 >= s0 && len > 0 {
                let split_t = s0 + (e0 - s0) * (tl as f64 / len as f64);
                new_starts[i] = split_t;
                if i > 0 && new_ends[i - 1].is_finite() {
                    new_ends[i - 1] = new_ends[i - 1].max(split_t);
                }
            }
        }
        if tr > 0 {
            right_out[i] = &text[spans[len - tr].start..spans[len - 1].end];
            let s0 = segments[i].start;
            let e0 = segments[i].end;
            if s0.is_finite() && e0.is_finite() && e0 >= s0 && len > 0 {
                let split_t = s0 + (e0 - s0) * ((len - tr) as f64 / len as f64);
                new_ends[i] = split_t;
                if i + 1 < n && new_starts[i + 1].is_finite() {
                    new_starts[i + 1] = new_starts[i + 1].min(split_t);
                }
            }
        }

        if tl == 0 && tr == 0 {
            // Untouched segment: preserve original text & whitespace byte-for-byte.
            kept_text[i] = text.as_str();
        } else if tl + tr < len {
            let kept_start = if tl == 0 { 0 } else { spans[tl].start };
            let kept_end = if tr == 0 {
                text.len()
            } else {
                spans[len - tr - 1].end
            };
            kept_text[i] = &text[kept_start..kept_end];
        }
    }

    // Reconstruct segments, dropping any emptied shell and coalescing adjacent
    // identical speakers without injecting bogus spaces into Cohere/CJK text.
    let reassignments_applied = validated_reassignments.len();
    let mut refined: Vec<TranscriptSegment> = Vec::with_capacity(n);
    for i in 0..n {
        let from_prev = if i > 0 { right_out[i - 1] } else { "" };
        let from_next = if i + 1 < n { left_out[i + 1] } else { "" };
        let touched =
            !from_prev.is_empty() || !from_next.is_empty() || take_left[i] > 0 || take_right[i] > 0;

        let text = if !touched {
            segments[i].text.clone()
        } else {
            let mut built = String::new();
            append_preserving_spacing(&mut built, from_prev);
            append_preserving_spacing(&mut built, kept_text[i]);
            append_preserving_spacing(&mut built, from_next);
            built
        };

        if text.trim().is_empty() && (touched || orig_spans[i].is_empty()) {
            // Only drop segments emptied by shifting (or originally empty shells
            // when edits are being reconstructed).
            if touched {
                continue;
            }
        }

        let speaker = post_speakers[i].clone();
        if let Some(prev) = refined
            .last_mut()
            .filter(|p| p.speaker.is_some() && p.speaker == speaker)
        {
            append_preserving_spacing(&mut prev.text, &text);
            if new_ends[i].is_finite() && prev.end.is_finite() {
                prev.end = prev.end.max(new_ends[i]);
            }
        } else {
            refined.push(TranscriptSegment {
                text,
                start: new_starts[i],
                end: new_ends[i],
                speaker,
                confidence: segments[i].confidence,
            });
        }
    }

    // Hard verbatim invariant gate: reject if even a single token differs or
    // bogus whitespace was injected into non-spaced scripts.
    if !verify_verbatim_text(segments, &refined) {
        return Err(SeamDecisionError::VerbatimViolation);
    }

    Ok(AppliedSeamDecisions {
        segments: refined,
        shifts_applied,
        reassignments_applied,
        shifts_clamped,
    })
}

/// Refine speaker turn seams and short `[Speaker unassigned]` spans using a local LLM
/// under a hard TPST (Text-Preserving Speaker Transfer) verbatim guarantee.
///
/// Never mutates or rewrites transcript words. On any LLM failure, timeout, malformed
/// response, out-of-bounds index, or verbatim violation, returns the original `segments`
/// untouched.
pub async fn refine_turn_seams(
    provider: &dyn AiProvider,
    segments: Vec<TranscriptSegment>,
    config: &SeamRefinementConfig,
) -> SeamRefinementResult {
    refine_turn_seams_cancellable(provider, segments, config, &CancellationToken::new()).await
}

/// Cancellable variant of [`refine_turn_seams`]. Checks `cancel` before each chunk
/// and races every local LLM call against both `cancel` and `config.request_timeout`.
pub async fn refine_turn_seams_cancellable(
    provider: &dyn AiProvider,
    segments: Vec<TranscriptSegment>,
    config: &SeamRefinementConfig,
    cancel: &CancellationToken,
) -> SeamRefinementResult {
    let segment_count = segments.len();
    if cancel.is_cancelled() {
        debug!(
            segment_count,
            outcome = "cancelled",
            "TPST seam refinement cancelled before start"
        );
        return SeamRefinementResult {
            segments,
            shifts_applied: 0,
            reassignments_applied: 0,
            shifts_clamped: 0,
            outcome: SeamRefinementOutcome::Cancelled,
        };
    }
    if config.model.trim().is_empty() || segment_count < 2 {
        debug!(
            segment_count,
            outcome = "skipped",
            "TPST seam refinement skipped"
        );
        return SeamRefinementResult {
            segments,
            shifts_applied: 0,
            reassignments_applied: 0,
            shifts_clamped: 0,
            outcome: SeamRefinementOutcome::Skipped,
        };
    }

    let candidate_boundaries: Vec<usize> = (0..segment_count - 1)
        .filter(|&i| {
            segments[i].speaker != segments[i + 1].speaker
                && !has_unspaced_cjk_segment(&segments[i].text)
                && !has_unspaced_cjk_segment(&segments[i + 1].text)
        })
        .collect();

    let existing_speakers: BTreeSet<&str> = segments
        .iter()
        .filter_map(|s| s.speaker.as_deref())
        .collect();

    let candidate_unassigned: Vec<usize> = if existing_speakers.is_empty() {
        Vec::new()
    } else {
        segments
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                let words = s.text.split_whitespace().count();
                (s.speaker.is_none() && words > 0 && words <= config.max_unassigned_span_words)
                    .then_some(i)
            })
            .collect()
    };

    if candidate_boundaries.is_empty() && candidate_unassigned.is_empty() {
        debug!(
            segment_count,
            outcome = "skipped",
            "TPST seam refinement skipped: no eligible seams"
        );
        return SeamRefinementResult {
            segments,
            shifts_applied: 0,
            reassignments_applied: 0,
            shifts_clamped: 0,
            outcome: SeamRefinementOutcome::Skipped,
        };
    }

    let max_shift = config.effective_max_shift();
    let chunk_size = config.effective_chunk_size();
    let system_prompt = build_seam_system_prompt(max_shift, &existing_speakers);

    let mut all_shifts: Vec<BoundaryShift> = Vec::new();
    let mut all_reassignments: Vec<UnassignedReassignment> = Vec::new();

    // Pack candidate boundaries + unassigned spans into bounded calls so every
    // local LLM request stays within `chunk_size` total items even on long recordings
    // with many short `[Speaker unassigned]` segments.
    let mut call_chunks: Vec<(&[usize], &[usize])> = Vec::new();
    let mut b_pos = 0usize;
    let mut u_pos = 0usize;
    while b_pos < candidate_boundaries.len() || u_pos < candidate_unassigned.len() {
        let b_take = (candidate_boundaries.len() - b_pos).min(chunk_size);
        let b_slice = &candidate_boundaries[b_pos..b_pos + b_take];
        b_pos += b_take;

        let remaining = chunk_size - b_take;
        let u_take = (candidate_unassigned.len() - u_pos).min(remaining);
        let u_slice = &candidate_unassigned[u_pos..u_pos + u_take];
        u_pos += u_take;

        call_chunks.push((b_slice, u_slice));
    }

    let request_timeout = config.effective_request_timeout();
    for (chunk_idx, &(boundary_chunk, unassigned_slice)) in call_chunks.iter().enumerate() {
        if cancel.is_cancelled() {
            debug!(
                segment_count,
                chunk_idx,
                outcome = "cancelled",
                "TPST seam refinement cancelled; keeping original segments"
            );
            return SeamRefinementResult {
                segments,
                shifts_applied: 0,
                reassignments_applied: 0,
                shifts_clamped: 0,
                outcome: SeamRefinementOutcome::Cancelled,
            };
        }
        let user_prompt = build_seam_user_prompt(&segments, boundary_chunk, unassigned_slice);

        let req = CompletionRequest {
            model: config.model.clone(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text(user_prompt),
                tool_calls: Vec::new(),
            }],
            temperature: Some(0.0),
            max_tokens: Some(MAX_REFINE_TOKENS),
            system_prompt: Some(system_prompt.clone()),
            reasoning_effort: Some(REASONING_EFFORT_DISABLE.to_owned()),
            timeout: Some(request_timeout),
        };

        let call = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                debug!(
                    segment_count,
                    chunk_idx,
                    outcome = "cancelled",
                    "TPST seam refinement cancelled mid-request; keeping original segments"
                );
                return SeamRefinementResult {
                    segments,
                    shifts_applied: 0,
                    reassignments_applied: 0,
                    shifts_clamped: 0,
                    outcome: SeamRefinementOutcome::Cancelled,
                };
            }
            res = tokio::time::timeout(request_timeout, provider.complete(req)) => res,
        };

        let response = match call {
            Ok(Ok(resp)) => resp,
            Ok(Err(AppError::Cancelled)) => {
                debug!(
                    segment_count,
                    chunk_idx,
                    outcome = "cancelled",
                    "TPST seam refinement cancelled by provider; keeping original segments"
                );
                return SeamRefinementResult {
                    segments,
                    shifts_applied: 0,
                    reassignments_applied: 0,
                    shifts_clamped: 0,
                    outcome: SeamRefinementOutcome::Cancelled,
                };
            }
            Ok(Err(err)) => {
                warn!(
                    segment_count,
                    chunk_idx,
                    error_kind = ai_error_category(&err),
                    outcome = "provider_error",
                    "TPST seam refinement provider call failed; keeping original segments"
                );
                return SeamRefinementResult {
                    segments,
                    shifts_applied: 0,
                    reassignments_applied: 0,
                    shifts_clamped: 0,
                    outcome: SeamRefinementOutcome::ProviderError,
                };
            }
            Err(_) => {
                warn!(
                    segment_count,
                    chunk_idx,
                    timeout_ms = request_timeout.as_millis() as u64,
                    outcome = "provider_error",
                    "TPST seam refinement timed out; keeping original segments"
                );
                return SeamRefinementResult {
                    segments,
                    shifts_applied: 0,
                    reassignments_applied: 0,
                    shifts_clamped: 0,
                    outcome: SeamRefinementOutcome::ProviderError,
                };
            }
        };

        let Some((chunk_shifts, chunk_reassignments)) = parse_seam_decisions(&response.content)
        else {
            warn!(
                segment_count,
                chunk_idx,
                outcome = "malformed_response",
                "TPST seam refinement response was not valid JSON; keeping original segments"
            );
            return SeamRefinementResult {
                segments,
                shifts_applied: 0,
                reassignments_applied: 0,
                shifts_clamped: 0,
                outcome: SeamRefinementOutcome::MalformedResponse,
            };
        };

        // Verify chunk scoping: every returned index must belong to the chunk we asked about.
        let boundary_allowed = chunk_shifts
            .iter()
            .all(|s| boundary_chunk.contains(&s.boundary_index));
        let reassign_allowed = chunk_reassignments
            .iter()
            .all(|r| unassigned_slice.contains(&r.segment_index));
        if !boundary_allowed || !reassign_allowed {
            warn!(
                segment_count,
                chunk_idx,
                outcome = "invalid_decision",
                "TPST seam refinement referenced index outside requested chunk; keeping original segments"
            );
            return SeamRefinementResult {
                segments,
                shifts_applied: 0,
                reassignments_applied: 0,
                shifts_clamped: 0,
                outcome: SeamRefinementOutcome::InvalidDecision,
            };
        }

        all_shifts.extend(chunk_shifts);
        all_reassignments.extend(chunk_reassignments);
    }

    match apply_seam_decisions(
        &segments,
        &all_shifts,
        &all_reassignments,
        max_shift,
        config.max_unassigned_span_words,
    ) {
        Ok(applied) => {
            let outcome = if applied.shifts_applied == 0 && applied.reassignments_applied == 0 {
                SeamRefinementOutcome::NoChanges
            } else {
                SeamRefinementOutcome::Applied
            };
            info!(
                segment_count,
                candidate_boundaries = candidate_boundaries.len(),
                shifts_applied = applied.shifts_applied,
                reassignments_applied = applied.reassignments_applied,
                shifts_clamped = applied.shifts_clamped,
                outcome = seam_outcome_label(outcome),
                "TPST seam refinement complete"
            );
            SeamRefinementResult {
                segments: applied.segments,
                shifts_applied: applied.shifts_applied,
                reassignments_applied: applied.reassignments_applied,
                shifts_clamped: applied.shifts_clamped,
                outcome,
            }
        }
        Err(err) => {
            let outcome = match err {
                SeamDecisionError::VerbatimViolation => SeamRefinementOutcome::VerbatimViolation,
                _ => SeamRefinementOutcome::InvalidDecision,
            };
            warn!(
                segment_count,
                decision_error = seam_decision_error_label(err),
                outcome = seam_outcome_label(outcome),
                "TPST seam refinement rejected decisions; keeping original segments"
            );
            SeamRefinementResult {
                segments,
                shifts_applied: 0,
                reassignments_applied: 0,
                shifts_clamped: 0,
                outcome,
            }
        }
    }
}

fn build_seam_system_prompt(max_shift: usize, existing_speakers: &BTreeSet<&str>) -> String {
    let speakers_list: Vec<&str> = existing_speakers.iter().copied().collect();
    let speakers_joined = if speakers_list.is_empty() {
        "none".to_owned()
    } else {
        speakers_list.join(", ")
    };
    format!(
        "You are a clinical transcript speaker-boundary checker.\n\
         NEVER rewrite, edit, summarize, or repeat transcript text.\n\
         Return ONLY valid JSON — no prose, no markdown explanation.\n\
         \n\
         Allowed JSON format (either a JSON array of shift objects or an object with \"shifts\" and \"reassignments\"):\n\
         {{\"shifts\": [{{\"boundary_index\": 0, \"shift_words\": -1}}], \"reassignments\": [{{\"segment_index\": 2, \"speaker\": \"Speaker 1\"}}]}}\n\
         \n\
         Rules:\n\
         1. For a boundary between left segment i and right segment i+1:\n\
            - \"shift_words\": negative (-1 to -{max_shift}) pulls that many leading words from right segment i+1 to the end of left segment i.\n\
            - \"shift_words\": positive (1 to {max_shift}) pushes that many trailing words from left segment i to the start of right segment i+1.\n\
            - Omit boundaries that are already clean (or use 0). Never exceed |{max_shift}| words.\n\
         2. Only include \"reassignments\" for listed {SPEAKER_UNASSIGNED_MARKER} segments when the surrounding context makes the speaker obvious.\n\
            The \"speaker\" MUST be one of the existing labels: [{speakers_joined}].\n\
         3. If no changes are needed, return [] or {{\"shifts\": [], \"reassignments\": []}}."
    )
}

fn format_prompt_speaker(speaker: Option<&str>) -> String {
    match speaker {
        Some(spk) => format!("[{spk}]"),
        None => SPEAKER_UNASSIGNED_MARKER.to_owned(),
    }
}

fn build_seam_user_prompt(
    segments: &[TranscriptSegment],
    boundaries: &[usize],
    unassigned: &[usize],
) -> String {
    let mut out = String::new();
    if !boundaries.is_empty() {
        out.push_str("Candidate boundaries:\n");
        for &b in boundaries {
            let left_spk = format_prompt_speaker(segments[b].speaker.as_deref());
            let right_spk = format_prompt_speaker(segments[b + 1].speaker.as_deref());
            let left_tail = tail_words(&segments[b].text, SEAM_CONTEXT_WORDS);
            let right_head = head_words(&segments[b + 1].text, SEAM_CONTEXT_WORDS);
            out.push_str(&format!(
                "- boundary_index={b}: {left_spk} \"...{left_tail}\" || {right_spk} \"{right_head}...\"\n"
            ));
        }
    }
    if !unassigned.is_empty() {
        out.push_str(&format!("\nShort {SPEAKER_UNASSIGNED_MARKER} segments:\n"));
        for &idx in unassigned {
            let prev_ctx = idx
                .checked_sub(1)
                .map(|p| {
                    let spk = format_prompt_speaker(segments[p].speaker.as_deref());
                    format!(
                        "{spk} \"{}\"",
                        tail_words(&segments[p].text, SEAM_CONTEXT_WORDS)
                    )
                })
                .unwrap_or_else(|| "(start)".to_owned());
            let next_ctx = segments
                .get(idx + 1)
                .map(|n| {
                    let spk = format_prompt_speaker(n.speaker.as_deref());
                    format!("{spk} \"{}\"", head_words(&n.text, SEAM_CONTEXT_WORDS))
                })
                .unwrap_or_else(|| "(end)".to_owned());
            out.push_str(&format!(
                "- segment_index={idx}: prev={prev_ctx} | unassigned=\"{}\" | next={next_ctx}\n",
                segments[idx].text.trim()
            ));
        }
    }
    out
}

fn head_words(text: &str, count: usize) -> String {
    text.split_whitespace()
        .take(count)
        .collect::<Vec<_>>()
        .join(" ")
}

fn tail_words(text: &str, count: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let start = words.len().saturating_sub(count);
    words[start..].join(" ")
}

// ============================================================================
// Feature B: Conservative Clinical Role Tagging
// ============================================================================

/// Configuration for [`infer_clinical_roles`] / [`infer_clinical_roles_cancellable`].
#[derive(Debug, Clone)]
pub struct RoleTaggingConfig {
    /// Local LLM model identifier (e.g. `"qwen3:8b"`). Must be non-empty.
    pub model: String,
    /// Maximum number of attributed transcript segments included in the prompt excerpt.
    pub max_excerpt_segments: usize,
    /// Maximum characters of transcript excerpt sent to the local LLM.
    pub max_excerpt_chars: usize,
    /// Explicit per-request timeout applied to the role-tagging LLM call.
    pub request_timeout: Duration,
}

impl RoleTaggingConfig {
    /// Create a default configuration targeting the specified local model.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            max_excerpt_segments: DEFAULT_MAX_EXCERPT_SEGMENTS,
            max_excerpt_chars: DEFAULT_MAX_EXCERPT_CHARS,
            request_timeout: DEFAULT_REFINE_REQUEST_TIMEOUT,
        }
    }

    fn effective_request_timeout(&self) -> Duration {
        if self.request_timeout.is_zero() {
            DEFAULT_REFINE_REQUEST_TIMEOUT
        } else {
            self.request_timeout
        }
    }
}

/// High-level, PHI-free outcome of [`infer_clinical_roles`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleTaggingOutcome {
    /// High-confidence distinct clinical roles (`Clinician` / `Patient`) applied.
    Applied,
    /// Empty model ID or fewer than 2 distinct speakers; skipped without LLM call.
    Skipped,
    /// Model reported `medium` or `low` confidence; abstained, neutral labels kept.
    LowConfidence,
    /// Roles were ambiguous, duplicated (e.g. two Clinicians), or incomplete; abstained.
    AmbiguousRoles,
    /// Output contained a disallowed role label, unknown speaker key, or invalid confidence.
    InvalidResponse,
    /// LLM output could not be parsed as valid JSON; abstained.
    MalformedResponse,
    /// Local LLM provider failed or timed out; abstained.
    ProviderError,
    /// Role tagging was cancelled via `CancellationToken`; neutral labels kept.
    Cancelled,
}

/// Result of [`infer_clinical_roles`].
#[derive(Debug, Clone)]
pub struct RoleTaggingResult {
    /// Segments with clinical role labels if accepted, or original `"Speaker N"` labels untouched.
    pub segments: Vec<TranscriptSegment>,
    /// Applied speaker mapping (`"Speaker 1"` -> `"Clinician"`, etc.), empty on abstention.
    pub role_map: HashMap<String, String>,
    /// PHI-free outcome classification.
    pub outcome: RoleTaggingOutcome,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoleResponse {
    roles: HashMap<String, String>,
    confidence: String,
}

/// Conservatively infer clinical roles (`"Clinician"` / `"Patient"`) for neutral
/// `"Speaker N"` labels using a local LLM.
///
/// Strict anti-fabrication rules:
/// - Relabels ONLY when `confidence == "high"`.
/// - Every mapped role MUST be in the closed allowlist (`"Clinician"`, `"Patient"`, or
///   `"Unknown"` for explicit abstention).
/// - Concrete roles MUST be strictly distinct (exactly one `"Clinician"` and one `"Patient"`
///   — never two Clinicians or two Patients).
/// - On any ambiguity, lower confidence, malformed JSON, disallowed label, or provider error,
///   returns the original segments and neutral `"Speaker N"` labels untouched.
pub async fn infer_clinical_roles(
    provider: &dyn AiProvider,
    segments: Vec<TranscriptSegment>,
    config: &RoleTaggingConfig,
) -> RoleTaggingResult {
    infer_clinical_roles_cancellable(provider, segments, config, &CancellationToken::new()).await
}

/// Cancellable variant of [`infer_clinical_roles`]. Races the local LLM call
/// against both `cancel` and `config.request_timeout`.
pub async fn infer_clinical_roles_cancellable(
    provider: &dyn AiProvider,
    segments: Vec<TranscriptSegment>,
    config: &RoleTaggingConfig,
    cancel: &CancellationToken,
) -> RoleTaggingResult {
    let segment_count = segments.len();
    if cancel.is_cancelled() {
        debug!(
            segment_count,
            outcome = "cancelled",
            "Clinical role tagging cancelled before start"
        );
        return RoleTaggingResult {
            segments,
            role_map: HashMap::new(),
            outcome: RoleTaggingOutcome::Cancelled,
        };
    }
    if config.model.trim().is_empty() {
        debug!(
            segment_count,
            speaker_count = 0usize,
            outcome = "skipped",
            "Clinical role tagging skipped"
        );
        return RoleTaggingResult {
            segments,
            role_map: HashMap::new(),
            outcome: RoleTaggingOutcome::Skipped,
        };
    }

    let (excerpt, distinct_speakers) = build_role_excerpt(
        &segments,
        config.max_excerpt_segments.max(2),
        config.max_excerpt_chars.max(256),
    );
    let speaker_count = distinct_speakers.len();

    if speaker_count < 2 {
        debug!(
            segment_count,
            speaker_count,
            outcome = "skipped",
            "Clinical role tagging skipped"
        );
        return RoleTaggingResult {
            segments,
            role_map: HashMap::new(),
            outcome: RoleTaggingOutcome::Skipped,
        };
    }

    let speakers_list: Vec<&str> = distinct_speakers.iter().map(String::as_str).collect();
    let system_prompt = build_role_system_prompt(&speakers_list);
    let request_timeout = config.effective_request_timeout();

    let req = CompletionRequest {
        model: config.model.clone(),
        messages: vec![Message {
            role: Role::User,
            content: MessageContent::Text(excerpt),
            tool_calls: Vec::new(),
        }],
        temperature: Some(0.0),
        max_tokens: Some(MAX_REFINE_TOKENS),
        system_prompt: Some(system_prompt),
        reasoning_effort: Some(REASONING_EFFORT_DISABLE.to_owned()),
        timeout: Some(request_timeout),
    };

    let call = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            debug!(
                segment_count,
                speaker_count,
                outcome = "cancelled",
                "Clinical role tagging cancelled mid-request; keeping neutral speaker labels"
            );
            return RoleTaggingResult {
                segments,
                role_map: HashMap::new(),
                outcome: RoleTaggingOutcome::Cancelled,
            };
        }
        res = tokio::time::timeout(request_timeout, provider.complete(req)) => res,
    };

    let response = match call {
        Ok(Ok(resp)) => resp,
        Ok(Err(AppError::Cancelled)) => {
            debug!(
                segment_count,
                speaker_count,
                outcome = "cancelled",
                "Clinical role tagging cancelled by provider; keeping neutral speaker labels"
            );
            return RoleTaggingResult {
                segments,
                role_map: HashMap::new(),
                outcome: RoleTaggingOutcome::Cancelled,
            };
        }
        Ok(Err(err)) => {
            warn!(
                segment_count,
                speaker_count,
                error_kind = ai_error_category(&err),
                outcome = "provider_error",
                "Clinical role tagging provider call failed; keeping neutral speaker labels"
            );
            return RoleTaggingResult {
                segments,
                role_map: HashMap::new(),
                outcome: RoleTaggingOutcome::ProviderError,
            };
        }
        Err(_) => {
            warn!(
                segment_count,
                speaker_count,
                timeout_ms = request_timeout.as_millis() as u64,
                outcome = "provider_error",
                "Clinical role tagging timed out; keeping neutral speaker labels"
            );
            return RoleTaggingResult {
                segments,
                role_map: HashMap::new(),
                outcome: RoleTaggingOutcome::ProviderError,
            };
        }
    };

    let Some(json_slice) = extract_json_payload(&response.content) else {
        warn!(
            segment_count,
            speaker_count,
            outcome = "malformed_response",
            "Clinical role tagging response was not valid JSON; keeping neutral speaker labels"
        );
        return RoleTaggingResult {
            segments,
            role_map: HashMap::new(),
            outcome: RoleTaggingOutcome::MalformedResponse,
        };
    };

    let parsed: RawRoleResponse = match serde_json::from_str(json_slice) {
        Ok(p) => p,
        Err(_) => {
            warn!(
                segment_count,
                speaker_count,
                outcome = "malformed_response",
                "Clinical role tagging JSON failed schema validation; keeping neutral speaker labels"
            );
            return RoleTaggingResult {
                segments,
                role_map: HashMap::new(),
                outcome: RoleTaggingOutcome::MalformedResponse,
            };
        }
    };

    match validate_role_response(&parsed, &distinct_speakers) {
        Ok(role_map) => {
            let mut relabeled_segments = 0usize;
            let mut updated = segments;
            for seg in &mut updated {
                if let Some(spk) = seg.speaker.as_deref()
                    && let Some(new_role) = role_map.get(spk)
                {
                    seg.speaker = Some(new_role.clone());
                    relabeled_segments += 1;
                }
            }
            info!(
                segment_count,
                speaker_count,
                mapped_speakers = role_map.len(),
                relabeled_segments,
                outcome = "applied",
                "Clinical role tagging applied"
            );
            RoleTaggingResult {
                segments: updated,
                role_map,
                outcome: RoleTaggingOutcome::Applied,
            }
        }
        Err(outcome) => {
            info!(
                segment_count,
                speaker_count,
                outcome = role_outcome_label(outcome),
                "Clinical role tagging abstained; keeping neutral speaker labels"
            );
            RoleTaggingResult {
                segments,
                role_map: HashMap::new(),
                outcome,
            }
        }
    }
}

fn validate_role_response(
    parsed: &RawRoleResponse,
    distinct_speakers: &BTreeSet<String>,
) -> Result<HashMap<String, String>, RoleTaggingOutcome> {
    let confidence = parsed.confidence.trim().to_ascii_lowercase();
    match confidence.as_str() {
        "high" => {}
        "medium" | "low" => return Err(RoleTaggingOutcome::LowConfidence),
        _ => return Err(RoleTaggingOutcome::InvalidResponse),
    }

    if parsed.roles.is_empty() {
        return Err(RoleTaggingOutcome::AmbiguousRoles);
    }

    let mut concrete_map: HashMap<String, String> = HashMap::new();
    let mut clinician_count = 0usize;
    let mut patient_count = 0usize;

    for (speaker_key, raw_role) in &parsed.roles {
        if !distinct_speakers.contains(speaker_key) {
            return Err(RoleTaggingOutcome::InvalidResponse);
        }
        match raw_role.trim() {
            CLINICAL_ROLE_CLINICIAN => {
                clinician_count += 1;
                concrete_map.insert(speaker_key.clone(), CLINICAL_ROLE_CLINICIAN.to_owned());
            }
            CLINICAL_ROLE_PATIENT => {
                patient_count += 1;
                concrete_map.insert(speaker_key.clone(), CLINICAL_ROLE_PATIENT.to_owned());
            }
            CLINICAL_ROLE_UNKNOWN => {
                // Explicit abstention for this speaker (keeps neutral `"Speaker N"`).
            }
            _ => {
                // Strict allowlist: reject `"Doctor"`, `"Nurse"`, names, etc.
                return Err(RoleTaggingOutcome::InvalidResponse);
            }
        }
    }

    // Strict distinctness & non-ambiguity: must have exactly 1 Clinician and 1 Patient.
    if clinician_count != 1 || patient_count != 1 {
        return Err(RoleTaggingOutcome::AmbiguousRoles);
    }

    Ok(concrete_map)
}

fn build_role_system_prompt(speakers: &[&str]) -> String {
    let speakers_joined = speakers.join(", ");
    format!(
        "You classify speaker roles in a clinical encounter transcript.\n\
         Return ONLY valid JSON with this exact schema — no prose, no markdown explanation:\n\
         {{\"roles\": {{\"Speaker 1\": \"Clinician\", \"Speaker 2\": \"Patient\"}}, \"confidence\": \"high\"}}\n\
         \n\
         Strict rules:\n\
         1. Keys in \"roles\" MUST come strictly from: [{speakers_joined}].\n\
         2. Values in \"roles\" MUST be strictly one of: \"Clinician\", \"Patient\", or \"Unknown\".\n\
         3. \"confidence\" MUST be strictly one of: \"high\", \"medium\", or \"low\".\n\
         4. Only output \"high\" when conversational cues clearly distinguish the Clinician (takes history, asks diagnostic questions, examines, counsels/prescribes) from the Patient (describes own symptoms, answers clinical questions).\n\
         5. If roles are unclear, could be two clinicians, or the excerpt is too brief/ambiguous, set \"confidence\": \"low\" and use \"Unknown\"."
    )
}

/// Build a bounded chronological role-tagging excerpt stratified across all
/// non-empty speakers (seeding the earliest non-empty turn of each distinct
/// speaker first before filling remaining budget chronologically) and return
/// both the excerpt text and the exact set of speakers included in it.
fn build_role_excerpt(
    segments: &[TranscriptSegment],
    max_segments: usize,
    max_chars: usize,
) -> (String, BTreeSet<String>) {
    let attributed: Vec<(usize, &str, String)> = segments
        .iter()
        .enumerate()
        .filter_map(|(idx, s)| {
            let spk = s.speaker.as_deref()?;
            let trimmed = s.text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let line = format!("{spk}: {trimmed}\n");
            Some((idx, spk, line))
        })
        .collect();

    if attributed.is_empty() {
        return (String::new(), BTreeSet::new());
    }

    let mut chosen = vec![false; attributed.len()];
    let mut chosen_count = 0usize;
    let mut chars_used = 0usize;
    let mut seen_speakers: HashSet<&str> = HashSet::new();

    // Pass 1: seed the earliest non-empty turn for each distinct speaker so
    // late-speaking participants are represented even after a long opening monologue.
    for (pos, (_, spk, line)) in attributed.iter().enumerate() {
        if chosen_count >= max_segments {
            break;
        }
        if !seen_speakers.insert(*spk) {
            continue;
        }
        let line_chars = line.chars().count();
        if chars_used + line_chars <= max_chars {
            chosen[pos] = true;
            chosen_count += 1;
            chars_used += line_chars;
        }
    }

    // Pass 2: fill remaining segment/character budget chronologically.
    for (pos, (_, _, line)) in attributed.iter().enumerate() {
        if chosen_count >= max_segments {
            break;
        }
        if chosen[pos] {
            continue;
        }
        let line_chars = line.chars().count();
        if chars_used + line_chars <= max_chars {
            chosen[pos] = true;
            chosen_count += 1;
            chars_used += line_chars;
        }
    }

    let mut out = String::new();
    let mut included_speakers: BTreeSet<String> = BTreeSet::new();

    if chosen_count == 0 {
        // Fallback when even the very first line exceeds `max_chars`: include a
        // bounded UTF-8 prefix of the first non-empty attributed turn.
        let (_, spk, line) = &attributed[0];
        let prefix: String = line.chars().take(max_chars).collect();
        out.push_str(&prefix);
        included_speakers.insert((*spk).to_owned());
        return (out, included_speakers);
    }

    for (pos, (_, spk, line)) in attributed.iter().enumerate() {
        if chosen[pos] {
            out.push_str(line);
            included_speakers.insert((*spk).to_owned());
        }
    }

    (out, included_speakers)
}

// ============================================================================
// Shared JSON Extraction & PHI-Free Log Helpers
// ============================================================================

/// Scan from `start` (`b'{'` or `b'['`) for the matching balanced closing
/// delimiter while respecting JSON strings and escape sequences.
fn scan_balanced_json(s: &str, start: usize) -> Option<&str> {
    let bytes = s.as_bytes();
    let open = *bytes.get(start)?;
    let close = match open {
        b'{' => b'}',
        b'[' => b']',
        _ => return None,
    };

    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;

    for (offset, &b) in bytes[start..].iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            c if c == open => depth += 1,
            c if c == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&s[start..=start + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Extract a valid JSON object (`{...}`) or array (`[...]`) from an LLM response
/// that may wrap JSON in `<think>...</think>` blocks, markdown code fences,
/// bracketed preambles (e.g. `[Note: ...] {...}`), or trailing text/second blocks
/// (e.g. `{"a":1} text {"b":2}`).
fn extract_json_payload(raw: &str) -> Option<&str> {
    let mut s = raw.trim();

    // Strip leading `<think>...</think>` block if a thinking model emitted one.
    while let Some(rest) = s.strip_prefix("<think>") {
        let end_tag = rest.find("</think>")?;
        s = rest[end_tag + "</think>".len()..].trim();
    }

    // Strip markdown code fence if the entire body is fenced.
    if let Some(after_ticks) = s.strip_prefix("```") {
        let after_lang = after_ticks
            .find('\n')
            .map(|idx| &after_ticks[idx + 1..])
            .unwrap_or(after_ticks);
        if let Some(close_idx) = after_lang.rfind("```") {
            s = after_lang[..close_idx].trim();
        }
    }

    // Iterate candidate `{` / `[` starts, balanced-scanning each and returning
    // the first balanced slice that parses as valid JSON. This avoids accepting
    // `{"a":1} text {"b":2}` whole AND skips bracketed prose like `[Note: ...]`.
    for (idx, b) in s.bytes().enumerate() {
        if b != b'{' && b != b'[' {
            continue;
        }
        if let Some(candidate) = scan_balanced_json(s, idx)
            && serde_json::from_str::<serde_json::Value>(candidate).is_ok()
        {
            return Some(candidate);
        }
    }
    None
}

/// Static PHI-free error category for [`AppError`] so error messages never leak into logs.
fn ai_error_category(err: &AppError) -> &'static str {
    match err {
        AppError::EndpointOffline { .. } => "endpoint_offline",
        AppError::AiProvider { .. } => "ai_provider",
        AppError::Cancelled => "cancelled",
        _ => "other_error",
    }
}

fn seam_outcome_label(outcome: SeamRefinementOutcome) -> &'static str {
    match outcome {
        SeamRefinementOutcome::Applied => "applied",
        SeamRefinementOutcome::NoChanges => "no_changes",
        SeamRefinementOutcome::Skipped => "skipped",
        SeamRefinementOutcome::ProviderError => "provider_error",
        SeamRefinementOutcome::Cancelled => "cancelled",
        SeamRefinementOutcome::MalformedResponse => "malformed_response",
        SeamRefinementOutcome::InvalidDecision => "invalid_decision",
        SeamRefinementOutcome::VerbatimViolation => "verbatim_violation",
    }
}

fn seam_decision_error_label(err: SeamDecisionError) -> &'static str {
    match err {
        SeamDecisionError::OutOfBoundsBoundary => "out_of_bounds_boundary",
        SeamDecisionError::SameSpeakerBoundary => "same_speaker_boundary",
        SeamDecisionError::DuplicateBoundary => "duplicate_boundary",
        SeamDecisionError::OverlappingShift => "overlapping_shift",
        SeamDecisionError::ConflictingReassignmentShift => "conflicting_reassignment_shift",
        SeamDecisionError::NonSpacedScriptShift => "non_spaced_script_shift",
        SeamDecisionError::OutOfBoundsSegment => "out_of_bounds_segment",
        SeamDecisionError::DuplicateSegment => "duplicate_segment",
        SeamDecisionError::SegmentAlreadyAssigned => "segment_already_assigned",
        SeamDecisionError::UnassignedSpanTooLong => "unassigned_span_too_long",
        SeamDecisionError::UnknownSpeakerLabel => "unknown_speaker_label",
        SeamDecisionError::VerbatimViolation => "verbatim_violation",
    }
}

fn role_outcome_label(outcome: RoleTaggingOutcome) -> &'static str {
    match outcome {
        RoleTaggingOutcome::Applied => "applied",
        RoleTaggingOutcome::Skipped => "skipped",
        RoleTaggingOutcome::LowConfidence => "low_confidence",
        RoleTaggingOutcome::AmbiguousRoles => "ambiguous_roles",
        RoleTaggingOutcome::InvalidResponse => "invalid_response",
        RoleTaggingOutcome::MalformedResponse => "malformed_response",
        RoleTaggingOutcome::ProviderError => "provider_error",
        RoleTaggingOutcome::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures_core::Stream;
    use medical_core::error::AppResult;
    use medical_core::types::{
        CompletionResponse, ModelInfo, StreamChunk, ToolCompletionResponse, ToolDef, UsageInfo,
    };

    /// Local mock `AiProvider` returning a scripted response or error.
    struct MockAiProvider {
        response: Result<String, String>,
    }

    impl MockAiProvider {
        fn ok(content: impl Into<String>) -> Self {
            Self {
                response: Ok(content.into()),
            }
        }

        fn err(msg: impl Into<String>) -> Self {
            Self {
                response: Err(msg.into()),
            }
        }
    }

    #[async_trait]
    impl AiProvider for MockAiProvider {
        fn name(&self) -> &str {
            "mock-local"
        }

        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(Vec::new())
        }

        async fn complete(&self, request: CompletionRequest) -> AppResult<CompletionResponse> {
            assert_eq!(
                request.reasoning_effort.as_deref(),
                Some(REASONING_EFFORT_DISABLE),
                "refinement requests must disable thinking phase"
            );
            assert_eq!(request.temperature, Some(0.0));
            match &self.response {
                Ok(content) => Ok(CompletionResponse {
                    content: content.clone(),
                    model: request.model,
                    usage: UsageInfo::default(),
                    tool_calls: Vec::new(),
                    finish_reason: None,
                }),
                Err(e) => Err(AppError::ai_provider(e.clone())),
            }
        }

        async fn complete_stream(
            &self,
            _request: CompletionRequest,
        ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
            Err(AppError::ai_provider("streaming not used in tests"))
        }

        async fn complete_with_tools(
            &self,
            _request: CompletionRequest,
            _tools: Vec<ToolDef>,
        ) -> AppResult<ToolCompletionResponse> {
            Err(AppError::ai_provider("tools not used in tests"))
        }
    }

    fn seg(speaker: Option<&str>, text: &str, start: f64, end: f64) -> TranscriptSegment {
        TranscriptSegment {
            text: text.to_owned(),
            start,
            end,
            speaker: speaker.map(str::to_owned),
            confidence: None,
        }
    }

    #[test]
    fn verify_verbatim_text_detects_any_added_deleted_or_altered_word() {
        let a = vec![
            seg(Some("Speaker 1"), "Any chest", 0.0, 1.0),
            seg(Some("Speaker 2"), "pain? No, none.", 1.0, 2.5),
        ];
        let moved = vec![
            seg(Some("Speaker 1"), "Any chest pain?", 0.0, 1.4),
            seg(Some("Speaker 2"), "No, none.", 1.4, 2.5),
        ];
        assert!(verify_verbatim_text(&a, &moved));

        let altered = vec![
            seg(Some("Speaker 1"), "Any chest discomfort?", 0.0, 1.4),
            seg(Some("Speaker 2"), "No, none.", 1.4, 2.5),
        ];
        assert!(!verify_verbatim_text(&a, &altered));

        let dropped = vec![
            seg(Some("Speaker 1"), "Any chest pain?", 0.0, 1.4),
            seg(Some("Speaker 2"), "No,", 1.4, 2.5),
        ];
        assert!(!verify_verbatim_text(&a, &dropped));
    }

    #[tokio::test]
    async fn refine_turn_seams_applies_valid_boundary_shift_preserving_verbatim_text() {
        let input = vec![
            seg(Some("Speaker 1"), "Any chest", 0.0, 1.0),
            seg(Some("Speaker 2"), "pain? No, none at all.", 1.0, 3.0),
        ];
        // Pull `"pain?"` (-1 word) left into Speaker 1.
        let mock = MockAiProvider::ok(r#"[{"boundary_index": 0, "shift_words": -1}]"#);
        let cfg = SeamRefinementConfig::new("qwen3:8b");

        let res = refine_turn_seams(&mock, input.clone(), &cfg).await;
        assert_eq!(res.outcome, SeamRefinementOutcome::Applied);
        assert_eq!(res.shifts_applied, 1);
        assert_eq!(res.shifts_clamped, 0);
        assert_eq!(res.segments.len(), 2);
        assert_eq!(res.segments[0].text, "Any chest pain?");
        assert_eq!(res.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(res.segments[1].text, "No, none at all.");
        assert_eq!(res.segments[1].speaker.as_deref(), Some("Speaker 2"));
        assert!(verify_verbatim_text(&input, &res.segments));
    }

    #[tokio::test]
    async fn refine_turn_seams_reassigns_short_unassigned_span_and_coalesces() {
        let input = vec![
            seg(Some("Speaker 1"), "Take 500 mg", 0.0, 1.0),
            seg(None, "twice daily", 1.0, 1.6),
            seg(Some("Speaker 1"), "with food.", 1.6, 2.4),
            seg(Some("Speaker 2"), "Okay, got it.", 2.5, 3.5),
        ];
        let mock = MockAiProvider::ok(
            r#"```json
{"shifts": [], "reassignments": [{"segment_index": 1, "speaker": "Speaker 1"}]}
```"#,
        );
        let cfg = SeamRefinementConfig::new("qwen3:8b");

        let res = refine_turn_seams(&mock, input.clone(), &cfg).await;
        assert_eq!(res.outcome, SeamRefinementOutcome::Applied);
        assert_eq!(res.reassignments_applied, 1);
        assert_eq!(res.segments.len(), 2);
        assert_eq!(res.segments[0].text, "Take 500 mg twice daily with food.");
        assert_eq!(res.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(res.segments[1].text, "Okay, got it.");
        assert_eq!(res.segments[1].speaker.as_deref(), Some("Speaker 2"));
        assert!(verify_verbatim_text(&input, &res.segments));
    }

    #[tokio::test]
    async fn refine_turn_seams_rejects_malformed_or_hallucinated_llm_output_with_zero_mutation() {
        let input = vec![
            seg(Some("Speaker 1"), "Any chest pain?", 0.0, 1.0),
            seg(Some("Speaker 2"), "No.", 1.0, 1.5),
        ];
        let cfg = SeamRefinementConfig::new("qwen3:8b");

        for bad_output in [
            "Sorry, here is the rewritten transcript: Speaker 1: Any chest pain?",
            r#"[{"text": "Patient denies chest pain."}]"#,
            r#"{"shifts": [{"boundary_index": 0, "shift_words": -1, "rewritten": "nope"}]}"#,
            "{not valid json",
        ] {
            let mock = MockAiProvider::ok(bad_output);
            let res = refine_turn_seams(&mock, input.clone(), &cfg).await;
            assert_eq!(
                res.outcome,
                SeamRefinementOutcome::MalformedResponse,
                "expected MalformedResponse for {bad_output}"
            );
            assert_eq!(res.shifts_applied, 0);
            assert_eq!(res.segments.len(), input.len());
            assert_eq!(res.segments[0].text, input[0].text);
            assert_eq!(res.segments[1].text, input[1].text);
            assert_eq!(res.segments[0].speaker, input[0].speaker);
            assert_eq!(res.segments[1].speaker, input[1].speaker);
        }
    }

    #[tokio::test]
    async fn refine_turn_seams_clamps_excessive_shift_and_rejects_out_of_bounds_index() {
        let input = vec![
            seg(Some("Speaker 1"), "one two three four five six", 0.0, 3.0),
            seg(Some("Speaker 2"), "seven eight nine ten", 3.0, 5.0),
        ];
        let cfg = SeamRefinementConfig::new("qwen3:8b");

        // Excessively large shift (`+9`) is clamped to `+3` (`MAX_BOUNDARY_SHIFT_WORDS`),
        // preserving verbatim text losslessly.
        let mock_clamp = MockAiProvider::ok(r#"[{"boundary_index": 0, "shift_words": 9}]"#);
        let res_clamped = refine_turn_seams(&mock_clamp, input.clone(), &cfg).await;
        assert_eq!(res_clamped.outcome, SeamRefinementOutcome::Applied);
        assert_eq!(res_clamped.shifts_applied, 1);
        assert_eq!(res_clamped.shifts_clamped, 1);
        assert_eq!(res_clamped.segments[0].text, "one two three");
        assert_eq!(
            res_clamped.segments[1].text,
            "four five six seven eight nine ten"
        );
        assert!(verify_verbatim_text(&input, &res_clamped.segments));

        // Out-of-bounds `boundary_index` is rejected with zero mutation.
        let mock_oob = MockAiProvider::ok(r#"[{"boundary_index": 5, "shift_words": -1}]"#);
        let res_oob = refine_turn_seams(&mock_oob, input.clone(), &cfg).await;
        assert_eq!(res_oob.outcome, SeamRefinementOutcome::InvalidDecision);
        assert_eq!(res_oob.shifts_applied, 0);
        assert_eq!(res_oob.segments[0].text, input[0].text);
        assert_eq!(res_oob.segments[1].text, input[1].text);

        // Invented speaker label on reassignment is rejected with zero mutation.
        let input_unassigned = vec![
            seg(Some("Speaker 1"), "Take this daily.", 0.0, 1.0),
            seg(None, "Okay.", 1.0, 1.4),
        ];
        let mock_invented = MockAiProvider::ok(
            r#"{"shifts": [], "reassignments": [{"segment_index": 1, "speaker": "Dr. Smith"}]}"#,
        );
        let res_invented = refine_turn_seams(&mock_invented, input_unassigned.clone(), &cfg).await;
        assert_eq!(res_invented.outcome, SeamRefinementOutcome::InvalidDecision);
        assert!(res_invented.segments[1].speaker.is_none());
    }

    #[tokio::test]
    async fn refine_turn_seams_degrades_cleanly_on_provider_error() {
        let input = vec![
            seg(Some("Speaker 1"), "Any fever?", 0.0, 1.0),
            seg(Some("Speaker 2"), "No.", 1.0, 1.5),
        ];
        let mock = MockAiProvider::err("ollama offline");
        let cfg = SeamRefinementConfig::new("qwen3:8b");

        let res = refine_turn_seams(&mock, input.clone(), &cfg).await;
        assert_eq!(res.outcome, SeamRefinementOutcome::ProviderError);
        assert_eq!(res.segments[0].text, input[0].text);
        assert_eq!(res.segments[1].text, input[1].text);
    }

    #[tokio::test]
    async fn infer_clinical_roles_applies_high_confidence_distinct_clinician_patient_mapping() {
        let input = vec![
            seg(
                Some("Speaker 1"),
                "What brings you in today? Any chest pain or shortness of breath?",
                0.0,
                4.0,
            ),
            seg(
                Some("Speaker 2"),
                "My knee has been aching since last Tuesday when I ran.",
                4.1,
                8.0,
            ),
            seg(
                Some("Speaker 1"),
                "Let me examine the joint and check your range of motion.",
                8.2,
                11.5,
            ),
        ];
        let mock = MockAiProvider::ok(
            r#"{"roles": {"Speaker 1": "Clinician", "Speaker 2": "Patient"}, "confidence": "high"}"#,
        );
        let cfg = RoleTaggingConfig::new("qwen3:8b");

        let res = infer_clinical_roles(&mock, input.clone(), &cfg).await;
        assert_eq!(res.outcome, RoleTaggingOutcome::Applied);
        assert_eq!(
            res.role_map.get("Speaker 1").map(String::as_str),
            Some("Clinician")
        );
        assert_eq!(
            res.role_map.get("Speaker 2").map(String::as_str),
            Some("Patient")
        );
        assert_eq!(res.segments[0].speaker.as_deref(), Some("Clinician"));
        assert_eq!(res.segments[1].speaker.as_deref(), Some("Patient"));
        assert_eq!(res.segments[2].speaker.as_deref(), Some("Clinician"));
        // Verbatim text is completely untouched.
        assert!(verify_verbatim_text(&input, &res.segments));
    }

    #[tokio::test]
    async fn infer_clinical_roles_abstains_on_low_confidence_or_ambiguous_roles() {
        let input = vec![
            seg(Some("Speaker 1"), "Hello.", 0.0, 1.0),
            seg(Some("Speaker 2"), "Hi there.", 1.0, 2.0),
        ];
        let cfg = RoleTaggingConfig::new("qwen3:8b");

        let cases = [
            // Low confidence
            (
                r#"{"roles": {"Speaker 1": "Clinician", "Speaker 2": "Patient"}, "confidence": "low"}"#,
                RoleTaggingOutcome::LowConfidence,
            ),
            // Medium confidence must still abstain (only "high" allowed)
            (
                r#"{"roles": {"Speaker 1": "Clinician", "Speaker 2": "Patient"}, "confidence": "medium"}"#,
                RoleTaggingOutcome::LowConfidence,
            ),
            // Two Clinicians (duplicate role -> ambiguous)
            (
                r#"{"roles": {"Speaker 1": "Clinician", "Speaker 2": "Clinician"}, "confidence": "high"}"#,
                RoleTaggingOutcome::AmbiguousRoles,
            ),
            // One Unknown -> ambiguous pair
            (
                r#"{"roles": {"Speaker 1": "Clinician", "Speaker 2": "Unknown"}, "confidence": "high"}"#,
                RoleTaggingOutcome::AmbiguousRoles,
            ),
            // Disallowed label outside allowlist ("Doctor")
            (
                r#"{"roles": {"Speaker 1": "Doctor", "Speaker 2": "Patient"}, "confidence": "high"}"#,
                RoleTaggingOutcome::InvalidResponse,
            ),
            // Hallucinated speaker key ("Speaker 3")
            (
                r#"{"roles": {"Speaker 1": "Clinician", "Speaker 3": "Patient"}, "confidence": "high"}"#,
                RoleTaggingOutcome::InvalidResponse,
            ),
            // Malformed non-JSON
            (
                "Clinician is Speaker 1",
                RoleTaggingOutcome::MalformedResponse,
            ),
        ];

        for (payload, expected_outcome) in cases {
            let mock = MockAiProvider::ok(payload);
            let res = infer_clinical_roles(&mock, input.clone(), &cfg).await;
            assert_eq!(
                res.outcome, expected_outcome,
                "wrong outcome for payload: {payload}"
            );
            assert!(res.role_map.is_empty());
            // Original neutral `"Speaker N"` labels must be preserved untouched.
            assert_eq!(res.segments[0].speaker.as_deref(), Some("Speaker 1"));
            assert_eq!(res.segments[1].speaker.as_deref(), Some("Speaker 2"));
        }
    }

    #[tokio::test]
    async fn infer_clinical_roles_skips_single_speaker_and_handles_provider_error() {
        let single = vec![seg(Some("Speaker 1"), "Monologue dictation.", 0.0, 3.0)];
        let mock_err = MockAiProvider::err("provider unavailable");
        let cfg = RoleTaggingConfig::new("qwen3:8b");

        let skipped = infer_clinical_roles(&mock_err, single.clone(), &cfg).await;
        assert_eq!(skipped.outcome, RoleTaggingOutcome::Skipped);
        assert_eq!(skipped.segments[0].speaker.as_deref(), Some("Speaker 1"));

        let two = vec![
            seg(Some("Speaker 1"), "Hello.", 0.0, 1.0),
            seg(Some("Speaker 2"), "Hi.", 1.0, 2.0),
        ];
        let failed = infer_clinical_roles(&mock_err, two.clone(), &cfg).await;
        assert_eq!(failed.outcome, RoleTaggingOutcome::ProviderError);
        assert_eq!(failed.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(failed.segments[1].speaker.as_deref(), Some("Speaker 2"));
    }

    #[tokio::test]
    async fn infer_clinical_roles_handles_three_speaker_visit_keeping_third_speaker_neutral() {
        let input = vec![
            seg(
                Some("Speaker 1"),
                "How has your blood pressure been?",
                0.0,
                2.5,
            ),
            seg(Some("Speaker 2"), "Mostly around 125 over 80.", 2.6, 5.0),
            seg(
                Some("Speaker 3"),
                "I brought the logbook in my bag.",
                5.1,
                7.5,
            ),
        ];
        let mock = MockAiProvider::ok(
            r#"<think>Speaker 1 asks clinical question, Speaker 2 answers about own BP, Speaker 3 is companion.</think>
{"roles": {"Speaker 1": "Clinician", "Speaker 2": "Patient", "Speaker 3": "Unknown"}, "confidence": "high"}"#,
        );
        let cfg = RoleTaggingConfig::new("qwen3:8b");

        let res = infer_clinical_roles(&mock, input.clone(), &cfg).await;
        assert_eq!(res.outcome, RoleTaggingOutcome::Applied);
        assert_eq!(res.segments[0].speaker.as_deref(), Some("Clinician"));
        assert_eq!(res.segments[1].speaker.as_deref(), Some("Patient"));
        assert_eq!(res.segments[2].speaker.as_deref(), Some("Speaker 3"));
        assert!(verify_verbatim_text(&input, &res.segments));
    }

    #[tokio::test]
    async fn apply_seam_decisions_and_refine_reject_usize_max_boundary_without_overflow() {
        let input = vec![
            seg(Some("Speaker 1"), "Any chest pain?", 0.0, 1.0),
            seg(Some("Speaker 2"), "No.", 1.0, 1.5),
        ];

        let err = apply_seam_decisions(
            &input,
            &[BoundaryShift {
                boundary_index: usize::MAX,
                shift_words: -1,
            }],
            &[],
            MAX_BOUNDARY_SHIFT_WORDS,
            MAX_UNASSIGNED_SPAN_WORDS,
        )
        .unwrap_err();
        assert_eq!(err, SeamDecisionError::OutOfBoundsBoundary);

        let payload = format!(
            r#"[{{"boundary_index": {}, "shift_words": -1}}]"#,
            usize::MAX
        );
        let mock = MockAiProvider::ok(payload);
        let cfg = SeamRefinementConfig::new("qwen3:8b");
        let res = refine_turn_seams(&mock, input.clone(), &cfg).await;
        assert_eq!(res.outcome, SeamRefinementOutcome::InvalidDecision);
        assert_eq!(res.segments[0].text, input[0].text);
        assert_eq!(res.segments[1].text, input[1].text);
    }

    #[tokio::test]
    async fn refine_turn_seams_chunks_many_unassigned_spans_within_budget() {
        use std::sync::Mutex;

        struct SequentialMockProvider {
            responses: Mutex<Vec<String>>,
            observed_prompts: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl AiProvider for SequentialMockProvider {
            fn name(&self) -> &str {
                "seq-mock-local"
            }

            async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
                Ok(Vec::new())
            }

            async fn complete(&self, request: CompletionRequest) -> AppResult<CompletionResponse> {
                if let Some(Message {
                    content: MessageContent::Text(prompt),
                    ..
                }) = request.messages.first()
                {
                    self.observed_prompts.lock().unwrap().push(prompt.clone());
                }
                let next = self.responses.lock().unwrap().remove(0);
                Ok(CompletionResponse {
                    content: next,
                    model: request.model,
                    usage: UsageInfo::default(),
                    tool_calls: Vec::new(),
                    finish_reason: None,
                })
            }

            async fn complete_stream(
                &self,
                _request: CompletionRequest,
            ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>>
            {
                Err(AppError::ai_provider("unused"))
            }

            async fn complete_with_tools(
                &self,
                _request: CompletionRequest,
                _tools: Vec<ToolDef>,
            ) -> AppResult<ToolCompletionResponse> {
                Err(AppError::ai_provider("unused"))
            }
        }

        // 1 speaker-change boundary (0->1) + 4 unassigned spans (indices 1, 2, 3, 4) = 5 items.
        // With `max_boundaries_per_call = 2`, must split across 3 bounded LLM calls:
        //   call 0: boundary 0 + unassigned 1
        //   call 1: unassigned 2 + unassigned 3
        //   call 2: unassigned 4
        let input = vec![
            seg(Some("Speaker 1"), "Take 500 mg", 0.0, 1.0),
            seg(None, "every", 1.0, 1.2),
            seg(None, "single", 1.2, 1.4),
            seg(None, "morning", 1.4, 1.6),
            seg(None, "daily.", 1.6, 1.9),
        ];

        let mock = SequentialMockProvider {
            responses: Mutex::new(vec![
                r#"{"shifts": [], "reassignments": [{"segment_index": 1, "speaker": "Speaker 1"}]}"#
                    .into(),
                r#"{"shifts": [], "reassignments": [{"segment_index": 2, "speaker": "Speaker 1"}, {"segment_index": 3, "speaker": "Speaker 1"}]}"#
                    .into(),
                r#"{"shifts": [], "reassignments": [{"segment_index": 4, "speaker": "Speaker 1"}]}"#
                    .into(),
            ]),
            observed_prompts: Mutex::new(Vec::new()),
        };

        let mut cfg = SeamRefinementConfig::new("qwen3:8b");
        cfg.max_boundaries_per_call = 2;

        let res = refine_turn_seams(&mock, input.clone(), &cfg).await;
        assert_eq!(res.outcome, SeamRefinementOutcome::Applied);
        assert_eq!(res.reassignments_applied, 4);
        assert_eq!(res.segments.len(), 1);
        assert_eq!(
            res.segments[0].text,
            "Take 500 mg every single morning daily."
        );
        assert_eq!(res.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert!(verify_verbatim_text(&input, &res.segments));

        let prompts = mock.observed_prompts.lock().unwrap();
        assert_eq!(
            prompts.len(),
            3,
            "5 candidate items at chunk_size=2 must take 3 calls"
        );
        // Every prompt must contain at most 2 candidate bullet lines (`- boundary_index=` or `- segment_index=`).
        for (i, p) in prompts.iter().enumerate() {
            let item_lines = p
                .lines()
                .filter(|l| l.starts_with("- boundary_index=") || l.starts_with("- segment_index="))
                .count();
            assert!(
                item_lines <= 2,
                "chunk {i} exceeded max_boundaries_per_call=2 with {item_lines} items"
            );
        }
    }

    #[tokio::test]
    async fn refine_and_roles_enforce_request_timeout_and_cancellation() {
        use std::sync::Mutex;

        struct SlowProvider {
            delay: Duration,
            seen_timeouts: Mutex<Vec<Option<Duration>>>,
        }

        #[async_trait]
        impl AiProvider for SlowProvider {
            fn name(&self) -> &str {
                "slow-mock"
            }

            async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
                Ok(Vec::new())
            }

            async fn complete(&self, request: CompletionRequest) -> AppResult<CompletionResponse> {
                self.seen_timeouts.lock().unwrap().push(request.timeout);
                tokio::time::sleep(self.delay).await;
                Ok(CompletionResponse {
                    content: "[]".into(),
                    model: request.model,
                    usage: UsageInfo::default(),
                    tool_calls: Vec::new(),
                    finish_reason: None,
                })
            }

            async fn complete_stream(
                &self,
                _request: CompletionRequest,
            ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>>
            {
                Err(AppError::ai_provider("unused"))
            }

            async fn complete_with_tools(
                &self,
                _request: CompletionRequest,
                _tools: Vec<ToolDef>,
            ) -> AppResult<ToolCompletionResponse> {
                Err(AppError::ai_provider("unused"))
            }
        }

        let input = vec![
            seg(Some("Speaker 1"), "Any chest pain?", 0.0, 1.0),
            seg(Some("Speaker 2"), "No.", 1.0, 1.5),
        ];

        // 1. Timeout aborts promptly and sets explicit CompletionRequest::timeout.
        let slow = SlowProvider {
            delay: Duration::from_secs(5),
            seen_timeouts: Mutex::new(Vec::new()),
        };
        let mut seam_cfg = SeamRefinementConfig::new("qwen3:8b");
        seam_cfg.request_timeout = Duration::from_millis(80);
        let seam_res = refine_turn_seams(&slow, input.clone(), &seam_cfg).await;
        assert_eq!(seam_res.outcome, SeamRefinementOutcome::ProviderError);
        assert_eq!(seam_res.segments[0].text, input[0].text);

        let mut role_cfg = RoleTaggingConfig::new("qwen3:8b");
        role_cfg.request_timeout = Duration::from_millis(80);
        let role_res = infer_clinical_roles(&slow, input.clone(), &role_cfg).await;
        assert_eq!(role_res.outcome, RoleTaggingOutcome::ProviderError);
        assert_eq!(role_res.segments[0].speaker.as_deref(), Some("Speaker 1"));

        let timeouts = slow.seen_timeouts.lock().unwrap().clone();
        assert_eq!(
            timeouts,
            vec![
                Some(Duration::from_millis(80)),
                Some(Duration::from_millis(80))
            ]
        );

        // 2. CancellationToken aborts immediately mid-flight for both entrypoints.
        let cancel_seams = CancellationToken::new();
        let trigger = cancel_seams.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });
        let mut long_seam_cfg = SeamRefinementConfig::new("qwen3:8b");
        long_seam_cfg.request_timeout = Duration::from_secs(30);
        let cancelled_seam =
            refine_turn_seams_cancellable(&slow, input.clone(), &long_seam_cfg, &cancel_seams)
                .await;
        assert_eq!(cancelled_seam.outcome, SeamRefinementOutcome::Cancelled);

        let cancel_roles = CancellationToken::new();
        cancel_roles.cancel();
        let mut long_role_cfg = RoleTaggingConfig::new("qwen3:8b");
        long_role_cfg.request_timeout = Duration::from_secs(30);
        let cancelled_role =
            infer_clinical_roles_cancellable(&slow, input.clone(), &long_role_cfg, &cancel_roles)
                .await;
        assert_eq!(cancelled_role.outcome, RoleTaggingOutcome::Cancelled);
    }

    #[test]
    fn apply_seam_decisions_prevents_cascading_teleport_and_overlapping_shifts() {
        // Cascading shift: b=0 pushes +1 right from seg[0] into seg[1], and b=1
        // pushes +2 right from seg[1] into seg[2]. Evaluated against ORIGINAL
        // boundaries, `"beta"` from seg[0] must land in seg[1] (NOT teleport into seg[2]!).
        let input = vec![
            seg(Some("Speaker 1"), "alpha beta", 0.0, 2.0),
            seg(Some("Speaker 2"), "gamma", 2.0, 3.0),
            seg(Some("Speaker 3"), "delta epsilon", 3.0, 5.0),
        ];
        let applied = apply_seam_decisions(
            &input,
            &[
                BoundaryShift {
                    boundary_index: 0,
                    shift_words: 1,
                },
                BoundaryShift {
                    boundary_index: 1,
                    shift_words: 2,
                },
            ],
            &[],
            MAX_BOUNDARY_SHIFT_WORDS,
            MAX_UNASSIGNED_SPAN_WORDS,
        )
        .unwrap();
        assert_eq!(applied.segments.len(), 3);
        assert_eq!(applied.segments[0].text, "alpha");
        assert_eq!(applied.segments[1].text, "beta");
        assert_eq!(applied.segments[2].text, "gamma delta epsilon");
        assert!(verify_verbatim_text(&input, &applied.segments));

        // Crossing/overlapping shifts on seg[1] (only 2 words, taking 2 left + 1 right = 3 > 2).
        let overlap_input = vec![
            seg(Some("Speaker 1"), "one two", 0.0, 1.0),
            seg(Some("Speaker 2"), "three four", 1.0, 2.0),
            seg(Some("Speaker 3"), "five six", 2.0, 3.0),
        ];
        let err = apply_seam_decisions(
            &overlap_input,
            &[
                BoundaryShift {
                    boundary_index: 0,
                    shift_words: -2,
                },
                BoundaryShift {
                    boundary_index: 1,
                    shift_words: 1,
                },
            ],
            &[],
            MAX_BOUNDARY_SHIFT_WORDS,
            MAX_UNASSIGNED_SPAN_WORDS,
        )
        .unwrap_err();
        assert_eq!(err, SeamDecisionError::OverlappingShift);
    }

    #[test]
    fn apply_seam_decisions_validates_post_reassignment_speakers_and_preserves_cjk_cohere_spacing()
    {
        // 1. Shift across a boundary whose unassigned segment was reassigned to
        //    the same speaker must fail with `SameSpeakerBoundary`.
        let reassign_conflict = vec![
            seg(Some("Speaker 1"), "Take 500 mg", 0.0, 1.0),
            seg(None, "twice daily", 1.0, 1.5),
            seg(Some("Speaker 2"), "Okay.", 1.5, 2.0),
        ];
        let err_same = apply_seam_decisions(
            &reassign_conflict,
            &[BoundaryShift {
                boundary_index: 0,
                shift_words: -1,
            }],
            &[UnassignedReassignment {
                segment_index: 1,
                speaker: "Speaker 1".to_owned(),
            }],
            MAX_BOUNDARY_SHIFT_WORDS,
            MAX_UNASSIGNED_SPAN_WORDS,
        )
        .unwrap_err();
        assert_eq!(err_same, SeamDecisionError::SameSpeakerBoundary);

        // Shift incident to reassigned segment on the opposite boundary must also be rejected.
        let err_incident = apply_seam_decisions(
            &reassign_conflict,
            &[BoundaryShift {
                boundary_index: 1,
                shift_words: 1,
            }],
            &[UnassignedReassignment {
                segment_index: 1,
                speaker: "Speaker 1".to_owned(),
            }],
            MAX_BOUNDARY_SHIFT_WORDS,
            MAX_UNASSIGNED_SPAN_WORDS,
        )
        .unwrap_err();
        assert_eq!(
            err_incident,
            SeamDecisionError::ConflictingReassignmentShift
        );

        // 2. Untouched Cohere segments keep exact internal/trailing whitespace & newlines.
        let cohere = vec![
            seg(Some("Speaker 1"), "Any chest ", 0.0, 1.0),
            seg(Some("Speaker 2"), "pain? No, none.", 1.0, 2.0),
            seg(Some("Speaker 1"), "  Untouched  spacing\nline. ", 2.0, 3.0),
        ];
        let applied = apply_seam_decisions(
            &cohere,
            &[BoundaryShift {
                boundary_index: 0,
                shift_words: -1,
            }],
            &[],
            MAX_BOUNDARY_SHIFT_WORDS,
            MAX_UNASSIGNED_SPAN_WORDS,
        )
        .unwrap();
        assert_eq!(applied.segments[0].text, "Any chest pain?");
        assert_eq!(applied.segments[1].text, "No, none.");
        assert_eq!(applied.segments[2].text, "  Untouched  spacing\nline. ");

        // 3. CJK coalescing never injects bogus ASCII spaces, unspaced CJK shifts are rejected,
        //    and `verify_verbatim_text` rejects injected ASCII spaces in CJK.
        let cjk = vec![
            seg(Some("Speaker 1"), "你好", 0.0, 1.0),
            seg(None, "世界", 1.0, 2.0),
        ];
        let cjk_applied = apply_seam_decisions(
            &cjk,
            &[],
            &[UnassignedReassignment {
                segment_index: 1,
                speaker: "Speaker 1".to_owned(),
            }],
            MAX_BOUNDARY_SHIFT_WORDS,
            MAX_UNASSIGNED_SPAN_WORDS,
        )
        .unwrap();
        assert_eq!(cjk_applied.segments.len(), 1);
        assert_eq!(cjk_applied.segments[0].text, "你好世界");
        assert!(verify_verbatim_text(&cjk, &cjk_applied.segments));
        assert!(!verify_verbatim_text(
            &cjk,
            &[seg(Some("Speaker 1"), "你好 世 界", 0.0, 2.0)]
        ));

        let cjk_shift_err = apply_seam_decisions(
            &[
                seg(Some("Speaker 1"), "你好世界", 0.0, 1.0),
                seg(Some("Speaker 2"), "今天很好", 1.0, 2.0),
            ],
            &[BoundaryShift {
                boundary_index: 0,
                shift_words: 1,
            }],
            &[],
            MAX_BOUNDARY_SHIFT_WORDS,
            MAX_UNASSIGNED_SPAN_WORDS,
        )
        .unwrap_err();
        assert_eq!(cjk_shift_err, SeamDecisionError::NonSpacedScriptShift);
    }

    #[test]
    fn prompt_uses_single_bracketed_unassigned_marker_and_extract_json_handles_preambles() {
        let segs = vec![
            seg(Some("Speaker 1"), "Take 500 mg", 0.0, 1.0),
            seg(None, "twice daily", 1.0, 1.5),
            seg(Some("Speaker 2"), "Okay.", 1.5, 2.0),
        ];
        let prompt = build_seam_user_prompt(&segs, &[0, 1], &[1]);
        assert!(
            prompt.contains(SPEAKER_UNASSIGNED_MARKER),
            "prompt must contain canonical SPEAKER_UNASSIGNED_MARKER"
        );
        assert!(
            !prompt.contains("[[Speaker unassigned]]"),
            "prompt must never double-bracket unassigned marker: {prompt}"
        );

        // Bracketed preamble before valid JSON object.
        assert_eq!(
            extract_json_payload(r#"[Note: checking roles] {"roles": {"Speaker 1": "Clinician"}}"#),
            Some(r#"{"roles": {"Speaker 1": "Clinician"}}"#)
        );
        // Two JSON blocks with prose between must NOT be accepted whole.
        assert_eq!(
            extract_json_payload(r#"{"a": 1} extra text {"b": 2}"#),
            Some(r#"{"a": 1}"#)
        );
        // Bracketed preamble before empty array.
        assert_eq!(extract_json_payload("[Note: clean] []"), Some("[]"));
    }

    #[tokio::test]
    async fn infer_clinical_roles_stratifies_late_speaker_and_rejects_absent_speakers() {
        // 1. Whitespace-only second speaker must be skipped.
        let empty_spk2 = vec![
            seg(Some("Speaker 1"), "Take this daily.", 0.0, 2.0),
            seg(Some("Speaker 2"), "   \n ", 2.0, 2.5),
        ];
        let mock = MockAiProvider::ok(
            r#"{"roles": {"Speaker 1": "Clinician", "Speaker 2": "Patient"}, "confidence": "high"}"#,
        );
        let cfg = RoleTaggingConfig::new("qwen3:8b");
        let skipped = infer_clinical_roles(&mock, empty_spk2, &cfg).await;
        assert_eq!(skipped.outcome, RoleTaggingOutcome::Skipped);

        // 2. Long opening monologue (>40 turns) by Speaker 1 followed by late Speaker 2:
        //    stratified excerpt MUST include Speaker 2 so roles are grounded.
        let mut long_visit: Vec<TranscriptSegment> = (0..45)
            .map(|i| {
                seg(
                    Some("Speaker 1"),
                    "Clinical review note.",
                    i as f64,
                    i as f64 + 0.8,
                )
            })
            .collect();
        long_visit.push(seg(
            Some("Speaker 2"),
            "My knee hurts when I walk.",
            45.0,
            47.0,
        ));
        let (excerpt, included) = build_role_excerpt(&long_visit, 40, 4_000);
        assert!(included.contains("Speaker 1"));
        assert!(included.contains("Speaker 2"));
        assert!(excerpt.contains("Speaker 2: My knee hurts"));

        // 3. When a third speaker cannot fit into a tiny char budget, a response
        //    assigning a high-confidence role to the omitted speaker is rejected.
        let three = vec![
            seg(Some("Speaker 1"), &"A".repeat(140), 0.0, 1.0),
            seg(Some("Speaker 2"), &"B".repeat(140), 1.0, 2.0),
            seg(Some("Speaker 3"), &"C".repeat(140), 2.0, 3.0),
        ];
        let mut tight_cfg = RoleTaggingConfig::new("qwen3:8b");
        tight_cfg.max_excerpt_chars = 310; // fits Speaker 1 + Speaker 2, omits Speaker 3
        let mock_absent = MockAiProvider::ok(
            r#"{"roles": {"Speaker 1": "Clinician", "Speaker 3": "Patient"}, "confidence": "high"}"#,
        );
        let res = infer_clinical_roles(&mock_absent, three, &tight_cfg).await;
        assert_eq!(res.outcome, RoleTaggingOutcome::InvalidResponse);
    }
}
