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
use std::collections::{HashMap, HashSet};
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

/// Choose the zero-width boundary anchor for an edge character of `find_text`:
/// - `\b` when the edge char is a word character (`\w`), preventing matches
///   adjacent to another word character.
/// - `\B` when the edge char is a non-word character (`\W`, e.g. `.` in `Dr.`
///   or `+` in `+ve`), which holds iff the outside neighbor is also non-word
///   (whitespace, punctuation, or start/end of string) and never a word char.
fn edge_boundary(ch: char) -> &'static str {
    let mut buf = [0u8; 4];
    if WORD_CHAR_RE.is_match(ch.encode_utf8(&mut buf)) {
        r"\b"
    } else {
        r"\B"
    }
}

fn compile_entry_regex(find_text: &str, case_sensitive: bool) -> Option<Regex> {
    let first = find_text.chars().next()?;
    let last = find_text.chars().next_back()?;
    let escaped = regex::escape(find_text);
    let lead = edge_boundary(first);
    let trail = edge_boundary(last);
    let flags = if case_sensitive { "" } else { "(?i)" };
    Regex::new(&format!("{flags}{lead}{escaped}{trail}")).ok()
}

/// Pre-sorted, regex-compiled vocabulary rule ready for repeated application
/// across many transcript segments without re-sorting or re-locking the cache.
struct CompiledRule<'a> {
    entry: &'a VocabularyEntry,
    regex: Arc<Regex>,
}

/// Filter to enabled non-empty entries, sort by priority (desc) then match
/// length (desc), and resolve each rule's `Arc<Regex>` under a single lock
/// acquisition.
fn prepare_rules(entries: &[VocabularyEntry]) -> Vec<CompiledRule<'_>> {
    let mut sorted: Vec<&VocabularyEntry> = entries
        .iter()
        .filter(|e| e.enabled && !e.find_text.is_empty())
        .collect();
    if sorted.is_empty() {
        return Vec::new();
    }
    sorted.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.find_text.len().cmp(&a.find_text.len()))
    });

    let mut compiled: Vec<CompiledRule<'_>> = Vec::with_capacity(sorted.len());
    let mut cache = REGEX_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for entry in &sorted {
        let bucket = cache.bucket_mut(entry.case_sensitive);
        let pattern = if let Some(existing) = bucket.get(entry.find_text.as_str()) {
            existing.clone()
        } else {
            let created = compile_entry_regex(&entry.find_text, entry.case_sensitive).map(Arc::new);
            bucket.insert(entry.find_text.clone(), created.clone());
            created
        };
        if let Some(regex) = pattern {
            compiled.push(CompiledRule { entry, regex });
        }
    }
    // Bound growth: trim entries outside the current working set in O(C + E)
    // using borrowed `&str` sets (zero key allocations).
    if cache.len() > REGEX_CACHE_CAP {
        let active_cs: HashSet<&str> = sorted
            .iter()
            .filter(|e| e.case_sensitive)
            .map(|e| e.find_text.as_str())
            .collect();
        let active_ci: HashSet<&str> = sorted
            .iter()
            .filter(|e| !e.case_sensitive)
            .map(|e| e.find_text.as_str())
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

/// Single-pass count + literal replacement (equivalent to `NoExpand`,
/// preserving `$` literally). Returns `Cow::Borrowed(text)` with count `0`
/// when no match is found, avoiding any allocation on non-matching rules.
fn replace_all_counted<'a>(re: &Regex, text: &'a str, replacement: &str) -> (Cow<'a, str>, u32) {
    let mut it = re.find_iter(text);
    let Some(first) = it.next() else {
        return (Cow::Borrowed(text), 0);
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..first.start()]);
    out.push_str(replacement);
    let mut last_end = first.end();
    let mut count = 1u32;
    for m in it {
        count += 1;
        out.push_str(&text[last_end..m.start()]);
        out.push_str(replacement);
        last_end = m.end();
    }
    out.push_str(&text[last_end..]);
    (Cow::Owned(out), count)
}

