//! PHI/PII redactor using regular-expression pattern matching.
//!
//! `PhiRedactor::redact` replaces sensitive tokens with bracketed placeholders
//! such as `[SSN]`, `[PHONE]`, `[EMAIL]`, `[DOB]`, `[MRN]`, `[ADDRESS]`,
//! and `[ZIP]`.
//!
//! # Pattern ordering and false-positive avoidance
//!
//! Patterns are applied in a fixed order (SSN → PHONE → EMAIL → DOB → MRN →
//! ADDRESS → ZIP). The SSN, MRN, DOB, and ZIP patterns require a **keyword
//! prefix** (e.g. `SSN:`, `DOB:`, `zip code`) to avoid false positives on
//! lab values, reference numbers, and clinical fractions like `BP 120/80`.
//! Adding a new regex that matches bare 9-digit or 5-digit numbers will
//! redact legitimate clinical content — always require contextual keywords.
//!
//! # Extensions
//!
//! Per-recording patterns (patient name, datetime) are passed as
//! [`Extension`]s via [`PhiRedactor::redact_with`]. Structured static patterns
//! (`SSN`, `PHONE`, `EMAIL`, `DOB`, `MRN`, `ADDRESS`, `ZIP`, `POSTAL`) run
//! first, followed by structured extensions (such as datetime), and finally
//! free-text patient-name extensions (`[PT_NAME]`). Running structured patterns
//! first ensures compound identifiers like `"john.smith@acme-clinic.org"` or
//! `"DOB: April 15, 1985"` are redacted whole instead of being fragmented into
//! partial placeholders that would defeat `EMAIL` or `DOB` matching. Use
//! [`names::build_patient_name_extension`] and
//! [`datetime::build_datetime_extension`] rather than hand-rolling the
//! regex — they handle possessives, salutations, and date-format edge
//! cases.
//!
//! # Where it is used
//!
//! - [`crate::audit_logger::AuditLogger`] — redacts log payloads.
//! - `src-tauri/corpus_export` — scrubs transcripts before writing the
//!   training-corpus JSONL; emits manifest warnings on residual PHI.

use lazy_static::lazy_static;
use regex::Regex;

// ─── Pattern definitions ──────────────────────────────────────────────────────

struct RedactionPattern {
    regex: Regex,
    placeholder: &'static str,
}

lazy_static! {
    static ref PATTERNS: Vec<RedactionPattern> = {
        let defs: &[(&str, &'static str)] = &[
            // Social Security Number: require keyword prefix to avoid false positives
            // on lab values, reference numbers, and other 9-digit sequences.
            (r"(?i)(?:SSN|Social\s+Security(?:\s+Number)?|Social\s+Sec|SS#|SS\s+#)\s*:?\s*\d{3}-?\d{2}-?\d{4}", "[SSN]"),
            // Phone numbers (US-centric, optional country code)
            (
                r"\b(?:\+?1[-.\s]?)?\(?\d{3}\)?[-.\s]?\d{3}[-.\s]?\d{4}\b",
                "[PHONE]",
            ),
            // E-mail addresses
            (
                r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}\b",
                "[EMAIL]",
            ),
            // Date of birth with keyword prefix (US/slash, ISO YYYY-MM-DD, or named month)
            (
                r"(?i)\b(?:DOB|Date\s+of\s+Birth|Born|D\.O\.B\.?)\s*:?\s*(?:\d{4}[-/]\d{1,2}[-/]\d{1,2}|\d{1,2}[-/]\d{1,2}[-/]\d{2,4}|(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]*\s+\d{1,2},?\s+\d{4})\b",
                "[DOB]",
            ),
            // Medical record number with keyword prefix
            (
                r"(?i)\b(?:MRN|Medical\s+Record|Record\s*#?|Chart\s*#?)\s*:?\s*[A-Z0-9\-]{4,20}\b",
                "[MRN]",
            ),
            // Street addresses: "123 Main Street", "456 Oak Ave", etc.
            (
                r"\b\d{1,5}\s+[A-Za-z]+(?:\s+[A-Za-z]+)*\s+(?:St|Street|Ave|Avenue|Blvd|Boulevard|Dr|Drive|Ln|Lane|Rd|Road|Ct|Court|Way|Pl|Place)\.?\b",
                "[ADDRESS]",
            ),
            // US ZIP codes: require "zip"/"zip code" keyword or a two-UPPERCASE-letter
            // US state abbreviation (word-boundary anchored, case-sensitive match)
            // before the 5-digit code to avoid false positives on medical values.
            (r"(?:(?i)zip(?:\s+code)?|(?-i)\b[A-Z]{2}\b)\s+\d{5}(?:-\d{4})?", "[ZIP]"),
            // Canadian postal codes: require postal keyword or Canadian province
            // abbreviation before `A1A 1A1` / `A1A-1A1` / `A1A1A1`.
            (
                r"(?:(?i)postal(?:\s+code)?\s*:?|(?-i)\b(?:AB|BC|MB|NB|NL|NS|NT|NU|ON|PE|QC|SK|YT)\b)\s+[ABCEGHJ-NPRSTVXYabceghj-nprstvxy]\d[ABCEGHJ-NPRSTV-Zabceghj-nprstv-z][-\s]?\d[ABCEGHJ-NPRSTV-Zabceghj-nprstv-z]\d\b",
                "[POSTAL]",
            ),
        ];

        // Skip patterns that fail to compile rather than panicking. A typo in
        // a hardcoded regex is caught by the unit tests below in CI; this
        // fallback means an unlikely runtime failure degrades gracefully
        // instead of killing the process on startup.
        defs.iter()
            .filter_map(|(pat, placeholder)| match Regex::new(pat) {
                Ok(regex) => Some(RedactionPattern { regex, placeholder }),
                Err(e) => {
                    tracing::error!("Invalid PHI regex `{pat}`: {e} — pattern skipped");
                    None
                }
            })
            .collect()
    };
}

