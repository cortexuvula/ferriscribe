//! Selects a clinically relevant subset of BC MSP ICD-9 codes to inject
//! into the SOAP prompt as a constrained vocabulary.
//!
//! The full list is 7,122 codes — far too many for a local model's
//! context window. This module scores each entry against the visit's
//! source text (transcript + clinical context + known conditions) and
//! returns the top candidates plus a curated primary-care baseline.
//!
//! # Algorithm
//!
//! 1. Concatenate source text: transcript, freeform context, and known
//!    conditions from [`PatientContext`].
//! 2. Tokenize (lowercase, alphanumeric split, drop stopwords + short
//!    tokens).
//! 3. Score each entry: count of source tokens present in its
//!    description-token set; +3 if a source token equals the bare code.
//! 4. Prioritize strong transcript-scored matches, then fill remaining slots
//!    from a curated primary-care baseline (preserving full baseline coverage
//!    on sparse/empty visits without starving specialty or multi-problem visits).
//! 5. Sort deterministically by score desc then code asc, dedupe, cap at
//!    [`MAX_CANDIDATES`].

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use medical_core::icd::{self, IcdCodeSystem, IcdEntry};
use medical_core::icd9::Icd9Entry;
use medical_core::types::PatientContext;
use medical_core::types::settings::IcdVersion;

/// Maximum candidate codes to inject into the prompt (~1.5-2.5k tokens).
const MAX_CANDIDATES: usize = 50;

/// Maximum slots reserved ahead of unmatched primary-care baseline entries
/// for strong transcript-scored matches (`score >= 3`, i.e. multi-token
/// description matches or verbatim code mentions).
///
/// Even when a transcript contains only single-token matches (`score <= 2`),
/// raising `MAX_CANDIDATES` to 50 still gives at least 21 non-baseline slots
/// (up from 11); when strong multi-token / verbatim specialty matches exist,
/// they can claim up to 30 slots ahead of unmatched baseline entries while
/// keeping at least 20 baseline slots on dense transcripts and all 29 on
/// sparse/empty visits.
const MAX_STRONG_SCORED_FIRST: usize = 30;

/// Compiled once — matches code-like substrings in the lowercased source text:
/// - dotted numeric codes (`401.9`, `786.5`, `053.20`)
/// - dotted or nodot V/E codes (`V70.0`, `V67.51`, `V70`, `E01`, `E99`)
/// - BC MSP alpha-suffixed codes (`01A`–`66B`)
///
/// Every match is validated against `code_to_idx` before inclusion, so
/// non-code text matching these shapes (e.g. `"25a"`, `"e11"`) is ignored.
static CODE_LIKE_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\b(?:\d{3}\.\d+[a-z]?|[ve]\d{2,3}(?:\.\d+)?|\d{2}[a-z])\b")
        .expect("code-like regex compiles")
});

/// Matches ICD-10-CM code-like substrings in lowercased source text (both
/// dotted `u07.1`/`s06.0x1a`/`qa0.0101` and dotless `s060x1a`/`e119`).
/// Every match is normalized and verified against the bundled ICD-10-CM index.
static ICD10_CODE_LIKE_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\b[a-z](?:[0-9][0-9a-z]|a[0-9])(?:\.?[0-9a-z]{1,4})?\b")
        .expect("icd10 code-like regex compiles")
});

/// Matches WHO ICD-11 MMS stem code-like substrings in lowercased source text
/// (`1a00`, `5a11`, `ba00`, `ba41.0`, `mg30.0`, excluding `i`/`o` and chapter `x`).
static ICD11_CODE_LIKE_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"\b[1-9a-hj-np-wyz][a-hj-np-z][0-9][0-9a-hj-np-z](?:\.[0-9a-hj-np-z]{1,2})?\b",
    )
    .expect("icd11 code-like regex compiles")
});

/// Single alternation regex matching any clinical abbreviation with word
/// boundaries, case-insensitive — "mi", "MI", "Mi" all expand. One pass over
/// the source replaces all 20 abbreviations at once (the previous
/// per-abbreviation loop copied the full source once per pattern — ~20 ×
/// source-length allocations).
static ABBREV_ALTERNATION: LazyLock<regex::Regex> = LazyLock::new(|| {
    let alts: Vec<String> = CLINICAL_ABBREVIATIONS
        .iter()
        .map(|(abbr, _)| regex::escape(abbr))
        .collect();
    regex::Regex::new(&format!(r"(?i)\b({})\b", alts.join("|")))
        .expect("abbreviation alternation compiles")
});

/// Lowercased abbreviation → expansion lookup used by the alternation's
/// replacement closure.
static ABBREV_EXPANSIONS: LazyLock<HashMap<String, &'static str>> = LazyLock::new(|| {
    CLINICAL_ABBREVIATIONS
        .iter()
        .map(|(abbr, exp)| (abbr.to_lowercase(), *exp))
        .collect()
});

/// Clinical abbreviations expanded before tokenization so the selector can
/// match them against ICD-9 description tokens. These are common 1-2 letter
/// abbreviations that the <3-char token filter would otherwise drop.
const CLINICAL_ABBREVIATIONS: &[(&str, &str)] = &[
    ("MI", "myocardial infarction"),
    ("CP", "chest pain"),
    ("DM", "diabetes mellitus"),
    ("HTN", "hypertension"),
    ("UTI", "urinary tract infection"),
    ("GERD", "gastroesophageal reflux"),
    ("COPD", "chronic obstructive pulmonary disease"),
    ("CHF", "congestive heart failure"),
    ("CKD", "chronic kidney disease"),
    ("AKI", "acute kidney injury"),
    ("AFib", "atrial fibrillation"),
    ("BPH", "benign prostatic hypertrophy"),
    ("DVT", "deep venous thrombosis"),
    ("PE", "pulmonary embolism"),
    ("TIA", "transient ischemic attack"),
    ("OA", "osteoarthritis"),
    ("MSK", "musculoskeletal"),
    ("URI", "upper respiratory infection"),
    ("PUD", "peptic ulcer disease"),
    ("IBS", "irritable bowel syndrome"),
    ("IBD", "inflammatory bowel disease"),
];

