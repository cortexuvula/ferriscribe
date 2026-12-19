//! Offline speaker diarization scoring library (pure Rust, content-free).
//!
//! Implements standard NIST / pyannote diarization evaluation metrics without
//! external Python dependencies:
//!
//! - **DER (Diarization Error Rate)** via exact continuous-time event sweep and
//!   **exact 1-to-1 Hungarian (Kuhn-Munkres) optimal speaker bijection** (never
//!   many-to-one), fully overlap-aware (`max(N_ref, N_hyp) - N_correct`),
//!   decomposed into `miss_rate`, `fa_rate`, `confusion_rate`, and `total_der`,
//!   supporting arbitrary collars (e.g. `0.0 s` and `0.25 s`).
//! - **JER (Jaccard Error Rate)** macro-averaged across reference speakers so
//!   missing a quiet speaker (e.g. a soft-spoken patient) cannot be masked by a
//!   talkative clinician.
//! - **Permutation-invariant WDER (Word Diarization Error Rate)** +
//!   `unattributed_rate` (`None`%) using exact 1-to-1 speaker mapping over timed
//!   word attributions.
//! - **Clinical edge metrics**: `speaker_count_error`,
//!   `single_speaker_false_split`, and `short_turn_recall` (reference turns
//!   `< 1.5 s`).
//! - **Timing & memory helpers**: [`StageTimings`] and [`peak_rss_bytes`]
//!   (`getrusage(RUSAGE_SELF)` on Unix).
//!
//! All types carry opaque speaker IDs and timestamps only — never transcript
//! text or PHI.

#![allow(dead_code)]

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Default duration threshold (seconds) for clinical short-turn recall.
pub const DEFAULT_SHORT_TURN_THRESHOLD_S: f64 = 1.5;

/// Minimum fraction of a short reference turn that must be covered by the
/// optimally matched hypothesis speaker for the turn to count as recalled.
const SHORT_TURN_COVERAGE_THRESHOLD: f64 = 0.5;

/// Tolerance for coalescing touching same-speaker segments (seconds).
const COALESCE_EPS_S: f64 = 1e-6;

/// Tolerance for deduplicating sweep-line event timestamps (seconds).
const EVENT_EPS_S: f64 = 1e-12;

/// A speaker time interval `[start, end)` in seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub speaker: String,
    pub start: f64,
    pub end: f64,
}

impl Segment {
    pub fn new(speaker: impl Into<String>, start: f64, end: f64) -> Self {
        Self {
            speaker: speaker.into(),
            start,
            end,
        }
    }

    /// Duration in seconds (clamped to `>= 0.0`).
    pub fn duration_s(&self) -> f64 {
        if self.start.is_finite() && self.end.is_finite() && self.end > self.start {
            self.end - self.start
        } else {
            0.0
        }
    }
}

/// Content-free word-level speaker attribution pair for WDER scoring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WordAttribution {
    /// Ground-truth speaker ID for this word.
    pub ref_speaker: String,
    /// Predicted speaker ID for this word (`None` if unattributed / ambiguous).
    pub hyp_speaker: Option<String>,
}

/// Standard NIST/pyannote Diarization Error Rate report (exact 1-to-1 bijection).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DerReport {
    /// Collar radius excluded on each side of every reference segment boundary (seconds).
    pub collar_s: f64,
    /// Total scored reference speaker-time after collar exclusion:
    /// `sum(N_ref * dt)` over all non-collared intervals.
    pub scored_speech_s: f64,
    /// Duration of scored intervals where 2+ reference speakers are simultaneously active.
    pub overlap_speech_s: f64,
    /// Total missed speech duration (`sum(max(N_ref - N_hyp, 0) * dt)`).
    pub miss_s: f64,
    /// Total false-alarm speech duration (`sum(max(N_hyp - N_ref, 0) * dt)`).
    pub fa_s: f64,
    /// Total speaker confusion duration (`sum((min(N_ref, N_hyp) - N_correct) * dt)`).
    pub confusion_s: f64,
    /// `miss_s / scored_speech_s`.
    pub miss_rate: f64,
    /// `fa_s / scored_speech_s`.
    pub fa_rate: f64,
    /// `confusion_s / scored_speech_s`.
    pub confusion_rate: f64,
    /// `(miss_s + fa_s + confusion_s) / scored_speech_s`.
    pub total_der: f64,
    /// Optimal 1-to-1 speaker bijection: `hyp_speaker -> ref_speaker`.
    pub speaker_mapping: BTreeMap<String, String>,
}

/// Jaccard Error Rate (JER) report, macro-averaged across reference speakers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JerReport {
    /// Collar radius used when computing per-speaker Jaccard overlaps (seconds).
    pub collar_s: f64,
    /// Macro-averaged Jaccard Error Rate across all reference speakers in `[0.0, 1.0]`.
    pub jer: f64,
    /// Per-reference-speaker Jaccard Error Rate (`ref_speaker -> jer_r`).
    pub per_speaker_jer: BTreeMap<String, f64>,
    /// Optimal 1-to-1 speaker bijection used: `hyp_speaker -> ref_speaker`.
    pub speaker_mapping: BTreeMap<String, String>,
}

/// Permutation-invariant Word Diarization Error Rate (WDER) report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WderReport {
    /// Total reference words evaluated.
    pub total_words: usize,
    /// Words attributed to the correct speaker under the optimal 1-to-1 mapping.
    pub correct_words: usize,
    /// Words attributed to a wrong speaker (or an unmapped extra cluster).
    pub substituted_words: usize,
    /// Words left unattributed (`None`).
    pub unattributed_words: usize,
    /// Overall WDER: `(substituted_words + unattributed_words) / total_words`.
    pub wder: f64,
    /// Fraction of words left unattributed (`None`): `unattributed_words / total_words`.
    pub unattributed_rate: f64,
    /// Error rate among attributed words only: `substituted_words / (total_words - unattributed_words)`.
    pub attributed_error_rate: f64,
    /// Optimal 1-to-1 speaker bijection: `hyp_speaker -> ref_speaker`.
    pub speaker_mapping: BTreeMap<String, String>,
}