// ─── Extension API ───────────────────────────────────────────────────────────

/// A compiled extension pattern that can be added to a redaction pass.
///
/// Built per-export from the recording's patient name (via
/// [`names::build_patient_name_extension`]) and the datetime pattern (via
/// [`datetime::build_datetime_extension`]). In [`PhiRedactor::redact_with`],
/// structured static patterns run first, followed by non-name extensions
/// (such as datetime), and finally `[PT_NAME]` extensions so free-text name
/// replacements cannot break structured `EMAIL`, `DOB`, or date tokens.
///
/// `Extension` is `Clone` so a single datetime extension can be reused
/// across every row of a bulk export.
#[derive(Clone)]
pub struct Extension {
    /// Compiled regex. Must be constructed once and reused — regex
    /// compilation is expensive.
    pub regex: Regex,
    /// Replacement text (e.g. `"[PT_NAME]"`, `"[DATE]"`). Use bracketed
    /// uppercase names to match the static-pattern convention.
    pub placeholder: &'static str,
}

// ─── Public API ───────────────────────────────────────────────────────────────

/// Redacts PHI/PII from text.
///
/// `PhiRedactor` is a stateless unit struct — all state lives in the
/// lazily-compiled static pattern table. Construct with `new()` or
/// `Default::default()`; all redaction methods are also available as
/// associated functions (no `self` required).
pub struct PhiRedactor;

impl PhiRedactor {
    /// Create a new redactor instance.
    ///
    /// Equivalent to `PhiRedactor::default()`. The instance itself carries
    /// no state — it exists only so callers that prefer method-call syntax
    /// (`PhiRedactor::new().redact(...)`) can use it.
    pub fn new() -> Self {
        Self
    }

    /// Replace all detected PHI tokens in `text` with bracketed placeholders.
    ///
    /// Patterns are applied in order (SSN → PHONE → EMAIL → DOB → MRN →
    /// ADDRESS → ZIP), so a more specific pattern wins if it matches first.
    /// Returns the input unchanged when no patterns match.
    ///
    /// Use [`PhiRedactor::redact_with`] instead when per-recording context
    /// (patient name, datetime) is available — those identifiers are not
    /// covered by the static pattern set.
    pub fn redact(text: &str) -> String {
        let mut result = text.to_string();
        for pattern in PATTERNS.iter() {
            let replaced = pattern
                .regex
                .replace_all(&result, pattern.placeholder)
                .into_owned();
            result = replaced;
        }
        result
    }

    /// Returns `true` if `text` contains at least one PHI token matched by
    /// the static pattern set.
    ///
    /// Use [`PhiRedactor::contains_phi_with`] to also check per-recording
    /// extensions (patient name, datetime).
    pub fn contains_phi(text: &str) -> bool {
        PATTERNS.iter().any(|p| p.regex.is_match(text))
    }

