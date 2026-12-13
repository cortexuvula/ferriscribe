//! BC MSP ICD-9 diagnostic code list, bundled at compile time.
//!
//! The canonical list of ICD-9 diagnostic codes accepted by BC's Medical
//! Services Plan for physician-claim billing. The data is embedded via
//! [`include_str!`] from `crates/core/icd9_codes.json` (sourced from the
//! Province of British Columbia) and parsed once into a [`LazyLock`].
//!
//! # Why this exists
//!
//! BC MSP still uses ICD-9 (not ICD-10) diagnostic codes for physician
//! billing. The SOAP generator constrains the LLM to this accepted list so
//! it selects from valid codes rather than fabricating from parametric
//! memory. The frontend separately validates any emitted code against the
//! same set and flags unknowns.
//!
//! # Layout
//!
//! The JSON keeps a `metadata` block (source attribution, Teleplan
//! submission note) for the compliance trail; only the `codes` array is
//! modeled at runtime.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use serde::Deserialize;

/// Bundled ICD-9 JSON ( Province of British Columbia, Medical Services Plan).
const ICD9_JSON: &str = include_str!("../icd9_codes.json");

/// A single ICD-9 diagnostic code entry.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Icd9Entry {
    /// Bare ICD-9 code as published (e.g. `"847.2"`, `"V70.0"`, `"01A"`).
    pub code: String,
    /// Official MSP description, uppercased in the source.
    pub description: String,
    /// ICD-9 chapter / MSP-additional group label.
    pub category: String,
}

#[derive(Debug, Deserialize)]
struct Icd9File {
    codes: Vec<Icd9Entry>,
}

/// All 7,122 ICD-9 entries, parsed once from the bundled JSON.
///
/// Descriptions in [`Icd9Entry::description`] are stored verbatim from the
/// MSP source. Because ~43% of dotted child codes carry only terse
/// hierarchical fragments (e.g. `847.2` = `"LUMBAR"`, `401.9` = `"NOT
/// SPECIFIED AS MALIGNANT OR BENIGN"`), parent-qualified descriptions are
/// precomputed in parallel in [`QUALIFIED_DESCRIPTIONS`] and exposed via
/// [`qualified_description`], [`qualified_description_for`], and
/// [`qualified_descriptions`].
static ENTRIES: LazyLock<Vec<Icd9Entry>> = LazyLock::new(|| {
    let file: Icd9File = serde_json::from_str(ICD9_JSON).expect("icd9_codes.json must parse");
    file.codes
});

/// Set of bare codes for O(1) membership tests. Uses the code string
/// verbatim — callers must normalize before lookup if they are stripping
/// leading zeros (see [`normalize_code`]).
static CODE_SET: LazyLock<BTreeSet<String>> =
    LazyLock::new(|| ENTRIES.iter().map(|e| e.code.clone()).collect());

/// HashMap index: code → entry, for O(1) [`find_by_code`] lookups.
/// Replaces the previous O(n) linear scan that ran per baseline code
/// and per frontend-validated code.
static CODE_INDEX: LazyLock<HashMap<String, &'static Icd9Entry>> =
    LazyLock::new(|| ENTRIES.iter().map(|e| (e.code.clone(), e)).collect());

/// HashMap index: code → entry index (usize), for O(1) position lookups.
/// The selector needs the index (not the entry ref) to access parallel
/// arrays like `DESC_TOKEN_SETS`. Without this, it had to do an O(7,122)
/// linear scan per regex-matched code.
static CODE_TO_IDX: LazyLock<HashMap<String, usize>> = LazyLock::new(|| {
    ENTRIES
        .iter()
        .enumerate()
        .map(|(i, e)| (e.code.clone(), i))
        .collect()
});