/// High-frequency BC primary-care codes, included as a fallback floor so
/// the selector never blanks out common presentations on sparse/empty visits.
///
/// Verified against the bundled MSP list — these codes all exist. Where
/// the MSP list uses parent codes without trailing zeros (e.g. `786.5`
/// not `786.50`), the MSP form is used.
///
/// Strong transcript-scored matches (`score >= 3`) can claim up to
/// [`MAX_STRONG_SCORED_FIRST`] slots ahead of unmatched baseline entries;
/// on sparse/empty visits all **29 entries** fit well inside [`MAX_CANDIDATES`].
///
/// **Clinical review note:** curated for a BC family-practice context.
/// V70.0 (routine exam) is intentionally NOT in the baseline — MSP
/// prefers specific codes. Screening/preventive codes are included
/// instead so the selector surfaces them for wellness visits. Adjust
/// if the deployment context changes.
const PRIMARY_CARE_BASELINE: &[&str] = &[
    // Cardiovascular / metabolic
    "401.9", // Essential hypertension, unspecified
    "250.0", // DM without complication
    "272.4", // Hyperlipidemia, other/unspecified
    // Respiratory
    "466.0", // Acute bronchitis
    "460",   // Common cold (acute nasopharyngitis)
    "462",   // Acute pharyngitis
    "461.9", // Acute sinusitis, unspecified
    "493.9", // Asthma, unspecified
    "496",   // Chronic airways obstruction (COPD)
    "786.2", // Cough
    // Musculoskeletal
    "723.1", // Cervicalgia (neck pain)
    "724.5", // Backache, unspecified
    "724.2", // Lumbago
    "847.2", // Sprain of lumbar (back strain)
    "719.4", // Pain in joint
    "729.5", // Pain in limb
    "715",   // Osteoarthrosis and allied disorders
    // Gastrointestinal
    "789.0", // Abdominal pain
    "787.0", // Nausea and vomiting
    "787.1", // Heartburn
    // Neurological / symptoms
    "784.0", // Headache
    "346",   // Migraine
    "780.7", // Malaise and fatigue
    // Mental health
    "311",   // Depressive disorder, NEC
    "300.0", // Anxiety states
    // Screening / preventive (V70.0 intentionally omitted — MSP prefers
    // specific codes; these surface for wellness/screening visits)
    "V77.0", // Special screening for thyroid disorders
    "V77.1", // Special screening for diabetes mellitus
    "V16.0", // Family history of malignant neoplasm, GI tract
    "V17.3", // Family history of ischaemic heart disease
];

/// High-frequency primary-care codes verified against the bundled FY2026
/// CDC/CMS ICD-10-CM catalog.
const ICD10_PRIMARY_CARE_BASELINE: &[&str] = &[
    // Cardiovascular / metabolic
    "I10",   // Essential (primary) hypertension
    "E11.9", // Type 2 diabetes mellitus without complications
    "E78.5", // Hyperlipidemia, unspecified
    // Respiratory
    "J20.9",   // Acute bronchitis, unspecified
    "J00",     // Acute nasopharyngitis [common cold]
    "J02.9",   // Acute pharyngitis, unspecified
    "J01.90",  // Acute sinusitis, unspecified
    "J45.909", // Unspecified asthma, uncomplicated
    "J44.9",   // Chronic obstructive pulmonary disease, unspecified
    "R05.9",   // Cough, unspecified
    // Musculoskeletal
    "M54.2",    // Cervicalgia
    "M54.50",   // Low back pain, unspecified
    "S39.012A", // Strain of muscle, fascia and tendon of lower back, initial encounter
    "M25.50",   // Pain in unspecified joint
    "M79.609",  // Pain in unspecified limb
    "M19.90",   // Unspecified osteoarthritis, unspecified site
    // Gastrointestinal
    "R10.9", // Unspecified abdominal pain
    "R11.2", // Nausea with vomiting, unspecified
    "R12",   // Heartburn
    "K21.9", // GERD without esophagitis
    // Neurological / symptoms
    "R51.9",   // Headache, unspecified
    "G43.909", // Migraine, unspecified
    "R53.83",  // Other fatigue
    // Mental health
    "F32.A", // Depression, unspecified
    "F41.1", // Generalized anxiety disorder
    // Genitourinary / dermatology / screening
    "N39.0",  // Urinary tract infection, site not specified
    "L30.9",  // Dermatitis, unspecified
    "Z13.1",  // Screening for diabetes mellitus
    "Z13.29", // Screening for other suspected endocrine disorder
];

/// High-frequency primary-care stem codes verified against the bundled WHO
/// ICD-11 MMS 2025-01 catalog.
const ICD11_PRIMARY_CARE_BASELINE: &[&str] = &[
    // Cardiovascular / metabolic
    "BA00",   // Essential hypertension
    "5A11",   // Type 2 diabetes mellitus
    "5C80.Z", // Hyperlipoproteinaemia, unspecified
    // Respiratory
    "CA42.Z", // Acute bronchitis, unspecified
    "CA00",   // Acute nasopharyngitis
    "CA02.Z", // Acute pharyngitis, unspecified
    "CA01",   // Acute sinusitis
    "CA23.3", // Unspecified asthma
    "CA22.Z", // Chronic obstructive pulmonary disease, unspecified
    "MD12",   // Cough
    // Musculoskeletal
    "ME84.0", // Cervical spine pain
    "ME84.2", // Low back pain
    "ME82",   // Pain in joint
    "MG30.0", // Chronic primary pain
    "FA0Z",   // Osteoarthritis, unspecified
    // Gastrointestinal
    "MD81.4", // Other and unspecified abdominal pain
    "MD90",   // Nausea or vomiting
    "MD95",   // Heartburn
    "DA22.Z", // Gastro-oesophageal reflux disease, unspecified
    // Neurological / symptoms
    "8A81",   // Tension-type headache
    "8A80.Z", // Migraine, unspecified
    "MG22",   // Fatigue
    // Mental health
    "6A70.Z", // Single episode depressive disorder, unspecified
    "6B00",   // Generalised anxiety disorder
    // Genitourinary / dermatology / endocrine / screening
    "GC08.Z", // Urinary tract infection, site and agent not specified
    "EA8Z",   // Dermatitis or eczema, unspecified
    "5A00.Z", // Hypothyroidism, unspecified
    "QA0A",   // Special screening examination for other diseases or disorders
    "QA00",   // General examination without complaint or reported diagnosis
];

/// English stopwords excluded from tokenization.
/// Note: "back", "side", "left", "right" are intentionally KEPT — they
/// carry clinical meaning (back pain, right-sided weakness, left arm).
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "from", "have", "has", "was", "were", "are",
    "been", "not", "but", "his", "her", "she", "him", "you", "your", "they", "their", "will",
    "would", "could", "should", "about", "into", "over", "under", "than", "then", "them", "some",
    "any", "all", "can", "may", "did", "does", "done", "said", "says", "say", "one", "two",
    "three", "also", "just", "like", "what", "when", "where", "which", "how", "who", "whom",
    "patient", "doctor", "today", "visit", "come", "came", "going", "get", "got", "yes", "yeah",
    "okay", "ok", "well", "know", "think", "feel", "feeling", "really", "very", "kind", "sort",
    "bit", "lot", "stuff", "thing", "things", "here", "there",
    // "right", "left", "back", "side" intentionally KEPT — clinically meaningful
    "being", "had",
];

/// Selects a relevant subset of diagnostic codes for the configured
/// [`IcdVersion`] (BC MSP ICD-9, CDC/CMS ICD-10-CM, or WHO ICD-11 MMS;
/// `Both` injects BC MSP ICD-9 candidates).
///
/// Combines a keyword-scored selection from the bundled catalog with a
/// curated primary-care baseline for that coding system. Returns at most
/// [`MAX_CANDIDATES`] stem/billable entries (WHO ICD-11 Chapter X extension
/// codes are excluded from standalone diagnosis candidates), ordered
/// deterministically by score desc then code asc.
pub fn select_icd_candidates(
    version: IcdVersion,
    transcript: &str,
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
) -> Vec<IcdEntry> {
    let system = match version {
        IcdVersion::Icd9 | IcdVersion::Both => IcdCodeSystem::Icd9,
        IcdVersion::Icd10 => IcdCodeSystem::Icd10,
        IcdVersion::Icd11 => IcdCodeSystem::Icd11,
    };
    select_candidates_for_system(system, transcript, context, patient_context)
}

