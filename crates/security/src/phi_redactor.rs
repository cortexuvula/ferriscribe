//! PHI/PII redactor using regular-expression pattern matching.
//!
//! `PhiRedactor::redact` replaces sensitive tokens with bracketed placeholders
//! such as `[SSN]`, `[PHN]`, `[SIN]`, `[PHONE]`, `[EMAIL]`, `[DOB]`, `[MRN]`,
//! `[ADDRESS]`, `[ZIP]`, and `[POSTAL]`.
//!
//! # Pattern ordering and false-positive avoidance
//!
//! Patterns are applied in a fixed order (SSN → labeled PHN → labeled SIN →
//! DOB → MRN → EMAIL → unlabeled BC PHN → unlabeled Canadian SIN → PHONE →
//! ADDRESS → ZIP → POSTAL). Labeled patterns (`SSN`, `DOB`, `MRN`, `ZIP`,
//! `POSTAL`, and labeled `PHN`/`SIN`) require a **keyword prefix** (e.g.
//! `SSN:`, `PHN:`, `SIN:`, `DOB:`, `zip code`) to avoid false positives on
//! lab values, reference numbers, and clinical fractions like `BP 120/80`.
//! Unlabeled BC PHNs (`9XXX XXX XXX`, `9XXX-XXX-XXX`, `9XXXXXXXXX`) and
//! unlabeled formatted Canadian SINs (`XXX-XXX-XXX`, `XXX XXX XXX`) require
//! cryptographic/check-digit validation (BC Ministry of Health MOD-11 and
//! Service Canada Luhn + valid prefix, respectively) so arbitrary numeric
//! sequences and North American 3-3-4 phone numbers are not misclassified.
//!
//! # Extensions
//!
//! Per-recording patterns (patient name, datetime) and optional aggressive
//! redaction patterns (providers, facilities, locations/postal codes via
//! [`build_aggressive_extensions`]) are passed as [`Extension`]s via
//! [`PhiRedactor::redact_with`]. Structured static patterns run first,
//! followed by non-name extensions (such as datetime, `[FACILITY]`,
//! `[PROVIDER]`, `[LOCATION]`), and finally free-text patient-name extensions
//! (`[PT_NAME]`). Running structured patterns first ensures compound
//! identifiers like `"john.smith@acme-clinic.org"` or `"DOB: April 15, 1985"`
//! are redacted whole instead of being fragmented into partial placeholders
//! that would defeat `EMAIL` or `DOB` matching. Use
//! [`names::build_patient_name_extension`] (Standard),
//! [`names::build_patient_name_extension_aggressive`] (Aggressive),
//! [`datetime::build_datetime_extension`], and [`build_aggressive_extensions`]
//! rather than hand-rolling regexes.
//!
//! # Where it is used
//!
//! - [`crate::audit_logger::AuditLogger`] — redacts log payloads.
//! - `src-tauri/corpus_export` — scrubs transcripts before writing the
//!   training-corpus JSONL; emits manifest warnings on residual PHI.

use lazy_static::lazy_static;
use regex::Regex;

// ─── Canadian identifier check-digit validators ───────────────────────────────

/// Validate a British Columbia Personal Health Number (PHN) using the
/// official BC Ministry of Health MOD-11 check-digit algorithm.
///
/// A BC PHN is 10 digits starting with `9` (spaces and hyphens are ignored).
/// Digits 2..=9 (0-indexed `1..=8`) are multiplied by weights
/// `[2, 4, 8, 5, 10, 9, 7, 3]`; each product is reduced modulo 11, the
/// remainders are summed and reduced modulo 11, and the expected check digit
/// is `(11 - (sum % 11)) % 11`. When `sum % 11 == 1`, the expected value is
/// `10`, which cannot match any single decimal digit `0..=9` and is invalid.
pub fn is_valid_bc_phn(input: &str) -> bool {
    let mut digits = [0u32; 10];
    let mut count = 0usize;
    for b in input.bytes() {
        match b {
            b'0'..=b'9' => {
                if count >= 10 {
                    return false;
                }
                digits[count] = (b - b'0') as u32;
                count += 1;
            }
            b' ' | b'-' => {}
            _ => return false,
        }
    }
    if count != 10 || digits[0] != 9 {
        return false;
    }
    const WEIGHTS: [u32; 8] = [2, 4, 8, 5, 10, 9, 7, 3];
    let sum: u32 = digits[1..9]
        .iter()
        .zip(WEIGHTS.iter())
        .map(|(&d, &w)| (d * w) % 11)
        .sum();
    let expected = (11 - (sum % 11)) % 11;
    expected == digits[9]
}