    /// Same as [`PhiRedactor::redact`], but also applies the given `extensions`.
    ///
    /// Ordering is security-critical:
    /// 1. Structured static patterns (`SSN`, `PHONE`, `EMAIL`, `DOB`, `MRN`,
    ///    `ADDRESS`, `ZIP`, `POSTAL`) run **first** so compound tokens such as
    ///    `john.smith@acme-clinic.org` or `DOB: April 15, 1985` are redacted
    ///    whole before a patient-name extension can rewrite a sub-token into
    ///    `[PT_NAME]` and defeat `EMAIL`/`DOB` matching.
    /// 2. Structured/non-name extensions (e.g. `[DATE]`) run next so month
    ///    names that double as patient names (`April`, `May`, `June`) do not
    ///    fragment long-form dates like `April 15, 2026`.
    /// 3. Free-text `[PT_NAME]` extensions run last to catch remaining patient
    ///    name mentions.
    pub fn redact_with(text: &str, extensions: &[Extension]) -> String {
        let mut result = text.to_string();
        for pattern in PATTERNS.iter() {
            result = pattern
                .regex
                .replace_all(&result, pattern.placeholder)
                .into_owned();
        }
        for ext in extensions.iter().filter(|e| e.placeholder != "[PT_NAME]") {
            result = ext.regex.replace_all(&result, ext.placeholder).into_owned();
        }
        for ext in extensions.iter().filter(|e| e.placeholder == "[PT_NAME]") {
            result = ext.regex.replace_all(&result, ext.placeholder).into_owned();
        }
        result
    }

    /// Same predicate as [`PhiRedactor::contains_phi`], but checks both
    /// the supplied extensions and the static pattern set.
    ///
    /// Used by `src-tauri/corpus_export` as a post-redaction sanity check:
    /// if this still returns `true` after `redact_with`, a manifest
    /// warning is emitted.
    pub fn contains_phi_with(text: &str, extensions: &[Extension]) -> bool {
        extensions.iter().any(|e| e.regex.is_match(text))
            || PATTERNS.iter().any(|p| p.regex.is_match(text))
    }
}

impl Default for PhiRedactor {
    fn default() -> Self {
        Self::new()
    }
}

/// Datetime redaction extension.
///
/// Matches ISO datetimes/dates, US short dates with 4-digit years (avoids
/// clinical-fraction collision on `BP 120/80`), and long English dates
/// like "May 11, 2026".
pub mod datetime {
    use super::{Extension, Regex};

    /// Build a compiled [`Extension`] that replaces datetime tokens with
    /// `[DATE]`.
    ///
    /// Safe to call repeatedly — the regex is compiled fresh each time but
    /// is cheap enough for per-export construction. Clone the resulting
    /// extension if you need to reuse it across many rows.
    ///
    /// # Panics
    ///
    /// Panics if the hardcoded regex fails to compile. This is a bug —
    /// the pattern is tested in CI and should never fail at runtime.
    pub fn build_datetime_extension() -> Extension {
        // Conservative: match ISO datetime first, then specific
        // unambiguous date formats. Avoid bare MM/DD which collides
        // with clinical fractions.
        // - ISO datetime: 2026-05-11T14:30:00 or 2026-05-11 14:30:00
        // - ISO date alone: 2026-05-11 (requires 4-digit year)
        // - US short date: MM/DD/YYYY (requires 4-digit year)
        // - Long English: "May 11, 2026"
        let pat = r"(?ix)
            \b
            (?:
                \d{4}-\d{2}-\d{2}(?:[T\s]\d{2}:\d{2}(?::\d{2})?)?     # ISO date(+time)
                |
                \d{1,2}/\d{1,2}/\d{4}                                 # US short date with 4-digit year
                |
                (?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]*\s+\d{1,2},?\s+\d{4}  # Long form
            )
            \b
        ";
        let regex = Regex::new(pat).expect("hardcoded datetime regex");
        Extension {
            regex,
            placeholder: "[DATE]",
        }
    }
}