/// Selects a relevant subset of BC MSP ICD-9 codes for the SOAP prompt.
///
/// Backwards-compatible wrapper around [`select_icd_candidates`] for callers
/// expecting [`Icd9Entry`].
pub fn select_icd9_candidates(
    transcript: &str,
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
) -> Vec<Icd9Entry> {
    select_candidates_for_system(IcdCodeSystem::Icd9, transcript, context, patient_context)
        .into_iter()
        .map(|e| Icd9Entry {
            code: e.code,
            description: e.description,
            category: e.category,
        })
        .collect()
}

fn select_candidates_for_system(
    system: IcdCodeSystem,
    transcript: &str,
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
) -> Vec<IcdEntry> {
    // 1. Gather source text.
    let mut source = String::from(transcript);
    if let Some(ctx) = context {
        source.push(' ');
        source.push_str(ctx);
    }
    if let Some(pc) = patient_context {
        for cond in &pc.conditions {
            source.push(' ');
            source.push_str(cond);
        }
    }

    let source_lower = source.to_lowercase();
    let source_set: HashSet<String> = tokenize(&source_lower).into_iter().collect();
    let mentioned_runs = extract_bounded_runs(&source_lower);

    // 2. Score entries using the catalog's lazily-built inverted index.
    let cat = icd::catalog(system);
    let entries = cat.entries();
    let desc_sets = cat.desc_token_sets();
    let token_index = cat.token_index();
    let code_to_idx = cat.code_to_idx();

    let mut candidate_indices: HashSet<usize> = HashSet::new();
    for token in &source_set {
        if let Some(indices) = token_index.get(token) {
            candidate_indices.extend(indices.iter().copied());
        }
    }

    // Add entries whose code appears verbatim in the source.
    match system {
        IcdCodeSystem::Icd9 => {
            for m in CODE_LIKE_RE.find_iter(&source_lower) {
                let code = m.as_str().to_uppercase();
                if let Some(&idx) = code_to_idx.get(&code) {
                    candidate_indices.insert(idx);
                }
            }
        }
        IcdCodeSystem::Icd10 => {
            for m in ICD10_CODE_LIKE_RE.find_iter(&source_lower) {
                let normalized = icd::normalize_icd10_code(m.as_str());
                if let Some(&idx) = code_to_idx.get(&normalized) {
                    candidate_indices.insert(idx);
                }
            }
        }
        IcdCodeSystem::Icd11 => {
            for m in ICD11_CODE_LIKE_RE.find_iter(&source_lower) {
                let code = m.as_str().to_ascii_uppercase();
                if let Some(&idx) = code_to_idx.get(&code) {
                    candidate_indices.insert(idx);
                }
            }
        }
    }

    let mut scored: Vec<(usize, &'static IcdEntry)> = Vec::new();
    for idx in candidate_indices {
        let entry = &entries[idx];
        // Never surface ICD-11 Chapter X extension codes as standalone
        // diagnosis candidates.
        if entry.is_extension {
            continue;
        }
        let desc_set = &desc_sets[idx];

        let overlap = source_set.intersection(desc_set).count();
        let mut score = overlap as i32;

        if code_mentioned_for(system, &entry.code, &mentioned_runs) {
            score += 3;
        }

        score += specificity_adjustment_for(system, &entry.code);

        if score > 0 {
            scored.push((score as usize, entry));
        }
    }

    // 3. Deterministic sort: score desc, then code asc.
    scored.sort_by_key(|(score, entry)| (std::cmp::Reverse(*score), entry.code.as_str()));

    let scored_map: HashMap<&str, usize> =
        scored.iter().map(|(s, e)| (e.code.as_str(), *s)).collect();

    let mut selected: Vec<(usize, &'static IcdEntry)> = Vec::with_capacity(MAX_CANDIDATES);
    let mut seen_codes: HashSet<String> = HashSet::with_capacity(MAX_CANDIDATES);

    // 4a. Prioritize strong transcript-scored matches (score >= 3).
    for (score, entry) in &scored {
        if *score < 3 || selected.len() >= MAX_STRONG_SCORED_FIRST {
            break;
        }
        if seen_codes.insert(entry.code.clone()) {
            selected.push((*score, entry));
        }
    }

    // 4b. Fill remaining slots from the system's primary-care baseline.
    let baseline_codes: &[&str] = match system {
        IcdCodeSystem::Icd9 => PRIMARY_CARE_BASELINE,
        IcdCodeSystem::Icd10 => ICD10_PRIMARY_CARE_BASELINE,
        IcdCodeSystem::Icd11 => ICD11_PRIMARY_CARE_BASELINE,
    };
    let baseline_floor = 1;
    for code in baseline_codes {
        if selected.len() >= MAX_CANDIDATES {
            break;
        }
        if let Some(entry) = cat.find_by_code(code)
            && !entry.is_extension
            && seen_codes.insert(entry.code.clone())
        {
            let score = scored_map
                .get(entry.code.as_str())
                .copied()
                .unwrap_or(baseline_floor);
            selected.push((score, entry));
        }
    }

    // 4c. Fill any still-unused slots under MAX_CANDIDATES.
    for (score, entry) in &scored {
        if selected.len() >= MAX_CANDIDATES {
            break;
        }
        if seen_codes.insert(entry.code.clone()) {
            selected.push((*score, entry));
        }
    }

    // 5. Final deterministic sort by score desc, then code asc.
    selected.sort_by_key(|(score, entry)| (std::cmp::Reverse(*score), entry.code.as_str()));

    selected.into_iter().map(|(_, e)| e.clone()).collect()
}

/// Lowercase alphanumeric tokenization with stopword + short-token removal.
///
/// Before tokenizing, expands common clinical abbreviations (MI → myocardial
/// infarction, CP → chest pain, etc.) so 1-2 letter abbreviations that the
/// <3-char filter would drop can still match ICD-9 descriptions.
///
/// Returns owned lowercased strings so the resulting sets can be compared
/// case-insensitively — MSP descriptions are stored ALL UPPERCASE while
/// transcripts are mixed-case, so both sides must be normalized to match.
fn tokenize(text: &str) -> Vec<String> {
    // Expand clinical abbreviations in a single pass before tokenizing.
    // This replaces short tokens like "MI" with their full form so the
    // <3-char filter doesn't drop them and they can match description
    // tokens. The single-alternation regex borrows the input when nothing
    // matches — no per-pattern full-source copies.
    let expanded = ABBREV_ALTERNATION.replace_all(text, |caps: &regex::Captures| {
        let m = caps.get(1).expect("capture group 1 always matches");
        let abbr_lower = m.as_str().to_lowercase();
        // Guard "PE" when used as a Physical Exam header/context ("PE: lungs
        // clear", "PE - normal", "On PE, ...") so it does not falsely inject
        // pulmonary embolism (415.1). Leaving it unexpanded causes the <3-char
        // token filter below to drop it.
        if abbr_lower == "pe" && is_physical_exam_pe(text, m.start(), m.end()) {
            return m.as_str().to_string();
        }
        // The alternation only matches listed abbreviations, so the lookup
        // always succeeds; the identity fallback is purely defensive.
        ABBREV_EXPANSIONS
            .get(abbr_lower.as_str())
            .map(|expansion| (*expansion).to_string())
            .unwrap_or_else(|| m.as_str().to_string())
    });

    expanded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| {
            if s.len() < 3 {
                return false;
            }
            // Case-insensitive stopword check against the original slice,
            // then lowercase only the tokens we keep (avoid allocating for
            // every dropped stopword/short token).
            !STOPWORDS.iter().any(|&stop| s.eq_ignore_ascii_case(stop))
        })
        .map(|s| s.to_lowercase())
        .collect()
}

/// Returns `true` when a matched `"PE"` token is used as the clinical
/// "Physical Exam" section header or phrase rather than "pulmonary embolism".
///
/// Recognizes:
/// - Section headers: `"PE: ..."`, `"PE : ..."`, `"PE - ..."`, `"PE — ..."`,
///   `"PE – ..."`, or standalone `"PE\n..."`
/// - Exam-descriptor phrases: `"PE normal"`, `"PE unremarkable"`,
///   `"PE benign"`, `"PE deferred"`, `"PE findings"`, `"PE exam"`,
///   `"PE examination"`, `"PE wnl"`
/// - Preceded by `"on"` (`"on PE, lungs clear"`, `"on PE today"`), except when
///   followed by pulmonary-embolism management terms (`"protocol"`,
///   `"prophylaxis"`, `"workup"`, `"treatment"`, `"therapy"`).
fn is_physical_exam_pe(text: &str, match_start: usize, match_end: usize) -> bool {
    let before = &text[..match_start];
    let after = &text[match_end..];
    let after_hspace = after.trim_start_matches([' ', '\t']);

    // 1. Section-header punctuation immediately following PE ("PE:", "PE - ...").
    if after_hspace.starts_with(':') {
        return true;
    }
    for dash in ['-', '–', '—'] {
        if let Some(rest) = after_hspace.strip_prefix(dash)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return true;
        }
    }

    // 2. Standalone header line ("PE\nLungs clear...").
    let before_trimmed = before.trim_end_matches([' ', '\t']);
    let line_start = before_trimmed.is_empty() || before_trimmed.ends_with('\n');
    let line_end = after_hspace.starts_with('\n') || after_hspace.starts_with("\r\n");
    if line_start && line_end {
        return true;
    }

    // 3. Followed immediately by physical-exam descriptor words.
    let next_word = after_hspace
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        next_word.as_str(),
        "normal"
            | "unremarkable"
            | "benign"
            | "deferred"
            | "findings"
            | "exam"
            | "examination"
            | "wnl"
    ) {
        return true;
    }

    // 4. Preceded by "on" ("on PE, abdomen soft"), unless followed by a
    //    pulmonary-embolism management term ("on PE prophylaxis").
    let prev_word = before_trimmed
        .rsplit(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or("");
    prev_word.eq_ignore_ascii_case("on")
        && !matches!(
            next_word.as_str(),
            "protocol" | "prophylaxis" | "workup" | "treatment" | "therapy"
        )
}