/// Generic leading modifiers that do NOT carry the clinical subject on
/// their own (e.g. `003.8` "OTHER" under `003` "OTHER SALMONELLA INFECTIONS",
/// or `910.6` "SUPERFICIAL FOREIGN BODY..." under `910` "SUPERFICIAL INJURY
/// OF FACE, NECK AND SCALP EXCEPT EYE"). Sharing one of these leading words
/// does NOT make a child description self-contained.
const GENERIC_PARENT_LEADERS: &[&str] = &[
    "OTHER",
    "UNSPECIFIED",
    "SPECIFIED",
    "CERTAIN",
    "GENERAL",
    "SPECIAL",
    "MULTIPLE",
    "SINGLE",
    "SUPERFICIAL",
];

/// Build the parent-qualified display/search description for a single entry.
///
/// Dotted child codes whose 3-char parent exists in [`CODE_INDEX`] are
/// prefixed with `"<parent description>: <child description>"` unless the
/// child already opens with the parent's clinical subject (avoiding
/// duplication such as `"DIABETES MELLITUS: DIABETES WITH RENAL ..."`).
/// Uses `": "` (never `" — "`) so it cannot collide with the prompt's
/// `"  <code> — <desc>"` separator.
fn qualify_description(code: &str, raw_desc: &str) -> String {
    let Some((parent_code, _)) = code.split_once('.') else {
        return raw_desc.to_string();
    };
    let Some(parent) = CODE_INDEX.get(parent_code) else {
        return raw_desc.to_string();
    };
    let parent_desc = parent.description.trim();
    let child_desc = raw_desc.trim();
    if parent_desc.is_empty() || child_desc.is_empty() {
        return raw_desc.to_string();
    }
    if child_desc.starts_with(parent_desc) {
        return child_desc.to_string();
    }
    if let Some(parent_first) = parent_desc.split_whitespace().next() {
        let parent_stem = parent_first.trim_end_matches([',', ';', ':']);
        let mut child_words = child_desc.split_whitespace();
        if let (Some(child_first), Some(_second)) = (child_words.next(), child_words.next()) {
            let child_stem = child_first.trim_end_matches([',', ';', ':']);
            if parent_stem.len() >= 4
                && !GENERIC_PARENT_LEADERS.contains(&parent_stem)
                && child_stem == parent_stem
            {
                return child_desc.to_string();
            }
        }
    }
    format!("{parent_desc}: {child_desc}")
}

/// Parent-qualified descriptions, indexed in parallel with [`ENTRIES`].
/// Computed once on first access so prompt formatting, Tauri commands,
/// search tools, and the inverted index share one canonical view.
static QUALIFIED_DESCRIPTIONS: LazyLock<Vec<String>> = LazyLock::new(|| {
    ENTRIES
        .iter()
        .map(|e| qualify_description(&e.code, &e.description))
        .collect()
});

/// Pre-tokenized (lowercased) description token sets, one per entry.
/// Built from [`QUALIFIED_DESCRIPTIONS`] so dotted child entries inherit
/// their parent's clinical terms (e.g. `"hypertension"` matches `401.9`,
/// `"sprain"` matches `847.2`), then enriched with medical synonyms so terse
/// MSP descriptions match lay-language transcripts (e.g. "CERVICALGIA"
/// gains "neck" and "pain"). Avoids re-tokenizing all 7,122 descriptions on
/// every SOAP generation. Allocated once; the selector reads these without
/// allocation.
static DESC_TOKEN_SETS: LazyLock<Vec<HashSet<String>>> = LazyLock::new(|| {
    QUALIFIED_DESCRIPTIONS
        .iter()
        .map(|desc| {
            let mut tokens = tokenize_desc(desc);
            // Inject synonyms based on the qualified description text (case-insensitive).
            let desc_lower = desc.to_lowercase();
            enrich_with_synonyms(&mut tokens, &desc_lower);
            tokens
        })
        .collect()
});