/// Per-recording patient-name pattern construction.
///
/// Builds a single [`Extension`] that matches the full name, possessive
/// form ("Jane Smith's"), first name alone, and last name preceded by a
/// salutation ("Mr. Smith", "Dr. Smith"). Returns `None` if the input is
/// empty or whitespace-only.
///
/// The regex is assembled from escaped name tokens so special characters
/// in names (hyphens, apostrophes) are handled safely.
pub mod names {
    use super::{Extension, Regex};

    /// Common English/clinical words that can appear as surnames; redacting
    /// them bare without a title or first name would corrupt clinical text.
    const AMBIGUOUS_COMMON_SURNAMES: &[&str] = &[
        "april", "back", "best", "bill", "black", "blue", "brown", "care", "case", "cold", "cook",
        "day", "dose", "east", "fall", "fine", "free", "good", "gray", "green", "grey", "hall",
        "hand", "head", "heart", "high", "hill", "june", "lane", "long", "low", "march", "mark",
        "may", "new", "north", "note", "old", "page", "pain", "park", "plan", "read", "red",
        "rest", "short", "small", "south", "strong", "test", "ward", "well", "west", "white",
        "young",
    ];

    struct NormalizedPatientName {
        raw_parts: Vec<String>,
        first: String,
        surname: Option<String>,
        /// All surname tokens (the full surname plus each hyphen-separated
        /// sub-component, deduplicated).
        surname_components: Vec<String>,
    }

    fn clean_name_token(raw: &str) -> String {
        raw.trim_matches(|c: char| !c.is_alphabetic() && c != '-' && c != '\'')
            .to_string()
    }

    fn is_ambiguous_surname_token(tok: &str) -> bool {
        let cleaned = tok.trim_matches(|c: char| !c.is_alphabetic());
        let lower = cleaned.to_ascii_lowercase();
        lower.len() < 2 || AMBIGUOUS_COMMON_SURNAMES.contains(&lower.as_str())
    }

    /// Normalize both `"First [Middle ...] Last"` and `"Last, First [Middle ...]"`
    /// into shared first/surname/compound-component fields so redaction and
    /// residual ambiguity detection always agree (#29).
    fn normalize_patient_name(patient_name: &str) -> Option<NormalizedPatientName> {
        let trimmed = patient_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (first, surname, raw_parts) =
            if let Some((before_comma, after_comma)) = trimmed.split_once(',') {
                let surname_raw: Vec<String> = before_comma
                    .split_whitespace()
                    .map(clean_name_token)
                    .filter(|s| !s.is_empty())
                    .collect();
                let given_raw: Vec<String> = after_comma
                    .split_whitespace()
                    .map(clean_name_token)
                    .filter(|s| !s.is_empty())
                    .collect();
                if surname_raw.is_empty() && given_raw.is_empty() {
                    return None;
                }
                let surname = if surname_raw.is_empty() {
                    None
                } else {
                    Some(surname_raw.join(" "))
                };
                let first = given_raw
                    .first()
                    .cloned()
                    .or_else(|| surname_raw.first().cloned())
                    .unwrap_or_default();
                let mut ordered = given_raw;
                ordered.extend(surname_raw);
                (first, surname, ordered)
            } else {
                let parts: Vec<String> = trimmed
                    .split_whitespace()
                    .map(clean_name_token)
                    .filter(|s| !s.is_empty())
                    .collect();
                if parts.is_empty() {
                    return None;
                }
                let first = parts[0].clone();
                // Conservatively retain ALL trailing tokens (`parts[1..]`) as the
                // potential multi-word surname phrase (e.g. "Alice Brown Smith" ->
                // "Brown Smith", "Brown", "Smith") so earlier surname components
                // are shared between redaction and ambiguous-residual exclusion (#R3-4).
                let surname = if parts.len() >= 2 {
                    Some(parts[1..].join(" "))
                } else {
                    None
                };
                (first, surname, parts)
            };

        let mut surname_components = Vec::new();
        if let Some(ref last) = surname {
            surname_components.push(last.clone());
            // Split both hyphenated ("Smith-Brown") and multi-word ("De La Cruz")
            // surnames into individual components.
            for sub in last.split(|c: char| c == '-' || c.is_whitespace()) {
                let c = sub.trim_matches(|ch: char| !ch.is_alphabetic() && ch != '\'');
                if !c.is_empty()
                    && !surname_components
                        .iter()
                        .any(|existing| existing.eq_ignore_ascii_case(c))
                {
                    surname_components.push(c.to_string());
                }
            }
        }

        Some(NormalizedPatientName {
            raw_parts,
            first,
            surname,
            surname_components,
        })
    }