/// Extract every maximal `[A-Za-z0-9.]+` run from the lowercased source,
/// with leading/trailing `.` trimmed, lowercased.
///
/// This is exactly the set of strings that can occur in the source with
/// non-word characters on both sides — i.e. everything the previous
/// per-candidate substring+boundary scan in [`code_mentioned`] could ever
/// find. Building it once per generation turns the candidate loop's
/// membership check from O(candidates × source_length) scans into O(1)
/// set lookups. Dots stay INSIDE runs (a dotted code like `786.5` must not
/// be split) but are trimmed at the edges, mirroring the old boundary rule
/// where `.` counts as a non-word character.
fn extract_bounded_runs(source_lower: &str) -> HashSet<String> {
    fn flush(current: &mut String, runs: &mut HashSet<String>) {
        let trimmed = current.trim_matches('.');
        if !trimmed.is_empty() {
            runs.insert(trimmed.to_string());
        }
        current.clear();
    }

    let mut runs = HashSet::new();
    let mut current = String::new();
    for ch in source_lower.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' {
            current.push(ch);
        } else if !current.is_empty() {
            flush(&mut current, &mut runs);
        }
    }
    if !current.is_empty() {
        flush(&mut current, &mut runs);
    }
    runs
}

/// Tests whether the bare ICD-9 code appears as a word-boundary match in
/// the source text, via the pre-extracted [`extract_bounded_runs`] set.
///
/// This guards against false positives where a bare 3-digit numeric code
/// (e.g. `130` = toxoplasmosis) would match lab/dose values like
/// "glucose 130" or "metformin 250 mg". Even with word boundaries, a
/// bare 3-digit number is indistinguishable from a clinical value, so the
/// bonus is only applied to codes that are **distinctive enough**
/// to be unambiguous when mentioned verbatim:
/// - ≥4 characters, OR
/// - contains a dot (`786.5`, `401.9`), OR
/// - contains a letter (`V70.0`, `01A`).
///
/// Bare 3-digit codes (130, 250, 401) never get the bonus — they rely
/// entirely on description-token overlap for scoring.
fn code_mentioned(code: &str, mentioned: &HashSet<String>) -> bool {
    if code.is_empty() {
        return false;
    }
    // Distinctiveness gate: skip bare short numeric codes that collide
    // with lab/dose values.
    let has_dot = code.contains('.');
    let has_letter = code.chars().any(|c| c.is_ascii_alphabetic());
    let long_enough = code.len() >= 4;
    if !(has_dot || has_letter || long_enough) {
        return false;
    }
    mentioned.contains(&code.to_lowercase())
}

/// Specificity scoring adjustment for MSP billing preference.
///
/// MSP prefers specific codes over vague ones. This function returns a
/// small bonus or penalty:
/// - **+1** for 4-5 digit dotted codes (e.g. 401.9, 250.3, 053.20) — more specific
/// - **+1** for V-screening / family-history codes (V81.x, V77.x, V16.x, V17.x,
///   V18.x, V20.x) — preferred for wellness visits over V70.x
/// - **-1** for V70 / V70.x codes — routine exam, MSP's least preferred
/// - **0** for everything else (3-digit unspecified, nodot V/E/alpha codes)
fn code_mentioned_for(system: IcdCodeSystem, code: &str, mentioned: &HashSet<String>) -> bool {
    if code_mentioned(code, mentioned) {
        return true;
    }
    if system == IcdCodeSystem::Icd10 && code.contains('.') {
        let dotless = code.replace('.', "").to_lowercase();
        if mentioned.contains(&dotless) {
            return true;
        }
    }
    false
}

fn specificity_adjustment_for(system: IcdCodeSystem, code: &str) -> i32 {
    match system {
        IcdCodeSystem::Icd9 => specificity_adjustment(code),
        IcdCodeSystem::Icd10 => {
            if code == "R69" || code.starts_with("Z00.") {
                return -1;
            }
            if code.starts_with("Z11.") || code.starts_with("Z12.") || code.starts_with("Z13.") {
                return 1;
            }
            if code.contains('.') {
                return 1;
            }
            0
        }
        IcdCodeSystem::Icd11 => {
            if code == "MG48" || code.ends_with(".Z") || code.ends_with('Z') {
                return -1;
            }
            if code.starts_with("QA0") && code != "QA00" {
                return 1;
            }
            if code.contains('.') {
                return 1;
            }
            0
        }
    }
}