/// Clinical edge metrics catching failure modes that aggregate DER masks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClinicalEdgeMetrics {
    /// Distinct reference speakers with positive speech duration.
    pub ref_speakers: usize,
    /// Distinct predicted speakers with positive speech duration.
    pub pred_speakers: usize,
    /// `|pred_speakers - ref_speakers|`.
    pub speaker_count_error: usize,
    /// True when `ref_speakers == 1` and `pred_speakers > 1`.
    pub single_speaker_false_split: bool,
    /// Duration threshold defining a short turn (seconds).
    pub short_turn_threshold_s: f64,
    /// Number of coalesced reference turns strictly shorter than `short_turn_threshold_s`.
    pub short_turn_count: usize,
    /// Number of short reference turns covered >= 50% by the optimally matched hyp speaker.
    pub short_turn_detected: usize,
    /// Recall on short reference turns (`None` when `short_turn_count == 0`).
    pub short_turn_recall: Option<f64>,
}

/// Stage-level latency and memory summary for a benchmark run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StageTimings {
    /// Total end-to-end diarization wall time (milliseconds).
    pub total_ms: f64,
    /// Optional segmentation stage latency (milliseconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segmentation_ms: Option<f64>,
    /// Optional embedding extraction stage latency (milliseconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_ms: Option<f64>,
    /// Optional clustering stage latency (milliseconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clustering_ms: Option<f64>,
    /// Optional segment-level merge latency (milliseconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_segments_ms: Option<f64>,
    /// Optional word-level merge latency (milliseconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_words_ms: Option<f64>,
    /// Audio duration (seconds).
    pub audio_duration_s: f64,
    /// Real-time factor: `(total_ms / 1000.0) / audio_duration_s`.
    pub rtf: f64,
    /// Process peak resident set size in bytes (`getrusage(RUSAGE_SELF)` on Unix).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_rss_bytes: Option<u64>,
}

impl StageTimings {
    /// Build a [`StageTimings`] record from total diarization wall time and audio duration.
    pub fn from_total(total_ms: f64, audio_duration_s: f64) -> Self {
        let rtf = if audio_duration_s > 0.0 {
            (total_ms / 1000.0) / audio_duration_s
        } else {
            0.0
        };
        Self {
            total_ms,
            segmentation_ms: None,
            embedding_ms: None,
            clustering_ms: None,
            merge_segments_ms: None,
            merge_words_ms: None,
            audio_duration_s,
            rtf,
            peak_rss_bytes: peak_rss_bytes(),
        }
    }
}

/// Process peak resident set size (high-water mark) in bytes via `getrusage(RUSAGE_SELF)`.
///
/// On macOS, `ru_maxrss` is already reported in bytes. On Linux and other Unix
/// platforms, `ru_maxrss` is reported in kibibytes and is scaled by 1024.
/// Returns `None` on non-Unix targets or if the syscall fails.
pub fn peak_rss_bytes() -> Option<u64> {
    #[cfg(unix)]
    {
        // SAFETY: `libc::rusage` is a plain C struct; zero-initialization and passing
        // a valid mutable pointer to `libc::getrusage(RUSAGE_SELF, ...)` is sound.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        if rc != 0 || usage.ru_maxrss < 0 {
            return None;
        }
        let raw = usage.ru_maxrss as u64;
        #[cfg(target_os = "macos")]
        {
            Some(raw)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Some(raw.saturating_mul(1024))
        }
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Exact Kuhn-Munkres (Hungarian) algorithm for `n x n` min-cost linear sum
/// assignment over non-negative `i128` costs.
///
/// Returns `row_to_col` of length `n` where `row_to_col[r] = c` minimizes
/// `sum_r cost[r][row_to_col[r]]`. Runs in O(n^3) time with zero floating-point
/// precision drift.
fn hungarian_min_cost(cost: &[Vec<i128>]) -> Vec<usize> {
    let n = cost.len();
    if n == 0 {
        return Vec::new();
    }

    // 1-indexed arrays: indices 1..=n, index 0 is the dummy sentinel.
    let mut u = vec![0_i128; n + 1];
    let mut v = vec![0_i128; n + 1];
    let mut p = vec![0_usize; n + 1];
    let mut way = vec![0_usize; n + 1];

    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0_usize;
        let mut minv = vec![i128::MAX; n + 1];
        let mut used = vec![false; n + 1];

        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = i128::MAX;
            let mut j1 = 0_usize;

            for j in 1..=n {
                if !used[j] {
                    let cur = cost[i0 - 1][j - 1] - u[i0] - v[j];
                    if cur < minv[j] {
                        minv[j] = cur;
                        way[j] = j0;
                    }
                    if minv[j] < delta {
                        delta = minv[j];
                        j1 = j;
                    }
                }
            }

            for j in 0..=n {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }

            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }

        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }

    let mut row_to_col = vec![0_usize; n];
    for j in 1..=n {
        if p[j] > 0 {
            row_to_col[p[j] - 1] = j - 1;
        }
    }
    row_to_col
}

/// Find the optimal 1-to-1 bijection maximizing total weight over a rectangular
/// non-negative weight matrix `weights[row][col]`.
///
/// Returns matched `(row, col)` pairs with strictly positive weight (`weights[row][col] > 0.0`).
/// Every `row` appears at most once and every `col` appears at most once.
pub fn optimal_one_to_one_mapping(weights: &[Vec<f64>]) -> Vec<(usize, usize)> {
    let rows = weights.len();
    let cols = weights.first().map_or(0, Vec::len);
    if rows == 0 || cols == 0 {
        return Vec::new();
    }

    let mut max_w = 0.0_f64;
    for row in weights {
        assert_eq!(row.len(), cols, "weight matrix must be rectangular");
        for &w in row {
            if w.is_finite() && w > max_w {
                max_w = w;
            }
        }
    }
    if max_w <= 0.0 {
        return Vec::new();
    }

    // Scale to integer ticks so dual-potential arithmetic is exact and immune to
    // floating-point rounding drift. Nanosecond resolution up to 1e6 units;
    // dynamic scaling above 1e6 avoids any overflow.
    let scale = if max_w > 1_000_000.0 {
        1e12 / max_w
    } else {
        1_000_000_000.0
    };

    let k = rows.max(cols);
    let mut scaled = vec![vec![0_i128; k]; k];
    let mut max_scaled = 0_i128;
    for r in 0..rows {
        for c in 0..cols {
            let w = weights[r][c];
            let s = if w.is_finite() && w > 0.0 {
                (w * scale).round() as i128
            } else {
                0
            };
            scaled[r][c] = s;
            if s > max_scaled {
                max_scaled = s;
            }
        }
    }

    let mut cost = vec![vec![0_i128; k]; k];
    for r in 0..k {
        for c in 0..k {
            cost[r][c] = max_scaled - scaled[r][c];
        }
    }

    let assign = hungarian_min_cost(&cost);
    let mut pairs = Vec::with_capacity(rows.min(cols));
    for (r, &c) in assign.iter().enumerate().take(rows) {
        if c < cols && weights[r][c] > 0.0 {
            pairs.push((r, c));
        }
    }
    pairs
}

