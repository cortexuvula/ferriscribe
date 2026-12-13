//! Unified offline ICD diagnostic code catalogs (ICD-9 BC MSP, ICD-10-CM,
//! and WHO ICD-11 MMS).
//!
//! Each classification catalog is embedded at compile time and loaded lazily
//! via its own [`LazyLock`] so unused code systems consume zero runtime RAM:
//! - **ICD-9 (BC MSP):** existing `crates/core/icd9_codes.json` (7,122 codes).
//! - **ICD-10-CM (US CDC/CMS FY2026, Public Domain):** gzipped JSON at
//!   `crates/core/data/icd10cm_codes.json.gz` (~74,719 billable codes).
//! - **ICD-11 MMS (WHO 2025-01, CC BY-ND 3.0 IGO):** gzipped JSON at
//!   `crates/core/data/icd11_mms_codes.json.gz` (~35,339 entries: stem codes +
//!   Chapter X extension codes, preserving unmodified official WHO titles and
//!   official WHO Foundation/Linearization URIs per WHO ICD-11 License
//!   §§1.2.2(c)–1.2.4).
//!
//! Official source descriptions in [`IcdEntry::description`] are stored
//! verbatim. Application-derived parent-qualified display text (for terse
//! hierarchical child fragments) is computed separately and exposed via
//! [`IcdCatalog::qualified_description`] / [`IcdValidationResult::display_description`]
//! so official classification titles are never altered.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::sync::{LazyLock, OnceLock};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};

use crate::icd9::{self, Icd9Entry};

const ICD9_JSON: &str = include_str!("../../icd9_codes.json");
const ICD10_JSON_GZ: &[u8] = include_bytes!("../../data/icd10cm_codes.json.gz");
const ICD11_JSON_GZ: &[u8] = include_bytes!("../../data/icd11_mms_codes.json.gz");

/// Supported offline ICD code systems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IcdCodeSystem {
    Icd9,
    Icd10,
    Icd11,
}

impl IcdCodeSystem {
    /// Wire/storage identifier matching `IcdKind` / `IcdVersion` naming.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Icd9 => "icd9",
            Self::Icd10 => "icd10",
            Self::Icd11 => "icd11",
        }
    }

    /// Human-readable standard label.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Icd9 => "ICD-9 (BC MSP)",
            Self::Icd10 => "ICD-10 (ICD-10-CM)",
            Self::Icd11 => "ICD-11 (WHO MMS)",
        }
    }
}

/// Source attribution metadata embedded inside bundled catalog files.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct IcdCatalogMetadata {
    #[serde(default)]
    pub system: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub release: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub source_sha256: String,
    #[serde(default)]
    pub count: usize,
}

/// A single diagnostic code entry from any bundled ICD catalog.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct IcdEntry {
    /// Official code string (uppercase, e.g. `"401.9"`, `"U07.1"`, `"BA41.0"`, `"XA7RE3"`).
    pub code: String,
    /// Unmodified official description / title from the authoritative source.
    pub description: String,
    /// Chapter or diagnostic group label.
    #[serde(default)]
    pub category: String,
    /// Official WHO Foundation/Linearization URI (present for every ICD-11 entry
    /// per WHO ICD-11 License §1.2.2(c); `None` for ICD-9/ICD-10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// True for WHO ICD-11 Chapter X extension codes (`X...`). Extension codes
    /// may only appear after `&` in a postcoordinated cluster, never as a
    /// standalone diagnosis or cluster root.
    #[serde(default)]
    pub is_extension: bool,
}

impl From<&Icd9Entry> for IcdEntry {
    fn from(value: &Icd9Entry) -> Self {
        Self {
            code: value.code.clone(),
            description: value.description.clone(),
            category: value.category.clone(),
            uri: None,
            is_extension: false,
        }
    }
}

