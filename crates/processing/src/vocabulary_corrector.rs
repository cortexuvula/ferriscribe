//! Word-boundary-aware vocabulary correction for STT output.
//!
//! Applies a prioritised list of find-and-replace rules to raw transcribed
//! text, correcting common medical abbreviations and misrecognised terms
//! (e.g., "htn" → "hypertension", "dm type 2" → "diabetes mellitus type 2").
//!
//! # Correction semantics
//!
//! - Entries are sorted by priority (descending), then by match length
//!   (descending) so higher-priority and longer-match entries take precedence.
//! - Each entry is matched at word boundaries (`\b...\b`) via regex.
//! - Case sensitivity is per-entry.
//! - Compiled regex patterns are cached per `(find_text, case_sensitive)` pair
//!   in a process-wide cache, so a stable vocabulary compiles once and reuses.
//! - Disabled entries (`enabled = false`) are silently skipped.
//! - Multiple occurrences of the same find_text in the input are all replaced
//!   and counted.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use tracing::{debug, info};

use medical_core::types::stt::Transcript;
use medical_core::types::vocabulary::{AppliedCorrection, CorrectionResult, VocabularyEntry};

/// Persistent process-wide regex cache split by `case_sensitive` so lookups
/// borrow `&str` with zero key allocation, and values are `Arc<Regex>` so hits
/// never clone the compiled DFA. Bounded to 1024 total entries to avoid
/// unbounded growth if entries churn.
#[derive(Default)]
struct RegexCacheBuckets {
    case_sensitive: HashMap<String, Option<Arc<Regex>>>,
    case_insensitive: HashMap<String, Option<Arc<Regex>>>,
}

impl RegexCacheBuckets {
    fn len(&self) -> usize {
        self.case_sensitive.len() + self.case_insensitive.len()
    }

    fn bucket_mut(&mut self, case_sensitive: bool) -> &mut HashMap<String, Option<Arc<Regex>>> {
        if case_sensitive {
            &mut self.case_sensitive
        } else {
            &mut self.case_insensitive
        }
    }
}

static REGEX_CACHE: LazyLock<Mutex<RegexCacheBuckets>> =
    LazyLock::new(|| Mutex::new(RegexCacheBuckets::default()));
const REGEX_CACHE_CAP: usize = 1024;

/// Matches a single Unicode word character using the same `\w` definition as
/// the compiled vocabulary regexes.
static WORD_CHAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\w$").expect("valid word-char regex"));

/// Returns `true` when `ch` matches `\w` under the same Unicode definition as
/// the compiled vocabulary regexes.
fn is_word_char(ch: char) -> bool {
    let mut buf = [0u8; 4];
    WORD_CHAR_RE.is_match(ch.encode_utf8(&mut buf))
}

/// Choose the zero-width boundary anchor for an edge character of `find_text`:
/// - `\b` when the edge char is a word character (`\w`), preventing matches
///   adjacent to another word character.
/// - `\B` when the edge char is a non-word character (`\W`, e.g. `.` in `Dr.`
///   or `+` in `+ve`), which holds iff the outside neighbor is also non-word
///   (whitespace, punctuation, or start/end of string) and never a word char.
fn edge_boundary(ch: char) -> &'static str {
    if is_word_char(ch) { r"\b" } else { r"\B" }
}

/// Returns `true` when `match_start` is immediately preceded by
/// `<word-char>['’]` (e.g. `I'm`, `we'll`, `you’re`, `patient's`), so
/// `\w`-starting rules do not corrupt English contractions or possessives.
fn is_contraction_suffix(text: &str, match_start: usize) -> bool {
    let mut chars = text[..match_start].chars().rev();
    let Some(prev) = chars.next() else {
        return false;
    };
    if prev != '\'' && prev != '\u{2019}' {
        return false;
    }
    let Some(before_apos) = chars.next() else {
        return false;
    };
    is_word_char(before_apos)
}