    /// Returns true if any surname component (full surname or hyphenated/multi-word
    /// component, across both `First Last` and `Last, First` forms) is an
    /// ambiguous common word (or single character) that is intentionally left
    /// unredacted bare to avoid corrupting clinical terms (#29).
    pub fn has_ambiguous_bare_surname(patient_name: &str) -> bool {
        let Some(norm) = normalize_patient_name(patient_name) else {
            return false;
        };
        norm.surname_components
            .iter()
            .any(|tok| is_ambiguous_surname_token(tok))
    }

    /// Returns `true` when any intentionally-unredacted ambiguous surname
    /// component of `patient_name` (including reversed `Last, First` and
    /// compound hyphenated surnames such as `Alice Smith-Brown`) still appears
    /// as a standalone word in `text` — indicating the row must be excluded for
    /// manual review (#29).
    pub fn contains_ambiguous_bare_surname(patient_name: &str, text: &str) -> bool {
        let Some(norm) = normalize_patient_name(patient_name) else {
            return false;
        };
        for tok in &norm.surname_components {
            if !is_ambiguous_surname_token(tok) {
                continue;
            }
            let clean = tok.trim_matches(|c: char| !c.is_alphabetic());
            if clean.is_empty() {
                continue;
            }
            if regex::RegexBuilder::new(&format!(r"\b{}(?:'s)?\b", regex::escape(clean)))
                .case_insensitive(true)
                .build()
                .is_ok_and(|re| re.is_match(text))
            {
                return true;
            }
        }
        false
    }