impl From<Icd9Entry> for IcdEntry {
    fn from(value: Icd9Entry) -> Self {
        Self {
            code: value.code,
            description: value.description,
            category: value.category,
            uri: None,
            is_extension: false,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CatalogFile {
    #[serde(default)]
    metadata: Option<IcdCatalogMetadata>,
    codes: Vec<IcdEntry>,
}

/// Result of validating one code (or ICD-11 postcoordinated cluster) against an
/// offline bundled catalog.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IcdValidationResult {
    /// Original code string passed by caller.
    pub code: String,
    /// Canonical normalized code string (trimmed, uppercased, dot-normalized for ICD-10).
    pub normalized_code: String,
    /// Code system validated against.
    pub kind: IcdCodeSystem,
    /// True if the code (or every stem & extension in an ICD-11 cluster) exists
    /// in the authoritative bundled catalog in a valid grammatical position.
    pub valid: bool,
    /// Unmodified official description from the authoritative source (for an
    /// ICD-11 cluster, the primary stem's official title).
    pub official_description: Option<String>,
    /// Application-derived display description (parent-qualified for terse
    /// child fragments or composed component titles for ICD-11 clusters).
    /// Clearly distinct from `official_description` per WHO License §1.2.4.
    pub display_description: Option<String>,
    /// Official WHO URI (present for valid ICD-11 codes/clusters per WHO §1.2.2(c)).
    pub uri: Option<String>,
}

/// Search index structures built lazily on first candidate-selection / search
/// request so validation-only workloads pay zero indexing memory or CPU.
struct SearchIndex {
    desc_token_sets: Vec<HashSet<String>>,
    token_index: HashMap<String, Vec<usize>>,
}

/// An offline, in-memory ICD catalog with O(1) code lookup and a lazily-built
/// inverted search index.
pub struct IcdCatalog {
    system: IcdCodeSystem,
    metadata: Option<IcdCatalogMetadata>,
    entries: Vec<IcdEntry>,
    code_set: BTreeSet<String>,
    code_to_idx: HashMap<String, usize>,
    qualified_descriptions: Vec<String>,
    search_index: OnceLock<SearchIndex>,
}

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

fn compute_qualified_description(
    code: &str,
    raw_desc: &str,
    entries: &[IcdEntry],
    code_to_idx: &HashMap<String, usize>,
) -> String {
    let Some((parent_code, _)) = code.split_once('.') else {
        return raw_desc.to_string();
    };
    let Some(&parent_idx) = code_to_idx.get(parent_code) else {
        return raw_desc.to_string();
    };
    let parent_desc = entries[parent_idx].description.trim();
    let child_desc = raw_desc.trim();
    if parent_desc.is_empty() || child_desc.is_empty() {
        return raw_desc.to_string();
    }
    let parent_upper = parent_desc.to_ascii_uppercase();
    let child_upper = child_desc.to_ascii_uppercase();
    if child_upper.starts_with(&parent_upper) {
        return child_desc.to_string();
    }
    if let Some(parent_first) = parent_upper.split_whitespace().next() {
        let parent_stem = parent_first.trim_end_matches([',', ';', ':']);
        let mut child_words = child_upper.split_whitespace();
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

fn enrich_with_synonyms(tokens: &mut HashSet<String>, desc_lower: &str) {
    const SYNONYM_RULES: &[(&str, &[&str])] = &[
        ("cervical", &["neck"]),
        ("cervicalgia", &["neck", "pain"]),
        ("neck", &["cervical"]),
        ("lumbar", &["back", "lower"]),
        ("lumbago", &["back", "lower", "pain"]),
        ("backache", &["back", "pain"]),
        ("thoracic", &["chest", "spine"]),
        ("hypertension", &["blood", "pressure", "high"]),
        ("myocardial", &["heart"]),
        ("cardiac", &["heart"]),
        ("hyperlipidemia", &["cholesterol", "lipid"]),
        (
            "hyperlipidaemia",
            &["cholesterol", "lipid", "hyperlipidemia"],
        ),
        (
            "hypercholesterolaemia",
            &["cholesterol", "hypercholesterolemia", "lipid"],
        ),
        (
            "hyperlipoproteinaemia",
            &["cholesterol", "hyperlipidemia", "lipid"],
        ),
        ("diabetes", &["diabetic", "glucose", "blood", "sugar"]),
        ("bronchitis", &["cough", "respiratory"]),
        ("asthma", &["wheeze", "respiratory", "breathing"]),
        ("sinusitis", &["sinus", "nasal"]),
        ("pharyngitis", &["throat"]),
        ("nasopharyngitis", &["cold", "nasal", "throat"]),
        ("esophagitis", &["heartburn", "reflux"]),
        ("oesophagitis", &["heartburn", "reflux", "esophagitis"]),
        ("oesophageal", &["esophageal", "reflux", "heartburn"]),
        ("gastritis", &["stomach"]),
        ("headache", &["cephalgia", "head"]),
        ("migraine", &["headache", "head"]),
        ("arthros", &["joint", "arthritis"]),
        ("osteoarthritis", &["joint", "arthritis"]),
        ("arthropath", &["joint"]),
        ("sprain", &["sprain", "strain", "injury"]),
        ("cystitis", &["bladder", "urinary"]),
        ("nephropath", &["kidney"]),
        ("dermatitis", &["skin", "rash"]),
        ("eczema", &["skin", "rash"]),
        ("depressive", &["depression"]),
        ("anxiety", &["anxious", "worry"]),
        ("generalised", &["generalized"]),
        ("anaemia", &["anemia"]),
        ("ischaemic", &["ischemic"]),
        ("diarrhoea", &["diarrhea"]),
    ];

    for (trigger, synonyms) in SYNONYM_RULES {
        if desc_lower.contains(trigger) {
            for &syn in *synonyms {
                tokens.insert(syn.to_string());
            }
        }
    }
}

impl IcdCatalog {
    fn from_file(system: IcdCodeSystem, file: CatalogFile) -> Self {
        let entries = file.codes;
        let code_set: BTreeSet<String> = entries.iter().map(|e| e.code.clone()).collect();
        let code_to_idx: HashMap<String, usize> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.code.clone(), i))
            .collect();
        let qualified_descriptions = if system == IcdCodeSystem::Icd10 {
            // CDC ICD-10-CM long descriptions are already self-contained.
            entries.iter().map(|e| e.description.clone()).collect()
        } else {
            entries
                .iter()
                .map(|e| {
                    compute_qualified_description(&e.code, &e.description, &entries, &code_to_idx)
                })
                .collect()
        };

        Self {
            system,
            metadata: file.metadata,
            entries,
            code_set,
            code_to_idx,
            qualified_descriptions,
            search_index: OnceLock::new(),
        }
    }

    fn from_json_str(system: IcdCodeSystem, raw: &str) -> Self {
        let file: CatalogFile = serde_json::from_str(raw)
            .unwrap_or_else(|e| panic!("bundled {:?} catalog JSON must parse: {e}", system));
        Self::from_file(system, file)
    }

    fn from_gzip_bytes(system: IcdCodeSystem, gz_bytes: &[u8]) -> Self {
        let mut decoder = GzDecoder::new(gz_bytes);
        let mut json = String::new();
        decoder
            .read_to_string(&mut json)
            .unwrap_or_else(|e| panic!("bundled {:?} catalog gzip must decompress: {e}", system));
        Self::from_json_str(system, &json)
    }

    fn search_index(&self) -> &SearchIndex {
        self.search_index.get_or_init(|| {
            let desc_token_sets: Vec<HashSet<String>> = self
                .qualified_descriptions
                .iter()
                .map(|desc| {
                    let mut tokens = icd9::tokenize_desc(desc);
                    let desc_lower = desc.to_lowercase();
                    enrich_with_synonyms(&mut tokens, &desc_lower);
                    tokens
                })
                .collect();
            let mut token_index: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, tokens) in desc_token_sets.iter().enumerate() {
                for token in tokens {
                    token_index.entry(token.clone()).or_default().push(i);
                }
            }
            SearchIndex {
                desc_token_sets,
                token_index,
            }
        })
    }

    /// Which code system this catalog represents.
    pub fn system(&self) -> IcdCodeSystem {
        self.system
    }

    /// Source attribution / release metadata from the bundled archive.
    pub fn metadata(&self) -> Option<&IcdCatalogMetadata> {
        self.metadata.as_ref()
    }

    /// All entries in canonical order.
    pub fn entries(&self) -> &[IcdEntry] {
        &self.entries
    }

    /// Sorted set of all bare codes in this catalog.
    pub fn code_set(&self) -> &BTreeSet<String> {
        &self.code_set
    }

    /// O(1) code → index map.
    pub fn code_to_idx(&self) -> &HashMap<String, usize> {
        &self.code_to_idx
    }

    /// Parallel slice of application-derived parent-qualified display descriptions.
    pub fn qualified_descriptions(&self) -> &[String] {
        &self.qualified_descriptions
    }

    /// Parallel slice of pre-tokenized description token sets (built lazily).
    pub fn desc_token_sets(&self) -> &[HashSet<String>] {
        &self.search_index().desc_token_sets
    }

    /// Inverted index: lowercased token → entry indices (built lazily).
    pub fn token_index(&self) -> &HashMap<String, Vec<usize>> {
        &self.search_index().token_index
    }

    /// O(1) case-insensitive lookup with system-specific normalization
    /// (ICD-9 zero-pad, ICD-10 dotless-to-dotted insertion).
    pub fn find_by_code(&self, code: &str) -> Option<&IcdEntry> {
        for form in normalized_forms(self.system, code) {
            if let Some(&idx) = self.code_to_idx.get(&form) {
                return self.entries.get(idx);
            }
        }
        None
    }

    /// Returns the application-derived parent-qualified display description for
    /// `code`, or `None` if not in this catalog.
    pub fn qualified_description(&self, code: &str) -> Option<&str> {
        for form in normalized_forms(self.system, code) {
            if let Some(&idx) = self.code_to_idx.get(&form) {
                return self.qualified_descriptions.get(idx).map(String::as_str);
            }
        }
        None
    }

    /// Returns the parent-qualified description for `entry` when it matches a
    /// bundled catalog entry verbatim, or borrows `entry.description` otherwise.
    pub fn qualified_description_for<'a>(&'a self, entry: &'a IcdEntry) -> Cow<'a, str> {
        let trimmed = entry.code.trim();
        let idx = self
            .code_to_idx
            .get(trimmed)
            .or_else(|| self.code_to_idx.get(&trimmed.to_ascii_uppercase()));
        if let Some(&i) = idx
            && self.entries[i].description == entry.description
        {
            return Cow::Borrowed(self.qualified_descriptions[i].as_str());
        }
        Cow::Borrowed(entry.description.as_str())
    }
}

static ICD9_CATALOG: LazyLock<IcdCatalog> =
    LazyLock::new(|| IcdCatalog::from_json_str(IcdCodeSystem::Icd9, ICD9_JSON));
static ICD10_CATALOG: LazyLock<IcdCatalog> =
    LazyLock::new(|| IcdCatalog::from_gzip_bytes(IcdCodeSystem::Icd10, ICD10_JSON_GZ));
static ICD11_CATALOG: LazyLock<IcdCatalog> =
    LazyLock::new(|| IcdCatalog::from_gzip_bytes(IcdCodeSystem::Icd11, ICD11_JSON_GZ));

/// Access the lazily-initialized offline catalog for `system`.
pub fn catalog(system: IcdCodeSystem) -> &'static IcdCatalog {
    match system {
        IcdCodeSystem::Icd9 => &ICD9_CATALOG,
        IcdCodeSystem::Icd10 => &ICD10_CATALOG,
        IcdCodeSystem::Icd11 => &ICD11_CATALOG,
    }
}