/// Inverted index: lowercased description token → indices of entries
/// whose description contains that token. Lets the selector score only
/// the entries that share at least one token with the source text,
/// instead of iterating all 7,122. ~100x reduction in scoring work.
static TOKEN_INDEX: LazyLock<HashMap<String, Vec<usize>>> = LazyLock::new(|| {
    let mut map: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, tokens) in DESC_TOKEN_SETS.iter().enumerate() {
        for token in tokens {
            map.entry(token.clone()).or_default().push(i);
        }
    }
    map
});

/// Returns all ICD-9 entries in source order.
pub fn entries() -> &'static [Icd9Entry] {
    &ENTRIES
}

/// Returns the set of all bare codes (for membership tests).
pub fn code_set() -> &'static BTreeSet<String> {
    &CODE_SET
}

/// Returns the code→entry HashMap index for O(1) lookups.
pub fn code_index() -> &'static HashMap<String, &'static Icd9Entry> {
    &CODE_INDEX
}

/// Returns the code→index HashMap for O(1) position lookups.
/// Used by the selector to avoid O(n) linear scans.
pub fn code_to_idx() -> &'static HashMap<String, usize> {
    &CODE_TO_IDX
}

/// Returns the pre-tokenized description token sets (one per entry,
/// indexed in parallel with [`entries()`]).
pub fn desc_token_sets() -> &'static [HashSet<String>] {
    &DESC_TOKEN_SETS
}

/// Returns the inverted index (token → entry indices).
pub fn token_index() -> &'static HashMap<String, Vec<usize>> {
    &TOKEN_INDEX
}

/// Returns the parent-qualified descriptions (one per entry, indexed in
/// parallel with [`entries()`]).
pub fn qualified_descriptions() -> &'static [String] {
    &QUALIFIED_DESCRIPTIONS
}

/// Returns the parent-qualified description for `code` (case-insensitive,
/// trimmed), or `None` if the code is not in the bundled BC MSP list.
pub fn qualified_description(code: &str) -> Option<&'static str> {
    let trimmed = code.trim();
    let idx = CODE_TO_IDX
        .get(trimmed)
        .or_else(|| CODE_TO_IDX.get(&trimmed.to_ascii_uppercase()))?;
    QUALIFIED_DESCRIPTIONS.get(*idx).map(String::as_str)
}

/// Returns the parent-qualified description for `entry`.
///
/// For bundled BC MSP entries (matching both code and raw description),
/// borrows the precomputed `&'static str` from [`QUALIFIED_DESCRIPTIONS`]
/// with zero allocation. For synthetic/custom entries (such as unit-test
/// fixtures with custom descriptions or non-MSP codes), borrows
/// `entry.description` verbatim.
pub fn qualified_description_for(entry: &Icd9Entry) -> Cow<'_, str> {
    let trimmed = entry.code.trim();
    let idx = CODE_TO_IDX
        .get(trimmed)
        .or_else(|| CODE_TO_IDX.get(&trimmed.to_ascii_uppercase()));
    if let Some(&i) = idx
        && ENTRIES[i].description == entry.description
    {
        return Cow::Borrowed(QUALIFIED_DESCRIPTIONS[i].as_str());
    }
    Cow::Borrowed(entry.description.as_str())
}

/// Tokenize a description into a set of lowercased tokens (no stopwords,
/// no tokens <3 chars). Public so the selector reuses it for source text.
pub fn tokenize_desc(desc: &str) -> HashSet<String> {
    desc.split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 3)
        .map(|s| s.to_lowercase())
        .collect()
}