    /// Build a compiled [`Extension`] that replaces occurrences of
    /// `patient_name` with `[PT_NAME]`.
    pub fn build_patient_name_extension(patient_name: &str) -> Option<Extension> {
        let norm = normalize_patient_name(patient_name)?;

        let escape = |s: &str| regex::escape(s);
        let mut alts: Vec<String> = Vec::new();

        // 1) Full name in canonical "First ... Last" order
        let full = norm
            .raw_parts
            .iter()
            .map(|p| escape(p))
            .collect::<Vec<_>>()
            .join(r"\s+");
        alts.push(format!(r"\b{full}(?:'s)?\b"));

        // 2) Reversed "Last, First" order for multi-part names
        if let Some(ref last) = norm.surname {
            let last_pat = last
                .split_whitespace()
                .map(&escape)
                .collect::<Vec<_>>()
                .join(r"\s+");
            alts.push(format!(r"\b{last_pat},\s*{}(?:'s)?\b", escape(&norm.first)));
        }

        // 3) First name alone
        if !norm.first.is_empty() {
            alts.push(format!(r"\b{}(?:'s)?\b", escape(&norm.first)));
        }

        // 4) Salutation + surname (full trailing phrase and final token) AND
        // every non-ambiguous surname component
        if let Some(ref last) = norm.surname {
            let last_pat = last
                .split_whitespace()
                .map(&escape)
                .collect::<Vec<_>>()
                .join(r"\s+");
            alts.push(format!(r"\b(?:Mr|Mrs|Ms|Miss|Dr)\.?\s+{last_pat}(?:'s)?\b"));
            if let Some(final_tok) = last.split_whitespace().last()
                && final_tok != last.as_str()
            {
                alts.push(format!(
                    r"\b(?:Mr|Mrs|Ms|Miss|Dr)\.?\s+{}(?:'s)?\b",
                    escape(final_tok)
                ));
                alts.push(format!(
                    r"\b{},\s*{}(?:'s)?\b",
                    escape(final_tok),
                    escape(&norm.first)
                ));
            }
            for comp in &norm.surname_components {
                if !is_ambiguous_surname_token(comp) {
                    let comp_pat = comp
                        .split_whitespace()
                        .map(&escape)
                        .collect::<Vec<_>>()
                        .join(r"\s+");
                    alts.push(format!(r"\b{comp_pat}(?:'s)?\b"));
                }
            }
        }

        let combined = format!(r"(?i)(?:{})", alts.join("|"));
        let regex = Regex::new(&combined).ok()?;
        Some(Extension {
            regex,
            placeholder: "[PT_NAME]",
        })
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_ssn() {
        // Keyword-prefixed SSN patterns should be redacted.
        assert_eq!(PhiRedactor::redact("SSN: 123-45-6789"), "[SSN]");
        assert_eq!(PhiRedactor::redact("SSN 123-45-6789"), "[SSN]");
        assert_eq!(
            PhiRedactor::redact("Social Security Number: 123-45-6789"),
            "[SSN]"
        );
        assert_eq!(PhiRedactor::redact("SS# 123456789"), "[SSN]");
    }

    #[test]
    fn does_not_redact_9_digit_numbers() {
        // 9-digit numbers without SSN keyword context must NOT be redacted.
        assert_eq!(
            PhiRedactor::redact("Lab value 123456789"),
            "Lab value 123456789"
        );
        assert_eq!(
            PhiRedactor::redact("Reference #987654321"),
            "Reference #987654321"
        );
        assert_eq!(
            PhiRedactor::redact("id 123456789 here"),
            "id 123456789 here"
        );
    }

    #[test]
    fn redacts_phone() {
        let out = PhiRedactor::redact("Call me at 555-867-5309");
        assert!(out.contains("[PHONE]"), "got: {}", out);
        let out2 = PhiRedactor::redact("(800) 555-1234 is the number");
        assert!(out2.contains("[PHONE]"), "got: {}", out2);
    }

    #[test]
    fn redacts_email() {
        let out = PhiRedactor::redact("Contact john.doe@example.com for help");
        assert!(out.contains("[EMAIL]"), "got: {}", out);
        assert!(!out.contains("john.doe@example.com"), "got: {}", out);
    }

    #[test]
    fn redacts_dob() {
        let out = PhiRedactor::redact("DOB: 01/15/1985");
        assert!(out.contains("[DOB]"), "got: {}", out);
        let out2 = PhiRedactor::redact("Date of Birth: 3-22-1990");
        assert!(out2.contains("[DOB]"), "got: {}", out2);
    }

    #[test]
    fn redacts_mrn() {
        let out = PhiRedactor::redact("MRN: ABC1234567");
        assert!(out.contains("[MRN]"), "got: {}", out);
        let out2 = PhiRedactor::redact("Chart #: XYZ-9876");
        assert!(out2.contains("[MRN]"), "got: {}", out2);
    }

    #[test]
    fn redacts_address() {
        let out = PhiRedactor::redact("lives at 123 Main Street in the city");
        assert!(out.contains("[ADDRESS]"), "got: {}", out);
        let out2 = PhiRedactor::redact("Sent to 45 Oak Ave");
        assert!(out2.contains("[ADDRESS]"), "got: {}", out2);
    }

    #[test]
    fn contains_phi_detects() {
        assert!(PhiRedactor::contains_phi("SSN: 123-45-6789"));
        assert!(PhiRedactor::contains_phi("email: foo@bar.com"));
        assert!(!PhiRedactor::contains_phi("Hello, world!"));
    }

    #[test]
    fn preserves_non_phi() {
        let text = "The patient is feeling well today.";
        assert_eq!(PhiRedactor::redact(text), text);
    }

    #[test]
    fn handles_multiple_patterns() {
        let text = "Patient john@example.com, SSN 123-45-6789, DOB 01/01/1990";
        let out = PhiRedactor::redact(text);
        assert!(out.contains("[EMAIL]"), "got: {}", out);
        assert!(out.contains("[SSN]"), "got: {}", out);
        assert!(out.contains("[DOB]"), "got: {}", out);
        assert!(!out.contains("john@example.com"), "got: {}", out);
        assert!(!out.contains("123-45-6789"), "got: {}", out);
    }

    #[test]
    fn redacts_zip() {
        // ZIP with explicit keyword prefix.
        let out = PhiRedactor::redact("zip code 90210");
        assert!(out.contains("[ZIP]"), "got: {}", out);
        // ZIP with two-letter state abbreviation.
        let out2 = PhiRedactor::redact("Springfield IL 62701");
        assert!(out2.contains("[ZIP]"), "got: {}", out2);
    }

    #[test]
    fn does_not_redact_5_digit_numbers() {
        // 5-digit numbers without address/zip context must NOT be redacted.
        assert_eq!(PhiRedactor::redact("WBC count 15000"), "WBC count 15000");
        assert_eq!(PhiRedactor::redact("Dose 10000 units"), "Dose 10000 units");
        assert_eq!(
            PhiRedactor::redact("Platelet count 85000"),
            "Platelet count 85000"
        );
    }

    #[test]
    fn redact_with_extensions_runs_extensions_first() {
        let ext = Extension {
            regex: Regex::new(r"(?i)\bJohn Smith\b").unwrap(),
            placeholder: "[PT_NAME]",
        };
        let input = "Mr. John Smith was seen for follow-up; reach him at john.smith@example.com.";
        let out = PhiRedactor::redact_with(input, &[ext]);
        assert!(out.contains("[PT_NAME]"), "name should be redacted: {out}");
        assert!(out.contains("[EMAIL]"), "email should be redacted: {out}");
        assert!(!out.contains("John Smith"), "raw name leaked: {out}");
    }

    #[test]
    fn redact_with_empty_extensions_matches_redact() {
        let input = "Call (555) 867-5309.";
        let a = PhiRedactor::redact(input);
        let b = PhiRedactor::redact_with(input, &[]);
        assert_eq!(a, b);
    }
}

#[cfg(test)]
mod datetime_tests {
    use super::*;