/// Convenience lookup across any bundled catalog.
pub fn find_by_code(system: IcdCodeSystem, code: &str) -> Option<&'static IcdEntry> {
    catalog(system).find_by_code(code)
}

/// Convenience parent-qualified display description across any bundled catalog.
pub fn qualified_description(system: IcdCodeSystem, code: &str) -> Option<&'static str> {
    catalog(system).qualified_description(code)
}

// ---------------------------------------------------------------------------
// Strict Shared Grammars & Normalization (ICD-9, ICD-10-CM, WHO ICD-11 MMS)
// ---------------------------------------------------------------------------

fn is_icd11_letter(b: u8) -> bool {
    b.is_ascii_uppercase() && b != b'I' && b != b'O'
}

fn is_icd11_alnum(b: u8) -> bool {
    b.is_ascii_digit() || is_icd11_letter(b)
}

/// Validate canonical ICD-10-CM code syntax (trimmed, uppercase).
///
/// Matches 3–7 character CDC/CMS FY2026 ICD-10-CM codes including Chapter U
/// (`U07.1`), 7th-character encounter extensions (`S06.0X1A`), and FY2026 `QA0`
/// neurodevelopmental codes: `^[A-Z](?:[0-9][0-9A-Z]|A[0-9])(?:\.[0-9A-Z]{1,4})?$`.
pub fn is_valid_icd10_syntax(code: &str) -> bool {
    let s = code.trim().to_ascii_uppercase();
    let bytes = s.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    if !bytes[0].is_ascii_uppercase() {
        return false;
    }
    let valid_head = (bytes[1].is_ascii_digit() && bytes[2].is_ascii_alphanumeric())
        || (bytes[1] == b'A' && bytes[2].is_ascii_digit());
    if !valid_head {
        return false;
    }
    if bytes.len() == 3 {
        return true;
    }
    if bytes[3] != b'.' {
        return false;
    }
    let tail = &bytes[4..];
    (1..=4).contains(&tail.len()) && tail.iter().all(|b| b.is_ascii_alphanumeric())
}