/// Apply pre-compiled rules in place to a mutable `String`, skipping
/// `original_text` and `AppliedCorrection` allocations (used on the
/// transcription hot path where only corrected text and total count are used).
fn apply_rules_in_place(text: &mut String, rules: &[CompiledRule<'_>]) -> u32 {
    if text.is_empty() || rules.is_empty() {
        return 0;
    }
    let mut total = 0u32;
    for rule in rules {
        let (replaced, count) = replace_all_counted(&rule.regex, text, &rule.entry.replacement);
        if count > 0 {
            *text = replaced.into_owned();
            total += count;
            // PHI: find/replace pairs are often patient names — log
            // count + category + lengths only.
            debug!(
                category = ?rule.entry.category,
                count,
                find_len = rule.entry.find_text.len(),
                replacement_len = rule.entry.replacement.len(),
                "Applied vocabulary correction"
            );
        }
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
/// - Entries are sorted by priority (desc) then match length (desc) before
///   application, so "dm type 2" matches before "dm" at the same priority.
/// - Matching uses word boundaries (`\b...\b`) — "washington" does not match
///   an entry for "washing".
/// - Regex patterns are compiled once per `(find_text, case_sensitive)` pair
///   and cached across calls.
/// - Entries with `enabled = false` are skipped.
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

    let mut corrected = Cow::Borrowed(text);
    let mut applied = Vec::new();
    let mut total = 0u32;

    for rule in &rules {
        let (replaced, count) =
            replace_all_counted(&rule.regex, corrected.as_ref(), &rule.entry.replacement);
        if count > 0 {
            corrected = Cow::Owned(replaced.into_owned());
            total += count;
            applied.push(AppliedCorrection {
                find_text: rule.entry.find_text.clone(),
                replacement: rule.entry.replacement.clone(),
                category: rule.entry.category.clone(),
                count,
            });
            // PHI: find/replace pairs are often patient names — log
            // count + category + lengths only, mirroring the adjacent
            // info!(total_replacements = …) summary.
            debug!(
                category = ?rule.entry.category,
                count,
                find_len = rule.entry.find_text.len(),
                replacement_len = rule.entry.replacement.len(),
                "Applied vocabulary correction"
            );
        }
    }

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

/// Apply corrections to BOTH representations of a transcript: every
/// segment's text AND the flat `text` field.
///
/// Rules are sorted and resolved from the regex cache ONCE for the entire
/// transcript (rather than per segment), and segments are updated in place
/// without allocating discarded `original_text` or `AppliedCorrection` records.
///
/// The stored/displayed transcript is rebuilt from segments when any
/// speaker label exists, and from the flat `text` otherwise — so
/// correcting only one representation silently discards every correction
/// whenever the other is the one stored (the no-speaker case: diarization
/// off, or it detected no speakers). Returns total replacements across
/// both representations (informational only — they cover the same audio,
/// so a word corrected in both counts twice).
pub fn apply_to_transcript(transcript: &mut Transcript, entries: &[VocabularyEntry]) -> u32 {
    if entries.is_empty() {
        return 0;
    }
    let rules = prepare_rules(entries);
    if rules.is_empty() {
        return 0;
    }

    let mut total: u32 = 0;
    for seg in transcript.segments.iter_mut() {
        total += apply_rules_in_place(&mut seg.text, &rules);
    }
    if !transcript.text.is_empty() {
        total += apply_rules_in_place(&mut transcript.text, &rules);
    }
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
        assert_eq!(total, 4, "two occurrences in each representation");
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
        // 1 ("dm type 2") + 1 ("dm") + 2 ("copay") = 4 in segments, + 4 in flat = 8.
        assert_eq!(total, 8);
        let actual_segs: Vec<String> = transcript.segments.iter().map(|s| s.text.clone()).collect();
        assert_eq!(actual_segs, expected_segs);
        assert_eq!(transcript.text, expected_flat);
    }

    #[test]
    fn regex_cache_eviction_retains_working_set_above_cap() {
        let _guard = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Insert > REGEX_CACHE_CAP unique entries to exercise the HashSet-based
        // retain path and verify the active working set remains intact.
        let batch: Vec<VocabularyEntry> = (0..(REGEX_CACHE_CAP + 32))
            .map(|i| entry(&format!("evict_probe_term_{i}"), "replaced"))
            .collect();
        let rules = prepare_rules(&batch);
        assert_eq!(rules.len(), batch.len());

        // Subsequent small working set trims the cache back down to <= cap.
        let small = vec![entry("evict_probe_term_0", "replaced")];
        let kept = prepare_rules(&small);
        assert_eq!(kept.len(), 1);
        let cache = REGEX_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(cache.len() <= REGEX_CACHE_CAP);
        assert!(cache.case_insensitive.contains_key("evict_probe_term_0"));
    }
}