    #[test]
    fn datetime_extension_redacts_iso_format() {
        let ext = datetime::build_datetime_extension();
        let out = PhiRedactor::redact_with("Visit on 2026-05-11 14:30:00.", &[ext]);
        assert!(out.contains("[DATE]"), "{out}");
    }

    #[test]
    fn datetime_extension_redacts_us_short_date() {
        let ext = datetime::build_datetime_extension();
        let out = PhiRedactor::redact_with("Surgery scheduled 05/15/2026.", &[ext]);
        assert!(out.contains("[DATE]"), "{out}");
    }

    #[test]
    fn datetime_extension_does_not_redact_clinical_numbers() {
        let ext = datetime::build_datetime_extension();
        let cases = ["BP 120/80", "98.6 F", "Lab 5/15 reactive"];
        for c in cases {
            let out = PhiRedactor::redact_with(c, std::slice::from_ref(&ext));
            assert_eq!(out, c, "clinical number wrongly redacted: {c} -> {out}");
        }
    }
}

#[cfg(test)]
mod names_tests {
    use super::*;

    #[test]
    fn build_patient_name_extension_handles_full_name() {
        let ext =
            names::build_patient_name_extension("Jane Smith").expect("should build extension");
        let out = PhiRedactor::redact_with("Jane Smith presents with cough.", &[ext]);
        assert!(out.contains("[PT_NAME]"));
        assert!(!out.contains("Jane Smith"));
    }

    #[test]
    fn build_patient_name_extension_handles_possessive() {
        let ext = names::build_patient_name_extension("Jane Smith").unwrap();
        let out = PhiRedactor::redact_with("Reviewed Jane Smith's results today.", &[ext]);
        assert!(out.contains("[PT_NAME]"), "{out}");
    }

    #[test]
    fn build_patient_name_extension_handles_first_only() {
        let ext = names::build_patient_name_extension("Jane Smith").unwrap();
        let out = PhiRedactor::redact_with("Jane is doing well.", &[ext]);
        // First-name-only should still match.
        assert!(out.contains("[PT_NAME]"), "{out}");
    }

    #[test]
    fn build_patient_name_extension_handles_last_only_with_title() {
        let ext = names::build_patient_name_extension("Jane Smith").unwrap();
        let out = PhiRedactor::redact_with("Mrs. Smith returns for follow-up.", &[ext]);
        assert!(out.contains("[PT_NAME]"), "{out}");
    }

    #[test]
    fn build_patient_name_extension_returns_none_for_empty() {
        assert!(names::build_patient_name_extension("").is_none());
        assert!(names::build_patient_name_extension("   ").is_none());
    }

    #[test]
    fn build_patient_name_extension_does_not_match_unrelated_text() {
        let ext = names::build_patient_name_extension("Jane Smith").unwrap();
        let out = PhiRedactor::redact_with("Patient denied chest pain.", &[ext]);
        assert_eq!(out, "Patient denied chest pain.");
    }