fn specificity_adjustment(code: &str) -> i32 {
    if code.starts_with("V70.") || code == "V70" {
        return -1; // Non-specific routine exam
    }
    // V-screening / family-history codes get a boost
    if code.starts_with("V81.")
        || code.starts_with("V77.")
        || code.starts_with("V16.")
        || code.starts_with("V17.")
        || code.starts_with("V18.")
        || code.starts_with("V20.")
    {
        return 1;
    }
    // 4-5 digit dotted codes (has a dot and at least 1 digit after).
    // In BC MSP, 5,699 codes are 4-digit (XXX.X / VXX.X) and 360 are 5-digit
    // (XXX.XX / VXX.XX); all specific dotted codes (except V70.* above) earn +1.
    let dot_count = code.matches('.').count();
    if dot_count == 1 {
        let after_dot = code.split('.').nth(1).unwrap_or("");
        if !after_dot.is_empty() && after_dot.chars().all(|c| c.is_ascii_digit()) {
            return 1; // e.g. 401.9, 250.3, 053.20, V72.0
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::icd9;

    /// Pins the exact boundary semantics of `code_mentioned` — written
    /// against the original substring-scan implementation before the
    /// HashSet rewrite; the rewrite must keep every row green.
    #[test]
    fn code_mentioned_boundary_semantics() {
        let cases: &[(&str, &str, bool)] = &[
            // Plain verbatim mention (dotted code).
            ("786.5", "chest pain 786.5 today", true),
            // Case-insensitive.
            ("V70.0", "routine v70.0 exam", true),
            // Adjacent punctuation is a valid boundary.
            ("786.5", "(786.5)", true),
            // Trailing period — still a mention ('.' is a non-word char).
            ("786.50", "code 786.50.", true),
            // Leading period — still a mention.
            ("786.5", ".786.5", true),
            // Longer run — NOT a mention (word char adjacent).
            ("786.5", "reading 786.50 today", false),
            // Substring of a longer alphanumeric run — not a mention.
            ("70.0", "code V70.0 here", false),
            // Double dot — not a mention.
            ("786.5", "786..5", false),
            // Bare 3-digit numeric codes are gate-blocked (lab/dose values).
            ("250", "glucose 250 mg", false),
            ("401", "BP 401?", false),
            // Dotted 3-digit root passes the gate and matches.
            ("250.0", "glucose 250.0 documented", true),
            // Short alpha code passes the gate via its letter.
            ("01A", "code 01A.", true),
            // Not present at all.
            ("786.5", "no codes here", false),
        ];
        for (code, source, expected) in cases {
            assert_eq!(
                code_mentioned(code, &extract_bounded_runs(&source.to_lowercase())),
                *expected,
                "code {code:?} in {source:?}"
            );
        }
    }

    /// The single-alternation abbreviation expansion is equivalent to the
    /// old sequential per-pattern replacement only while no expansion
    /// contains another abbreviation as a whole word (otherwise the old
    /// loop could cascade: expansion A's output re-matched by pattern B).
    /// Future edits to `CLINICAL_ABBREVIATIONS` must keep this property.
    #[test]
    fn clinical_abbreviations_have_no_cascading_expansions() {
        for (abbr, expansion) in CLINICAL_ABBREVIATIONS {
            let expansion_lower = expansion.to_lowercase();
            let expansion_words: std::collections::HashSet<&str> = expansion_lower
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect();
            for (other, _) in CLINICAL_ABBREVIATIONS {
                assert!(
                    !expansion_words.contains(other.to_lowercase().as_str()),
                    "expansion of {abbr} ({expansion:?}) contains abbreviation {other} \
                     as a whole word — single-pass expansion would differ from sequential"
                );
            }
        }
    }

    fn pc(conditions: &[&str]) -> PatientContext {
        PatientContext {
            patient_name: None,
            prior_soap_notes: vec![],
            medications: vec![],
            conditions: conditions.iter().map(|s| s.to_string()).collect(),
            allergies: vec![],
        }
    }

    #[test]
    fn selects_hypertension_for_htn_transcript() {
        let transcript =
            "Patient here for blood pressure check. Has hypertension, readings elevated today.";
        let selected = select_icd9_candidates(transcript, None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"401.9"),
            "expected 401.9 in selection, got: {codes:?}"
        );
    }

    #[test]
    fn selects_diabetes_for_dm_transcript() {
        let transcript =
            "Follow-up for diabetes mellitus. Blood sugar glucose elevated. Checking A1c.";
        let selected = select_icd9_candidates(transcript, None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"250.0"),
            "expected 250.0 in selection, got: {codes:?}"
        );
    }

    #[test]
    fn empty_transcript_returns_baseline_only() {
        let selected = select_icd9_candidates("", None, None);
        // Baseline has 29 entries, all guaranteed slots under the 40 cap;
        // with no transcript matches nothing else is added.
        assert_eq!(
            selected.len(),
            PRIMARY_CARE_BASELINE.len(),
            "empty transcript should return baseline only"
        );
        // All should be from the baseline set.
        let baseline_codes: HashSet<&str> = PRIMARY_CARE_BASELINE.iter().copied().collect();
        for e in &selected {
            assert!(
                baseline_codes.contains(e.code.as_str()),
                "non-baseline code {} appeared with empty transcript",
                e.code
            );
        }
    }

    #[test]
    fn respects_max_candidates() {
        // A long transcript hitting many entries must not exceed the cap.
        let transcript = "hypertension diabetes asthma bronchitis back pain headache anxiety depression rash arthritis osteoarthritis migraine dyspnoea cough abdominal pain nausea";
        let selected = select_icd9_candidates(transcript, None, None);
        assert!(selected.len() <= MAX_CANDIDATES);
    }

    #[test]
    fn patient_context_conditions_contribute() {
        let pc = pc(&["hypertension", "type 2 diabetes"]);
        let selected = select_icd9_candidates("routine check", None, Some(&pc));
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"401.9"),
            "HTN from patient context should be selected: {codes:?}"
        );
        assert!(
            codes.contains(&"250.0"),
            "DM from patient context should be selected: {codes:?}"
        );
    }

    #[test]
    fn freeform_context_contributes() {
        let ctx = "Patient with known hyperlipidemia, on statin.";
        let selected = select_icd9_candidates("follow up", Some(ctx), None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"272.4") || codes.contains(&"272.0") || codes.contains(&"272.2"),
            "hyperlipidemia code should be selected: {codes:?}"
        );
    }

    #[test]
    fn baseline_codes_all_exist_in_msp_list() {
        // Regression guard: every baseline code must be in the bundled
        // MSP list. If a code is added that doesn't exist, this fails
        // loudly rather than silently dropping it from selection.
        for code in PRIMARY_CARE_BASELINE {
            assert!(
                icd9::find_by_code(code).is_some(),
                "baseline code {code} does not exist in MSP list"
            );
        }
    }

    #[test]
    fn tokenize_drops_stopwords_and_short_tokens() {
        let tokens = tokenize("The patient has HTN and cough and is ok");
        // "The", "and", "is", "ok", "patient" are stopwords/short.
        assert!(!tokens.iter().any(|t| t.eq_ignore_ascii_case("the")));
        assert!(!tokens.iter().any(|t| t.eq_ignore_ascii_case("patient")));
        assert!(!tokens.iter().any(|t| t.eq_ignore_ascii_case("ok")));
        // "HTN" expands to "hypertension"; non-abbreviation terms stay as-is.
        assert!(tokens.iter().any(|t| t == "hypertension"));
        assert!(tokens.iter().any(|t| t == "cough"));
    }

    // ---- Regression guards for BUG-1 / BUG-2 ----
    //
    // MSP descriptions are stored ALL UPPERCASE. tokenize() lowercases
    // both sides; if anyone reverts that (or reintroduces a case-sensitive
    // intersection), these tests fail because the non-baseline codes below
    // would never be scored and would drop out of the selection.

    #[test]
    fn scores_non_baseline_code_by_description_overlap() {
        // 786.5 "CHEST PAIN" is NOT in the 25-code baseline. It must be
        // selected purely by description-token overlap with the transcript.
        let transcript = "Patient complains of chest pain, no radiation.";
        let selected = select_icd9_candidates(transcript, None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"786.5"),
            "non-baseline 786.5 (chest pain) must be scored in: {codes:?}"
        );
    }

    #[test]
    fn scores_non_baseline_allergic_rhinitis() {
        // 477 "ALLERGIC RHINITIS" is NOT in the baseline.
        let transcript = "Here for allergic rhinitis, sneezing, itchy eyes.";
        let selected = select_icd9_candidates(transcript, None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"477"),
            "non-baseline 477 (allergic rhinitis) must be scored in: {codes:?}"
        );
    }

    #[test]
    fn code_match_bonus_fires_for_dotted_code() {
        // BUG-2 guard: a dotted code mentioned verbatim ("401.9") must
        // be scored via the substring bonus even though tokenization
        // splits it into "401" and "9". 780.7 is in the baseline, so use
        // a non-baseline dotted code: 786.5.
        let transcript = "Documented diagnosis 786.5 on prior workup.";
        let selected = select_icd9_candidates(transcript, None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"786.5"),
            "dotted code 786.5 mentioned verbatim must be scored in: {codes:?}"
        );
    }

    // ---- Numeric code-bonus false-positive guard (F2) ----

    #[test]
    fn numeric_lab_value_does_not_score_bare_numeric_code() {
        // "130" (toxoplasmosis) must NOT get the +3 bonus from a glucose
        // reading of 130 mg/dL. A bare-3-digit-code substring match would
        // have scored it before the word-boundary guard was added.
        let transcript = "Patient reports glucose 130 this morning, weight 250 pounds.";
        let selected = select_icd9_candidates(transcript, None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        // 130 (toxoplasmosis) is not in the baseline and should not be
        // scored in by the numeric value.
        assert!(
            !codes.contains(&"130"),
            "glucose 130 must not score toxoplasmosis (130): {codes:?}"
        );
    }

    // ---- Baseline-survives-cap guarantee ----

    #[test]
    fn baseline_codes_survive_cap_under_heavy_transcript_scoring() {
        // A transcript that scores many non-baseline entries must NOT push
        // baseline codes out of the 40-slot result. The baseline is the
        // billing-critical floor (screening / family-history V-codes must
        // always be available).
        let transcript = "fever headache cough sore throat sinus pain congestion wheeze dyspnea chest pain abdominal pain nausea rash itching dizziness fatigue malaise myalgia arthralgia back pain";
        let selected = select_icd9_candidates(transcript, None, None);
        let codes: HashSet<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        // V16.0 (family hx GI cancer) and V77.0 (thyroid screening) are
        // late baseline entries and the most likely to be starved if the
        // cap logic regresses — they never match this acute-symptom
        // transcript, so they survive only via the baseline floor.
        assert!(
            codes.contains("V16.0"),
            "V16.0 must survive the cap even under heavy scoring: {:?}",
            codes
        );
        assert!(
            codes.contains("V77.0"),
            "V77.0 must survive the cap even under heavy scoring: {:?}",
            codes
        );
        // Spot-check a few other high-frequency baselines.
        assert!(codes.contains("401.9"), "HTN baseline survives: {codes:?}");
        assert!(
            codes.contains("784.0"),
            "headache baseline survives: {codes:?}"
        );
        assert_eq!(
            selected.len(),
            MAX_CANDIDATES,
            "heavy transcript fills all slots"
        );
    }

    // ---- code_mentioned V/alpha distinctiveness branch ----

    #[test]
    fn v_code_mentioned_verbatim_scores_via_bonus() {
        // V70.0 contains a letter → passes the distinctiveness gate → the
        // verbatim mention gets the +3 bonus. V70.0 is in the baseline so
        // it appears regardless; this test confirms the BONUS path works
        // by checking it ranks high (the bonus would be invisible in a
        // pure-membership check).
        // Use a non-baseline V-code to make the bonus contribution visible.
        // V72.0 (eye exam) — not in the baseline.
        let transcript = "Patient here for a V72.0 vision screening.";
        let selected = select_icd9_candidates(transcript, None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        // V72.0 should be selected via the verbatim-mention bonus (it has
        // no description-token overlap with "vision screening" because the
        // description is "EXAMINATION OF EYES AND VISION").
        assert!(
            codes.contains(&"V72.0"),
            "V72.0 mentioned verbatim should be selected via bonus: {codes:?}"
        );
    }

    // ---- Bare-3-digit code scored via overlap (not bonus) ----

    #[test]
    fn bare_three_digit_code_scored_via_overlap_not_bonus() {
        // "diagnosis 250" — 250 (DM) is in the baseline and its description
        // is "DIABETES MELLITUS". The transcript has "250" but F2 blocks
        // the bonus for bare 3-digit codes; 250.0 (in baseline) is still
        // selected via baseline membership. This confirms the F2 guard
        // doesn't accidentally drop valid baseline codes.
        let transcript = "Follow up on diagnosis 250, diabetes management.";
        let selected = select_icd9_candidates(transcript, None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"250.0"),
            "250.0 (DM) should still be selected (via baseline/overlap): {codes:?}"
        );
    }

    // ---- Edge cases ----

    #[test]
    fn empty_conditions_in_patient_context_does_not_panic() {
        let pc = PatientContext {
            patient_name: None,
            prior_soap_notes: vec![],
            medications: vec![],
            conditions: vec![], // empty
            allergies: vec![],
        };
        let selected = select_icd9_candidates("routine visit", None, Some(&pc));
        assert!(
            !selected.is_empty(),
            "empty conditions should not panic or blank out"
        );
    }

    #[test]
    fn tokenize_handles_non_ascii_without_panic() {
        // Non-ASCII (accented patient name / clinical term) must tokenize
        // without panicking. char::is_alphanumeric is Unicode-aware so
        // "café" is one token; it won't match ASCII descriptions but
        // must not crash.
        let tokens = tokenize("Patient named café reports hypertension");
        assert!(
            tokens.iter().any(|t| t.contains("hypertension")),
            "ASCII terms kept"
        );
    }

    #[test]
    fn neck_pain_transcript_surfaces_cervicalgia() {
        // Regression: a "neck pain" transcript must surface 723.1
        // (CERVICALGIA) in the candidates. Previously this failed because
        // the description "CERVICALGIA" is a single token that doesn't
        // match "neck" or "pain" in the transcript.
        let selected = select_icd9_candidates(
            "Patient reports left-sided neck pain. Previously had right neck pain.",
            None,
            None,
        );
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"723.1"),
            "723.1 (CERVICALGIA) must be in candidates for a neck-pain transcript. Got: {codes:?}"
        );
    }

    // ---- Issue #5: Deterministic tie-breaking ----

    #[test]
    fn selection_is_deterministic_across_repeated_calls() {
        // Transcript with many single-token matches that produce large tie groups.
        let transcript = "Patient has fracture, dermatitis, neoplasm, and ulcer.";
        let first: Vec<String> = select_icd9_candidates(transcript, None, None)
            .into_iter()
            .map(|e| e.code)
            .collect();
        for run in 1..20 {
            let next: Vec<String> = select_icd9_candidates(transcript, None, None)
                .into_iter()
                .map(|e| e.code)
                .collect();
            assert_eq!(
                first, next,
                "selection differed on run {run} — tie-breaking must be deterministic"
            );
        }
    }

    #[test]
    fn tied_scores_sort_by_code_ascending() {
        // Empty transcript gives every baseline entry the same floor score (1),
        // so the entire result must be strictly sorted by code ascending.
        let selected = select_icd9_candidates("", None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.windows(2).all(|w| w[0] < w[1]),
            "tied baseline entries must sort deterministically by code asc: {codes:?}"
        );
    }

    // ---- Issue #6: specificity_adjustment rewards 4-digit BC MSP codes ----

    #[test]
    fn specificity_adjustment_rewards_four_and_five_digit_codes() {
        // 4-digit dotted codes (the vast majority of BC MSP specific codes)
        assert_eq!(specificity_adjustment("401.9"), 1);
        assert_eq!(specificity_adjustment("250.3"), 1);
        assert_eq!(specificity_adjustment("786.5"), 1);
        assert_eq!(specificity_adjustment("V72.0"), 1);

        // 5-digit dotted codes
        assert_eq!(specificity_adjustment("053.20"), 1);
        assert_eq!(specificity_adjustment("V67.51"), 1);

        // V-screening / family-history codes keep +1 boost
        assert_eq!(specificity_adjustment("V77.0"), 1);
        assert_eq!(specificity_adjustment("V81.0"), 1);
        assert_eq!(specificity_adjustment("V16.0"), 1);
        assert_eq!(specificity_adjustment("V17.3"), 1);
        assert_eq!(specificity_adjustment("V18.0"), 1);
        assert_eq!(specificity_adjustment("V20.2"), 1);

        // V70 routine exam penalty stays -1
        assert_eq!(specificity_adjustment("V70.0"), -1);
        assert_eq!(specificity_adjustment("V70"), -1);

        // 3-digit unspecified and nodot alpha/E/V codes stay 0
        assert_eq!(specificity_adjustment("401"), 0);
        assert_eq!(specificity_adjustment("250"), 0);
        assert_eq!(specificity_adjustment("477"), 0);
        assert_eq!(specificity_adjustment("01A"), 0);
        assert_eq!(specificity_adjustment("E01"), 0);

        // Explicit 4-digit vs 3-digit preference
        assert!(specificity_adjustment("401.9") > specificity_adjustment("401"));
        assert!(specificity_adjustment("250.3") > specificity_adjustment("250"));
    }

    #[test]
    fn four_digit_codes_rank_above_three_digit_parents_in_selection() {
        // 250.0 (4-digit) should outrank 250 (3-digit) for "diabetes mellitus".
        let dm = select_icd9_candidates("Follow-up for diabetes mellitus.", None, None);
        let dm_codes: Vec<&str> = dm.iter().map(|e| e.code.as_str()).collect();
        let pos_250_0 = dm_codes
            .iter()
            .position(|&c| c == "250.0")
            .expect("250.0 should be selected");
        if let Some(pos_250) = dm_codes.iter().position(|&c| c == "250") {
            assert!(
                pos_250_0 < pos_250,
                "4-digit 250.0 should rank before 3-digit 250: {dm_codes:?}"
            );
        }

        // 250.3 (4-digit) should outrank 250 (3-digit) for diabetic renal disease.
        let dm_renal = select_icd9_candidates(
            "Patient has diabetes with renal manifestations.",
            None,
            None,
        );
        let renal_codes: Vec<&str> = dm_renal.iter().map(|e| e.code.as_str()).collect();
        let pos_250_3 = renal_codes
            .iter()
            .position(|&c| c == "250.3")
            .expect("250.3 should be selected");
        if let Some(pos_250) = renal_codes.iter().position(|&c| c == "250") {
            assert!(
                pos_250_3 < pos_250,
                "4-digit 250.3 should rank before 3-digit 250: {renal_codes:?}"
            );
        }

        // 401.9 (4-digit) should outrank 401 (3-digit) for essential hypertension.
        let htn = select_icd9_candidates("Patient has essential hypertension.", None, None);
        let htn_codes: Vec<&str> = htn.iter().map(|e| e.code.as_str()).collect();
        let pos_401_9 = htn_codes
            .iter()
            .position(|&c| c == "401.9")
            .expect("401.9 should be selected");
        if let Some(pos_401) = htn_codes.iter().position(|&c| c == "401") {
            assert!(
                pos_401_9 < pos_401,
                "4-digit 401.9 should rank before 3-digit 401: {htn_codes:?}"
            );
        }
    }

    // ---- Issue #7: Specialty / multi-problem visits not starved by baseline ----

    #[test]
    fn rich_specialty_transcript_gets_more_than_15_non_baseline_candidates() {
        // Multi-problem specialty transcript spanning cardiology, psychiatry,
        // orthopedics, dermatology, OB/GYN, and surgery — none in the 29-code
        // family-medicine baseline. Previously capped at 11 non-baseline slots.
        let transcript = "\
            Patient presents with atrial fibrillation, pericarditis, mitral stenosis, \
            congestive heart failure, bipolar disorder, panic disorder, schizophrenia, \
            rotator cuff sprain, carpal tunnel syndrome, rheumatoid arthritis, \
            plantar fasciitis, gout, psoriasis, cellulitis, eczema, endometriosis, \
            preeclampsia, appendicitis, cholelithiasis, diverticulitis, ulcerative colitis, \
            peptic ulcer disease, chronic kidney disease, sleep apnea, and iron deficiency anemia.";
        let selected = select_icd9_candidates(transcript, None, None);
        assert!(
            selected.len() <= MAX_CANDIDATES,
            "must respect MAX_CANDIDATES cap"
        );

        let baseline_codes: HashSet<&str> = PRIMARY_CARE_BASELINE.iter().copied().collect();
        let non_baseline: Vec<&str> = selected
            .iter()
            .map(|e| e.code.as_str())
            .filter(|code| !baseline_codes.contains(code))
            .collect();
        assert!(
            non_baseline.len() > 15,
            "rich specialty transcript should receive >15 non-baseline candidates \
             (was previously starved at 11); got {}: {non_baseline:?}",
            non_baseline.len()
        );
    }

    #[test]
    fn sparse_transcript_preserves_full_primary_care_baseline() {
        let selected = select_icd9_candidates(
            "Routine annual wellness check, labs reviewed, feeling fine.",
            None,
            None,
        );
        let codes: HashSet<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        for baseline in PRIMARY_CARE_BASELINE {
            assert!(
                codes.contains(baseline),
                "sparse transcript must preserve baseline code {baseline}; got {codes:?}"
            );
        }
    }

    // ---- Issue #9: CODE_LIKE_RE and CLINICAL_ABBREVIATIONS ----

    #[test]
    fn code_like_regex_captures_alpha_suffix_and_nodot_e_and_v_codes() {
        // Alpha-suffixed BC MSP additional code (01A: DIZZINESS, VERTIGO, INSOMNIA)
        let alpha = select_icd9_candidates("Prior visit billed under 01A.", None, None);
        let alpha_codes: Vec<&str> = alpha.iter().map(|e| e.code.as_str()).collect();
        assert!(
            alpha_codes.contains(&"01A"),
            "alpha-suffixed code 01A mentioned verbatim must be selected: {alpha_codes:?}"
        );

        // Nodot BC MSP E-code (E01: HIGH REFRACTIVE ERROR)
        let ecode = select_icd9_candidates("Optometry referral documented E01.", None, None);
        let ecode_codes: Vec<&str> = ecode.iter().map(|e| e.code.as_str()).collect();
        assert!(
            ecode_codes.contains(&"E01"),
            "nodot E-code E01 mentioned verbatim must be selected: {ecode_codes:?}"
        );

        // Nodot V-code (V70: GENERAL MEDICAL EXAMINATION)
        let vcode = select_icd9_candidates("Previous chart referenced V70.", None, None);
        let vcode_codes: Vec<&str> = vcode.iter().map(|e| e.code.as_str()).collect();
        assert!(
            vcode_codes.contains(&"V70"),
            "nodot V-code V70 mentioned verbatim must be selected: {vcode_codes:?}"
        );

        // Non-existent code-like strings are safely ignored via code_to_idx lookup.
        let bogus = select_icd9_candidates("Room 25a, corridor e11, suite v99.", None, None);
        let bogus_codes: Vec<&str> = bogus.iter().map(|e| e.code.as_str()).collect();
        assert!(!bogus_codes.contains(&"25A"));
        assert!(!bogus_codes.contains(&"E11"));
        assert!(!bogus_codes.contains(&"V99"));

        // Word-boundary guard: embedded substrings inside larger words do not match.
        assert!(CODE_LIKE_RE.find("level01a").is_none());
        assert!(CODE_LIKE_RE.find("five70").is_none());
    }

    #[test]
    fn htn_abbreviation_expands_to_hypertension() {
        let tokens = tokenize("Patient has poorly controlled HTN");
        assert!(
            tokens.iter().any(|t| t == "hypertension"),
            "HTN must expand to hypertension, got: {tokens:?}"
        );

        let selected = select_icd9_candidates("Follow-up for HTN, refilling ramipril.", None, None);
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes.contains(&"401.9"),
            "HTN transcript must surface 401.9: {codes:?}"
        );
        // 401.9 should rank ahead of unmatched baseline floor entries (e.g. V16.0).
        let pos_401_9 = codes.iter().position(|&c| c == "401.9").unwrap();
        let pos_v16_0 = codes.iter().position(|&c| c == "V16.0").unwrap();
        assert!(
            pos_401_9 < pos_v16_0,
            "HTN-scored 401.9 should rank above unmatched baseline V16.0: {codes:?}"
        );
    }

    #[test]
    fn pe_physical_exam_does_not_inject_pulmonary_embolism() {
        for sample in [
            "PE: lungs clear, heart regular",
            "PE : BP 120/80, HR 72",
            "PE - normal heart and lungs",
            "PE — unremarkable",
            "PE – benign abdomen",
            "PE\nGeneral: well appearing",
            "On PE, lungs are clear bilaterally",
            "PE normal, no distress",
            "PE unremarkable today",
            "PE deferred",
        ] {
            let tokens = tokenize(sample);
            assert!(
                !tokens.iter().any(|t| t == "pulmonary" || t == "embolism"),
                "Physical exam sample {sample:?} must NOT expand PE to pulmonary embolism; got {tokens:?}"
            );
        }

        let selected = select_icd9_candidates(
            "PE: lungs clear, heart regular, abdomen soft and nontender.",
            None,
            None,
        );
        let codes: Vec<&str> = selected.iter().map(|e| e.code.as_str()).collect();
        assert!(
            !codes.contains(&"415.1"),
            "PE: physical exam header must NOT inject pulmonary embolism (415.1): {codes:?}"
        );
    }

    #[test]
    fn pe_pulmonary_embolism_context_still_expands() {
        for sample in [
            "Rule out PE",
            "History of PE and DVT",
            "Suspected acute PE",
            "Patient on PE prophylaxis",
            "PE-related dyspnea",
        ] {
            let tokens = tokenize(sample);
            assert!(
                tokens.iter().any(|t| t == "pulmonary") && tokens.iter().any(|t| t == "embolism"),
                "Pulmonary embolism sample {sample:?} should expand PE; got {tokens:?}"
            );
        }

        let selected_ro = select_icd9_candidates("Acute dyspnea, rule out PE.", None, None);
        let codes_ro: Vec<&str> = selected_ro.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes_ro.contains(&"415.1"),
            "'rule out PE' should select 415.1 (pulmonary embolism): {codes_ro:?}"
        );

        let selected_hx =
            select_icd9_candidates("History of PE, continuing anticoagulation.", None, None);
        let codes_hx: Vec<&str> = selected_hx.iter().map(|e| e.code.as_str()).collect();
        assert!(
            codes_hx.contains(&"415.1"),
            "'history of PE' should select 415.1 (pulmonary embolism): {codes_hx:?}"
        );
    }

    #[test]
    fn select_icd_candidates_supports_icd10_and_icd11_with_verified_baselines_and_verbatim_codes() {
        // Every ICD-10 and ICD-11 baseline code must exist in its bundled catalog.
        for code in ICD10_PRIMARY_CARE_BASELINE {
            assert!(
                icd::find_by_code(IcdCodeSystem::Icd10, code).is_some(),
                "ICD-10 baseline code {code} missing from catalog"
            );
        }
        for code in ICD11_PRIMARY_CARE_BASELINE {
            let entry = icd::find_by_code(IcdCodeSystem::Icd11, code)
                .unwrap_or_else(|| panic!("ICD-11 baseline code {code} missing from catalog"));
            assert!(
                !entry.is_extension,
                "ICD-11 baseline code {code} must be a stem code, not extension"
            );
        }

        // ICD-10 selection surfaces U07.1 and dotless S060X1A -> S06.0X1A.
        let c10 = select_icd_candidates(
            IcdVersion::Icd10,
            "Patient tested positive for COVID-19 (U07.1) and had concussion s060x1a.",
            None,
            None,
        );
        let codes10: Vec<&str> = c10.iter().map(|e| e.code.as_str()).collect();
        assert!(codes10.contains(&"U07.1"), "expected U07.1: {codes10:?}");
        assert!(
            codes10.contains(&"S06.0X1A"),
            "expected dotless S060X1A normalized to S06.0X1A: {codes10:?}"
        );

        // ICD-11 selection surfaces 1A00 / BA00 and never surfaces Chapter X extensions.
        let c11 = select_icd_candidates(
            IcdVersion::Icd11,
            "Patient has cholera 1A00 and essential hypertension with right-sided pain XK9K.",
            None,
            None,
        );
        let codes11: Vec<&str> = c11.iter().map(|e| e.code.as_str()).collect();
        assert!(codes11.contains(&"1A00"), "expected 1A00: {codes11:?}");
        assert!(codes11.contains(&"BA00"), "expected BA00: {codes11:?}");
        assert!(
            c11.iter().all(|e| !e.is_extension),
            "ICD-11 candidates must never include Chapter X extension codes"
        );
    }
}