/// Normalize an ICD-10-CM code: trim, uppercase, and insert `.` after char 3
/// when a 4–7 character dotless form is given (e.g. `"s060x1a"` → `"S06.0X1A"`).
pub fn normalize_icd10_code(code: &str) -> String {
    let upper = code.trim().to_ascii_uppercase();
    let bytes = upper.as_bytes();
    if (4..=7).contains(&bytes.len())
        && !upper.contains('.')
        && bytes[0].is_ascii_uppercase()
        && ((bytes[1].is_ascii_digit() && bytes[2].is_ascii_alphanumeric())
            || (bytes[1] == b'A' && bytes[2].is_ascii_digit()))
        && bytes[3..].iter().all(|b| b.is_ascii_alphanumeric())
    {
        return format!("{}.{}", &upper[..3], &upper[3..]);
    }
    upper
}

/// Validate a single WHO ICD-11 MMS stem code (no `I` or `O` anywhere, char 1
/// excludes Chapter `X`, char 2 is a letter, char 3 is a digit, char 4 is
/// alnum, optional `.` + 1–2 alnum sub-classification).
///
/// Exact grammar: `^[1-9A-HJ-NP-WYZ][A-HJ-NP-Z][0-9][0-9A-HJ-NP-Z](?:\.[0-9A-HJ-NP-Z]{1,2})?$`.
pub fn is_valid_icd11_stem_syntax(code: &str) -> bool {
    let s = code.trim().to_ascii_uppercase();
    let (base, sub) = match s.split_once('.') {
        Some((b, rest)) => (b, Some(rest)),
        None => (s.as_str(), None),
    };
    let b = base.as_bytes();
    if b.len() != 4 {
        return false;
    }
    let c0_ok = (b'1'..=b'9').contains(&b[0]) || (is_icd11_letter(b[0]) && b[0] != b'X');
    let c1_ok = is_icd11_letter(b[1]);
    let c2_ok = b[2].is_ascii_digit();
    let c3_ok = is_icd11_alnum(b[3]);
    if !(c0_ok && c1_ok && c2_ok && c3_ok) {
        return false;
    }
    match sub {
        None => true,
        Some(rest) => {
            let rb = rest.as_bytes();
            (1..=2).contains(&rb.len()) && rb.iter().all(|&c| is_icd11_alnum(c))
        }
    }
}