    #[test]
    fn reversed_and_compound_surnames_redact_and_flag_ambiguous_components() {
        // Reversed "Last, First" redacts bare non-ambiguous surname.
        let ext_rev = names::build_patient_name_extension("Smith, Alice").unwrap();
        let out_rev = PhiRedactor::redact_with("Smith reports fatigue.", &[ext_rev]);
        assert_eq!(out_rev, "[PT_NAME] reports fatigue.");
        assert!(!names::has_ambiguous_bare_surname("Smith, Alice"));

        // Reversed "Last, First" with ambiguous surname flags residual.
        let ext_rev_amb = names::build_patient_name_extension("Brown, Alice").unwrap();
        let out_rev_amb = PhiRedactor::redact_with("Brown reports fatigue.", &[ext_rev_amb]);
        assert!(names::has_ambiguous_bare_surname("Brown, Alice"));
        assert!(names::contains_ambiguous_bare_surname(
            "Brown, Alice",
            &out_rev_amb
        ));

        // Compound hyphenated surname: non-ambiguous part redacted, ambiguous part flagged.
        let ext_comp = names::build_patient_name_extension("Alice Smith-Brown").unwrap();
        let out_comp =
            PhiRedactor::redact_with("Smith and Brown both appeared in notes.", &[ext_comp]);
        assert!(
            out_comp.starts_with("[PT_NAME]"),
            "non-ambiguous Smith should be redacted: {out_comp}"
        );
        assert!(names::has_ambiguous_bare_surname("Alice Smith-Brown"));
        assert!(names::contains_ambiguous_bare_surname(
            "Alice Smith-Brown",
            &out_comp
        ));

        // Forward-order multi-word surname with an ambiguous earlier component (#R3-4):
        // "Alice Brown Smith" must redact "Smith" and flag residual "Brown".
        let ext_multi = names::build_patient_name_extension("Alice Brown Smith").unwrap();
        let out_multi = PhiRedactor::redact_with("Brown reports fatigue.", &[ext_multi]);
        assert!(names::has_ambiguous_bare_surname("Alice Brown Smith"));
        assert!(names::contains_ambiguous_bare_surname(
            "Alice Brown Smith",
            &out_multi
        ));
    }

    #[test]
    fn patient_name_extension_does_not_leak_email_domain_or_dob() {
        // P0-5 regression (a): patient name matching email local-part must NOT
        // fragment the email and leak the domain.
        let pt_john = names::build_patient_name_extension("John Smith").unwrap();
        let dt = datetime::build_datetime_extension();
        let exts_john = [pt_john, dt.clone()];

        let email_text =
            "Patient John Smith can be reached at john.smith@acme-clinic.org or john@company.com.";
        let redacted_email = PhiRedactor::redact_with(email_text, &exts_john);
        assert!(
            !redacted_email.contains("acme-clinic.org"),
            "email domain leaked: {redacted_email}"
        );
        assert!(
            !redacted_email.contains("company.com"),
            "email domain leaked: {redacted_email}"
        );
        assert!(
            !redacted_email.contains("John") && !redacted_email.contains("Smith"),
            "patient name leaked: {redacted_email}"
        );
        assert_eq!(
            redacted_email,
            "Patient [PT_NAME] can be reached at [EMAIL] or [EMAIL]."
        );
        assert!(!PhiRedactor::contains_phi_with(&redacted_email, &exts_john));

        // P0-5 regression (b): month-like patient names ("April", "May", "June")
        // must NOT break DOB or long-form date redaction even when pt_name_ext
        // is passed before datetime_ext (matching corpus_export::export).
        for (name, month) in [
            ("April Smith", "April"),
            ("May Jones", "May"),
            ("June Miller", "June"),
        ] {
            let pt = names::build_patient_name_extension(name).unwrap();
            let exts = [pt, dt.clone()];
            let text = format!(
                "{name} (DOB: {month} 15, 1985) returns on {month} 20, 2026. {month} feels well."
            );
            let out = PhiRedactor::redact_with(&text, &exts);
            assert!(
                !out.contains("15, 1985"),
                "DOB day/year leaked for {name}: {out}"
            );
            assert!(
                !out.contains("20, 2026"),
                "date day/year leaked for {name}: {out}"
            );
            assert!(!out.contains(month), "first name leaked for {name}: {out}");
            assert_eq!(
                out,
                "[PT_NAME] ([DOB]) returns on [DATE]. [PT_NAME] feels well."
            );
            assert!(!PhiRedactor::contains_phi_with(&out, &exts));
        }
    }
}