/// Add medical synonyms to a description's token set so terse MSP
/// descriptions match lay-language clinical transcripts.
///
/// MSP descriptions are often single clinical terms (e.g. "CERVICALGIA")
/// that a patient transcript would express as common words ("neck pain").
/// Without enrichment, the inverted index never connects them.
fn enrich_with_synonyms(tokens: &mut HashSet<String>, desc_lower: &str) {
    // Each rule: if the description contains the trigger substring,
    // inject the synonym tokens.
    const SYNONYM_RULES: &[(&str, &[&str])] = &[
        // Cervical / neck
        ("cervical", &["neck"]),
        ("cervicalgia", &["neck", "pain"]),
        ("neck", &["cervical"]),
        // Lumbar / lower back
        ("lumbar", &["back", "lower"]),
        ("lumbago", &["back", "lower", "pain"]),
        ("backache", &["back", "pain"]),
        // Thoracic
        ("thoracic", &["chest", "spine"]),
        // Cardiac
        ("hypertension", &["blood", "pressure", "high"]),
        ("myocardial", &["heart"]),
        ("cardiac", &["heart"]),
        // Metabolic
        ("hyperlipidemia", &["cholesterol", "lipid"]),
        ("diabetes", &["diabetic", "glucose", "blood", "sugar"]),
        // Respiratory
        ("bronchitis", &["cough", "respiratory"]),
        ("asthma", &["wheeze", "respiratory", "breathing"]),
        ("sinusitis", &["sinus", "nasal"]),
        ("pharyngitis", &["throat"]),
        ("nasopharyngitis", &["cold", "nasal", "throat"]),
        // Gastrointestinal
        ("esophagitis", &["heartburn", "reflux"]),
        ("gastritis", &["stomach"]),
        // Neurological
        ("headache", &["cephalgia", "head"]),
        ("migraine", &["headache", "head"]),
        // Musculoskeletal
        ("arthros", &["joint", "arthritis"]), // osteoarthrosis
        ("osteoarthritis", &["joint", "arthritis"]),
        ("arthropath", &["joint"]),
        ("sprain", &["sprain", "strain", "injury"]),
        // Renal
        ("cystitis", &["bladder", "urinary"]),
        ("nephropath", &["kidney"]),
        // Dermatological
        ("dermatitis", &["skin", "rash"]),
        ("eczema", &["skin", "rash"]),
        // Mental health
        ("depressive", &["depression"]),
        ("anxiety", &["anxious", "worry"]),
    ];

    for (trigger, synonyms) in SYNONYM_RULES {
        if desc_lower.contains(trigger) {
            for &syn in *synonyms {
                tokens.insert(syn.to_string());
            }
        }
    }
}

/// Looks up a single entry by bare-code match (case-insensitive, trimmed;
/// O(1) via the [`CODE_INDEX`] HashMap).
pub fn find_by_code(code: &str) -> Option<&'static Icd9Entry> {
    let trimmed = code.trim();
    if let Some(entry) = CODE_INDEX.get(trimmed) {
        return Some(*entry);
    }
    CODE_INDEX.get(&trimmed.to_ascii_uppercase()).copied()
}