/// Validate a Canadian Social Insurance Number (SIN) using the official
/// Service Canada Luhn check-digit algorithm and valid first-digit prefixes.
///
/// A Canadian SIN is 9 digits (spaces and hyphens are ignored) starting with
/// `1..=7` or `9` (`0` is reserved for test/unassigned values and `8` is
/// reserved for business numbers). Every second digit (0-indexed `1, 3, 5, 7`)
/// is doubled (subtracting `9` if `>= 10`), and the total digit sum must be
/// divisible by `10`.
pub fn is_valid_canadian_sin(input: &str) -> bool {
    let mut digits = [0u32; 9];
    let mut count = 0usize;
    for b in input.bytes() {
        match b {
            b'0'..=b'9' => {
                if count >= 9 {
                    return false;
                }
                digits[count] = (b - b'0') as u32;
                count += 1;
            }
            b' ' | b'-' => {}
            _ => return false,
        }
    }
    if count != 9 || digits[0] == 0 || digits[0] == 8 {
        return false;
    }
    let sum: u32 = digits
        .iter()
        .enumerate()
        .map(|(i, &d)| {
            if i % 2 == 1 {
                let doubled = d * 2;
                if doubled >= 10 { doubled - 9 } else { doubled }
            } else {
                d
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

// ─── Pattern definitions ──────────────────────────────────────────────────────

type MatchValidator = fn(&str) -> bool;

struct RedactionPattern {
    regex: Regex,
    placeholder: &'static str,
    validator: Option<MatchValidator>,
}

impl RedactionPattern {
    fn replace_all(&self, text: &str) -> String {
        match self.validator {
            None => self.regex.replace_all(text, self.placeholder).into_owned(),
            Some(is_valid) => self
                .regex
                .replace_all(text, |caps: &regex::Captures| {
                    let matched = caps.get(0).map_or("", |m| m.as_str());
                    if is_valid(matched) {
                        self.placeholder.to_string()
                    } else {
                        matched.to_string()
                    }
                })
                .into_owned(),
        }
    }

    fn is_match(&self, text: &str) -> bool {
        match self.validator {
            None => self.regex.is_match(text),
            Some(is_valid) => self.regex.find_iter(text).any(|m| is_valid(m.as_str())),
        }
    }
}

lazy_static! {
    static ref PATTERNS: Vec<RedactionPattern> = {
        let defs: &[(&str, &'static str, Option<MatchValidator>)] = &[
            // Social Security Number: require keyword prefix to avoid false positives
            // on lab values, reference numbers, and other 9-digit sequences.
            (
                r"(?i)(?:SSN|Social\s+Security(?:\s+Number)?|Social\s+Sec|SS#|SS\s+#)\s*:?\s*\d{3}-?\d{2}-?\d{4}",
                "[SSN]",
                None,
            ),
            // Labeled BC Personal Health Number (PHN): 10-digit identifier starting
            // with 9 (compact or grouped). Explicit PHN label redacts even if a digit
            // was misheard in dictation.
            (
                r"(?i)\b(?:BC[ \t]+PHN|PHN|Personal[ \t]+Health[ \t]+(?:Number|No\.?)|CareCard(?:[ \t]+(?:Number|No\.?|#))?)[ \t]*(?:#[ \t]*)?:?[ \t]*(?:9\d{3}(?:[- ]?\d{3}){2}|9\d{2}[- ]\d{3}[- ]\d{4})\b",
                "[PHN]",
                None,
            ),
            // Labeled Canadian Social Insurance Number (SIN): 9-digit identifier
            // (compact or 3-3-3 grouped) with explicit SIN label.
            (
                r"(?i)\b(?:Social[ \t]+Insurance[ \t]+(?:Number|No\.?)|S\.I\.N\.?|SIN)(?:[ \t]*#)?[ \t]*:?[ \t]*\d{3}(?:[- ]?\d{3}){2}\b",
                "[SIN]",
                None,
            ),
            // Date of birth with keyword prefix (US/slash, ISO YYYY-MM-DD, or named month)
            (
                r"(?i)\b(?:DOB|Date\s+of\s+Birth|Born|D\.O\.B\.?)\s*:?\s*(?:\d{4}[-/]\d{1,2}[-/]\d{1,2}|\d{1,2}[-/]\d{1,2}[-/]\d{2,4}|(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]*\s+\d{1,2},?\s+\d{4})\b",
                "[DOB]",
                None,
            ),
            // Medical record number with keyword prefix
            (
                r"(?i)\b(?:MRN|Medical\s+Record|Record\s*#?|Chart\s*#?)\s*:?\s*[A-Z0-9\-]{4,20}\b",
                "[MRN]",
                None,
            ),
            // E-mail addresses (before unlabeled numeric IDs/phones so numeric
            // local-parts are never fragmented)
            (
                r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}\b",
                "[EMAIL]",
                None,
            ),
            // Unlabeled BC Personal Health Number (PHN): 4-3-3 grouped or compact
            // 10 digits starting with 9, validated with BC MOD-11 check digit.
            // Runs before PHONE so valid bare BC PHNs become [PHN], while 3-3-4
            // North American phone numbers (e.g. 905-555-1234, (905) 555-1234)
            // do not match here and fall through to PHONE.
            (
                r"\b(?:9\d{3}[- ]\d{3}[- ]\d{3}|9\d{9})\b",
                "[PHN]",
                Some(is_valid_bc_phn),
            ),
            // Unlabeled Canadian Social Insurance Number (SIN): 3-3-3 formatted
            // with valid prefix (1-7, 9) and Luhn check digit. Bare unseparated
            // 9-digit numbers require an explicit SIN label above.
            (
                r"\b(?:[1-79]\d{2}-\d{3}-\d{3}|[1-79]\d{2} \d{3} \d{3})\b",
                "[SIN]",
                Some(is_valid_canadian_sin),
            ),
            // Phone numbers (North American, optional country code)
            (
                r"\b(?:\+?1[-.\s]?)?\(?\d{3}\)?[-.\s]?\d{3}[-.\s]?\d{4}\b",
                "[PHONE]",
                None,
            ),
            // Street addresses: "123 Main Street", "456 Oak Ave", etc.
            (
                r"\b\d{1,5}\s+[A-Za-z]+(?:\s+[A-Za-z]+)*\s+(?:St|Street|Ave|Avenue|Blvd|Boulevard|Dr|Drive|Ln|Lane|Rd|Road|Ct|Court|Way|Pl|Place)\.?\b",
                "[ADDRESS]",
                None,
            ),
            // US ZIP codes: require "zip"/"zip code" keyword or a two-UPPERCASE-letter
            // US state abbreviation (word-boundary anchored, case-sensitive match)
            // before the 5-digit code to avoid false positives on medical values.
            (
                r"(?:(?i)zip(?:\s+code)?|(?-i)\b[A-Z]{2}\b)\s+\d{5}(?:-\d{4})?",
                "[ZIP]",
                None,
            ),
            // Canadian postal codes: require postal keyword or Canadian province
            // abbreviation before `A1A 1A1` / `A1A-1A1` / `A1A1A1`.
            (
                r"(?:(?i)postal(?:\s+code)?\s*:?|(?-i)\b(?:AB|BC|MB|NB|NL|NS|NT|NU|ON|PE|QC|SK|YT)\b)\s+[ABCEGHJ-NPRSTVXYabceghj-nprstvxy]\d[ABCEGHJ-NPRSTV-Zabceghj-nprstv-z][-\s]?\d[ABCEGHJ-NPRSTV-Zabceghj-nprstv-z]\d\b",
                "[POSTAL]",
                None,
            ),
        ];

        // Skip patterns that fail to compile rather than panicking. A typo in
        // a hardcoded regex is caught by the unit tests below in CI; this
        // fallback means an unlikely runtime failure degrades gracefully
        // instead of killing the process on startup.
        defs.iter()
            .filter_map(|(pat, placeholder, validator)| match Regex::new(pat) {
                Ok(regex) => Some(RedactionPattern {
                    regex,
                    placeholder,
                    validator: *validator,
                }),
                Err(e) => {
                    tracing::error!("Invalid PHI regex `{pat}`: {e} — pattern skipped");
                    None
                }
            })
            .collect()
    };

    static ref AGGRESSIVE_EXTENSIONS: Vec<Extension> = {
        // Note: inside `(?x)` extended regexes, Rust's `regex` crate ignores
        // unescaped spaces even inside `[...]` character classes, so horizontal
        // whitespace is written `[[:blank:]]` (space or tab, never newline).

        // 1. Named healthcare facilities / clinics / hospitals / health authorities / pharmacies -> [FACILITY]
        //
        // Uses strict case-sensitivity on proper-name tokens to avoid redacting
        // generic lowercase clinical prose ("follow up in clinic", "go to hospital",
        // "send to pharmacy") and SOAP headings ("Hospital Course:", "Mental Health:").
        let facility_pat = r#"(?x)
            # (a) Explicitly labeled facility lines with proper-name value
            (?i:\b(?:Facility|Hospital|Clinic|Pharmacy)[[:blank:]]*:[[:blank:]]*)
                (?-i:(?:St\.?|Saint|Mt\.?|Mount|[A-Z]{2,5}|[A-Z][a-zA-Z'\-]{2,})
                (?:[[:blank:]]+(?:of|and|the|on|de|du|des|la|le|&|St\.?|Saint|Mt\.?|Mount|[A-Z]{2,5}|[A-Z][a-zA-Z'\-]+)){0,5})
            |
            # (b) Canadian provincial/regional health authorities that omit 'Authority'
            (?-i:\b(?:Fraser|Vancouver[[:blank:]]+Coastal|Island|Interior|Northern|First[[:blank:]]+Nations|Saskatchewan|Nova[[:blank:]]+Scotia|Horizon|Vitalit[eé]|Eastern|Central|Western|Labrador-Grenfell)[[:blank:]]+Health(?:[[:blank:]]+Authority)?\b)
            |
            # (c) Named facilities ending in an explicit healthcare institution suffix
            (?-i:\b
                (?:St\.?|Saint|Mt\.?|Mount|Dr\.?|[A-Z]{2,4}|[A-Z][a-zA-Z'\-]{2,})
                (?:[[:blank:]]+(?:of|and|the|de|du|des|la|le|&|St\.?|Saint|Mt\.?|Mount|[A-Z]{2,4}|[A-Z][a-zA-Z'\-]+)){0,4}
                [[:blank:]]+
                (?:
                    (?:General|Memorial|Regional|Community|University|Children'?s|Women'?s|Teaching|Psychiatric|Rehabilitation)[[:blank:]]+Hospital
                    | Hospital
                    | (?:Medical|Health|Family|Walk-[Ii]n|Urgent[[:blank:]]+Care|Specialty|Outpatient|Dental|Eye|Skin|Heart|Pain|Cancer|Maternity|Pediatric|Women'?s|Men'?s)[[:blank:]]+Clinic
                    | Clinic
                    | (?:Medical|Health(?:[[:blank:]]+Care|[[:blank:]]+Sciences)?|Urgent(?:[[:blank:]]+and[[:blank:]]+Primary)?[[:blank:]]+Care|Cancer|Surgical|Diagnostic|Rehabilitation|Wellness|Care|Treatment)[[:blank:]]+Cent(?:re|er)
                    | Urgent(?:[[:blank:]]+and[[:blank:]]+Primary)?[[:blank:]]+Care(?:[[:blank:]]+(?:Clinic|Cent(?:re|er)))?
                    | (?:Drug[[:blank:]]+Mart[[:blank:]]+)?Pharmacy
                    | (?:Medical|Family)[[:blank:]]+(?:Practice|Associates|Group)
                    | Health[[:blank:]]+(?:Authority|Services(?:[[:blank:]]+Authority)?|System|Network)
                    | (?:Nursing|Care)[[:blank:]]+Home
                    | Infirmary
                    | Hospice
                )
            \b)
        "#;

        // 2. Provider / clinician names -> [PROVIDER]
        //
        // Uses Title-Case name tokens (never matching all-caps clinical acronyms like
        // BP/CT/MRI/PO/BID/PA or lowercase prose) and horizontal whitespace only so
        // matches never cross line breaks into SOAP headings. Dotted credentials
        // (M.D., D.O., N.P., R.N., P.A.) terminate on the literal dot rather than
        // `\b` so they match cleanly before whitespace, punctuation, or EOS.
        let provider_pat = r#"(?x)
            # (a) Labeled clinician lines that exclusively introduce a clinician name
            (?i:\b(?:Attending(?:[[:blank:]]+(?:Physician|Doctor|MD))?|Referring[[:blank:]]+(?:Physician|Doctor|Provider|MD)|Referred[[:blank:]]+by|Family[[:blank:]]+(?:Physician|Doctor)|Primary[[:blank:]]+Care[[:blank:]]+(?:Physician|Provider)|Consulting[[:blank:]]+Physician|Dictated[[:blank:]]+by|(?:Electronically[[:blank:]]+|Co-?)?Signed[[:blank:]]+by)[[:blank:]]*:?[[:blank:]]*)
                (?-i:(?:Dr\.?[[:blank:]]+)?
                    (?:(?:[A-Z]\.[[:blank:]]*){1,3})?
                    (?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?
                    (?:(?:,[[:blank:]]+|[[:blank:]]+(?:(?:[A-Z]\.[[:blank:]]*){1,2})?(?:(?:van|von|de|del|della|da|di|la|le|du|des)[[:blank:]]+){0,2})(?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?){0,3}\b
                    (?:,?[[:blank:]]+(?:M\.D\.|D\.O\.|N\.P\.|R\.N\.|P\.A\.-C\b|P\.A\.|(?:MD|DO|NP|RN|PA-C|PA|MBBS|MBChB|FRCPC|FRCSC|CCFP|FACS|FACP|PharmD|DPM|DDS|DMD|OD|PhD)\b))*)
            |
            # (b) Provider:/Clinician: labels — require Dr. title, 2+ name tokens, or a
            # credential so diarized transcript lines ("Provider: How are you feeling?")
            # are never corrupted.
            (?i:\b(?:(?:Healthcare|Care)[[:blank:]]+)?(?:Provider|Clinician)[[:blank:]]*:[[:blank:]]*)
                (?-i:(?:
                    Dr\.?[[:blank:]]+
                        (?:(?:[A-Z]\.[[:blank:]]*){1,3})?
                        (?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?
                        (?:[[:blank:]]+(?:(?:[A-Z]\.[[:blank:]]*){1,2})?(?:(?:van|von|de|del|della|da|di|la|le|du|des)[[:blank:]]+){0,2}(?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?){0,3}\b
                        (?:,?[[:blank:]]+(?:M\.D\.|D\.O\.|N\.P\.|R\.N\.|P\.A\.-C\b|P\.A\.|(?:MD|DO|NP|RN|PA-C|PA|MBBS|MBChB|FRCPC|FRCSC|CCFP|FACS|FACP|PharmD|DPM|DDS|DMD|OD|PhD)\b))*
                    |
                    (?:(?:[A-Z]\.[[:blank:]]*){1,3}(?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?
                        |
                        (?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?
                        (?:(?:,[[:blank:]]+|[[:blank:]]+(?:(?:[A-Z]\.[[:blank:]]*){1,2})?(?:(?:van|von|de|del|della|da|di|la|le|du|des)[[:blank:]]+){0,2})(?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?){1,3})\b
                        (?:,?[[:blank:]]+(?:M\.D\.|D\.O\.|N\.P\.|R\.N\.|P\.A\.-C\b|P\.A\.|(?:MD|DO|NP|RN|PA-C|PA|MBBS|MBChB|FRCPC|FRCSC|CCFP|FACS|FACP|PharmD|DPM|DDS|DMD|OD|PhD)\b))*
                ))
            |
            # (c) Dr. / Dr titled clinician names ("Dr. Sarah Chen", "Dr. J.R. Smith",
            # "Dr. Smith", "Dr Jane Doe, M.D.")
            (?-i:\bDr\.?[[:blank:]]+
                (?:(?:[A-Z]\.[[:blank:]]*){1,3})?
                (?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?
                (?:[[:blank:]]+(?:(?:[A-Z]\.[[:blank:]]*){1,2})?(?:(?:van|von|de|del|della|da|di|la|le|du|des)[[:blank:]]+){0,2}(?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?){0,3}
                (?:'s)?\b
                (?:,?[[:blank:]]+(?:M\.D\.|D\.O\.|N\.P\.|R\.N\.|P\.A\.-C\b|P\.A\.|(?:MD|DO|NP|RN|PA-C|PA|MBBS|MBChB|FRCPC|FRCSC|CCFP|FACS|FACP|PharmD|DPM|DDS|DMD|OD|PhD)\b))*
            )
            |
            # (d) Credentialed clinician names without Dr.:
            # First [Middle-Initial(s)] [particle(s)] Last + comma-separated credential
            # (MD/DO/NP/RN/PA/MBBS/FRCPC/CCFP) or space-separated unambiguous credential.
            # Limiting to 2 full name words (+ optional compact/spaced initials or particles)
            # prevents sentence-initial verbs ("Consult Priya Nair, MBBS") from being swallowed.
            (?-i:\b
                (?:
                    (?:[A-Z]\.(?:[[:blank:]]*[A-Z]\.){0,2})
                    |
                    (?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?(?:[[:blank:]]+[A-Z]\.(?:[[:blank:]]*[A-Z]\.){0,1})?
                )
                [[:blank:]]+(?:(?:van|von|de|del|della|da|di|la|le|du|des)[[:blank:]]+){0,2}
                (?:Mc|Mac|O'|D'|De|Di|Da|La|Le|Van|Von|Al-)?[A-Z][a-z]{1,20}(?:-[A-Z][a-z]{1,20})?\b
                (?:
                    ,[[:blank:]]+(?:M\.D\.|D\.O\.|N\.P\.|R\.N\.|P\.A\.-C\b|P\.A\.|(?:MD|DO|NP|RN|PA-C|PA|MBBS|MBChB|FRCPC|FRCSC|CCFP|FACS|FACP|PharmD|DPM|DDS|DMD|OD)\b)
                    |
                    [[:blank:]]+(?:M\.D\.|D\.O\.|P\.A\.-C\b|(?:MD|PA-C|MBBS|MBChB|FRCPC|FRCSC|CCFP|PharmD)\b)
                )
                (?:,?[[:blank:]]+(?:M\.D\.|D\.O\.|N\.P\.|R\.N\.|P\.A\.-C\b|P\.A\.|(?:MD|DO|NP|RN|PA-C|PA|MBBS|MBChB|FRCPC|FRCSC|CCFP|FACS|FACP|PharmD|DPM|DDS|DMD|OD|PhD)\b))*
            )
        "#;

        // 3. Locations / street addresses / Canadian postal codes -> [LOCATION]
        let location_pat = r#"(?x)
            # (a) Labeled address lines (stops at newline or semicolon)
            (?i:\b(?:(?:Home|Mailing|Street|Residential)[[:blank:]]+)?Address[[:blank:]]*:[[:blank:]]*[^\n;]+)
            |
            # (b) Labeled city fields
            (?i:\bCity[[:blank:]]*:[[:blank:]]*)
                (?-i:[A-Z][a-zA-Z'\-]+(?:[[:blank:]]+(?:of|the|on|de|la|du|[A-Z][a-zA-Z'\-]+)){0,3}(?:,[[:blank:]]*(?:[A-Z]{2}|[A-Z][a-zA-Z'\-]+(?:[[:blank:]]+[A-Z][a-zA-Z'\-]+)?))?)
            |
            # (c) Residence phrases with Title-Case place name (avoids lowercase social
            # history like 'Lives in a 2-story house' or 'Lives in an apartment')
            (?i:\b(?:Lives|Living|Resides|Residing)[[:blank:]]+in[[:blank:]]+)
                (?-i:[A-Z][a-zA-Z'\-]+(?:[[:blank:]]+(?:of|the|on|de|la|du|[A-Z][a-zA-Z'\-]+)){0,3}(?:,[[:blank:]]*(?:[A-Z]{2}|[A-Z][a-zA-Z'\-]+(?:[[:blank:]]+[A-Z][a-zA-Z'\-]+)?))?)
            |
            # (d) Compound address wrappers around static [ADDRESS] placeholder
            # (e.g. '450-1200 Burrard Street' -> '450-[ADDRESS]', 'Suite 300, [ADDRESS]',
            # '1234 Main St., Suite 200' -> '[ADDRESS]., Suite 200')
            (?i:(?:\b(?:Suite|Ste\.?|Unit|Apt\.?)[[:blank:]]+[A-Za-z0-9\-]+,?[[:blank:]]+|\#[A-Za-z0-9\-]+[[:blank:]]*[-,]?[[:blank:]]+)?)\b\d{1,5}[A-Za-z]?-\[ADDRESS\](?i:(?:\.?,?[[:blank:]]+(?:Suite|Ste\.?|Unit|Apt\.?|\#)[[:blank:]]*[A-Za-z0-9\-]+\b)?)
            |
            (?i:(?:\b(?:Suite|Ste\.?|Unit|Apt\.?)[[:blank:]]+[A-Za-z0-9\-]+,?[[:blank:]]+|\#[A-Za-z0-9\-]+[[:blank:]]*[-,]?[[:blank:]]+))\[ADDRESS\](?i:(?:\.?,?[[:blank:]]+(?:Suite|Ste\.?|Unit|Apt\.?|\#)[[:blank:]]*[A-Za-z0-9\-]+\b)?)
            |
            \[ADDRESS\](?i:\.?,?[[:blank:]]+(?:Suite|Ste\.?|Unit|Apt\.?|\#)[[:blank:]]*[A-Za-z0-9\-]+\b)
            |
            # (e) Full street addresses (with optional Suite/Unit/Apt or hyphenated unit-number
            # prefix, expanded street types including Broadway/Kingsway/Crescent/Parkway/etc.).
            # Abbreviated suffixes match an explicit trailing `.` without requiring `\b` so
            # "2150 4th Dr. Vancouver" is consumed before `[PROVIDER]` runs.
            (?-i:
                (?:(?i:\b(?:Suite|Ste\.?|Unit|Apt\.?)[[:blank:]]+[A-Za-z0-9\-]+,?[[:blank:]]+|\#[A-Za-z0-9\-]+[[:blank:]]*[-,]?[[:blank:]]+))?
                \b(?:\d{1,5}[A-Za-z]?-)?\d{1,5}[A-Za-z]?[[:blank:]]+
                (?:
                    (?:(?:[NSEW]\.?|NE|NW|SE|SW|North|South|East|West)[[:blank:]]+)?
                    (?:[A-Z][a-zA-Z'\.]*|\d+(?:st|nd|rd|th))
                    (?:[[:blank:]]+(?:[A-Z][a-zA-Z'\.]*|\d+(?:st|nd|rd|th))){0,3}
                    [[:blank:]]+
                    (?:
                        (?:St|Ave|Blvd|Dr|Ln|Rd|Ct|Pl|Cres|Pkwy|Hwy|Terr|Trl|Cir|Sq)(?:\.|\b)
                        |
                        (?:Street|Avenue|Boulevard|Drive|Lane|Road|Court|Way|Place|Crescent|Parkway|Highway|Terrace|Trail|Circle|Square|Mews|Close|Gate|Quay|Loop)\b
                    )
                    |
                    (?:(?:[NSEW]\.?|NE|NW|SE|SW|North|South|East|West)[[:blank:]]+)?
                    (?:Broadway|Kingsway)\b
                )
                (?i:(?:,?[[:blank:]]+(?:Suite|Ste\.?|Unit|Apt\.?|\#)[[:blank:]]*[A-Za-z0-9\-]+\b)?)
            )
            |
            # (f) Bare Canadian postal codes (case-insensitive, word-bounded;
            # W and Z are valid in positions 3 and 5, e.g. V6Z 1Y6)
            (?i:\b[ABCEGHJ-NPRSTVXY]\d[ABCEGHJ-NPRSTV-Z][[:blank:]\-]?\d[ABCEGHJ-NPRSTV-Z]\d\b)
        "#;

        // Order: FACILITY -> LOCATION -> PROVIDER so numbered streets with "Dr."
        // (e.g. "2150 4th Dr. Vancouver") are consumed as [LOCATION] before
        // [PROVIDER] can match "Dr. Vancouver".
        vec![
            Extension {
                regex: Regex::new(facility_pat).expect("hardcoded aggressive facility regex"),
                placeholder: "[FACILITY]",
            },
            Extension {
                regex: Regex::new(location_pat).expect("hardcoded aggressive location regex"),
                placeholder: "[LOCATION]",
            },
            Extension {
                regex: Regex::new(provider_pat).expect("hardcoded aggressive provider regex"),
                placeholder: "[PROVIDER]",
            },
        ]
    };
}

/// Build the compiled [`Extension`] set for aggressive PHI redaction beyond
/// Standard mode.
///
/// Intended for callers such as `corpus_export` when
/// `RedactionStrictness::Aggressive` is selected. Returns extensions (backed
/// by lazily compiled static regexes, cheap to clone) that redact:
///
/// 1. **Healthcare facilities / clinics / hospitals** → `[FACILITY]`
/// 2. **Locations / street addresses / Canadian postal codes** (including
///    unit/suite prefixes, bare `A1A 1A1` postal codes, and labeled
///    `Address:` / `City:` / `Lives in ...` fields) → `[LOCATION]`
/// 3. **Provider / clinician names** (`Dr. ...`, credentialed names, labeled
///    clinician fields) → `[PROVIDER]`
///
/// Pair with [`names::build_patient_name_extension_aggressive`] for full
/// aggressive de-identification of known patient names.
pub fn build_aggressive_extensions() -> Vec<Extension> {
    AGGRESSIVE_EXTENSIONS.clone()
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
    /// Patterns are applied in order (SSN → labeled PHN → labeled SIN → DOB →
    /// MRN → EMAIL → unlabeled BC PHN → unlabeled Canadian SIN → PHONE →
    /// ADDRESS → ZIP → POSTAL), so a more specific pattern wins if it matches
    /// first. Returns the input unchanged when no patterns match.
    ///
    /// Use [`PhiRedactor::redact_with`] instead when per-recording context
    /// (patient name, datetime) or aggressive extensions are available — those
    /// identifiers are not covered by the static pattern set.
    pub fn redact(text: &str) -> String {
        let mut result = text.to_string();
        for pattern in PATTERNS.iter() {
            result = pattern.replace_all(&result);
        }
        result
    }

    /// Returns `true` if `text` contains at least one PHI token matched by
    /// the static pattern set.
    ///
    /// Use [`PhiRedactor::contains_phi_with`] to also check per-recording
    /// extensions (patient name, datetime) and aggressive extensions.
    pub fn contains_phi(text: &str) -> bool {
        PATTERNS.iter().any(|p| p.is_match(text))
    }

    /// Same as [`PhiRedactor::redact`], but also applies the given `extensions`.
    ///
    /// Ordering is security-critical:
    /// 1. Structured static patterns (`SSN`, `PHN`, `SIN`, `DOB`, `MRN`,
    ///    `EMAIL`, `PHONE`, `ADDRESS`, `ZIP`, `POSTAL`) run **first** so
    ///    compound tokens such as `john.smith@acme-clinic.org` or
    ///    `DOB: April 15, 1985` are redacted whole before a patient-name
    ///    extension can rewrite a sub-token into `[PT_NAME]` and defeat
    ///    `EMAIL`/`DOB` matching.
    /// 2. Structured/non-name extensions (e.g. `[DATE]`, `[FACILITY]`,
    ///    `[PROVIDER]`, `[LOCATION]`) run next so month names or facility/
    ///    provider names that overlap with patient names (`April`, `May`,
    ///    `June`, `St. Paul's Hospital`) are not fragmented.
    /// 3. Free-text `[PT_NAME]` extensions run last to catch remaining patient
    ///    name mentions.
    pub fn redact_with(text: &str, extensions: &[Extension]) -> String {
        let mut result = Self::redact(text);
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
        extensions.iter().any(|e| e.regex.is_match(text)) || Self::contains_phi(text)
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
    /// `patient_name` with `[PT_NAME]` (Standard mode: skips bare surnames
    /// that collide with common clinical/English words in
    /// `AMBIGUOUS_COMMON_SURNAMES`).
    pub fn build_patient_name_extension(patient_name: &str) -> Option<Extension> {
        build_patient_name_extension_inner(patient_name, false)
    }

    /// Build a compiled [`Extension`] that replaces occurrences of
    /// `patient_name` with `[PT_NAME]` in Aggressive mode: in addition to
    /// everything matched by [`build_patient_name_extension`], bare surname
    /// components are redacted even when they appear in the ambiguous common
    /// surname list (e.g. `Brown`, `White`, `Green`, `Young`, `Long`).
    ///
    /// Single-character surname tokens are still skipped bare to avoid
    /// redacting single-letter English articles (`"a"`, `"I"`). Using this
    /// helper under `RedactionStrictness::Aggressive` eliminates
    /// `ambiguous_surname_residual` for known patient names.
    pub fn build_patient_name_extension_aggressive(patient_name: &str) -> Option<Extension> {
        build_patient_name_extension_inner(patient_name, true)
    }

    fn build_patient_name_extension_inner(
        patient_name: &str,
        redact_ambiguous_surnames: bool,
    ) -> Option<Extension> {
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
        // bare surname components (skipping ambiguous common words in Standard
        // mode, or including all 2+ letter surname components in Aggressive mode).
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
                let include = if redact_ambiguous_surnames {
                    comp.trim_matches(|c: char| !c.is_alphabetic()).len() >= 2
                } else {
                    !is_ambiguous_surname_token(comp)
                };
                if include {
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

    #[test]
    fn aggressive_patient_name_redacts_bare_ambiguous_surnames() {
        for (full_name, surname) in [
            ("Alice Brown", "Brown"),
            ("Robert White", "White"),
            ("Clara Green", "Green"),
            ("David Young", "Young"),
            ("Sarah Long", "Long"),
            ("Brown, Alice", "Brown"),
            ("Alice Smith-Brown", "Brown"),
            ("Alice Brown Smith", "Brown"),
        ] {
            let text = format!("{surname} reports persistent cough. {surname}'s labs reviewed.");

            // Standard mode preserves conservative behavior (leaves bare ambiguous surname).
            let std_ext = names::build_patient_name_extension(full_name).unwrap();
            let std_out = PhiRedactor::redact_with(&text, &[std_ext]);
            assert!(
                names::contains_ambiguous_bare_surname(full_name, &std_out),
                "Standard mode should remain conservative for {full_name}: {std_out}"
            );

            // Aggressive mode redacts bare ambiguous surnames, clearing residual check.
            let agg_ext = names::build_patient_name_extension_aggressive(full_name).unwrap();
            let agg_out = PhiRedactor::redact_with(&text, std::slice::from_ref(&agg_ext));
            assert_eq!(
                agg_out, "[PT_NAME] reports persistent cough. [PT_NAME] labs reviewed.",
                "Aggressive mode failed for {full_name}: {agg_out}"
            );
            assert!(
                !names::contains_ambiguous_bare_surname(full_name, &agg_out),
                "Aggressive mode left ambiguous residual for {full_name}: {agg_out}"
            );
            assert!(!PhiRedactor::contains_phi_with(&agg_out, &[agg_ext]));
        }
    }

    #[test]
    fn aggressive_patient_name_skips_single_letter_surname_bare() {
        let ext = names::build_patient_name_extension_aggressive("Alice A").unwrap();
        let out = PhiRedactor::redact_with(
            "Alice presents with a cough and a mild fever.",
            std::slice::from_ref(&ext),
        );
        assert_eq!(out, "[PT_NAME] presents with a cough and a mild fever.");
        assert!(!PhiRedactor::contains_phi_with(&out, &[ext]));
    }
}

#[cfg(test)]
mod canadian_id_tests {
    use super::*;

    #[test]
    fn bc_phn_mod11_validation_vectors() {
        // Official valid test vectors (including check digit 0: 9123456780)
        assert!(is_valid_bc_phn("9698658215"));
        assert!(is_valid_bc_phn("9698 658 215"));
        assert!(is_valid_bc_phn("9698-658-215"));
        assert!(is_valid_bc_phn("9735353315"));
        assert!(is_valid_bc_phn("9123456780"));
        assert!(is_valid_bc_phn("9123 456 780"));

        // Invalid check digits
        assert!(!is_valid_bc_phn("9698658216"));
        assert!(!is_valid_bc_phn("9698658210"));
        assert!(!is_valid_bc_phn("9123456789"));

        // sum % 11 == 1 yields expected == 10, which is invalid for every check digit 0..=9
        for d in 0..=9 {
            let candidate = format!("972345678{d}");
            assert!(
                !is_valid_bc_phn(&candidate),
                "sum % 11 == 1 case {candidate} must be invalid"
            );
        }

        // Must start with 9 and have exactly 10 digits
        assert!(!is_valid_bc_phn("8698658215"));
        assert!(!is_valid_bc_phn("969865821"));
        assert!(!is_valid_bc_phn("96986582150"));
        assert!(!is_valid_bc_phn("969865821a"));
    }

    #[test]
    fn redacts_bc_phn_formats_and_labels() {
        // Unlabeled valid BC PHNs (compact and 4-3-3 grouped)
        assert_eq!(
            PhiRedactor::redact("Patient ID 9698658215 verified."),
            "Patient ID [PHN] verified."
        );
        assert_eq!(
            PhiRedactor::redact("Card 9698 658 215 on file."),
            "Card [PHN] on file."
        );
        assert_eq!(
            PhiRedactor::redact("Card 9698-658-215 on file."),
            "Card [PHN] on file."
        );
        assert_eq!(
            PhiRedactor::redact("Check-zero ID 9123456780."),
            "Check-zero ID [PHN]."
        );

        // Explicitly labeled BC PHNs (including mistyped check digit)
        for sample in [
            "PHN: 9698658215",
            "PHN 9698 658 215",
            "BC PHN: 9698-658-215",
            "BC PHN 9698658215",
            "Personal Health Number: 9698 658 215",
            "Personal Health No. 9698-658-215",
            "CareCard: 9698 658 215",
            "PHN: 9123456789",
            "PHN: 9123 456 789",
        ] {
            let out = PhiRedactor::redact(sample);
            assert_eq!(out, "[PHN]", "failed for labeled sample `{sample}`");
            assert!(!PhiRedactor::contains_phi(&out));
        }

        // Unlabeled invalid MOD-11 4-3-3 numbers are NOT redacted
        assert_eq!(
            PhiRedactor::redact("Batch 9123 456 789 logged."),
            "Batch 9123 456 789 logged."
        );
        assert_eq!(
            PhiRedactor::redact("Batch 9123-456-789 logged."),
            "Batch 9123-456-789 logged."
        );
        assert!(!PhiRedactor::contains_phi("Batch 9123 456 789 logged."));
    }

    #[test]
    fn bc_phn_does_not_break_phones_mrn_or_email() {
        // 3-3-4 North American phone numbers starting with 9 remain [PHONE]
        for phone in [
            "(905) 555-1234",
            "905-555-1234",
            "905 555 1234",
            "905.555.1234",
            "+1-905-555-1234",
            "1-905-555-1234",
        ] {
            let out = PhiRedactor::redact(&format!("Call {phone}"));
            assert!(
                out.contains("[PHONE]") && !out.contains("[PHN]") && !out.contains("555"),
                "phone broken for `{phone}` -> `{out}`"
            );
        }

        // Labeled MRN and email containing a valid PHN digit sequence stay whole
        assert_eq!(PhiRedactor::redact("MRN: 9698658215"), "[MRN]");
        assert_eq!(
            PhiRedactor::redact("Contact 9698658215@clinic.ca"),
            "Contact [EMAIL]"
        );
    }

    #[test]
    fn canadian_sin_luhn_and_prefix_validation_vectors() {
        // Valid SINs across prefixes 1, 7 (BC), 9 (temp resident)
        assert!(is_valid_canadian_sin("130-692-544"));
        assert!(is_valid_canadian_sin("130 692 544"));
        assert!(is_valid_canadian_sin("130692544"));
        assert!(is_valid_canadian_sin("721-543-890"));
        assert!(is_valid_canadian_sin("912-345-675"));

        // Invalid Luhn check digits
        assert!(!is_valid_canadian_sin("130-692-545"));
        assert!(!is_valid_canadian_sin("721-543-891"));
        assert!(!is_valid_canadian_sin("912-345-674"));

        // Invalid first-digit prefixes 0 and 8 (even when Luhn sum % 10 == 0)
        assert!(!is_valid_canadian_sin("046-454-286"));
        assert!(!is_valid_canadian_sin("812-345-676"));

        // Wrong length or invalid characters
        assert!(!is_valid_canadian_sin("130-692-54"));
        assert!(!is_valid_canadian_sin("130-692-5440"));
        assert!(!is_valid_canadian_sin("130-692-54a"));
    }

    #[test]
    fn redacts_canadian_sin_and_avoids_false_positives() {
        // Formatted unlabeled valid SINs
        assert_eq!(
            PhiRedactor::redact("Identifier 130-692-544 recorded."),
            "Identifier [SIN] recorded."
        );
        assert_eq!(
            PhiRedactor::redact("Identifier 130 692 544 recorded."),
            "Identifier [SIN] recorded."
        );
        assert_eq!(
            PhiRedactor::redact("BC SIN 721-543-890 and temp 912 345 675."),
            "BC [SIN] and temp [SIN]."
        );

        // Explicitly labeled SINs (compact and formatted)
        for sample in [
            "SIN: 130692544",
            "SIN: 130-692-544",
            "SIN 721 543 890",
            "SIN # 912-345-675",
            "Social Insurance Number: 130-692-544",
            "Social Insurance No. 721 543 890",
            "S.I.N.: 912-345-675",
        ] {
            let out = PhiRedactor::redact(sample);
            assert_eq!(out, "[SIN]", "failed for labeled SIN `{sample}`");
            assert!(!PhiRedactor::contains_phi(&out));
        }

        // Invalid Luhn, invalid prefix (0 / 8), bare 9 digits, US SSN format, and clinical prose
        for safe in [
            "Code 130-692-545 invalid Luhn.",
            "Code 130 692 545 invalid Luhn.",
            "Test 046-454-286 starts with zero.",
            "BN 812-345-676 starts with eight.",
            "Bare reference 130692544 without label.",
            "Acute sinus infection 130692544.",
        ] {
            assert_eq!(
                PhiRedactor::redact(safe),
                safe,
                "false positive on `{safe}`"
            );
            assert!(!PhiRedactor::contains_phi(safe));
        }

        // US SSN and phone numbers stay classified as [SSN] and [PHONE]
        assert_eq!(PhiRedactor::redact("SSN: 123-45-6789"), "[SSN]");
        assert_eq!(PhiRedactor::redact("Call 1-721-543-8901"), "Call [PHONE]");
    }
}

#[cfg(test)]
mod aggressive_tests {
    use super::*;

    #[test]
    fn redacts_provider_names_credentials_and_labels() {
        let exts = build_aggressive_extensions();

        let cases = [
            (
                "Seen by Dr. Sarah Chen for follow-up.",
                "Seen by [PROVIDER] for follow-up.",
            ),
            ("Follow up with Dr. Smith.", "Follow up with [PROVIDER]."),
            ("Seen by Dr Jane Doe.", "Seen by [PROVIDER]."),
            ("Referred by Dr Jane Doe.", "[PROVIDER]."),
            (
                "Reviewed by Dr. Robert O'Connor, MD, FRCPC.",
                "Reviewed by [PROVIDER].",
            ),
            ("Consult Dr. Raymond Ng.", "Consult [PROVIDER]."),
            (
                "Dr. Smith's note was reviewed.",
                "[PROVIDER] note was reviewed.",
            ),
            (
                "Dr. Sarah Chen, M.D. saw the patient.",
                "[PROVIDER] saw the patient.",
            ),
            (
                "Evaluated by Sarah Chen M.D. today.",
                "Evaluated by [PROVIDER] today.",
            ),
            (
                "Evaluated by John Doe D.O. today.",
                "Evaluated by [PROVIDER] today.",
            ),
            (
                "Evaluated by Jane Doe, N.P. today.",
                "Evaluated by [PROVIDER] today.",
            ),
            ("Dr. J.R. Smith reviewed labs.", "[PROVIDER] reviewed labs."),
            (
                "Dr. J. R. Smith reviewed labs.",
                "[PROVIDER] reviewed labs.",
            ),
            ("J.R. Smith, MD reviewed labs.", "[PROVIDER] reviewed labs."),
            (
                "John A.B. Smith, DO reviewed labs.",
                "[PROVIDER] reviewed labs.",
            ),
            ("Signed: Sarah Chen, MD", "Signed: [PROVIDER]"),
            ("Evaluator: John Doe, DO", "Evaluator: [PROVIDER]"),
            ("Reviewed by Jane Roe, NP.", "Reviewed by [PROVIDER]."),
            ("Triage by Mary Johnson, RN.", "Triage by [PROVIDER]."),
            ("Exam by Mark Vance, PA.", "Exam by [PROVIDER]."),
            ("Exam by Mark Vance, PA-C.", "Exam by [PROVIDER]."),
            ("Consult Priya Nair, MBBS.", "Consult [PROVIDER]."),
            ("Specialist Emily Park, FRCPC.", "Specialist [PROVIDER]."),
            ("PCP Lisa Wong, CCFP.", "PCP [PROVIDER]."),
            ("Attending: Dr. Sarah Chen", "[PROVIDER]"),
            ("Attending: Sarah Chen, MD", "[PROVIDER]"),
            ("Referring Physician: Dr. James Park", "[PROVIDER]"),
            ("Family Physician: Dr. Lisa Wong, CCFP", "[PROVIDER]"),
            ("Provider: Jane Doe, NP", "[PROVIDER]"),
            ("Clinician: Mark Vance, PA", "[PROVIDER]"),
            ("Dictated by: Dr. Michael Lee", "[PROVIDER]"),
            ("Signed by: Dr. Sarah Chen, MD, FRCPC", "[PROVIDER]"),
        ];

        for (input, expected) in cases {
            let out = PhiRedactor::redact_with(input, &exts);
            assert_eq!(out, expected, "input: `{input}`");
            assert!(
                !PhiRedactor::contains_phi_with(&out, &exts),
                "not idempotent for `{input}` -> `{out}`"
            );
        }
    }

    #[test]
    fn redacts_healthcare_facilities() {
        let exts = build_aggressive_extensions();

        let cases = [
            (
                "Admitted to Vancouver General Hospital overnight.",
                "Admitted to [FACILITY] overnight.",
            ),
            (
                "Seen at St. Paul's Hospital emergency.",
                "Seen at [FACILITY] emergency.",
            ),
            (
                "Follow up at Oakridge Medical Clinic next week.",
                "Follow up at [FACILITY] next week.",
            ),
            (
                "Transferred via Fraser Health to Burnaby Medical Centre.",
                "Transferred via [FACILITY] to [FACILITY].",
            ),
            (
                "Referred by Vancouver Coastal Health.",
                "Referred by [FACILITY].",
            ),
            (
                "Patient visited City Centre Urgent Care yesterday.",
                "Patient visited [FACILITY] yesterday.",
            ),
            (
                "City Centre Urgent Care called with results.",
                "[FACILITY] called with results.",
            ),
            (
                "Prescription sent to Shoppers Drug Mart Pharmacy.",
                "Prescription sent to [FACILITY].",
            ),
            (
                "Referred to BC Children's Hospital.",
                "Referred to [FACILITY].",
            ),
            ("Hospital: Lions Gate Hospital", "[FACILITY]"),
            ("Clinic: Pacific Family Practice", "[FACILITY]"),
        ];

        for (input, expected) in cases {
            let out = PhiRedactor::redact_with(input, &exts);
            assert_eq!(out, expected, "input: `{input}`");
            assert!(
                !PhiRedactor::contains_phi_with(&out, &exts),
                "not idempotent for `{input}` -> `{out}`"
            );
        }
    }

    #[test]
    fn redacts_locations_addresses_and_bare_canadian_postal_codes() {
        let exts = build_aggressive_extensions();

        // Street addresses (standard + unit-prefixed + suite/Broadway)
        let out_simple = PhiRedactor::redact_with("Located at 1234 Main St.", &exts);
        assert!(
            !out_simple.contains("1234 Main St"),
            "street leaked: {out_simple}"
        );
        assert!(!PhiRedactor::contains_phi_with(&out_simple, &exts));

        let cases = [
            (
                "Office at 450-1200 Burrard Street.",
                "Office at [LOCATION].",
            ),
            ("Suite 300, 750 West Broadway.", "[LOCATION]."),
            ("Suite 300, 1200 Burrard Street.", "[LOCATION]."),
            ("1234 Main St, Suite 200.", "[LOCATION]."),
            ("1234 Main St., Suite 200.", "[LOCATION]."),
            ("450-1200 Burrard St., Unit 4B.", "[LOCATION]."),
            (
                "Located at 2150 4th Dr. Vancouver.",
                "Located at [LOCATION] Vancouver.",
            ),
            ("Unit 4B, 2150 W 4th Ave.", "[LOCATION]"),
            ("Code V6Z 1Y6 on file.", "Code [LOCATION] on file."),
            (
                "Code v5z-1m9 and M5V 3L9 and K1A0B1.",
                "Code [LOCATION] and [LOCATION] and [LOCATION].",
            ),
            ("Postal V6Z 1Y6 on file.", "[POSTAL] on file."),
            ("Address: 1234 Main St, Vancouver, BC V6Z 1Y6", "[LOCATION]"),
            ("City: Vancouver", "[LOCATION]"),
            ("City: North Vancouver, BC", "[LOCATION]"),
            ("Lives in Burnaby with spouse.", "[LOCATION] with spouse."),
            (
                "Resides in North Vancouver, BC with family.",
                "[LOCATION] with family.",
            ),
        ];

        for (input, expected) in cases {
            let out = PhiRedactor::redact_with(input, &exts);
            assert_eq!(out, expected, "input: `{input}`");
            assert!(
                !PhiRedactor::contains_phi_with(&out, &exts),
                "not idempotent for `{input}` -> `{out}`"
            );
        }

        // Invalid Canadian postal code first letters (D, F, I, O, Q, U, W, Z) must NOT match
        let invalid_postal = "Lot codes D1A 1A1 and F2B 3C4 noted.";
        assert_eq!(
            PhiRedactor::redact_with(invalid_postal, &exts),
            invalid_postal
        );
    }

    #[test]
    fn aggressive_mode_preserves_rich_clinical_soap_note() {
        let mut exts = build_aggressive_extensions();
        exts.push(datetime::build_datetime_extension());

        let clinical_note = "\
Subjective:
History of Present Illness: 54-year-old male presents with 3-day history of productive cough and fever to 38.7 C.
Denies chest pain, dyspnea, or hemoptysis. Lives in a 2-story house with his wife.
Provider: How are you feeling today?
Clinician: Take 500 mg PO BID and return if fever persists.
Past Medical History: Hypertension, Type 2 Diabetes Mellitus, GERD.
Medications:
- Metformin 500 mg PO BID
- Lisinopril 10 mg PO daily
- Atorvastatin 20 mg PO QHS
- Amoxicillin-Clavulanate 875/125 mg PO BID x 7 days
Allergies: Penicillin (rash), Sulfa drugs.

Objective:
Vitals: BP 128/78 mmHg, HR 84 bpm, RR 16, Temp 37.8 C, SpO2 97% on RA.
General: Alert, oriented x3, no acute distress.
Lungs: Bibasilar crackles right lower lobe, no wheezing.
Labs: WBC 12.4 x 10^9/L, Hgb 142 g/L, Platelets 245000, Cr 88 umol/L, eGFR > 60, HbA1c 6.8%.
Imaging: Chest X-ray PA and lateral shows right lower lobe infiltrate.

Assessment:
1. Community-acquired pneumonia (ICD-9: 486)
2. Essential hypertension, controlled (ICD-9: 401.9)
3. Type 2 diabetes mellitus (ICD-9: 250.00)
Mental Health: Stable, PHQ-9 score 2.
Hospital Course: Uncomplicated.

Plan:
- Start Azithromycin 500 mg PO day 1, then 250 mg PO daily x 4 days.
- Follow up in clinic in 1 week, or go to urgent care / hospital if worsening dyspnea.
- Send prescription to pharmacy.";

        let out = PhiRedactor::redact_with(clinical_note, &exts);
        assert_eq!(out, clinical_note, "clinical content was falsely redacted");
        assert!(!PhiRedactor::contains_phi_with(&out, &exts));
    }

    #[test]
    fn aggressive_end_to_end_canadian_note_is_clean_and_idempotent() {
        let mut exts = build_aggressive_extensions();
        exts.push(datetime::build_datetime_extension());
        exts.push(names::build_patient_name_extension_aggressive("Jane Brown").unwrap());

        let note = "\
Patient: Jane Brown (DOB: 1985-04-15, PHN: 9698 658 215, SIN: 721-543-890)
Address: Suite 300, 750 West Broadway, Vancouver, BC V5Z 1M9
Referring Physician: Dr. Robert O'Connor, CCFP
Seen at Vancouver General Hospital on 2026-05-11.
Brown reports improved dyspnea on Metformin 500 mg PO BID.
Lives in Burnaby. Pick up refills at Shoppers Drug Mart Pharmacy.
Signed by: Dr. Sarah Chen, MD, FRCPC";

        let out = PhiRedactor::redact_with(note, &exts);
        for leaked in [
            "Jane",
            "Brown",
            "1985-04-15",
            "9698",
            "721-543-890",
            "750 West Broadway",
            "V5Z 1M9",
            "O'Connor",
            "Vancouver General Hospital",
            "2026-05-11",
            "Burnaby",
            "Shoppers Drug Mart",
            "Sarah Chen",
        ] {
            assert!(!out.contains(leaked), "leaked `{leaked}` in:\n{out}");
        }
        // Clinical content survives intact
        assert!(out.contains("Metformin 500 mg PO BID"), "got:\n{out}");
        assert!(
            !names::contains_ambiguous_bare_surname("Jane Brown", &out),
            "ambiguous surname residual remained:\n{out}"
        );
        assert!(
            !PhiRedactor::contains_phi_with(&out, &exts),
            "residual PHI flagged after aggressive redaction:\n{out}"
        );
    }
}