/// Coalesce touching or overlapping intervals into disjoint sorted ranges.
fn coalesce_intervals(mut intervals: Vec<(f64, f64)>, eps: f64) -> Vec<(f64, f64)> {
    intervals.retain(|&(s, e)| s.is_finite() && e.is_finite() && e > s);
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut out: Vec<(f64, f64)> = Vec::with_capacity(intervals.len());
    for (s, e) in intervals {
        if let Some(last) = out.last_mut()
            && s <= last.1 + eps
        {
            if e > last.1 {
                last.1 = e;
            }
        } else {
            out.push((s, e));
        }
    }
    out
}

/// Group segments by speaker ID and coalesce touching/overlapping segments per speaker.
pub fn coalesce_segments_by_speaker(segments: &[Segment]) -> BTreeMap<String, Vec<(f64, f64)>> {
    let mut grouped: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
    for seg in segments {
        if seg.start.is_finite() && seg.end.is_finite() && seg.end > seg.start {
            grouped
                .entry(seg.speaker.clone())
                .or_default()
                .push((seg.start, seg.end));
        }
    }
    for ivs in grouped.values_mut() {
        let taken = std::mem::take(ivs);
        *ivs = coalesce_intervals(taken, COALESCE_EPS_S);
    }
    grouped.retain(|_, ivs| !ivs.is_empty());
    grouped
}

/// Check if point `t` lies inside any interval of a sorted, disjoint interval list.
fn contains_point(intervals: &[(f64, f64)], t: f64) -> bool {
    let idx = intervals.partition_point(|&(s, _)| s <= t);
    idx > 0 && t < intervals[idx - 1].1
}

/// Total overlap duration between a single query interval `[start, end)` and a
/// sorted, disjoint interval list.
fn interval_overlap_with_list(start: f64, end: f64, intervals: &[(f64, f64)]) -> f64 {
    if end <= start || intervals.is_empty() {
        return 0.0;
    }
    let mut total = 0.0;
    let first = intervals
        .partition_point(|&(_, e)| e <= start)
        .min(intervals.len());
    for &(s, e) in &intervals[first..] {
        if s >= end {
            break;
        }
        let ov = (end.min(e) - start.max(s)).max(0.0);
        total += ov;
    }
    total
}

/// Internal sweep accumulator shared by DER and JER.
struct SweepSummary {
    ref_names: Vec<String>,
    hyp_names: Vec<String>,
    ref_dur: Vec<f64>,
    hyp_dur: Vec<f64>,
    cooc: Vec<Vec<f64>>,
    scored_speech_s: f64,
    overlap_speech_s: f64,
    miss_s: f64,
    fa_s: f64,
    min_active_s: f64,
}

fn run_sweep(ref_segments: &[Segment], hyp_segments: &[Segment], collar_s: f64) -> SweepSummary {
    let collar = if collar_s.is_finite() && collar_s > 0.0 {
        collar_s
    } else {
        0.0
    };

    let ref_by_spk = coalesce_segments_by_speaker(ref_segments);
    let hyp_by_spk = coalesce_segments_by_speaker(hyp_segments);

    let ref_names: Vec<String> = ref_by_spk.keys().cloned().collect();
    let hyp_names: Vec<String> = hyp_by_spk.keys().cloned().collect();
    let ref_lists: Vec<&[(f64, f64)]> = ref_by_spk.values().map(Vec::as_slice).collect();
    let hyp_lists: Vec<&[(f64, f64)]> = hyp_by_spk.values().map(Vec::as_slice).collect();

    // Build collar exclusion intervals around every reference segment boundary
    // (NIST md-eval / pyannote.metrics convention).
    let collar_exclusions = if collar > 0.0 {
        let mut raw_collars = Vec::new();
        for list in &ref_lists {
            for &(s, e) in *list {
                raw_collars.push((s - collar, s + collar));
                raw_collars.push((e - collar, e + collar));
            }
        }
        coalesce_intervals(raw_collars, EVENT_EPS_S)
    } else {
        Vec::new()
    };

    // Collect every change-point timestamp for an exact continuous-time sweep.
    let mut events = Vec::new();
    for list in &ref_lists {
        for &(s, e) in *list {
            events.push(s);
            events.push(e);
        }
    }
    for list in &hyp_lists {
        for &(s, e) in *list {
            events.push(s);
            events.push(e);
        }
    }
    for &(s, e) in &collar_exclusions {
        events.push(s);
        events.push(e);
    }
    events.sort_by(f64::total_cmp);
    let mut unique_events: Vec<f64> = Vec::with_capacity(events.len());
    for t in events {
        if unique_events
            .last()
            .is_none_or(|&prev| t - prev > EVENT_EPS_S)
        {
            unique_events.push(t);
        }
    }

    let n_ref_spk = ref_names.len();
    let n_hyp_spk = hyp_names.len();
    let mut ref_dur = vec![0.0_f64; n_ref_spk];
    let mut hyp_dur = vec![0.0_f64; n_hyp_spk];
    let mut cooc = vec![vec![0.0_f64; n_hyp_spk]; n_ref_spk];
    let mut scored_speech_s = 0.0_f64;
    let mut overlap_speech_s = 0.0_f64;
    let mut miss_s = 0.0_f64;
    let mut fa_s = 0.0_f64;
    let mut min_active_s = 0.0_f64;

    let mut active_ref = Vec::with_capacity(n_ref_spk);
    let mut active_hyp = Vec::with_capacity(n_hyp_spk);

    for pair in unique_events.windows(2) {
        let t0 = pair[0];
        let t1 = pair[1];
        let dt = t1 - t0;
        if dt <= EVENT_EPS_S {
            continue;
        }
        let mid = 0.5 * (t0 + t1);
        if !collar_exclusions.is_empty() && contains_point(&collar_exclusions, mid) {
            continue;
        }

        active_ref.clear();
        for (r, list) in ref_lists.iter().enumerate() {
            if contains_point(list, mid) {
                active_ref.push(r);
            }
        }
        active_hyp.clear();
        for (h, list) in hyp_lists.iter().enumerate() {
            if contains_point(list, mid) {
                active_hyp.push(h);
            }
        }

        let nr = active_ref.len();
        let nh = active_hyp.len();
        if nr == 0 && nh == 0 {
            continue;
        }

        scored_speech_s += (nr as f64) * dt;
        if nr >= 2 {
            overlap_speech_s += dt;
        }
        miss_s += (nr.saturating_sub(nh) as f64) * dt;
        fa_s += (nh.saturating_sub(nr) as f64) * dt;
        min_active_s += (nr.min(nh) as f64) * dt;

        for &r in &active_ref {
            ref_dur[r] += dt;
            for &h in &active_hyp {
                cooc[r][h] += dt;
            }
        }
        for &h in &active_hyp {
            hyp_dur[h] += dt;
        }
    }

    SweepSummary {
        ref_names,
        hyp_names,
        ref_dur,
        hyp_dur,
        cooc,
        scored_speech_s,
        overlap_speech_s,
        miss_s,
        fa_s,
        min_active_s,
    }
}