/// Validate a single WHO ICD-11 Chapter X extension code (`X` + 3–6 alnum
/// excluding `I`/`O`, optional `.` + alnum sub-classification).
///
/// Exact grammar: `^X[0-9A-HJ-NP-Z]{3,6}(?:\.[0-9A-HJ-NP-Z]+)?$`.
pub fn is_valid_icd11_extension_syntax(code: &str) -> bool {
    let s = code.trim().to_ascii_uppercase();
    let (base, sub) = match s.split_once('.') {
        Some((b, rest)) => (b, Some(rest)),
        None => (s.as_str(), None),
    };
    let b = base.as_bytes();
    if !(4..=7).contains(&b.len()) || b[0] != b'X' {
        return false;
    }
    if !b[1..].iter().all(|&c| is_icd11_alnum(c)) {
        return false;
    }
    match sub {
        None => true,
        Some(rest) => {
            let rb = rest.as_bytes();
            !rb.is_empty() && rb.iter().all(|&c| is_icd11_alnum(c))
        }
    }
}

/// Validate a WHO ICD-11 stem code or postcoordination cluster:
/// `Cluster := StemExpr ("/" StemExpr)*`, `StemExpr := StemCode ("&" ExtensionCode)*`.
///
/// Rejects empty components (`BA00&`, `/BA00`, `BA00//5A11`, `BA00&&XK9K`),
/// misplaced extension codes (`XK9K`, `XK9K&BA00`, `BA00/XK9K`), stem codes
/// after `&` (`BA00&5A11`), forbidden `I`/`O` in any position, and letters in
/// stem position 3.
pub fn is_valid_icd11_cluster_syntax(code: &str) -> bool {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Whitespace inside a cluster token is malformed.
    if trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    for branch in trimmed.split('/') {
        if branch.is_empty() {
            return false;
        }
        let mut parts = branch.split('&');
        let Some(stem) = parts.next() else {
            return false;
        };
        if !is_valid_icd11_stem_syntax(stem) {
            return false;
        }
        for ext in parts {
            if !is_valid_icd11_extension_syntax(ext) {
                return false;
            }
        }
    }
    true
}

