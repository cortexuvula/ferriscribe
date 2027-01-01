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
            // was misheard in dictation. Accepts flexible `:`/`#`/whitespace order
            // (e.g. `PHN: #9123 456 789`, `PHN #: 9123 456 789`).
            (
                r"(?i)\b(?:BC[ \t]+PHN|PHN|Personal[ \t]+Health[ \t]+(?:Number|No\.?)|CareCard(?:[ \t]+(?:Number|No\.?))?)[:# \t]+(?:9\d{3}(?:[- ]?\d{3}){2}|9\d{2}[- ]\d{3}[- ]\d{4})\b",
                "[PHN]",
                None,
            ),
            // Labeled Canadian Social Insurance Number (SIN): 9-digit identifier
            // (compact or 3-3-3 grouped) with explicit SIN label. Accepts flexible
            // `:`/`#`/whitespace order (e.g. `SIN: #130-692-545`).
            (
                r"(?i)\b(?:Social[ \t]+Insurance[ \t]+(?:Number|No\.?)|S\.I\.N\.?|SIN)[:# \t]+\d{3}(?:[- ]?\d{3}){2}\b",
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
            // Street addresses: "123 Main Street", "456 Oak Ave", "123 Oak-Ridge Dr.", etc.
            (
                r"\b\d{1,5}[ \t]+\p{L}+(?:[-'\u{2019}]\p{L}+)*(?:[ \t]+\p{L}+(?:[-'\u{2019}]\p{L}+)*){0,3}[ \t]+(?:(?:St|Ave|Blvd|Dr|Ln|Rd|Ct|Pl)(?:\.|\b)|(?:Street|Avenue|Boulevard|Drive|Lane|Road|Court|Way|Place)\b)",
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
        // Uses Unicode \p{Lu}/\p{Ll}/\p{L}, straight and curly apostrophes,
        // Title-Case and explicit ALL-CAPS forms, plus French prefix-headed
        // institutions (Hôpital / Clinique / Centre hospitalier / Pharmacie).
        // Generic modifiers/verbs ("Seek Urgent Care", "Pain Clinic", "Local
        // Pharmacy", "Recent Hospital", "Hospital: Denies...") are filtered in
        // `refine_facility_match` so clinical prose is preserved.
        let facility_pat = r#"(?x)
            # (a) Explicitly labeled facility lines with proper-name or ALL-CAPS value
            (?i:\b(?:Facility|Hospital|Clinic|Pharmacy|H[ôo]pital|Clinique|Pharmacie)[[:blank:]]*:[[:blank:]]*)
                (?-i:(?:St\.?|Ste\.?|Mt\.?|ST\.?|STE\.?|MT\.?|\p{Lu}\p{Lu}+|\p{Lu}[\p{L}'\u{2019}\-]+)
                (?:[[:blank:]]+(?:of|and|the|on|de|du|des|la|le|et|&|OF|AND|THE|ON|DE|DU|DES|LA|LE|ET|St\.?|Ste\.?|Mt\.?|ST\.?|STE\.?|MT\.?|\p{Lu}\p{Lu}+|\p{Lu}[\p{L}'\u{2019}\-]+)){0,5})
            |
            # (b) Canadian provincial/regional health authorities (Title-Case or ALL-CAPS)
            (?-i:\b(?:
                (?:Fraser|Vancouver[[:blank:]]+Coastal|Island|Interior|Northern|First[[:blank:]]+Nations|Saskatchewan|Nova[[:blank:]]+Scotia|Horizon|Vitalit[eé]|Eastern|Central|Western|Labrador-Grenfell|Alberta)
                [[:blank:]]+Health(?:[[:blank:]]+(?:Authority|Network|Services(?:[[:blank:]]+Authority)?|System))?
                |
                (?:FRASER|VANCOUVER[[:blank:]]+COASTAL|ISLAND|INTERIOR|NORTHERN|FIRST[[:blank:]]+NATIONS|SASKATCHEWAN|NOVA[[:blank:]]+SCOTIA|HORIZON|VITALIT[EÉ]|EASTERN|CENTRAL|WESTERN|LABRADOR-GRENFELL|ALBERTA)
                [[:blank:]]+HEALTH(?:[[:blank:]]+(?:AUTHORITY|NETWORK|SERVICES(?:[[:blank:]]+AUTHORITY)?|SYSTEM))?
            )\b)
            |
            # (c1) French prefix-headed facilities (Title-Case or ALL-CAPS)
            (?-i:\b(?:
                (?:H[ôo]pital|Clinique(?:[[:blank:]]+(?:[Mm][ée]dicale|[Ff]amiliale|[Ss]ant[ée]))?|Centre[[:blank:]]+(?:[Hh]ospitalier|[Mm][ée]dical|de[[:blank:]]+[Ss]ant[ée])|Pharmacie)
                [[:blank:]]+(?:(?:de|du|des|de[[:blank:]]+la)[[:blank:]]+|(?:d|l)['\u{2019}])?(?:St\.?|Ste\.?|\p{Lu}[\p{L}'\u{2019}\-]+)
                (?:[[:blank:]]+(?:de|du|des|la|le|et|&|(?:d|l)['\u{2019}]\p{Lu}[\p{L}'\u{2019}\-]+|St\.?|Ste\.?|\p{Lu}[\p{L}'\u{2019}\-]+)){0,4}
                |
                (?:H[ÔO]PITAL|CLINIQUE(?:[[:blank:]]+(?:M[ÉE]DICALE|FAMILIALE|SANT[ÉE]))?|CENTRE[[:blank:]]+(?:HOSPITALIER|M[ÉE]DICAL|DE[[:blank:]]+SANT[ÉE])|PHARMACIE)
                [[:blank:]]+(?:(?:DE|DU|DES|DE[[:blank:]]+LA)[[:blank:]]+|(?:D|L)['\u{2019}])?(?:ST\.?|STE\.?|\p{Lu}[\p{Lu}'\u{2019}\-]+)
                (?:[[:blank:]]+(?:DE|DU|DES|LA|LE|ET|&|(?:D|L)['\u{2019}]\p{Lu}[\p{Lu}'\u{2019}\-]+|ST\.?|STE\.?|\p{Lu}[\p{Lu}'\u{2019}\-]+)){0,4}
            )\b)
            |
            # (c2) Named facilities ending in an explicit healthcare institution suffix (Title-Case)
            (?-i:\b
                (?:St\.?|Ste\.?|Mt\.?|Dr\.?|\p{Lu}\p{Lu}+|\p{Lu}[\p{L}'\u{2019}\-]+)
                (?:[[:blank:]]+(?:of|and|the|de|du|des|la|le|&|St\.?|Ste\.?|Mt\.?|\p{Lu}\p{Lu}+|\p{Lu}[\p{L}'\u{2019}\-]+)){0,4}
                [[:blank:]]+
                (?:
                    (?:General|Memorial|Regional|Community|University|Children['\u{2019}]?s|Women['\u{2019}]?s|Teaching|Psychiatric|Rehabilitation)[[:blank:]]+Hospital
                    | Hospital
                    | (?:Medical|Health|Family|Walk-[Ii]n|Urgent[[:blank:]]+Care|Specialty|Outpatient|Dental|Eye|Skin|Heart|Pain|Cancer|Maternity|Pediatric|Women['\u{2019}]?s|Men['\u{2019}]?s)[[:blank:]]+Clinic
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
            |
            # (c3) Named facilities ending in an explicit healthcare institution suffix (ALL-CAPS)
            (?-i:\b
                (?:ST\.?|STE\.?|MT\.?|DR\.?|\p{Lu}[\p{Lu}'\u{2019}\-]+)
                (?:[[:blank:]]+(?:OF|AND|THE|DE|DU|DES|LA|LE|&|ST\.?|STE\.?|MT\.?|\p{Lu}[\p{Lu}'\u{2019}\-]+)){0,4}
                [[:blank:]]+
                (?:
                    (?:GENERAL|MEMORIAL|REGIONAL|COMMUNITY|UNIVERSITY|CHILDREN['\u{2019}]?S|WOMEN['\u{2019}]?S|TEACHING|PSYCHIATRIC|REHABILITATION)[[:blank:]]+HOSPITAL
                    | HOSPITAL
                    | (?:MEDICAL|HEALTH|FAMILY|WALK-IN|URGENT[[:blank:]]+CARE|SPECIALTY|OUTPATIENT|DENTAL|EYE|SKIN|HEART|PAIN|CANCER|MATERNITY|PEDIATRIC|WOMEN['\u{2019}]?S|MEN['\u{2019}]?S)[[:blank:]]+CLINIC
                    | CLINIC
                    | (?:MEDICAL|HEALTH(?:[[:blank:]]+CARE|[[:blank:]]+SCIENCES)?|URGENT(?:[[:blank:]]+AND[[:blank:]]+PRIMARY)?[[:blank:]]+CARE|CANCER|SURGICAL|DIAGNOSTIC|REHABILITATION|WELLNESS|CARE|TREATMENT)[[:blank:]]+CENT(?:RE|ER)
                    | URGENT(?:[[:blank:]]+AND[[:blank:]]+PRIMARY)?[[:blank:]]+CARE(?:[[:blank:]]+(?:CLINIC|CENT(?:RE|ER)))?
                    | (?:DRUG[[:blank:]]+MART[[:blank:]]+)?PHARMACY
                    | (?:MEDICAL|FAMILY)[[:blank:]]+(?:PRACTICE|ASSOCIATES|GROUP)
                    | HEALTH[[:blank:]]+(?:AUTHORITY|SERVICES(?:[[:blank:]]+AUTHORITY)?|SYSTEM|NETWORK)
                    | (?:NURSING|CARE)[[:blank:]]+HOME
                    | INFIRMARY
                    | HOSPICE
                )
            \b)
        "#;

        // 2. Provider / clinician names -> [PROVIDER]
        //
        // Uses Unicode Title-Case name tokens (\p{Lu}/\p{Ll}) plus explicit
        // ALL-CAPS forms under `DR.` and explicit clinician labels (`ATTENDING:`,
        // `PROVIDER:`, etc.). Supports straight/curly apostrophes, leading and
        // post-hyphen particles (`van der Berg`, `de Vries`, `St. Claire`,
        // `Smith-O'Connor`), and internal-cap prefixes (`FitzGerald`, `DuBois`).
        // Split into 4 ordered Extensions (a -> b -> c -> d) so each compiled
        // Unicode NFA stays compact and fast while preserving label-first precedence.
        let tc_seg = r"(?:(?:St\.?[[:blank:]]+|Mc|Mac|Fitz|O['\u{2019}]|D['\u{2019}]|De|Di|Da|Du|La|Le|Lo|Van|Von|Al-)?\p{Lu}\p{Ll}+(?:[A-Z][a-z]+)?)";
        let tc_particles = r"(?:(?:van|von|de|del|della|den|der|da|di|la|le|du|des)[[:blank:]]+){0,2}";
        let tc_word = format!(r"(?:{tc_seg}(?:-{tc_particles}{tc_seg})*)");
        let tc_initials = r"(?:(?:\p{Lu}\.[[:blank:]]*){1,3})";
        let uc_seg = r"(?:(?:ST\.?[[:blank:]]+|O['\u{2019}]|D['\u{2019}]|AL-)?\p{Lu}\p{Lu}+)";
        let uc_particles = r"(?:(?:VAN|VON|DE|DEL|DELLA|DEN|DER|DA|DI|LA|LE|DU|DES)[[:blank:]]+){0,2}";
        let uc_word = format!(r"(?:{uc_seg}(?:-{uc_particles}{uc_seg})*)");
        let uc_initials = r"(?:(?:\p{Lu}\.[[:blank:]]*){1,3})";

        let full_creds = r"(?:M\.D\.|D\.O\.|N\.P\.|R\.N\.|P\.A\.-C\b|P\.A\.|(?:MD|DO|NP|RN|PA-C|PA|MBBS|MBChB|FRCPC|FRCSC|CCFP|FACS|FACP|PharmD|DPM|DDS|DMD|OD|PhD)\b)";
        let uc_creds = r"(?:M\.D\.|D\.O\.|N\.P\.|R\.N\.|P\.A\.-C\b|P\.A\.|(?:MD|DO|NP|RN|PA-C|PA|MBBS|MBCHB|FRCPC|FRCSC|CCFP|FACS|FACP|PHARMD|DPM|DDS|DMD|OD|PHD)\b)";
        // Unlabeled branch (d) omits `OD` (collides with ocular right eye &
        // Canadian once-daily dosing) and validates `PA` / `MD` in
        // `refine_provider_match` against imaging projections & US states.
        let unlabeled_comma_creds = r"(?:M\.D\.|D\.O\.|N\.P\.|R\.N\.|P\.A\.-C\b|P\.A\.|(?:MD|DO|NP|RN|PA-C|PA|MBBS|MBChB|FRCPC|FRCSC|CCFP|FACS|FACP|PharmD|DPM|DDS|DMD)\b)";
        let unlabeled_space_creds = r"(?:M\.D\.|D\.O\.|P\.A\.-C\b|(?:MD|PA-C|MBBS|MBChB|FRCPC|FRCSC|CCFP|PharmD)\b)";

        // (a) Labeled clinician lines that exclusively introduce a clinician name
        let provider_labeled_pat = format!(
            r#"(?x)
            (?i:\b(?:Attending(?:[[:blank:]]+(?:Physician|Doctor|MD))?|Referring[[:blank:]]+(?:Physician|Doctor|Provider|MD)|Referred[[:blank:]]+by|Family[[:blank:]]+(?:Physician|Doctor)|Primary[[:blank:]]+Care[[:blank:]]+(?:Physician|Provider)|Consulting[[:blank:]]+Physician|Dictated[[:blank:]]+by|(?:Electronically[[:blank:]]+|Co-?)?Signed[[:blank:]]+by)[[:blank:]]*:?[[:blank:]]*)
                (?-i:(?:
                    (?:Dr\.?[[:blank:]]+)?
                    {tc_initials}?
                    {tc_particles}{tc_word}
                    (?:(?:,[[:blank:]]+|[[:blank:]]+{tc_initials}?{tc_particles}){tc_word}){{0,3}}\b
                    (?:,?[[:blank:]]+{full_creds})*
                    |
                    (?:DR\.?[[:blank:]]+)?
                    {uc_initials}?
                    {uc_particles}{uc_word}
                    (?:(?:,[[:blank:]]+|[[:blank:]]+{uc_initials}?{uc_particles}){uc_word}){{0,2}}\b
                    (?:,?[[:blank:]]+{uc_creds})*
                ))
        "#
        );

        // (b) Provider:/Clinician: labels — require Dr./DR., a clinical credential,
        // or an end-of-line boundary (no trailing lowercase clinical prose) so
        // diarized lines ("Clinician: Start Metformin 500 mg PO BID.") are never corrupted.
        let provider_role_pat = format!(
            r#"(?x)
            (?i:\b(?:(?:Healthcare|Care)[[:blank:]]+)?(?:Provider|Clinician)[[:blank:]]*:[[:blank:]]*)
                (?-i:(?:
                    # (b1) Dr./DR. titled name (anywhere on line)
                    Dr\.?[[:blank:]]+
                        {tc_initials}?
                        {tc_particles}{tc_word}
                        (?:[[:blank:]]+{tc_initials}?{tc_particles}{tc_word}){{0,3}}\b
                        (?:,?[[:blank:]]+{full_creds})*
                    |
                    DR\.[[:blank:]]+
                        {uc_initials}?
                        {uc_particles}{uc_word}
                        (?:[[:blank:]]+{uc_initials}?{uc_particles}{uc_word}){{0,2}}\b
                        (?:,?[[:blank:]]+{uc_creds})*
                    |
                    # (b2) Name with required clinical credential (anywhere on line)
                    (?:
                        {tc_initials}?{tc_particles}{tc_word}
                        (?:(?:,[[:blank:]]+|[[:blank:]]+{tc_initials}?{tc_particles}){tc_word}){{0,3}}\b
                        (?:,?[[:blank:]]+{full_creds})+
                        |
                        {uc_initials}?{uc_particles}{uc_word}
                        (?:(?:,[[:blank:]]+|[[:blank:]]+{uc_initials}?{uc_particles}){uc_word}){{0,2}}\b
                        (?:,?[[:blank:]]+{uc_creds})+
                    )
                    |
                    # (b3) Uncredentialed 2+ token name ONLY at end of line (no trailing prose)
                    (?:
                        (?:{tc_initials}{tc_particles}{tc_word}
                            | {tc_particles}{tc_word}(?:(?:,[[:blank:]]+|[[:blank:]]+{tc_initials}?{tc_particles}){tc_word}){{1,3}})
                        |
                        (?:{uc_initials}{uc_particles}{uc_word}
                            | {uc_particles}{uc_word}(?:(?:,[[:blank:]]+|[[:blank:]]+{uc_initials}?{uc_particles}){uc_word}){{1,2}})
                    )\b(?m:[[:blank:]]*$)
                ))
        "#
        );

        // (c) Dr. / Dr (Title-Case) and DR. (ALL-CAPS, dot required) clinician names
        let provider_dr_pat = format!(
            r#"(?x)
            (?-i:\b(?:
                Dr\.?[[:blank:]]+
                {tc_initials}?
                {tc_particles}{tc_word}
                (?:[[:blank:]]+{tc_initials}?{tc_particles}{tc_word}){{0,3}}
                (?:['\u{{2019}}]s)?\b
                (?:,?[[:blank:]]+{full_creds})*
                |
                DR\.[[:blank:]]+
                {uc_initials}?
                {uc_particles}{uc_word}
                (?:[[:blank:]]+{uc_initials}?{uc_particles}{uc_word}){{0,2}}
                (?:['\u{{2019}}]S)?\b
                (?:,?[[:blank:]]+{uc_creds})*
            ))
        "#
        );

        // (d) Credentialed clinician names without Dr.
        let provider_cred_pat = format!(
            r#"(?x)
            (?-i:\b
                (?:
                    (?:\p{{Lu}}\.(?:[[:blank:]]*\p{{Lu}}\.){{0,2}})
                    |
                    {tc_particles}{tc_word}(?:[[:blank:]]+\p{{Lu}}\.(?:[[:blank:]]*\p{{Lu}}\.){{0,1}})?
                )
                [[:blank:]]+{tc_particles}{tc_word}\b
                (?:
                    ,[[:blank:]]+{unlabeled_comma_creds}
                    |
                    [[:blank:]]+{unlabeled_space_creds}
                )
                (?:,?[[:blank:]]+{full_creds})*
            )
        "#
        );

        // 3. Locations / street addresses / Canadian postal codes -> [LOCATION]
        //
        // Uses Unicode \p{Lu}/\p{Ll}/\p{L}, straight & curly apostrophes,
        // period-prefixed city names (`St. John's, NL`), hyphenated street names
        // (`123 Oak-Ridge Dr.`), multiline `Address:` continuation lines (without
        // eating clinical headings), JSON `"` boundary stops, and mandatory
        // separators on bare unlabeled Canadian postal codes (protecting TNM
        // staging `T2N0M0` and OB parity `G2P1A0`/`G3P2L2`).
        let addr_cont_unit = r"(?:(?:Apt\.?|Apartment|Suite|Ste\.?|Unit|Floor|Fl\.?|Room|Rm\.?|Bldg\.?|Building|P\.?O\.?[[:blank:]]+Box|Box|RR|R\.R\.)[[:blank:]]+\#?[A-Za-z0-9\-]+|\#[A-Za-z0-9\-]+)(?:[[:blank:]]*,[[:blank:]]*[^\n;\x22:]+)?";
        let addr_cont_city_prov = r"(?:St\.?|Ste\.?|Mt\.?|\p{Lu}[\p{L}'\u{2019}\-]+)(?:[[:blank:]]+(?:of|the|on|de|du|des|la|le|sur|St\.?|Ste\.?|Mt\.?|\p{Lu}[\p{L}'\u{2019}\-]+)){0,3},[[:blank:]]*(?:\[POSTAL\]|\[ZIP\]|(?:AB|BC|MB|NB|NL|NS|NT|NU|ON|PE|QC|SK|YT|AL|AK|AZ|AR|CA|CO|CT|DE|FL|GA|HI|ID|IL|IN|IA|KS|KY|LA|ME|MD|MA|MI|MN|MS|MO|MT|NE|NV|NH|NJ|NM|NY|NC|ND|OH|OK|OR|PA|RI|SC|SD|TN|TX|UT|VT|VA|WA|WV|WI|WY)\b(?:[[:blank:]]+(?:[A-Za-z]\d[A-Za-z][[:blank:]\-]?\d[A-Za-z]\d|\d{5}(?:-\d{4})?))?|(?:Canada|USA|United[[:blank:]]+States|British[[:blank:]]+Columbia|Alberta|Ontario|Qu[ée]bec|Manitoba|Saskatchewan|Nova[[:blank:]]+Scotia|New[[:blank:]]+Brunswick|Newfoundland|Prince[[:blank:]]+Edward[[:blank:]]+Island|Yukon|Nunavut|Northwest[[:blank:]]+Territories)\b)";
        let addr_cont_postal = r"(?:\[POSTAL\]|\[ZIP\]|(?i:[ABCEGHJ-NPRSTVXY]\d[ABCEGHJ-NPRSTV-Z][[:blank:]\-]\d[ABCEGHJ-NPRSTV-Z]\d)|\d{5}(?:-\d{4})?|Canada|USA|United[[:blank:]]+States)";
        let addr_cont_street = r"\[ADDRESS\](?:,[[:blank:]]*[^\n;\x22:]+)?";

        let city_phrase = r"(?:St\.?|Ste\.?|Mt\.?|\p{Lu}[\p{L}'\u{2019}\-]+)(?:[[:blank:]]+(?:of|the|on|de|du|des|la|le|sur|St\.?|Ste\.?|Mt\.?|\p{Lu}[\p{L}'\u{2019}\-]+)){0,3}(?:,[[:blank:]]*(?:\p{Lu}{2}\b|\p{Lu}[\p{L}'\u{2019}\-]+(?:[[:blank:]]+\p{Lu}[\p{L}'\u{2019}\-]+)?))?";

        let location_pat = format!(
            r#"(?x)
            # (a) Labeled address lines (stops at newline, semicolon, or JSON quote;
            # consumes up to 3 explicit address continuation lines without eating
            # clinical headings; anchored against "to Address:" in `refine_location_match`)
            (?i:\b(?:(?:Home|Mailing|Street|Residential)[[:blank:]]+)?Address[[:blank:]]*:[[:blank:]]*[^\n;\x22]+)
                (?:(?-i:\r?\n[[:blank:]]*(?:{addr_cont_unit}|{addr_cont_city_prov}|{addr_cont_postal}|{addr_cont_street})[[:blank:]]*)){{0,3}}
            |
            # (b) Labeled city fields
            (?i:\bCity[[:blank:]]*:[[:blank:]]*)
                (?-i:{city_phrase})
            |
            # (c) Residence phrases with Title-Case place name (avoids lowercase social
            # history like 'Lives in a 2-story house' or 'Lives in an apartment')
            (?i:\b(?:Lives|Living|Resides|Residing)[[:blank:]]+in[[:blank:]]+)
                (?-i:{city_phrase})
            |
            # (d) Compound address wrappers around static [ADDRESS] placeholder
            (?i:(?:\b(?:Suite|Ste\.?|Unit|Apt\.?)[[:blank:]]+[A-Za-z0-9\-]+,?[[:blank:]]+|\#[A-Za-z0-9\-]+[[:blank:]]*[-,]?[[:blank:]]+)?)\b\d{{1,5}}[A-Za-z]?-\[ADDRESS\](?i:(?:\.?,?[[:blank:]]+(?:Suite|Ste\.?|Unit|Apt\.?|\#)[[:blank:]]*[A-Za-z0-9\-]+\b)?)
            |
            (?i:(?:\b(?:Suite|Ste\.?|Unit|Apt\.?)[[:blank:]]+[A-Za-z0-9\-]+,?[[:blank:]]+|\#[A-Za-z0-9\-]+[[:blank:]]*[-,]?[[:blank:]]+))\[ADDRESS\](?i:(?:\.?,?[[:blank:]]+(?:Suite|Ste\.?|Unit|Apt\.?|\#)[[:blank:]]*[A-Za-z0-9\-]+\b)?)
            |
            \[ADDRESS\](?i:\.?,?[[:blank:]]+(?:Suite|Ste\.?|Unit|Apt\.?|\#)[[:blank:]]*[A-Za-z0-9\-]+\b)
            |
            # (e) Full street addresses (supports hyphenated/Unicode street names,
            # optional Suite/Unit/Apt or hyphenated unit-number prefix, expanded street
            # types, and French street prefixes like "123 Rue Sainte-Catherine")
            (?-i:
                (?:(?i:\b(?:Suite|Ste\.?|Unit|Apt\.?)[[:blank:]]+[A-Za-z0-9\-]+,?[[:blank:]]+|\#[A-Za-z0-9\-]+[[:blank:]]*[-,]?[[:blank:]]+))?
                \b(?:\d{{1,5}}[A-Za-z]?-)?\d{{1,5}}[A-Za-z]?[[:blank:]]+
                (?:
                    (?:(?:[NSEW]\.?|NE|NW|SE|SW|North|South|East|West)[[:blank:]]+)?
                    (?:St\.?|Ste\.?|Mt\.?|\p{{Lu}}[\p{{L}}'\u{{2019}}\-\.]*|\d+(?:st|nd|rd|th))
                    (?:[[:blank:]]+(?:St\.?|Ste\.?|Mt\.?|\p{{Lu}}[\p{{L}}'\u{{2019}}\-\.]*|\d+(?:st|nd|rd|th))){{0,3}}
                    [[:blank:]]+
                    (?:
                        (?:St|Ave|Blvd|Dr|Ln|Rd|Ct|Pl|Cres|Pkwy|Hwy|Terr|Trl|Cir|Sq)(?:\.|\b)
                        |
                        (?:Street|Avenue|Boulevard|Drive|Lane|Road|Court|Way|Place|Crescent|Parkway|Highway|Terrace|Trail|Circle|Square|Mews|Close|Gate|Quay|Loop)\b
                    )
                    |
                    (?:(?:[NSEW]\.?|NE|NW|SE|SW|North|South|East|West)[[:blank:]]+)?
                    (?:Broadway|Kingsway)\b
                    |
                    (?:Rue|Boul\.?|Chemin|Ch\.?)[[:blank:]]+(?:(?:de|du|des|de[[:blank:]]+la)[[:blank:]]+|(?:d|l)['\u{{2019}}])?\p{{Lu}}[\p{{L}}'\u{{2019}}\-]+(?:[[:blank:]]+(?:de|du|des|la|le|St\.?|Ste\.?|\p{{Lu}}[\p{{L}}'\u{{2019}}\-]+)){{0,3}}\b
                )
                (?i:(?:,?[[:blank:]]+(?:Suite|Ste\.?|Unit|Apt\.?|\#)[[:blank:]]*[A-Za-z0-9\-]+\b)?)
            )
            |
            # (f) Bare Canadian postal codes: require space or hyphen separator so
            # compact 6-char clinical codes (TNM staging `T2N0M0`, OB parity `G2P1A0`
            # / `G3P2L2`) are never corrupted. Compact `A1A1A1` remains covered under
            # labeled `Postal:` / province prefixes (`PATTERNS`) and `Address:`.
            (?i:\b[ABCEGHJ-NPRSTVXY]\d[ABCEGHJ-NPRSTV-Z][[:blank:]\-]\d[ABCEGHJ-NPRSTV-Z]\d\b)
        "#
        );

        // Order: FACILITY -> LOCATION -> PROVIDER (labeled -> role -> Dr. -> cred)
        // so numbered streets with "Dr." (e.g. "2150 4th Dr. Vancouver") are
        // consumed as [LOCATION] before [PROVIDER] can match "Dr. Vancouver",
        // and labeled clinician headers consume their label before bare Dr. runs.
        vec![
            Extension {
                regex: Regex::new(facility_pat).expect("hardcoded aggressive facility regex"),
                placeholder: "[FACILITY]",
            },
            Extension {
                regex: Regex::new(&location_pat).expect("hardcoded aggressive location regex"),
                placeholder: "[LOCATION]",
            },
            Extension {
                regex: Regex::new(&provider_labeled_pat)
                    .expect("hardcoded aggressive labeled provider regex"),
                placeholder: "[PROVIDER]",
            },
            Extension {
                regex: Regex::new(&provider_role_pat)
                    .expect("hardcoded aggressive role provider regex"),
                placeholder: "[PROVIDER]",
            },
            Extension {
                regex: Regex::new(&provider_dr_pat)
                    .expect("hardcoded aggressive Dr. provider regex"),
                placeholder: "[PROVIDER]",
            },
            Extension {
                regex: Regex::new(&provider_cred_pat)
                    .expect("hardcoded aggressive credentialed provider regex"),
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

// ─── Placeholder-span protection & aggressive match refinement ───────────────

const KNOWN_PLACEHOLDERS: &[&str] = &[
    "[SSN]",
    "[PHN]",
    "[SIN]",
    "[DOB]",
    "[MRN]",
    "[EMAIL]",
    "[PHONE]",
    "[ADDRESS]",
    "[ZIP]",
    "[POSTAL]",
    "[DATE]",
    "[FACILITY]",
    "[LOCATION]",
    "[PROVIDER]",
    "[PT_NAME]",
];

/// Locate byte spans `(start, end)` of already-emitted redactor placeholders
/// (e.g. `[SIN]`, `[DATE]`, `[ADDRESS]`, `[PT_NAME]`) so subsequent extension
/// passes never overwrite or split them (e.g. `"David Sin"` must not turn
/// `[SIN]` into `[[PT_NAME]]`).
fn collect_protected_spans(text: &str, extra_placeholders: &[&str]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let tail = &text[i..];
            let matched_len = KNOWN_PLACEHOLDERS
                .iter()
                .chain(extra_placeholders.iter())
                .filter(|ph| ph.starts_with('[') && ph.ends_with(']'))
                .find(|&&ph| tail.starts_with(ph))
                .map(|ph| ph.len());
            if let Some(len) = matched_len {
                spans.push((i, i + len));
                i += len;
                continue;
            }
        }
        i += 1;
    }
    spans
}

fn conflicts_with_protected(
    placeholder: &str,
    start: usize,
    end: usize,
    protected: &[(usize, usize)],
) -> bool {
    if placeholder == "[PT_NAME]" {
        // Patient-name redaction must never overlap any emitted placeholder.
        return protected.iter().any(|&(ps, pe)| start < pe && ps < end);
    }
    // Non-name extensions (e.g. `[LOCATION]` wrapping `Suite 300, [ADDRESS]` or
    // `Address: [ADDRESS], Vancouver, [POSTAL]`) may strictly enclose an earlier
    // placeholder, but must never match inside one or split one partially.
    protected.iter().any(|&(ps, pe)| {
        let overlaps = start < pe && ps < end;
        if !overlaps {
            return false;
        }
        let strictly_encloses = start <= ps && end >= pe && (start < ps || end > pe);
        !strictly_encloses
    })
}

fn refine_extension_match(
    placeholder: &str,
    text: &str,
    start: usize,
    end: usize,
) -> Option<(usize, usize)> {
    match placeholder {
        "[PROVIDER]" => refine_provider_match(text, start, end),
        "[FACILITY]" => refine_facility_match(text, start, end),
        "[LOCATION]" => refine_location_match(text, start, end),
        _ => Some((start, end)),
    }
}

fn refine_location_match(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let matched = &text[start..end];
    let lower = matched.to_ascii_lowercase();
    let is_labeled_address = lower.starts_with("address")
        || lower.starts_with("home address")
        || lower.starts_with("mailing address")
        || lower.starts_with("street address")
        || lower.starts_with("residential address");
    if is_labeled_address {
        // Reject inline English phrases like "Issues to Address: hypertension"
        // or "Email Address:" where an alphanumeric word immediately precedes
        // the Address label on the same line.
        let before = &text[..start];
        let line_before = before
            .rsplit_once('\n')
            .map_or(before, |(_, tail)| tail)
            .trim_end_matches([' ', '\t']);
        if let Some(prev_ch) = line_before.chars().last()
            && prev_ch.is_alphanumeric()
        {
            return None;
        }
    }
    Some((start, end))
}

fn refine_provider_match(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let matched = &text[start..end];
    let lower = matched.to_ascii_lowercase();

    // Reject soda brand "Dr. Pepper" / "Dr Pepper".
    if let Some(rest) = lower
        .strip_prefix("dr.")
        .or_else(|| lower.strip_prefix("dr "))
    {
        let tail = rest.trim();
        if matches!(tail, "pepper" | "pepper's" | "pepper\u{2019}s") {
            return None;
        }
    }

    // Check bare end-of-line Provider:/Clinician: utterances (no Dr. title, no credential)
    // against common greetings / clinical phrases.
    if let Some(colon) = lower.find(':') {
        let label = lower[..colon].trim();
        if matches!(
            label,
            "provider" | "clinician" | "healthcare provider" | "care provider"
        ) {
            let value = lower[colon + 1..].trim();
            let has_dr = value.starts_with("dr.") || value.starts_with("dr ");
            if !has_dr {
                const NON_PROVIDER_PHRASES: &[&str] = &[
                    "good morning",
                    "good afternoon",
                    "good evening",
                    "blood pressure",
                    "heart rate",
                    "chest pain",
                    "chief complaint",
                    "vital signs",
                    "no complaints",
                    "all clear",
                    "follow up",
                ];
                if NON_PROVIDER_PHRASES.contains(&value) {
                    return None;
                }
                let first_word = value
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c: char| !c.is_alphabetic());
                const NON_PROVIDER_LEAD_WORDS: &[&str] = &[
                    "start", "stop", "continue", "increase", "decrease", "avoid", "take", "try",
                    "check", "call", "follow", "return", "please", "thank", "thanks", "hello",
                    "good", "how", "what", "when", "where", "why", "can", "could", "would",
                    "should", "let", "today", "tomorrow", "denies", "reports",
                ];
                let has_cred = value.contains(',')
                    || value.split_whitespace().last().is_some_and(|tok| {
                        matches!(
                            tok,
                            "md" | "m.d."
                                | "do"
                                | "d.o."
                                | "np"
                                | "n.p."
                                | "rn"
                                | "r.n."
                                | "pa"
                                | "p.a."
                                | "pa-c"
                                | "p.a.-c"
                                | "mbbs"
                                | "mbchb"
                                | "frcpc"
                                | "frcsc"
                                | "ccfp"
                                | "facs"
                                | "facp"
                                | "pharmd"
                                | "dpm"
                                | "dds"
                                | "dmd"
                                | "od"
                                | "phd"
                        )
                    });
                if !has_cred && NON_PROVIDER_LEAD_WORDS.contains(&first_word) {
                    return None;
                }
            }
        }
        return Some((start, end));
    }

    // Check unlabeled credentialed names (branch d): not Dr.-prefixed and not label-prefixed.
    let is_titled_or_labeled = lower.starts_with("dr.")
        || lower.starts_with("dr ")
        || lower.starts_with("attending")
        || lower.starts_with("referring")
        || lower.starts_with("referred by")
        || lower.starts_with("family physician")
        || lower.starts_with("family doctor")
        || lower.starts_with("primary care")
        || lower.starts_with("consulting physician")
        || lower.starts_with("dictated by")
        || lower.starts_with("signed by")
        || lower.starts_with("co-signed by")
        || lower.starts_with("cosigned by")
        || lower.starts_with("electronically signed by");

    if !is_titled_or_labeled {
        let (name_part, cred_part) = match matched.split_once(',') {
            Some((n, c)) => (n.trim(), Some(c.trim())),
            None => (matched.trim(), None),
        };
        let name_lower = name_part.to_ascii_lowercase();
        let name_words: Vec<&str> = name_lower
            .split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_alphabetic() && c != '-'))
            .filter(|w| !w.is_empty())
            .collect();

        // Clinical/pharma/imaging words that should never be treated as a provider name.
        const CLINICAL_NAME_BLOCKLIST: &[&str] = &[
            "radiograph",
            "acuity",
            "carbonate",
            "chloride",
            "sulfate",
            "sulphate",
            "phosphate",
            "gluconate",
            "citrate",
            "lactate",
            "nitrate",
            "calcium",
            "sodium",
            "potassium",
            "magnesium",
            "vitamin",
            "acetaminophen",
            "ibuprofen",
            "metformin",
            "lisinopril",
        ];
        if name_words
            .iter()
            .any(|w| CLINICAL_NAME_BLOCKLIST.contains(w))
        {
            return None;
        }

        if let Some(cred) = cred_part {
            let first_cred = cred
                .split(|c: char| c == ',' || c.is_whitespace())
                .next()
                .unwrap_or("");
            if first_cred == "PA" {
                // Reject imaging projections ("Chest Radiograph, PA view", "Chest X-ray, PA and lateral").
                let after = text[end..].trim_start();
                let next_word = after
                    .split(|c: char| !c.is_alphanumeric() && c != '-')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                const IMAGING_FOLLOW_WORDS: &[&str] = &[
                    "view",
                    "views",
                    "and",
                    "lateral",
                    "lat",
                    "upright",
                    "portable",
                    "film",
                    "projection",
                    "chest",
                    "cxr",
                    "xray",
                    "x-ray",
                ];
                if after.starts_with('/') || IMAGING_FOLLOW_WORDS.contains(&next_word.as_str()) {
                    return None;
                }
                const IMAGING_NAME_WORDS: &[&str] = &[
                    "chest",
                    "xray",
                    "x-ray",
                    "cxr",
                    "film",
                    "view",
                    "views",
                    "imaging",
                    "study",
                    "scan",
                    "ultrasound",
                    "spine",
                    "pelvis",
                    "abdomen",
                    "thorax",
                    "clavicle",
                    "rib",
                    "ribs",
                    "wrist",
                    "hand",
                    "ankle",
                    "foot",
                    "knee",
                    "shoulder",
                    "hip",
                    "sinus",
                    "neck",
                    "skull",
                    "lumbar",
                    "cervical",
                    "thoracic",
                    "anterior",
                    "posterior",
                    "lateral",
                    "visual",
                    "eye",
                    "right",
                    "left",
                    "bilateral",
                ];
                if name_words.iter().any(|w| IMAGING_NAME_WORDS.contains(w)) {
                    return None;
                }
            }
            if matches!(first_cred, "MD" | "PA") {
                // Reject US City, State pairs (Maryland = MD, Pennsylvania = PA)
                // without rejecting common surnames like "Emily Park, MD".
                const US_CITY_STATE_NAMES: &[&str] = &[
                    "silver spring",
                    "college park",
                    "ocean city",
                    "ellicott city",
                    "chevy chase",
                    "fort meade",
                    "takoma park",
                    "severna park",
                    "state college",
                    "west chester",
                    "upper darby",
                    "new castle",
                    "lower merion",
                    "king of prussia",
                ];
                if US_CITY_STATE_NAMES.contains(&name_lower.as_str()) {
                    return None;
                }
                const GEOGRAPHIC_SUFFIX_WORDS: &[&str] = &[
                    "spring", "springs", "city", "beach", "creek", "heights", "harbor", "harbour",
                    "island", "falls", "forge", "junction", "station", "village", "landing",
                    "crossing", "county", "township", "college", "plaza", "estates", "corners",
                ];
                if name_words
                    .last()
                    .is_some_and(|w| GEOGRAPHIC_SUFFIX_WORDS.contains(w))
                {
                    return None;
                }
            }
        }
    }

    Some((start, end))
}

fn refine_facility_match(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let matched = &text[start..end];
    let lower = matched.to_lowercase();

    // Branch (a): Labeled facility line (`Hospital:`, `Clinic:`, `Facility:`, `Pharmacy:`, etc.)
    if let Some(colon) = matched.find(':') {
        let val = matched[colon + 1..].trim();
        let val_lower = val.to_lowercase();
        let first_word = val_lower
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(|c: char| !c.is_alphabetic() && c != '-');
        const LABELED_NON_FACILITY_WORDS: &[&str] = &[
            "denies",
            "denied",
            "no",
            "none",
            "nil",
            "na",
            "n/a",
            "negative",
            "unknown",
            "unsure",
            "patient",
            "pt",
            "follow",
            "follows",
            "see",
            "go",
            "visit",
            "return",
            "returns",
            "call",
            "send",
            "sent",
            "pick",
            "picks",
            "uses",
            "using",
            "takes",
            "recent",
            "prior",
            "previous",
            "admitted",
            "admission",
            "discharge",
            "discharged",
            "uncomplicated",
            "stable",
            "pending",
            "deferred",
            "not",
            "declined",
            "refused",
            "yes",
            "reports",
            "reported",
            "states",
            "stated",
        ];
        if LABELED_NON_FACILITY_WORDS.contains(&first_word) {
            return None;
        }
        // Single-word value without an institution keyword followed by lowercase prose
        // (e.g. "Hospital: Denies recent admission" or "Clinic: Reviewed labs today").
        let is_single_word = !val.contains(char::is_whitespace);
        let has_inst_kw = [
            "hospital",
            "clinic",
            "centre",
            "center",
            "pharmacy",
            "health",
            "infirmary",
            "hospice",
            "hôpital",
            "hopital",
            "clinique",
            "pharmacie",
        ]
        .iter()
        .any(|kw| val_lower.contains(kw));
        let followed_by_lowercase_prose = text[end..]
            .strip_prefix([' ', '\t'])
            .and_then(|s| s.chars().next())
            .is_some_and(char::is_lowercase);
        if is_single_word && !has_inst_kw && followed_by_lowercase_prose {
            return None;
        }
        return Some((start, end));
    }

    // Branch (b): Explicit Canadian provincial/regional health authorities
    const CANADIAN_HEALTH_AUTHORITIES: &[&str] = &[
        "fraser health",
        "vancouver coastal health",
        "island health",
        "interior health",
        "northern health",
        "first nations health",
        "saskatchewan health",
        "nova scotia health",
        "horizon health",
        "vitalité health",
        "vitalite health",
        "eastern health",
        "central health",
        "western health",
        "labrador-grenfell health",
        "alberta health",
    ];
    if CANADIAN_HEALTH_AUTHORITIES
        .iter()
        .any(|auth| lower.starts_with(auth))
    {
        return Some((start, end));
    }

    // Branch (c1): French prefix-headed facilities (`Hôpital ...`, `Clinique ...`, etc.)
    const FRENCH_FACILITY_PREFIXES: &[&str] = &[
        "hôpital ",
        "hopital ",
        "clinique ",
        "centre hospitalier ",
        "centre médical ",
        "centre medical ",
        "centre de santé ",
        "centre de sante ",
        "pharmacie ",
    ];
    if FRENCH_FACILITY_PREFIXES
        .iter()
        .any(|pref| lower.starts_with(pref))
    {
        return Some((start, end));
    }

    // Branch (c2)/(c3): Suffix-headed facilities — strip leading generic verbs,
    // adjectives, and standalone clinical specialties. If nothing remains before
    // the institution suffix (e.g. "Seek Urgent Care", "Pain Clinic", "Walk-In
    // Clinic", "Local Pharmacy", "Recent Hospital"), reject as generic clinical prose.
    const INSTITUTION_SUFFIXES: &[&str] = &[
        "health services authority",
        "urgent and primary care centre",
        "urgent and primary care center",
        "urgent and primary care clinic",
        "urgent and primary care",
        "health sciences centre",
        "health sciences center",
        "health care centre",
        "health care center",
        "urgent care centre",
        "urgent care center",
        "urgent care clinic",
        "urgent care",
        "drug mart pharmacy",
        "health authority",
        "health services",
        "health system",
        "health network",
        "medical centre",
        "medical center",
        "health centre",
        "health center",
        "cancer centre",
        "cancer center",
        "surgical centre",
        "surgical center",
        "diagnostic centre",
        "diagnostic center",
        "rehabilitation centre",
        "rehabilitation center",
        "wellness centre",
        "wellness center",
        "care centre",
        "care center",
        "treatment centre",
        "treatment center",
        "medical practice",
        "family practice",
        "medical associates",
        "family associates",
        "medical group",
        "family group",
        "nursing home",
        "care home",
        "hospital",
        "clinic",
        "pharmacy",
        "infirmary",
        "hospice",
        "centre",
        "center",
    ];
    const GENERIC_FACILITY_LEADING_WORDS: &[&str] = &[
        // Imperatives / verbs
        "seek",
        "visit",
        "go",
        "return",
        "follow",
        "refer",
        "referred",
        "transfer",
        "transferred",
        "admit",
        "admitted",
        "discharge",
        "discharged",
        "call",
        "contact",
        "attend",
        "attended",
        "check",
        "see",
        "use",
        "uses",
        "using",
        "send",
        "sent",
        "pick",
        "notify",
        "alert",
        "present",
        "presented",
        "presents",
        "denies",
        "denied",
        "reports",
        "reported",
        // Generic adjectives / modifiers / determiners
        "local",
        "recent",
        "prior",
        "previous",
        "nearest",
        "nearby",
        "closest",
        "current",
        "regular",
        "usual",
        "preferred",
        "community",
        "public",
        "private",
        "outside",
        "other",
        "another",
        "any",
        "the",
        "this",
        "that",
        "their",
        "your",
        "our",
        "his",
        "her",
        "new",
        "old",
        "same",
        "next",
        "last",
        "first",
        "second",
        "free",
        "mobile",
        "virtual",
        "online",
        "retail",
        "mail-order",
        "acute",
        "chronic",
        "primary",
        "secondary",
        "tertiary",
        "general",
        "regional",
        "rural",
        "urban",
        "inpatient",
        "outpatient",
        "ambulatory",
        "emergency",
        "urgent",
        "walk-in",
        "same-day",
        "after-hours",
        "teaching",
        "psychiatric",
        "rehabilitation",
        "rehab",
        "specialty",
        "specialist",
        // Standalone clinical specialties
        "pain",
        "medical",
        "health",
        "family",
        "dental",
        "eye",
        "skin",
        "heart",
        "cardiology",
        "dermatology",
        "orthopedic",
        "orthopaedic",
        "pediatric",
        "paediatric",
        "maternity",
        "women's",
        "women\u{2019}s",
        "men's",
        "men\u{2019}s",
        "children's",
        "children\u{2019}s",
        "cancer",
        "oncology",
        "surgical",
        "surgery",
        "diagnostic",
        "wellness",
        "treatment",
        "sleep",
        "memory",
        "fertility",
        "wound",
        "foot",
        "hand",
        "spine",
        "stroke",
        "allergy",
        "asthma",
        "diabetes",
        "lipid",
        "anticoagulation",
        "warfarin",
        "coumadin",
        "infusion",
        "dialysis",
        "chemo",
        "chemotherapy",
        "radiation",
        "mental",
        "behavioral",
        "behavioural",
        "addiction",
        "substance",
        "sexual",
        "travel",
        "immunization",
        "vaccination",
        "flu",
        "covid",
        "prenatal",
        "postnatal",
        "obstetric",
        "gynecology",
        "gynaecology",
        "urology",
        "neurology",
        "pulmonary",
        "respiratory",
        "gastroenterology",
        "gi",
        "ent",
        "ophthalmology",
        "optometry",
        "audiology",
        "physiotherapy",
        "physio",
        "chiropractic",
        "podiatry",
        "midwifery",
        "palliative",
        "geriatric",
        "nursing",
        "care",
        // Generic institution nouns (prevents "Pain Clinic and Walk-In Clinic"
        // from matching across "and" as a single named facility)
        "clinic",
        "hospital",
        "pharmacy",
        "centre",
        "center",
        "practice",
        "home",
        "hospice",
        "infirmary",
        // Connectors that can never start a real facility name
        "of",
        "and",
        "de",
        "du",
        "des",
        "la",
        "le",
        "&",
    ];

    // Find the byte boundary in `matched` where the institution suffix begins.
    // Tokenize `matched` with byte offsets so Unicode case-folding length differences
    // never cause misaligned slicing.
    let mut words: Vec<(usize, usize, String)> = Vec::new();
    let mut idx = 0;
    while idx < matched.len() {
        let rest = &matched[idx..];
        let ws_len = rest
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(char::len_utf8)
            .sum::<usize>();
        idx += ws_len;
        if idx >= matched.len() {
            break;
        }
        let w_rest = &matched[idx..];
        let w_len = w_rest
            .chars()
            .take_while(|c| !c.is_whitespace())
            .map(char::len_utf8)
            .sum::<usize>();
        words.push((idx, idx + w_len, matched[idx..idx + w_len].to_lowercase()));
        idx += w_len;
    }

    // Locate the longest matching institution suffix at the end of `words`.
    let mut suffix_word_count = 0usize;
    for suffix in INSTITUTION_SUFFIXES {
        let suffix_parts: Vec<&str> = suffix.split_whitespace().collect();
        if words.len() >= suffix_parts.len() {
            let tail = &words[words.len() - suffix_parts.len()..];
            if tail
                .iter()
                .zip(suffix_parts.iter())
                .all(|((_, _, w), &sp)| w == sp)
            {
                suffix_word_count = suffix_parts.len();
                break;
            }
        }
    }
    if suffix_word_count == 0 {
        return Some((start, end));
    }

    let prefix_count = words.len() - suffix_word_count;
    let mut trim_idx = 0usize;
    while trim_idx < prefix_count {
        let w = words[trim_idx]
            .2
            .trim_matches(|c: char| !c.is_alphabetic() && c != '-' && c != '\'' && c != '\u{2019}');
        if GENERIC_FACILITY_LEADING_WORDS.contains(&w) {
            trim_idx += 1;
        } else {
            break;
        }
    }
    if trim_idx >= prefix_count {
        // Every token before the institution suffix was generic -> reject!
        return None;
    }

    let adjusted_start = start + words[trim_idx].0;
    Some((adjusted_start, end))
}

fn replace_extension(text: &str, ext: &Extension, extra_placeholders: &[&str]) -> String {
    let protected = collect_protected_spans(text, extra_placeholders);
    let mut out = String::with_capacity(text.len());
    let mut last_end = 0usize;
    let mut changed = false;

    for m in ext.regex.find_iter(text) {
        if m.start() < last_end {
            continue;
        }
        if conflicts_with_protected(ext.placeholder, m.start(), m.end(), &protected) {
            continue;
        }
        let Some((rs, re)) = refine_extension_match(ext.placeholder, text, m.start(), m.end())
        else {
            continue;
        };
        if rs < last_end || conflicts_with_protected(ext.placeholder, rs, re, &protected) {
            continue;
        }
        out.push_str(&text[last_end..rs]);
        out.push_str(ext.placeholder);
        last_end = re;
        changed = true;
    }

    if !changed {
        return text.to_string();
    }
    out.push_str(&text[last_end..]);
    out
}

fn extension_matches(text: &str, ext: &Extension, extra_placeholders: &[&str]) -> bool {
    let protected = collect_protected_spans(text, extra_placeholders);
    for m in ext.regex.find_iter(text) {
        if conflicts_with_protected(ext.placeholder, m.start(), m.end(), &protected) {
            continue;
        }
        if let Some((rs, re)) = refine_extension_match(ext.placeholder, text, m.start(), m.end())
            && !conflicts_with_protected(ext.placeholder, rs, re, &protected)
        {
            return true;
        }
    }
    false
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
        let extra_placeholders: Vec<&str> = extensions.iter().map(|e| e.placeholder).collect();
        let mut result = Self::redact(text);
        for ext in extensions.iter().filter(|e| e.placeholder != "[PT_NAME]") {
            result = replace_extension(&result, ext, &extra_placeholders);
        }
        for ext in extensions.iter().filter(|e| e.placeholder == "[PT_NAME]") {
            result = replace_extension(&result, ext, &extra_placeholders);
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
        let extra_placeholders: Vec<&str> = extensions.iter().map(|e| e.placeholder).collect();
        extensions
            .iter()
            .any(|e| extension_matches(text, e, &extra_placeholders))
            || Self::contains_phi(text)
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
        raw.trim_matches(|c: char| !c.is_alphabetic() && c != '-' && c != '\'' && c != '\u{2019}')
            .to_string()
    }

    fn is_ambiguous_surname_token(tok: &str) -> bool {
        let cleaned = tok.trim_matches(|c: char| !c.is_alphabetic());
        let lower = cleaned.to_ascii_lowercase();
        cleaned.chars().count() < 2 || AMBIGUOUS_COMMON_SURNAMES.contains(&lower.as_str())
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
                // Single-letter interior middle initials (e.g. "A" in "Alice A. Smith")
                // are excluded from standalone `surname_components` below so they never
                // falsely match English "a" / "I".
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
            // surnames into individual components, skipping single-letter interior
            // middle initials (e.g. "A" in "Alice A. Smith", "I" in "John I. Doe").
            let ws_words: Vec<&str> = last.split_whitespace().collect();
            for (word_idx, word) in ws_words.iter().enumerate() {
                let is_interior_middle_initial = word_idx + 1 < ws_words.len()
                    && word
                        .trim_matches(|ch: char| !ch.is_alphabetic())
                        .chars()
                        .count()
                        < 2;
                if is_interior_middle_initial {
                    continue;
                }
                for sub in word.split('-') {
                    let c = sub.trim_matches(|ch: char| {
                        !ch.is_alphabetic() && ch != '\'' && ch != '\u{2019}'
                    });
                    if !c.is_empty()
                        && !surname_components
                            .iter()
                            .any(|existing| existing.eq_ignore_ascii_case(c))
                    {
                        surname_components.push(c.to_string());
                    }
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
    ///
    /// Single-character tokens (e.g. `"A"` in `"Alice A"`, `"I"` in `"John I. Doe"`)
    /// are skipped because bare single-letter words (`"a"`, `"I"`) are never
    /// redacted in either Standard or Aggressive mode.
    pub fn contains_ambiguous_bare_surname(patient_name: &str, text: &str) -> bool {
        let Some(norm) = normalize_patient_name(patient_name) else {
            return false;
        };
        let protected = super::collect_protected_spans(text, &[]);
        for tok in &norm.surname_components {
            if !is_ambiguous_surname_token(tok) {
                continue;
            }
            let clean = tok.trim_matches(|c: char| !c.is_alphabetic());
            if clean.chars().count() < 2 {
                continue;
            }
            if let Ok(re) = regex::RegexBuilder::new(&format!(
                r"\b{}(?:['\u{{2019}}]s)?\b",
                regex::escape(clean)
            ))
            .case_insensitive(true)
            .build()
                && re.find_iter(text).any(|m| {
                    !super::conflicts_with_protected("[PT_NAME]", m.start(), m.end(), &protected)
                })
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
        build_patient_names_extension(&[patient_name])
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
        build_patient_names_extension_aggressive(&[patient_name])
    }

    /// Build a single combined `[PT_NAME]` [`Extension`] across multiple patient
    /// name variants for the same recording (Standard mode).
    ///
    /// Alternatives are ordered globally across ALL supplied names:
    /// 1. Full canonical (`First [Middle ...] Last`) and reversed (`Last, First`)
    ///    multi-token names (sorted longest-first) so a shorter full name like
    ///    `"Jane Brown"` matches whole before a bare first-name pattern (`"Jane"`)
    ///    from `"Jane Marie Pemberton"` can fragment it.
    /// 2. Salutation + surname forms (`Mr./Mrs./Ms./Miss/Dr. <surname>`), longest-first.
    /// 3. Single-token first names and non-ambiguous bare surname components, longest-first.
    pub fn build_patient_names_extension<S: AsRef<str>>(patient_names: &[S]) -> Option<Extension> {
        build_patient_names_extension_inner(patient_names, false)
    }

    /// Aggressive-mode counterpart of [`build_patient_names_extension`]: also
    /// redacts bare 2+ character ambiguous surname components across all supplied
    /// patient name variants.
    pub fn build_patient_names_extension_aggressive<S: AsRef<str>>(
        patient_names: &[S],
    ) -> Option<Extension> {
        build_patient_names_extension_inner(patient_names, true)
    }

    fn escape_name_token(s: &str) -> String {
        // Match both straight `'` and curly `’` apostrophes interchangeably.
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            if ch == '\'' || ch == '\u{2019}' {
                out.push_str(r"['\u{2019}]");
            } else {
                let mut buf = [0u8; 4];
                out.push_str(&regex::escape(ch.encode_utf8(&mut buf)));
            }
        }
        out
    }

    fn push_sorted_dedup(target: &mut Vec<String>, mut items: Vec<(usize, String)>) {
        items.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, pat) in items {
            if !target.iter().any(|existing| existing == &pat) {
                target.push(pat);
            }
        }
    }

    fn build_patient_names_extension_inner<S: AsRef<str>>(
        patient_names: &[S],
        redact_ambiguous_surnames: bool,
    ) -> Option<Extension> {
        let mut tier_full: Vec<(usize, String)> = Vec::new();
        let mut tier_salutation: Vec<(usize, String)> = Vec::new();
        let mut tier_single: Vec<(usize, String)> = Vec::new();

        for raw_name in patient_names {
            let Some(norm) = normalize_patient_name(raw_name.as_ref()) else {
                continue;
            };

            let part_count = norm.raw_parts.len();
            let full_char_len: usize = norm
                .raw_parts
                .iter()
                .map(|p| p.chars().count())
                .sum::<usize>()
                + part_count.saturating_sub(1);

            // 1) Full name in canonical "First [Middle ...] Last" order
            let full = norm
                .raw_parts
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    if i > 0 && i + 1 < part_count && p.chars().count() == 1 {
                        format!(r"{}\.?", escape_name_token(p))
                    } else {
                        escape_name_token(p)
                    }
                })
                .collect::<Vec<_>>()
                .join(r"\s+");
            let full_pat = format!(r"\b{full}(?:['\u{{2019}}]s)?\b");
            if part_count >= 2 {
                tier_full.push((full_char_len, full_pat));
            } else {
                tier_single.push((full_char_len, full_pat));
            }

            // 2) Reversed "Last, First" order for multi-part names
            if let Some(ref last) = norm.surname {
                let last_pat = last
                    .split_whitespace()
                    .enumerate()
                    .map(|(i, p)| {
                        let ws_len = last.split_whitespace().count();
                        if i + 1 < ws_len && p.chars().count() == 1 {
                            format!(r"{}\.?", escape_name_token(p))
                        } else {
                            escape_name_token(p)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(r"\s+");
                let first_esc = escape_name_token(&norm.first);
                let rev_len = last.chars().count() + norm.first.chars().count() + 2;
                tier_full.push((
                    rev_len,
                    format!(r"\b{last_pat},\s*{first_esc}(?:['\u{{2019}}]s)?\b"),
                ));

                // Salutation + surname (full trailing phrase and final token)
                tier_salutation.push((
                    last.chars().count() + 4,
                    format!(r"\b(?:Mr|Mrs|Ms|Miss|Dr)\.?\s+{last_pat}(?:['\u{{2019}}]s)?\b"),
                ));
                if let Some(final_tok) = last.split_whitespace().last()
                    && final_tok != last.as_str()
                {
                    let final_esc = escape_name_token(final_tok);
                    tier_salutation.push((
                        final_tok.chars().count() + 4,
                        format!(r"\b(?:Mr|Mrs|Ms|Miss|Dr)\.?\s+{final_esc}(?:['\u{{2019}}]s)?\b"),
                    ));
                    tier_full.push((
                        final_tok.chars().count() + norm.first.chars().count() + 2,
                        format!(r"\b{final_esc},\s*{first_esc}(?:['\u{{2019}}]s)?\b"),
                    ));
                }

                // Bare surname components (skipping ambiguous common words in Standard
                // mode, or including all 2+ char surname components in Aggressive mode).
                for comp in &norm.surname_components {
                    let alpha_chars = comp
                        .trim_matches(|c: char| !c.is_alphabetic())
                        .chars()
                        .count();
                    let include = if redact_ambiguous_surnames {
                        alpha_chars >= 2
                    } else {
                        !is_ambiguous_surname_token(comp)
                    };
                    if include {
                        let comp_parts: Vec<&str> = comp.split_whitespace().collect();
                        let comp_pat = comp_parts
                            .iter()
                            .enumerate()
                            .map(|(i, p)| {
                                if i + 1 < comp_parts.len() && p.chars().count() == 1 {
                                    format!(r"{}\.?", escape_name_token(p))
                                } else {
                                    escape_name_token(p)
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(r"\s+");
                        tier_single.push((
                            comp.chars().count(),
                            format!(r"\b{comp_pat}(?:['\u{{2019}}]s)?\b"),
                        ));
                    }
                }
            }

            // 3) First name alone (skip 1-char initial-only first names like "A." to avoid
            // redacting English "a" / "I"; full "A. Smith" is still covered in Tier 1).
            if norm
                .first
                .trim_matches(|c: char| !c.is_alphabetic())
                .chars()
                .count()
                >= 2
            {
                tier_single.push((
                    norm.first.chars().count(),
                    format!(r"\b{}(?:['\u{{2019}}]s)?\b", escape_name_token(&norm.first)),
                ));
            }
        }

        let mut alts: Vec<String> = Vec::new();
        push_sorted_dedup(&mut alts, tier_full);
        push_sorted_dedup(&mut alts, tier_salutation);
        push_sorted_dedup(&mut alts, tier_single);

        if alts.is_empty() {
            return None;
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
                "Code v5z-1m9 and M5V 3L9 and Postal: K1A0B1.",
                "Code [LOCATION] and [LOCATION] and [POSTAL].",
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

    // ─── Section 5 audit regression tests (#140.1 – #140.9) ──────────────────

    #[test]
    fn audit_140_1_bare_postal_requires_separator_and_preserves_tnm_and_ob_parity() {
        let exts = build_aggressive_extensions();

        // TNM cancer staging and OB parity codes MUST NOT be corrupted.
        let clinical_cases = [
            "Pathology: invasive ductal carcinoma stage T2N0M0.",
            "Staging T0N0M0, T3N1M0, and T4N2M1 reviewed.",
            "32yo G2P1A0 presents at 28 weeks gestation.",
            "Obstetric history: G3P2L2, uncomplicated deliveries.",
            "Parity G4P3T2 noted in chart.",
        ];
        for text in clinical_cases {
            let out = PhiRedactor::redact_with(text, &exts);
            assert_eq!(out, text, "clinical staging/parity corrupted: `{text}`");
            assert!(!PhiRedactor::contains_phi_with(&out, &exts));
        }

        // Separated bare Canadian postal codes STILL redact in Aggressive mode.
        assert_eq!(
            PhiRedactor::redact_with("Postal V6Z 1Y6, bare v5z-1m9, bare M5V 3L9.", &exts),
            "[POSTAL], bare [LOCATION], bare [LOCATION]."
        );

        // Compact A1A1A1 STILL redacts when labeled with Postal/province/Address:.
        assert_eq!(
            PhiRedactor::redact_with("Postal: K1A0B1", &exts),
            "[POSTAL]"
        );
        assert_eq!(
            PhiRedactor::redact_with("Postal Code K1A0B1", &exts),
            "[POSTAL]"
        );
        assert_eq!(PhiRedactor::redact_with("ON K1A0B1", &exts), "[POSTAL]");
        assert_eq!(
            PhiRedactor::redact_with("Address: 123 Main St, Ottawa, K1A0B1", &exts),
            "[LOCATION]"
        );
    }

    #[test]
    fn audit_140_2_provider_and_clinician_diarized_utterances_are_preserved() {
        let exts = build_aggressive_extensions();

        let diarized_lines = [
            "Clinician: Start Metformin 500 mg PO BID.",
            "Provider: Continue Lisinopril 10 mg PO daily.",
            "Provider: Blood Pressure is 130/80 today.",
            "Provider: Good Morning, how are you feeling?",
            "Provider: How are you feeling today?",
            "Clinician: Take 500 mg PO BID and return if fever persists.",
        ];
        for line in diarized_lines {
            let out = PhiRedactor::redact_with(line, &exts);
            assert_eq!(out, line, "diarized line corrupted: `{line}`");
            assert!(!PhiRedactor::contains_phi_with(&out, &exts));
        }

        // Genuine provider headers with Dr., credential, or end-of-line name STILL redact.
        let provider_headers = [
            ("Provider: Dr. Sarah Chen", "[PROVIDER]"),
            (
                "Provider: Dr. Sarah Chen saw the patient.",
                "[PROVIDER] saw the patient.",
            ),
            ("Provider: Jane Doe, NP", "[PROVIDER]"),
            ("Clinician: Mark Vance, PA", "[PROVIDER]"),
            ("Provider: Sarah Chen", "[PROVIDER]"),
            (
                "Provider: Sarah Chen\nSubjective: Cough.",
                "[PROVIDER]\nSubjective: Cough.",
            ),
            ("Provider: SARAH CHEN", "[PROVIDER]"),
            ("Clinician: François Côté", "[PROVIDER]"),
        ];
        for (input, expected) in provider_headers {
            let out = PhiRedactor::redact_with(input, &exts);
            assert_eq!(out, expected, "header failed: `{input}`");
            assert!(!PhiRedactor::contains_phi_with(&out, &exts));
        }
    }

    #[test]
    fn audit_140_3_unicode_all_caps_curly_apostrophes_particles_streets_cities_and_multiline_address()
     {
        let exts = build_aggressive_extensions();

        let cases = [
            // Unicode / Canadian French names, facilities, cities
            ("Seen by Dr. François Côté.", "Seen by [PROVIDER]."),
            ("Consult François Côté, MD.", "Consult [PROVIDER]."),
            (
                "Follow up with Dr. Sarah Côté.",
                "Follow up with [PROVIDER].",
            ),
            (
                "Admitted to St. Jérôme Hospital.",
                "Admitted to [FACILITY].",
            ),
            (
                "Transferred to Hôpital Sainte-Justine.",
                "Transferred to [FACILITY].",
            ),
            ("Seen at Montréal General Hospital.", "Seen at [FACILITY]."),
            ("Lives in Montréal, QC.", "[LOCATION]."),
            ("City: Québec, QC", "[LOCATION]"),
            // ALL-CAPS under explicit titles, labels, authorities, suffixes
            ("DR. SARAH CHEN", "[PROVIDER]"),
            ("ATTENDING: SARAH CHEN, MD", "[PROVIDER]"),
            ("VANCOUVER GENERAL HOSPITAL", "[FACILITY]"),
            ("FRASER HEALTH", "[FACILITY]"),
            ("HÔPITAL SAINTE-JUSTINE", "[FACILITY]"),
            ("CLINIQUE SAINT-LAURENT", "[FACILITY]"),
            // Curly apostrophes (U+2019)
            (
                "Reviewed by Dr. O\u{2019}Connor.",
                "Reviewed by [PROVIDER].",
            ),
            (
                "Admitted to St. Paul\u{2019}s Hospital.",
                "Admitted to [FACILITY].",
            ),
            ("Lives in St. John\u{2019}s, NL.", "[LOCATION]."),
            // Particles, internal caps, St., hyphenated prefixes
            ("Seen by Dr. van der Berg.", "Seen by [PROVIDER]."),
            ("Seen by Dr. de Vries.", "Seen by [PROVIDER]."),
            ("Seen by Dr. FitzGerald.", "Seen by [PROVIDER]."),
            ("Seen by Dr. DuBois.", "Seen by [PROVIDER]."),
            ("Seen by Dr. St. Claire.", "Seen by [PROVIDER]."),
            ("Seen by Dr. Smith-O'Connor.", "Seen by [PROVIDER]."),
            ("Seen by Dr. Smith-O\u{2019}Connor.", "Seen by [PROVIDER]."),
            // Period-cities & hyphenated streets
            ("Lives in St. John's, NL.", "[LOCATION]."),
            ("123 Oak-Ridge Dr. Vancouver", "[ADDRESS] Vancouver"),
            ("123 Oak-Ridge Crescent", "[LOCATION]"),
            // Multiline Address: without eating subsequent clinical headings
            (
                "Address: 123 Main St\nApt 402\nVancouver, BC V6Z 1Y6\nSubjective:\nPatient reports cough.",
                "[LOCATION]\nSubjective:\nPatient reports cough.",
            ),
            (
                "Address: 123 Main St\nVancouver, BC\nPlan: Continue Metformin.",
                "[LOCATION]\nPlan: Continue Metformin.",
            ),
            (
                "Address: 123 Main St\nApt 402\nHistory: Hypertension.",
                "[LOCATION]\nHistory: Hypertension.",
            ),
        ];

        for (input, expected) in cases {
            let out = PhiRedactor::redact_with(input, &exts);
            assert_eq!(out, expected, "input: `{input}`");
            assert!(
                !PhiRedactor::contains_phi_with(&out, &exts),
                "residual PHI for `{input}` -> `{out}`"
            );
        }
    }

    #[test]
    fn audit_140_4_middle_initials_single_letter_surnames_and_utf8_char_count() {
        // Interior single-letter middle initials must NOT trigger ambiguous-surname exclusion.
        assert!(!names::has_ambiguous_bare_surname("Alice A. Smith"));
        assert!(!names::has_ambiguous_bare_surname("John I. Doe"));
        assert!(!names::contains_ambiguous_bare_surname(
            "Alice A. Smith",
            "Patient presents with a mild cough."
        ));
        assert!(!names::contains_ambiguous_bare_surname(
            "John I. Doe",
            "I reviewed the chart and will follow up."
        ));

        // Full name with period initial redacts cleanly.
        let ext = names::build_patient_name_extension("Alice A. Smith").unwrap();
        let out = PhiRedactor::redact_with("Alice A. Smith presents with a cough.", &[ext]);
        assert_eq!(out, "[PT_NAME] presents with a cough.");

        // Single-letter surname ("Alice A") must NOT trigger ambiguous bare-surname exclusion.
        assert!(!names::contains_ambiguous_bare_surname(
            "Alice A",
            "Patient presents with a mild cough."
        ));

        // Multi-byte single Unicode character surname ("Alice É") has 1 char, not 2 bytes;
        // Aggressive mode must skip bare "É".
        let agg_ext = names::build_patient_name_extension_aggressive("Alice É").unwrap();
        let out_unicode = PhiRedactor::redact_with("Alice presents; café É stays.", &[agg_ext]);
        assert_eq!(out_unicode, "[PT_NAME] presents; café É stays.");

        // Middle initial + genuine ambiguous surname ("Alice A. Brown") flags Brown, not "a".
        assert!(names::has_ambiguous_bare_surname("Alice A. Brown"));
        assert!(!names::contains_ambiguous_bare_surname(
            "Alice A. Brown",
            "Patient has a rash."
        ));
        assert!(names::contains_ambiguous_bare_surname(
            "Alice A. Brown",
            "Brown reports rash."
        ));
    }

    #[test]
    fn audit_140_6_combined_multi_name_extension_matches_shorter_full_name_first() {
        let names_list = ["Jane Marie Pemberton", "Jane Brown"];
        let ext = names::build_patient_names_extension(&names_list).unwrap();
        let out = PhiRedactor::redact_with(
            "Jane Brown presents with migraine. Jane Marie Pemberton previously seen.",
            std::slice::from_ref(&ext),
        );
        assert_eq!(
            out,
            "[PT_NAME] presents with migraine. [PT_NAME] previously seen."
        );
        assert!(!names::contains_ambiguous_bare_surname("Jane Brown", &out));
        assert!(!PhiRedactor::contains_phi_with(&out, &[ext]));
    }

    #[test]
    fn audit_140_7_aggressive_clinical_false_positives_and_json_address_stop() {
        let exts = build_aggressive_extensions();

        let preserved = [
            "Chest Radiograph, PA view shows clear lungs.",
            "Visual Acuity, OD 20/20.",
            "Calcium Carbonate, OD with meals.",
            "Born in Silver Spring, MD.",
            "Patient drinks Dr. Pepper daily.",
            "Seek Urgent Care immediately if chest pain worsens.",
            "Referred to Pain Clinic and Walk-In Clinic.",
            "Send refills to Local Pharmacy.",
            "Recent Hospital admission for pneumonia.",
            "Hospital: Denies recent admission.",
            "Issues to Address: hypertension, diabetes.",
        ];
        for text in preserved {
            let out = PhiRedactor::redact_with(text, &exts);
            assert_eq!(out, text, "clinical false positive on: `{text}`");
            assert!(!PhiRedactor::contains_phi_with(&out, &exts));
        }

        // Health Network in branch (b) redacts whole (including "Network").
        assert_eq!(
            PhiRedactor::redact_with("Referred via Horizon Health Network.", &exts),
            "Referred via [FACILITY]."
        );
        assert_eq!(
            PhiRedactor::redact_with("Referred via Vitalité Health Network.", &exts),
            "Referred via [FACILITY]."
        );

        // JSON context Address: stops at closing quote without eating subsequent JSON keys.
        let json_ctx =
            r#"{"context":"Address: 123 Main St, Vancouver","medications":["Metformin"]}"#;
        let out_json = PhiRedactor::redact_with(json_ctx, &exts);
        assert_eq!(
            out_json,
            r#"{"context":"[LOCATION]","medications":["Metformin"]}"#
        );
        assert!(!PhiRedactor::contains_phi_with(&out_json, &exts));
    }

    #[test]
    fn audit_140_8_pt_name_never_overwrites_earlier_placeholders() {
        let dt = datetime::build_datetime_extension();

        // "David Sin" + [SIN]
        for agg in [false, true] {
            let pt = if agg {
                names::build_patient_name_extension_aggressive("David Sin").unwrap()
            } else {
                names::build_patient_name_extension("David Sin").unwrap()
            };
            let exts = [dt.clone(), pt];
            let out = PhiRedactor::redact_with("Patient David Sin, SIN: 130-692-544.", &exts);
            assert_eq!(out, "Patient [PT_NAME], [SIN].", "agg={agg}");
            assert!(!out.contains("[[PT_NAME]]"), "placeholder corrupted: {out}");
            assert!(!PhiRedactor::contains_phi_with(&out, &exts));
        }

        // "Kenji Date" + [DATE]
        for agg in [false, true] {
            let pt = if agg {
                names::build_patient_name_extension_aggressive("Kenji Date").unwrap()
            } else {
                names::build_patient_name_extension("Kenji Date").unwrap()
            };
            let exts = [dt.clone(), pt];
            let out = PhiRedactor::redact_with("Kenji Date seen on 2026-05-11.", &exts);
            assert_eq!(out, "[PT_NAME] seen on [DATE].", "agg={agg}");
            assert!(!out.contains("[[PT_NAME]]"), "placeholder corrupted: {out}");
            assert!(!PhiRedactor::contains_phi_with(&out, &exts));
        }
    }

    #[test]
    fn audit_140_9_labeled_phn_and_sin_accept_colon_before_hash() {
        for sample in [
            "PHN: #9123 456 789",
            "PHN:#9123456789",
            "CareCard: #9698 658 215",
        ] {
            let out = PhiRedactor::redact(sample);
            assert_eq!(out, "[PHN]", "failed for `{sample}`");
            assert!(!PhiRedactor::contains_phi(&out));
        }
        for sample in [
            "SIN: #130-692-545",
            "SIN:#130692545",
            "S.I.N.: #912-345-675",
        ] {
            let out = PhiRedactor::redact(sample);
            assert_eq!(out, "[SIN]", "failed for `{sample}`");
            assert!(!PhiRedactor::contains_phi(&out));
        }
    }
}