/// Compute exact NIST / pyannote Diarization Error Rate (DER) with 1-to-1
/// optimal Hungarian speaker mapping and full overlap awareness.
///
/// On each non-collared elementary interval of duration `dt`:
/// - `miss = max(N_ref - N_hyp, 0) * dt`
/// - `fa = max(N_hyp - N_ref, 0) * dt`
/// - `confusion = (min(N_ref, N_hyp) - N_correct) * dt`
/// - `miss + fa + confusion = (max(N_ref, N_hyp) - N_correct) * dt`
pub fn compute_der(ref_segments: &[Segment], hyp_segments: &[Segment], collar_s: f64) -> DerReport {
    let sweep = run_sweep(ref_segments, hyp_segments, collar_s);
    let pairs = optimal_one_to_one_mapping(&sweep.cooc);

    let mut matched_s = 0.0_f64;
    let mut speaker_mapping = BTreeMap::new();
    for (r, h) in pairs {
        matched_s += sweep.cooc[r][h];
        speaker_mapping.insert(sweep.hyp_names[h].clone(), sweep.ref_names[r].clone());
    }

    let confusion_s = (sweep.min_active_s - matched_s).max(0.0);
    let (miss_rate, fa_rate, confusion_rate, total_der) = if sweep.scored_speech_s > 0.0 {
        let m = sweep.miss_s / sweep.scored_speech_s;
        let f = sweep.fa_s / sweep.scored_speech_s;
        let c = confusion_s / sweep.scored_speech_s;
        (
            m,
            f,
            c,
            (sweep.miss_s + sweep.fa_s + confusion_s) / sweep.scored_speech_s,
        )
    } else {
        let f = if sweep.fa_s > 0.0 { 1.0 } else { 0.0 };
        (0.0, f, 0.0, f)
    };

    DerReport {
        collar_s: if collar_s.is_finite() && collar_s > 0.0 {
            collar_s
        } else {
            0.0
        },
        scored_speech_s: sweep.scored_speech_s,
        overlap_speech_s: sweep.overlap_speech_s,
        miss_s: sweep.miss_s,
        fa_s: sweep.fa_s,
        confusion_s,
        miss_rate,
        fa_rate,
        confusion_rate,
        total_der,
        speaker_mapping,
    }
}

