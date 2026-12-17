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

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use tracing::{debug, info};

use medical_core::types::stt::Transcript;
use medical_core::types::vocabulary::{AppliedCorrection, CorrectionResult, VocabularyEntry};

/// Persistent process-wide regex cache keyed by `(find_text, case_sensitive)`.
/// Recompiling 100+ regexes on every transcription was a hot-path cost; this
/// cache lets a stable vocabulary compile once and reuse across calls. The
/// key is the find text + case-sensitivity, so editing an entry's find text
/// compiles a new regex under a new key (the old one is benignly retained).
/// Bounded to 1024 entries to avoid unbounded growth if entries churn.
type RegexCache = Mutex<HashMap<(String, bool), Option<Regex>>>;
static REGEX_CACHE: LazyLock<RegexCache> = LazyLock::new(|| Mutex::new(HashMap::new()));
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
///   and cached for the duration of this call.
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

    let mut sorted: Vec<&VocabularyEntry> = entries.iter().filter(|e| e.enabled).collect();
    sorted.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.find_text.len().cmp(&a.find_text.len()))
    });

    let mut corrected = text.to_string();
    let mut applied = Vec::new();
    let mut total = 0u32;

    // Compile (or fetch from the process cache) each entry's regex. The cache
    // is shared across calls so a stable vocabulary pays the compile cost once.
    let mut compiled: Vec<(&VocabularyEntry, Option<Regex>)> = Vec::with_capacity(sorted.len());
    {
        let mut cache = REGEX_CACHE.lock().expect("regex cache poisoned");
        for entry in &sorted {
            let key = (entry.find_text.clone(), entry.case_sensitive);
            let pattern = cache.entry(key).or_insert_with(|| {
                let first = entry.find_text.chars().next()?;
                let last = entry.find_text.chars().next_back()?;
                let escaped = regex::escape(&entry.find_text);
                let lead = edge_boundary(first);
                let trail = edge_boundary(last);
                let pat = format!("{lead}{escaped}{trail}");
                let flags = if entry.case_sensitive { "" } else { "(?i)" };
                Regex::new(&format!("{flags}{pat}")).ok()
            });
            compiled.push((entry, pattern.clone()));
        }
        // Bound growth: if the cache has far exceeded the working set, trim it.
        if cache.len() > REGEX_CACHE_CAP {
            cache.retain(|k, _| {
                compiled
                    .iter()
                    .any(|(e, _)| (e.find_text.clone(), e.case_sensitive) == *k)
            });
        }
    }

    for (entry, pattern) in compiled {
        if let Some(re) = pattern {
            let count = re.find_iter(&corrected).count();
            if count > 0 {
                corrected = re
                    .replace_all(&corrected, regex::NoExpand(entry.replacement.as_str()))
                    .into_owned();
                total += count as u32;
                applied.push(AppliedCorrection {
                    find_text: entry.find_text.clone(),
                    replacement: entry.replacement.clone(),
                    category: entry.category.clone(),
                    count: count as u32,
                });
                // PHI: find/replace pairs are often patient names — log
                // count + category + lengths only, mirroring the adjacent
                // info!(total_replacements = …) summary.
                debug!(
                    category = ?entry.category,
                    count,
                    find_len = entry.find_text.len(),
                    replacement_len = entry.replacement.len(),
                    "Applied vocabulary correction"
                );
            }
        }
    }

    if total > 0 {
        info!(total_replacements = total, "Vocabulary corrections applied");
    }

    CorrectionResult {
        original_text: text.to_string(),
        corrected_text: corrected,
        corrections_applied: applied,
        total_replacements: total,
    }
}

/// Apply corrections to BOTH representations of a transcript: every
/// segment's text AND the flat `text` field.
///
/// The stored/displayed transcript is rebuilt from segments when any
/// speaker label exists, and from the flat `text` otherwise — so
/// correcting only one representation silently discards every correction
/// whenever the other is the one stored (the no-speaker case: diarization
/// off, or it detected no speakers). Returns total replacements across
/// both representations (informational only — they cover the same audio,
/// so a word corrected in both counts twice).
pub fn apply_to_transcript(transcript: &mut Transcript, entries: &[VocabularyEntry]) -> u32 {
    let mut total: u32 = 0;
    for seg in transcript.segments.iter_mut() {
        let result = apply_corrections(&seg.text, entries);
        total += result.total_replacements;
        seg.text = result.corrected_text;
    }
    if !transcript.text.is_empty() {
        let result = apply_corrections(&transcript.text, entries);
        total += result.total_replacements;
        transcript.text = result.corrected_text;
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
}