fn compile_entry_regex(find_text: &str, case_sensitive: bool) -> Option<Regex> {
    let trimmed = find_text.trim();
    let first = trimmed.chars().next()?;
    let last = trimmed.chars().next_back()?;
    let escaped = regex::escape(trimmed);
    let lead = edge_boundary(first);
    let trail = edge_boundary(last);
    let flags = if case_sensitive { "" } else { "(?i)" };
    Regex::new(&format!("{flags}{lead}{escaped}{trail}")).ok()
}

/// Pre-sorted, regex-compiled vocabulary rule ready for repeated application
/// across many transcript segments without re-sorting or re-locking the cache.
#[derive(Clone)]
struct CompiledRule<'a> {
    entry: &'a VocabularyEntry,
    regex: Arc<Regex>,
    starts_with_word_char: bool,
}

/// Filter to enabled non-blank entries, sort deterministically by priority
/// (desc), character count (desc), byte length (desc), text (asc), case
/// sensitivity, and ID, and resolve each rule's `Arc<Regex>` under a single
/// lock acquisition.
fn prepare_rules(entries: &[VocabularyEntry]) -> Vec<CompiledRule<'_>> {
    let mut cache = REGEX_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    prepare_rules_with_cache(entries, &mut cache)
}

fn prepare_rules_with_cache<'a>(
    entries: &'a [VocabularyEntry],
    cache: &mut RegexCacheBuckets,
) -> Vec<CompiledRule<'a>> {
    let mut sorted: Vec<&VocabularyEntry> = entries
        .iter()
        .filter(|e| e.enabled && !e.find_text.trim().is_empty())
        .collect();
    if sorted.is_empty() {
        return Vec::new();
    }
    sorted.sort_by(|a, b| {
        let a_trim = a.find_text.trim();
        let b_trim = b.find_text.trim();
        b.priority
            .cmp(&a.priority)
            .then_with(|| b_trim.chars().count().cmp(&a_trim.chars().count()))
            .then_with(|| b_trim.len().cmp(&a_trim.len()))
            .then_with(|| a_trim.cmp(b_trim))
            .then_with(|| b.case_sensitive.cmp(&a.case_sensitive))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut compiled: Vec<CompiledRule<'a>> = Vec::with_capacity(sorted.len());
    for entry in &sorted {
        let trimmed = entry.find_text.trim();
        let bucket = cache.bucket_mut(entry.case_sensitive);
        let pattern = if let Some(existing) = bucket.get(trimmed) {
            existing.clone()
        } else {
            let created = compile_entry_regex(trimmed, entry.case_sensitive).map(Arc::new);
            bucket.insert(trimmed.to_string(), created.clone());
            created
        };
        if let Some(regex) = pattern {
            let starts_with_word_char = trimmed.chars().next().is_some_and(is_word_char);
            compiled.push(CompiledRule {
                entry,
                regex,
                starts_with_word_char,
            });
        }
    }
    // Bound growth without thrashing when the active vocabulary exceeds
    // REGEX_CACHE_CAP: allow at least 2x the active working set before evicting
    // stale entries outside the current working set.
    let eviction_cap = REGEX_CACHE_CAP.max(sorted.len().saturating_mul(2));
    if cache.len() > eviction_cap {
        let active_cs: HashSet<&str> = sorted
            .iter()
            .filter(|e| e.case_sensitive)
            .map(|e| e.find_text.trim())
            .collect();
        let active_ci: HashSet<&str> = sorted
            .iter()
            .filter(|e| !e.case_sensitive)
            .map(|e| e.find_text.trim())
            .collect();
        cache
            .case_sensitive
            .retain(|k, _| active_cs.contains(k.as_str()));
        cache
            .case_insensitive
            .retain(|k, _| active_ci.contains(k.as_str()));
    }
    compiled
}

/// Match all rules against the *original* `text` in priority order, resolve
/// overlapping spans in favor of higher-priority rules, guard contraction
/// boundaries, and splice all accepted replacements into a single output
/// buffer (preserving `$` literally — no `Regex` expansion).
///
/// Matching against the original text eliminates cascading re-substitution
/// (e.g. `b.i.d.` → `twice daily` → `twice once daily`) and returns
/// `Cow::Borrowed(text)` with zero allocations when nothing matches.
fn apply_rules_single_pass<'a>(
    text: &'a str,
    rules: &[CompiledRule<'_>],
) -> (Cow<'a, str>, Vec<(usize, u32)>, u32) {
    if text.is_empty() || rules.is_empty() {
        return (Cow::Borrowed(text), Vec::new(), 0);
    }

    // Non-overlapping accepted spans keyed by `start` -> `(end, rule_idx)`.
    let mut accepted: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    let mut per_rule_counts = vec![0u32; rules.len()];

    for (rule_idx, rule) in rules.iter().enumerate() {
        for m in rule.regex.find_iter(text) {
            if rule.starts_with_word_char && is_contraction_suffix(text, m.start()) {
                continue;
            }
            let start = m.start();
            let end = m.end();
            // Reject if overlapping any previously accepted higher-priority span.
            if accepted
                .range(..=start)
                .next_back()
                .is_some_and(|(_, &(prev_end, _))| prev_end > start)
            {
                continue;
            }
            if accepted
                .range(start..)
                .next()
                .is_some_and(|(&next_start, _)| next_start < end)
            {
                continue;
            }
            accepted.insert(start, (end, rule_idx));
            per_rule_counts[rule_idx] += 1;
        }
    }

    if accepted.is_empty() {
        return (Cow::Borrowed(text), Vec::new(), 0);
    }

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut total = 0u32;
    for (start, (end, rule_idx)) in accepted {
        out.push_str(&text[cursor..start]);
        out.push_str(&rules[rule_idx].entry.replacement);
        cursor = end;
        total += 1;
    }
    out.push_str(&text[cursor..]);

    let applied_counts: Vec<(usize, u32)> = per_rule_counts
        .into_iter()
        .enumerate()
        .filter(|(_, count)| *count > 0)
        .collect();

    for &(rule_idx, count) in &applied_counts {
        let entry = rules[rule_idx].entry;
        // PHI: find/replace pairs are often patient names — log
        // count + category + lengths only.
        debug!(
            category = ?entry.category,
            count,
            find_len = entry.find_text.len(),
            replacement_len = entry.replacement.len(),
            "Applied vocabulary correction"
        );
    }

    (Cow::Owned(out), applied_counts, total)
}

/// Apply pre-compiled rules in place to a mutable `String` in a single
/// non-cascading pass, skipping `original_text` and `AppliedCorrection`
/// allocations.
fn apply_rules_in_place(text: &mut String, rules: &[CompiledRule<'_>]) -> u32 {
    let (replaced, _, total) = apply_rules_single_pass(text, rules);
    if let Cow::Owned(updated) = replaced {
        *text = updated;
    }
    total
}

/// Apply vocabulary corrections to raw STT text.
///
/// Returns a [`CorrectionResult`] containing the corrected text, the list of
/// corrections applied (with per-entry counts), and the total replacement count.
///
/// # Behaviour
///
/// - Empty text or empty entries → returns the input unchanged.
/// - Entries are sorted deterministically by priority (desc), character length
///   (desc), byte length (desc), text, case sensitivity, and ID before matching.
/// - All rules match against the original text and splice once in a single pass,
///   so higher-priority replacements are never re-substituted by lower-priority
///   rules.
/// - Matching uses word boundaries (`\b...\b` / `\B...\B`) and guards against
///   matching `\w`-starting rules inside English contractions (`I'm`, `we'll`).
/// - Regex patterns are compiled once per `(find_text, case_sensitive)` pair
///   and cached across calls.
/// - Entries with `enabled = false` or blank `find_text` are skipped.
pub fn apply_corrections(text: &str, entries: &[VocabularyEntry]) -> CorrectionResult {
    if text.is_empty() || entries.is_empty() {
        return CorrectionResult {
            original_text: text.to_string(),
            corrected_text: text.to_string(),
            corrections_applied: vec![],
            total_replacements: 0,
        };
    }

    let rules = prepare_rules(entries);
    if rules.is_empty() {
        return CorrectionResult {
            original_text: text.to_string(),
            corrected_text: text.to_string(),
            corrections_applied: vec![],
            total_replacements: 0,
        };
    }

    let (corrected, applied_counts, total) = apply_rules_single_pass(text, &rules);
    let applied: Vec<AppliedCorrection> = applied_counts
        .into_iter()
        .map(|(rule_idx, count)| {
            let entry = rules[rule_idx].entry;
            AppliedCorrection {
                find_text: entry.find_text.clone(),
                replacement: entry.replacement.clone(),
                category: entry.category.clone(),
                count,
            }
        })
        .collect();

    if total > 0 {
        info!(total_replacements = total, "Vocabulary corrections applied");
    }

    CorrectionResult {
        original_text: text.to_string(),
        corrected_text: corrected.into_owned(),
        corrections_applied: applied,
        total_replacements: total,
    }
}

/// Apply corrections consistently to a [`Transcript`].
///
/// Rules are sorted and resolved from the regex cache ONCE for the entire
/// transcript. When segments carry text, rules are prefiltered once against
/// the joined segment text, applied in place to each segment (preserving
/// speaker labels and segment boundaries), and `transcript.text` is derived
/// from the updated segments when any replacement occurs — preventing
/// double-counting or divergence between `segments` and `transcript.text`.
/// When `segments` are absent/empty, rules apply directly to `transcript.text`.
pub fn apply_to_transcript(transcript: &mut Transcript, entries: &[VocabularyEntry]) -> u32 {
    if entries.is_empty() {
        return 0;
    }
    let rules = prepare_rules(entries);
    if rules.is_empty() {
        return 0;
    }

    let has_segment_text = transcript.segments.iter().any(|s| !s.text.is_empty());
    let total = if !has_segment_text {
        apply_rules_in_place(&mut transcript.text, &rules)
    } else {
        // Prefilter once across all segments (joined by `\n`, a neutral `\W`
        // boundary for both `\b` and `\B`) so multi-segment transcripts with
        // large vocabularies only evaluate rules that actually appear.
        let filtered: Vec<CompiledRule<'_>>;
        let active_rules: &[CompiledRule<'_>] = if transcript.segments.len() > 1 {
            let total_len: usize = transcript
                .segments
                .iter()
                .map(|s| s.text.len().saturating_add(1))
                .sum();
            let mut combined = String::with_capacity(total_len);
            for (idx, seg) in transcript.segments.iter().enumerate() {
                if idx > 0 {
                    combined.push('\n');
                }
                combined.push_str(&seg.text);
            }
            filtered = rules
                .iter()
                .filter(|r| r.regex.is_match(&combined))
                .cloned()
                .collect();
            &filtered
        } else {
            &rules
        };

        let mut seg_total = 0u32;
        for seg in transcript.segments.iter_mut() {
            seg_total += apply_rules_in_place(&mut seg.text, active_rules);
        }
        if seg_total > 0 {
            if crate::transcript_post::is_cohere_transcript(transcript) {
                transcript.text = transcript
                    .segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect();
            } else {
                transcript.text = transcript
                    .segments
                    .iter()
                    .map(|s| s.text.trim())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
            }
        }
        seg_total
    };

    if total > 0 {
        info!(total_replacements = total, "Vocabulary corrections applied");
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use medical_core::types::vocabulary::VocabularyCategory;
    use uuid::Uuid;

    fn entry(find: &str, replace: &str) -> VocabularyEntry {
        VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: find.to_string(),
            replacement: replace.to_string(),
            category: VocabularyCategory::General,
            case_sensitive: false,
            priority: 0,
            enabled: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn empty_text_returns_unchanged() {
        let result = apply_corrections("", &[entry("htn", "hypertension")]);
        assert_eq!(result.corrected_text, "");
        assert_eq!(result.total_replacements, 0);
    }

    #[test]
    fn empty_entries_returns_unchanged() {
        let result = apply_corrections("patient has htn", &[]);
        assert_eq!(result.corrected_text, "patient has htn");
        assert_eq!(result.total_replacements, 0);
    }

    #[test]
    fn basic_replacement() {
        let entries = vec![entry("htn", "hypertension")];
        let result = apply_corrections("patient has htn", &entries);
        assert_eq!(result.corrected_text, "patient has hypertension");
        assert_eq!(result.total_replacements, 1);
        assert_eq!(result.corrections_applied.len(), 1);
        assert_eq!(result.corrections_applied[0].find_text, "htn");
        assert_eq!(result.corrections_applied[0].count, 1);
    }

    #[test]
    fn word_boundary_prevents_partial_match() {
        let entries = vec![entry("htn", "hypertension")];
        let result = apply_corrections("washington is a city", &entries);
        assert_eq!(result.corrected_text, "washington is a city");
        assert_eq!(result.total_replacements, 0);
    }

    #[test]
    fn case_insensitive_by_default() {
        let entries = vec![entry("htn", "hypertension")];
        let result = apply_corrections("patient has HTN", &entries);
        assert_eq!(result.corrected_text, "patient has hypertension");
        assert_eq!(result.total_replacements, 1);
    }

    #[test]
    fn case_sensitive_when_set() {
        let mut e = entry("HTN", "hypertension");
        e.case_sensitive = true;
        let entries = vec![e];

        let result = apply_corrections("patient has htn and HTN", &entries);
        assert_eq!(result.corrected_text, "patient has htn and hypertension");
        assert_eq!(result.total_replacements, 1);
    }

    #[test]
    fn higher_priority_applied_first() {
        let mut e1 = entry("cp", "chest pain");
        e1.priority = 0;
        let mut e2 = entry("sob", "shortness of breath");
        e2.priority = 10;

        let entries = vec![e1, e2];
        let result = apply_corrections("patient reports sob and cp", &entries);
        assert_eq!(
            result.corrected_text,
            "patient reports shortness of breath and chest pain"
        );
        assert_eq!(result.total_replacements, 2);
        assert_eq!(result.corrections_applied[0].find_text, "sob");
        assert_eq!(result.corrections_applied[1].find_text, "cp");
    }

    #[test]
    fn longer_match_before_shorter_at_same_priority() {
        let e1 = entry("dm", "diabetes mellitus");
        let e2 = entry("dm type 2", "diabetes mellitus type 2");
        let entries = vec![e1, e2];
        let result = apply_corrections("patient has dm type 2", &entries);
        assert_eq!(
            result.corrected_text,
            "patient has diabetes mellitus type 2"
        );
    }

    #[test]
    fn disabled_entries_skipped() {
        let mut e = entry("htn", "hypertension");
        e.enabled = false;
        let entries = vec![e];
        let result = apply_corrections("patient has htn", &entries);
        assert_eq!(result.corrected_text, "patient has htn");
        assert_eq!(result.total_replacements, 0);
    }

    #[test]
    fn multiple_occurrences_counted() {
        let entries = vec![entry("htn", "hypertension")];
        let result = apply_corrections("htn noted, also htn related issues", &entries);
        assert_eq!(
            result.corrected_text,
            "hypertension noted, also hypertension related issues"
        );
        assert_eq!(result.total_replacements, 2);
        assert_eq!(result.corrections_applied[0].count, 2);
    }

    #[test]
    fn multiple_different_corrections() {
        let entries = vec![
            entry("htn", "hypertension"),
            entry("dm", "diabetes mellitus"),
        ];
        let result = apply_corrections("patient has htn and dm", &entries);
        assert_eq!(
            result.corrected_text,
            "patient has hypertension and diabetes mellitus"
        );
        assert_eq!(result.total_replacements, 2);
        assert_eq!(result.corrections_applied.len(), 2);
    }

    #[test]
    fn preserves_original_text() {
        let entries = vec![entry("htn", "hypertension")];
        let result = apply_corrections("patient has htn", &entries);
        assert_eq!(result.original_text, "patient has htn");
        assert_eq!(result.corrected_text, "patient has hypertension");
    }

    fn segment(text: &str, speaker: Option<&str>) -> medical_core::types::stt::TranscriptSegment {
        medical_core::types::stt::TranscriptSegment {
            start: 0.0,
            end: 1.0,
            text: text.to_string(),
            speaker: speaker.map(str::to_string),
            confidence: None,
        }
    }

    fn transcript_with(
        flat: &str,
        segs: Vec<medical_core::types::stt::TranscriptSegment>,
    ) -> Transcript {
        Transcript {
            text: flat.to_string(),
            segments: segs,
            language: None,
            duration_seconds: None,
            provider: "test".to_string(),
            metadata: serde_json::Value::Null,
        }
    }

    /// Regression (real-world report): a recording with diarization OFF
    /// produced no speaker labels, so the stored transcript was built from
    /// the FLAT text — which was never corrected — and every vocabulary
    /// correction (e.g. SAS → MOA) silently vanished from the transcript
    /// and the SOAP note generated from it.
    #[test]
    fn flat_text_corrected_when_no_speaker_labels() {
        let entries = vec![entry("SAS", "MOA")];
        let mut t = transcript_with(
            "I will do that and call SAS on Monday. I'll book an appointment with SAS.",
            vec![
                segment("I will do that and call SAS on Monday.", None),
                segment("I'll book an appointment with SAS.", None),
            ],
        );
        let total = apply_to_transcript(&mut t, &entries);
        assert_eq!(total, 2, "two occurrences counted once across derived text");
        assert_eq!(
            t.text,
            "I will do that and call MOA on Monday. I'll book an appointment with MOA."
        );
        assert_eq!(t.segments[0].text, "I will do that and call MOA on Monday.");
        assert_eq!(t.segments[1].text, "I'll book an appointment with MOA.");
    }

    #[test]
    fn both_representations_corrected_when_speakers_present() {
        let entries = vec![entry("htn", "hypertension")];
        let mut t = transcript_with(
            "patient has htn",
            vec![segment("patient has htn", Some("Speaker 1"))],
        );
        apply_to_transcript(&mut t, &entries);
        assert_eq!(t.text, "patient has hypertension");
        assert_eq!(t.segments[0].text, "patient has hypertension");
    }

    #[test]
    fn flat_corrected_even_with_no_segments() {
        // Some STT paths return flat text only — the segment loop is a
        // no-op and the flat correction is the only one that matters.
        let entries = vec![entry("htn", "hypertension")];
        let mut t = transcript_with("patient has htn", vec![]);
        let total = apply_to_transcript(&mut t, &entries);
        assert_eq!(total, 1);
        assert_eq!(t.text, "patient has hypertension");
    }

    #[test]
    fn replacement_preserves_dollar_signs_literally() {
        let entries = vec![
            entry("copay", "$50"),
            entry("refund", "$0 or $1 (${amount})"),
        ];
        let result = apply_corrections("patient owes copay, refund pending", &entries);
        assert_eq!(
            result.corrected_text,
            "patient owes $50, $0 or $1 (${amount}) pending"
        );
        assert_eq!(result.total_replacements, 2);
    }

    #[test]
    fn matches_terms_starting_or_ending_with_punctuation() {
        let entries = vec![
            entry("Dr.", "Doctor"),
            entry("b.i.d.", "twice daily"),
            entry("q.d.", "once daily"),
            entry("+ve", "positive"),
        ];
        let result = apply_corrections(
            "Dr. Smith prescribed amoxicillin b.i.d., aspirin q.d.; strep +ve.",
            &entries,
        );
        assert_eq!(
            result.corrected_text,
            "Doctor Smith prescribed amoxicillin twice daily, aspirin once daily; strep positive."
        );
        assert_eq!(result.total_replacements, 4);
    }

    #[test]
    fn punctuation_edged_terms_do_not_match_inside_words() {
        let entries = vec![entry("Dr.", "Doctor"), entry("+ve", "positive")];
        let result = apply_corrections("visit dr.com or note A+ve or +ve2", &entries);
        assert_eq!(result.corrected_text, "visit dr.com or note A+ve or +ve2");
        assert_eq!(result.total_replacements, 0);
    }

    #[test]
    fn empty_find_text_is_ignored() {
        let entries = vec![entry("", "should-not-insert")];
        let result = apply_corrections("patient stable", &entries);
        assert_eq!(result.corrected_text, "patient stable");
        assert_eq!(result.total_replacements, 0);
    }

    /// Serializes tests that assert on process-global `REGEX_CACHE` state so the
    /// eviction test cannot clear entries mid-assertion in the cache-reuse test.
    static CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn regex_cache_reuses_arc_and_separates_case_sensitivity() {
        let _guard = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut cs = entry("CACHE_TEST_TOKEN", "Exact");
        cs.case_sensitive = true;
        let ci = entry("CACHE_TEST_TOKEN", "Insensitive");

        let first_entries = [cs.clone(), ci.clone()];
        let second_entries = [cs, ci];
        let rules_first = prepare_rules(&first_entries);
        let rules_second = prepare_rules(&second_entries);
        assert_eq!(rules_first.len(), 2);
        assert_eq!(rules_second.len(), 2);

        // Cache hits return the same Arc<Regex> without recompiling or cloning.
        let cs_first = rules_first
            .iter()
            .find(|r| r.entry.case_sensitive)
            .expect("cs rule");
        let cs_second = rules_second
            .iter()
            .find(|r| r.entry.case_sensitive)
            .expect("cs rule");
        let ci_first = rules_first
            .iter()
            .find(|r| !r.entry.case_sensitive)
            .expect("ci rule");
        let ci_second = rules_second
            .iter()
            .find(|r| !r.entry.case_sensitive)
            .expect("ci rule");

        assert!(Arc::ptr_eq(&cs_first.regex, &cs_second.regex));
        assert!(Arc::ptr_eq(&ci_first.regex, &ci_second.regex));
        assert!(!Arc::ptr_eq(&cs_first.regex, &ci_first.regex));
    }

    #[test]
    fn apply_to_transcript_multi_segment_matches_apply_corrections() {
        let mut disabled = entry("bp", "blood pressure");
        disabled.enabled = false;
        let mut high_prio = entry("dm", "diabetes mellitus");
        high_prio.priority = 1;
        let mut longer_same_prio = entry("dm type 2", "diabetes mellitus type 2");
        longer_same_prio.priority = 1;
        let dollar = entry("copay", "$25");

        let entries = vec![
            disabled,
            high_prio,
            longer_same_prio,
            dollar,
            entry("", "x"),
        ];
        let seg_texts = [
            "Patient has dm type 2 and stable bp.",
            "Discussed dm management and copay of copay.",
            "No matching abbreviations here.",
        ];
        let flat = seg_texts.join(" ");
        let expected_segs: Vec<String> = seg_texts
            .iter()
            .map(|s| apply_corrections(s, &entries).corrected_text)
            .collect();
        let expected_flat = apply_corrections(&flat, &entries).corrected_text;

        let mut transcript = transcript_with(
            &flat,
            seg_texts
                .iter()
                .map(|s| segment(s, Some("Speaker 1")))
                .collect(),
        );
        let total = apply_to_transcript(&mut transcript, &entries);
        // 1 ("dm type 2") + 1 ("dm") + 2 ("copay") = 4 (no double counting).
        assert_eq!(total, 4);
        let actual_segs: Vec<String> = transcript.segments.iter().map(|s| s.text.clone()).collect();
        assert_eq!(actual_segs, expected_segs);
        assert_eq!(transcript.text, expected_flat);
    }

    #[test]
    fn single_pass_prevents_cascading_resubstitution() {
        let entries = vec![
            entry("b.i.d.", "twice daily"),
            entry("daily", "once daily"),
            entry("Dr. Smith", "Dr. John Smith"),
            entry("Dr.", "Doctor"),
            entry("c diff", "C. difficile"),
            entry("C.", "Celsius"),
        ];
        let result = apply_corrections(
            "Dr. Smith prescribed amoxicillin 500 mg b.i.d. for c diff; monitor daily.",
            &entries,
        );
        assert_eq!(
            result.corrected_text,
            "Dr. John Smith prescribed amoxicillin 500 mg twice daily for C. difficile; monitor once daily."
        );
        assert_eq!(result.total_replacements, 4);
    }

    #[test]
    fn contraction_boundary_guard_preserves_contractions_and_possessives() {
        let entries = vec![
            entry("m", "male"),
            entry("d", "day"),
            entry("ll", "lower lobe"),
            entry("re", "regarding"),
            entry("s", "seconds"),
            entry("htn", "hypertension"),
        ];
        let result = apply_corrections(
            "I'm sure we'll check you’re fine, patient's 'htn' and m 45.",
            &entries,
        );
        assert_eq!(
            result.corrected_text,
            "I'm sure we'll check you’re fine, patient's 'hypertension' and male 45."
        );
        assert_eq!(result.total_replacements, 2);
    }

    #[test]
    fn whitespace_only_and_padded_find_text_handled_safely() {
        let entries = vec![entry("   ", "NOPE"), entry("  htn  ", "hypertension")];
        let result = apply_corrections("patient has htn today", &entries);
        assert_eq!(result.corrected_text, "patient has hypertension today");
        assert_eq!(result.total_replacements, 1);
    }

    #[test]
    fn apply_to_transcript_preserves_cohere_spacing_and_no_divergence() {
        let entries = vec![entry("htn", "hypertension"), entry("dm type 2", "T2DM")];
        let mut t = transcript_with(
            "Patient has htn and dm type 2.",
            vec![
                segment("Patient has htn ", Some("Speaker 1")),
                segment("and dm ", Some("Speaker 1")),
                segment("type 2.", Some("Speaker 2")),
            ],
        );
        t.provider = "cohere-local".to_string();
        let total = apply_to_transcript(&mut t, &entries);
        assert_eq!(total, 1);
        assert_eq!(t.segments[0].text, "Patient has hypertension ");
        assert_eq!(t.segments[1].text, "and dm ");
        assert_eq!(t.segments[2].text, "type 2.");
        // Derived flat text stays consistent with segments (no cross-segment
        // divergence where flat says "T2DM" while segments say "dm" / "type 2").
        assert_eq!(t.text, "Patient has hypertension and dm type 2.");
    }

    #[test]
    fn char_length_sorting_prefers_longer_unicode_phrase() {
        // "café" is 4 chars (5 bytes), "abcd" is 4 chars (4 bytes), "caféx" is 5 chars.
        let e_short = entry("café", "SHORT");
        let e_long = entry("café au", "LONG");
        let result = apply_corrections("café au lait", &[e_short, e_long]);
        assert_eq!(result.corrected_text, "LONG lait");
    }

    #[test]
    fn regex_cache_eviction_retains_working_set_above_cap() {
        // Use an isolated cache bucket so parallel unit tests calling
        // `prepare_rules` with tiny vocabularies cannot race on the global
        // cache between assertions.
        let mut cache = RegexCacheBuckets::default();

        // Insert > REGEX_CACHE_CAP unique entries — cache must not thrash
        // while the active working set stays within 2x working-set cap.
        let batch: Vec<VocabularyEntry> = (0..(REGEX_CACHE_CAP + 32))
            .map(|i| entry(&format!("evict_probe_term_{i}"), "replaced"))
            .collect();
        let rules_first = prepare_rules_with_cache(&batch, &mut cache);
        let rules_second = prepare_rules_with_cache(&batch, &mut cache);
        assert_eq!(rules_first.len(), batch.len());
        assert_eq!(cache.len(), batch.len());
        assert!(Arc::ptr_eq(&rules_first[0].regex, &rules_second[0].regex));

        // Subsequent small working set trims the cache back down to <= cap.
        let small = vec![entry("evict_probe_term_0", "replaced")];
        let kept = prepare_rules_with_cache(&small, &mut cache);
        assert_eq!(kept.len(), 1);
        assert!(cache.len() <= REGEX_CACHE_CAP);
        assert!(cache.case_insensitive.contains_key("evict_probe_term_0"));
    }
}