/// Compute Jaccard Error Rate (JER), macro-averaged across reference speakers
/// using the exact 1-to-1 Hungarian speaker bijection.
///
/// For each reference speaker `r` (with scored speech > 0):
/// - If mapped to hypothesis speaker `h`:
///   `JER(r) = (FA_r + Miss_r) / Union(r, h) = 1 - overlap(r, h) / (T_ref(r) + T_hyp(h) - overlap(r, h))`
/// - If unmapped: `JER(r) = 1.0`.
///
/// Standard DIHARD JER uses `collar_s = 0.0`.
pub fn compute_jer(ref_segments: &[Segment], hyp_segments: &[Segment], collar_s: f64) -> JerReport {
    let sweep = run_sweep(ref_segments, hyp_segments, collar_s);
    let pairs = optimal_one_to_one_mapping(&sweep.cooc);

    let mut ref_to_hyp = vec![None; sweep.ref_names.len()];
    let mut speaker_mapping = BTreeMap::new();
    for (r, h) in pairs {
        ref_to_hyp[r] = Some(h);
        speaker_mapping.insert(sweep.hyp_names[h].clone(), sweep.ref_names[r].clone());
    }

    let mut per_speaker_jer = BTreeMap::new();
    let mut sum_jer = 0.0_f64;
    let mut scored_ref_count = 0usize;

    for (r, ref_name) in sweep.ref_names.iter().enumerate() {
        let t_ref = sweep.ref_dur[r];
        if t_ref <= 0.0 {
            continue;
        }
        scored_ref_count += 1;
        let jer_r = match ref_to_hyp[r] {
            Some(h) => {
                let inter = sweep.cooc[r][h];
                let union = (t_ref + sweep.hyp_dur[h] - inter).max(inter);
                if union > 0.0 {
                    ((union - inter) / union).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            }
            None => 1.0,
        };
        per_speaker_jer.insert(ref_name.clone(), jer_r);
        sum_jer += jer_r;
    }

    let jer = if scored_ref_count > 0 {
        sum_jer / scored_ref_count as f64
    } else if sweep.fa_s > 0.0 {
        1.0
    } else {
        0.0
    };

    JerReport {
        collar_s: if collar_s.is_finite() && collar_s > 0.0 {
            collar_s
        } else {
            0.0
        },
        jer,
        per_speaker_jer,
        speaker_mapping,
    }
}

/// Compute permutation-invariant Word Diarization Error Rate (WDER) and
/// unattributed (`None`) rate using exact 1-to-1 Hungarian speaker mapping.
pub fn compute_wder(words: &[WordAttribution]) -> WderReport {
    let total_words = words.len();
    if total_words == 0 {
        return WderReport {
            total_words: 0,
            correct_words: 0,
            substituted_words: 0,
            unattributed_words: 0,
            wder: 0.0,
            unattributed_rate: 0.0,
            attributed_error_rate: 0.0,
            speaker_mapping: BTreeMap::new(),
        };
    }

    let mut ref_index: BTreeMap<String, usize> = BTreeMap::new();
    let mut hyp_index: BTreeMap<String, usize> = BTreeMap::new();
    for w in words {
        let next_r = ref_index.len();
        ref_index.entry(w.ref_speaker.clone()).or_insert(next_r);
        if let Some(ref h) = w.hyp_speaker {
            let next_h = hyp_index.len();
            hyp_index.entry(h.clone()).or_insert(next_h);
        }
    }

    let ref_names: Vec<String> = {
        let mut v = vec![String::new(); ref_index.len()];
        for (name, &idx) in &ref_index {
            v[idx] = name.clone();
        }
        v
    };
    let hyp_names: Vec<String> = {
        let mut v = vec![String::new(); hyp_index.len()];
        for (name, &idx) in &hyp_index {
            v[idx] = name.clone();
        }
        v
    };

    let mut counts = vec![vec![0.0_f64; hyp_names.len()]; ref_names.len()];
    let mut unattributed_words = 0usize;
    for w in words {
        if let Some(ref h) = w.hyp_speaker {
            let r_i = ref_index[&w.ref_speaker];
            let h_i = hyp_index[h];
            counts[r_i][h_i] += 1.0;
        } else {
            unattributed_words += 1;
        }
    }

    let pairs = optimal_one_to_one_mapping(&counts);
    let mut correct_words = 0usize;
    let mut speaker_mapping = BTreeMap::new();
    for (r, h) in pairs {
        correct_words += counts[r][h].round() as usize;
        speaker_mapping.insert(hyp_names[h].clone(), ref_names[r].clone());
    }

    let attributed_words = total_words.saturating_sub(unattributed_words);
    let substituted_words = attributed_words.saturating_sub(correct_words);
    let wder = (substituted_words + unattributed_words) as f64 / total_words as f64;
    let unattributed_rate = unattributed_words as f64 / total_words as f64;
    let attributed_error_rate = if attributed_words > 0 {
        substituted_words as f64 / attributed_words as f64
    } else {
        0.0
    };

    WderReport {
        total_words,
        correct_words,
        substituted_words,
        unattributed_words,
        wder,
        unattributed_rate,
        attributed_error_rate,
        speaker_mapping,
    }
}

/// Compute clinical edge metrics (`speaker_count_error`,
/// `single_speaker_false_split`, and `short_turn_recall` for coalesced reference
/// turns strictly shorter than `short_turn_threshold_s`).
///
/// Short-turn recall uses the exact 1-to-1 Hungarian speaker mapping computed at
/// `collar = 0.0 s`: a short reference turn `[s, e)` of speaker `r` is recalled
/// iff the hypothesis speaker mapped to `r` covers at least 50% of `[s, e)`.
pub fn compute_clinical_edge_metrics(
    ref_segments: &[Segment],
    hyp_segments: &[Segment],
    short_turn_threshold_s: f64,
) -> ClinicalEdgeMetrics {
    let ref_by_spk = coalesce_segments_by_speaker(ref_segments);
    let hyp_by_spk = coalesce_segments_by_speaker(hyp_segments);

    let ref_speakers = ref_by_spk.len();
    let pred_speakers = hyp_by_spk.len();
    let speaker_count_error = (pred_speakers as isize - ref_speakers as isize).unsigned_abs();
    let single_speaker_false_split = ref_speakers == 1 && pred_speakers > 1;

    // Optimal 1-to-1 bijection (ref_speaker -> hyp_speaker) at collar = 0.0 s.
    let der0 = compute_der(ref_segments, hyp_segments, 0.0);
    let mut ref_to_hyp: BTreeMap<&str, &str> = BTreeMap::new();
    for (h, r) in &der0.speaker_mapping {
        ref_to_hyp.insert(r.as_str(), h.as_str());
    }

    let mut short_turn_count = 0usize;
    let mut short_turn_detected = 0usize;
    for (ref_spk, turns) in &ref_by_spk {
        let mapped_hyp_ivs = ref_to_hyp
            .get(ref_spk.as_str())
            .and_then(|&h| hyp_by_spk.get(h))
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        for &(s, e) in turns {
            let dur = e - s;
            if dur > 0.0 && dur < short_turn_threshold_s {
                short_turn_count += 1;
                let covered = interval_overlap_with_list(s, e, mapped_hyp_ivs);
                if covered + 1e-9 >= SHORT_TURN_COVERAGE_THRESHOLD * dur {
                    short_turn_detected += 1;
                }
            }
        }
    }

    let short_turn_recall = if short_turn_count > 0 {
        Some(short_turn_detected as f64 / short_turn_count as f64)
    } else {
        None
    };

    ClinicalEdgeMetrics {
        ref_speakers,
        pred_speakers,
        speaker_count_error,
        single_speaker_false_split,
        short_turn_threshold_s,
        short_turn_count,
        short_turn_detected,
        short_turn_recall,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(spk: &str, s: f64, e: f64) -> Segment {
        Segment::new(spk, s, e)
    }

    fn assert_close(actual: f64, expected: f64, tol: f64, label: &str) {
        assert!(
            (actual - expected).abs() <= tol,
            "{label}: expected {expected:.6}, got {actual:.6} (tol {tol})"
        );
    }

    /// Requirement (a): over-splitting 1 reference speaker into 4 hypothesis
    /// clusters MUST incur high confusion (75%), NEVER 0% as many-to-one bugs do.
    #[test]
    fn oversplitting_one_speaker_into_four_incurs_high_confusion() {
        let reference = vec![seg("S0", 0.0, 40.0)];
        let hypothesis = vec![
            seg("H0", 0.0, 10.0),
            seg("H1", 10.0, 20.0),
            seg("H2", 20.0, 30.0),
            seg("H3", 30.0, 40.0),
        ];

        let der = compute_der(&reference, &hypothesis, 0.0);
        assert_close(der.scored_speech_s, 40.0, 1e-9, "scored_speech_s");
        assert_close(der.miss_rate, 0.0, 1e-9, "miss_rate");
        assert_close(der.fa_rate, 0.0, 1e-9, "fa_rate");
        // Only ONE of the 4 hypothesis clusters (10 s) can map to S0 under a
        // strict 1-to-1 bijection; the remaining 30 s are speaker confusion.
        assert_close(der.confusion_rate, 0.75, 1e-9, "confusion_rate");
        assert_close(der.total_der, 0.75, 1e-9, "total_der");
        assert_eq!(der.speaker_mapping.len(), 1, "strict 1-to-1 bijection");

        let jer = compute_jer(&reference, &hypothesis, 0.0);
        assert_close(jer.jer, 0.75, 1e-9, "jer on 4-way split");

        let edge = compute_clinical_edge_metrics(&reference, &hypothesis, 1.5);
        assert_eq!(edge.ref_speakers, 1);
        assert_eq!(edge.pred_speakers, 4);
        assert_eq!(edge.speaker_count_error, 3);
        assert!(edge.single_speaker_false_split);
    }

    /// Requirement (b): swapped speaker IDs (`0 <-> 1`) score 0% DER and 0% WDER.
    #[test]
    fn swapped_speaker_ids_score_zero_der_jer_and_wder() {
        let reference = vec![
            seg("0", 0.0, 5.0),
            seg("1", 5.0, 12.0),
            seg("0", 12.0, 18.0),
        ];
        let hypothesis = vec![
            seg("1", 0.0, 5.0),
            seg("0", 5.0, 12.0),
            seg("1", 12.0, 18.0),
        ];

        let der0 = compute_der(&reference, &hypothesis, 0.0);
        assert_close(der0.total_der, 0.0, 1e-9, "DER@0s swapped");
        assert_close(der0.miss_rate, 0.0, 1e-9, "miss swapped");
        assert_close(der0.fa_rate, 0.0, 1e-9, "fa swapped");
        assert_close(der0.confusion_rate, 0.0, 1e-9, "confusion swapped");
        assert_eq!(der0.speaker_mapping.get("1").map(String::as_str), Some("0"));
        assert_eq!(der0.speaker_mapping.get("0").map(String::as_str), Some("1"));

        let der25 = compute_der(&reference, &hypothesis, 0.25);
        assert_close(der25.total_der, 0.0, 1e-9, "DER@0.25s swapped");

        let jer = compute_jer(&reference, &hypothesis, 0.0);
        assert_close(jer.jer, 0.0, 1e-9, "JER swapped");

        let words = vec![
            WordAttribution {
                ref_speaker: "0".into(),
                hyp_speaker: Some("1".into()),
            },
            WordAttribution {
                ref_speaker: "0".into(),
                hyp_speaker: Some("1".into()),
            },
            WordAttribution {
                ref_speaker: "1".into(),
                hyp_speaker: Some("0".into()),
            },
            WordAttribution {
                ref_speaker: "1".into(),
                hyp_speaker: Some("0".into()),
            },
        ];
        let wder = compute_wder(&words);
        assert_close(wder.wder, 0.0, 1e-9, "WDER swapped");
        assert_close(wder.unattributed_rate, 0.0, 1e-9, "None% swapped");
        assert_eq!(wder.correct_words, 4);
        assert_eq!(wder.substituted_words, 0);
        assert_eq!(wder.unattributed_words, 0);
    }

    /// Requirement (c): overlapping speech is scored accurately via
    /// `max(N_ref, N_hyp) - N_correct` per interval.
    #[test]
    fn overlapping_speech_scored_accurately() {
        // Ref: A=[0, 10], B=[6, 16] -> overlap on [6, 10] (4 s).
        // Total reference speaker-time = 10 + 10 = 20 s.
        let reference = vec![seg("A", 0.0, 10.0), seg("B", 6.0, 16.0)];

        // Case 1: Hypothesis detects the overlap perfectly (swapped labels).
        let hyp_perfect = vec![seg("H1", 0.0, 10.0), seg("H0", 6.0, 16.0)];
        let der_perfect = compute_der(&reference, &hyp_perfect, 0.0);
        assert_close(der_perfect.scored_speech_s, 20.0, 1e-9, "ref speaker-time");
        assert_close(der_perfect.overlap_speech_s, 4.0, 1e-9, "overlap duration");
        assert_close(der_perfect.total_der, 0.0, 1e-9, "perfect overlap DER");

        // Case 2: Single-speaker-only diarizer misses B during [6, 10] overlap.
        // Hyp: H0=[0, 10], H1=[10, 16].
        // On [6, 10]: N_ref=2, N_hyp=1, N_correct=1 -> miss = (2-1)*4 = 4 s.
        // Total DER = 4 / 20 = 20%.
        let hyp_miss_overlap = vec![seg("H0", 0.0, 10.0), seg("H1", 10.0, 16.0)];
        let der_miss = compute_der(&reference, &hyp_miss_overlap, 0.0);
        assert_close(der_miss.scored_speech_s, 20.0, 1e-9, "scored_speech_s");
        assert_close(der_miss.miss_s, 4.0, 1e-9, "overlap miss_s");
        assert_close(der_miss.fa_s, 0.0, 1e-9, "overlap fa_s");
        assert_close(der_miss.confusion_s, 0.0, 1e-9, "overlap confusion_s");
        assert_close(der_miss.miss_rate, 0.20, 1e-9, "overlap miss_rate");
        assert_close(der_miss.total_der, 0.20, 1e-9, "overlap total_der");

        // Case 3: Hypothesis predicts false overlap (both H0 and H1 active on [0, 6]).
        // On [0, 6]: N_ref=1 (A), N_hyp=2 (H0,H1), N_correct=1 -> FA = (2-1)*6 = 6 s.
        // On [6, 10]: N_ref=2, N_hyp=2, N_correct=2 -> 0 error.
        // On [10, 16]: N_ref=1 (B), N_hyp=1 (H1), N_correct=1 -> 0 error.
        // Total DER = 6 / 20 = 30% FA.
        let hyp_fa_overlap = vec![seg("H0", 0.0, 10.0), seg("H1", 0.0, 16.0)];
        let der_fa = compute_der(&reference, &hyp_fa_overlap, 0.0);
        assert_close(der_fa.fa_s, 6.0, 1e-9, "overlap fa_s");
        assert_close(der_fa.miss_s, 0.0, 1e-9, "overlap miss_s");
        assert_close(der_fa.confusion_s, 0.0, 1e-9, "overlap conf_s");
        assert_close(der_fa.fa_rate, 0.30, 1e-9, "overlap fa_rate");
        assert_close(der_fa.total_der, 0.30, 1e-9, "overlap fa total_der");
    }

    /// Requirement (d): collar excludes `±collar` around reference boundaries.
    #[test]
    fn collar_excludes_plus_minus_collar_around_reference_boundaries() {
        // Ref: A=[0, 5], B=[5, 10]. Boundaries at 0.0, 5.0, 10.0.
        // Hyp shifts boundary by +0.20 s: A=[0, 5.20], B=[5.20, 10.0].
        let reference = vec![seg("A", 0.0, 5.0), seg("B", 5.0, 10.0)];
        let hypothesis = vec![seg("A", 0.0, 5.20), seg("B", 5.20, 10.0)];

        // At collar = 0.0 s: 0.20 s confusion out of 10.0 s = 2.0%.
        let der0 = compute_der(&reference, &hypothesis, 0.0);
        assert_close(der0.scored_speech_s, 10.0, 1e-9, "collar=0 scored_speech_s");
        assert_close(der0.confusion_s, 0.20, 1e-9, "collar=0 confusion_s");
        assert_close(der0.total_der, 0.02, 1e-9, "collar=0 DER");

        // At collar = 0.25 s: excluded zones are [-0.25, 0.25], [4.75, 5.25], [9.75, 10.25].
        // Scored intervals: [0.25, 4.75] (4.5 s) + [5.25, 9.75] (4.5 s) = 9.0 s.
        // The 0.20 s shift at 5.0..5.20 sits completely inside [4.75, 5.25] -> 0% DER!
        let der25 = compute_der(&reference, &hypothesis, 0.25);
        assert_close(
            der25.scored_speech_s,
            9.0,
            1e-9,
            "collar=0.25 scored_speech_s",
        );
        assert_close(der25.confusion_s, 0.0, 1e-9, "collar=0.25 confusion_s");
        assert_close(der25.total_der, 0.0, 1e-9, "collar=0.25 DER");

        // Now shift boundary by +0.40 s: [5.25, 5.40] (0.15 s) lies OUTSIDE the 0.25 s collar.
        let hyp_400ms = vec![seg("A", 0.0, 5.40), seg("B", 5.40, 10.0)];
        let der25_400 = compute_der(&reference, &hyp_400ms, 0.25);
        assert_close(der25_400.scored_speech_s, 9.0, 1e-9, "collar=0.25 scored");
        assert_close(
            der25_400.confusion_s,
            0.15,
            1e-9,
            "collar=0.25 0.15s outside",
        );
        assert_close(
            der25_400.total_der,
            0.15 / 9.0,
            1e-9,
            "collar=0.25 DER outside",
        );
    }

    /// Requirement (e): JER penalizes missing a quiet 15%-talk-time speaker
    /// much more heavily than DER does (50% JER vs 15% DER).
    #[test]
    fn jer_penalizes_missing_quiet_fifteen_percent_speaker() {
        // Clinician talks 85 s; quiet patient talks 15 s.
        let reference = vec![seg("clinician", 0.0, 85.0), seg("patient", 85.0, 100.0)];
        // Hypothesis captures clinician perfectly and misses patient entirely.
        let hypothesis = vec![seg("H0", 0.0, 85.0)];

        let der = compute_der(&reference, &hypothesis, 0.0);
        assert_close(der.miss_rate, 0.15, 1e-9, "DER miss_rate");
        assert_close(der.total_der, 0.15, 1e-9, "DER total");

        let jer = compute_jer(&reference, &hypothesis, 0.0);
        assert_close(jer.per_speaker_jer["clinician"], 0.0, 1e-9, "clinician JER");
        assert_close(jer.per_speaker_jer["patient"], 1.0, 1e-9, "patient JER");
        assert_close(jer.jer, 0.50, 1e-9, "macro-averaged JER = 50%");
        assert!(
            jer.jer > der.total_der * 3.0,
            "JER ({:.2}) must dramatically exceed DER ({:.2}) when a quiet speaker is missed",
            jer.jer,
            der.total_der
        );
    }

    /// Even if the diarizer attributes the quiet patient's 15 s to the clinician
    /// (confusion rather than miss), JER still heavily penalizes it.
    #[test]
    fn jer_penalizes_absorbing_quiet_speaker_into_dominant_speaker() {
        let reference = vec![seg("clinician", 0.0, 85.0), seg("patient", 85.0, 100.0)];
        let hypothesis = vec![seg("H0", 0.0, 100.0)];

        let der = compute_der(&reference, &hypothesis, 0.0);
        assert_close(der.confusion_rate, 0.15, 1e-9, "DER confusion");
        assert_close(der.total_der, 0.15, 1e-9, "DER total");

        // clinician mapped to H0: inter=85, union=100 -> JER(clinician) = 0.15.
        // patient unmapped: JER(patient) = 1.0.
        // Macro JER = (0.15 + 1.0) / 2 = 0.575.
        let jer = compute_jer(&reference, &hypothesis, 0.0);
        assert_close(
            jer.per_speaker_jer["clinician"],
            0.15,
            1e-9,
            "clinician JER",
        );
        assert_close(jer.per_speaker_jer["patient"], 1.0, 1e-9, "patient JER");
        assert_close(jer.jer, 0.575, 1e-9, "macro JER = 57.5%");
    }

    #[test]
    fn wder_handles_unattributed_words_and_oversplitting() {
        let words = vec![
            // Ref A: 4 words (2 mapped to H0, 1 mapped to extra cluster H2, 1 None)
            WordAttribution {
                ref_speaker: "A".into(),
                hyp_speaker: Some("H0".into()),
            },
            WordAttribution {
                ref_speaker: "A".into(),
                hyp_speaker: Some("H0".into()),
            },
            WordAttribution {
                ref_speaker: "A".into(),
                hyp_speaker: Some("H2".into()),
            },
            WordAttribution {
                ref_speaker: "A".into(),
                hyp_speaker: None,
            },
            // Ref B: 4 words (3 mapped to H1, 1 swapped to H0)
            WordAttribution {
                ref_speaker: "B".into(),
                hyp_speaker: Some("H1".into()),
            },
            WordAttribution {
                ref_speaker: "B".into(),
                hyp_speaker: Some("H1".into()),
            },
            WordAttribution {
                ref_speaker: "B".into(),
                hyp_speaker: Some("H1".into()),
            },
            WordAttribution {
                ref_speaker: "B".into(),
                hyp_speaker: Some("H0".into()),
            },
        ];

        let r = compute_wder(&words);
        assert_eq!(r.total_words, 8);
        assert_eq!(r.correct_words, 5); // 2 (A->H0) + 3 (B->H1)
        assert_eq!(r.unattributed_words, 1);
        assert_eq!(r.substituted_words, 2); // H2 on A + H0 on B
        assert_close(r.wder, 3.0 / 8.0, 1e-9, "wder");
        assert_close(r.unattributed_rate, 1.0 / 8.0, 1e-9, "unattributed_rate");
        assert_close(
            r.attributed_error_rate,
            2.0 / 7.0,
            1e-9,
            "attributed_error_rate",
        );
    }

    #[test]
    fn clinical_short_turn_recall_coalesces_and_scores_backchannels() {
        // Coalesced turns:
        //   A: [0, 10] (10s - long)
        //   B: [5.0, 5.6] (0.6s - short)
        //   B: [8.0, 8.8] (0.8s - short)
        //   B: [10.0, 15.0] (5.0s - long)
        let reference = vec![
            seg("A", 0.0, 5.0),
            seg("A", 5.0, 10.0), // touching A -> coalesces to [0, 10], NOT a short turn
            seg("B", 5.0, 5.6),
            seg("B", 8.0, 8.8),
            seg("B", 10.0, 15.0),
        ];
        // Hyp detects A=[0, 10], B=[5.0, 5.5] (0.5/0.6 = 83% -> recalled),
        // misses [8.0, 8.8], detects B=[10.0, 15.0].
        let hypothesis = vec![
            seg("H1", 0.0, 10.0),
            seg("H0", 5.0, 5.5),
            seg("H0", 10.0, 15.0),
        ];

        let edge = compute_clinical_edge_metrics(&reference, &hypothesis, 1.5);
        assert_eq!(edge.ref_speakers, 2);
        assert_eq!(edge.pred_speakers, 2);
        assert_eq!(edge.speaker_count_error, 0);
        assert!(!edge.single_speaker_false_split);
        assert_eq!(edge.short_turn_count, 2);
        assert_eq!(edge.short_turn_detected, 1);
        assert_close(
            edge.short_turn_recall.unwrap(),
            0.5,
            1e-9,
            "short_turn_recall",
        );
    }

    /// Exhaustively compare our Hungarian solver against brute-force permutation
    /// search across rectangular matrices (square, wide, tall) to prove optimality.
    #[test]
    fn hungarian_matches_bruteforce_on_rectangular_matrices() {
        fn brute_max(weights: &[Vec<f64>]) -> f64 {
            fn dfs(
                r: usize,
                weights: &[Vec<f64>],
                used_cols: &mut [bool],
                cur: f64,
                best: &mut f64,
            ) {
                if r == weights.len() {
                    if cur > *best {
                        *best = cur;
                    }
                    return;
                }
                // Option: leave row r unmatched
                dfs(r + 1, weights, used_cols, cur, best);
                for c in 0..used_cols.len() {
                    if !used_cols[c] && weights[r][c] > 0.0 {
                        used_cols[c] = true;
                        dfs(r + 1, weights, used_cols, cur + weights[r][c], best);
                        used_cols[c] = false;
                    }
                }
            }
            let cols = weights.first().map_or(0, Vec::len);
            let mut used = vec![false; cols];
            let mut best = 0.0;
            dfs(0, weights, &mut used, 0.0, &mut best);
            best
        }

        let cases: Vec<Vec<Vec<f64>>> = vec![
            // Square 3x3 where greedy fails: greedy picks (0,0)=10 -> total 10+1=11;
            // optimal picks (0,1)=9 + (1,0)=9 + (2,2)=1 = 19.
            vec![
                vec![10.0, 9.0, 0.0],
                vec![9.0, 1.0, 0.0],
                vec![0.0, 0.0, 1.0],
            ],
            // Wide 2x4 (over-splitting)
            vec![vec![4.2, 7.8, 3.1, 7.9], vec![1.0, 8.0, 0.5, 7.5]],
            // Tall 4x2 (under-splitting)
            vec![
                vec![3.5, 1.2],
                vec![9.1, 8.9],
                vec![0.0, 6.4],
                vec![9.0, 0.2],
            ],
            // 4x4 tricky tie & zero pattern
            vec![
                vec![0.0, 5.5, 0.0, 5.5],
                vec![5.5, 0.0, 5.5, 0.0],
                vec![0.0, 5.5, 2.0, 0.0],
                vec![3.0, 0.0, 0.0, 5.5],
            ],
        ];

        for (idx, mat) in cases.iter().enumerate() {
            let pairs = optimal_one_to_one_mapping(mat);
            // Verify strict 1-to-1 property
            let mut used_r = std::collections::BTreeSet::new();
            let mut used_c = std::collections::BTreeSet::new();
            let mut got = 0.0;
            for &(r, c) in &pairs {
                assert!(used_r.insert(r), "case {idx}: duplicate row {r}");
                assert!(used_c.insert(c), "case {idx}: duplicate col {c}");
                got += mat[r][c];
            }
            let expected = brute_max(mat);
            assert_close(got, expected, 1e-6, &format!("hungarian case {idx}"));
        }
    }

    #[test]
    fn peak_rss_bytes_reports_positive_value_on_unix() {
        #[cfg(unix)]
        {
            let rss = peak_rss_bytes().expect("getrusage should succeed on Unix");
            assert!(rss > 0, "expected positive RSS, got {rss}");
        }
    }
}