/// Normalizes a bare ICD-9 code for membership comparison.
///
/// Trims whitespace and uppercases alpha prefixes/suffixes (e.g. `"v70.0"` →
/// `"V70.0"`, `"01a"` → `"01A"`, `"e01"` → `"E01"`). The MSP list also uses
/// zero-padded numeric codes (`"001.0"`, `"042"`), while a model may emit a
/// trimmed form (`"1.0"`, `"42"`): only the integer portion before the first
/// `.` is re-padded to three digits for pure-numeric codes.
///
/// Returns the set of candidate forms to try (canonical uppercase + optional
/// zero-padded) so callers can test membership with any of them.
pub fn normalized_forms(code: &str) -> Vec<String> {
    let upper = code.trim().to_ascii_uppercase();
    let mut forms = vec![upper.clone()];
    // Pure-numeric codes: zero-pad the integer part to 3 digits.
    let padded = if let Some(dot) = upper.find('.') {
        let (int_part, rest) = upper.split_at(dot);
        int_part
            .parse::<u32>()
            .map(|n| format!("{n:03}{rest}"))
            .ok()
    } else {
        upper.parse::<u32>().map(|n| format!("{n:03}")).ok()
    };
    // Only push the padded form when it actually differs — avoids
    // duplicate entries like ["780","780"] for already-3-digit codes.
    if let Some(p) = padded
        && p != upper
    {
        forms.push(p);
    }
    forms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_entries() {
        assert_eq!(entries().len(), 7122, "expected 7122 BC MSP ICD-9 codes");
    }

    #[test]
    fn code_set_matches_entries_count() {
        assert_eq!(code_set().len(), 7122);
    }

    #[test]
    fn finds_known_code() {
        let e = find_by_code("847.2").expect("847.2 must exist");
        // Raw MSP fragment — enrichment was removed (it corrupted 880 codes
        // by pushing the fragment past prompt truncation).
        assert_eq!(e.description, "LUMBAR");
    }

    #[test]
    fn finds_v_code() {
        // V70.0 = routine general medical examination (the prompt's
        // routine-encounter fallback).
        assert!(find_by_code("V70.0").is_some(), "V70.0 must exist");
    }

    #[test]
    fn finds_alpha_suffix_code() {
        // 01A is a BC MSP-additional code (dizziness/vertigo/insomnia).
        assert!(find_by_code("01A").is_some(), "01A must exist");
    }

    #[test]
    fn missing_code_returns_none() {
        assert!(find_by_code("999.999").is_none());
    }

    #[test]
    fn normalized_forms_zero_pads_numeric() {
        let forms = normalized_forms("1.0");
        assert!(forms.contains(&"001.0".to_string()));
    }

    #[test]
    fn normalized_forms_zero_pads_integer_no_dot() {
        // The else branch: a pure-integer code with no decimal point.
        // "42" → ["42", "042"]. This mirrors the TS port's behavior.
        let forms = normalized_forms("42");
        assert!(
            forms.contains(&"042".to_string()),
            "42 must zero-pad to 042: {forms:?}"
        );
        assert!(forms.contains(&"42".to_string()), "original form retained");
    }

    #[test]
    fn normalized_forms_dedups_already_padded_codes() {
        // "780" is already 3 digits → the padded form equals the original
        // → no duplicate entry (F3 dedup guard).
        let forms = normalized_forms("780");
        assert_eq!(
            forms.len(),
            1,
            "already-3-digit code must not produce a duplicate: {forms:?}"
        );
        assert_eq!(forms[0], "780");
    }

    #[test]
    fn normalized_forms_handles_empty_and_whitespace() {
        assert_eq!(normalized_forms(""), vec!["".to_string()]);
        assert_eq!(normalized_forms("   "), vec!["".to_string()]);
    }

    #[test]
    fn normalized_forms_preserves_alpha_suffix() {
        let forms = normalized_forms("01A");
        assert!(forms.contains(&"01A".to_string()));
        assert_eq!(forms.len(), 1, "alpha codes should not be re-padded");
    }

    #[test]
    fn normalized_forms_preserves_v_code() {
        let forms = normalized_forms("V70.0");
        assert!(forms.contains(&"V70.0".to_string()));
        assert_eq!(forms.len(), 1);
    }

    #[test]
    fn find_by_code_is_case_insensitive_and_trims() {
        assert_eq!(
            find_by_code("v70.0").map(|e| e.code.as_str()),
            Some("V70.0")
        );
        assert_eq!(find_by_code("01a").map(|e| e.code.as_str()), Some("01A"));
        assert_eq!(find_by_code("e01").map(|e| e.code.as_str()), Some("E01"));
        assert_eq!(
            find_by_code("  v77.0  ").map(|e| e.code.as_str()),
            Some("V77.0")
        );
    }

    #[test]
    fn normalized_forms_uppercases_alpha_codes() {
        assert_eq!(normalized_forms("v70.0"), vec!["V70.0".to_string()]);
        assert_eq!(normalized_forms("01a"), vec!["01A".to_string()]);
        assert_eq!(normalized_forms("e01"), vec!["E01".to_string()]);
        assert_eq!(normalized_forms("  v17.3 "), vec!["V17.3".to_string()]);
    }

    #[test]
    fn qualified_description_prefixes_terse_child_fragments() {
        assert_eq!(
            qualified_description("401.9"),
            Some("ESSENTIAL HYPERTENSION: NOT SPECIFIED AS MALIGNANT OR BENIGN")
        );
        assert_eq!(
            qualified_description("847.2"),
            Some("SPRAINS AND STRAINS OF OTHER AND UNSPECIFIED PARTS OF BACK: LUMBAR")
        );
        assert_eq!(
            qualified_description("V77.0"),
            Some(
                "SPECIAL SCREENING FOR ENDOCRINE, NUTRITIONAL, METABOLIC AND IMMUNITY: THYROID DISORDERS"
            )
        );
        assert_eq!(
            qualified_description("V17.3"),
            Some("FAMILY HISTORY OF CERTAIN CHRONIC DISABLING DISEASES: ISCHAEMIC HEART DISEASE")
        );
        // Generic-leader parent + single-word "OTHER" child must still qualify.
        assert_eq!(
            qualified_description("003.8"),
            Some("OTHER SALMONELLA INFECTIONS: OTHER")
        );
        // Case-insensitive lookup works too.
        assert_eq!(
            qualified_description("v77.0"),
            qualified_description("V77.0")
        );
        assert_eq!(qualified_description("999.999"), None);
    }

    #[test]
    fn qualified_description_avoids_duplicating_parent_subject() {
        // 250.3 already opens with "DIABETES", 250.0 with "DIABETES MELLITUS".
        assert_eq!(
            qualified_description("250.3"),
            Some("DIABETES WITH RENAL MANIFESTATIONS")
        );
        assert_eq!(
            qualified_description("250.0"),
            Some("DIABETES MELLITUS WITHOUT MENTION OF COMPLICATION")
        );
        // 3-char parent codes remain verbatim.
        assert_eq!(qualified_description("401"), Some("ESSENTIAL HYPERTENSION"));
    }

    #[test]
    fn qualified_description_for_handles_bundled_and_synthetic_entries() {
        let bundled = find_by_code("847.2").expect("847.2 exists");
        assert_eq!(
            qualified_description_for(bundled).as_ref(),
            "SPRAINS AND STRAINS OF OTHER AND UNSPECIFIED PARTS OF BACK: LUMBAR"
        );
        let synthetic = Icd9Entry {
            code: "401.9".into(),
            description: "CUSTOM TEST DESCRIPTION".into(),
            category: "Test".into(),
        };
        assert_eq!(
            qualified_description_for(&synthetic).as_ref(),
            "CUSTOM TEST DESCRIPTION"
        );
    }

    #[test]
    fn token_index_includes_parent_tokens_for_dotted_children() {
        let idx_401_9 = *code_to_idx().get("401.9").expect("401.9 index");
        let idx_847_2 = *code_to_idx().get("847.2").expect("847.2 index");
        let idx_v77_0 = *code_to_idx().get("V77.0").expect("V77.0 index");

        let htn_hits = token_index()
            .get("hypertension")
            .expect("hypertension in index");
        assert!(
            htn_hits.contains(&idx_401_9),
            "401.9 must be indexed under parent token 'hypertension'"
        );
        assert!(
            desc_token_sets()[idx_401_9].contains("hypertension"),
            "401.9 desc_token_sets must contain 'hypertension'"
        );

        let sprain_hits = token_index().get("sprain").expect("sprain in index");
        assert!(
            sprain_hits.contains(&idx_847_2),
            "847.2 must be indexed under parent token 'sprain'"
        );
        let back_hits = token_index().get("back").expect("back in index");
        assert!(
            back_hits.contains(&idx_847_2),
            "847.2 must be indexed under parent token 'back'"
        );

        let screening_hits = token_index().get("screening").expect("screening in index");
        assert!(
            screening_hits.contains(&idx_v77_0),
            "V77.0 must be indexed under parent token 'screening'"
        );
    }
}