/// Normalize a raw code into candidate lookup forms for `system`.
pub fn normalized_forms(system: IcdCodeSystem, code: &str) -> Vec<String> {
    match system {
        IcdCodeSystem::Icd9 => icd9::normalized_forms(code),
        IcdCodeSystem::Icd10 => {
            let upper = code.trim().to_ascii_uppercase();
            let dotted = normalize_icd10_code(&upper);
            if dotted != upper {
                vec![dotted, upper]
            } else {
                vec![upper]
            }
        }
        IcdCodeSystem::Icd11 => vec![code.trim().to_ascii_uppercase()],
    }
}

/// Validate a single code (or ICD-11 postcoordinated cluster) against the
/// bundled offline catalog for `system`.
pub fn validate_code(system: IcdCodeSystem, raw_code: &str) -> IcdValidationResult {
    let trimmed = raw_code.trim();
    match system {
        IcdCodeSystem::Icd9 => {
            let forms = normalized_forms(IcdCodeSystem::Icd9, trimmed);
            let cat = catalog(IcdCodeSystem::Icd9);
            for form in &forms {
                if let Some(&idx) = cat.code_to_idx.get(form) {
                    let entry = &cat.entries[idx];
                    return IcdValidationResult {
                        code: raw_code.to_string(),
                        normalized_code: entry.code.clone(),
                        kind: IcdCodeSystem::Icd9,
                        valid: true,
                        official_description: Some(entry.description.clone()),
                        display_description: Some(cat.qualified_descriptions[idx].clone()),
                        uri: None,
                    };
                }
            }
            IcdValidationResult {
                code: raw_code.to_string(),
                normalized_code: forms.into_iter().next().unwrap_or_default(),
                kind: IcdCodeSystem::Icd9,
                valid: false,
                official_description: None,
                display_description: None,
                uri: None,
            }
        }
        IcdCodeSystem::Icd10 => {
            let normalized = normalize_icd10_code(trimmed);
            let cat = catalog(IcdCodeSystem::Icd10);
            if let Some(&idx) = cat.code_to_idx.get(&normalized) {
                let entry = &cat.entries[idx];
                IcdValidationResult {
                    code: raw_code.to_string(),
                    normalized_code: entry.code.clone(),
                    kind: IcdCodeSystem::Icd10,
                    valid: true,
                    official_description: Some(entry.description.clone()),
                    display_description: Some(cat.qualified_descriptions[idx].clone()),
                    uri: None,
                }
            } else {
                IcdValidationResult {
                    code: raw_code.to_string(),
                    normalized_code: normalized,
                    kind: IcdCodeSystem::Icd10,
                    valid: false,
                    official_description: None,
                    display_description: None,
                    uri: None,
                }
            }
        }
        IcdCodeSystem::Icd11 => {
            let normalized = trimmed.to_ascii_uppercase();
            if !is_valid_icd11_cluster_syntax(&normalized) {
                return IcdValidationResult {
                    code: raw_code.to_string(),
                    normalized_code: normalized,
                    kind: IcdCodeSystem::Icd11,
                    valid: false,
                    official_description: None,
                    display_description: None,
                    uri: None,
                };
            }
            let cat = catalog(IcdCodeSystem::Icd11);
            let mut primary_official: Option<String> = None;
            let mut primary_uri: Option<String> = None;
            let mut display_parts: Vec<String> = Vec::new();
            let mut is_cluster = false;

            for (branch_idx, branch) in normalized.split('/').enumerate() {
                if branch_idx > 0 {
                    is_cluster = true;
                }
                for (part_idx, part) in branch.split('&').enumerate() {
                    if part_idx > 0 {
                        is_cluster = true;
                    }
                    let Some(&idx) = cat.code_to_idx.get(part) else {
                        return IcdValidationResult {
                            code: raw_code.to_string(),
                            normalized_code: normalized,
                            kind: IcdCodeSystem::Icd11,
                            valid: false,
                            official_description: None,
                            display_description: None,
                            uri: None,
                        };
                    };
                    let entry = &cat.entries[idx];
                    // Stem position requires !is_extension; `&` position requires is_extension.
                    if (part_idx == 0 && entry.is_extension)
                        || (part_idx > 0 && !entry.is_extension)
                    {
                        return IcdValidationResult {
                            code: raw_code.to_string(),
                            normalized_code: normalized,
                            kind: IcdCodeSystem::Icd11,
                            valid: false,
                            official_description: None,
                            display_description: None,
                            uri: None,
                        };
                    }
                    if branch_idx == 0 && part_idx == 0 {
                        primary_official = Some(entry.description.clone());
                        primary_uri = entry.uri.clone();
                    }
                    display_parts.push(cat.qualified_descriptions[idx].clone());
                }
            }

            let display_description = if is_cluster {
                Some(display_parts.join("; "))
            } else {
                display_parts.into_iter().next()
            };

            IcdValidationResult {
                code: raw_code.to_string(),
                normalized_code: normalized,
                kind: IcdCodeSystem::Icd11,
                valid: true,
                official_description: primary_official,
                display_description,
                uri: primary_uri,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── U1 integration tests against real pinned bundled catalogs ─────────

    #[test]
    fn loads_all_three_bundled_catalogs_with_expected_scale_and_metadata() {
        let c9 = catalog(IcdCodeSystem::Icd9);
        assert_eq!(c9.entries().len(), 7122);
        assert_eq!(c9.code_set().len(), 7122);

        let c10 = catalog(IcdCodeSystem::Icd10);
        assert!(
            c10.entries().len() > 70_000,
            "expected FY2026 ICD-10-CM >70k billable codes, got {}",
            c10.entries().len()
        );
        let m10 = c10.metadata().expect("ICD-10 metadata present");
        assert_eq!(m10.system, "icd10");
        assert!(m10.license.contains("Public Domain"));
        assert!(!m10.source_sha256.is_empty());

        let c11 = catalog(IcdCodeSystem::Icd11);
        assert!(
            c11.entries().len() > 30_000,
            "expected WHO ICD-11 MMS >30k entries, got {}",
            c11.entries().len()
        );
        let m11 = c11.metadata().expect("ICD-11 metadata present");
        assert_eq!(m11.system, "icd11");
        assert!(m11.license.contains("CC BY-ND 3.0 IGO"));
        assert!(!m11.source_sha256.is_empty());

        // WHO License §1.2.2(c): every single ICD-11 entry must retain its official URI.
        assert!(
            c11.entries()
                .iter()
                .all(|e| e.uri.as_deref().is_some_and(|u| u.starts_with("http"))),
            "every WHO ICD-11 entry must carry an official WHO URI"
        );
    }

    #[test]
    fn icd9_and_icd10_and_icd11_real_lookups_and_normalization() {
        // ICD-9 (BC MSP)
        let r9 = validate_code(IcdCodeSystem::Icd9, "401.9");
        assert!(r9.valid);
        assert_eq!(
            r9.official_description.as_deref(),
            Some("NOT SPECIFIED AS MALIGNANT OR BENIGN")
        );
        assert_eq!(
            r9.display_description.as_deref(),
            Some("ESSENTIAL HYPERTENSION: NOT SPECIFIED AS MALIGNANT OR BENIGN")
        );
        assert!(validate_code(IcdCodeSystem::Icd9, "1.0").valid);
        assert!(validate_code(IcdCodeSystem::Icd9, "v70.0").valid);

        // ICD-10-CM (including U07.1, 7th-char S06.0X1A, and dotless S060X1A)
        let u07 = validate_code(IcdCodeSystem::Icd10, "U07.1");
        assert!(u07.valid, "U07.1 must be valid in ICD-10-CM");
        assert_eq!(u07.official_description.as_deref(), Some("COVID-19"));

        let i10 = validate_code(IcdCodeSystem::Icd10, "i10");
        assert!(i10.valid);
        assert_eq!(i10.normalized_code, "I10");

        let e11 = validate_code(IcdCodeSystem::Icd10, "E11.9");
        assert!(e11.valid);

        let dotless = validate_code(IcdCodeSystem::Icd10, "s060x1a");
        assert!(dotless.valid, "dotless S060X1A must normalize to S06.0X1A");
        assert_eq!(dotless.normalized_code, "S06.0X1A");

        // FY2026 QA0 neurodevelopmental code
        assert!(validate_code(IcdCodeSystem::Icd10, "QA0.0101").valid);

        // Non-billable / fabricated ICD-10 rejected
        assert!(!validate_code(IcdCodeSystem::Icd10, "Z99.999").valid);

        // WHO ICD-11 MMS (1A00 cholera, 5A11 T2DM, BA00 HTN, BA41.0 STEMI)
        let cholera = validate_code(IcdCodeSystem::Icd11, "1A00");
        assert!(cholera.valid, "1A00 cholera must be valid in ICD-11 MMS");
        assert_eq!(cholera.official_description.as_deref(), Some("Cholera"));
        assert!(
            cholera
                .uri
                .as_deref()
                .is_some_and(|u| u.starts_with("http://id.who.int/icd/")),
            "ICD-11 validation must preserve official WHO URI: {:?}",
            cholera.uri
        );

        let t2dm = validate_code(IcdCodeSystem::Icd11, "5a11");
        assert!(t2dm.valid);
        assert_eq!(t2dm.normalized_code, "5A11");

        let htn = validate_code(IcdCodeSystem::Icd11, "BA00");
        assert!(htn.valid);
        assert_eq!(
            htn.official_description.as_deref(),
            Some("Essential hypertension")
        );
    }

    #[test]
    fn icd11_postcoordinated_clusters_validate_stems_and_extensions_strictly() {
        // Real WHO cluster example: STEMI of anterior wall & LAD
        let stemi = validate_code(IcdCodeSystem::Icd11, "BA41.0&XA7RE3&XA7NQ7");
        assert!(stemi.valid, "BA41.0&XA7RE3&XA7NQ7 must validate");
        assert_eq!(
            stemi.official_description.as_deref(),
            Some("Acute ST elevation myocardial infarction")
        );
        assert!(
            stemi
                .display_description
                .as_deref()
                .is_some_and(|d| d.contains("Anterior wall of heart")
                    && d.contains("Left anterior descending coronary artery")),
            "cluster display description should compose component titles: {:?}",
            stemi.display_description
        );
        assert!(stemi.uri.is_some());

        // Stem + extension (laterality)
        assert!(validate_code(IcdCodeSystem::Icd11, "BA00&XK9K").valid);
        // Stem + microbiology extension XN6P4 (E. coli)
        assert!(validate_code(IcdCodeSystem::Icd11, "GC08.Z&XN6P4").valid);
        // Stem / Stem cluster
        assert!(validate_code(IcdCodeSystem::Icd11, "5A11/BA00").valid);
        // Multi-stem + extension cluster
        assert!(validate_code(IcdCodeSystem::Icd11, "BA41.0&XA7RE3/5A11&XK9K").valid);

        // Invalid clusters must be rejected
        for invalid in [
            "BA41.0&NOTANEXT",
            "XK9K",       // standalone extension code is not a diagnosis
            "XK9K&BA00",  // misplaced extension at cluster root
            "BA00/XK9K",  // misplaced extension after '/'
            "BA00&5A11",  // stem code placed after '&'
            "BA00&",      // trailing empty component
            "/BA00",      // leading empty branch
            "BA00//5A11", // empty middle branch
            "BA00&&XK9K", // empty extension component
            "1I00",       // forbidden letter I
            "BA0O",       // forbidden letter O
            "BA00&XI9K",  // forbidden letter I in extension
            "BAA0",       // letter in stem position 3
        ] {
            assert!(
                !validate_code(IcdCodeSystem::Icd11, invalid).valid,
                "invalid ICD-11 cluster '{invalid}' must be rejected"
            );
        }
    }

    #[test]
    fn grammar_helpers_match_every_bundled_icd10_and_icd11_code() {
        let c10 = catalog(IcdCodeSystem::Icd10);
        for entry in c10.entries() {
            assert!(
                is_valid_icd10_syntax(&entry.code),
                "bundled ICD-10-CM code '{}' failed syntax check",
                entry.code
            );
        }

        let c11 = catalog(IcdCodeSystem::Icd11);
        for entry in c11.entries() {
            if entry.is_extension {
                assert!(
                    is_valid_icd11_extension_syntax(&entry.code),
                    "bundled ICD-11 extension '{}' failed syntax check",
                    entry.code
                );
            } else {
                assert!(
                    is_valid_icd11_stem_syntax(&entry.code),
                    "bundled ICD-11 stem '{}' failed syntax check",
                    entry.code
                );
            }
        }
    }

    #[test]
    fn lazy_token_index_finds_icd10_and_icd11_conditions() {
        let c10 = catalog(IcdCodeSystem::Icd10);
        let htn_idx = *c10.code_to_idx().get("I10").expect("I10 index");
        assert!(
            c10.token_index()
                .get("hypertension")
                .is_some_and(|v| v.contains(&htn_idx))
        );

        let c11 = catalog(IcdCodeSystem::Icd11);
        let ba00_idx = *c11.code_to_idx().get("BA00").expect("BA00 index");
        assert!(
            c11.token_index()
                .get("hypertension")
                .is_some_and(|v| v.contains(&ba00_idx))
        );
    }
}
